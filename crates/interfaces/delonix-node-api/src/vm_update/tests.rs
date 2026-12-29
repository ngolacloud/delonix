//! Every rule of ADR-0152 at the RPC: over the real engine and record store,
//! with a fake hypervisor.
use super::*;
use crate::proto::v1::{GetVirtualMachineRequest, OperationState};
use crate::vms::{LocalVmReads, VmPort};
use delonix_compute::capability::{
    Capability, CapabilityState, HealthStatus, ProviderHealth, ProviderKind, ProviderReport,
};
use delonix_compute::vm_backend::{
    BackendRegistration, Boot, CreateStage, HotplugOutcome, VmBackend, VmConfig,
};
use delonix_compute::Vm;
use delonix_model::Error;
use std::collections::HashMap;
use std::sync::{Mutex, Once, OnceLock};

const GIB: i64 = 1 << 30;
const MIB: i64 = 1 << 20;

/// What the fake hypervisor holds per VM name (every test uses its own names).
#[derive(Default, Clone)]
struct Guest {
    running: bool,
    disk: u64,
    calls: Vec<String>,
    /// Refuses to boot with more vCPUs than this.
    boots_up_to: Option<u32>,
    fail_reshape: bool,
    /// The guest never confirms a live addition.
    silent: bool,
    /// How long a stop takes, for the races.
    slow_stop_ms: u64,
}

fn guests() -> &'static Mutex<HashMap<String, Guest>> {
    static G: OnceLock<Mutex<HashMap<String, Guest>>> = OnceLock::new();
    G.get_or_init(Default::default)
}

fn guest<T>(name: &str, f: impl FnOnce(&mut Guest) -> T) -> T {
    f(guests().lock().unwrap().entry(name.into()).or_default())
}

fn calls(name: &str) -> Vec<String> {
    guest(name, |g| g.calls.clone())
}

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
        guest(&cfg.name, |g| {
            g.calls.push(format!("boot {} {}", cfg.vcpus, cfg.memory));
            if g.boots_up_to.is_some_and(|n| cfg.vcpus > n) {
                return Err(Error::Invalid("the domain does not start".into()));
            }
            g.running = true;
            g.disk = g.disk.max(2 * GIB as u64);
            Ok(Boot {
                pid: None,
                tap: "tap".into(),
                mac: delonix_compute::vm_registry::mac_for(&cfg.name),
                api_socket: String::new(),
                ip: None,
                lease_floor: None,
            })
        })
    }
    fn is_running(&self, vm: &Vm) -> bool {
        guest(&vm.name, |g| g.running)
    }
    fn ip(&self, _: &Vm) -> Option<String> {
        None
    }
    fn stop(&self, _: &Path, vm: &Vm) -> delonix_model::Result<()> {
        let slow = guest(&vm.name, |g| g.slow_stop_ms);
        std::thread::sleep(Duration::from_millis(slow));
        guest(&vm.name, |g| {
            g.calls.push("stop".into());
            g.running = false;
        });
        Ok(())
    }
    fn resize_cold(&self, _: &Path, vm: &Vm, vcpus: u32, mib: u64) -> delonix_model::Result<()> {
        guest(&vm.name, |g| {
            g.calls.push(format!("reshape {vcpus} {mib}"));
            if g.fail_reshape {
                return Err(Error::Invalid("the reshape failed".into()));
            }
            Ok(())
        })
    }
    fn resize_disk(&self, _: &Path, vm: &Vm, bytes: u64) -> delonix_model::Result<()> {
        guest(&vm.name, |g| {
            g.calls.push(format!("disk {bytes}"));
            g.disk = bytes;
        });
        Ok(())
    }
    fn boot_disk_bytes(&self, _: &Path, vm: &Vm) -> delonix_model::Result<u64> {
        Ok(guest(&vm.name, |g| g.disk))
    }
    fn hotplug_add_cpu(
        &self,
        _: &Path,
        vm: &Vm,
        n: u32,
        _: Duration,
    ) -> delonix_model::Result<(u32, HotplugOutcome)> {
        guest(&vm.name, |g| {
            g.calls.push(format!("hotplug {n}"));
            let outcome = if g.silent {
                HotplugOutcome::Partial {
                    reason: "no agent".into(),
                }
            } else {
                HotplugOutcome::Complete
            };
            Ok((n, outcome))
        })
    }
}

