//! A VM's name is unique in its namespace, not on the node (ADR-0086 D7). Every
//! RPC of `VirtualMachineService` against two VMs called `web`, over the real
//! engine and record store: the one asked for changes, the other does not.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, Once};

use delonix_compute::capability::{
    CapabilityState, HealthStatus, ProviderHealth, ProviderKind, ProviderReport,
};
use delonix_compute::vm_backend::{BackendRegistration, Boot, CreateStage, VmBackend, VmConfig};
use delonix_compute::Vm;
use delonix_model::records::Status as VmStatus;

use crate::proto::v1::*;
use crate::store::{LocalStore, StorePort};
use crate::vms::LocalVmReads;
use crate::{vm_ops, vms};

const ID: &str = "fake-vm-namespaces";

/// What each VM was told, by its state directory: one per root and namespace.
static SEEN: Mutex<Option<HashMap<String, Vec<String>>>> = Mutex::new(None);

fn seen<T>(dir: &str, f: impl FnOnce(&mut Vec<String>) -> T) -> T {
    let mut all = SEEN.lock().unwrap();
    f(all
        .get_or_insert_with(HashMap::new)
        .entry(dir.to_string())
        .or_default())
}

struct Fake;

fn told(vmdir: &Path, what: impl Into<String>) -> delonix_model::Result<()> {
    seen(&vmdir.to_string_lossy(), |s| s.push(what.into()));
    Ok(())
}

impl VmBackend for Fake {
    fn id(&self) -> &'static str {
        ID
    }
    fn available(&self) -> bool {
        true
    }
    fn manages_own_storage(&self) -> bool {
        true
    }
    fn boot(
        &self,
        vmdir: &Path,
        _: &VmConfig,
        _: &str,
        _: &dyn Fn(CreateStage),
    ) -> delonix_model::Result<Boot> {
        told(vmdir, "start")?;
        Ok(Boot {
            pid: None,
            tap: String::new(),
            mac: String::new(),
            api_socket: vmdir.to_string_lossy().into_owned(),
            ip: Some("203.0.113.9".into()),
            lease_floor: None,
        })
    }
    fn is_running(&self, vm: &Vm) -> bool {
        seen(&vm.api_socket, |s| {
            s.iter()
                .rev()
                .find(|w| matches!(w.as_str(), "start" | "stop"))
                .is_some_and(|w| w == "start")
        })
    }
    fn ip(&self, _: &Vm) -> Option<String> {
        Some("203.0.113.9".into())
    }
    fn stop(&self, vmdir: &Path, _: &Vm) -> delonix_model::Result<()> {
        told(vmdir, "stop")
    }
    fn pause(&self, vmdir: &Path, _: &Vm) -> delonix_model::Result<()> {
        told(vmdir, "pause")
    }
    fn unpause(&self, vmdir: &Path, _: &Vm) -> delonix_model::Result<()> {
        told(vmdir, "unpause")
    }
    fn snapshot(&self, vmdir: &Path, _: &Vm, snap: &str) -> delonix_model::Result<()> {
        told(vmdir, format!("snapshot {snap}"))
    }
    fn restore(&self, vmdir: &Path, _: &Vm, snap: &str) -> delonix_model::Result<()> {
        told(vmdir, format!("restore {snap}"))
    }
    fn delete_snapshot(&self, vmdir: &Path, _: &Vm, snap: &str) -> delonix_model::Result<()> {
        told(vmdir, format!("delete {snap}"))
    }
    fn snapshots(&self, vmdir: &Path, _: &Vm) -> delonix_model::Result<Vec<String>> {
        Ok(vec![vmdir.file_name().unwrap().to_string_lossy().into()])
    }
}

struct Node(tempfile::TempDir);

