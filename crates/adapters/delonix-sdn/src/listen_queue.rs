//! The accept queue of a published TCP port.
//!
//! `libslirp` opens every host-forward with `listen(s, 1)`, fixed in its code
//! (4.8.0, `tcpx_listen`), and `add_hostfwd` has no field for it. A burst of
//! connections overflows a queue that short: the kernel drops what does not fit
//! and each client tries again only after about a second. Measured 2026-12-31,
//! 100 connections at once against nginx: some took more than 1 s; with the
//! queue raised and nothing else changed, the slowest took 0.031 s (#1742).
//!
//! Linux lets `listen` be called again on a socket that already listens, and
//! that only changes the length. So the engine borrows slirp's descriptor with
//! `pidfd_getfd` and does exactly that.
//!
//! Borrowing needs ptrace permission over the slirp. The slirp lives in a user
//! namespace this uid owns, which grants it: measured to work with
//! `kernel.yama.ptrace_scope` at 0, 1 and 2.
//!
//! **What this does not fix, and shifts:** a server whose OWN queue is shorter
//! than the burst. slirp now accepts the whole burst and passes it on, the
//! server's queue drops the rest, and slirp tries again after about 6 s where
//! the client would have tried after 1 s. Measured with busybox `httpd` (a queue
//! of 9), 6 runs of 100 connections right after a restart: fewer waited more
//! than 1 s (50 against 145), but 24 got no answer within 10 s, against none
//! before. nginx (511): none of either, against 92 waiting before in 4 runs.

use std::io::{Error, ErrorKind, Result};
use std::net::{SocketAddr, SocketAddrV4, TcpListener};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

/// Raises the accept queue of the TCP socket that process `pid` has listening
/// on `addr` to the most the kernel allows (`net.core.somaxconn`).
pub(crate) fn raise(pid: i32, addr: SocketAddrV4) -> Result<()> {
    // SAFETY: takes a pid and flags, reads no memory of ours, returns a new fd or -1.
    let pidfd = owned(unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) })?;
    for entry in std::fs::read_dir(format!("/proc/{pid}/fd"))? {
        let entry = entry?;
        let is_socket = std::fs::read_link(entry.path())
            .is_ok_and(|t| t.to_string_lossy().starts_with("socket:"));
        let Some(fd) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
            continue;
        };
        if !is_socket {
            continue;
        }
        let copy = match borrow_fd(&pidfd, fd) {
            Ok(copy) => copy,
            // Closed since the directory was read: a connection that ended.
            Err(e) if e.raw_os_error() == Some(libc::EBADF) => continue,
            Err(e) => return Err(e),
        };
        if !listens_on(&copy, addr) {
            continue;
        }
        // The kernel cuts this down to the `somaxconn` of the socket's own
        // network namespace, which need not be the one this process is in.
        // SAFETY: `copy` is an open socket this function owns.
        return match unsafe { libc::listen(copy.as_raw_fd(), libc::c_int::MAX) } {
            0 => Ok(()),
            _ => Err(Error::last_os_error()),
        };
    }
    Err(Error::new(
        ErrorKind::NotFound,
        format!("process {pid} has no socket listening on {addr}"),
    ))
}

/// A close-on-exec copy of descriptor `fd` of the process behind `pidfd`.
fn borrow_fd(pidfd: &OwnedFd, fd: i32) -> Result<OwnedFd> {
    // SAFETY: takes two descriptors and flags, reads no memory of ours, returns
    // a new fd or -1.
    owned(unsafe { libc::syscall(libc::SYS_pidfd_getfd, pidfd.as_raw_fd(), fd, 0) })
}

fn owned(raw: libc::c_long) -> Result<OwnedFd> {
    if raw < 0 {
        return Err(Error::last_os_error());
    }
    // SAFETY: a syscall just returned `raw` as a new descriptor nobody else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(raw as i32) })
}

fn listens_on(sock: &OwnedFd, addr: SocketAddrV4) -> bool {
    let mut listening: libc::c_int = 0;
    let mut len = std::mem::size_of_val(&listening) as libc::socklen_t;
    // SAFETY: the buffer is a `c_int` and `len` is its size.
    let rc = unsafe {
        libc::getsockopt(
            sock.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_ACCEPTCONN,
            (&raw mut listening).cast(),
            &mut len,
        )
    };
    rc == 0
        && listening != 0
        && sock
            .try_clone()
            .and_then(|s| TcpListener::from(s).local_addr())
            .is_ok_and(|a| a == SocketAddr::V4(addr))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A listener with the queue `libslirp` gives it.
    pub(crate) fn short_listener(addr: SocketAddrV4) -> TcpListener {
        let l = TcpListener::bind(addr).expect("bind");
        // SAFETY: `l` is an open socket.
        assert_eq!(unsafe { libc::listen(l.as_raw_fd(), 1) }, 0);
        assert_eq!(queue_len(&l), 1, "precondition");
        l
    }

    /// The length of a listener's accept queue: what `ss -ltn` calls Send-Q,
    /// which for a listening socket the kernel reports in `tcpi_sacked`.
    pub(crate) fn queue_len(l: &TcpListener) -> u32 {
        // SAFETY: `tcp_info` is plain integers, for which zero is valid.
        let mut info: libc::tcp_info = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of_val(&info) as libc::socklen_t;
        // SAFETY: the buffer is a `tcp_info` and `len` is its size.
        let rc = unsafe {
            libc::getsockopt(
                l.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_INFO,
                (&raw mut info).cast(),
                &mut len,
            )
        };
        assert_eq!(rc, 0, "TCP_INFO");
        info.tcpi_sacked
    }

    pub(crate) fn v4(l: &TcpListener) -> SocketAddrV4 {
        match l.local_addr().expect("local_addr") {
            SocketAddr::V4(a) => a,
            SocketAddr::V6(a) => panic!("not IPv4: {a}"),
        }
    }

    #[test]
    fn only_the_named_listener_gets_a_longer_queue() {
        let any = SocketAddrV4::new([127, 0, 0, 1].into(), 0);
        let (named, other) = (short_listener(any), short_listener(any));
        raise(std::process::id() as i32, v4(&named)).expect("raise");
        assert!(queue_len(&named) > 1, "still {}", queue_len(&named));
        assert_eq!(queue_len(&other), 1);
    }

    #[test]
    fn an_address_nobody_listens_on_is_an_error() {
        // Port 0 is never a bound port.
        let e = raise(
            std::process::id() as i32,
            SocketAddrV4::new([127, 0, 0, 1].into(), 0),
        )
        .expect_err("nothing listens there");
        assert_eq!(e.kind(), ErrorKind::NotFound);
    }
}