const FULL: &str = "fake-vm-update";
/// The same hypervisor declaring neither a cold resize nor a disk resize.
const BARE: &str = "fake-vm-update-bare";

fn seeded() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        for id in [FULL, BARE] {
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
                        Capability::VmResizeCold
                        | Capability::VmDiskResize
                        | Capability::VmHotplugCpuAdd
                            if id == FULL =>
                        {
                            CapabilityState::Supported {
                                evidence: "test:fixture",
                            }
                        }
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
    vms: LocalVmReads,
}

/// A node with one RUNNING VM: 1 vCPU, 64 MiB, a 2 GiB disk, and room for live
/// growth to 4 vCPUs.
fn node_with(name: &str, backend: &str, namespace: &str) -> Node {
    seeded();
    let dir = tempfile::tempdir().unwrap();
    delonix_vm::create(
        dir.path(),
        &VmConfig {
            name: name.into(),
            disk: "fake.qcow2".into(),
            vcpus: 1,
            vcpus_max: Some(4),
            memory: "64M".into(),
            backend: Some(backend.into()),
            namespace: (!namespace.is_empty()).then(|| namespace.to_string()),
            ..Default::default()
        },
    )
    .unwrap();
    guest(name, |g| g.calls.clear());
    let vms = LocalVmReads(dir.path().to_path_buf());
    Node { dir, vms }
}

fn node(name: &str) -> Node {
    node_with(name, FULL, "")
}

impl Node {
    fn update(&self, req: &UpdateVirtualMachineRequest) -> Result<Operation, Status> {
        update_in(self.dir.path(), &self.vms, req)
    }
    fn operations(&self) -> usize {
        std::fs::read_dir(self.dir.path().join("operations")).map_or(0, |d| d.count())
    }
    fn etag(&self, name: &str) -> String {
        let req = GetVirtualMachineRequest {
            name: name.into(),
            namespace: String::new(),
        };
        crate::vms::get_in(self.dir.path(), &self.vms, &req)
            .unwrap()
            .meta
            .unwrap()
            .etag
    }
    fn vm(&self, name: &str) -> Vm {
        self.vms.status(name).unwrap()
    }
}

/// A request masking exactly the sizes given.
fn req(
    name: &str,
    vcpus: Option<i32>,
    memory: Option<i64>,
    disk: Option<i64>,
) -> UpdateVirtualMachineRequest {
    let mut paths = Vec::new();
    paths.extend(vcpus.map(|_| "spec.vcpus".to_string()));
    paths.extend(memory.map(|_| "spec.memory_bytes".to_string()));
    paths.extend(disk.map(|_| "spec.disk_bytes".to_string()));
    UpdateVirtualMachineRequest {
        name: name.into(),
        spec: Some(VirtualMachineSpec {
            vcpus: vcpus.unwrap_or_default(),
            memory_bytes: memory.unwrap_or_default(),
            disk_bytes: disk.unwrap_or_default(),
            ..Default::default()
        }),
        update_mask: Some(pbjson_types::FieldMask { paths }),
        ..Default::default()
    }
}

fn dx(status: &Status) -> &str {
    status
        .metadata()
        .get(crate::network_ops::DX_METADATA)
        .map_or("", |v| v.to_str().unwrap())
}

fn succeeded(op: &Operation) {
    assert_eq!(op.state, OperationState::Succeeded as i32, "{op:?}");
}

fn failure(op: &Operation) -> (String, String) {
    assert_eq!(op.state, OperationState::Failed as i32, "{op:?}");
    let e = op.error.clone().unwrap();
    (
        e.metadata.get("dx").cloned().unwrap_or_default(),
        e.metadata["message"].clone(),
    )
}

