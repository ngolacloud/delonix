//! One change at a time per virtual machine (ADR-0152 D6).
//!
//! The engine's VM verbs read the record, ask the hypervisor, and write the
//! WHOLE record back at the end. Two of them on one VM lose one of the writes,
//! and a stop in the middle of an update's restart would be undone by its
//! start. So every RPC that changes a VM holds this lock, from the last read it
//! decides on to the record's last write.
//!
//! The lock is `flock` on a file under the state root, so it also holds between
//! two server processes (one exiting while systemd starts the next), and the
//! kernel releases it when the holder dies. It does NOT hold against the CLI,
//! which takes no such lock.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::Path;
use std::time::{Duration, Instant};

use tonic::Status;

/// How long a request waits for the one before it. Short of a whole update
/// across a restart, on purpose: a caller told to retry can, and one left
/// hanging cannot tell a queue from a dead server.
const WAIT: Duration = Duration::from_secs(30);

/// Held while the value lives.
#[derive(Debug)]
pub struct VmLock(#[allow(dead_code)] File);

/// Takes the lock of `<namespace>/<name>`, or refuses with `UNAVAILABLE` when
/// another change still holds it after [`WAIT`]. Call it only for a VM known to
/// be well named: both parts become a file name.
pub fn acquire(root: &Path, namespace: &str, name: &str) -> Result<VmLock, Status> {
    acquire_within(root, namespace, name, WAIT)
}

fn acquire_within(
    root: &Path,
    namespace: &str,
    name: &str,
    wait: Duration,
) -> Result<VmLock, Status> {
    let ns = if namespace.is_empty() {
        "default"
    } else {
        namespace
    };
    if !delonix_compute::vm::valid_vm_name(name) || !delonix_compute::vm::valid_vm_namespace(ns) {
        return Err(Status::invalid_argument(format!(
            "'{ns}/{name}' is not a valid virtual machine name"
        )));
    }
    // A lock that cannot be taken refuses: going on without it is the race.
    let io = |e: std::io::Error| Status::internal(format!("locking VM '{name}': {e}"));
    let dir = root.join("locks").join("vm");
    std::fs::create_dir_all(&dir).map_err(io)?;
    // `@` is in neither alphabet, so two different VMs never share a file.
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(format!("{ns}@{name}.lock")))
        .map_err(io)?;
    let deadline = Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(VmLock(file)),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(TryLockError::WouldBlock) => {
                return Err(Status::unavailable(format!(
                    "virtual machine '{name}' is being changed by another request; nothing was \
                     done — send this one again"
                )))
            }
            Err(TryLockError::Error(e)) => return Err(io(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_held_vm_refuses_the_next_change_and_frees_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let short = Duration::from_millis(60);
        let held = acquire(dir.path(), "", "web").unwrap();
        let err = acquire_within(dir.path(), "default", "web", short).unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unavailable);
        // The same name in another namespace is another VM.
        acquire_within(dir.path(), "team-a", "web", short).unwrap();
        drop(held);
        acquire_within(dir.path(), "", "web", short).unwrap();
    }

    #[test]
    fn a_name_that_is_a_path_never_reaches_the_disk() {
        let dir = tempfile::tempdir().unwrap();
        for (ns, name) in [("", "../x"), ("../..", "web"), ("", "")] {
            let err = acquire(dir.path(), ns, name).unwrap_err();
            assert_eq!(err.code(), tonic::Code::InvalidArgument, "{ns}/{name}");
        }
        assert!(!dir.path().join("locks").exists());
    }
}
