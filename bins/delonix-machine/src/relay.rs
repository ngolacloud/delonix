//! Hands the signals this client receives to the command running in the guest.
//!
//! The command is not a child of this process, only the `ssh` that carries it is:
//! ending that one left the command, and the container a foreground `run` waits
//! on, running in the guest with nobody attached (#1753).

use std::io::Read;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicI32, Ordering};

const RELAYED: [(i32, &str); 4] = [
    (libc::SIGHUP, "HUP"),
    (libc::SIGINT, "INT"),
    (libc::SIGQUIT, "QUIT"),
    (libc::SIGTERM, "TERM"),
];

/// Names, in the guest, the process one invocation of this client started.
pub const TOKEN_ENV: &str = "DELONIX_CLIENT_TOKEN";

/// After this many requests to end that changed nothing, the client gives up on the
/// guest and ends by itself.
const PATIENCE: usize = 4;

static PIPE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(sig: i32) {
    let byte = [sig as u8];
    // SAFETY: `write` is async-signal-safe; a bad descriptor only fails.
    unsafe {
        libc::write(PIPE.load(Ordering::SeqCst), byte.as_ptr().cast(), 1);
    }
}

/// A value no two invocations share.
pub fn token() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    format!("{:x}-{now:x}", std::process::id())
}

/// Starts `cmd` (the `ssh`) and waits for it, calling `send` with the name of each
/// signal this process receives meanwhile. The `ssh` itself never sees them: a Ctrl-C
/// goes to the whole process group, and it would take the session down before the
/// guest's command could end and say how.
pub fn wait(
    cmd: &mut Command,
    send: impl Fn(&str) + Send + 'static,
) -> std::io::Result<std::process::ExitStatus> {
    let (reader, writer) = pipe()?;
    // Blocked, not ignored: `ssh` leaves an ignored signal alone when it opens the
    // connection, but not when it shares one that is open, where it installs its own
    // handler and ends with 255. A mask survives the `exec` and it never clears it.
    // SAFETY: async-signal-safe calls on a set this frame owns, in the forked child.
    unsafe {
        cmd.pre_exec(|| {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            for (sig, _) in RELAYED {
                libc::sigaddset(&mut set, sig);
            }
            match libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) {
                0 => Ok(()),
                _ => Err(std::io::Error::last_os_error()),
            }
        });
    }
    PIPE.store(writer.as_raw_fd(), Ordering::SeqCst);
    let mut before = Vec::new();
    for (sig, _) in RELAYED {
        // SAFETY: `on_signal` only calls `write`.
        let old = unsafe { libc::signal(sig, on_signal as *const () as libc::sighandler_t) };
        if old == libc::SIG_IGN {
            // `nohup`: ignored on purpose.
            // SAFETY: puts back what was read one line above.
            unsafe { libc::signal(sig, old) };
        } else {
            before.push((sig, old));
        }
    }
    let waited = cmd.spawn().and_then(|mut child: Child| {
        let ssh = child.id() as i32;
        std::thread::spawn(move || relay(reader, ssh, send));
        child.wait()
    });
    for (sig, old) in before {
        // SAFETY: puts back a disposition this process had before.
        unsafe { libc::signal(sig, old) };
    }
    PIPE.store(-1, Ordering::SeqCst);
    // Ends the thread, which reads the other end.
    drop(writer);
    waited
}

fn relay(reader: OwnedFd, ssh: i32, send: impl Fn(&str)) {
    let mut asked = 0;
    for sig in std::io::BufReader::new(std::fs::File::from(reader))
        .bytes()
        .map_while(Result::ok)
    {
        let Some((_, name)) = RELAYED.iter().find(|(s, _)| *s == i32::from(sig)) else {
            continue;
        };
        asked += 1;
        if asked >= PATIENCE {
            eprintln!(
                "delonix: the guest does not answer to signals; leaving. What it was running may \
                 still be there: `delonix container ls`"
            );
            // SAFETY: our own child, not reaped while the main thread waits for it.
            unsafe { libc::kill(ssh, libc::SIGKILL) };
            return;
        }
        send(name);
    }
}

fn pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    use std::os::fd::FromRawFd;
    let mut fds = [0i32; 2];
    // SAFETY: `pipe` fills the two descriptors, which nobody else owns yet; both are
    // close-on-exec so the `ssh` does not hold them open.
    unsafe {
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        for fd in fds {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
        Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])))
    }
}

/// The shell that delivers `signal` in the guest to the process started with
/// `token`. PURE.
///
/// Everything that process started has the token too, so the one meant is the one
/// whose parent does not. A helper that outlives a command (the network's) is
/// handed to `systemd` or pid 1, and is never the one.
pub fn deliver_script(token: &str, signal: &str) -> String {
    let mark = format!("{TOKEN_ENV}={token}");
    format!(
        "for e in $(grep -lzxs '{mark}' /proc/[0-9]*/environ); do \
         p=${{e#/proc/}}; p=${{p%/environ}}; \
         pp=$(awk '/^PPid:/{{print $2}}' \"/proc/$p/status\" 2>/dev/null); \
         [ -n \"$pp\" ] || continue; [ \"$pp\" != 1 ] || continue; \
         [ \"$(cat \"/proc/$pp/comm\" 2>/dev/null)\" != systemd ] || continue; \
         grep -qzxs '{mark}' \"/proc/$pp/environ\" && continue; \
         kill -s {signal} \"$p\"; done"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signal_is_handed_on_and_the_command_still_says_how_it_ended() {
        let (tx, rx) = std::sync::mpsc::channel();
        let me = std::process::id();
        let mut cmd = Command::new("sh");
        // The child ignores the signal that ends this test's process by default.
        cmd.args([
            "-c",
            &format!("sleep 0.3; kill -TERM {me}; sleep 0.5; exit 7"),
        ]);
        let status = wait(&mut cmd, move |s| tx.send(s.to_string()).unwrap()).unwrap();
        assert_eq!(status.code(), Some(7));
        assert_eq!(rx.recv().unwrap(), "TERM");
    }

    #[test]
    fn the_script_names_the_token_and_the_signal() {
        let s = deliver_script("ab-1", "TERM");
        assert!(s.contains("DELONIX_CLIENT_TOKEN=ab-1"), "{s}");
        assert!(s.contains("kill -s TERM"), "{s}");
    }
}
