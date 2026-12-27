//! The live stdio of the containers and execs of `serve docker-api`: what
//! `docker run` in the foreground, `docker run -it`, `docker attach` and
//! `docker exec -it` need besides the buffered routes of [`super::dockerapi`].
//!
//! `docker run` is five calls in a fixed order: `create`, `attach`, `wait`,
//! `start`, and `resize` for a terminal. So the attach comes BEFORE there is a
//! process, and what connects the two is a [`Session`]: made by whichever call
//! names the container first, it holds who is listening, and the start then runs
//! `delonix container start` in the foreground on pipes (or on a pty) that the
//! session reads and writes. The engine's own foreground start does the rest,
//! the log file included, so `docker logs` reads the same as for any other
//! container.
//!
//! A session lives in this server's memory. If the server ends, the container
//! keeps running, but nobody can attach to its stdin or terminal again. That is
//! the price of having no process per container; a container with a restart
//! policy, whose parent must be its supervisor, gets no session for the same
//! reason, and an attach to it follows its log.

use std::collections::HashMap;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::{Arc, LazyLock, Mutex};

use bytes::Bytes;
use delonix_compute::Container;
use delonix_model::records::Status;
use delonix_model::{Error, Result};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, watch};

use super::container::StartIo;
use super::dockerapi::{
    child_error, docker_stream_frame, run_blocking, spawn_claimed, AppState, Claim,
};

/// A mutex whose data stays usable if a holder panicked: everything guarded here
/// is replaced whole, never left half written.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the client asked for at `create` that only `start` acts on.
///
/// Kept on the record, as an annotation, and not in this server's memory: a
/// `docker start` of the same container days later has to find it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct IoSpec {
    pub tty: bool,
    /// `OpenStdin`: the process has a stdin.
    pub stdin: bool,
    /// `StdinOnce`: that stdin ends with the first client that ends its own.
    pub stdin_once: bool,
    /// The client said it will attach.
    pub attach: bool,
    /// `HostConfig.AutoRemove`.
    pub rm: bool,
    /// Rows and columns of the client's terminal at `create`: what a command that
    /// asks at once has to read, since the client's first `resize` comes later.
    pub size: Option<(u16, u16)>,
}

/// A `ConsoleSize`: `[rows, columns]`, and `[0, 0]` for no terminal.
pub(super) fn console_size(v: &serde_json::Value) -> Option<(u16, u16)> {
    let n = |i: usize| v[i].as_u64().and_then(|n| u16::try_from(n).ok());
    Some((n(0)?, n(1)?)).filter(|s| *s != (0, 0))
}

impl IoSpec {
    const ANNOTATION: &'static str = "delonix.io/docker-io";

    pub(super) fn from_config(cfg: &serde_json::Value) -> Self {
        let on = |v: &serde_json::Value| v.as_bool().unwrap_or(false);
        IoSpec {
            tty: on(&cfg["Tty"]),
            stdin: on(&cfg["OpenStdin"]),
            stdin_once: on(&cfg["StdinOnce"]),
            attach: on(&cfg["AttachStdin"]) || on(&cfg["AttachStdout"]) || on(&cfg["AttachStderr"]),
            rm: on(&cfg["HostConfig"]["AutoRemove"]),
            size: console_size(&cfg["HostConfig"]["ConsoleSize"]),
        }
    }

    /// `key=value` for [`super::container::RunOpts::annotations`]; `None` when
    /// there is nothing to remember.
    pub(super) fn annotation(self) -> Option<String> {
        let mut names: Vec<String> = [
            (self.tty, "tty"),
            (self.stdin, "stdin"),
            (self.stdin_once, "stdin-once"),
            (self.attach, "attach"),
            (self.rm, "rm"),
        ]
        .into_iter()
        .filter(|(on, _)| *on)
        .map(|(_, name)| name.to_string())
        .collect();
        if let (true, Some((rows, cols))) = (self.tty, self.size) {
            names.push(format!("size:{rows}x{cols}"));
        }
        (!names.is_empty()).then(|| format!("{}={}", Self::ANNOTATION, names.join(",")))
    }

