//! The live attach endpoint of a detached container: what `kubectl attach`
//! reaches.
//!
//! The logging shim is the one process that reads a detached container's output
//! and lives exactly as long as it, so it also serves this. It listens on
//! `<container dir>/attach.sock`, copies every byte it reads to the clients, and
//! writes what an interactive client sends to the container's stdin.
//!
//! The log file cannot do this job: it is framed per LINE (a prompt has no `\n`
//! and would wait forever), it carries a timestamp and a stream tag, and it has
//! no way in.
//!
//! Protocol. The client sends one byte first, [`INTERACTIVE`] or
//! [`OUTPUT_ONLY`], then its stdin raw; a half-close is the end of stdin. The
//! shim sends frames: one byte of stream (1 or 2), the length as a big-endian
//! `u32`, and the bytes. The socket closing means the container's output ended.
//!
//! Nothing here blocks on a peer. A container that does not read its stdin stops
//! the client from sending more, never the log; a client that does not read its
//! output is dropped past [`MAX_CLIENT_BACKLOG`].

use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::time::{Duration, Instant};

const SOCKET: &str = "attach.sock";
const INTERACTIVE: u8 = b'i';
const OUTPUT_ONLY: u8 = b'o';
/// Stdin held for a container that is not reading; past it the clients wait.
const MAX_STDIN_BACKLOG: usize = 64 * 1024;
/// Output held for a client that is not reading; past it the client is dropped.
const MAX_CLIENT_BACKLOG: usize = 4 * 1024 * 1024;
/// How long the last output may take to reach the clients once the container ended.
const DRAIN: Duration = Duration::from_secs(5);

/// What a start asks of the endpoint. See [`crate::RunSpec::attach`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachSpec {
    /// The container's stdin is a pipe an interactive client writes to; without
    /// it, stdin is `/dev/null` and the endpoint only gives output.
    pub stdin: bool,
    /// Close the container's stdin when the first interactive client ends its own.
    pub stdin_once: bool,
}

/// Runs `f` with a short path to the socket. `sun_path` holds 108 bytes and a
/// state root may be longer than that, so the directory goes in as a descriptor.
fn with_socket_path<T>(dir: &Path, f: impl FnOnce(&Path) -> io::Result<T>) -> io::Result<T> {
    let d = std::fs::File::open(dir)?;
    f(Path::new(&format!(
        "/proc/self/fd/{}/{SOCKET}",
        d.as_raw_fd()
    )))
}

/// Binds the endpoint, replacing the socket of a previous incarnation. Only the
/// owner can connect: the socket is `0600`.
pub(crate) fn listen(dir: &Path) -> io::Result<UnixListener> {
    let path = dir.join(SOCKET);
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let l = with_socket_path(dir, |p| UnixListener::bind(p))?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    l.set_nonblocking(true)?;
    Ok(l)
}

struct Client {
    sock: UnixStream,
    /// `None` until the first byte says which kind it is.
    interactive: Option<bool>,
    /// It may still send; a client that half-closed only listens.
    reading: bool,
    out: Vec<u8>,
    gone: bool,
}

/// The endpoint's side inside the logging shim.
pub(crate) struct Hub {
    listener: UnixListener,
    /// The write end of the container's stdin, non-blocking. `None` once closed.
    stdin: Option<OwnedFd>,
    stdin_once: bool,
    /// Set by the client that ended a `stdin_once` stdin: close it once drained.
    stdin_ending: bool,
    pending: Vec<u8>,
    clients: Vec<Client>,
}