#[test]
fn the_mask_is_required_and_names_only_what_is_served() {
    let n = node("up-mask");
    let with = |paths: &[&str]| UpdateVirtualMachineRequest {
        update_mask: Some(pbjson_types::FieldMask {
            paths: paths.iter().map(|p| p.to_string()).collect(),
        }),
        ..req("up-mask", Some(2), None, None)
    };
    let code = |r: UpdateVirtualMachineRequest| n.update(&r).unwrap_err().code();
    use tonic::Code::{InvalidArgument, Unimplemented};
    assert_eq!(code(with(&[])), InvalidArgument);
    let none = UpdateVirtualMachineRequest {
        update_mask: None,
        ..with(&[])
    };
    assert_eq!(code(none), InvalidArgument);
    assert_eq!(code(with(&["spec.nope"])), InvalidArgument);
    assert_eq!(code(with(&["spec.vcpus", "spec.networks"])), Unimplemented);
    assert_eq!(code(with(&["spec"])), Unimplemented);
    let err = n.update(&with(&["spec.image"])).unwrap_err();
    assert!(err.message().contains("spec.image"), "{err}");
    // Masked and not a size: a zero is not «the image's default» here.
    assert_eq!(code(req("up-mask", Some(0), None, None)), InvalidArgument);
    assert_eq!(code(req("up-mask", None, Some(-1), None)), InvalidArgument);
    assert_eq!((n.operations(), calls("up-mask").len()), (0, 0));
}

#[test]
fn a_field_outside_the_mask_is_untouched() {
    let n = node("up-outside");
    let mut r = req("up-outside", Some(2), None, None);
    r.spec.as_mut().unwrap().memory_bytes = 512 * MIB;
    succeeded(&n.update(&r).unwrap());
    let vm = n.vm("up-outside");
    assert_eq!((vm.vcpus, vm.memory.as_str()), (2, "64M"));
}

#[test]
fn a_stale_etag_is_a_failed_precondition_and_nothing_changes() {
    let n = node("up-etag");
    let read = n.etag("up-etag");
    let first = UpdateVirtualMachineRequest {
        etag: read.clone(),
        ..req("up-etag", Some(2), None, None)
    };
    succeeded(&n.update(&first).unwrap());
    let ops = n.operations();
    let second = UpdateVirtualMachineRequest {
        etag: read,
        ..req("up-etag", Some(3), None, None)
    };
    let err = n.update(&second).unwrap_err();
    assert_eq!(err.code(), tonic::Code::FailedPrecondition);
    assert!(err
        .metadata()
        .contains_key(crate::network_ops::STALE_ETAG_METADATA));
    assert_eq!((n.vm("up-etag").vcpus, n.operations()), (2, ops));
}

#[test]
fn a_restart_is_refused_without_permission_and_made_with_it() {
    let n = node("up-restart");
    let mut r = req("up-restart", Some(2), Some(128 * MIB), Some(3 * GIB));
    let err = n.update(&r).unwrap_err();
    assert_eq!(err.code(), tonic::Code::FailedPrecondition);
    assert_eq!(dx(&err), "5505");
    assert!(err.message().contains("allow_restart"), "{err}");
    assert!(err.message().contains("memory"), "{err}");
    assert_eq!((n.operations(), calls("up-restart").len()), (0, 0));

    r.allow_restart = true;
    let op = n.update(&r).unwrap();
    succeeded(&op);
    assert_eq!(
        (op.verb.as_str(), op.target.as_str()),
        ("update", "VirtualMachine/up-restart")
    );
    assert_eq!(
        calls("up-restart"),
        ["stop", "disk 3221225472", "reshape 2 128", "boot 2 128M"]
    );
    let vm = n.vm("up-restart");
    assert_eq!((vm.vcpus, vm.memory.as_str()), (2, "128M"));
    assert_eq!(vm.status, delonix_model::records::Status::Running);
}