    pub(super) fn of(c: &Container) -> Self {
        let raw = c.annotations.get(Self::ANNOTATION).map(String::as_str);
        let parts = || raw.unwrap_or("").split(',');
        let has = |name: &str| parts().any(|p| p == name);
        let size = parts().find_map(|p| {
            let (rows, cols) = p.strip_prefix("size:")?.split_once('x')?;
            Some((rows.parse().ok()?, cols.parse().ok()?))
        });
        IoSpec {
            tty: has("tty"),
            stdin: has("stdin"),
            stdin_once: has("stdin-once"),
            attach: has("attach"),
            rm: has("rm"),
            size,
        }
    }

    /// Whether this container's start runs on a [`Session`].
    pub(super) fn wants_session(self, c: &Container) -> bool {
        (self.tty || self.stdin || self.attach) && c.restart_policy.is_none()
    }

    pub(super) fn start_io(self, attached: bool) -> StartIo {
        StartIo {
            attached,
            tty: self.tty,
            stdin: self.stdin,
            rm: self.rm,
        }
    }
}

// ---- a terminal of the server's ----

/// The master of a pty whose other end is a child's stdio, and its size. The
/// size can be set before the child exists: a client may send it first.
#[derive(Default)]
pub(super) struct Pty {
    size: Mutex<(u16, u16)>,
    master: Mutex<Option<OwnedFd>>,
}

impl Pty {
    /// `rows` by `cols`. The child's `SIGWINCH` takes it on to the container.
    pub(super) fn resize(&self, rows: u16, cols: u16) {
        *lock(&self.size) = (rows, cols);
        if let Some(m) = lock(&self.master).as_ref() {
            let ws = winsize(rows, cols);
            // SAFETY: `m` is an open pty master; `TIOCSWINSZ` reads one `winsize`.
            unsafe { libc::ioctl(m.as_raw_fd(), libc::TIOCSWINSZ, &ws) };
        }
    }

