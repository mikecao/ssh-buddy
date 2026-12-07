#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]
mod backend;
mod terminal;
use backend::{Entry, Event, Profile, Work};
use gpui::{prelude::*, *};
use gpui_component::resizable::{
    ResizablePanelEvent, ResizableState, h_resizable, resizable_panel, v_resizable,
};
use gpui_component::{
    Root, Theme, ThemeMode, WindowExt,
    dialog::DialogButtonProps,
    input::{Input, InputState},
    notification::Notification,
};
use std::{
    borrow::Cow,
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::mpsc::{self, Sender},
};
use terminal::Terminal;

const BG: u32 = 0x101419;
const PANEL: u32 = 0x191f26;
const LINE: u32 = 0x333e49;
const MINT: u32 = 0x85dbc0;
fn section(title: impl Into<SharedString>) -> Div {
    div()
        .px_3()
        .py_2()
        .bg(rgb(PANEL))
        .text_color(rgb(MINT))
        .child(title.into())
}
#[derive(Clone, Copy)]
enum Tone {
    Normal,
    /// The main action of a group.
    Primary,
}
fn button<T: 'static>(
    label: impl Into<SharedString>,
    cx: &Context<T>,
    f: impl Fn(&mut T, &mut Window, &mut Context<T>) + 'static,
) -> Stateful<Div> {
    tone_button(Tone::Normal, label, cx, f)
}
fn tone_button<T: 'static>(
    tone: Tone,
    label: impl Into<SharedString>,
    cx: &Context<T>,
    f: impl Fn(&mut T, &mut Window, &mut Context<T>) + 'static,
) -> Stateful<Div> {
    let (bg, hover, fg) = match tone {
        Tone::Normal => (0x27333b, 0x344650, 0xd2dbe1),
        Tone::Primary => (MINT, 0xa8e8d3, BG),
    };
    let label = label.into();
    div()
        .id(label.clone())
        .flex_shrink_0()
        .px_3()
        .py_1()
        .rounded_sm()
        .bg(rgb(bg))
        .text_color(rgb(fg))
        .hover(move |s| s.bg(rgb(hover)))
        .cursor_pointer()
        .child(label)
        .on_click(cx.listener(move |s, _, w, c| {
            f(s, w, c);
            c.notify()
        }))
}
fn folder_icon(expanded: bool) -> Div {
    div()
        .relative()
        .w(px(16.))
        .h(px(13.))
        .flex_shrink_0()
        .child(
            div()
                .absolute()
                .top_0()
                .left_0()
                .w(px(7.))
                .h(px(5.))
                .rounded_sm()
                .bg(rgb(0xb88d49)),
        )
        .child(
            div()
                .absolute()
                .top(px(2.))
                .left_0()
                .w(px(15.))
                .h(px(10.))
                .rounded_sm()
                .bg(rgb(0xb88d49)),
        )
        .child(
            div()
                .absolute()
                .left(px(if expanded { 2. } else { 0. }))
                .bottom(px(1.))
                .w(px(15.))
                .h(px(if expanded { 7. } else { 9. }))
                .rounded_sm()
                .bg(rgb(0xe2ba72)),
        )
}
fn basename(p: &Path) -> String {
    p.file_name()
        .unwrap_or(p.as_os_str())
        .to_string_lossy()
        .into_owned()
}
#[derive(Clone)]
struct Drag {
    local: bool,
    path: PathBuf,
}
impl Render for Drag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        section(basename(&self.path))
            .font_family("JetBrains Mono")
            .text_size(px(12.))
    }
}
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
struct Live {
    cancelled: Arc<AtomicBool>,
    terminal: Entity<Terminal>,
    _events: Task<()>,
    /// Uploads, downloads and deletes. Each starts the moment it is sent.
    files: Sender<Work>,
    /// Directory listings, on their own session.
    browse: Sender<Work>,
}
impl Drop for Live {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release)
    }
}
struct Tab {
    profile: Profile,
    live: Option<Live>,
    online: bool,
    status: String,

    local: PathBuf,
    remote: PathBuf,
    local_rows: Vec<Entry>,
    remote_rows: Vec<Entry>,
    branches: [HashMap<PathBuf, Vec<Entry>>; 2],
    selection: [Option<PathBuf>; 2],
    jobs: Vec<Job>,
    next_job_id: usize,

    /// Owned by the tab so sizes survive switching tabs and reconnecting.
    workspace_split: Entity<ResizableState>,
    files_split: Entity<ResizableState>,
}
struct Job {
    id: usize,
    title: String,
    state: String,
    /// Destination `(upload, dst)` while a transfer is in flight, used to
    /// prevent two concurrent jobs from racing on the same target file.
    target: Option<(bool, PathBuf)>,
    /// Per-transfer cancellation flag (`None` for deletes).
    cancel: Option<Arc<AtomicBool>>,
    /// Still in progress on the server.
    running: bool,
    /// Bytes copied, total bytes and average bytes per second while running.
    progress: Option<(u64, u64, f64)>,
}
impl Job {
    fn new(
        id: usize,
        title: String,
        target: Option<(bool, PathBuf)>,
        cancel: Option<Arc<AtomicBool>>,
        sent: bool,
    ) -> Self {
        let state = if sent { "Starting" } else { "Disconnected" };
        Self {
            id,
            title,
            state: state.into(),
            target,
            cancel,
            running: sent,
            progress: None,
        }
    }
}
/// 1536 -> "1.5 KB"
fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024. && u < UNITS.len() - 1 {
        v /= 1024.;
        u += 1;
    }
    if u == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}