#[test]
fn growth_the_running_guest_takes_never_restarts_it_even_when_allowed() {
    let n = node("up-live");
    let r = UpdateVirtualMachineRequest {
        allow_restart: true,
        ..req("up-live", Some(3), None, None)
    };
    succeeded(&n.update(&r).unwrap());
    assert_eq!(calls("up-live"), ["hotplug 3"]);
    // Asked again under another id: already so, nothing to do.
    succeeded(&n.update(&r).unwrap());
    assert_eq!(calls("up-live").len(), 1);
}

/// ADR-0068 D4: the hypervisor has it, the guest does not confirm it.
#[test]
fn a_partial_live_addition_is_a_failed_operation_with_its_own_number() {
    let n = node("up-partial");
    guest("up-partial", |g| g.silent = true);
    let op = n.update(&req("up-partial", Some(2), None, None)).unwrap();
    let (dx, msg) = failure(&op);
    assert_eq!(dx, "DX-8504");
    assert!(msg.contains("no agent") && msg.contains("2 vCPUs"), "{msg}");
    assert_eq!(n.vm("up-partial").vcpus, 2);
}

#[test]
fn a_stopped_vm_changes_without_permission_and_is_not_started() {
    let n = node("up-cold");
    n.vms.stop("up-cold", std::time::Duration::ZERO).unwrap();
    guest("up-cold", |g| g.calls.clear());
    succeeded(&n.update(&req("up-cold", Some(2), None, None)).unwrap());
    assert_eq!(calls("up-cold"), ["reshape 2 64"]);
    let vm = n.vm("up-cold");
    assert_eq!(vm.status, delonix_model::records::Status::Stopped);
}

#[test]
fn the_disk_never_shrinks_and_the_refusal_comes_before_the_stop() {
    let n = node("up-disk");
    let r = UpdateVirtualMachineRequest {
        allow_restart: true,
        ..req("up-disk", None, None, Some(GIB))
    };
    let err = n.update(&r).unwrap_err();
    assert_eq!(err.code(), tonic::Code::InvalidArgument);
    assert!(err.message().contains("never shrink"), "{err}");
    assert_eq!((n.operations(), calls("up-disk").len()), (0, 0));
}

#[test]
fn what_the_provider_does_not_do_is_refused_by_name() {
    let n = node_with("up-bare", BARE, "");
    for (r, cap) in [
        (req("up-bare", None, None, Some(3 * GIB)), "vm.disk.resize"),
        (req("up-bare", Some(2), None, None), "vm.resize.cold"),
    ] {
        let r = UpdateVirtualMachineRequest {
            allow_restart: true,
            ..r
        };
        let err = n.update(&r).unwrap_err();
        assert!(err.message().contains(cap), "{err}");
        assert!(err.message().contains(BARE), "{err}");
    }
    assert_eq!((n.operations(), calls("up-bare").len()), (0, 0));
}

#[test]
fn the_same_request_id_is_one_operation_and_a_different_request_is_refused() {
    let n = node("up-replay");
    let r = UpdateVirtualMachineRequest {
        request_id: "up-1".into(),
        etag: n.etag("up-replay"),
        allow_restart: true,
        ..req("up-replay", None, Some(128 * MIB), None)
    };
    let first = n.update(&r).unwrap();
    succeeded(&first);
    let done = calls("up-replay");
    // The etag it carries is stale by its own doing: still the same answer.
    let again = n.update(&r).unwrap();
    assert_eq!(again.id, first.id);
    assert_eq!(calls("up-replay"), done);
    let other = UpdateVirtualMachineRequest {
        request_id: "up-1".into(),
        ..req("up-replay", None, Some(256 * MIB), None)
    };
    let err = n.update(&other).unwrap_err();
    assert_eq!(err.code(), tonic::Code::AlreadyExists);
}