    /// Opens the pty, keeps the master and returns it with the slave.
    ///
    /// Both ends are close-on-exec FROM THE MOMENT THEY ARE CREATED, not flagged
    /// a step later. This server is multi-threaded and forks to spawn containers
    /// concurrently; `openpty` returns descriptors WITHOUT `O_CLOEXEC`, and
    /// setting the flag afterwards leaves a window in which another task's
    /// `fork`+`exec` inherits this pty — measured on the merged code, one
    /// container's `exec` saw another's `/dev/ptmx` and `/dev/pts` (145 of
    /// ~11000 concurrent execs). `posix_openpt(O_CLOEXEC)` for the master and an
    /// `O_CLOEXEC` `open` of the slave close the window outright. The slave still
    /// reaches the intended child, because the explicit stdio `dup2` clears the
    /// flag on that child's fds 0/1/2 (`spawn_wired`).
    fn open(&self) -> std::io::Result<(OwnedFd, OwnedFd)> {
        let (rows, cols) = *lock(&self.size);
        let ws = winsize(rows, cols);
        // SAFETY: `posix_openpt` returns a fresh master fd or -1; from here it is
        // owned by `master` below and closed exactly once.
        let m = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
        if m < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: a valid, unowned master fd just returned by `posix_openpt`.
        let master = unsafe { OwnedFd::from_raw_fd(m) };
        // SAFETY: `grantpt`/`unlockpt` take the master and must run before the
        // slave is opened; a failure of either is reported, not ignored.
        if unsafe { libc::grantpt(m) } != 0 || unsafe { libc::unlockpt(m) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // The slave's path, via the reentrant `ptsname_r`: the plain `ptsname`
        // hands back a shared static buffer, not safe in a threaded server.
        let mut buf = [0 as libc::c_char; 128];
        // SAFETY: `m` is the master; `buf` is 128 bytes this frame owns, and
        // `ptsname_r` writes a NUL-terminated path into it or returns non-zero.
        if unsafe { libc::ptsname_r(m, buf.as_mut_ptr(), buf.len()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `buf` holds the NUL-terminated slave path `ptsname_r` wrote.
        let s = unsafe {
            libc::open(
                buf.as_ptr(),
                libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
            )
        };
        if s < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: a valid, unowned slave fd just opened; owned by `slave` and
        // closed exactly once from here.
        let slave = unsafe { OwnedFd::from_raw_fd(s) };
        // The size the window arrived with, set before the child can read it.
        // SAFETY: `TIOCSWINSZ` reads one `winsize` through the master.
        unsafe { libc::ioctl(m, libc::TIOCSWINSZ, &ws) };
        // Raw from the start: the container's own pty echoes and edits lines. The
        // engine sets this too, but what the client typed before it did would come
        // back twice.
        // SAFETY: `termios` is a C struct for which all-zero is valid; `tcgetattr`
        // fills it from the slave before anything reads it.
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(slave.as_raw_fd(), &mut t) == 0 {
                libc::cfmakeraw(&mut t);
                libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &t);
            }
        }
        *lock(&self.master) = Some(master.try_clone()?);
        Ok((master, slave))
    }

    pub(super) fn close(&self) {
        *lock(&self.master) = None;
    }
}

fn winsize(rows: u16, cols: u16) -> libc::winsize {
    libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

type Reader = Box<dyn AsyncRead + Send + Unpin>;
type Writer = Box<dyn AsyncWrite + Send + Unpin>;

/// A child with its stdio in our hands.
pub(super) struct Wired {
    pub child: tokio::process::Child,
    /// Keeps this server's zombie reaper from taking the exit code.
    _claim: Claim,
    pub stdin: Option<Writer>,
    pub stdout: Option<Reader>,
    /// `None` on a terminal, which has one output.
    pub stderr: Option<Reader>,
}

/// Starts `cmd` on a terminal (`pty`) or on three pipes. `stdin: false` gives it
/// `/dev/null` instead of a pipe nobody would write to.
pub(super) fn spawn_wired(
    mut cmd: tokio::process::Command,
    pty: Option<&Pty>,
    stdin: bool,
) -> std::io::Result<Wired> {
    use std::process::Stdio;
    let Some(pty) = pty else {
        cmd.stdin(if stdin { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let (mut child, claim) = spawn_claimed(|| cmd.spawn(), |c| c.id())?;
        return Ok(Wired {
            _claim: claim,
            stdin: child.stdin.take().map(|s| Box::new(s) as Writer),
            stdout: child.stdout.take().map(|s| Box::new(s) as Reader),
            stderr: child.stderr.take().map(|s| Box::new(s) as Reader),
            child,
        });
    };
    let (master, slave) = pty.open()?;
    cmd.stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave));
    // SAFETY: runs in the forked child before the exec, and only makes two
    // async-signal-safe calls. The terminal becomes the child's controlling one,
    // which is what delivers `SIGWINCH` to it.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            libc::ioctl(0, libc::TIOCSCTTY as _, 0);
            Ok(())
        });
    }
    let (child, claim) = spawn_claimed(|| cmd.spawn(), |c| c.id())?;
    // `cmd` holds our copies of the slave; while one is open the master never
    // reads the end.
    drop(cmd);
    let file = |fd: OwnedFd| tokio::fs::File::from_std(std::fs::File::from(fd));
    Ok(Wired {
        _claim: claim,
        stdin: Some(Box::new(file(master.try_clone()?))),
        stdout: Some(Box::new(file(master))),
        stderr: None,
        child,
    })
}

// ---- sessions ----

/// Which of the container's streams a client listens to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Want {
    pub stdin: bool,
    pub stdout: bool,
    pub stderr: bool,
}

