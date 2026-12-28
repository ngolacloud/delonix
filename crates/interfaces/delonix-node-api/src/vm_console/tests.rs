//! ADR-0153 over the real engine and record store, with a socket or a
//! pseudo-terminal standing in for the hypervisor's side of the console.
use super::*;
use crate::vms::{LocalVmReads, VmPort};
use delonix_compute::capability::{
    Capability, CapabilityState, HealthStatus, ProviderHealth, ProviderKind, ProviderReport,
};
use delonix_compute::vm_backend::{BackendRegistration, Boot, CreateStage, VmBackend, VmConfig};
use delonix_compute::Vm;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Once;
use tonic::Code;

const ID: &str = "fake-vm-console";
/// A hypervisor that does not implement `console`.
const NONE: &str = "fake-vm-console-none";

struct Fake(&'static str);

impl VmBackend for Fake {
    fn id(&self) -> &'static str {
        self.0
    }
    fn available(&self) -> bool {
        true
    }
    fn manages_own_storage(&self) -> bool {
        true
    }
    fn boot(
        &self,
        _: &Path,
        cfg: &VmConfig,
        _: &str,
        _: &dyn Fn(CreateStage),
    ) -> delonix_model::Result<Boot> {
        Ok(Boot {
            pid: None,
            tap: "tap".into(),
            mac: delonix_compute::vm_registry::mac_for(&cfg.name),
            api_socket: String::new(),
            ip: None,
            lease_floor: None,
        })
    }
    fn is_running(&self, vm: &Vm) -> bool {
        !vm.name.ends_with("-off")
    }
    fn ip(&self, _: &Vm) -> Option<String> {
        None
    }
    fn stop(&self, _: &Path, _: &Vm) -> delonix_model::Result<()> {
        Ok(())
    }
    fn console(&self, vmdir: &Path, vm: &Vm) -> delonix_model::Result<ConsoleEndpoint> {
        if self.0 == NONE {
            // The trait's own default, reached through a backend without one.
            return Bare.console(vmdir, vm);
        }
        let path = vmdir.join(format!("{}.console", vm.name));
        // The terminal test leaves the device's path in a file.
        Ok(match std::fs::read_to_string(vmdir.join("tty")) {
            Ok(tty) => ConsoleEndpoint::Terminal(tty.into()),
            Err(_) => ConsoleEndpoint::Socket(path),
        })
    }
}

/// Only what the trait requires, so `console` is the default.
struct Bare;

impl VmBackend for Bare {
    fn id(&self) -> &'static str {
        NONE
    }
    fn available(&self) -> bool {
        true
    }
    fn boot(
        &self,
        a: &Path,
        b: &VmConfig,
        c: &str,
        d: &dyn Fn(CreateStage),
    ) -> delonix_model::Result<Boot> {
        Fake(NONE).boot(a, b, c, d)
    }
    fn is_running(&self, vm: &Vm) -> bool {
        Fake(NONE).is_running(vm)
    }
    fn ip(&self, _: &Vm) -> Option<String> {
        None
    }
    fn stop(&self, _: &Path, _: &Vm) -> delonix_model::Result<()> {
        Ok(())
    }
}

fn seeded() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        for id in [ID, NONE] {
            delonix_vm::register_backend(BackendRegistration {
                id,
                aliases: &[],
                auto_selectable: false,
                new: Box::new(move || Ok(Box::new(Fake(id)) as Box<dyn VmBackend>)),
                report: Box::new(move || {
                    let health = ProviderHealth {
                        status: HealthStatus::Healthy,
                        reason: "Test",
                        message: String::new(),
                    };
                    ProviderReport::build(id, ProviderKind::Compute, true, health, |c| match c {
                        Capability::VmNamespaceIsolation => CapabilityState::Supported {
                            evidence: "test:fixture",
                        },
                        _ => CapabilityState::NotImplemented,
                    })
                }),
            })
            .unwrap();
        }
    });
}

struct Node {
    dir: tempfile::TempDir,
    vms: Arc<dyn VmPort>,
}

fn node_with(name: &str, backend: &str, namespace: &str, serial_capture: bool) -> Node {
    seeded();
    // Short on purpose: a UNIX socket path has a limit of about 108 bytes.
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    delonix_vm::create(
        dir.path(),
        &VmConfig {
            name: name.into(),
            disk: "fake.qcow2".into(),
            vcpus: 1,
            memory: "16M".into(),
            backend: Some(backend.into()),
            namespace: (!namespace.is_empty()).then(|| namespace.to_string()),
            serial_capture,
            ..Default::default()
        },
    )
    .unwrap();
    let vms = Arc::new(LocalVmReads(dir.path().to_path_buf()));
    Node { dir, vms }
}

