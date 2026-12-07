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
    s.set_timeout(60_000);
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
    pub size: Option<u64>,
    pub modified: Option<i64>,
}
pub fn is_dotfile(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|n| n.to_string_lossy().starts_with('.'))
}
pub enum Work {
    List(PathBuf, bool),
    Copy {
        id: usize,
        upload: bool,
        src: PathBuf,
        dst: PathBuf,
        cancel: Arc<AtomicBool>,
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
/// Marks an error that originated on the local machine (local file I/O or
/// destination validation) so retry logic never mistakes it for a dropped SSH
/// connection.
#[derive(Debug)]
struct LocalError(anyhow::Error);
impl std::fmt::Display for LocalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.0)
    }
}
impl std::error::Error for LocalError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}
fn local_err(e: impl Into<anyhow::Error>) -> anyhow::Error {
    anyhow::Error::new(LocalError(e.into()))
}
/// Wraps a local `Read`/`Write` handle so non-`EINTR` errors are tagged as
/// [`LocalError`] while preserving `ErrorKind::Interrupted` for retries.
struct LocalIo<'a, T>(&'a mut T);
impl<T: Read> Read for LocalIo<'_, T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf).map_err(|e| {
            if e.kind() == io::ErrorKind::Interrupted {
                e
            } else {
                io::Error::new(e.kind(), LocalError(e.into()))
            }
        })
    }
}
impl<T: Write> Write for LocalIo<'_, T> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf).map_err(|e| {
            if e.kind() == io::ErrorKind::Interrupted {
                e
            } else {
                io::Error::new(e.kind(), LocalError(e.into()))
            }
        })
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush().map_err(|e| {
            if e.kind() == io::ErrorKind::Interrupted {
                e
            } else {
                io::Error::new(e.kind(), LocalError(e.into()))
            }
        })
    }
}