struct Listener {
    want: Want,
    tx: mpsc::Sender<Bytes>,
}

enum Input {
    Data(Vec<u8>),
    End,
}

pub(super) struct Session {
    io: IoSpec,
    pub(super) pty: Pty,
    listeners: Mutex<Vec<Listener>>,
    input: mpsc::Sender<Input>,
    /// Taken by the start.
    input_rx: Mutex<Option<mpsc::Receiver<Input>>>,
}

/// The sessions by container id: from the first `attach` or `start` until the
/// container exits.
static SESSIONS: LazyLock<Mutex<HashMap<String, Arc<Session>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

impl Session {
    fn new(io: IoSpec) -> Self {
        let (input, rx) = mpsc::channel(16);
        let pty = Pty::default();
        if let Some((rows, cols)) = io.size {
            pty.resize(rows, cols);
        }
        Session {
            io,
            pty,
            listeners: Mutex::default(),
            input,
            input_rx: Mutex::new(Some(rx)),
        }
    }

    pub(super) fn get(id: &str) -> Option<Arc<Session>> {
        lock(&SESSIONS).get(id).cloned()
    }

    pub(super) fn get_or_new(id: &str, io: IoSpec) -> Arc<Session> {
        lock(&SESSIONS)
            .entry(id.to_string())
            .or_insert_with(|| Arc::new(Session::new(io)))
            .clone()
    }

    /// Ends the session: every client reads the end of its stream.
    pub(super) fn forget(id: &str) {
        let gone = lock(&SESSIONS).remove(id);
        if let Some(s) = gone {
            s.pty.close();
            lock(&s.listeners).clear();
        }
    }

    pub(super) fn has_listeners(&self) -> bool {
        lock(&self.listeners).iter().any(|l| !l.tx.is_closed())
    }

    /// Starts listening NOW, before the answer to the client is even sent, so
    /// nothing a start writes in between is lost.
    fn listen(&self, want: Want) -> mpsc::Receiver<Bytes> {
        let (tx, rx) = mpsc::channel(64);
        lock(&self.listeners).push(Listener { want, tx });
        rx
    }

    /// One read of the container's output, to everyone listening to `stream`.
    ///
    /// It waits for a client that is slow to read, which in the end makes the
    /// container wait, as Docker does: the alternative is to drop output.
    async fn publish(&self, stream: u8, bytes: &[u8]) {
        let chunk = if self.io.tty {
            Bytes::copy_from_slice(bytes)
        } else {
            Bytes::from(docker_stream_frame(stream, bytes))
        };
        let to: Vec<mpsc::Sender<Bytes>> = lock(&self.listeners)
            .iter()
            .filter(|l| {
                if stream == 2 {
                    l.want.stderr
                } else {
                    l.want.stdout
                }
            })
            .map(|l| l.tx.clone())
            .collect();
        let mut gone = false;
        for tx in to {
            gone |= tx.send(chunk.clone()).await.is_err();
        }
        if gone {
            lock(&self.listeners).retain(|l| !l.tx.is_closed());
        }
    }
}

/// Connects a hijacked connection to the session.
pub(super) fn attach(session: &Arc<Session>, upgrade: hyper::upgrade::OnUpgrade, want: Want) {
    let mut rx = session.listen(want);
    let session = session.clone();
    tokio::spawn(async move {
        let Ok(upgraded) = upgrade.await else { return };
        let (mut rd, mut wr) = tokio::io::split(TokioIo::new(upgraded));
        let reader = tokio::spawn(async move {
            let mut buf = [0u8; 8192];
            while let Ok(n) = rd.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                if want.stdin
                    && session
                        .input
                        .send(Input::Data(buf[..n].to_vec()))
                        .await
                        .is_err()
                {
                    break;
                }
            }
            // The end of a terminal's input is a character the client sends, not
            // the end of its connection.
            if want.stdin && session.io.stdin_once && !session.io.tty {
                let _ = session.input.send(Input::End).await;
            }
        });
        while let Some(chunk) = rx.recv().await {
            if wr.write_all(&chunk).await.is_err() || wr.flush().await.is_err() {
                break;
            }
        }
        let _ = wr.shutdown().await;
        reader.abort();
    });
}