type Typed = mpsc::Sender<Result<ConsoleRequest, Status>>;
type Seen = ReceiverStream<Result<ConsoleResponse, Status>>;

fn data(bytes: &[u8]) -> Result<ConsoleRequest, Status> {
    Ok(ConsoleRequest {
        frame: Some(Frame::Data(bytes.to_vec())),
    })
}

impl Node {
    fn vmdir(&self, namespace: &str) -> PathBuf {
        delonix_compute::vm::vms_root(self.dir.path(), namespace)
    }
    fn listen(&self, name: &str) -> UnixListener {
        UnixListener::bind(self.vmdir("default").join(format!("{name}.console"))).unwrap()
    }
    async fn open_in(
        &self,
        ns: &str,
        name: &str,
        take_over: bool,
    ) -> Result<(Typed, Seen), Status> {
        let (tx, rx) = mpsc::channel(8);
        tx.send(Ok(ConsoleRequest {
            frame: Some(Frame::Open(ConsoleOpen {
                name: name.into(),
                namespace: ns.into(),
                take_over,
            })),
        }))
        .await
        .unwrap();
        let root = self.dir.path().to_path_buf();
        let out = serve(root, Arc::clone(&self.vms), ReceiverStream::new(rx)).await?;
        Ok((tx, out))
    }
    async fn open(&self, name: &str) -> Result<(Typed, Seen), Status> {
        self.open_in("", name, false).await
    }
    async fn refusal(&self, name: &str) -> Status {
        self.open(name).await.expect_err("refused")
    }
}

/// The next item, or a failure instead of a hang.
async fn next(seen: &mut Seen) -> Option<Result<ConsoleResponse, Status>> {
    tokio::time::timeout(Duration::from_secs(10), seen.next())
        .await
        .expect("the stream neither answered nor ended")
}

/// Everything the guest wrote, up to `want` bytes.
async fn read_exact(seen: &mut Seen, want: usize) -> Vec<u8> {
    let mut got = Vec::new();
    while got.len() < want {
        got.extend(next(seen).await.expect("still open").unwrap().data);
    }
    got
}

fn accept(l: &UnixListener) -> UnixStream {
    let (s, _) = l.accept().unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s
}

fn read_guest(guest: &mut impl Read, want: usize) -> Vec<u8> {
    let mut got = vec![0; want];
    guest.read_exact(&mut got).unwrap();
    got
}