/// libssh2 errors that mean the connection itself is gone, so reconnecting
/// can help: socket send/recv/disconnect, timeouts, closed/failed channel,
/// bad socket.
const CONNECTION_LOST: [i32; 9] = [-7, -9, -13, -21, -26, -27, -30, -43, -45];
/// SFTP subsystem codes for no connection / connection lost.
const SFTP_CONNECTION_LOST: [i32; 2] = [6, 7];
fn lost_code(e: &ssh2::Error) -> bool {
    match e.code() {
        ErrorCode::Session(n) => CONNECTION_LOST.contains(&n),
        ErrorCode::SFTP(n) => SFTP_CONNECTION_LOST.contains(&n),
    }
}
fn is_local_error(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.is::<LocalError>())
}
fn connection_lost(e: &anyhow::Error) -> bool {
    if is_local_error(e) {
        return false;
    }
    e.chain().any(|c| {
        c.downcast_ref::<ssh2::Error>().is_some_and(lost_code)
            || c.downcast_ref::<io::Error>().is_some_and(|io| {
                matches!(
                    io.kind(),
                    io::ErrorKind::TimedOut
                        | io::ErrorKind::BrokenPipe
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::UnexpectedEof
                )
            })
    })
}
/// Whether `e` means `conn` is gone. File reads and writes turn libssh2
/// errors into plain `io::Error`s and drop the code, so the session's own
/// last error is checked too — unless `e` originated locally.
fn conn_lost(conn: &Result<Conn>, e: &anyhow::Error) -> bool {
    if is_local_error(e) {
        return false;
    }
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
                            .filter(|(p, s)| (s.is_dir() || s.is_file()) && !is_dotfile(p))
                            .map(|(path, s)| Entry {
                                path,
                                dir: s.is_dir(),
                                size: (!s.is_dir()).then_some(s.size).flatten(),
                                modified: s.mtime.and_then(|t| i64::try_from(t).ok()),
                            })
                            .collect();
                        Ok(Event::Listing(path, entries, branch))
                    },
                );
                let _ = files.send_blocking(list.unwrap_or_else(|e| Event::Error(e.to_string())));
            }
            other => {
                let _ = job(other, &mut conn, false, p, pass, files, cancelled);
            }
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
                        let _ = job(cmd, &mut none, false, &p, &pass, &files, &cancelled);
                        return;
                    }
                    let idle = pool.lock().unwrap().pop();
                    let from_pool = idle.is_some();
                    let mut conn = idle.map(Ok).unwrap_or_else(|| open_sftp(&p, &pass));
                    let healthy = job(cmd, &mut conn, from_pool, &p, &pass, &files, &cancelled);
                    if healthy
                        && let Ok(c) = conn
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
/// Runs one transfer or delete and reports how it went. Returns whether `conn`
/// is healthy enough to return to the idle connection pool.
fn job(
    cmd: Work,
    conn: &mut Result<Conn>,
    from_pool: bool,
    p: &Profile,
    pass: &str,
    files: &async_channel::Sender<Event>,
    cancelled: &AtomicBool,
) -> bool {
    match cmd {
        Work::List(..) => unreachable!("listings run on the browse worker"),
        Work::Copy {
            id,
            upload,
            src,
            dst,
            cancel,
        } => {
            let is_cancelled =
                || cancelled.load(Ordering::Acquire) || cancel.load(Ordering::Acquire);
            if is_cancelled() {
                let msg = if cancel.load(Ordering::Acquire) {
                    "Cancelled"
                } else {
                    "Interrupted"
                };
                let _ = files.send_blocking(Event::Job(id, msg.into(), true));
                return true;
            }
            let _ = files.send_blocking(Event::Job(id, "Transferring".into(), false));
            // Bytes safely at the destination, upload staging state, and the
            // download's temporary file all survive a reconnect so the next try
            // carries on rather than starting over.
            let done = Cell::new(0u64);
            let mut upload_state = UploadState::default();
            let mut tmp = None;
            let report = |done, total, rate| {
                let _ = files.send_blocking(Event::Progress(id, done, total, rate));
            };
            let mut stale_pool = from_pool;
            let (mut tries, mut resumed_at) = (0, 0);
            let res = loop {
                if is_cancelled() {
                    break Err(anyhow::anyhow!("Transfer cancelled"));
                }
                let attempt = match conn {
                    Ok(c) if upload => {
                        let fs = SftpFs(c);
                        put(
                            &fs,
                            &src,
                            &dst,
                            &mut upload_state,
                            &done,
                            &is_cancelled,
                            &report,
                        )
                    }
                    Ok(c) => {
                        let fs = SftpFs(c);
                        get(&fs, &src, &dst, &mut tmp, &done, &is_cancelled, &report)
                    }
                    Err(e) => Err(anyhow::anyhow!("{e:#}")),
                };
                match attempt {
                    Err(e) if !is_cancelled() && conn_lost(conn, &e) => {
                        if stale_pool && done.get() == 0 {
                            stale_pool = false;
                            *conn = open_sftp(p, pass);
                            continue;
                        }
                        stale_pool = false;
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
                        let wait = Duration::from_secs(1 << (tries - 1));
                        let deadline = Instant::now() + wait;
                        while Instant::now() < deadline {
                            if is_cancelled() {
                                break;
                            }
                            thread::sleep(Duration::from_millis(50));
                        }
                        if is_cancelled() {
                            break Err(anyhow::anyhow!("Transfer cancelled"));
                        }
                        *conn = open_sftp(p, pass);
                        if conn.is_ok() {
                            let _ =
                                files.send_blocking(Event::Job(id, "Transferring".into(), false));
                        }
                    }
                    other => break other,
                }
            };
            let user_cancelled = cancel.load(Ordering::Acquire);
            // If the user explicitly cancelled an upload, remove the `.part`
            // staging file so we don't leave clutter on the server.
            if user_cancelled
                && upload
                && let Some(part) = &upload_state.part
                && let Ok(c) = conn
            {
                let _ = c.sftp.unlink(part);
            }
            let ok = res.is_ok();
            let status = if ok {
                "Complete".into()
            } else if user_cancelled {
                "Cancelled".into()
            } else {
                format!("Failed · {:#}", res.unwrap_err())
            };
            let _ = files.send_blocking(Event::Job(id, status, true));
            ok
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
            let ok = res.is_ok();
            let _ = files.send_blocking(Event::Job(
                id,
                res.map(|_| "Deleted".into())
                    .unwrap_or_else(|e| format!("Failed · {e:#}")),
                true,
            ));
            ok
        }
    }
}
type Report<'a> = &'a dyn Fn(u64, u64, f64);
type Cancelled<'a> = &'a dyn Fn() -> bool;

struct RemoteStat {
    size: Option<u64>,
    perm: Option<u32>,
    is_dir: bool,
    is_file: bool,
}
impl From<ssh2::FileStat> for RemoteStat {
    fn from(s: ssh2::FileStat) -> Self {
        Self {
            size: s.size,
            perm: s.perm,
            is_dir: s.is_dir(),
            is_file: s.is_file(),
        }
    }
}

trait RemoteFile: Read + Write + Seek {
    fn stat(&mut self) -> Result<RemoteStat>;
    fn close(self) -> Result<()>;
}

trait RemoteFs {
    type File: RemoteFile;
    fn open(&self, path: &Path) -> Result<Self::File>;
    fn open_mode(&self, path: &Path, flags: OpenFlags, mode: i32) -> Result<Self::File>;
    fn stat(&self, path: &Path) -> Result<RemoteStat>;
    fn lstat(&self, path: &Path) -> Result<RemoteStat>;
    fn rename(&self, src: &Path, dst: &Path) -> Result<()>;
    fn unlink(&self, path: &Path) -> Result<()>;
}