/// What the readers of a starting container do with what they read.
#[derive(Clone, Copy, PartialEq)]
enum Gate {
    /// Not known yet whether it started: keep it.
    Hold,
    Open,
    /// It did not start. What it wrote is the engine's error, for the answer to
    /// `start` and not for whoever is attached.
    Refused,
}

/// How much is kept while the gate is on hold; past it, the reader waits.
const HOLD_MAX: usize = 64 * 1024;

/// Copies one output of the child to the session. Returns what was held when the
/// start turned out to be refused.
async fn pump(
    session: Arc<Session>,
    mut src: Reader,
    stream: u8,
    mut gate: watch::Receiver<Gate>,
) -> Vec<u8> {
    let mut held: Vec<u8> = Vec::new();
    let mut buf = vec![0u8; 16 * 1024];
    let mut ended = false;
    loop {
        let now = *gate.borrow_and_update();
        match now {
            Gate::Refused if ended => return held,
            Gate::Open if !held.is_empty() => {
                session.publish(stream, &held).await;
                held.clear();
            }
            _ => {}
        }
        if ended && now == Gate::Open {
            return Vec::new();
        }
        tokio::select! {
            r = src.read(&mut buf), if !ended && (now != Gate::Hold || held.len() < HOLD_MAX) => {
                match r {
                    // A pty master reads `EIO`, not 0, when the other end closes.
                    Ok(0) | Err(_) => ended = true,
                    Ok(n) if now == Gate::Open => session.publish(stream, &buf[..n]).await,
                    Ok(n) => held.extend_from_slice(&buf[..n]),
                }
            }
            r = gate.changed() => {
                if r.is_err() {
                    return held;
                }
            }
        }
    }
}

/// How many times the event log says container `id` has exited.
pub(super) fn exits(root: &std::path::Path, id: &str) -> usize {
    exits_in(&delonix_node::events::read(root), id)
}

fn exits_in(events: &[delonix_node::events::Event], id: &str) -> usize {
    events
        .iter()
        .filter(|e| e.kind == "container" && e.action == "die" && e.id == id)
        .count()
}

