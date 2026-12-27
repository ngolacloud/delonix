//! `VirtualMachineService::Console` (ADR-0153): the serial console of a running
//! VM as a bidirectional gRPC stream of raw bytes.
//!
//! The provider says WHERE the console is ([`ConsoleEndpoint`]); this module
//! opens it and moves the bytes. Unlike `ContainerService.Exec` there is no
//! child process, so nothing here re-executes the CLI.
//!
//! One session per VM (D3), counted in this process. The order in [`serve`]
//! matters: the session is claimed BEFORE the console is opened, because on
//! some hypervisors a second connection displaces the first one.

use std::collections::BTreeMap;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use delonix_compute::vm_backend::ConsoleEndpoint;
use tokio::io::unix::AsyncFd;
use tokio::sync::{mpsc, Notify};
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::{Stream, StreamExt};
use tonic::Status;

use crate::proto::v1::{console_request::Frame, ConsoleOpen, ConsoleRequest, ConsoleResponse};

const BUF: usize = 4096;

/// How long a take-over waits for the session it ended to let go.
const HANDOVER: Duration = Duration::from_secs(5);

/// The open sessions of this process: which one holds a VM, and how to end it.
static SESSIONS: Mutex<BTreeMap<PathBuf, (u64, Arc<Notify>)>> = Mutex::new(BTreeMap::new());

fn sessions() -> MutexGuard<'static, BTreeMap<PathBuf, (u64, Arc<Notify>)>> {
    SESSIONS.lock().unwrap_or_else(|e| e.into_inner())
}

/// This VM's one session. Frees it on drop.
struct Session {
    key: PathBuf,
    id: u64,
    /// Told when another client takes the console over.
    ended: Arc<Notify>,
}

impl Drop for Session {
    fn drop(&mut self) {
        let mut all = sessions();
        if all.get(&self.key).is_some_and(|(id, _)| *id == self.id) {
            all.remove(&self.key);
        }
    }
}

