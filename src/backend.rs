use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use ssh2::{
    CheckResult, ErrorCode, HashType, KnownHostFileKind, OpenFlags, OpenType, Session, Sftp,
};
use std::{
    cell::Cell,
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    net::{TcpStream, ToSocketAddrs},
    path::{Path, PathBuf},
    sync::{
        Mutex,
        mpsc::{Receiver, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_folder: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Layout::is_empty")]
    pub layout: Layout,
}
/// Panel sizes in pixels, saved whenever a divider is dragged.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Layout {
    /// Heights of the terminal, file browser and transfers list.
    #[serde(default)]
    pub workspace: Vec<f32>,
    /// Widths of the local and remote file trees.
    #[serde(default)]
    pub files: Vec<f32>,
}
impl Layout {
    fn is_empty(&self) -> bool {
        self.workspace.is_empty() && self.files.is_empty()
    }
}
pub fn config() -> Result<PathBuf> {
    let p = dirs::config_dir()
        .context("Missing configuration directory")?
        .join("ssh-buddy");
    fs::create_dir_all(&p)?;
    Ok(p)
}
pub fn save(profiles: &[Profile]) -> Result<()> {
    let dir = config()?;
    let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
    serde_json::to_writer_pretty(&mut tmp, profiles)?;
    tmp.persist(dir.join("profiles.json"))?;
    Ok(())
}
pub fn load() -> Result<Vec<Profile>> {
    let path = config()?.join("profiles.json");
    if !path.try_exists()? {
        return Ok(vec![]);
    }
    Ok(serde_json::from_reader(fs::File::open(path)?)?)
}

fn verify(session: &Session, p: &Profile) -> Result<()> {
    static LOCK: Mutex<()> = Mutex::new(());
    let _lock = LOCK.lock().unwrap();
    let dir = config()?;
    let path = dir.join("known_hosts");
    let mut hosts = session.known_hosts()?;
    if path.try_exists()? {
        hosts.read_file(&path, KnownHostFileKind::OpenSSH)?;
    }
    let (key, kind) = session.host_key().context("Missing server key")?;
    match hosts.check_port(&p.host, p.port, key) {
        CheckResult::Match => return Ok(()),
        CheckResult::NotFound => {}
        _ => bail!("Server key mismatch for {}:{}", p.host, p.port),
    }
    let fingerprint = session
        .host_key_hash(HashType::Sha256)
        .context("Missing fingerprint")?
        .iter()
        .map(|v| format!("{v:02x}"))
        .collect::<Vec<_>>()
        .join(":");
    let result=rfd::MessageDialog::new().set_title("Trust this SSH server?").set_description(format!("{}:{}\nSHA-256 fingerprint\n{}\n\nVerify this fingerprint with the server owner before trusting it.",p.host,p.port,fingerprint)).set_buttons(rfd::MessageButtons::YesNo).show();
    ensure!(
        result == rfd::MessageDialogResult::Yes,
        "Server key declined"
    );
    let host = if p.port == 22 {
        p.host.clone()
    } else {
        format!("[{}]:{}", p.host, p.port)
    };
    hosts.add(&host, key, "ssh-buddy", kind.into())?;
    let tmp = tempfile::NamedTempFile::new_in(dir)?;
    hosts.write_file(tmp.path(), KnownHostFileKind::OpenSSH)?;
    tmp.persist(path)?;
    Ok(())
}
fn connect(p: &Profile, pass: &str) -> Result<Session> {
    let mut socket = None;
    for addr in (p.host.as_str(), p.port).to_socket_addrs()? {
        if let Ok(s) = TcpStream::connect_timeout(&addr, Duration::from_secs(8)) {
            socket = Some(s);
            break;
        }
    }
    let mut s = Session::new()?;
    s.set_timeout(15000);
    let socket = socket.context("Cannot reach server")?;
    socket.set_nodelay(true)?;
    s.set_tcp_stream(socket);
    s.handshake()?;
    verify(&s, p)?;
    if p.key.is_empty() {
        let mut agent = s.agent()?;
        agent.connect().context("Cannot connect to SSH agent")?;
        agent.list_identities()?;
        for identity in agent.identities()? {
            if agent.userauth(&p.user, &identity).is_ok() {
                break;
            }
        }
        ensure!(
            s.authenticated(),
            "Server declined the keys offered by the SSH agent"
        );
    } else {
        s.userauth_pubkey_file(
            &p.user,
            None,
            Path::new(&p.key),
            (!pass.is_empty()).then_some(pass),
        )
        .context("Private key authentication failed")?
    }
    Ok(s)
}
#[derive(Clone)]
pub struct Entry {
    pub path: PathBuf,
    pub dir: bool,
}
pub enum Work {
    List(PathBuf, bool),
    Copy {
        id: usize,
        upload: bool,
        src: PathBuf,
        dst: PathBuf,
    },
    Delete {
        id: usize,
        local: bool,
        path: PathBuf,
        dir: bool,
    },
}
pub enum Event {
    Online,
    Bytes(Vec<u8>),
    Closed(String),
    Listing(PathBuf, Vec<Entry>, bool),
    Error(String),
    Job(usize, String, bool),
    /// Job id, bytes copied, total bytes, average bytes per second.
    Progress(usize, u64, u64, f64),
}
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
pub enum TerminalInput {
    Keys(Vec<u8>),
    Resize((u16, u16)),
}
pub fn start(
    p: Profile,
    pass: String,
    keys: Receiver<TerminalInput>,
    transfers: Receiver<Work>,
    browse: Receiver<Work>,
    tx: async_channel::Sender<Event>,
    cancelled: Arc<AtomicBool>,
) {
    thread::spawn(move || {
        let run = || -> Result<()> {
            let session = connect(&p, &pass)?;
            let mut channel = session.channel_session()?;
            channel.request_pty("xterm-256color", None, Some((80, 24, 0, 0)))?;
            channel.shell()?;
            // Listings share one SFTP session. Transfers and deletes each get
            // their own, so none of them ever waits behind another.
            {
                let (p, pass, files, cancelled) =
                    (p.clone(), pass.clone(), tx.clone(), cancelled.clone());
                thread::spawn(move || worker(&p, &pass, browse, &files, &cancelled));
            }
            {
                let (p, pass, files, cancelled) =
                    (p.clone(), pass.clone(), tx.clone(), cancelled.clone());
                thread::spawn(move || dispatch(p, pass, transfers, files, cancelled));
            }
            tx.send_blocking(Event::Online)?;
            session.set_blocking(false);
            let mut buf = [0; 16384];
            let mut pending = Vec::new();
            let mut resize = None;
            let mut next = None;
            loop {
                for cmd in next.take().into_iter().chain(keys.try_iter().take(128)) {
                    match cmd {
                        TerminalInput::Keys(bytes) => pending.extend(bytes),
                        TerminalInput::Resize(size) => resize = Some(size),
                    }
                }
                if let Some((rows, cols)) = resize {
                    match channel.request_pty_size(cols.into(), rows.into(), None, None) {
                        Ok(()) => resize = None,
                        Err(e) if e.code() == ssh2::ErrorCode::Session(-37) => {}
                        Err(e) => return Err(e.into()),
                    }
                }
                if !pending.is_empty() {
                    match channel.write(&pending) {
                        Ok(n) => {
                            pending.drain(..n);
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                        Err(e) => return Err(e.into()),
                    }
                }
                match channel.read(&mut buf) {
                    Ok(0) if channel.eof() => break,
                    Ok(n) if n > 0 => {
                        tx.send_blocking(Event::Bytes(buf[..n].to_vec()))?;
                        continue;
                    }
                    Err(e) if e.kind() != io::ErrorKind::WouldBlock => return Err(e.into()),
                    _ => {}
                }
                match keys.recv_timeout(Duration::from_millis(4)) {
                    Ok(cmd) => next = Some(cmd),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            Ok(())
        };
        let msg = run()
            .err()
            .map(|e| format!("{e:#}"))
            .unwrap_or_else(|| "Disconnected".into());
        let _ = tx.send_blocking(Event::Closed(msg));
    });
}
/// libssh2 errors that mean the connection itself is gone, so reconnecting
/// can help: socket send/recv/disconnect, timeouts, closed channel, bad socket.
const CONNECTION_LOST: [i32; 7] = [-7, -9, -13, -26, -30, -43, -45];
fn lost_code(e: &ssh2::Error) -> bool {
    matches!(e.code(), ErrorCode::Session(n) if CONNECTION_LOST.contains(&n))
}
fn connection_lost(e: &anyhow::Error) -> bool {
    e.chain()
        .any(|c| c.downcast_ref::<ssh2::Error>().is_some_and(lost_code))
}
/// Whether `e` means `conn` is gone. File reads and writes turn libssh2
/// errors into plain `io::Error`s and drop the code, so the session's own
/// last error is checked too.
fn conn_lost(conn: &Result<Conn>, e: &anyhow::Error) -> bool {
    match conn {
        Err(_) => true,
        Ok(c) => {
            connection_lost(e)
                || ssh2::Error::last_session_error(&c.session).is_some_and(|e| lost_code(&e))
        }
    }
}
/// A transfer whose connection dies reconnects and carries on from the last
/// byte that safely arrived. It gives up after this many tries in a row
/// that move no data.
const RESUMES: u32 = 5;
/// Idle sessions send a keepalive this often, so servers, routers and
/// firewalls do not drop them between operations.
const KEEPALIVE_SECS: u32 = 15;
struct Conn {
    session: Session,
    sftp: Sftp,
}
fn open_sftp(p: &Profile, pass: &str) -> Result<Conn> {
    let session = connect(p, pass)?;
    session.set_keepalive(false, KEEPALIVE_SECS);
    let sftp = session.sftp()?;
    Ok(Conn { session, sftp })
}
/// Runs `op` on the session. If the connection had died (or never came up),
/// reconnects and runs it once more, provided `retry_ok` says that is safe.
fn with_sftp<T>(
    conn: &mut Result<Conn>,
    p: &Profile,
    pass: &str,
    retry_ok: impl Fn() -> bool,
    op: impl Fn(&Sftp) -> Result<T>,
) -> Result<T> {
    let first = match conn {
        Ok(c) => op(&c.sftp),
        Err(e) => Err(anyhow::anyhow!("{e:#}")),
    };
    match first {
        Err(e) if (conn.is_err() || connection_lost(&e)) && retry_ok() => {
            *conn = open_sftp(p, pass);
            match conn {
                Ok(c) => op(&c.sftp),
                Err(re) => Err(anyhow::anyhow!(
                    "Connection lost ({e}); reconnect failed: {re:#}"
                )),
            }
        }
        other => other,
    }
}
/// Runs directory listings on their own SFTP session until the channel
/// closes or the tab disconnects.
fn worker(
    p: &Profile,
    pass: &str,
    work: Receiver<Work>,
    files: &async_channel::Sender<Event>,
    cancelled: &AtomicBool,
) {
    let mut conn = open_sftp(p, pass);
    if let Err(ref e) = conn {
        let _ = files.send_blocking(Event::Error(format!("SFTP: {e:#}")));
    }
    loop {
        let cmd = match work.recv_timeout(Duration::from_secs(KEEPALIVE_SECS.into())) {
            Ok(cmd) => cmd,
            Err(RecvTimeoutError::Timeout) => {
                if cancelled.load(Ordering::Acquire) {
                    break;
                }
                if let Ok(c) = &conn {
                    // A failure here surfaces, and is repaired, on the next operation.
                    let _ = c.session.keepalive_send();
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        if cancelled.load(Ordering::Acquire) {
            break;
        }
        match cmd {
            Work::List(path, branch) => {
                let list = with_sftp(
                    &mut conn,
                    p,
                    pass,
                    || true,
                    |s| {
                        let path = s.realpath(&path)?;
                        let entries = s
                            .readdir(&path)?
                            .into_iter()
                            .filter(|(_, s)| s.is_dir() || s.is_file())
                            .map(|(path, s)| Entry {
                                path,
                                dir: s.is_dir(),
                            })
                            .collect();
                        Ok(Event::Listing(path, entries, branch))
                    },
                );
                let _ = files.send_blocking(list.unwrap_or_else(|e| Event::Error(e.to_string())));
            }
            other => job(other, &mut conn, p, pass, files, cancelled),
        }
    }
}
/// Idle SFTP connections. A new job takes one if it can, so it usually
/// starts without a handshake; it hands it back when it finishes.
type Pool = Arc<Mutex<Vec<Conn>>>;
/// Idle connections kept beyond this are closed.
const POOL_MAX: usize = 4;
/// Starts every transfer and delete the moment it arrives, each on its own
/// thread and SFTP connection, so nothing ever waits in a queue.
fn dispatch(
    p: Profile,
    pass: String,
    work: Receiver<Work>,
    files: async_channel::Sender<Event>,
    cancelled: Arc<AtomicBool>,
) {
    let pool = Pool::default();
    loop {
        match work.recv_timeout(Duration::from_secs(KEEPALIVE_SECS.into())) {
            Ok(cmd) => {
                if cancelled.load(Ordering::Acquire) {
                    break;
                }
                let (p, pass, files, cancelled, pool) = (
                    p.clone(),
                    pass.clone(),
                    files.clone(),
                    cancelled.clone(),
                    pool.clone(),
                );
                thread::spawn(move || {
                    let needs_sftp = !matches!(cmd, Work::Delete { local: true, .. });
                    if !needs_sftp {
                        let mut none = Err(anyhow::anyhow!("Not connected"));
                        return job(cmd, &mut none, &p, &pass, &files, &cancelled);
                    }
                    let idle = pool.lock().unwrap().pop();
                    let mut conn = idle.map(Ok).unwrap_or_else(|| open_sftp(&p, &pass));
                    job(cmd, &mut conn, &p, &pass, &files, &cancelled);
                    if let Ok(c) = conn
                        && !cancelled.load(Ordering::Acquire)
                    {
                        let mut idle = pool.lock().unwrap();
                        if idle.len() < POOL_MAX {
                            idle.push(c)
                        }
                    }
                });
            }
            Err(RecvTimeoutError::Timeout) => {
                if cancelled.load(Ordering::Acquire) {
                    break;
                }
                for c in pool.lock().unwrap().iter() {
                    // A dead connection is repaired by the next job that takes it.
                    let _ = c.session.keepalive_send();
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}
/// Runs one transfer or delete and reports how it went.
fn job(
    cmd: Work,
    conn: &mut Result<Conn>,
    p: &Profile,
    pass: &str,
    files: &async_channel::Sender<Event>,
    cancelled: &AtomicBool,
) {
    match cmd {
        Work::List(..) => unreachable!("listings run on the browse worker"),
        Work::Copy {
            id,
            upload,
            src,
            dst,
        } => {
            let _ = files.send_blocking(Event::Job(id, "Transferring".into(), false));
            // Bytes safely at the destination, whether the remote file holds
            // this upload, and the download's temporary file: all survive a
            // reconnect, so the next try carries on rather than starting over.
            // A failed upload's partial file stays, so the next upload of the
            // same file resumes it.
            let done = Cell::new(0u64);
            let ours = Cell::new(false);
            let mut tmp = None;
            let report = |done, total, rate| {
                let _ = files.send_blocking(Event::Progress(id, done, total, rate));
            };
            let (mut tries, mut resumed_at) = (0, 0);
            let res = loop {
                let attempt = match conn {
                    Ok(c) if upload => put(&c.sftp, &src, &dst, &ours, &done, cancelled, &report),
                    Ok(c) => get(&c.sftp, &src, &dst, &mut tmp, &done, cancelled, &report),
                    Err(e) => Err(anyhow::anyhow!("{e:#}")),
                };
                match attempt {
                    Err(e) if !cancelled.load(Ordering::Acquire) && conn_lost(conn, &e) => {
                        if done.get() > resumed_at {
                            (tries, resumed_at) = (0, done.get());
                        }
                        if tries == RESUMES {
                            break Err(e.context("Connection lost"));
                        }
                        tries += 1;
                        let _ = files.send_blocking(Event::Job(
                            id,
                            format!("Reconnecting ({tries}/{RESUMES}) · {e}"),
                            false,
                        ));
                        *conn = Err(anyhow::anyhow!("Connection lost"));
                        thread::sleep(Duration::from_secs(1 << (tries - 1)));
                        *conn = open_sftp(p, pass);
                        if conn.is_ok() {
                            let _ =
                                files.send_blocking(Event::Job(id, "Transferring".into(), false));
                        }
                    }
                    other => break other,
                }
            };
            let _ = files.send_blocking(Event::Job(
                id,
                res.map(|_| "Complete".into())
                    .unwrap_or_else(|e| format!("Failed · {e:#}")),
                true,
            ));
        }
        Work::Delete {
            id,
            local,
            path,
            dir,
        } => {
            let _ = files.send_blocking(Event::Job(id, "Deleting".into(), false));
            let res = if local {
                if dir {
                    fs::remove_dir_all(&path)
                } else {
                    fs::remove_file(&path)
                }
                .map_err(anyhow::Error::from)
            } else {
                with_sftp(conn, p, pass, || true, |s| remove(s, &path, dir))
            };
            let _ = files.send_blocking(Event::Job(
                id,
                res.map(|_| "Deleted".into())
                    .unwrap_or_else(|e| format!("Failed · {e:#}")),
                true,
            ));
        }
    }
}
type Report<'a> = &'a dyn Fn(u64, u64, f64);
/// Uploads `src` to `dst`, carrying on from whatever part of it is already
/// there: from an earlier try in this job, or a previous upload that broke
/// off. `ours` is set once `dst` is known to hold the start of `src`.
fn put(
    s: &Sftp,
    src: &Path,
    dst: &Path,
    ours: &Cell<bool>,
    done: &Cell<u64>,
    cancelled: &AtomicBool,
    report: Report,
) -> Result<()> {
    let mut input = fs::File::open(src)?;
    let total = input.metadata()?.len();
    if !ours.get() {
        match s.open_mode(
            dst,
            OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUSIVE,
            0o600,
            OpenType::File,
        ) {
            Ok(mut out) => {
                ours.set(true);
                transfer(&mut input, &mut out, done, total, cancelled, report)?;
                return Ok(out.close()?);
            }
            Err(e) => {
                // Usually this file's own partial upload. Carry on from its
                // end, but only if it really is the start of `src`.
                let stat = s.stat(dst).map_err(|_| e)?;
                let size = stat.size.unwrap_or(0);
                ensure!(
                    stat.is_file() && size <= total && same_bytes(s, dst, &mut input, size)?,
                    "A different file with this name is already on the server"
                );
                ours.set(true);
                done.set(size);
            }
        }
    }
    // `done` counts only bytes the server acknowledged, so they are in the
    // file; the file's size may include writes that never finished.
    let at = done.get().min(s.stat(dst)?.size.unwrap_or(0));
    let mut out = s.open_mode(dst, OpenFlags::WRITE, 0o600, OpenType::File)?;
    out.seek(SeekFrom::Start(at))?;
    input.seek(SeekFrom::Start(at))?;
    done.set(at);
    transfer(&mut input, &mut out, done, total, cancelled, report)?;
    Ok(out.close()?)
}
/// Whether the first `size` bytes of remote `dst` are the first `size` bytes
/// of `local`, judged by the first and last megabyte of them.
fn same_bytes(s: &Sftp, dst: &Path, local: &mut fs::File, size: u64) -> Result<bool> {
    const CHECK: u64 = 1 << 20;
    let mut remote = s.open(dst)?;
    for at in [0, size.saturating_sub(CHECK)] {
        let len = CHECK.min(size - at) as usize;
        let (mut a, mut b) = (vec![0; len], vec![0; len]);
        remote.seek(SeekFrom::Start(at))?;
        remote.read_exact(&mut a)?;
        local.seek(SeekFrom::Start(at))?;
        local.read_exact(&mut b)?;
        if a != b {
            return Ok(false);
        }
    }
    Ok(true)
}
/// Downloads `src` into a temporary file beside `dst`, then moves it into
/// place. A later call carries on with the same temporary file.
fn get(
    s: &Sftp,
    src: &Path,
    dst: &Path,
    tmp: &mut Option<tempfile::NamedTempFile>,
    done: &Cell<u64>,
    cancelled: &AtomicBool,
    report: Report,
) -> Result<()> {
    let mut input = s.open(src)?;
    let total = input.stat()?.size.unwrap_or(0);
    if tmp.is_none() {
        let dir = dst.parent().context("Invalid destination")?;
        *tmp = Some(tempfile::NamedTempFile::new_in(dir)?);
    }
    let out = tmp.as_mut().expect("just created");
    let at = done.get();
    out.as_file().set_len(at)?;
    out.seek(SeekFrom::Start(at))?;
    input.seek(SeekFrom::Start(at))?;
    transfer(&mut input, out, done, total, cancelled, report)?;
    tmp.take().expect("just used").persist_noclobber(dst)?;
    Ok(())
}

/// Deletes a remote file, or a folder and everything in it. Symlinks are
/// removed, never followed: `readdir` reports their own type, not the target's.
fn remove(s: &Sftp, path: &Path, dir: bool) -> Result<()> {
    if !dir {
        return Ok(s.unlink(path)?);
    }
    for (child, stat) in s.readdir(path)? {
        if stat.is_dir() {
            remove(s, &child, true)?
        } else {
            s.unlink(&child)?
        }
    }
    Ok(s.rmdir(path)?)
}

/// Bytes a transfer keeps moving at once. libssh2 pipelines SFTP requests
/// only within the buffer it is handed, then waits for the server to answer,
/// so speed tops out near this much per round trip: 64 KB allows about
/// 1 MB/s to a server 60 ms away. The SSH window (2 MB) caps it in practice.
const IN_FLIGHT: usize = 4 << 20;
/// Copies `input` to `out`, counting into `done` (which already holds what
/// earlier tries copied) and reporting progress at most ten times a second.
///
/// Data waits in `buf[start..end]` until `out` takes it, and `out` is always
/// handed all of it, so libssh2 keeps the link busy and gets back exactly the
/// bytes it has not yet confirmed. For an upload, `done` therefore counts
/// only bytes the server acknowledged.
fn transfer(
    input: &mut impl Read,
    out: &mut impl Write,
    done: &Cell<u64>,
    total: u64,
    cancelled: &AtomicBool,
    report: Report,
) -> io::Result<()> {
    let mut buf = vec![0u8; IN_FLIGHT];
    let (mut start, mut end, mut eof) = (0, 0, false);
    let began = Instant::now();
    let mut last = began;
    let from = done.get();
    report(from, total.max(from), 0.0);
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Err(io::Error::other("Transfer interrupted"));
        }
        // Make room once half the buffer is spent, so each byte is moved at
        // most once rather than on every acknowledgement.
        if start >= IN_FLIGHT / 2 {
            buf.copy_within(start..end, 0);
            (start, end) = (0, end - start);
        }
        if !eof && end < IN_FLIGHT {
            match input.read(&mut buf[end..])? {
                0 => eof = true,
                n => end += n,
            }
        }
        if start == end {
            if eof {
                return out.flush();
            }
            continue;
        }
        let n = out.write(&buf[start..end])?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        start += n;
        if start == end {
            (start, end) = (0, 0);
        }
        done.set(done.get() + n as u64);
        let now = Instant::now();
        if now.duration_since(last) >= Duration::from_millis(100) {
            last = now;
            let (done, secs) = (done.get(), now.duration_since(began).as_secs_f64());
            report(done, total.max(done), (done - from) as f64 / secs);
        }
    }
}