/// The new size does not boot: the operation fails, the guest runs on the old
/// one, the retry gets the SAME failure, and a new request may try again.
#[test]
fn a_failure_half_way_restores_the_guest_and_replays_as_the_same_failure() {
    let n = node("up-fail");
    guest("up-fail", |g| g.boots_up_to = Some(4));
    n.vms.stop("up-fail", std::time::Duration::ZERO).unwrap();
    let big = req("up-fail", Some(3), None, None);
    succeeded(&n.update(&big).unwrap());
    n.vms.start("up-fail").unwrap();
    guest("up-fail", |g| {
        g.boots_up_to = Some(3);
        g.calls.clear();
    });
    // Memory forces the restart; the reshape itself is what breaks.
    guest("up-fail", |g| g.fail_reshape = true);
    let r = UpdateVirtualMachineRequest {
        request_id: "up-f1".into(),
        allow_restart: true,
        ..req("up-fail", None, Some(128 * MIB), Some(3 * GIB))
    };
    let op = n.update(&r).unwrap();
    let (_, msg) = failure(&op);
    assert!(msg.contains("the reshape failed"), "{msg}");
    assert!(msg.contains("disk HAS grown"), "{msg}");
    assert!(msg.contains("started again"), "{msg}");
    let vm = n.vm("up-fail");
    assert_eq!((vm.vcpus, vm.memory.as_str()), (3, "64M"));
    assert_eq!(vm.status, delonix_model::records::Status::Running);

    let before = calls("up-fail");
    let again = n.update(&r).unwrap();
    assert_eq!((again.id, again.state), (op.id, op.state));
    assert_eq!(calls("up-fail"), before, "a replay does no work");

    guest("up-fail", |g| g.fail_reshape = false);
    let retry = UpdateVirtualMachineRequest {
        request_id: "up-f2".into(),
        ..r
    };
    succeeded(&n.update(&retry).unwrap());
    assert_eq!(n.vm("up-fail").memory, "128M");
}