struct SftpFs<'a>(&'a Conn);
struct SftpFile<'a> {
    file: ssh2::File,
    session: &'a Session,
}
impl SftpFile<'_> {
    /// Captures a libssh2 transport error before `ssh2::File::drop` can
    /// overwrite `last_session_error` when closing the handle on unwind.
    fn wrap_io(&self, err: io::Error) -> io::Error {
        if let Some(ssh_err) = ssh2::Error::last_session_error(self.session)
            && lost_code(&ssh_err)
        {
            return io::Error::new(err.kind(), ssh_err);
        }
        err
    }
}
impl Read for SftpFile<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.file.read(buf).map_err(|e| self.wrap_io(e))
    }
}
impl Write for SftpFile<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file.write(buf).map_err(|e| self.wrap_io(e))
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush().map_err(|e| self.wrap_io(e))
    }
}
impl Seek for SftpFile<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }
}
impl RemoteFile for SftpFile<'_> {
    fn stat(&mut self) -> Result<RemoteStat> {
        Ok(self.file.stat()?.into())
    }
    fn close(mut self) -> Result<()> {
        Ok(self.file.close()?)
    }
}
impl<'a> RemoteFs for SftpFs<'a> {
    type File = SftpFile<'a>;
    fn open(&self, path: &Path) -> Result<Self::File> {
        Ok(SftpFile {
            file: self.0.sftp.open(path)?,
            session: &self.0.session,
        })
    }
    fn open_mode(&self, path: &Path, flags: OpenFlags, mode: i32) -> Result<Self::File> {
        Ok(SftpFile {
            file: self.0.sftp.open_mode(path, flags, mode, OpenType::File)?,
            session: &self.0.session,
        })
    }
    fn stat(&self, path: &Path) -> Result<RemoteStat> {
        Ok(self.0.sftp.stat(path)?.into())
    }
    fn lstat(&self, path: &Path) -> Result<RemoteStat> {
        Ok(self.0.sftp.lstat(path)?.into())
    }
    fn rename(&self, src: &Path, dst: &Path) -> Result<()> {
        Ok(self.0.sftp.rename(src, dst, None)?)
    }
    fn unlink(&self, path: &Path) -> Result<()> {
        Ok(self.0.sftp.unlink(path)?)
    }
}

#[derive(Default)]
struct UploadState {
    /// Staging file beside `dst` (`None` if writing directly to `dst`).
    part: Option<PathBuf>,
    /// True once `part` (or `dst`) has been created/validated for this upload.
    ours: bool,
}

fn staging_path(dst: &Path) -> Option<PathBuf> {
    let name = dst.file_name()?.to_string_lossy();
    let part = format!(".{name}.ssh-buddy.part");
    Some(match dst.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(part),
        _ => PathBuf::from(part),
    })
}

fn is_sftp_code(e: &anyhow::Error, code: i32) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<ssh2::Error>()
            .is_some_and(|se| se.code() == ErrorCode::SFTP(code))
    })
}

/// Moves `part` onto `dst`, falling back to `unlink` + `rename` when an SFTP v3
/// server (like OpenSSH) refuses to overwrite an existing destination.
fn replace_remote(s: &impl RemoteFs, part: &Path, dst: &Path) -> Result<()> {
    match s.rename(part, dst) {
        Ok(()) => Ok(()),
        Err(first_err) => {
            if connection_lost(&first_err) {
                return Err(first_err);
            }
            match s.lstat(dst) {
                Ok(st) if !st.is_dir => {
                    s.unlink(dst)?;
                    s.rename(part, dst)?;
                    Ok(())
                }
                _ => Err(first_err),
            }
        }
    }
}