/// Starts container `id` on `session`. Returns once it runs, or has already run
/// to its end; the error is the engine's own when it was refused.
pub(super) async fn start(session: Arc<Session>, state: Arc<AppState>, id: String) -> Result<()> {
    let Some(input) = lock(&session.input_rx).take() else {
        // Another `start` of the same container took it and is not done.
        return Err(Error::Conflict(format!("{id} is already running")));
    };
    let root = super::util::state_root();
    let before = {
        let (root, id) = (root.clone(), id.clone());
        run_blocking(move || Ok(exits(&root, &id))).await?
    };
    let exe = delonix_node::own_exe().map_err(Error::Io)?;
    let mut cmd = tokio::process::Command::new(exe);
    cmd.args(["container", "start", &id])
        .env("DELONIX_ROOT", &root)
        .env(StartIo::ENV, session.io.start_io(true).to_env());
    let pty = session.io.tty.then_some(&session.pty);
    let wired = match spawn_wired(cmd, pty, session.io.stdin) {
        Ok(w) => w,
        Err(e) => {
            Session::forget(&id);
            return Err(Error::Io(e));
        }
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(run(session, wired, input, state, root, id, before, tx));
    rx.await.unwrap_or_else(|_| {
        Err(Error::Runtime {
            context: "start",
            message: "the start ended without an answer".into(),
        })
    })
}

#[allow(clippy::too_many_arguments)] // one caller, which owns all of it
async fn run(
    session: Arc<Session>,
    mut wired: Wired,
    mut input: mpsc::Receiver<Input>,
    state: Arc<AppState>,
    root: std::path::PathBuf,
    id: String,
    before: usize,
    started: tokio::sync::oneshot::Sender<Result<()>>,
) {
    let mut started = Some(started);
    let (gate, gate_rx) = watch::channel(Gate::Hold);
    let mut pumps = Vec::new();
    for (stream, src) in [(1, wired.stdout.take()), (2, wired.stderr.take())] {
        if let Some(src) = src {
            pumps.push(tokio::spawn(pump(
                session.clone(),
                src,
                stream,
                gate_rx.clone(),
            )));
        }
    }
    drop(gate_rx);
    let feed = wired.stdin.take().map(|mut w| {
        tokio::spawn(async move {
            while let Some(Input::Data(b)) = input.recv().await {
                if w.write_all(&b).await.is_err() || w.flush().await.is_err() {
                    break;
                }
            }
            let _ = w.shutdown().await;
            // Dropping `w` is what closes the pipe; dropping `input` makes the
            // clients' later writes fail instead of filling the channel.
        })
    });

    let mut poll = tokio::time::interval(std::time::Duration::from_millis(15));
    let status = loop {
        tokio::select! {
            s = wired.child.wait() => break s,
            _ = poll.tick(), if started.is_some() => {
                let running = state
                    .store
                    .load(&id)
                    .is_ok_and(|c| c.status == Status::Running && c.pid.is_some());
                if running {
                    let _ = gate.send(Gate::Open);
                    if let Some(tx) = started.take() {
                        let _ = tx.send(Ok(()));
                    }
                }
            }
        }
    };
    let code = status.ok().and_then(|s| s.code());
    // It can end between two looks at the record: then the event says it ran.
    let ran = started.is_none() || {
        let (root, id) = (root.clone(), id.clone());
        run_blocking(move || Ok(exits(&root, &id)))
            .await
            .is_ok_and(|n| n > before)
    };
    let _ = gate.send(if ran { Gate::Open } else { Gate::Refused });
    let mut said = Vec::new();
    for p in pumps {
        said.extend(p.await.unwrap_or_default());
    }
    if let Some(f) = feed {
        f.abort();
    }
    // The clients read the end only now, with everything already sent to them.
    Session::forget(&id);
    if let Some(tx) = started.take() {
        let _ = tx.send(if ran {
            Ok(())
        } else {
            Err(child_error(
                code,
                &String::from_utf8_lossy(&said),
                format!("container start failed (exit {})", code.unwrap_or(-1)),
            ))
        });
    }
}

// ---- wait ----

/// `condition` of `POST /containers/{id}/wait`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WaitFor {
    /// The default: at once, if it is not running now.
    NotRunning,
    /// The exit that comes next, whatever it did before.
    NextExit,
    /// Its removal.
    Removed,
}

impl WaitFor {
    pub(super) fn parse(s: Option<&str>) -> Option<Self> {
        match s.unwrap_or("") {
            "" | "not-running" => Some(WaitFor::NotRunning),
            "next-exit" => Some(WaitFor::NextExit),
            "removed" => Some(WaitFor::Removed),
            _ => None,
        }
    }
}

/// Blocks until `cond` holds for container `c`, and returns its exit code. Gives
/// up once `gone` says nobody is waiting for the answer: a container that was
/// refused by `start` never exits.
pub(super) fn wait(
    store: &delonix_state::Store,
    c: &Container,
    cond: WaitFor,
    gone: &dyn Fn() -> bool,
) -> Result<i32> {
    let nap = || {
        std::thread::sleep(std::time::Duration::from_millis(100));
        if gone() {
            return Err(Error::Timeout("the client stopped waiting".into()));
        }
        Ok(())
    };
    // Not running because it never ran.
    if cond == WaitFor::NotRunning && c.status == Status::Created {
        return Ok(0);
    }
    // A stopped container that is about to be started again: its present code is
    // the previous run's.
    let root = super::util::state_root();
    let before = exits(&root, &c.id);
    let code = if cond == WaitFor::NextExit && c.status.is_terminal() {
        loop {
            nap()?;
            if exits(&root, &c.id) > before {
                break;
            }
            store.load(&c.id)?; // removed without running again
        }
        super::container::exit_from_events(&delonix_node::events::read(&root), &c.id).unwrap_or(-1)
    } else {
        match super::container::wait_for_exit(store, &c.id, gone)? {
            0 => stopped_code(&root, c, before).unwrap_or(0),
            code => code,
        }
    };
    if cond == WaitFor::Removed {
        while store.load(&c.id).is_ok() {
            nap()?;
        }
    }
    Ok(code)
}