fn would_block(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

impl Hub {
    pub(crate) fn new(listener: UnixListener, stdin: Option<OwnedFd>, stdin_once: bool) -> Self {
        // SAFETY: `signal` with a constant disposition. The shim must read EPIPE
        // from a container or a client that went away, not die with it and take
        // the log along; and `fcntl` only touches our own descriptor.
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
            if let Some(fd) = &stdin {
                libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK);
            }
        }
        Self {
            listener,
            stdin,
            stdin_once,
            stdin_ending: false,
            pending: Vec::new(),
            clients: Vec::new(),
        }
    }

    /// The descriptors to poll. [`Self::handle`] takes them back in this order.
    pub(crate) fn pollfds(&self) -> Vec<libc::pollfd> {
        let p = |fd: RawFd, events: i16| libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let mut v = vec![p(self.listener.as_raw_fd(), libc::POLLIN)];
        // A negative fd is skipped by `poll`: nothing to write, nothing to hear.
        let stdin = match &self.stdin {
            Some(fd) if !self.pending.is_empty() => fd.as_raw_fd(),
            _ => -1,
        };
        v.push(p(stdin, libc::POLLOUT));
        let room = self.pending.len() < MAX_STDIN_BACKLOG;
        for c in &self.clients {
            let mut ev = 0;
            if c.reading && room {
                ev |= libc::POLLIN;
            }
            if !c.out.is_empty() {
                ev |= libc::POLLOUT;
            }
            // With no event asked for, `poll` still reports POLLHUP, and forever
            // for a client that is only waiting: leave it out until it has one.
            v.push(p(if ev == 0 { -1 } else { c.sock.as_raw_fd() }, ev));
        }
        v
    }

    /// Acts on what `poll` answered for [`Self::pollfds`].
    pub(crate) fn handle(&mut self, fds: &[libc::pollfd]) {
        for (c, pfd) in self.clients.iter_mut().zip(fds.iter().skip(2)) {
            if pfd.revents & libc::POLLOUT != 0 {
                flush(c);
            }
            if c.reading && pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                let mut buf = [0u8; 8192];
                match c.sock.read(&mut buf) {
                    Ok(0) => {
                        c.reading = false;
                        self.stdin_ending |= self.stdin_once && c.interactive == Some(true);
                    }
                    Ok(n) => {
                        let mut data = &buf[..n];
                        if c.interactive.is_none() {
                            c.interactive = Some(data[0] == INTERACTIVE);
                            data = &data[1..];
                        }
                        if c.interactive == Some(true) && self.stdin.is_some() {
                            self.pending.extend_from_slice(data);
                        }
                    }
                    Err(e) if would_block(&e) => {}
                    Err(_) => {
                        c.gone = true;
                        self.stdin_ending |= self.stdin_once && c.interactive == Some(true);
                    }
                }
            }
        }
        self.clients.retain(|c| !c.gone);
        if fds.first().is_some_and(|f| f.revents & libc::POLLIN != 0) {
            while let Ok((sock, _)) = self.listener.accept() {
                if sock.set_nonblocking(true).is_ok() {
                    self.clients.push(Client {
                        sock,
                        interactive: None,
                        reading: true,
                        out: Vec::new(),
                        gone: false,
                    });
                }
            }
        }
        self.feed_stdin();
    }

    fn feed_stdin(&mut self) {
        while let (Some(fd), false) = (&self.stdin, self.pending.is_empty()) {
            // SAFETY: our own open descriptor and a live buffer with its exact length.
            let n = unsafe {
                libc::write(
                    fd.as_raw_fd(),
                    self.pending.as_ptr().cast(),
                    self.pending.len(),
                )
            };
            if n > 0 {
                self.pending.drain(..n as usize);
            } else if would_block(&io::Error::last_os_error()) {
                return;
            } else {
                // Nobody reads it any more.
                self.stdin = None;
                self.pending.clear();
            }
        }
        if self.stdin_ending && self.pending.is_empty() {
            self.stdin = None;
        }
    }

    /// Gives a chunk of output to every client.
    pub(crate) fn output(&mut self, stream: u8, data: &[u8]) {
        for c in &mut self.clients {
            c.out.push(stream);
            c.out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            c.out.extend_from_slice(data);
            flush(c);
            c.gone |= c.out.len() > MAX_CLIENT_BACKLOG;
        }
        self.clients.retain(|c| !c.gone);
    }

    /// The container's output ended: gives the clients what is still held.
    pub(crate) fn drain(mut self) {
        let end = Instant::now() + DRAIN;
        loop {
            for c in &mut self.clients {
                flush(c);
            }
            self.clients.retain(|c| !c.gone && !c.out.is_empty());
            if self.clients.is_empty() || Instant::now() >= end {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn flush(c: &mut Client) {
    while !c.out.is_empty() {
        match c.sock.write(&c.out) {
            Ok(n) if n > 0 => {
                c.out.drain(..n);
            }
            Err(e) if would_block(&e) => return,
            _ => {
                c.gone = true;
                return;
            }
        }
    }
}

/// Attaches to a running container: copies its live output to `out` and `err`
/// and, when `interactive`, this process's stdin to the container's. Returns
/// when the container's output ends.
///
/// `Ok(false)` when nothing serves the endpoint: the container was not started
/// with one.
pub fn attach(
    dir: &Path,
    interactive: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> io::Result<bool> {
    let mut sock = match with_socket_path(dir, |p| UnixStream::connect(p)) {
        Ok(s) => s,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(false)
        }
        Err(e) => return Err(e),
    };
    sock.write_all(&[if interactive {
        INTERACTIVE
    } else {
        OUTPUT_ONLY
    }])?;
    if interactive {
        let mut tx = sock.try_clone()?;
        // Not joined: it may sit in a read of a stdin that never ends, and the
        // container finishing is what ends the session.
        std::thread::spawn(move || {
            // SAFETY: a duplicate of our own fd 0, owned by this `File` alone.
            let dup = unsafe { libc::dup(0) };
            if dup >= 0 {
                // SAFETY: as above.
                let mut stdin = unsafe { std::fs::File::from_raw_fd(dup) };
                let _ = io::copy(&mut stdin, &mut tx);
            }
            let _ = tx.shutdown(std::net::Shutdown::Write);
        });
    }
    let mut head = [0u8; 5];
    let mut body = Vec::new();
    loop {
        match sock.read_exact(&mut head) {
            Ok(()) => {}
            // Closed between frames, or by a shim that was killed: it is over.
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
                ) =>
            {
                return Ok(true)
            }
            Err(e) => return Err(e),
        }
        body.resize(
            u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize,
            0,
        );
        sock.read_exact(&mut body)?;
        let w: &mut dyn Write = if head[0] == 2 { err } else { out };
        w.write_all(&body)?;
        w.flush()?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pipe() -> (std::fs::File, OwnedFd) {
        let mut p = [0i32; 2];
        // SAFETY: `pipe` fills two fds, each then owned once.
        unsafe {
            assert_eq!(libc::pipe(p.as_mut_ptr()), 0);
            (std::fs::File::from_raw_fd(p[0]), OwnedFd::from_raw_fd(p[1]))
        }
    }

    /// Polls and handles until `done`, as the shim's loop does.
    fn run_until(hub: &mut Hub, mut done: impl FnMut(&Hub) -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !done(hub) {
            assert!(Instant::now() < end, "the hub never got there");
            let mut fds = hub.pollfds();
            // SAFETY: a live array and its length.
            unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 50) };
            hub.handle(&fds);
        }
    }

    fn connect(dir: &Path, kind: u8) -> UnixStream {
        let mut s = with_socket_path(dir, |p| UnixStream::connect(p)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        s.write_all(&[kind]).unwrap();
        s
    }

    #[test]
    fn an_interactive_client_reaches_stdin_and_its_end_closes_a_stdin_once() {
        let dir = tempfile::tempdir().unwrap();
        let (mut r, w) = pipe();
        let mut hub = Hub::new(listen(dir.path()).unwrap(), Some(w), true);
        let mut c = connect(dir.path(), INTERACTIVE);
        c.write_all(b"echo hello\n").unwrap();
        c.shutdown(std::net::Shutdown::Write).unwrap();
        run_until(&mut hub, |h| h.stdin.is_none());
        let mut got = String::new();
        r.read_to_string(&mut got).unwrap();
        assert_eq!(got, "echo hello\n");

        // The output still reaches the client that ended its stdin, unframed by
        // lines and with its stream.
        hub.output(1, b"hel");
        hub.output(2, b"oops");
        hub.drain();
        let mut all = Vec::new();
        c.read_to_end(&mut all).unwrap();
        assert_eq!(all, b"\x01\0\0\0\x03hel\x02\0\0\0\x04oops");
    }

    #[test]
    fn stdin_stays_open_without_stdin_once_and_for_an_output_only_client() {
        for (kind, once) in [(INTERACTIVE, false), (OUTPUT_ONLY, true)] {
            let dir = tempfile::tempdir().unwrap();
            let (_r, w) = pipe();
            let mut hub = Hub::new(listen(dir.path()).unwrap(), Some(w), once);
            let c = connect(dir.path(), kind);
            c.shutdown(std::net::Shutdown::Write).unwrap();
            run_until(&mut hub, |h| h.clients.first().is_some_and(|c| !c.reading));
            assert!(hub.stdin.is_some(), "kind {kind} once {once}");
        }
    }

    #[test]
    fn a_container_that_does_not_read_holds_the_client_and_not_the_hub() {
        let dir = tempfile::tempdir().unwrap();
        let (mut r, w) = pipe();
        let mut hub = Hub::new(listen(dir.path()).unwrap(), Some(w), true);
        let mut c = connect(dir.path(), INTERACTIVE);
        let total = 1024 * 1024;
        let t = std::thread::spawn(move || {
            c.write_all(&vec![b'x'; total]).unwrap();
            c
        });
        run_until(&mut hub, |h| h.pending.len() >= MAX_STDIN_BACKLOG);
        assert!(hub.pending.len() < MAX_STDIN_BACKLOG + 8192);
        // Once it reads, everything arrives.
        let reader = std::thread::spawn(move || {
            let mut n = 0;
            let mut buf = [0u8; 65536];
            while let Ok(k) = r.read(&mut buf) {
                if k == 0 {
                    break;
                }
                n += k;
            }
            n
        });
        run_until(&mut hub, |h| h.stdin.is_none() || t.is_finished());
        drop(t.join().unwrap());
        run_until(&mut hub, |h| h.stdin.is_none());
        assert_eq!(reader.join().unwrap(), total);
    }

    #[test]
    fn a_long_directory_still_binds_and_nobody_listening_is_said() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("d".repeat(120));
        std::fs::create_dir(&dir).unwrap();
        let (mut o, mut e) = (Vec::new(), Vec::new());
        assert!(!attach(&dir, false, &mut o, &mut e).unwrap());
        let mut hub = Hub::new(listen(&dir).unwrap(), None, false);
        let d = dir.clone();
        let t = std::thread::spawn(move || {
            let (mut o, mut e) = (Vec::new(), Vec::new());
            assert!(attach(&d, false, &mut o, &mut e).unwrap());
            (o, e)
        });
        run_until(&mut hub, |h| {
            h.clients.first().is_some_and(|c| c.interactive.is_some())
        });
        hub.output(1, b"out");
        hub.output(2, b"err");
        hub.drain();
        assert_eq!(t.join().unwrap(), (b"out".to_vec(), b"err".to_vec()));
        // A shim that died leaves the socket file, and a new start replaces it.
        assert!(dir.join(SOCKET).exists());
        assert!(!attach(&dir, false, &mut o, &mut e).unwrap());
        listen(&dir).unwrap();
    }
}