#[test]
fn the_operation_is_on_disk_and_running_while_the_work_is() {
    let n = node("up-ledger");
    guest("up-ledger", |g| g.slow_stop_ms = 600);
    let r = UpdateVirtualMachineRequest {
        request_id: "up-l1".into(),
        allow_restart: true,
        ..req("up-ledger", None, Some(128 * MIB), None)
    };
    std::thread::scope(|s| {
        let work = s.spawn(|| n.update(&r).unwrap());
        let seen = loop {
            match operations::get_in(n.dir.path(), "r-up-l1") {
                Ok(op) => break op,
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        };
        assert_eq!(seen.state, OperationState::Running as i32);
        // A retry meanwhile is that same operation, answered without waiting.
        let again = n.update(&r).unwrap();
        assert_eq!(again.state, OperationState::Running as i32);
        assert_eq!(again.id, seen.id);
        succeeded(&work.join().unwrap());
    });
    assert_eq!(
        calls("up-ledger").iter().filter(|c| *c == "stop").count(),
        1
    );
}

/// Two updates read the same version: one is made, the other is told its etag
/// is stale — never both, and never one lost under the other.
#[test]
fn of_two_updates_from_one_version_exactly_one_is_made() {
    let n = node("up-race");
    guest("up-race", |g| g.slow_stop_ms = 150);
    let etag = n.etag("up-race");
    let make = |vcpus, memory| UpdateVirtualMachineRequest {
        etag: etag.clone(),
        allow_restart: true,
        ..req("up-race", vcpus, memory, None)
    };
    let (a, b) = (make(None, Some(128 * MIB)), make(Some(2), Some(256 * MIB)));
    let results = std::thread::scope(|s| {
        let (a, b) = (s.spawn(|| n.update(&a)), s.spawn(|| n.update(&b)));
        [a.join().unwrap(), b.join().unwrap()]
    });
    let refused: Vec<_> = results.iter().filter_map(|r| r.as_ref().err()).collect();
    assert_eq!(refused.len(), 1, "{results:?}");
    assert_eq!(refused[0].code(), tonic::Code::FailedPrecondition);
    assert_eq!(calls("up-race").iter().filter(|c| *c == "stop").count(), 1);
}

/// Without an etag both are wanted: they queue, and neither field is lost.
#[test]
fn two_updates_without_an_etag_both_land() {
    let n = node("up-queue");
    guest("up-queue", |g| g.slow_stop_ms = 100);
    let restart = |r| UpdateVirtualMachineRequest {
        allow_restart: true,
        ..r
    };
    let (a, b) = (
        restart(req("up-queue", None, Some(128 * MIB), None)),
        restart(req("up-queue", Some(3), None, None)),
    );
    std::thread::scope(|s| {
        let (a, b) = (s.spawn(|| n.update(&a)), s.spawn(|| n.update(&b)));
        succeeded(&a.join().unwrap().unwrap());
        succeeded(&b.join().unwrap().unwrap());
    });
    let vm = n.vm("up-queue");
    assert_eq!((vm.vcpus, vm.memory.as_str()), (3, "128M"));
}

/// A stop that arrives in the middle of a restart waits for it and wins: the
/// update's own start does not undo it.
#[test]
fn a_stop_during_an_update_is_not_undone_by_it() {
    let n = node("up-stop");
    guest("up-stop", |g| g.slow_stop_ms = 200);
    let r = UpdateVirtualMachineRequest {
        request_id: "up-s1".into(),
        allow_restart: true,
        ..req("up-stop", None, Some(128 * MIB), None)
    };
    std::thread::scope(|s| {
        let work = s.spawn(|| n.update(&r).unwrap());
        while operations::get_in(n.dir.path(), "r-up-s1").is_err() {
            std::thread::sleep(Duration::from_millis(5));
        }
        let stop = crate::vm_ops::stop_in(
            n.dir.path(),
            &n.vms,
            &crate::proto::v1::StopVirtualMachineRequest {
                name: "up-stop".into(),
                ..Default::default()
            },
        );
        succeeded(&stop.unwrap());
        succeeded(&work.join().unwrap());
    });
    let vm = n.vm("up-stop");
    assert_eq!(vm.status, delonix_model::records::Status::Stopped);
    assert_eq!(vm.memory, "128M");
}

#[test]
fn a_vm_is_found_in_its_own_namespace_only() {
    let n = node_with("up-ns", FULL, "team-a");
    let mut r = req("up-ns", Some(2), None, None);
    assert_eq!(n.update(&r).unwrap_err().code(), tonic::Code::NotFound);
    r.namespace = "team-a".into();
    succeeded(&n.update(&r).unwrap());
    // One nobody created is not there, and asking does not create it.
    r.namespace = "team-b".into();
    assert_eq!(n.update(&r).unwrap_err().code(), tonic::Code::NotFound);
    assert!(!n.dir.path().join("vms/team-b").exists());
    // A namespace is a directory: one that is a path is refused, not opened.
    for bad in ["../..", "*", "a/b"] {
        r.namespace = bad.into();
        let err = n.update(&r).unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument, "{bad}");
    }
}

/// ADR-0098: the same authorization and audit as every other VM write, on both
/// encodings, decided from the path before the handler runs.
#[test]
fn an_update_is_authorized_and_audited_like_every_other_write() {
    use crate::authz::{is_mutating, CallerIdentity, Policy};
    let who = |cn: &str| CallerIdentity {
        cn: Some(cn.into()),
        uris: Vec::new(),
    };
    let policy = Policy::from_json(
        r#"{"default":"deny","rules":[
            {"identity":"fleet","operations":["VirtualMachineService.*"],"namespaces":["*"]},
            {"identity":"tenant","operations":["VirtualMachineService.UpdateVirtualMachine"],"namespaces":["team-a"]}]}"#,
    )
    .unwrap();
    let rest = |ns: &str| format!("/v1/namespaces/{ns}/virtualmachines/db");
    let grpc = "/delonix.node.v1.VirtualMachineService/UpdateVirtualMachine".to_string();
    for (method, path, caller, allowed) in [
        ("PATCH", rest("team-a"), "tenant", true),
        ("PATCH", rest("team-b"), "tenant", false),
        // The namespace is in the body over gRPC: a scoped rule fails closed.
        ("POST", grpc.clone(), "tenant", false),
        ("POST", grpc, "fleet", true),
        ("PATCH", rest("team-b"), "fleet", true),
        ("PATCH", rest("team-a"), "stranger", false),
    ] {
        let (op, scope, transport) = crate::authz_classify(method, &path).unwrap();
        assert_eq!(op, "VirtualMachineService.UpdateVirtualMachine");
        assert!(is_mutating(&op), "audited whether allowed or not");
        let d = policy.decide(&who(caller), &op, &scope, transport);
        assert_eq!(d.allow, allowed, "{caller} {method} {path}: {}", d.reason);
    }
}