/// Uploads `src` to `dst` via a staging `.part` file so `dst` is never left
/// half-written, resuming matching partial uploads and cleanly replacing any
/// existing file at `dst`.
fn put(
    s: &impl RemoteFs,
    src: &Path,
    dst: &Path,
    state: &mut UploadState,
    done: &Cell<u64>,
    cancelled: Cancelled,
    report: Report,
) -> Result<()> {
    let mut input = fs::File::open(src).map_err(local_err)?;
    let total = input.metadata().map_err(local_err)?.len();
    let existing = match s.stat(dst) {
        Ok(st) => {
            if st.is_dir {
                bail!("A folder with this name already exists on the server");
            }
            Some(st)
        }
        Err(e) if connection_lost(&e) => return Err(e),
        Err(_) => None,
    };
    let mode = existing
        .as_ref()
        .and_then(|st| st.perm)
        .map(|p| (p & 0o7777) as i32)
        .unwrap_or(0o644);

    if !state.ours {
        if let Some(part) = staging_path(dst) {
            let resume_size = match s.stat(&part) {
                Ok(st) if st.is_file => {
                    let size = st.size.unwrap_or(0);
                    if size > 0 && size < total && same_prefix(s, &part, &mut input, size)? {
                        Some(size)
                    } else {
                        None
                    }
                }
                Err(e) if connection_lost(&e) => return Err(e),
                _ => None,
            };
            if let Some(size) = resume_size {
                state.part = Some(part);
                state.ours = true;
                done.set(size);
            } else {
                match s.open_mode(
                    &part,
                    OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE,
                    mode,
                ) {
                    Ok(mut out) => {
                        state.part = Some(part.clone());
                        state.ours = true;
                        done.set(0);
                        input.seek(SeekFrom::Start(0)).map_err(local_err)?;
                        transfer(
                            &mut LocalIo(&mut input),
                            &mut out,
                            done,
                            total,
                            cancelled,
                            report,
                        )?;
                        out.close()?;
                        ensure!(!cancelled(), "Transfer cancelled");
                        replace_remote(s, &part, dst)?;
                        return Ok(());
                    }
                    Err(e) if is_sftp_code(&e, 3) && existing.is_some() => {
                        // Parent folder is not writable, but the existing file
                        // itself may be: fall back to direct overwrite.
                        let mut out =
                            s.open_mode(dst, OpenFlags::WRITE | OpenFlags::TRUNCATE, mode)?;
                        state.part = None;
                        state.ours = true;
                        done.set(0);
                        input.seek(SeekFrom::Start(0)).map_err(local_err)?;
                        transfer(
                            &mut LocalIo(&mut input),
                            &mut out,
                            done,
                            total,
                            cancelled,
                            report,
                        )?;
                        return out.close();
                    }
                    Err(e) => return Err(e),
                }
            }
        } else {
            let mut out = s.open_mode(
                dst,
                OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE,
                mode,
            )?;
            state.part = None;
            state.ours = true;
            done.set(0);
            transfer(
                &mut LocalIo(&mut input),
                &mut out,
                done,
                total,
                cancelled,
                report,
            )?;
            return out.close();
        }
    }

    // Resume path (after a reconnect or from an existing `.part` file).
    let target = state.part.as_deref().unwrap_or(dst);
    let remote_size = match s.stat(target) {
        Ok(st) => st.size.unwrap_or(0),
        Err(e)
            if state.part.is_some()
                && is_sftp_code(&e, 2)
                && done.get() == total
                && existing.as_ref().and_then(|st| st.size) == Some(total) =>
        {
            // A previous attempt finished renaming `part` into `dst` right
            // before the connection dropped.
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    let at = done.get().min(remote_size);
    let mut out = s.open_mode(target, OpenFlags::WRITE, mode)?;
    out.seek(SeekFrom::Start(at))?;
    input.seek(SeekFrom::Start(at)).map_err(local_err)?;
    done.set(at);
    transfer(
        &mut LocalIo(&mut input),
        &mut out,
        done,
        total,
        cancelled,
        report,
    )?;
    out.close()?;
    ensure!(!cancelled(), "Transfer cancelled");
    if let Some(part) = &state.part {
        replace_remote(s, part, dst)?;
    }
    Ok(())
}

/// Whether an existing `.part` file of length `size` (< `total`) matches the
/// head, middle, and tail of `local[..size]`.
fn same_prefix(s: &impl RemoteFs, part: &Path, local: &mut fs::File, size: u64) -> Result<bool> {
    const CHECK: u64 = 64 << 10;
    let mut remote = s.open(part)?;
    let offsets = [
        0,
        (size / 2).saturating_sub(CHECK / 2),
        size.saturating_sub(CHECK),
    ];
    let mut checked_up_to = 0u64;
    for at in offsets {
        if at < checked_up_to && at.saturating_add(CHECK) <= checked_up_to {
            continue;
        }
        let len = CHECK.min(size - at) as usize;
        if len == 0 {
            continue;
        }
        let (mut a, mut b) = (vec![0; len], vec![0; len]);
        remote.seek(SeekFrom::Start(at))?;
        remote.read_exact(&mut a)?;
        local.seek(SeekFrom::Start(at)).map_err(local_err)?;
        local.read_exact(&mut b).map_err(local_err)?;
        if a != b {
            return Ok(false);
        }
        checked_up_to = at + len as u64;
    }
    Ok(true)
}

/// Atomically replaces `dst` with `temp_path`, retrying briefly on Windows
/// sharing violations (e.g. Explorer or antivirus scanning the freshly closed
/// temporary file).
fn persist_replace(mut temp_path: tempfile::TempPath, dst: &Path) -> Result<()> {
    const RETRIES: usize = 10;
    for attempt in 0..=RETRIES {
        match temp_path.persist(dst) {
            Ok(()) => return Ok(()),
            Err(err) => {
                let transient = err.error.kind() == io::ErrorKind::PermissionDenied
                    || matches!(err.error.raw_os_error(), Some(5 | 32));
                if transient && attempt < RETRIES {
                    temp_path = err.path;
                    thread::sleep(Duration::from_millis(25 * (attempt as u64 + 1)));
                    continue;
                }
                return Err(err.error).with_context(|| {
                    if transient {
                        format!(
                            "Cannot replace {} (it may be open in another program)",
                            dst.display()
                        )
                    } else {
                        format!("Cannot save {}", dst.display())
                    }
                });
            }
        }
    }
    unreachable!()
}

/// Downloads `src` into a temporary file beside `dst`, then atomically moves it
/// into place (replacing any existing file at `dst`). A later call carries on
/// with the same temporary file.
fn get(
    s: &impl RemoteFs,
    src: &Path,
    dst: &Path,
    tmp: &mut Option<tempfile::NamedTempFile>,
    done: &Cell<u64>,
    cancelled: Cancelled,
    report: Report,
) -> Result<()> {
    if dst.is_dir() {
        return Err(local_err(anyhow::anyhow!(
            "A folder with this name already exists"
        )));
    }
    let mut input = s.open(src)?;
    let total = input.stat()?.size.unwrap_or(0);
    if tmp.is_none() {
        let dir = match dst.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        *tmp = Some(tempfile::NamedTempFile::new_in(dir).map_err(local_err)?);
    }
    let out = tmp.as_mut().expect("just created");
    let at = done.get();
    out.as_file().set_len(at).map_err(local_err)?;
    out.seek(SeekFrom::Start(at)).map_err(local_err)?;
    input.seek(SeekFrom::Start(at))?;
    transfer(
        &mut input,
        &mut LocalIo(out),
        done,
        total,
        cancelled,
        report,
    )?;
    ensure!(!cancelled(), "Transfer cancelled");
    out.flush().map_err(local_err)?;
    // Close our file handle before renaming so Windows does not collide with
    // open handles or antivirus scanners during MoveFileExW.
    let temp_path = tmp.take().expect("just used").into_temp_path();
    persist_replace(temp_path, dst).map_err(local_err)?;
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
/// 1 MB/s to a server 60 ms away. Matches the 2 MB SSH channel window.
const IN_FLIGHT: usize = 2 << 20;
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
    cancelled: Cancelled,
    report: Report,
) -> io::Result<()> {
    let mut buf = vec![0u8; IN_FLIGHT];
    let (mut start, mut end, mut eof) = (0, 0, false);
    let began = Instant::now();
    let mut last = began;
    let from = done.get();
    report(from, total.max(from), 0.0);
    loop {
        if cancelled() {
            return Err(io::Error::other("Transfer interrupted"));
        }
        // Make room once half the buffer is spent, so each byte is moved at
        // most once rather than on every acknowledgement.
        if start >= IN_FLIGHT / 2 {
            buf.copy_within(start..end, 0);
            (start, end) = (0, end - start);
        }
        if !eof && end < IN_FLIGHT {
            match input.read(&mut buf[end..]) {
                Ok(0) => eof = true,
                Ok(n) => end += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        if start == end {
            if eof {
                loop {
                    match out.flush() {
                        Ok(()) => break,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(e),
                    }
                }
                let current = done.get();
                let secs = began.elapsed().as_secs_f64();
                let rate = if secs > 0.0 {
                    (current - from) as f64 / secs
                } else {
                    0.0
                };
                report(current, total.max(current), rate);
                return Ok(());
            }
            continue;
        }
        let n = match out.write(&buf[start..end]) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        start += n;
        if start == end {
            (start, end) = (0, 0);
        }
        done.set(done.get() + n as u64);
        let now = Instant::now();
        if now.duration_since(last) >= Duration::from_millis(100) {
            last = now;
            let current = done.get();
            let secs = now.duration_since(began).as_secs_f64();
            let rate = if secs > 0.0 {
                (current - from) as f64 / secs
            } else {
                0.0
            };
            report(current, total.max(current), rate);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// Local-directory fake SFTP server that enforces OpenSSH SFTP v3 semantics
    /// (including `rename` failing if the destination already exists) and can
    /// inject mid-transfer disconnects after a byte budget.
    struct FakeSftp {
        root: tempfile::TempDir,
        fail_after: Option<Arc<AtomicUsize>>,
        openssh_v3_rename: bool,
    }

    impl FakeSftp {
        fn new() -> Self {
            Self {
                root: tempfile::tempdir().unwrap(),
                fail_after: None,
                openssh_v3_rename: true,
            }
        }
        fn with_disconnect_after(mut self, bytes: usize) -> Self {
            self.fail_after = Some(Arc::new(AtomicUsize::new(bytes)));
            self
        }
        fn resolve(&self, path: &Path) -> PathBuf {
            let rel = path.strip_prefix("/").unwrap_or(path);
            self.root.path().join(rel)
        }
        fn write_remote(&self, path: &Path, data: &[u8]) {
            let full = self.resolve(path);
            if let Some(p) = full.parent() {
                fs::create_dir_all(p).unwrap();
            }
            fs::write(full, data).unwrap();
        }
        fn read_remote(&self, path: &Path) -> Vec<u8> {
            fs::read(self.resolve(path)).unwrap()
        }
        fn exists_remote(&self, path: &Path) -> bool {
            self.resolve(path).exists()
        }
    }

    struct FakeFile {
        file: fs::File,
        fail_after: Option<Arc<AtomicUsize>>,
    }
    impl FakeFile {
        fn consume(&self, n: usize) -> io::Result<()> {
            if let Some(budget) = &self.fail_after {
                let prev = budget.fetch_update(Ordering::AcqRel, Ordering::Acquire, |b| {
                    Some(b.saturating_sub(n))
                });
                if prev.unwrap_or(0) <= n {
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionReset,
                        ssh2::Error::from_errno(ErrorCode::Session(-43)),
                    ));
                }
            }
            Ok(())
        }
    }
    impl Read for FakeFile {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let cap = if let Some(budget) = &self.fail_after {
                let rem = budget.load(Ordering::Acquire);
                if rem == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionReset,
                        ssh2::Error::from_errno(ErrorCode::Session(-43)),
                    ));
                }
                buf.len().min(rem)
            } else {
                buf.len()
            };
            let n = self.file.read(&mut buf[..cap])?;
            if n > 0 {
                let _ = self.consume(n);
            }
            Ok(n)
        }
    }
    impl Write for FakeFile {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let cap = if let Some(budget) = &self.fail_after {
                let rem = budget.load(Ordering::Acquire);
                if rem == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionReset,
                        ssh2::Error::from_errno(ErrorCode::Session(-7)),
                    ));
                }
                buf.len().min(rem)
            } else {
                buf.len()
            };
            let n = self.file.write(&buf[..cap])?;
            if n > 0 {
                let _ = self.consume(n);
            }
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            self.file.flush()
        }
    }
    impl Seek for FakeFile {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.file.seek(pos)
        }
    }
    impl RemoteFile for FakeFile {
        fn stat(&mut self) -> Result<RemoteStat> {
            let m = self.file.metadata()?;
            Ok(RemoteStat {
                size: Some(m.len()),
                perm: Some(0o644),
                is_dir: m.is_dir(),
                is_file: m.is_file(),
            })
        }
        fn close(mut self) -> Result<()> {
            self.file.flush()?;
            Ok(())
        }
    }

    impl RemoteFs for FakeSftp {
        type File = FakeFile;
        fn open(&self, path: &Path) -> Result<Self::File> {
            Ok(FakeFile {
                file: fs::File::open(self.resolve(path))?,
                fail_after: self.fail_after.clone(),
            })
        }
        fn open_mode(&self, path: &Path, flags: OpenFlags, _mode: i32) -> Result<Self::File> {
            let full = self.resolve(path);
            let mut opts = fs::OpenOptions::new();
            opts.read(flags.contains(OpenFlags::READ));
            opts.write(flags.contains(OpenFlags::WRITE));
            opts.truncate(flags.contains(OpenFlags::TRUNCATE));
            if flags.contains(OpenFlags::CREATE) && flags.contains(OpenFlags::EXCLUSIVE) {
                opts.create_new(true);
            } else if flags.contains(OpenFlags::CREATE) {
                opts.create(true);
            }
            let file = opts.open(&full).map_err(|e| {
                if e.kind() == io::ErrorKind::AlreadyExists {
                    anyhow::Error::new(ssh2::Error::from_errno(ErrorCode::SFTP(11)))
                } else {
                    anyhow::Error::from(e)
                }
            })?;
            Ok(FakeFile {
                file,
                fail_after: self.fail_after.clone(),
            })
        }
        fn stat(&self, path: &Path) -> Result<RemoteStat> {
            let m = fs::metadata(self.resolve(path)).map_err(|e| {
                if e.kind() == io::ErrorKind::NotFound {
                    anyhow::Error::new(ssh2::Error::from_errno(ErrorCode::SFTP(2)))
                } else {
                    anyhow::Error::from(e)
                }
            })?;
            Ok(RemoteStat {
                size: Some(m.len()),
                perm: Some(0o644),
                is_dir: m.is_dir(),
                is_file: m.is_file(),
            })
        }
        fn lstat(&self, path: &Path) -> Result<RemoteStat> {
            let m = fs::symlink_metadata(self.resolve(path)).map_err(|e| {
                if e.kind() == io::ErrorKind::NotFound {
                    anyhow::Error::new(ssh2::Error::from_errno(ErrorCode::SFTP(2)))
                } else {
                    anyhow::Error::from(e)
                }
            })?;
            Ok(RemoteStat {
                size: Some(m.len()),
                perm: Some(0o644),
                is_dir: m.is_dir(),
                is_file: m.is_file(),
            })
        }
        fn rename(&self, src: &Path, dst: &Path) -> Result<()> {
            let s = self.resolve(src);
            let d = self.resolve(dst);
            if self.openssh_v3_rename && d.exists() {
                return Err(anyhow::Error::new(ssh2::Error::from_errno(
                    ErrorCode::SFTP(4),
                )));
            }
            fs::rename(s, d)?;
            Ok(())
        }
        fn unlink(&self, path: &Path) -> Result<()> {
            fs::remove_file(self.resolve(path))?;
            Ok(())
        }
    }

    fn noop_report(_: u64, _: u64, _: f64) {}
    fn never_cancelled() -> bool {
        false
    }

    #[test]
    fn download_overwrites_existing_file() {
        let sftp = FakeSftp::new();
        let local_dir = tempfile::tempdir().unwrap();
        let remote_path = Path::new("/data.sql");
        let local_path = local_dir.path().join("data.sql");

        sftp.write_remote(remote_path, b"SELECT 2; -- fresh dump");
        fs::write(&local_path, b"SELECT 1; -- old dump").unwrap();

        let mut tmp = None;
        let done = Cell::new(0);
        get(
            &sftp,
            remote_path,
            &local_path,
            &mut tmp,
            &done,
            &never_cancelled,
            &noop_report,
        )
        .expect("re-downloading over an existing file should succeed");

        assert_eq!(fs::read(&local_path).unwrap(), b"SELECT 2; -- fresh dump");
        assert!(tmp.is_none());
    }

    #[test]
    fn download_fresh_and_zero_byte_files() {
        let sftp = FakeSftp::new();
        let local_dir = tempfile::tempdir().unwrap();

        for (name, content) in [("empty.txt", &b""[..]), ("hello.txt", &b"hello world"[..])] {
            let remote_path = PathBuf::from(format!("/{name}"));
            let local_path = local_dir.path().join(name);
            sftp.write_remote(&remote_path, content);

            let mut tmp = None;
            let done = Cell::new(0);
            get(
                &sftp,
                &remote_path,
                &local_path,
                &mut tmp,
                &done,
                &never_cancelled,
                &noop_report,
            )
            .unwrap();
            assert_eq!(fs::read(&local_path).unwrap(), content);
        }
    }

    #[test]
    fn download_rejects_existing_directory_as_local_error() {
        let sftp = FakeSftp::new();
        let local_dir = tempfile::tempdir().unwrap();
        let remote_path = Path::new("/clash");
        let local_path = local_dir.path().join("clash");

        sftp.write_remote(remote_path, b"file data");
        fs::create_dir(&local_path).unwrap();

        let mut tmp = None;
        let done = Cell::new(0);
        let err = get(
            &sftp,
            remote_path,
            &local_path,
            &mut tmp,
            &done,
            &never_cancelled,
            &noop_report,
        )
        .unwrap_err();
        assert!(is_local_error(&err));
        assert!(!connection_lost(&err));
    }

    #[test]
    fn download_resumes_after_disconnect_and_preserves_existing_file_until_complete() {
        let local_dir = tempfile::tempdir().unwrap();
        let remote_path = Path::new("/data.sql");
        let local_path = local_dir.path().join("data.sql");
        let payload: Vec<u8> = (0..100_000).map(|i| (i % 251) as u8).collect();

        fs::write(&local_path, b"previous good file").unwrap();

        let flaky = FakeSftp::new().with_disconnect_after(32_000);
        flaky.write_remote(remote_path, &payload);

        let mut tmp = None;
        let done = Cell::new(0);

        let err = get(
            &flaky,
            remote_path,
            &local_path,
            &mut tmp,
            &done,
            &never_cancelled,
            &noop_report,
        )
        .unwrap_err();
        assert!(connection_lost(&err));
        assert_eq!(done.get(), 32_000);
        // Existing destination file must remain untouched while incomplete.
        assert_eq!(fs::read(&local_path).unwrap(), b"previous good file");

        // Reconnected session completes the download from byte 32_000.
        let fresh = FakeSftp::new();
        fresh.write_remote(remote_path, &payload);
        get(
            &fresh,
            remote_path,
            &local_path,
            &mut tmp,
            &done,
            &never_cancelled,
            &noop_report,
        )
        .unwrap();
        assert_eq!(fs::read(&local_path).unwrap(), payload);
    }

    #[test]
    fn upload_overwrites_existing_file_with_different_and_smaller_content() {
        let sftp = FakeSftp::new();
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("data.sql");
        let remote_path = Path::new("/data.sql");

        sftp.write_remote(
            remote_path,
            b"very long old server contents that should be replaced",
        );
        fs::write(&local_path, b"short new").unwrap();

        let mut state = UploadState::default();
        let done = Cell::new(0);
        put(
            &sftp,
            &local_path,
            remote_path,
            &mut state,
            &done,
            &never_cancelled,
            &noop_report,
        )
        .expect("uploading over an existing remote file should succeed");

        assert_eq!(sftp.read_remote(remote_path), b"short new");
        assert!(!sftp.exists_remote(&staging_path(remote_path).unwrap()));
    }

    #[test]
    fn upload_overwrites_same_size_file_with_middle_modification() {
        let sftp = FakeSftp::new();
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("big.bin");
        let remote_path = Path::new("/big.bin");

        let old = vec![b'A'; 3 << 20];
        let mut fresh = old.clone();
        fresh[1_500_000] = b'Z';

        sftp.write_remote(remote_path, &old);
        fs::write(&local_path, &fresh).unwrap();

        let mut state = UploadState::default();
        let done = Cell::new(0);
        put(
            &sftp,
            &local_path,
            remote_path,
            &mut state,
            &done,
            &never_cancelled,
            &noop_report,
        )
        .expect("upload should succeed");

        assert_eq!(sftp.read_remote(remote_path)[1_500_000], b'Z');
        assert!(!sftp.exists_remote(&staging_path(remote_path).unwrap()));
    }

    #[test]
    fn upload_resumes_from_matching_partial_and_restarts_on_stale_partial() {
        let sftp = FakeSftp::new();
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("archive.bin");
        let remote_path = Path::new("/archive.bin");
        let part_path = staging_path(remote_path).unwrap();

        let payload: Vec<u8> = (0..200_000).map(|i| (i % 239) as u8).collect();
        fs::write(&local_path, &payload).unwrap();

        // Matching partial file should resume from its size.
        sftp.write_remote(&part_path, &payload[..90_000]);
        let mut state = UploadState::default();
        let done = Cell::new(0);
        put(
            &sftp,
            &local_path,
            remote_path,
            &mut state,
            &done,
            &never_cancelled,
            &noop_report,
        )
        .unwrap();
        assert_eq!(sftp.read_remote(remote_path), payload);
        assert!(!sftp.exists_remote(&part_path));

        // Stale mismatched partial file should cleanly restart instead of erroring.
        sftp.write_remote(&part_path, &vec![0xFF; 90_000]);
        let mut state = UploadState::default();
        let done = Cell::new(0);
        put(
            &sftp,
            &local_path,
            remote_path,
            &mut state,
            &done,
            &never_cancelled,
            &noop_report,
        )
        .unwrap();
        assert_eq!(sftp.read_remote(remote_path), payload);
        assert!(!sftp.exists_remote(&part_path));
    }

    #[test]
    fn upload_resumes_after_mid_transfer_disconnect() {
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("upload.bin");
        let remote_path = Path::new("/upload.bin");
        let payload: Vec<u8> = (0..120_000).map(|i| (i % 199) as u8).collect();
        fs::write(&local_path, &payload).unwrap();

        let sftp = FakeSftp::new().with_disconnect_after(40_000);
        sftp.write_remote(remote_path, b"old remote file");

        let mut state = UploadState::default();
        let done = Cell::new(0);

        let err = put(
            &sftp,
            &local_path,
            remote_path,
            &mut state,
            &done,
            &never_cancelled,
            &noop_report,
        )
        .unwrap_err();
        assert!(connection_lost(&err));
        assert_eq!(done.get(), 40_000);
        // Existing remote file is still intact while upload is incomplete.
        assert_eq!(sftp.read_remote(remote_path), b"old remote file");

        // Clear disconnect budget to simulate a fresh reconnected session on the same server.
        let resumed = FakeSftp {
            root: sftp.root,
            fail_after: None,
            openssh_v3_rename: true,
        };
        put(
            &resumed,
            &local_path,
            remote_path,
            &mut state,
            &done,
            &never_cancelled,
            &noop_report,
        )
        .unwrap();
        assert_eq!(resumed.read_remote(remote_path), payload);
        assert!(!resumed.exists_remote(&staging_path(remote_path).unwrap()));
    }

    #[test]
    fn upload_rejects_existing_remote_directory() {
        let sftp = FakeSftp::new();
        let local_dir = tempfile::tempdir().unwrap();
        let local_path = local_dir.path().join("folder");
        let remote_path = Path::new("/folder");

        fs::write(&local_path, b"not a folder").unwrap();
        fs::create_dir(sftp.resolve(remote_path)).unwrap();

        let mut state = UploadState::default();
        let done = Cell::new(0);
        let err = put(
            &sftp,
            &local_path,
            remote_path,
            &mut state,
            &done,
            &never_cancelled,
            &noop_report,
        )
        .unwrap_err();
        assert!(!connection_lost(&err));
        assert!(err.to_string().contains("folder"));
    }

    #[test]
    fn transfer_retries_eintr() {
        struct FlakyReader {
            data: Vec<u8>,
            pos: usize,
            interrupted: bool,
        }
        impl Read for FlakyReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if !self.interrupted {
                    self.interrupted = true;
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "EINTR"));
                }
                let rem = &self.data[self.pos..];
                let n = rem.len().min(buf.len()).min(13);
                buf[..n].copy_from_slice(&rem[..n]);
                self.pos += n;
                Ok(n)
            }
        }
        struct FlakyWriter {
            out: Vec<u8>,
            interrupted: bool,
        }
        impl Write for FlakyWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if !self.interrupted {
                    self.interrupted = true;
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "EINTR"));
                }
                let n = buf.len().min(7);
                self.out.extend_from_slice(&buf[..n]);
                Ok(n)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let payload = b"hello world from ssh-buddy transfer test!".to_vec();
        let mut r = FlakyReader {
            data: payload.clone(),
            pos: 0,
            interrupted: false,
        };
        let mut w = FlakyWriter {
            out: vec![],
            interrupted: false,
        };
        let done = Cell::new(0);
        transfer(
            &mut r,
            &mut w,
            &done,
            payload.len() as u64,
            &never_cancelled,
            &noop_report,
        )
        .expect("EINTR should be retried");
        assert_eq!(w.out, payload);
        assert_eq!(done.get(), payload.len() as u64);
    }

    #[test]
    fn download_and_upload_cancel_preserve_existing_files() {
        let sftp = FakeSftp::new();
        let local_dir = tempfile::tempdir().unwrap();
        let remote_path = Path::new("/data.sql");
        let local_path = local_dir.path().join("data.sql");

        sftp.write_remote(remote_path, b"remote payload");
        fs::write(&local_path, b"local payload").unwrap();

        let always_cancelled = || true;

        let mut tmp = None;
        let done = Cell::new(0);
        assert!(
            get(
                &sftp,
                remote_path,
                &local_path,
                &mut tmp,
                &done,
                &always_cancelled,
                &noop_report,
            )
            .is_err()
        );
        assert_eq!(fs::read(&local_path).unwrap(), b"local payload");

        let mut state = UploadState::default();
        let done = Cell::new(0);
        assert!(
            put(
                &sftp,
                &local_path,
                remote_path,
                &mut state,
                &done,
                &always_cancelled,
                &noop_report,
            )
            .is_err()
        );
        assert_eq!(sftp.read_remote(remote_path), b"remote payload");
    }
}