impl Node {
    /// A node with a running `web` in `default` and another in `team-a`.
    fn new() -> Node {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            delonix_vm::register_backend(BackendRegistration {
                id: ID,
                aliases: &[],
                auto_selectable: false,
                new: Box::new(|| Ok(Box::new(Fake) as Box<dyn VmBackend>)),
                report: Box::new(|| {
                    ProviderReport::build(
                        ID,
                        ProviderKind::Compute,
                        true,
                        ProviderHealth {
                            status: HealthStatus::Healthy,
                            reason: "Test",
                            message: String::new(),
                        },
                        |_| CapabilityState::Supported { evidence: "test" },
                    )
                }),
            })
            .unwrap();
        });
        let node = Node(tempfile::tempdir().unwrap());
        for ns in ["", "team-a"] {
            ok(node.create(ns, "web").unwrap());
        }
        node
    }
    fn root(&self) -> &Path {
        self.0.path()
    }
    fn vms(&self) -> LocalVmReads {
        LocalVmReads(self.root().into())
    }
    fn create(&self, ns: &str, name: &str) -> Result<Operation, tonic::Status> {
        vm_ops::create_in(
            self.root(),
            &LocalStore(self.root().into()),
            &self.vms(),
            &crate::net_ops::LocalNet,
            &CreateVirtualMachineRequest {
                name: name.into(),
                namespace: ns.into(),
                labels: [("tenant".to_string(), format!("of-{ns}"))].into(),
                wait_until_reachable: true,
                spec: Some(VirtualMachineSpec {
                    image: "fake.qcow2".into(),
                    vcpus: 1,
                    memory_bytes: 64 << 20,
                    provider: ID.into(),
                    networks: vec![NetworkAttachment {
                        network: format!("net{}", ns.len()),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
    }
    fn get(&self, ns: &str) -> Result<VirtualMachine, tonic::Status> {
        vms::get_in(
            self.root(),
            &self.vms(),
            &GetVirtualMachineRequest {
                name: "web".into(),
                namespace: ns.into(),
            },
        )
    }
    /// What the hypervisor was told about the VMs of `ns` since the last call.
    fn told(&self, ns: &str) -> Vec<String> {
        let dir = delonix_compute::vm::vms_root(self.root(), ns);
        seen(&dir.to_string_lossy(), |s| {
            let new = s.iter().filter(|w| *w != "start").cloned().collect();
            s.retain(|w| w == "start");
            new
        })
    }
}

fn ok(op: Operation) {
    assert_eq!(op.state, OperationState::Succeeded as i32, "{op:?}");
}

#[test]
fn a_vm_is_created_with_its_labels_and_read_in_its_own_namespace() {
    let n = Node::new();
    for ns in ["", "team-a"] {
        let vm = n.get(ns).unwrap();
        let meta = vm.meta.unwrap();
        assert_eq!(meta.labels["tenant"], format!("of-{ns}"));
        assert_eq!(meta.namespace, if ns.is_empty() { "default" } else { ns });
        // The same name twice in one namespace is still taken.
        let again = n.create(ns, "web").unwrap_err();
        assert_eq!(again.code(), tonic::Code::AlreadyExists, "{ns}");
    }
    assert_eq!(n.get("team-b").unwrap_err().code(), tonic::Code::NotFound);
    assert!(!n.root().join("vms/team-b").exists());
    let bad = n.create("../x", "web").unwrap_err();
    assert_eq!(bad.code(), tonic::Code::InvalidArgument);
}

#[test]
fn every_verb_reaches_the_vm_of_the_namespace_it_names_and_no_other() {
    let n = Node::new();
    let (root, vms) = (n.root(), n.vms());
    let (name, namespace) = ("web".to_string(), "team-a".to_string());
    let snap = ("web".to_string(), "team-a".to_string(), "s1".to_string());

    vm_ops::pause_in(
        root,
        &vms,
        &PauseVirtualMachineRequest {
            name: name.clone(),
            namespace: namespace.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    vm_ops::resume_in(
        root,
        &vms,
        &ResumeVirtualMachineRequest {
            name: name.clone(),
            namespace: namespace.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    ok(vm_ops::create_snapshot_in(
        root,
        &vms,
        &CreateSnapshotRequest {
            virtual_machine: snap.0.clone(),
            namespace: snap.1.clone(),
            snapshot: snap.2.clone(),
            ..Default::default()
        },
    )
    .unwrap());
    ok(vm_ops::restore_snapshot_in(
        root,
        &vms,
        &RestoreSnapshotRequest {
            virtual_machine: snap.0.clone(),
            namespace: snap.1.clone(),
            snapshot: snap.2.clone(),
            ..Default::default()
        },
    )
    .unwrap());
    ok(vm_ops::delete_snapshot_in(
        root,
        &vms,
        &DeleteSnapshotRequest {
            virtual_machine: snap.0,
            namespace: snap.1,
            snapshot: snap.2,
            ..Default::default()
        },
    )
    .unwrap());
    let listed = vm_ops::list_snapshots_in(
        root,
        &vms,
        &ListSnapshotsRequest {
            virtual_machine: name.clone(),
            namespace: namespace.clone(),
        },
    )
    .unwrap();
    assert_eq!(listed.snapshots[0].name, "team-a");
    ok(vm_ops::stop_in(
        root,
        &vms,
        &StopVirtualMachineRequest {
            name: name.clone(),
            namespace: namespace.clone(),
            ..Default::default()
        },
    )
    .unwrap());
    let state = |r: &str| delonix_vm::status(root, r).unwrap().status;
    assert_eq!(state("team-a/web"), VmStatus::Stopped);
    assert_eq!(state("web"), VmStatus::Running);
    ok(vm_ops::start_in(
        root,
        &vms,
        &StartVirtualMachineRequest {
            name: name.clone(),
            namespace: namespace.clone(),
            ..Default::default()
        },
    )
    .unwrap());
    assert_eq!(state("team-a/web"), VmStatus::Running);
    assert_eq!(
        n.told("team-a"),
        [
            "pause",
            "unpause",
            "snapshot s1",
            "restore s1",
            "delete s1",
            "stop"
        ]
    );

    ok(vm_ops::delete_in(
        root,
        &vms,
        &DeleteVirtualMachineRequest {
            name,
            namespace,
            ..Default::default()
        },
    )
    .unwrap());
    assert_eq!(n.get("team-a").unwrap_err().code(), tonic::Code::NotFound);
    assert!(n.get("").is_ok(), "the VM of `default` was deleted instead");
    assert!(n.told("default").is_empty(), "the VM of `default` was told");
}

/// The operation's target is `VirtualMachine/web` for both, so the id alone
/// answered a stop in one namespace with the stop of the other.
#[test]
fn a_request_id_does_not_cross_namespaces() {
    let n = Node::new();
    let stop = |ns: &str| {
        vm_ops::stop_in(
            n.root(),
            &n.vms(),
            &StopVirtualMachineRequest {
                name: "web".into(),
                namespace: ns.into(),
                request_id: "r1".into(),
                ..Default::default()
            },
        )
    };
    ok(stop("").unwrap());
    ok(stop("default").unwrap());
    let e = stop("team-a").unwrap_err();
    assert_eq!(e.code(), tonic::Code::AlreadyExists, "{e}");
    assert!(n.told("team-a").is_empty());
}

/// A network used only by a VM of another namespace read as unused, so
/// `DeleteNetwork` could take it from under that VM.
#[test]
fn the_record_store_sees_the_vms_of_every_namespace() {
    let n = Node::new();
    let mut nets: Vec<_> = LocalStore(n.root().into())
        .vm_list()
        .unwrap()
        .into_iter()
        .map(|v| (v.namespace, v.network))
        .collect();
    nets.sort();
    assert_eq!(
        nets,
        [
            ("default".to_string(), "net0".to_string()),
            ("team-a".to_string(), "net6".to_string())
        ]
    );
}

#[test]
fn a_page_that_ends_between_two_vms_of_one_name_skips_neither() {
    let n = Node::new();
    let mut token = String::new();
    let mut found = Vec::new();
    for _ in 0..2 {
        let page = vms::list_in(
            n.root(),
            &n.vms(),
            &ListVirtualMachinesRequest {
                namespace: "*".into(),
                page: Some(PageRequest {
                    page_size: 1,
                    page_token: token,
                }),
                ..Default::default()
            },
        )
        .unwrap();
        found.extend(
            page.virtual_machines
                .into_iter()
                .map(|v| v.meta.unwrap().namespace),
        );
        token = page.page.unwrap().next_page_token;
    }
    assert_eq!(found, ["default", "team-a"]);
    assert_eq!(token, "");
}