fn format_modified(secs: i64) -> Option<String> {
    chrono::DateTime::from_timestamp(secs, 0).map(|dt| {
        dt.with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M")
            .to_string()
    })
}
fn system_time_secs(t: std::time::SystemTime) -> Option<i64> {
    match t.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_secs()).ok(),
        Err(e) => i64::try_from(e.duration().as_secs()).ok().map(|s| -s),
    }
}
/// 130 -> "2m 10s"
fn duration(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m {}s", secs / 60, secs % 60),
        _ => format!("{}h {}m", secs / 3600, secs / 60 % 60),
    }
}
fn progress_text(done: u64, total: u64, rate: f64) -> String {
    let pct = if total == 0 { 100 } else { done * 100 / total };
    let mut text = format!("{pct}%  ·  {} of {}", human_size(done), human_size(total));
    if rate.is_finite() && rate > 0. {
        let left = total.saturating_sub(done) as f64 / rate;
        text += &format!(
            "  ·  {}/s  ·  {} left",
            human_size(rate as u64),
            duration(left as u64)
        );
    }
    text
}
#[derive(Clone)]
struct PendingDelete {
    local: bool,
    path: PathBuf,
    dir: bool,
    title: String,
    body: String,
}
impl Tab {
    fn new(profile: Profile, w: &mut Window, c: &mut Context<Buddy>) -> Self {
        let workspace_split = c.new(|_| ResizableState::default());
        let files_split = c.new(|_| ResizableState::default());
        for split in [&workspace_split, &files_split] {
            c.subscribe_in(split, w, |s, split, _: &ResizablePanelEvent, w, c| {
                s.save_layout(split, w, c)
            })
            .detach();
        }
        let mut t = Self {
            profile,
            live: None,
            online: false,
            status: "Offline".into(),

            local: dirs::home_dir().unwrap_or_else(|| ".".into()),
            remote: ".".into(),
            local_rows: vec![],
            remote_rows: vec![],
            branches: Default::default(),
            selection: Default::default(),
            jobs: vec![],
            next_job_id: 0,
            workspace_split,
            files_split,
        };
        if t.profile
            .local_folder
            .clone()
            .is_none_or(|path| t.browse_local(path).is_err())
        {
            t.browse(true, t.local.clone());
        }
        t
    }
    fn browse_local(&mut self, path: PathBuf) -> std::io::Result<()> {
        let rows = local_entries(&path)?;
        if self.local != path {
            self.selection[1] = None;
            self.branches[1].clear();
        }
        self.local = path;
        self.local_rows = rows;
        self.branches[1].retain(|dir, children| {
            if let Ok(fresh) = local_entries(dir) {
                *children = fresh;
                true
            } else {
                false
            }
        });
        Ok(())
    }
    fn browse(&mut self, local: bool, path: PathBuf) {
        if local {
            if let Err(e) = self.browse_local(path) {
                self.status = e.to_string();
            }
        } else if let Some(l) = &self.live {
            let _ = l.browse.send(Work::List(path, false));
        }
    }
    fn transfer(&mut self, local: bool, src: PathBuf) {
        let dest = if local {
            self.remote.clone()
        } else {
            self.local.clone()
        };
        self.transfer_into(local, src, &dest)
    }
    fn transfer_into(&mut self, local: bool, src: PathBuf, folder: &Path) {
        let Some(l) = &self.live else { return };
        let Some(name) = src.file_name() else { return };
        let dst = folder.join(name);
        if self
            .jobs
            .iter()
            .any(|j| j.running && j.target.as_ref() == Some(&(local, dst.clone())))
        {
            return;
        }
        let id = self.next_job_id;
        self.next_job_id += 1;
        let title = format!(
            "{}  {}",
            if local { "Upload" } else { "Download" },
            basename(&src)
        );
        let cancel = Arc::new(AtomicBool::new(false));
        let ok = l
            .files
            .send(Work::Copy {
                id,
                upload: local,
                src,
                dst: dst.clone(),
                cancel: cancel.clone(),
            })
            .is_ok();
        self.jobs
            .push(Job::new(id, title, Some((local, dst)), Some(cancel), ok));
    }
    /// What deleting the selection on one side would remove, for the
    /// confirmation dialog. None if nothing is selected.
    fn delete_request(&self, local: bool) -> Option<PendingDelete> {
        let side = local as usize;
        let path = self.selection[side].clone()?;
        let rows = if local {
            &self.local_rows
        } else {
            &self.remote_rows
        };
        let dir = rows
            .iter()
            .chain(self.branches[side].values().flatten())
            .find(|e| e.path == path)
            .map(|e| e.dir)?;
        let name = basename(&path);
        let place = if local {
            "this computer".to_string()
        } else {
            self.profile.host.clone()
        };
        let what = if dir {
            format!("the folder \"{name}\" and everything in it")
        } else {
            format!("the file \"{name}\"")
        };
        Some(PendingDelete {
            local,
            title: format!("Delete {}?", if dir { "folder" } else { "file" }),
            body: format!(
                "This permanently deletes {what} from {place}. It cannot be undone.\n\n{}",
                path.display()
            ),
            path,
            dir,
        })
    }
    fn confirm_delete(&mut self, d: PendingDelete) {
        let PendingDelete {
            local, path, dir, ..
        } = d;
        let Some(l) = &self.live else { return };
        let side = local as usize;
        let id = self.next_job_id;
        self.next_job_id += 1;
        let ok = l
            .files
            .send(Work::Delete {
                id,
                local,
                path: path.clone(),
                dir,
            })
            .is_ok();
        self.jobs.push(Job::new(
            id,
            format!("Delete  {}", basename(&path)),
            None,
            None,
            ok,
        ));
        if self.selection[side].as_ref() == Some(&path) {
            self.selection[side] = None;
        }
        self.branches[side].retain(|p, _| !p.starts_with(&path));
    }
    fn cancel_job(&mut self, id: usize) {
        if let Some(job) = self.jobs.iter_mut().find(|j| j.id == id && j.running)
            && let Some(flag) = &job.cancel
        {
            flag.store(true, Ordering::Release);
            job.state = "Cancelling…".into();
        }
    }
    fn clear_completed(&mut self) {
        self.jobs.retain(|job| job.running);
    }
    fn disconnect(&mut self) {
        self.live = None;
        self.online = false;
        for job in &mut self.jobs {
            if job.running {
                job.running = false;
                job.state = "Interrupted".into();
                job.progress = None;
            }
        }
    }
    fn event(&mut self, e: Event, c: &mut Context<Buddy>) {
        match e {
            Event::Online => {
                self.online = true;
                self.status = "Connected".into();
                self.browse(false, ".".into())
            }
            Event::Closed(s) => {
                self.online = false;
                self.status = s;
                self.disconnect();
            }
            Event::Error(s) => self.status = s,
            Event::Bytes(b) => {
                if let Some(l) = &self.live {
                    l.terminal.update(c, |t, c| {
                        t.parser.process(&b);
                        c.notify()
                    });
                }
                return;
            }
            Event::Listing(p, mut rows, branch) => {
                sort(&mut rows);
                if branch {
                    self.branches[0].insert(p, rows);
                    c.notify();
                    return;
                }
                if self.remote != p {
                    self.branches[0].clear();
                    self.selection[0] = None;
                } else if let Some(l) = &self.live {
                    for dir in self.branches[0].keys() {
                        let _ = l.browse.send(Work::List(dir.clone(), true));
                    }
                }
                self.remote = p;
                self.remote_rows = rows
            }
            Event::Progress(id, done, total, rate) => {
                if let Some(job) = self.jobs.iter_mut().find(|j| j.id == id) {
                    job.progress = Some((done, total, rate))
                }
            }
            Event::Job(id, s, done) => {
                if let Some(job) = self.jobs.iter_mut().find(|j| j.id == id) {
                    let cancelling = !done
                        && job
                            .cancel
                            .as_ref()
                            .is_some_and(|flag| flag.load(Ordering::Acquire));
                    if !cancelling {
                        job.state = s;
                    }
                    if done {
                        job.running = false;
                        if let Some((_, total, _)) = job.progress.take()
                            && job.state == "Complete"
                        {
                            job.state = format!("Complete  ·  {}", human_size(total));
                        }
                    }
                }
                if done {
                    self.browse(true, self.local.clone());
                    self.browse(false, self.remote.clone());
                }
            }
        }
        c.notify();
    }
}
fn local_entries(path: &Path) -> std::io::Result<Vec<Entry>> {
    let mut rows: Vec<_> = fs::read_dir(path)?
        .filter_map(|e| {
            let e = e.ok()?;
            let ty = e.file_type().ok()?;
            let path = e.path();
            ((ty.is_file() || ty.is_dir()) && !backend::is_dotfile(&path)).then(|| {
                let meta = e.metadata().ok();
                Entry {
                    path,
                    dir: ty.is_dir(),
                    size: ty
                        .is_file()
                        .then(|| meta.as_ref().map(|m| m.len()))
                        .flatten(),
                    modified: meta
                        .as_ref()
                        .and_then(|m| m.modified().ok())
                        .and_then(system_time_secs),
                }
            })
        })
        .collect();
    sort(&mut rows);
    Ok(rows)
}
fn tree_rows<'a>(
    rows: &'a [Entry],
    branches: &'a HashMap<PathBuf, Vec<Entry>>,
    depth: usize,
    output: &mut Vec<(usize, &'a Entry)>,
) {
    for row in rows {
        output.push((depth, row));
        if depth < 64
            && let Some(children) = branches.get(&row.path)
        {
            tree_rows(children, branches, depth + 1, output)
        }
    }
}
fn sort(rows: &mut [Entry]) {
    rows.sort_by_cached_key(|e| (!e.dir, basename(&e.path).to_lowercase()))
}
struct Buddy {
    tabs: Vec<Tab>,
    active: Option<usize>,
    fields: Vec<Entity<InputState>>,
    focus: FocusHandle,
    /// profiles.json exists but could not be read; never overwrite it.
    load_failed: bool,
}
impl Buddy {
    fn form(
        profile: Option<&Profile>,
        w: &mut Window,
        c: &mut Context<Self>,
    ) -> Vec<Entity<InputState>> {
        let values = profile
            .map(|p| {
                vec![
                    p.name.clone(),
                    p.host.clone(),
                    p.port.to_string(),
                    p.user.clone(),
                    p.key.clone(),
                    String::new(),
                ]
            })
            .unwrap_or_else(|| {
                vec![
                    "".into(),
                    "".into(),
                    "22".into(),
                    "".into(),
                    "".into(),
                    "".into(),
                ]
            });
        values
            .into_iter()
            .enumerate()
            .map(|(i, v)| {
                c.new(|cx| {
                    let input = InputState::new(w, cx).default_value(v).masked(i == 5);
                    if i == 3 {
                        input.placeholder("root")
                    } else {
                        input
                    }
                })
            })
            .collect()
    }
    fn select(&mut self, i: Option<usize>, w: &mut Window, c: &mut Context<Self>) {
        self.active = i;
        self.fields = Self::form(i.map(|i| &self.tabs[i].profile), w, c);
        if i.is_some_and(|i| self.tabs[i].online) {
            self.focus.focus(w)
        }
    }
    fn toast(&self, note: Notification, w: &mut Window, c: &mut Context<Self>) {
        w.push_notification(note, c)
    }
    /// True, after telling the user, when profiles.json could not be read.
    fn read_only(&self, w: &mut Window, c: &mut Context<Self>) -> bool {
        if self.load_failed {
            self.toast(
                Notification::error("profiles.json could not be read, so changes are not saved."),
                w,
                c,
            )
        }
        self.load_failed
    }
    fn delete(&mut self, w: &mut Window, c: &mut Context<Self>) {
        let Some(i) = self.active else { return };
        if self.read_only(w, c) {
            return;
        }
        let t = &self.tabs[i];
        let name = t.profile.name.clone();
        let body = if t.live.is_some() {
            format!("\"{name}\" will be removed from ssh-buddy and disconnected.")
        } else {
            format!("\"{name}\" will be removed from ssh-buddy.")
        };
        let this = c.entity().downgrade();
        w.open_dialog(c, move |dialog, _, _| {
            let (this, name) = (this.clone(), name.clone());
            dialog
                .title("Delete profile?")
                .child(body.clone())
                .confirm()
                .button_props(DialogButtonProps::default().ok_text("Delete profile"))
                .on_ok(move |_, w, cx| {
                    let _ = this.update(cx, |s, c| s.delete_profile(i, &name, w, c));
                    true
                })
        });
    }
    fn delete_profile(&mut self, i: usize, name: &str, w: &mut Window, c: &mut Context<Self>) {
        if self.tabs.get(i).is_none_or(|t| t.profile.name != name) {
            return;
        }
        let profiles: Vec<_> = self
            .tabs
            .iter()
            .enumerate()
            .filter(|&(j, _)| j != i)
            .map(|(_, t)| t.profile.clone())
            .collect();
        if let Err(e) = backend::save(&profiles) {
            self.toast(Notification::error(e.to_string()), w, c);
            return;
        }
        self.tabs.remove(i);
        let next = (!self.tabs.is_empty()).then(|| i.min(self.tabs.len() - 1));
        self.select(next, w, c);
        self.toast(Notification::success(format!("Deleted \"{name}\".")), w, c);
        c.notify()
    }
    fn ask_delete_file(&mut self, i: usize, local: bool, w: &mut Window, c: &mut Context<Self>) {
        let Some(d) = self.tabs[i].delete_request(local) else {
            self.toast(
                Notification::info("Select a file or folder to delete."),
                w,
                c,
            );
            return;
        };
        let this = c.entity().downgrade();
        w.open_dialog(c, move |dialog, _, _| {
            let (this, d) = (this.clone(), d.clone());
            dialog
                .title(d.title.clone())
                .child(div().max_w_full().child(d.body.clone()))
                .confirm()
                .button_props(DialogButtonProps::default().ok_text("Delete permanently"))
                .on_ok(move |_, _, cx| {
                    let d = d.clone();
                    let _ = this.update(cx, |s, c| {
                        if let Some(t) = s.tabs.get_mut(i) {
                            t.confirm_delete(d);
                            c.notify()
                        }
                    });
                    true
                })
        });
    }
    /// Called when a divider is released: remember the sizes in the tab's profile.
    fn save_layout(
        &mut self,
        split: &Entity<ResizableState>,
        w: &mut Window,
        c: &mut Context<Self>,
    ) {
        let Some(t) = self
            .tabs
            .iter_mut()
            .find(|t| t.workspace_split == *split || t.files_split == *split)
        else {
            return;
        };
        let sizes = split
            .read(c)
            .sizes()
            .iter()
            .map(|&s| f32::from(s))
            .collect();
        if t.workspace_split == *split {
            t.profile.layout.workspace = sizes
        } else {
            t.profile.layout.files = sizes
        }
        // A file that failed to load must not be overwritten.
        if self.load_failed {
            return;
        }
        let profiles: Vec<_> = self.tabs.iter().map(|t| t.profile.clone()).collect();
        if let Err(e) = backend::save(&profiles) {
            self.toast(
                Notification::error(format!("Saving panel sizes: {e:#}")),
                w,
                c,
            )
        }
    }
    fn save(&mut self, connect: bool, w: &mut Window, c: &mut Context<Self>) {
        if self.read_only(w, c) {
            return;
        }
        let v: Vec<_> = self
            .fields
            .iter()
            .map(|f| f.read(c).value().to_string())
            .collect();
        let port = v[2].trim().parse::<u16>().unwrap_or(0);
        if port == 0 {
            self.toast(Notification::error("Enter a valid port."), w, c);
            return;
        }
        if [0, 1].iter().any(|&i| v[i].trim().is_empty()) {
            self.toast(Notification::error("Enter a profile name and host."), w, c);
            return;
        }
        let user = match v[3].trim() {
            "" => "root",
            user => user,
        };
        let p = Profile {
            name: v[0].trim().into(),
            host: v[1].trim().into(),
            port,
            user: user.into(),
            key: v[4].trim().into(),
            local_folder: self
                .active
                .and_then(|i| self.tabs[i].profile.local_folder.clone()),
            layout: self
                .active
                .map(|i| self.tabs[i].profile.layout.clone())
                .unwrap_or_default(),
        };
        let mut profiles: Vec<_> = self.tabs.iter().map(|t| t.profile.clone()).collect();
        let i = self.active.unwrap_or(profiles.len());
        if i == profiles.len() {
            profiles.push(p.clone())
        } else {
            profiles[i] = p.clone()
        }
        if let Err(e) = backend::save(&profiles) {
            self.toast(Notification::error(e.to_string()), w, c);
            return;
        }
        if i == self.tabs.len() {
            self.tabs.push(Tab::new(p.clone(), w, c))
        } else {
            self.tabs[i].profile = p.clone()
        }
        self.active = Some(i);
        if !connect {
            self.toast(Notification::success("Profile saved."), w, c);
            self.fields = Self::form(Some(&p), w, c);
        }
        if connect {
            let (ks, kr) = mpsc::channel();
            let (fs, fr) = mpsc::channel();
            let (bs, br) = mpsc::channel();
            let (es, er) = async_channel::bounded::<Event>(256);
            let t = &mut self.tabs[i];
            let cancelled = Arc::new(AtomicBool::new(false));
            let session = cancelled.clone();
            t.live = Some(Live {
                cancelled: cancelled.clone(),
                terminal: c.new(|_| Terminal {
                    parser: vt100::Parser::new(24, 80, 1000),
                    focus: self.focus.clone(),
                    input: ks,
                }),
                _events: c.spawn(async move |this, c| {
                    while let Ok(first) = er.recv().await {
                        // Find the tab by its session rather than its index:
                        // deleting a profile shifts the indices of later tabs.
                        let alive = this.update(c, |s, c| {
                            let Some(t) = s.tabs.iter_mut().find(|t| {
                                t.live
                                    .as_ref()
                                    .is_some_and(|l| Arc::ptr_eq(&l.cancelled, &session))
                            }) else {
                                return false;
                            };
                            for event in std::iter::once(first)
                                .chain(std::iter::from_fn(|| er.try_recv().ok()).take(31))
                            {
                                t.event(event, c);
                                if t.live.is_none() {
                                    break;
                                }
                            }
                            true
                        });
                        if !matches!(alive, Ok(true)) {
                            break;
                        }
                    }
                }),
                files: fs,
                browse: bs,
            });

            t.remote_rows.clear();
            t.branches[0].clear();
            t.selection[0] = None;
            t.status = "Connecting…".into();
            backend::start(p, v[5].clone(), kr, fr, br, es, cancelled);
            self.fields = Self::form(Some(&t.profile), w, c);
            self.focus.focus(w)
        }
    }
    fn browse_folder(
        &mut self,
        i: usize,
        local: bool,
        path: PathBuf,
        w: &mut Window,
        c: &mut Context<Self>,
    ) {
        let tab = &mut self.tabs[i];
        if !local {
            tab.browse(false, path);
            return;
        }
        if let Err(e) = tab.browse_local(path) {
            tab.status = e.to_string();
            return;
        }
        if self.load_failed || tab.profile.local_folder.as_ref() == Some(&tab.local) {
            return;
        }
        let previous = tab.profile.local_folder.replace(tab.local.clone());
        let profiles: Vec<_> = self.tabs.iter().map(|t| t.profile.clone()).collect();
        if let Err(e) = backend::save(&profiles) {
            self.tabs[i].profile.local_folder = previous;
            self.toast(
                Notification::error(format!("Saving local folder: {e:#}")),
                w,
                c,
            );
        }
    }
    fn pane(&self, i: usize, local: bool, c: &Context<Self>) -> impl IntoElement {
        let t = &self.tabs[i];
        let (path, rows) = if local {
            (&t.local, &t.local_rows)
        } else {
            (&t.remote, &t.remote_rows)
        };
        let branches = &t.branches[local as usize];
        let mut tree = Vec::new();
        tree_rows(rows, branches, 0, &mut tree);
        let side = if local { "Local files" } else { "Remote files" };
        let parent = path.parent().unwrap_or(path).to_owned();
        let current = path.clone();
        div()
            .id(side)
            .size_full()
            .overflow_hidden()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .border_1()
            .border_color(rgb(LINE))
            .on_drop(c.listener(move |s, d: &Drag, _, cx| {
                if d.local != local {
                    s.tabs[i].transfer(d.local, d.path.clone());
                    cx.notify()
                }
            }))
            .when(!local, |el| {
                el.on_drop(c.listener(move |s, d: &ExternalPaths, _, cx| {
                    for p in d.paths() {
                        if p.is_file() {
                            s.tabs[i].transfer(true, p.clone())
                        }
                    }
                    cx.notify()
                }))
            })
            .child(
                div()
                    .px_3()
                    .py_1()
                    .bg(rgb(PANEL))
                    .flex()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(div().min_w_0().truncate().text_color(rgb(MINT)).child(side))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .flex_shrink_0()
                            .child(button("↑", c, move |s, w, c| {
                                s.browse_folder(i, local, parent.clone(), w, c)
                            }))
                            .child(button("Refresh", c, move |s, _, _| {
                                s.tabs[i].browse(local, current.clone())
                            }))
                            .when(local, |el| {
                                el.child(button("Folder…", c, move |s, w, c| {
                                    if let Some(p) = rfd::FileDialog::new().pick_folder() {
                                        s.browse_folder(i, true, p, w, c)
                                    }
                                }))
                            })
                            .child(button("Delete", c, move |s, w, c| {
                                s.ask_delete_file(i, local, w, c)
                            })),
                    ),
            )
            .child(
                div()
                    .px_3()
                    .py_1()
                    .border_b_1()
                    .border_color(rgb(LINE))
                    .truncate()
                    .child(path.display().to_string()),
            )
            .child(div().id("entries").flex_1().overflow_y_scroll().children(
                tree.into_iter().enumerate().map(|(n, (depth, e))| {
                    let p = e.path.clone();
                    let d = Drag {
                        local,
                        path: p.clone(),
                    };
                    let is_dir = e.dir;
                    let expanded = branches.contains_key(&p);
                    div()
                        .id(("row", n))
                        .when(t.selection[local as usize].as_ref() == Some(&p), |el| {
                            el.bg(rgb(0x263841))
                        })
                        .flex()
                        .justify_between()
                        .items_center()
                        .gap_4()
                        .px_2()
                        .py_1()
                        .hover(|el| el.bg(rgb(PANEL)))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .pl(px(depth as f32 * 14.))
                                .min_w_0()
                                .child(div().w(px(8.)).child(if expanded {
                                    "▾"
                                } else if is_dir {
                                    "▸"
                                } else {
                                    ""
                                }))
                                .when(is_dir, |el| el.child(folder_icon(expanded)))
                                .child(div().truncate().child(basename(&p))),
                        )
                        .when(e.size.is_some() || e.modified.is_some(), |el| {
                            el.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_3()
                                    .flex_shrink_0()
                                    .text_color(rgb(0x8899a6))
                                    .when_some(e.size, |el, size| {
                                        el.child(div().text_right().child(human_size(size)))
                                    })
                                    .when_some(e.modified.and_then(format_modified), |el, dt| {
                                        el.child(dt)
                                    }),
                            )
                        })
                        .when(is_dir, |el| {
                            let p = p.clone();
                            let external = p.clone();
                            let dest = p.clone();
                            el.on_drop(c.listener(move |s, d: &Drag, _, cx| {
                                if d.local != local {
                                    s.tabs[i].transfer_into(d.local, d.path.clone(), &dest);
                                    cx.stop_propagation();
                                    cx.notify()
                                }
                            }))
                            .when(!local, |el| {
                                el.on_drop(c.listener(move |s, paths: &ExternalPaths, _, cx| {
                                    for path in paths.paths().iter().filter(|p| p.is_file()) {
                                        s.tabs[i].transfer_into(true, path.clone(), &external)
                                    }
                                    cx.stop_propagation();
                                    cx.notify()
                                }))
                            })
                            .cursor_pointer()
                            .on_click(c.listener(
                                move |s, _, _, cx| {
                                    let tab = &mut s.tabs[i];
                                    tab.selection[local as usize] = Some(p.clone());
                                    let branches = &mut tab.branches[local as usize];
                                    if branches.remove(&p).is_none() {
                                        if local {
                                            match local_entries(&p) {
                                                Ok(rows) => {
                                                    branches.insert(p.clone(), rows);
                                                }
                                                Err(e) => tab.status = e.to_string(),
                                            }
                                        } else if let Some(l) = &tab.live {
                                            let _ = l.browse.send(Work::List(p.clone(), true));
                                        }
                                    }
                                    cx.notify()
                                },
                            ))
                        })
                        .when(!is_dir, |el| {
                            el.on_drag(d, |d, _, _, cx| cx.new(|_| d.clone()))
                                .on_click(c.listener(move |s, e: &ClickEvent, _, cx| {
                                    s.tabs[i].selection[local as usize] = Some(p.clone());
                                    cx.notify();
                                    if e.click_count() == 2 {
                                        s.tabs[i].transfer(local, p.clone());
                                        cx.notify()
                                    }
                                }))
                        })
                }),
            ))
    }
}
impl Render for Buddy {
    fn render(&mut self, w: &mut Window, c: &mut Context<Self>) -> impl IntoElement {
        self.content(c)
            .relative()
            .children(Root::render_dialog_layer(w, c))
            .children(Root::render_notification_layer(w, c))
    }
}
impl Buddy {
    fn content(&mut self, c: &mut Context<Self>) -> Div {
        let mut root = div()
            .size_full()
            .flex()
            .flex_col()
            .font_family("JetBrains Mono")
            .text_size(px(12.))
            .line_height(px(16.))
            .bg(rgb(BG))
            .text_color(rgb(0xd2dbe1));
        let mut tabs = div()
            .id("tabs")
            .flex()
            .overflow_x_scroll()
            .items_center()
            .gap_2()
            .p_2()
            .bg(rgb(PANEL));
        for (i, t) in self.tabs.iter().enumerate() {
            tabs = tabs.child(
                div()
                    .id(("tab", i))
                    .px_3()
                    .py_2()
                    .cursor_pointer()
                    .when(self.active == Some(i), |s| {
                        s.border_b_2().border_color(rgb(MINT))
                    })
                    .child(t.profile.name.clone())
                    .on_click(c.listener(move |s, _, w, c| {
                        s.select(Some(i), w, c);
                        c.notify()
                    })),
            )
        }
        root = root.child(tabs.child(button("+ Profile", c, |s, w, c| s.select(None, w, c))));
        if let Some(i) = self.active {
            let t = &self.tabs[i];
            // Connection status and Disconnect. Once the shell is up this is
            // also the terminal's own header, so the two share one row.
            let header = div()
                .px_3()
                .flex()
                .justify_between()
                .items_center()
                .gap_4()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_4()
                        .min_w_0()
                        .when(t.online, |e| {
                            e.child(div().text_color(rgb(MINT)).child("Terminal"))
                        })
                        .child(div().truncate().child(format!(
                            "{}@{}:{}   ·   {}",
                            t.profile.user, t.profile.host, t.profile.port, t.status
                        ))),
                )
                .when(t.live.is_some(), |e| {
                    e.child(button("Disconnect", c, move |s, _, _| {
                        let t = &mut s.tabs[i];
                        t.disconnect();
                        t.status = "Disconnected".into()
                    }))
                })
                .map(|e| {
                    if t.online {
                        e.py_1().bg(rgb(PANEL))
                    } else {
                        e.py_2()
                    }
                });
            if t.online {
                let shell = t.live.as_ref().unwrap().terminal.clone();
                let stack = || div().size_full().overflow_hidden().flex().flex_col();
                // Restore saved sizes; the last panel in each split takes what is left.
                let layout = &t.profile.layout;
                let local = resizable_panel();
                let local = match layout.files.first() {
                    Some(&w) => local.size(px(w)),
                    None => local,
                };
                let files = h_resizable(("trees", i))
                    .with_state(&t.files_split)
                    .child(local.child(self.pane(i, true, c)))
                    .child(resizable_panel().child(self.pane(i, false, c)));
                let height =
                    |ix: usize, default: f32| px(*layout.workspace.get(ix).unwrap_or(&default));
                let transfers = stack()
                    .child(
                        div()
                            .px_3()
                            .py_1()
                            .bg(rgb(PANEL))
                            .flex()
                            .justify_between()
                            .items_center()
                            .gap_4()
                            .child(
                                div()
                                    .text_color(rgb(MINT))
                                    .child(format!("Transfers   {}", t.jobs.len())),
                            )
                            .child(button("Clear completed", c, move |s, _, _| {
                                s.tabs[i].clear_completed();
                            })),
                    )
                    .child(
                        div()
                            .id("jobs")
                            .overflow_y_scroll()
                            .p_2()
                            .children(t.jobs.iter().rev().map(|job| {
                                let job_id = job.id;
                                let cancellable = job.running
                                    && job
                                        .cancel
                                        .as_ref()
                                        .is_some_and(|flag| !flag.load(Ordering::Acquire));
                                let detail = if job.running
                                    && (job.state.starts_with("Reconnecting")
                                        || job.state == "Cancelling…")
                                {
                                    job.state.clone()
                                } else {
                                    match job.progress {
                                        Some((done, total, rate)) => {
                                            progress_text(done, total, rate)
                                        }
                                        None => job.state.clone(),
                                    }
                                };
                                div()
                                    .id(("job", job_id))
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .py_1()
                                    .child(
                                        div()
                                            .flex()
                                            .justify_between()
                                            .items_center()
                                            .gap_4()
                                            .child(div().truncate().child(job.title.clone()))
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap_2()
                                                    .flex_shrink_0()
                                                    .child(detail)
                                                    .when(cancellable, |el| {
                                                        el.child(button(
                                                            "Cancel",
                                                            c,
                                                            move |s, _, _| {
                                                                s.tabs[i].cancel_job(job_id);
                                                            },
                                                        ))
                                                    }),
                                            ),
                                    )
                                    .when_some(job.progress, |el, (done, total, _)| {
                                        let fraction = if total == 0 {
                                            1.
                                        } else {
                                            done as f32 / total as f32
                                        };
                                        el.child(
                                            div()
                                                .h(px(4.))
                                                .w_full()
                                                .rounded_sm()
                                                .bg(rgb(LINE))
                                                .child(
                                                    div()
                                                        .h_full()
                                                        .w(relative(fraction))
                                                        .rounded_sm()
                                                        .bg(rgb(MINT)),
                                                ),
                                        )
                                    })
                            }))
                            .when(t.jobs.is_empty(), |el| el.child("No transfers")),
                    );
                return root.child(
                    div().flex_1().min_h_0().overflow_hidden().child(
                        v_resizable(("workspace", i))
                            .with_state(&t.workspace_split)
                            .child(resizable_panel().child(stack().child(header).child(shell)))
                            .child(resizable_panel().size(height(1, 225.)).child(files))
                            .child(resizable_panel().size(height(2, 120.)).child(transfers)),
                    ),
                );
            }
            root = root.child(header);
            if t.live.is_some() {
                return root;
            }
        }
        let labels = [
            "Profile name",
            "Host",
            "Port",
            "Username",
            "Private key · optional, uses the SSH agent if empty",
            "Key passphrase · optional",
        ];
        let mut form = div()
            .w(px(480.))
            .max_w_full()
            .p_4()
            .flex()
            .flex_col()
            .gap_2()
            .child(section(if self.active.is_some() {
                "Connection profile"
            } else {
                "New connection profile"
            }));
        for (i, f) in self.fields.iter().enumerate() {
            let input = div().flex_1().child(Input::new(f).text_size(px(12.)));
            form = form.child(
                div()
                    .child(labels[i])
                    .child(div().flex().gap_2().child(input).when(i == 4, |el| {
                        el.child(button("Browse…", c, |s, w, c| {
                            if let Some(p) = rfd::FileDialog::new().pick_file() {
                                s.fields[4].update(c, |field, c| {
                                    field.set_value(p.display().to_string(), w, c)
                                })
                            }
                        }))
                    })),
            )
        }
        // Destructive action on its own at the left; save, then the main
        // action, at the right.
        let actions = div()
            .flex()
            .items_center()
            .gap_2()
            .pt_2()
            .when(self.active.is_some(), |el| {
                el.child(button("Delete profile", c, |s, w, c| s.delete(w, c)))
            })
            .child(div().flex_1())
            .child(button("Save", c, |s, w, c| s.save(false, w, c)))
            .child(tone_button(Tone::Primary, "Connect", c, |s, w, c| {
                s.save(true, w, c)
            }));
        root.child(
            div()
                .id("profile-form")
                .overflow_y_scroll()
                .child(form.child(actions)),
        )
    }
}
/// Keeps the Windows title bar dark to match the app. gpui follows the system
/// light/dark setting instead, so this runs after window creation and again
/// after every system theme change, when gpui resets it.
#[cfg(windows)]
fn dark_title_bar(w: &Window) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    #[link(name = "dwmapi", kind = "raw-dylib")]
    unsafe extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: isize,
            attribute: u32,
            value: *const std::ffi::c_void,
            size: u32,
        ) -> i32;
    }
    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
    if let Ok(handle) = HasWindowHandle::window_handle(w)
        && let RawWindowHandle::Win32(h) = handle.as_raw()
    {
        let dark: i32 = 1;
        // SAFETY: `hwnd` is this live window's handle and `dark` is a BOOL
        // that outlives the call.
        unsafe {
            DwmSetWindowAttribute(
                h.hwnd.get(),
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                (&raw const dark).cast(),
                size_of::<i32>() as u32,
            );
        }
    }
}
#[cfg(not(windows))]
fn dark_title_bar(_: &Window) {}
fn key(k: &Keystroke) -> Option<Vec<u8>> {
    if k.modifiers.control && k.key.len() == 1 {
        return Some(vec![k.key.as_bytes()[0].to_ascii_uppercase() & 31]);
    }
    let text = match k.key.as_str() {
        "enter" => "\r",
        "backspace" => "\x7f",
        "escape" => "\x1b",
        "tab" => "\t",
        "space" => " ",
        "up" => "\x1b[A",
        "down" => "\x1b[B",
        "right" => "\x1b[C",
        "left" => "\x1b[D",
        "delete" => "\x1b[3~",
        "home" => "\x1b[H",
        "end" => "\x1b[F",
        "pageup" => "\x1b[5~",
        "pagedown" => "\x1b[6~",
        _ => k.key_char.as_deref()?,
    };
    Some(text.as_bytes().to_vec())
}
fn main() {
    Application::new().run(|c| {
        gpui_component::init(c);
        terminal::init(c);
        Theme::change(ThemeMode::Dark, None, c);
        let theme = Theme::global_mut(c);
        theme.font_family = "JetBrains Mono".into();
        theme.font_size = px(12.);
        c.text_system()
            .add_fonts(vec![Cow::Borrowed(include_bytes!(
                "../assets/JetBrainsMono-Regular.ttf"
            ))])
            .expect("load bundled font");
        c.open_window(
            WindowOptions {
                titlebar: Some(TitlebarOptions {
                    title: Some("ssh-buddy".into()),
                    ..Default::default()
                }),
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    size(px(1140.), px(820.)),
                    c,
                ))),
                ..Default::default()
            },
            |w, c| {
                dark_title_bar(w);
                // gpui resets the title bar right after notifying observers,
                // so reapply on the next frame.
                w.observe_window_appearance(|w, _| w.on_next_frame(|w, _| dark_title_bar(w)))
                    .detach();
                let profiles = backend::load();
                if let Err(e) = &profiles {
                    // The notification layer belongs to Root, which exists from the next frame.
                    let note = format!(
                        "Could not read profiles.json, so changes will not be saved. {e:#}"
                    );
                    w.on_next_frame(move |w, c| {
                        w.push_notification(Notification::error(note).autohide(false), c)
                    });
                }
                let app = c.new(|c| {
                    let load_failed = profiles.is_err();
                    let tabs: Vec<_> = profiles
                        .unwrap_or_default()
                        .into_iter()
                        .map(|p| Tab::new(p, w, c))
                        .collect();
                    let active = (!tabs.is_empty()).then_some(0);
                    let fields = Buddy::form(tabs.first().map(|t| &t.profile), w, c);
                    Buddy {
                        tabs,
                        active,
                        fields,
                        focus: c.focus_handle(),
                        load_failed,
                    }
                });
                c.new(|cx| Root::new(app, w, cx))
            },
        )
        .expect("open window");
        c.activate(true);
        c.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit()
            }
        })
        .detach();
    });
}