/// Two deletes with one `request_id`, both queued behind an update: one
/// operation, and nobody is told their own delete was of a VM that is not there.
#[test]
fn a_queued_retry_of_a_delete_gets_the_same_operation() {
    let n = node("up-del");
    guest("up-del", |g| g.slow_stop_ms = 300);
    let r = UpdateVirtualMachineRequest {
        request_id: "up-d0".into(),
        allow_restart: true,
        ..req("up-del", None, Some(128 * MIB), None)
    };
    let delete = crate::proto::v1::DeleteVirtualMachineRequest {
        name: "up-del".into(),
        request_id: "up-d1".into(),
        ..Default::default()
    };
    let run = || crate::vm_ops::delete_in(n.dir.path(), &n.vms, &delete).unwrap();
    std::thread::scope(|s| {
        let work = s.spawn(|| n.update(&r).unwrap());
        while operations::get_in(n.dir.path(), "r-up-d0").is_err() {
            std::thread::sleep(Duration::from_millis(5));
        }
        let (a, b) = (s.spawn(run), s.spawn(run));
        assert_eq!(a.join().unwrap().id, b.join().unwrap().id);
        succeeded(&work.join().unwrap());
    });
    let end = operations::get_in(n.dir.path(), "r-up-d1").unwrap();
    succeeded(&end);
}

/// ADR-0152, addendum: the ceilings over the contract, from create to a growth
/// that needs no restart.
#[test]
fn ceilings_are_set_by_the_contract_and_make_growth_live() {
    let n = node("up-ceil");
    let mask = |paths: &[&str], spec: VirtualMachineSpec| UpdateVirtualMachineRequest {
        name: "up-ceil".into(),
        spec: Some(spec),
        update_mask: Some(pbjson_types::FieldMask {
            paths: paths.iter().map(|p| p.to_string()).collect(),
        }),
        ..Default::default()
    };
    let max = |v: i32| {
        mask(
            &["spec.vcpus_max"],
            VirtualMachineSpec {
                vcpus_max: v,
                ..Default::default()
            },
        )
    };
    let read = || {
        let vm = crate::vms::message(&n.vms, &n.vm("up-ceil"));
        vm.spec.unwrap()
    };
    assert_eq!((read().vcpus_max, read().memory_max_bytes), (4, 0));
    // Fixed at boot: not without leave, and nothing changed.
    let e = n.update(&max(8)).unwrap_err();
    assert_eq!(dx(&e), "5505", "{e}");
    let mut r = max(8);
    r.allow_restart = true;
    succeeded(&n.update(&r).unwrap());
    assert_eq!(read().vcpus_max, 8);
    guest("up-ceil", |g| g.calls.clear());
    succeeded(&n.update(&req("up-ceil", Some(6), None, None)).unwrap());
    assert!(
        !calls("up-ceil").iter().any(|c| c.starts_with("stop")),
        "{:?}",
        calls("up-ceil")
    );
    // This provider adds no memory live, so a ceiling for it is refused by name.
    let mut r = mask(
        &["spec.memory_max_bytes"],
        VirtualMachineSpec {
            memory_max_bytes: GIB,
            ..Default::default()
        },
    );
    r.allow_restart = true;
    let e = n.update(&r).unwrap_err();
    assert!(e.message().contains("vm.hotplug.memory.add"), "{e}");
    // 0 removes it; negative is not a ceiling.
    assert_eq!(
        n.update(&max(-1)).unwrap_err().code(),
        tonic::Code::InvalidArgument
    );
    let mut r = max(0);
    r.allow_restart = true;
    succeeded(&n.update(&r).unwrap());
    assert_eq!(read().vcpus_max, 0);
}