#[tokio::test(flavor = "multi_thread")]
async fn bytes_go_both_ways_untouched_and_the_guest_closing_ends_the_stream() {
    let n = node_with("c-both", ID, "", false);
    let l = n.listen("c-both");
    let (typed, mut seen) = n.open("c-both").await.unwrap();
    let mut guest = accept(&l);
    // Every byte value: nothing is an escape, nothing is translated.
    let all: Vec<u8> = (0..=255).collect();
    typed.send(data(&all)).await.unwrap();
    assert_eq!(read_guest(&mut guest, 256), all);
    guest.write_all(&all).unwrap();
    assert_eq!(read_exact(&mut seen, 256).await, all);
    drop(guest);
    assert!(next(&mut seen).await.is_none(), "a normal end, no error");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_terminal_console_is_raw_and_ends_when_the_hypervisor_lets_go() {
    let n = node_with("c-tty", ID, "", false);
    let (master, slave) = crate::container_exec::open_pty().unwrap();
    let tty = std::fs::read_link(format!("/proc/self/fd/{}", slave.as_raw_fd())).unwrap();
    std::fs::write(n.vmdir("default").join("tty"), tty.to_str().unwrap()).unwrap();
    let (typed, mut seen) = n.open("c-tty").await.unwrap();
    drop(slave);
    let mut guest = std::fs::File::from(master);
    // Cooked, `\n` would become `\r\n` and `\x03` a signal.
    typed.send(data(b"ls\n\x03")).await.unwrap();
    assert_eq!(read_guest(&mut guest, 4), b"ls\n\x03");
    // No newline: a line discipline would hold it back, and echo it.
    guest.write_all(b"login: ").unwrap();
    assert_eq!(read_exact(&mut seen, 7).await, b"login: ");
    drop(guest);
    assert!(next(&mut seen).await.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_session_is_refused_and_a_take_over_ends_the_first() {
    let n = node_with("c-two", ID, "", false);
    let l = n.listen("c-two");
    let (_typed, mut first) = n.open("c-two").await.unwrap();
    let mut guest = accept(&l);
    let err = n.refusal("c-two").await;
    assert_eq!(err.code(), Code::FailedPrecondition);
    assert!(err.message().contains("take_over"), "{err}");
    // The refusal did not touch the session that is there.
    guest.write_all(b"a").unwrap();
    assert_eq!(read_exact(&mut first, 1).await, b"a");

    let (_typed2, mut second) = n.open_in("", "c-two", true).await.unwrap();
    let ended = next(&mut first).await.unwrap().unwrap_err();
    assert_eq!(ended.code(), Code::Aborted);
    accept(&l).write_all(b"b").unwrap();
    assert_eq!(read_exact(&mut second, 1).await, b"b");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_console_is_free_again_after_either_way_of_leaving() {
    let n = node_with("c-free", ID, "", false);
    let l = n.listen("c-free");
    let reopen = || async {
        for _ in 0..200 {
            match n.open("c-free").await {
                Ok(s) => return s,
                Err(e) => assert_eq!(e.code(), Code::FailedPrecondition, "{e}"),
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the console was never released");
    };
    // The client ends its request stream.
    let (typed, mut seen) = n.open("c-free").await.unwrap();
    let _g1 = accept(&l);
    drop(typed);
    assert!(next(&mut seen).await.is_none());
    // The client drops the call while the guest is silent.
    let (typed, seen) = reopen().await;
    let _g2 = accept(&l);
    drop(seen);
    let _again = reopen().await;
    drop(typed);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_open_does_not_keep_the_console() {
    let n = node_with("c-fail", ID, "", false);
    // Nothing listens yet.
    let err = n.refusal("c-fail").await;
    assert_eq!(err.code(), Code::FailedPrecondition);
    assert!(err.message().contains("cannot be opened"), "{err}");
    let _l = n.listen("c-fail");
    n.open("c-fail").await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn what_has_no_console_is_refused_by_reason() {
    let n = node_with("c-off", ID, "", false);
    let err = n.refusal("c-off").await;
    assert_eq!(err.code(), Code::FailedPrecondition);
    assert!(err.message().contains("not running"), "{err}");
    assert_eq!(n.refusal("nobody").await.code(), Code::NotFound);
    for bad in ["../x", "", "-c"] {
        assert_eq!(n.refusal(bad).await.code(), Code::InvalidArgument, "{bad}");
    }

    let n = node_with("c-file", ID, "", true);
    let err = n.refusal("c-file").await;
    assert_eq!(err.code(), Code::FailedPrecondition);
    assert!(err.message().contains("to a file"), "{err}");

    let n = node_with("c-none", NONE, "", false);
    let err = n.refusal("c-none").await;
    assert!(err.message().contains("not supported on the"), "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_vm_is_reached_in_its_own_namespace_only() {
    let n = node_with("c-ns", ID, "team-a", false);
    let path = n.vmdir("team-a").join("c-ns.console");
    let l = UnixListener::bind(path).unwrap();
    assert_eq!(n.refusal("c-ns").await.code(), Code::NotFound);
    // Asking in a namespace nobody created does not create it.
    let err = n.open_in("team-b", "c-ns", false).await.err().unwrap();
    assert_eq!(err.code(), Code::NotFound);
    assert!(!n.vmdir("team-b").exists());
    let (_typed, mut seen) = n.open_in("team-a", "c-ns", false).await.unwrap();
    accept(&l).write_all(b"hi").unwrap();
    assert_eq!(read_exact(&mut seen, 2).await, b"hi");
}

#[tokio::test(flavor = "multi_thread")]
async fn open_comes_first_and_once() {
    let n = node_with("c-order", ID, "", false);
    for first in [None, Some(data(b"x"))] {
        let (tx, rx) = mpsc::channel(1);
        if let Some(f) = first {
            tx.send(f).await.unwrap();
        }
        drop(tx);
        let root = n.dir.path().to_path_buf();
        let out = serve(root, Arc::clone(&n.vms), ReceiverStream::new(rx)).await;
        assert_eq!(out.unwrap_err().code(), Code::InvalidArgument);
    }
    let _l = n.listen("c-order");
    let (typed, mut seen) = n.open("c-order").await.unwrap();
    typed
        .send(Ok(ConsoleRequest {
            frame: Some(Frame::Open(ConsoleOpen::default())),
        }))
        .await
        .unwrap();
    let err = next(&mut seen).await.unwrap().unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument);
}
