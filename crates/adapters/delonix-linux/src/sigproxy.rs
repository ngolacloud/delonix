//! Hands the signals a FOREGROUND start receives to the process it waits for.
//!
//! In a foreground run the CLI is the container's parent: it records how the
//! container ended and, with `--rm`, removes it. With the default dispositions a
//! `SIGTERM` (a `timeout`, a systemd stop, a CI job being cancelled) or a Ctrl-C
//! killed that parent and nothing else: the container stayed up with nobody
//! waiting for it, `--rm` included. Docker and Podman proxy the signal instead,
//! and so does this.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};

use nix::sys::signal::{sigaction, SaFlags, SigAction, SigHandler, SigSet, Signal};

/// The signals that are handed on.
const RELAYED: [Signal; 6] = [
    Signal::SIGHUP,
    Signal::SIGINT,
    Signal::SIGQUIT,
    Signal::SIGTERM,
    Signal::SIGUSR1,
    Signal::SIGUSR2,
];

/// How many `SIGINT`/`SIGTERM` a container may ignore before it is killed.
const PATIENCE: u32 = 3;

/// `si_code` of a signal the kernel itself raised (a Ctrl-C on the terminal); the
/// `libc` crate does not define it on every target.
const SI_KERNEL: i32 = 0x80;

static TARGET: AtomicI32 = AtomicI32::new(0);
static ESCALATE: AtomicBool = AtomicBool::new(false);
static ASKED: AtomicU32 = AtomicU32::new(0);

/// Relays signals to one process for as long as it lives; dropping it puts the
/// previous dispositions back.
#[must_use = "the signals are relayed only while this is alive"]
pub struct Relay {
    previous: Vec<(Signal, SigAction)>,
}

impl Relay {
    /// Relays to `pid`, which must stay unreaped until this is dropped (so the
    /// number cannot be recycled under a signal).
    ///
    /// `escalate`: PID 1 of a PID namespace ignores every signal it installed no
    /// handler for, so an insistent Ctrl-C would never end `run alpine sleep 1000`.
    /// The third `SIGINT`/`SIGTERM` becomes a `SIGKILL`. Set by the process that
    /// is the container's parent, never by one that relays to another relay.
    pub fn to(pid: i32, escalate: bool) -> Relay {
        ASKED.store(0, Ordering::SeqCst);
        ESCALATE.store(escalate, Ordering::SeqCst);
        TARGET.store(pid, Ordering::SeqCst);
        // No SA_RESTART: the waits this runs under retry on EINTR themselves.
        let action = SigAction::new(
            SigHandler::SigAction(on_signal),
            SaFlags::empty(),
            SigSet::empty(),
        );
        let mut previous = Vec::new();
        for sig in RELAYED {
            // SAFETY: `on_signal` only makes async-signal-safe calls and touches
            // atomics.
            let Ok(old) = (unsafe { sigaction(sig, &action) }) else {
                continue;
            };
            if old.handler() == SigHandler::SigIgn {
                // `nohup delonix run …`: ignored on purpose, and it stays so.
                // SAFETY: puts back the disposition read one line above.
                let _ = unsafe { sigaction(sig, &old) };
                continue;
            }
            previous.push((sig, old));
        }
        Relay { previous }
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        for (sig, old) in &self.previous {
            // SAFETY: puts back a disposition this process had before.
            let _ = unsafe { sigaction(*sig, old) };
        }
        TARGET.store(0, Ordering::SeqCst);
    }
}

/// Whether the `asked`-th request to end becomes a `SIGKILL`. PURE.
fn becomes_a_kill(escalate: bool, sig: i32, asked: u32) -> bool {
    escalate && (sig == libc::SIGINT || sig == libc::SIGTERM) && asked >= PATIENCE
}

extern "C" fn on_signal(sig: i32, info: *mut libc::siginfo_t, _: *mut libc::c_void) {
    // SAFETY: the address of this thread's own `errno`.
    let errno = unsafe { *libc::__errno_location() };
    let pid = TARGET.load(Ordering::SeqCst);
    if pid > 0 {
        let asked = if sig == libc::SIGINT || sig == libc::SIGTERM {
            ASKED.fetch_add(1, Ordering::SeqCst) + 1
        } else {
            0
        };
        // SAFETY: `info` is the kernel's, valid for the handler; `getpgid`,
        // `getpgrp`, `kill` and `write` are async-signal-safe, and the buffer is
        // a static.
        unsafe {
            if becomes_a_kill(ESCALATE.load(Ordering::SeqCst), sig, asked) {
                let said = b"delonix: asked three times, killing the container\n";
                let _ = libc::write(2, said.as_ptr().cast(), said.len());
                libc::kill(pid, libc::SIGKILL);
            } else {
                // A Ctrl-C is sent by the terminal to the whole foreground process
                // group: a target in ours already has it.
                let from_terminal = !info.is_null() && (*info).si_code == SI_KERNEL;
                if !(from_terminal && libc::getpgid(pid) == libc::getpgrp()) {
                    libc::kill(pid, sig);
                }
            }
        }
    }
    // SAFETY: as above; the interrupted code reads its own `errno` back.
    unsafe { *libc::__errno_location() = errno };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_third_request_to_end_is_a_kill() {
        assert!(!becomes_a_kill(true, libc::SIGTERM, 1));
        assert!(!becomes_a_kill(true, libc::SIGINT, 2));
        assert!(becomes_a_kill(true, libc::SIGINT, 3));
        assert!(!becomes_a_kill(false, libc::SIGINT, 9));
        assert!(!becomes_a_kill(true, libc::SIGHUP, 9));
    }
}