/// The code behind a record that says 0. A container that was asked to stop is
/// recorded as stopped, code 0, whatever ended it; Docker answers 137 when it
/// took a SIGKILL, and the `die` event has it. The event is written a moment
/// after the record, hence the short wait; a container nobody was the parent of
/// has none.
fn stopped_code(root: &std::path::Path, c: &Container, before: usize) -> Option<i32> {
    let wanted = if c.status.is_terminal() {
        1
    } else {
        before + 1
    };
    for _ in 0..50 {
        let events = delonix_node::events::read(root);
        if exits_in(&events, &c.id) >= wanted {
            return super::container::exit_from_events(&events, &c.id);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn spec(cfg: serde_json::Value) -> IoSpec {
        IoSpec::from_config(&cfg)
    }

    /// What `docker run -it --rm` sends survives the round trip through the
    /// record, which is where `start` reads it.
    #[test]
    fn the_request_survives_on_the_record() {
        let io = spec(json!({
            "Tty": true, "OpenStdin": true, "StdinOnce": true, "AttachStdout": true,
            "HostConfig": {"AutoRemove": true, "ConsoleSize": [31, 97]},
        }));
        let kv = io.annotation().expect("something to remember");
        let (k, v) = kv.split_once('=').unwrap();
        let mut c: Container =
            Container::new("id".into(), "n".into(), "img".into(), vec![], "max".into());
        c.annotations.insert(k.into(), v.into());
        assert_eq!(IoSpec::of(&c), io);
        assert!(io.wants_session(&c));
        // Its parent has to be the supervisor, so it is not ours to wire.
        c.restart_policy = Some("always".into());
        assert!(!io.wants_session(&c));
    }

    /// `docker run -d` asks for none of it: its start stays detached, under a
    /// supervisor that outlives this server.
    #[test]
    fn a_detached_run_has_nothing_to_remember() {
        let io = spec(json!({"Tty": false, "AttachStdout": false, "HostConfig": {}}));
        assert_eq!(io, IoSpec::default());
        assert_eq!(io.annotation(), None);
    }

    #[test]
    fn a_wait_condition_is_dockers_or_it_is_refused() {
        assert_eq!(WaitFor::parse(None), Some(WaitFor::NotRunning));
        assert_eq!(WaitFor::parse(Some("next-exit")), Some(WaitFor::NextExit));
        assert_eq!(WaitFor::parse(Some("removed")), Some(WaitFor::Removed));
        assert_eq!(WaitFor::parse(Some("exited")), None);
    }

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
    }

    fn sh(script: &str) -> tokio::process::Command {
        let mut c = tokio::process::Command::new("sh");
        c.args(["-c", script]);
        c
    }

    const ALL: Want = Want {
        stdin: true,
        stdout: true,
        stderr: true,
    };

    /// The terminal has the size asked for before the command's first
    /// instruction, and a later one reaches it.
    #[test]
    fn a_terminal_has_its_size_from_the_start_and_follows_a_resize() {
        rt().block_on(async {
            let pty = Pty::default();
            pty.resize(31, 97);
            let mut w = spawn_wired(
                sh("trap 'stty size; exit 0' WINCH; stty size; while :; do sleep 0.05; done"),
                Some(&pty),
                true,
            )
            .unwrap();
            let mut out = w.stdout.take().unwrap();
            let mut seen = String::new();
            let mut buf = [0u8; 256];
            while !seen.contains("31 97") {
                let n = out.read(&mut buf).await.expect("the first size");
                seen.push_str(&String::from_utf8_lossy(&buf[..n]));
            }
            pty.resize(40, 120);
            while let Ok(n @ 1..) = out.read(&mut buf).await {
                seen.push_str(&String::from_utf8_lossy(&buf[..n]));
            }
            assert!(seen.contains("40 120"), "{seen:?}");
            assert_eq!(w.child.wait().await.unwrap().code(), Some(0));
        });
    }

    /// What was written while nobody knew whether the start would succeed goes to
    /// the client if it did, and into the error if it did not.
    #[test]
    fn output_is_held_until_the_start_is_known() {
        rt().block_on(async {
            for (verdict, to_client, to_error) in
                [(Gate::Open, true, false), (Gate::Refused, false, true)]
            {
                let s = Arc::new(Session::new(IoSpec::default()));
                let mut rx = s.listen(ALL);
                let src: Reader = Box::new(&b"early"[..]);
                let (gate, gate_rx) = watch::channel(Gate::Hold);
                let p = tokio::spawn(pump(s.clone(), src, 1, gate_rx));
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                assert!(rx.try_recv().is_err(), "sent before the start was known");
                gate.send(verdict).ok();
                assert_eq!(!p.await.unwrap().is_empty(), to_error);
                lock(&s.listeners).clear();
                assert_eq!(rx.recv().await.is_some(), to_client);
            }
        });
    }

    /// Each client gets the streams it asked for, framed so it can tell them
    /// apart, and one that left does not stop the others.
    #[test]
    fn a_client_gets_only_the_streams_it_asked_for() {
        rt().block_on(async {
            let s = Session::new(IoSpec::default());
            let mut only_err = s.listen(Want {
                stdout: false,
                ..ALL
            });
            drop(s.listen(ALL));
            s.publish(1, b"out").await;
            s.publish(2, b"err").await;
            assert_eq!(
                only_err.recv().await.unwrap(),
                docker_stream_frame(2, b"err")
            );
            assert_eq!(
                lock(&s.listeners).len(),
                1,
                "the one that left is forgotten"
            );
        });
    }

    /// Both ends of a freshly opened pty carry `FD_CLOEXEC`, so a concurrent
    /// `fork`+`exec` elsewhere in this multi-threaded server cannot inherit one
    /// container's terminal into another. Guards the atomic-`O_CLOEXEC`
    /// creation in `Pty::open` against a regression to setting the flag a step
    /// later, which left the window one container's `exec` was measured
    /// leaking through.
    #[test]
    fn a_pty_is_close_on_exec_from_birth() {
        let pty = Pty::default();
        pty.resize(24, 80);
        let (master, slave) = pty.open().expect("open pty");
        for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
            // SAFETY: `F_GETFD` on a live descriptor this frame owns.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            assert!(flags >= 0, "F_GETFD failed on {fd}");
            assert!(
                flags & libc::FD_CLOEXEC != 0,
                "fd {fd} must be close-on-exec from the start"
            );
        }
    }

    /// `rm` forgets the session: after it, the registry no longer holds the
    /// container, so an `attach` to a never-started container can no longer
    /// leave a session (and its descriptors) alive for the server's lifetime.
    #[test]
    fn forget_drops_the_session_and_its_listeners() {
        let id = "forget-test-container-id";
        let s = Session::get_or_new(id, IoSpec::default());
        let _rx = s.listen(ALL);
        assert!(
            Session::get(id).is_some(),
            "the session exists once attached"
        );
        assert!(s.has_listeners());
        Session::forget(id);
        assert!(Session::get(id).is_none(), "the session is gone after rm");
        assert!(!s.has_listeners(), "its listeners were dropped");
    }
}
