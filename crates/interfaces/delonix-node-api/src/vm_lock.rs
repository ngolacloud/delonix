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

use crate::operations::{self, Record};

/// How long a request waits for the one before it. Short of a whole update
/// across a restart, on purpose: a caller told to retry can, and one left
/// hanging cannot tell a queue from a dead server.
const WAIT: Duration = Duration::from_secs(30);

/// Held while the value lives.
#[derive(Debug)]
pub struct VmLock(#[allow(dead_code)] File);

/// The request a turn is for, as [`operations::begin`] will be given it.
pub struct Request<'a> {
    pub verb: &'a str,
    pub target: &'a str,
    pub request_id: &'a str,
    pub fingerprint: &'a str,
}

/// What waiting for a VM gave.
#[derive(Debug)]
pub enum Turn {
    /// The VM is this request's to change while the lock lives.
    Mine(VmLock),
    /// The same `request_id` got there first, perhaps while this one waited:
    /// its operation is the answer, finished or not.
    Answered(Box<Record>),
}

/// Waits for `<namespace>/<name>` to be free, or for the same request to be
/// answered, whichever comes first. `UNAVAILABLE` after [`WAIT`].
pub fn turn(root: &Path, namespace: &str, name: &str, req: &Request<'_>) -> Result<Turn, Status> {
    turn_within(root, namespace, name, req, WAIT)
}

fn turn_within(
    root: &Path,
    namespace: &str,
    name: &str,
    req: &Request<'_>,
    wait: Duration,
) -> Result<Turn, Status> {
    let file = open(root, namespace, name)?;
    let deadline = Instant::now() + wait;
    loop {
        // The lock first: a record found under it, or while somebody else has
        // it, was begun by the same request either way.
        let mine = try_take(&file, name)?;
        if let Some(found) =
            operations::replay(root, req.verb, req.target, req.request_id, req.fingerprint)?
        {
            return Ok(Turn::Answered(Box::new(found)));
        }
        if mine {
            return Ok(Turn::Mine(VmLock(file)));
        }
        pause(name, deadline)?;
    }
}

/// [`turn`] for a change that has no operation to answer with (pause, resume).
pub fn acquire(root: &Path, namespace: &str, name: &str) -> Result<VmLock, Status> {
    acquire_within(root, namespace, name, WAIT)
}

fn acquire_within(
    root: &Path,
    namespace: &str,
    name: &str,
    wait: Duration,
) -> Result<VmLock, Status> {
    let file = open(root, namespace, name)?;
    let deadline = Instant::now() + wait;
    while !try_take(&file, name)? {
        pause(name, deadline)?;
    }
    Ok(VmLock(file))
}

/// The lock file of `<namespace>/<name>`. Both parts become a file name, so
/// both are held to their alphabet first.
fn open(root: &Path, namespace: &str, name: &str) -> Result<File, Status> {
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
    let dir = root.join("locks").join("vm");
    std::fs::create_dir_all(&dir)
        .and_then(|()| {
            // `@` is in neither alphabet, so two different VMs never share a file.
            OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(dir.join(format!("{ns}@{name}.lock")))
        })
        .map_err(|e| Status::internal(format!("locking VM '{name}': {e}")))
}

fn try_take(file: &File, name: &str) -> Result<bool, Status> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => Err(Status::internal(format!("locking VM '{name}': {e}"))),
    }
}

fn pause(name: &str, deadline: Instant) -> Result<(), Status> {
    if Instant::now() >= deadline {
        return Err(Status::unavailable(format!(
            "virtual machine '{name}' is being changed by another request; nothing was done — \
             send this one again"
        )));
    }
    std::thread::sleep(Duration::from_millis(50));
    Ok(())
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
        // Over REST too it is «send it again», not a failure of the server.
        let (e, http) = crate::service::engine_error(&err);
        assert_eq!((http.as_u16(), e.code()), (503, "DX_UNAVAILABLE"), "{e}");
        // The same name in another namespace is another VM.
        acquire_within(dir.path(), "team-a", "web", short).unwrap();
        drop(held);
        acquire_within(dir.path(), "", "web", short).unwrap();
    }

    /// Queued behind another change, a retry is answered as soon as its twin
    /// has begun — not told «nothing was done» when the wait runs out.
    #[test]
    fn a_waiting_retry_gets_the_operation_its_twin_began() {
        let dir = tempfile::tempdir().unwrap();
        let _held = acquire(dir.path(), "", "web").unwrap();
        let req = Request {
            verb: "delete",
            target: "VirtualMachine/web",
            request_id: "r1",
            fingerprint: "",
        };
        let short = Duration::from_millis(60);
        let err = turn_within(dir.path(), "", "web", &req, short).unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unavailable);
        let begun = operations::begin(dir.path(), req.verb, req.target, "r1", "").unwrap();
        let operations::Begun::New(rec) = begun else {
            panic!("{begun:?}")
        };
        match turn_within(dir.path(), "", "web", &req, short).unwrap() {
            Turn::Answered(found) => assert_eq!(found.id, rec.id),
            other => panic!("{other:?}"),
        }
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