/// Claims the console of `vm_ref`, ending the session that has it when
/// `take_over` says so.
async fn claim(root: &Path, vm_ref: &str, take_over: bool) -> Result<Session, Status> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let key = root.join(vm_ref);
    let deadline = Instant::now() + HANDOVER;
    loop {
        {
            let mut all = sessions();
            match all.get(&key) {
                None => {
                    let id = NEXT.fetch_add(1, Ordering::Relaxed);
                    let ended = Arc::new(Notify::new());
                    all.insert(key.clone(), (id, Arc::clone(&ended)));
                    return Ok(Session { key, id, ended });
                }
                Some(_) if !take_over => {
                    return Err(Status::failed_precondition(format!(
                        "the console of virtual machine '{vm_ref}' is open in another session — \
                         set take_over to end that one"
                    )))
                }
                Some((_, ended)) => ended.notify_one(),
            }
        }
        if Instant::now() >= deadline {
            return Err(Status::unavailable(format!(
                "the session on the console of virtual machine '{vm_ref}' did not end; try again"
            )));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The first frame must be `open`: refused before anything is looked up.
fn open_of(first: Option<ConsoleRequest>) -> Result<ConsoleOpen, Status> {
    match first {
        Some(ConsoleRequest {
            frame: Some(Frame::Open(open)),
        }) => Ok(open),
        Some(_) => Err(Status::invalid_argument(
            "Console: the first frame must be `open`",
        )),
        None => Err(Status::invalid_argument(
            "Console: the stream closed before the `open` frame",
        )),
    }
}

/// Where the console of `<namespace>/<name>` is, or the refusal (D5).
fn locate(
    vms: &dyn crate::vms::VmPort,
    namespace: &str,
    name: &str,
) -> Result<ConsoleEndpoint, Status> {
    // Qualified: a VM's name is unique in its namespace, not on the node.
    let vm_ref = format!("{namespace}/{name}");
    let vm = vms.status(&vm_ref).map_err(|e| {
        if e.is_not_found() {
            Status::not_found(format!(
                "virtual machine '{name}' in namespace '{namespace}'"
            ))
        } else {
            crate::network_ops::status_of(&e)
        }
    })?;
    if vm.status != delonix_model::records::Status::Running {
        return Err(Status::failed_precondition(format!(
            "virtual machine '{name}' is not running ({}), so it has no console to attach to",
            vm.status
        )));
    }
    if vm.boot.serial_capture {
        return Err(Status::failed_precondition(format!(
            "virtual machine '{name}' captures its serial console to a file, so there is no \
             interactive console to attach to"
        )));
    }
    vms.console(&vm_ref)
        .map_err(|e| crate::network_ops::status_of(&e))
}

/// Opens the host end of a console, non-blocking.
fn attach(endpoint: &ConsoleEndpoint) -> std::io::Result<OwnedFd> {
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
    let fd: OwnedFd = match endpoint {
        ConsoleEndpoint::Socket(path) => std::os::unix::net::UnixStream::connect(path)?.into(),
        ConsoleEndpoint::Terminal(path) => {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                // NOCTTY: a server with no terminal must not acquire the guest's.
                .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
                .open(path)?;
            if !file.metadata()?.file_type().is_char_device() {
                return Err(std::io::Error::other("the console is not a terminal"));
            }
            // SAFETY: `termios` is plain integers, valid when zeroed; the
            // descriptor is open for the whole block.
            unsafe {
                let mut t: libc::termios = std::mem::zeroed();
                if libc::tcgetattr(file.as_raw_fd(), &mut t) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // Raw, or the line discipline would echo and edit the bytes.
                libc::cfmakeraw(&mut t);
                if libc::tcsetattr(file.as_raw_fd(), libc::TCSANOW, &t) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            file.into()
        }
    };
    crate::container_exec::set_nonblocking(&fd);
    Ok(fd)
}

/// `Console`: claims the VM's session, opens its console, and hands back the
/// outbound stream. `inbound` past its first frame is what the client types.
pub async fn serve<S>(
    root: PathBuf,
    vms: Arc<dyn crate::vms::VmPort>,
    mut inbound: S,
) -> Result<ReceiverStream<Result<ConsoleResponse, Status>>, Status>
where
    S: Stream<Item = Result<ConsoleRequest, Status>> + Send + Unpin + 'static,
{
    let open = open_of(inbound.next().await.transpose()?)?;
    let namespace = if open.namespace.is_empty() {
        "default".to_string()
    } else {
        open.namespace
    };
    let name = open.name;
    if !delonix_compute::vm::valid_vm_name(&name)
        || !delonix_compute::vm::valid_vm_namespace(&namespace)
    {
        return Err(Status::invalid_argument(format!(
            "Console: '{namespace}/{name}' is not a valid virtual machine name"
        )));
    }
    let vm_ref = format!("{namespace}/{name}");

    // Located first, so a refusal never ends somebody else's session.
    let endpoint = {
        let (vms, namespace, name) = (Arc::clone(&vms), namespace.clone(), name.clone());
        blocking(move || locate(&*vms, &namespace, &name)).await??
    };
    let session = claim(&root, &vm_ref, open.take_over).await?;
    let guest = blocking(move || attach(&endpoint)).await?.map_err(|e| {
        Status::failed_precondition(format!(
            "the console of virtual machine '{vm_ref}' cannot be opened: {e}"
        ))
    })?;
    // SAFETY: `register` asks that the descriptor stay open while the `AsyncFd`
    // lives; it is moved in and closed once, on drop.
    let guest = unsafe { AsyncFd::register(guest) }
        .map_err(|e| Status::internal(format!("console: watching the descriptor: {e}")))?;

    let (tx, rx) = mpsc::channel(64);
    tracing::info!(vm = %vm_ref, take_over = open.take_over, "vm console opened");
    tokio::spawn(async move {
        let last = tokio::select! {
            () = from_guest(&guest, &tx) => None,
            status = to_guest(&guest, &mut inbound) => status,
            () = session.ended.notified() => Some(Status::aborted(
                "another client took this console over",
            )),
            // The client dropped the call; nothing else would notice while the
            // guest is silent.
            () = tx.closed() => None,
        };
        // Released before the farewell: a client that reads slowly must not
        // hold the console.
        drop(guest);
        drop(session);
        tracing::info!(vm = %vm_ref, "vm console closed");
        if let Some(status) = last {
            let _ = tx.send(Err(status)).await;
        }
    });
    Ok(ReceiverStream::new(rx))
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, Status> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| Status::internal(format!("console: a blocking step panicked: {e}")))
}

/// Guest → client, until the guest's side closes or the client is gone.
async fn from_guest(guest: &AsyncFd<OwnedFd>, tx: &mpsc::Sender<Result<ConsoleResponse, Status>>) {
    loop {
        let Ok(mut ready) = guest.readable().await else {
            return;
        };
        let read = ready.try_io(|fd| {
            let mut data = vec![0u8; BUF];
            // SAFETY: `data` is a live buffer passed with its exact length, and
            // `fd` is open for the duration of the call.
            let n = unsafe { libc::read(fd.as_raw_fd(), data.as_mut_ptr().cast(), data.len()) };
            if n < 0 {
                return Err(std::io::Error::last_os_error());
            }
            data.truncate(n as usize);
            Ok(data)
        });
        match read {
            Err(_would_block) => continue,
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            // A terminal whose other side closed reads EIO; a socket reads 0.
            Ok(Err(_)) => return,
            Ok(Ok(data)) if data.is_empty() => return,
            Ok(Ok(data)) => {
                if tx.send(Ok(ConsoleResponse { data })).await.is_err() {
                    return;
                }
            }
        }
    }
}

/// Client → guest, until the client ends its stream. `Some` is what to tell a
/// client that broke the protocol.
async fn to_guest<S>(guest: &AsyncFd<OwnedFd>, inbound: &mut S) -> Option<Status>
where
    S: Stream<Item = Result<ConsoleRequest, Status>> + Unpin,
{
    while let Some(Ok(req)) = inbound.next().await {
        match req.frame {
            Some(Frame::Data(data)) => {
                if crate::container_exec::write_master(guest, &data)
                    .await
                    .is_err()
                {
                    return None;
                }
            }
            Some(Frame::Open(_)) => {
                return Some(Status::invalid_argument(
                    "Console: `open` is the first frame, exactly once",
                ))
            }
            None => {}
        }
    }
    None
}

#[cfg(test)]
mod tests;
