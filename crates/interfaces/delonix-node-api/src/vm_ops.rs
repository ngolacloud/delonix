//! `VirtualMachineService`, the write half: `CreateVirtualMachine`,
//! `DeleteVirtualMachine`, `StartVirtualMachine`, `StopVirtualMachine`
//! (ADR-0040 P5), plus the synchronous `PauseVirtualMachine`/
//! `ResumeVirtualMachine` and the snapshot lifecycle — the node contract's
//! own VM operations, so a caller other than this CLI has a socket to drive
//! a VM through instead of shelling out to `delonix` (the gap a VM-readiness
//! audit found; `docs/discovery/67_VMAAS_READINESS_AUDIT.md` has the detail).
//!
//! Each of `Create`/`Delete`/`Start`/`Stop`/`CreateSnapshot`/
//! `RestoreSnapshot`/`DeleteSnapshot` answers an [`crate::operations::Operation`]
//! persisted BEFORE the work starts ([`crate::operations`]) — the exact
//! pattern [`crate::network_ops`] already established for `CreateNetwork`/
//! `DeleteNetwork`. What can be decided without touching anything is refused
//! BEFORE an operation exists: an invalid spec, a name already taken, a
//! namespace mismatch. A failure of the work itself is the operation,
//! `FAILED`, with the engine's own `DX-` code.
//!
//! **"0 vcpus/memory = this image's own recorded default"** (the contract's
//! own comment on `VirtualMachineSpec`) is resolved through
//! `delonix_vm::image_defaults` (ADR-0076 D3) — a minimal port
//! (`delonix_compute::ports::ImageDefaultsReader`) that reads only the three
//! fields this needs straight off an image's JSON sidecar, independently of
//! `bins/delonix`'s richer `VmImageStore` (build/registry
//! metadata that resolution has no use for, and that an INTERFACE crate must
//! not depend on `bin` to reach — ADR-0040's layering). A reference this
//! port does not recognize (no sidecar, or none registered) falls back to
//! the fixed `1` vCPU / `1 GiB`, same as the engine's own default when
//! nothing else — CLI, manifest, or here — says otherwise.

use std::path::Path;
use std::time::{Duration, Instant};

use tonic::Status;

use crate::network_ops::status_of;
use crate::operations::{self, Begun};
use crate::proto::v1::{
    CloudInit, CreateSnapshotRequest, CreateVirtualMachineRequest, DeleteSnapshotRequest,
    DeleteVirtualMachineRequest, ListSnapshotsRequest, ListSnapshotsResponse, NetworkAttachment,
    Operation, PauseVirtualMachineRequest, RestartMode, RestoreSnapshotRequest,
    ResumeVirtualMachineRequest, Snapshot, StartVirtualMachineRequest, StopVirtualMachineRequest,
    VirtualMachine, VirtualMachineSpec,
};
use crate::vm_lock::{turn, Request, Turn};
use crate::vms::{find, reference};
use delonix_compute::capability::Capability;
use delonix_compute::vm_backend::{
    StopOutcome, UserData, VmConfig, DEFAULT_STOP_GRACE, MAX_STOP_GRACE,
};

/// `wait_until_reachable`'s budget. The contract has no per-request timeout
/// field; this matches `vm create --wait`'s own default (`--boot-timeout
/// 120`, `bins/delonix/src/cmd/vm.rs`) so the two entry points do
/// not disagree about how long "wait" means.
const WAIT_TIMEOUT: Duration = Duration::from_secs(120);

fn namespace_of(namespace: &str) -> Option<String> {
    (!namespace.is_empty() && namespace != "default").then(|| namespace.to_string())
}

pub(crate) fn target_href(namespace: &str, name: &str) -> String {
    let ns = if namespace.is_empty() {
        "default"
    } else {
        namespace
    };
    format!("/v1/namespaces/{ns}/virtualmachines/{name}")
}

/// [`operations::fingerprint_of`] a request whose name is its whole content: the
/// operation's target does not say the namespace, so this does.
fn named_fingerprint(namespace: &str) -> String {
    let ns = if namespace.is_empty() {
        "default"
    } else {
        namespace
    };
    operations::fingerprint_of(&[("namespace", ns)])
}

fn restart_policy_of(mode: i32) -> Result<Option<String>, Status> {
    match RestartMode::try_from(mode) {
        Ok(RestartMode::Unspecified | RestartMode::No) => Ok(Some("no".to_string())),
        Ok(RestartMode::OnFailure) => Ok(Some("on-failure".to_string())),
        Ok(RestartMode::Always) => Ok(Some("always".to_string())),
        Ok(RestartMode::UnlessStopped) => Ok(Some("unless-stopped".to_string())),
        Err(_) => Err(Status::invalid_argument(format!(
            "unknown restart mode {mode}"
        ))),
    }
}

/// `spec.cloud_init` → the engine's own cloud-init INTENT fields, in `cfg`.
fn set_cloud_init(cfg: &mut VmConfig, ci: Option<&CloudInit>) -> Result<(), Status> {
    let Some(ci) = ci else {
        return Ok(());
    };
    if !ci.user.is_empty() && !delonix_compute::vm::valid_login(&ci.user) {
        return Err(Status::invalid_argument(
            "spec.cloud_init.user is not a login name",
        ));
    }
    // The content is never quoted back: it may hold secrets (ADR-0157).
    let user_data = (!ci.user_data.is_empty())
        .then(|| UserData::new(ci.user_data.clone()))
        .transpose()
        .map_err(|e| Status::invalid_argument(format!("spec.cloud_init.user_data: {e}")))?;
    let some = |s: &String| (!s.is_empty()).then(|| s.clone());
    cfg.hostname = some(&ci.hostname);
    cfg.ci_user = some(&ci.user);
    cfg.ssh_keys = ci.ssh_authorized_keys.clone();
    cfg.cloud_init = Some(true);
    cfg.user_data = user_data;
    Ok(())
}

/// `spec.networks` → the engine's single primary network + static IP. More
/// than one attachment, or an alias, is refused by name — the node API has
/// nowhere to put either yet (`VmConfig.network` is one field; a VM's
/// `extra_nics`/alias vocabulary is a manifest-only escape hatch this spec
/// does not expose).
fn network_of(
    net: &dyn crate::net_ops::NetworkOps,
    networks: &[NetworkAttachment],
) -> Result<(String, Option<String>), Status> {
    match networks {
        [] => Ok((String::new(), None)),
        [n] => {
            if !n.aliases.is_empty() {
                return Err(Status::invalid_argument(
                    "network aliases are not supported for virtual machines on the node API",
                ));
            }
            // The name becomes a path under the registry (`declared_subnet`),
            // so it is held to the registry's own alphabet BEFORE anything
            // reads the disk: `../x` or `/etc/hostname` read a file outside
            // it. Same rule `CreateNetwork` applies; the reserved default is
            // a valid attachment, it just has no record.
            if !n.network.is_empty() && n.network != net.default_net() {
                net.validate_name(&n.network)
                    .map_err(|e| Status::invalid_argument(format!("networks[0].network: {e}")))?;
            }
            Ok((
                n.network.clone(),
                (!n.ipv4_address.is_empty()).then(|| n.ipv4_address.clone()),
            ))
        }
        _ => Err(Status::invalid_argument(
            "only one network attachment is supported for virtual machines on the node API today",
        )),
    }
}

/// Non-negative `bytes` rounded up to the unit `create`/`resize` expect.
/// Negative is invalid argument, not a silently-flipped unsigned wrap.
fn gib_ceil(bytes: i64, field: &str) -> Result<Option<u32>, Status> {
    if bytes == 0 {
        return Ok(None);
    }
    if bytes < 0 {
        return Err(Status::invalid_argument(format!(
            "{field} cannot be negative"
        )));
    }
    Ok(Some((bytes as u64).div_ceil(1 << 30) as u32))
}

fn mib_ceil(bytes: i64, field: &str) -> Result<Option<u64>, Status> {
    if bytes == 0 {
        return Ok(None);
    }
    if bytes < 0 {
        return Err(Status::invalid_argument(format!(
            "{field} cannot be negative"
        )));
    }
    Ok(Some((bytes as u64).div_ceil(1024 * 1024)))
}

/// The subnet of `network` as this node's registry records it, for
/// `VmConfig::network_subnet` — the same resolution the CLI does
/// (`subnet_of` in `bins/delonix/src/cmd/network.rs`), on this
/// side because a provider does not read the registry
/// (`docs/discovery/61`): without it the libvirt provider has no subnet to
/// define a network that libvirt does not know yet, and the VM's create
/// FAILS with "no network with matching name".
///
/// Only a DECLARED record resolves. No attachment (or the reserved default
/// network) has no record, and its subnet is the engine's own bridge, which
/// must not become a libvirt network. A record that exists and cannot be
/// read is refused before any operation exists, not dropped into the same
/// fallback a missing one gets.
fn declared_subnet(
    net: &dyn crate::net_ops::NetworkOps,
    root: &Path,
    network: &str,
) -> Result<Option<String>, Status> {
    if network.is_empty() || !crate::network_ops::declared(root, network) {
        return Ok(None);
    }
    let rec = net
        .get(root, network)
        .map_err(|e| Status::internal(format!("reading network '{network}': {e}")))?;
    Ok((!rec.subnet.is_empty()).then_some(rec.subnet))
}

/// The engine's `VmConfig` from the contract's `VirtualMachineSpec` — the
/// node API's own resolution (see the module doc comment's "known gap").
/// Everything that can be decided here is decided before any operation is
/// acknowledged, never inside the work closure.
fn config_from_spec(
    root: &Path,
    vms: &dyn crate::vms::VmPort,
    net: &dyn crate::net_ops::NetworkOps,
    name: &str,
    namespace: Option<String>,
    spec: &VirtualMachineSpec,
) -> Result<VmConfig, Status> {
    if spec.image.is_empty() {
        return Err(Status::invalid_argument("spec.image is required"));
    }
    if spec.extensions.is_some() {
        return Err(Status::invalid_argument(
            "spec.extensions is reported by the node and not accepted on create — it mirrors \
             what CreateNetwork already refuses, for the same reason",
        ));
    }
    let (network, static_ip) = network_of(net, &spec.networks)?;
    let network_subnet = declared_subnet(net, root, &network)?;
    // "0 = image default, then 1" (the contract's own comment): look up the
    // image's own recommendation ONCE, reuse it for whichever of
    // vcpus/memory/backend the request left unspecified.
    let image_defaults = vms.image_defaults(&spec.image);
    let vcpus = match spec.vcpus {
        0 => image_defaults.as_ref().and_then(|d| d.vcpus).unwrap_or(1),
        n if n > 0 => n as u32,
        _ => return Err(Status::invalid_argument("spec.vcpus cannot be negative")),
    };
    let memory = match mib_ceil(spec.memory_bytes, "spec.memory_bytes")? {
        Some(mib) => format!("{mib}M"),
        None => image_defaults
            .as_ref()
            .and_then(|d| d.memory.clone())
            .unwrap_or_else(|| "1G".to_string()),
    };
    let disk_size_gib = gib_ceil(spec.disk_bytes, "spec.disk_bytes")?;
    let vcpus_max = match spec.vcpus_max {
        0 => None,
        n if n > 0 => Some(n as u32),
        _ => {
            return Err(Status::invalid_argument(
                "spec.vcpus_max cannot be negative",
            ))
        }
    };
    let memory_max_mib = mib_ceil(spec.memory_max_bytes, "spec.memory_max_bytes")?;
    let memory_mib = delonix_compute::vm_backend::mem_mib(&memory);
    if vcpus_max.is_some_and(|max| max < vcpus) {
        return Err(Status::invalid_argument(format!(
            "spec.vcpus_max is below the {vcpus} vCPUs the VM boots with"
        )));
    }
    if memory_max_mib.is_some_and(|max| max < memory_mib) {
        return Err(Status::invalid_argument(format!(
            "spec.memory_max_bytes is below the {memory_mib} MiB the VM boots with"
        )));
    }
    // A ceiling is only worth something where the provider adds live; asked for
    // as a requirement, one that does not is refused by name.
    let mut required_capabilities = spec.required_capabilities.clone();
    for (wanted, capability) in [
        (
            vcpus_max.is_some_and(|max| max > vcpus),
            Capability::VmHotplugCpuAdd,
        ),
        (
            memory_max_mib.is_some_and(|max| max > memory_mib),
            Capability::VmHotplugMemoryAdd,
        ),
    ] {
        if wanted {
            required_capabilities.push(capability.name().to_string());
        }
    }
    let restart_policy = restart_policy_of(spec.restart)?;
    let backend = (!spec.provider.is_empty())
        .then(|| spec.provider.clone())
        .or_else(|| image_defaults.and_then(|d| d.backend));
    let mut cfg = VmConfig {
        name: name.to_string(),
        disk: vms.store_image_disk(&spec.image),
        vcpus,
        memory,
        network_subnet,
        network,
        namespace,
        static_ip,
        disk_size_gib,
        restart_policy,
        backend,
        required_capabilities,
        vcpus_max,
        memory_max_mib,
        ..Default::default()
    };
    set_cloud_init(&mut cfg, spec.cloud_init.as_ref())?;
    Ok(cfg)
}

/// Runs the node's runtime policy against a `CreateVirtualMachine`, the same
/// gate (and the same `policy.json`) the CLI `vm create` runs. A refusal is a
/// `PERMISSION_DENIED` naming the rules that fired; an unreadable policy is
/// `INTERNAL` and fails the create closed — never a VM admitted past a policy
/// nobody could read (ADR-0026, "fail-closed").
fn admit_vm(root: &Path, name: &str, image: &str) -> Result<(), Status> {
    let req =
        delonix_security::Request::virtual_machine((!image.is_empty()).then_some(image), &[], None);
    let decision = delonix_security::gate::admit(root, name, &req)
        .map_err(|e| Status::internal(format!("reading runtime policy: {e}")))?;
    if decision.is_denied() {
        return Err(Status::permission_denied(format!(
            "refused by this node's runtime policy: {}",
            decision
                .violations()
                .iter()
                .map(|v| v.summary())
                .collect::<Vec<_>>()
                .join("; ")
        )));
    }
    Ok(())
}

/// [`operations::fingerprint_of`] of a `CreateVirtualMachine` request's
/// content — built from `cfg` (the already-normalized `VmConfig`, so
/// `memory_bytes: 2147483648` and a request that resolved to the same
/// normalized `"2048M"` some other way fingerprint identically) plus
/// `labels`/`annotations`, which `config_from_spec` does not carry.
fn create_fingerprint(
    cfg: &VmConfig,
    labels: &std::collections::HashMap<String, String>,
    annotations: &std::collections::HashMap<String, String>,
) -> String {
    let vcpus = cfg.vcpus.to_string();
    let disk_size_gib = cfg.disk_size_gib.map(|g| g.to_string()).unwrap_or_default();
    let cloud_init = cfg.cloud_init.map(|b| b.to_string()).unwrap_or_default();
    let vcpus_max = cfg.vcpus_max.map(|n| n.to_string()).unwrap_or_default();
    let memory_max = cfg
        .memory_max_mib
        .map(|n| n.to_string())
        .unwrap_or_default();
    let ssh_keys = cfg.ssh_keys.join("\u{1f}");
    let required = cfg.required_capabilities.join("\u{1f}");
    let fp = operations::fingerprint_of(&[
        ("ci_user", cfg.ci_user.as_deref().unwrap_or("")),
        ("disk", &cfg.disk),
        ("vcpus", &vcpus),
        ("memory", &cfg.memory),
        ("vcpus_max", &vcpus_max),
        ("memory_max_mib", &memory_max),
        ("network", &cfg.network),
        ("namespace", cfg.namespace.as_deref().unwrap_or("")),
        ("static_ip", cfg.static_ip.as_deref().unwrap_or("")),
        ("disk_size_gib", &disk_size_gib),
        ("hostname", cfg.hostname.as_deref().unwrap_or("")),
        ("ssh_keys", &ssh_keys),
        ("cloud_init", &cloud_init),
        (
            "restart_policy",
            cfg.restart_policy.as_deref().unwrap_or(""),
        ),
        ("backend", cfg.backend.as_deref().unwrap_or("")),
        ("required_capabilities", &required),
        ("labels", &operations::canonical_map(labels)),
        ("annotations", &operations::canonical_map(annotations)),
    ]);
    match &cfg.user_data {
        Some(data) => operations::with_secret(fp, data.as_str().as_bytes()),
        None => fp,
    }
}

/// Stamps `labels`/`annotations` on an already-created VM. A failure here
/// rolls the create back — handing back a VM created WITHOUT the labels it
/// was asked with would be reporting a different resource as a success, the
/// same reasoning [`crate::network_ops::create_work`] already applies.
///
/// Goes through the record-store port's locked `vm_update` (R3d-d) rather than
/// through `delonix-vm`, which exposes no labels/annotations setter of its own
/// — the CLI does not have one either (a VM's labels are only ever written by
/// the declarative reconciler).
fn stamp_metadata(
    store: &dyn crate::store::StorePort,
    name: &str,
    labels: &std::collections::HashMap<String, String>,
    annotations: &std::collections::HashMap<String, String>,
) -> delonix_model::Result<()> {
    if labels.is_empty() && annotations.is_empty() {
        return Ok(());
    }
    store.vm_update(name, &mut |vm| {
        vm.labels = labels.clone().into_iter().collect();
        vm.annotations = annotations.clone().into_iter().collect();
        true
    })?;
    Ok(())
}

/// Polls for [`CreateVirtualMachineRequest::wait_until_reachable`] — the same
/// three-way read `vm create --wait` makes (`wait_for_boot`,
/// `bins/delonix/src/cmd/vm.rs`), without its spinner/i18n side:
/// up (real or predicted-and-probed-reachable), an address that exists but
/// never answered, or no address at all yet. Only the last two, past the
/// deadline, are an error — the same DX-8503 class the CLI gives, because the
/// contract this call made ("wait until reachable") was not kept, and the VM
/// is left running either way (the timeout may just be too short).
fn wait_until_reachable(
    vms: &dyn crate::vms::VmPort,
    net: &dyn crate::net_ops::NetworkOps,
    name: &str,
) -> delonix_model::Result<()> {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    let mut silent_at: Option<String> = None;
    loop {
        if let Ok(vm) = vms.status(name) {
            if let Some(ip) = vm.ip.clone().filter(|s| !s.is_empty()) {
                let up = if vms.ip_is_predicted(&vm) {
                    match net.reachable(&vm.network, &ip, &vm.mac, Duration::from_secs(2)) {
                        Some(true) => true,
                        Some(false) => {
                            silent_at = Some(ip);
                            false
                        }
                        // Cannot ask at all (holder down, no `ip(8)`): the
                        // reason will not change by asking again, and "has an
                        // address" is the only claim this backend can back —
                        // treated as reachable rather than spent against the
                        // deadline in vain.
                        None => return Ok(()),
                    }
                } else {
                    true
                };
                if up {
                    return Ok(());
                }
            }
            // libvirt user-mode networking never gives an address at all —
            // waiting the whole deadline for one would always time out.
            if vm.backend.contains("libvirt") && vm.tap == "user" && vm.ip.is_none() {
                return Ok(());
            }
        }
        if Instant::now() >= deadline {
            let why = match silent_at {
                Some(ip) => format!(
                    "virtual machine '{name}' is running but never answered at {ip} — that \
                     address is computed from the MAC, not observed, so it exists whether or \
                     not the guest booted"
                ),
                None => format!("virtual machine '{name}' is still booting after the timeout"),
            };
            return Err(delonix_model::Error::coded(
                8503,
                delonix_model::Error::Timeout(why),
            ));
        }
        std::thread::sleep(Duration::from_millis(400));
    }
}

/// What `DeleteVirtualMachine` does once it is acknowledged.
type DeleteWork<'a> = &'a dyn Fn(&str, bool) -> delonix_model::Result<()>;

/// `CreateVirtualMachine` under `root`, through the composed VM port
/// (ADR-0040 A5): the create itself, the name-taken check, the undeclared-
/// network refusal, the image/disk resolution and the rollback all reach the
/// engine through `vms`, never the `delonix-vm` adapter from inside this crate.
pub fn create_in(
    root: &Path,
    store: &dyn crate::store::StorePort,
    vms: &dyn crate::vms::VmPort,
    net: &dyn crate::net_ops::NetworkOps,
    req: &CreateVirtualMachineRequest,
) -> Result<Operation, Status> {
    if req.name.is_empty() {
        return Err(Status::invalid_argument(
            "CreateVirtualMachine: name is required",
        ));
    }
    if !delonix_compute::vm::valid_vm_name(&req.name) {
        return Err(Status::invalid_argument(format!(
            "CreateVirtualMachine: '{}' is not a valid virtual machine name",
            req.name
        )));
    }
    if !delonix_compute::vm::valid_vm_namespace(&req.namespace) {
        return Err(Status::invalid_argument(format!(
            "CreateVirtualMachine: '{}' is not a valid namespace",
            req.namespace
        )));
    }
    let namespace = namespace_of(&req.namespace);
    let vm_ref = reference(&req.namespace, &req.name);
    let spec = req.spec.clone().unwrap_or_default();
    let cfg = config_from_spec(root, vms, net, &req.name, namespace, &spec)?;
    // The node's runtime policy, the SAME gate the CLI `vm create` runs and on
    // the SAME `policy.json`. Until this, `CreateVirtualMachine` reached the
    // engine with no admission at all: a node that set `denyLatestVmImage` or an
    // `allowedImageUrlHosts` allowlist refused the CLI and admitted the very same
    // VM the moment it arrived over gRPC. The spec carries only `image` (device
    // passthrough and `--url-img` are not on the gRPC surface), so only the
    // image-facing VM rules can fire here; an unreadable policy fails the create
    // closed (ADR-0026). `config_from_spec` already refused an empty image.
    admit_vm(root, &req.name, &spec.image)?;
    let target = format!("VirtualMachine/{}", req.name);
    let fp = create_fingerprint(&cfg, &req.labels, &req.annotations);
    if let Some(found) = operations::replay(root, "create", &target, &req.request_id, &fp)? {
        return Ok(operations::message(&found));
    }
    // A cordoned node refuses a NEW create (ADR-0101 §3), after the idempotent replay.
    crate::node_meta::ensure_schedulable(root).map_err(|e| status_of(&e))?;
    let lock = match turn(
        root,
        &req.namespace,
        &req.name,
        &Request {
            verb: "create",
            target: &target,
            request_id: &req.request_id,
            fingerprint: &fp,
        },
    )? {
        Turn::Mine(lock) => lock,
        Turn::Answered(found) => return Ok(operations::message(&found)),
    };
    if vms.exists(&vm_ref) {
        return Err(Status::already_exists(format!(
            "virtual machine '{}' already exists",
            req.name
        )));
    }
    // A network this node never declared is `NOT_FOUND` now, not an operation
    // that is acknowledged and then fails inside — the engine makes the same
    // refusal before the overlay, this only moves it ahead of the `begin`.
    vms.refuse_undeclared_network(&cfg)
        .map_err(|e| status_of(&e))?;
    let rec = match operations::begin(root, "create", &target, &req.request_id, &fp)? {
        Begun::Replay(found) => return Ok(operations::message(&found)),
        Begun::New(rec) => rec,
    };
    let labels = req.labels.clone();
    let annotations = req.annotations.clone();
    let wait = req.wait_until_reachable;
    let outcome = vms
        .create(&cfg)
        .and_then(|()| {
            stamp_metadata(store, &vm_ref, &labels, &annotations).inspect_err(|_| {
                let _ = vms.destroy(&vm_ref, true, true);
            })
        })
        .and_then(|()| {
            // The record is complete. The wait only watches, and holding the
            // lock through it would refuse a stop of a guest that will not boot.
            drop(lock);
            if wait {
                wait_until_reachable(vms, net, &vm_ref)
            } else {
                Ok(())
            }
        });
    let outcome = outcome.map(|()| target_href(&req.namespace, &req.name));
    Ok(operations::message(&operations::finish(
        root, rec, outcome,
    )?))
}

/// `DeleteVirtualMachine` under `root`.
pub fn delete_in(
    root: &Path,
    vms: &dyn crate::vms::VmPort,
    req: &DeleteVirtualMachineRequest,
) -> Result<Operation, Status> {
    delete_with_fn(root, vms, req, &|name, force| {
        vms.destroy(name, force, true)
    })
}

/// [`delete_in`] with the work injected (the tests' seam).
pub fn delete_with_fn(
    root: &Path,
    vms: &dyn crate::vms::VmPort,
    req: &DeleteVirtualMachineRequest,
    work: DeleteWork<'_>,
) -> Result<Operation, Status> {
    let target = format!("VirtualMachine/{}", req.name);
    let fp = named_fingerprint(&req.namespace);
    if let Some(found) = operations::replay(root, "delete", &target, &req.request_id, &fp)? {
        return Ok(operations::message(&found));
    }
    let load = || find(vms, root, &req.namespace, &req.name);
    load()?;
    let _lock = match turn(
        root,
        &req.namespace,
        &req.name,
        &Request {
            verb: "delete",
            target: &target,
            request_id: &req.request_id,
            fingerprint: &fp,
        },
    )? {
        Turn::Mine(lock) => lock,
        Turn::Answered(found) => return Ok(operations::message(&found)),
    };
    let vm = load()?;
    if !req.etag.is_empty() {
        let current = crate::vms::message(vms, &vm)
            .meta
            .map(|m| m.etag)
            .unwrap_or_default();
        if current != req.etag {
            return Err(crate::network_ops::stale_etag(format!(
                "virtual machine '{}' changed since etag '{}' was read (it is now '{current}')",
                req.name, req.etag
            )));
        }
    }
    let rec = match operations::begin(root, "delete", &target, &req.request_id, &fp)? {
        Begun::Replay(found) => return Ok(operations::message(&found)),
        Begun::New(rec) => rec,
    };
    let outcome = work(&reference(&req.namespace, &req.name), req.force).map(|()| String::new());
    Ok(operations::message(&operations::finish(
        root, rec, outcome,
    )?))
}

/// What it did, for the operation's message when «done» is not enough.
type SimpleWork<'a> = &'a dyn Fn(&str) -> delonix_model::Result<&'static str>;

/// A verb common to `Start`/`Stop`: validate the VM exists and is in the
/// requested namespace, then run the SAME idempotent-operation machinery
/// `create`/`delete` use. `req` only ever carries `name`/`namespace`/
/// `request_id` for these two verbs (what else is in it goes in `fp`), so it is read generically here instead
/// of by four near-identical functions.
#[allow(clippy::too_many_arguments)]
fn verb_in(
    root: &Path,
    vms: &dyn crate::vms::VmPort,
    verb: &str,
    name: &str,
    namespace: &str,
    request_id: &str,
    fp: String,
    work: SimpleWork<'_>,
) -> Result<Operation, Status> {
    let target = format!("VirtualMachine/{name}");
    if let Some(found) = operations::replay(root, verb, &target, request_id, &fp)? {
        return Ok(operations::message(&found));
    }
    find(vms, root, namespace, name)?;
    let _lock = match turn(
        root,
        namespace,
        name,
        &Request {
            verb,
            target: &target,
            request_id,
            fingerprint: &fp,
        },
    )? {
        Turn::Mine(lock) => lock,
        Turn::Answered(found) => return Ok(operations::message(&found)),
    };
    let mut rec = match operations::begin(root, verb, &target, request_id, &fp)? {
        Begun::Replay(found) => return Ok(operations::message(&found)),
        Begun::New(rec) => rec,
    };
    let outcome = work(&reference(namespace, name)).map(|note| {
        rec.note = note.to_string();
        target_href(namespace, name)
    });
    Ok(operations::message(&operations::finish(
        root, rec, outcome,
    )?))
}

/// `StartVirtualMachine` under `root`.
pub fn start_in(
    root: &Path,
    vms: &dyn crate::vms::VmPort,
    req: &StartVirtualMachineRequest,
) -> Result<Operation, Status> {
    verb_in(
        root,
        vms,
        "start",
        &req.name,
        &req.namespace,
        &req.request_id,
        named_fingerprint(&req.namespace),
        &|n| vms.start(n).map(|()| ""),
    )
}

/// `StopVirtualMachine` under `root`. Keeps the disk — [`delete_in`] is what
/// releases it, the same distinction the contract's own comment on
/// `StopVirtualMachine` draws.
pub fn stop_in(
    root: &Path,
    vms: &dyn crate::vms::VmPort,
    req: &StopVirtualMachineRequest,
) -> Result<Operation, Status> {
    let grace = stop_grace(req.grace_period.as_ref())?;
    // Only a request that says how long is told apart by it: one that does not
    // keeps the fingerprint it had before the field existed.
    let fp = match &req.grace_period {
        None => named_fingerprint(&req.namespace),
        Some(_) => operations::fingerprint_of(&[
            ("base", &named_fingerprint(&req.namespace)),
            ("grace_ms", &grace.as_millis().to_string()),
        ]),
    };
    verb_in(
        root,
        vms,
        "stop",
        &req.name,
        &req.namespace,
        &req.request_id,
        fp,
        &|n| {
            vms.stop(n, grace).map(|outcome| match outcome {
                StopOutcome::NotRunning => "",
                StopOutcome::GuestShutDown => "the guest shut down",
                StopOutcome::PowerCut => "the power was cut: the guest did not shut down",
            })
        },
    )
}

/// The request's grace period: absent is the engine's default, zero is no time.
fn stop_grace(asked: Option<&pbjson_types::Duration>) -> Result<std::time::Duration, Status> {
    let Some(d) = asked else {
        return Ok(DEFAULT_STOP_GRACE);
    };
    match (u64::try_from(d.seconds), u32::try_from(d.nanos)) {
        (Ok(s), Ok(n)) if n < 1_000_000_000 => Some(std::time::Duration::new(s, n)),
        _ => None,
    }
    .filter(|g| *g <= MAX_STOP_GRACE)
    .ok_or_else(|| {
        Status::invalid_argument(format!(
            "StopVirtualMachine: grace_period has to be between 0 and {}s",
            MAX_STOP_GRACE.as_secs()
        ))
    })
}

/// `PauseVirtualMachine`/`ResumeVirtualMachine`: synchronous (the contract
/// answers `VirtualMachine`, not an `Operation` — there is nothing to poll),
/// unlike every other mutation in this module.
pub fn pause_in(
    root: &Path,
    vms: &dyn crate::vms::VmPort,
    req: &PauseVirtualMachineRequest,
) -> Result<VirtualMachine, Status> {
    find(vms, root, &req.namespace, &req.name)?;
    let vm_ref = reference(&req.namespace, &req.name);
    let _lock = crate::vm_lock::acquire(root, &req.namespace, &req.name)?;
    vms.pause(&vm_ref).map_err(|e| status_of(&e))?;
    let vm = vms.status(&vm_ref).map_err(|e| status_of(&e))?;
    Ok(crate::vms::message(vms, &vm))
}

pub fn resume_in(
    root: &Path,
    vms: &dyn crate::vms::VmPort,
    req: &ResumeVirtualMachineRequest,
) -> Result<VirtualMachine, Status> {
    find(vms, root, &req.namespace, &req.name)?;
    let vm_ref = reference(&req.namespace, &req.name);
    let _lock = crate::vm_lock::acquire(root, &req.namespace, &req.name)?;
    vms.unpause(&vm_ref).map_err(|e| status_of(&e))?;
    let vm = vms.status(&vm_ref).map_err(|e| status_of(&e))?;
    Ok(crate::vms::message(vms, &vm))
}

/// `ListSnapshots`: the engine's `delonix_vm::snapshots` reports names only
/// — `includes_memory`/`state` are not tracked per snapshot today, so both
/// are left at their zero value rather than guessed. Read, not a mutation:
/// no operation is written.
pub fn list_snapshots_in(
    root: &Path,
    vms: &dyn crate::vms::VmPort,
    req: &ListSnapshotsRequest,
) -> Result<ListSnapshotsResponse, Status> {
    find(vms, root, &req.namespace, &req.virtual_machine)?;
    let vm_ref = reference(&req.namespace, &req.virtual_machine);
    let names = vms.snapshots(&vm_ref).map_err(|e| status_of(&e))?;
    Ok(ListSnapshotsResponse {
        snapshots: names
            .into_iter()
            .map(|name| Snapshot {
                name,
                includes_memory: false,
                state: String::new(),
            })
            .collect(),
    })
}

fn snapshot_target(vm: &str, snap: &str) -> String {
    format!("VirtualMachine/{vm}/Snapshot/{snap}")
}

/// `CreateSnapshot` under `root`.
pub fn create_snapshot_in(
    root: &Path,
    vms: &dyn crate::vms::VmPort,
    req: &CreateSnapshotRequest,
) -> Result<Operation, Status> {
    if req.snapshot.is_empty() {
        return Err(Status::invalid_argument(
            "CreateSnapshot: snapshot is required",
        ));
    }
    let target = snapshot_target(&req.virtual_machine, &req.snapshot);
    let fp = named_fingerprint(&req.namespace);
    if let Some(found) = operations::replay(root, "create", &target, &req.request_id, &fp)? {
        return Ok(operations::message(&found));
    }
    find(vms, root, &req.namespace, &req.virtual_machine)?;
    let vm_ref = reference(&req.namespace, &req.virtual_machine);
    let _lock = match turn(
        root,
        &req.namespace,
        &req.virtual_machine,
        &Request {
            verb: "create",
            target: &target,
            request_id: &req.request_id,
            fingerprint: &fp,
        },
    )? {
        Turn::Mine(lock) => lock,
        Turn::Answered(found) => return Ok(operations::message(&found)),
    };
    let rec = match operations::begin(root, "create", &target, &req.request_id, &fp)? {
        Begun::Replay(found) => return Ok(operations::message(&found)),
        Begun::New(rec) => rec,
    };
    let outcome = vms.snapshot(&vm_ref, &req.snapshot).map(|()| String::new());
    Ok(operations::message(&operations::finish(
        root, rec, outcome,
    )?))
}

/// `RestoreSnapshot` under `root`.
pub fn restore_snapshot_in(
    root: &Path,
    vms: &dyn crate::vms::VmPort,
    req: &RestoreSnapshotRequest,
) -> Result<Operation, Status> {
    let target = snapshot_target(&req.virtual_machine, &req.snapshot);
    let fp = named_fingerprint(&req.namespace);
    if let Some(found) = operations::replay(root, "restore", &target, &req.request_id, &fp)? {
        return Ok(operations::message(&found));
    }
    find(vms, root, &req.namespace, &req.virtual_machine)?;
    let vm_ref = reference(&req.namespace, &req.virtual_machine);
    let _lock = match turn(
        root,
        &req.namespace,
        &req.virtual_machine,
        &Request {
            verb: "restore",
            target: &target,
            request_id: &req.request_id,
            fingerprint: &fp,
        },
    )? {
        Turn::Mine(lock) => lock,
        Turn::Answered(found) => return Ok(operations::message(&found)),
    };
    let rec = match operations::begin(root, "restore", &target, &req.request_id, &fp)? {
        Begun::Replay(found) => return Ok(operations::message(&found)),
        Begun::New(rec) => rec,
    };
    let outcome = vms
        .restore(&vm_ref, &req.snapshot)
        .map(|()| target_href(&req.namespace, &req.virtual_machine));
    Ok(operations::message(&operations::finish(
        root, rec, outcome,
    )?))
}

/// `DeleteSnapshot` under `root`.
pub fn delete_snapshot_in(
    root: &Path,
    vms: &dyn crate::vms::VmPort,
    req: &DeleteSnapshotRequest,
) -> Result<Operation, Status> {
    let target = snapshot_target(&req.virtual_machine, &req.snapshot);
    let fp = named_fingerprint(&req.namespace);
    if let Some(found) = operations::replay(root, "delete", &target, &req.request_id, &fp)? {
        return Ok(operations::message(&found));
    }
    find(vms, root, &req.namespace, &req.virtual_machine)?;
    let vm_ref = reference(&req.namespace, &req.virtual_machine);
    let _lock = match turn(
        root,
        &req.namespace,
        &req.virtual_machine,
        &Request {
            verb: "delete",
            target: &target,
            request_id: &req.request_id,
            fingerprint: &fp,
        },
    )? {
        Turn::Mine(lock) => lock,
        Turn::Answered(found) => return Ok(operations::message(&found)),
    };
    let rec = match operations::begin(root, "delete", &target, &req.request_id, &fp)? {
        Begun::Replay(found) => return Ok(operations::message(&found)),
        Begun::New(rec) => rec,
    };
    let outcome = vms
        .delete_snapshot(&vm_ref, &req.snapshot)
        .map(|()| String::new());
    Ok(operations::message(&operations::finish(
        root, rec, outcome,
    )?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::v1::OperationState;
    use delonix_compute::capability::{
        CapabilityState, HealthStatus, ProviderHealth, ProviderKind, ProviderReport,
    };
    use delonix_compute::vm_backend::{BackendRegistration, Boot, CreateStage, VmBackend};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    /// The crate's own `delonix-sdn`-backed network port (dev-dependency): the
    /// tests' stand-in for the one the bin composes.
    const NET: crate::net_ops::LocalNet = crate::net_ops::LocalNet;

    struct Fake {
        running: &'static Mutex<std::collections::HashSet<String>>,
    }
    impl VmBackend for Fake {
        fn id(&self) -> &'static str {
            "fake-vm-ops"
        }
        fn available(&self) -> bool {
            true
        }
        fn manages_own_storage(&self) -> bool {
            true
        }
        fn boot(
            &self,
            _vmdir: &Path,
            cfg: &VmConfig,
            _overlay: &str,
            _on: &dyn Fn(CreateStage),
        ) -> delonix_model::Result<Boot> {
            self.running.lock().unwrap().insert(cfg.name.clone());
            Ok(Boot {
                pid: None,
                tap: format!("tap-{}", cfg.name),
                mac: delonix_compute::vm_registry::mac_for(&cfg.name),
                api_socket: String::new(),
                ip: Some("203.0.113.9".into()),
                lease_floor: None,
            })
        }
        fn is_running(&self, vm: &delonix_compute::Vm) -> bool {
            self.running.lock().unwrap().contains(&vm.name)
        }
        fn ip(&self, _vm: &delonix_compute::Vm) -> Option<String> {
            Some("203.0.113.9".into())
        }
        /// A guest that needs two seconds.
        fn shutdown_guest(
            &self,
            _vmdir: &Path,
            _vm: &delonix_compute::Vm,
            grace: Duration,
        ) -> delonix_model::Result<bool> {
            Ok(grace >= Duration::from_secs(2))
        }
        fn stop(&self, _vmdir: &Path, vm: &delonix_compute::Vm) -> delonix_model::Result<()> {
            self.running.lock().unwrap().remove(&vm.name);
            Ok(())
        }
    }

    /// A LOCAL backend (it does not own its storage), so the engine asks it
    /// the network question. Never booted: the tests that use it are refused
    /// before the overlay.
    struct LocalFake;
    impl VmBackend for LocalFake {
        fn id(&self) -> &'static str {
            LOCAL
        }
        fn available(&self) -> bool {
            true
        }
        fn boot(
            &self,
            _vmdir: &Path,
            cfg: &VmConfig,
            _overlay: &str,
            _on: &dyn Fn(CreateStage),
        ) -> delonix_model::Result<Boot> {
            panic!("'{}' reached boot: the refusal must come first", cfg.name)
        }
        fn is_running(&self, _vm: &delonix_compute::Vm) -> bool {
            false
        }
        fn ip(&self, _vm: &delonix_compute::Vm) -> Option<String> {
            None
        }
        fn stop(&self, _vmdir: &Path, _vm: &delonix_compute::Vm) -> delonix_model::Result<()> {
            Ok(())
        }
    }
    const LOCAL: &str = "fake-vm-local";

    /// The node's network for this test binary: it declares `lab-net` only.
    struct LabNet;
    impl delonix_compute::ports::VmNetwork for LabNet {
        fn ensure_network(&self, _name: &str) -> delonix_model::Result<()> {
            Ok(())
        }
        fn is_declared(&self, name: &str) -> delonix_model::Result<bool> {
            Ok(name == "lab-net")
        }
        fn attach_tap(
            &self,
            _vm: &str,
            _network: &str,
            _mac: &str,
            _namespace: &str,
            _grant: &delonix_compute::ports::TapSourceGrant,
        ) -> delonix_model::Result<String> {
            Ok("tap0".into())
        }
        fn lease_ip(&self, _network: &str, _mac: &str) -> Option<String> {
            None
        }
        fn detach_tap(&self, _vm: &str, _lease: Option<&str>) {}
        fn join_argv(&self) -> Option<Vec<String>> {
            None
        }
    }

    /// `register_backend` is process-global, like every other `delonix-vm`
    /// test that seeds one (see `vms.rs`): registering twice with the same
    /// id is refused, so this runs once per test binary. Tests share the
    /// one `running` set and avoid collisions the same way `vms.rs`'s do —
    /// by using a distinct VM name each.
    fn seeded() -> &'static str {
        static ONCE: AtomicBool = AtomicBool::new(false);
        static RUNNING: std::sync::OnceLock<Mutex<std::collections::HashSet<String>>> =
            std::sync::OnceLock::new();
        let running = RUNNING.get_or_init(|| Mutex::new(std::collections::HashSet::new()));
        if !ONCE.swap(true, Ordering::SeqCst) {
            delonix_vm::register_backend(BackendRegistration {
                id: "fake-vm-ops",
                aliases: &[],
                auto_selectable: false,
                new: Box::new(move || Ok(Box::new(Fake { running }) as Box<dyn VmBackend>)),
                report: Box::new(|| {
                    ProviderReport::build(
                        "fake-vm-ops",
                        ProviderKind::Compute,
                        true,
                        ProviderHealth {
                            status: HealthStatus::Healthy,
                            reason: "Test",
                            message: String::new(),
                        },
                        |_| CapabilityState::NotImplemented,
                    )
                }),
            })
            .unwrap();
            delonix_vm::register_backend(BackendRegistration {
                id: LOCAL,
                aliases: &[],
                auto_selectable: false,
                new: Box::new(|| Ok(Box::new(LocalFake) as Box<dyn VmBackend>)),
                report: Box::new(|| {
                    ProviderReport::build(
                        LOCAL,
                        ProviderKind::Compute,
                        true,
                        ProviderHealth {
                            status: HealthStatus::Healthy,
                            reason: "Test",
                            message: String::new(),
                        },
                        |_| CapabilityState::NotImplemented,
                    )
                }),
            })
            .unwrap();
            delonix_vm::set_network(Box::new(LabNet));
        }
        "fake-vm-ops"
    }

    /// A network this node never declared is `NOT_FOUND`, with DX-4505 and the
    /// command that declares it — and NOTHING is acknowledged: no operation,
    /// no `vms/`. Before, the create was accepted and failed inside, after the
    /// overlay and the domain, on the hypervisor's own «no network with
    /// matching name».
    #[test]
    fn an_undeclared_network_is_not_found_before_anything_is_acknowledged() {
        seeded();
        let dir = tempfile::tempdir().unwrap();
        let mut req = create_req("web-net", "");
        let spec = req.spec.as_mut().unwrap();
        spec.provider = LOCAL.into();
        spec.networks = vec![NetworkAttachment {
            network: "cf-nope".into(),
            ..Default::default()
        }];
        let err = create_in(
            dir.path(),
            &crate::store::LocalStore(dir.path().to_path_buf()),
            &crate::vms::LocalVmReads(dir.path().to_path_buf()),
            &NET,
            &req,
        )
        .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound, "{err:?}");
        assert!(
            err.message().contains("'cf-nope'")
                && err.message().contains("delonix network create cf-nope"),
            "{}",
            err.message()
        );
        assert_eq!(
            err.metadata().get(crate::network_ops::DX_METADATA).unwrap(),
            "4505"
        );
        assert_eq!(operations_on_disk(dir.path()), 0);
        // `exists` opens the store, so `vms/` may be there — empty: no record,
        // no overlay, no seed.
        let left: Vec<_> = std::fs::read_dir(dir.path().join("vms"))
            .map(|d| d.map(|e| e.unwrap().file_name()).collect())
            .unwrap_or_default();
        assert!(left.is_empty(), "{left:?}");
    }

    /// The same request on a backend that owns its storage is not refused
    /// here: a remote node maps (or refuses) a network name itself.
    #[test]
    fn a_remote_backend_is_not_asked_whether_this_node_declares_its_network() {
        let remote = seeded();
        let dir = tempfile::tempdir().unwrap();
        let mut req = create_req("web-net-far", "");
        req.spec.as_mut().unwrap().networks = vec![NetworkAttachment {
            network: "vmbr9".into(),
            ..Default::default()
        }];
        assert_eq!(req.spec.as_ref().unwrap().provider, remote);
        let op = create_in(
            dir.path(),
            &crate::store::LocalStore(dir.path().to_path_buf()),
            &crate::vms::LocalVmReads(dir.path().to_path_buf()),
            &NET,
            &req,
        )
        .unwrap();
        assert_eq!(op.state, OperationState::Succeeded as i32);
    }

    /// The node-API half of the admission gap this session closed: a node that
    /// set `denyLatestVmImage` refused the CLI `vm create` of a `:latest` image
    /// and ADMITTED the identical VM over gRPC. `create_in` now runs the same
    /// `policy.json`, so the request is `PERMISSION_DENIED` and nothing is
    /// acknowledged — the refusal lands before `operations::begin`.
    #[test]
    fn a_latest_vm_image_is_refused_by_the_node_policy_over_grpc() {
        seeded();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("policy.json"),
            r#"{"denyLatestVmImage": true}"#,
        )
        .unwrap();
        let mut req = create_req("web-latest", "");
        req.spec.as_mut().unwrap().image = "golden:latest".into();
        let err = create_in(
            dir.path(),
            &crate::store::LocalStore(dir.path().to_path_buf()),
            &crate::vms::LocalVmReads(dir.path().to_path_buf()),
            &NET,
            &req,
        )
        .unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied, "{err:?}");
        assert!(
            err.message().contains("ADM-LATEST-VM-IMAGE")
                && err.message().contains("golden:latest"),
            "{}",
            err.message()
        );
        // Fail-closed AND fail-early: no operation was begun for a refused VM.
        assert_eq!(operations_on_disk(dir.path()), 0);
    }

    /// The control: a pinned image on the very same policy is admitted, so the
    /// gate refuses `:latest` specifically and does not block every create.
    #[test]
    fn a_pinned_vm_image_passes_the_same_policy() {
        let provider = seeded();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("policy.json"),
            r#"{"denyLatestVmImage": true}"#,
        )
        .unwrap();
        let mut req = create_req("web-pinned", "");
        {
            let spec = req.spec.as_mut().unwrap();
            spec.image = "golden:1.0".into();
            spec.provider = provider.to_string();
        }
        let op = create_in(
            dir.path(),
            &crate::store::LocalStore(dir.path().to_path_buf()),
            &crate::vms::LocalVmReads(dir.path().to_path_buf()),
            &NET,
            &req,
        )
        .unwrap();
        assert_eq!(op.state, OperationState::Succeeded as i32);
    }

    fn create_req(name: &str, request_id: &str) -> CreateVirtualMachineRequest {
        CreateVirtualMachineRequest {
            name: name.into(),
            request_id: request_id.into(),
            labels: [("app".to_string(), "web".to_string())].into(),
            spec: Some(VirtualMachineSpec {
                image: "fake.qcow2".into(),
                vcpus: 2,
                memory_bytes: 2 * 1024 * 1024 * 1024,
                provider: seeded().to_string(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn operations_on_disk(root: &Path) -> usize {
        std::fs::read_dir(root.join("operations"))
            .map(|d| d.count())
            .unwrap_or(0)
    }

    #[test]
    fn create_is_persisted_running_before_the_work_and_the_vm_reads_back_with_its_labels() {
        seeded();
        let dir = tempfile::tempdir().unwrap();
        let op = create_in(
            dir.path(),
            &crate::store::LocalStore(dir.path().to_path_buf()),
            &crate::vms::LocalVmReads(dir.path().to_path_buf()),
            &NET,
            &create_req("web-1", ""),
        )
        .unwrap();
        assert_eq!(op.state, OperationState::Succeeded as i32);
        assert_eq!(op.verb, "create");
        assert_eq!(op.target, "VirtualMachine/web-1");
        let target = op.links.iter().find(|l| l.rel == "target").unwrap();
        assert_eq!(target.href, "/v1/namespaces/default/virtualmachines/web-1");

        let vm = crate::vms::get_in(
            dir.path(),
            &crate::vms::LocalVmReads(dir.path().to_path_buf()),
            &crate::proto::v1::GetVirtualMachineRequest {
                name: "web-1".into(),
                namespace: String::new(),
            },
        )
        .unwrap();
        assert_eq!(vm.meta.unwrap().labels["app"], "web");
        assert_eq!(vm.spec.unwrap().vcpus, 2);
    }

    #[test]
    fn a_name_already_taken_is_refused_and_no_operation_is_written() {
        seeded();
        let dir = tempfile::tempdir().unwrap();
        create_in(
            dir.path(),
            &crate::store::LocalStore(dir.path().to_path_buf()),
            &crate::vms::LocalVmReads(dir.path().to_path_buf()),
            &NET,
            &create_req("web-2", ""),
        )
        .unwrap();
        let before = operations_on_disk(dir.path());
        let err = create_in(
            dir.path(),
            &crate::store::LocalStore(dir.path().to_path_buf()),
            &crate::vms::LocalVmReads(dir.path().to_path_buf()),
            &NET,
            &create_req("web-2", ""),
        )
        .unwrap_err();
        assert_eq!(err.code(), tonic::Code::AlreadyExists);
        assert_eq!(operations_on_disk(dir.path()), before);
    }

    #[test]
    fn the_same_create_sent_twice_boots_once() {
        seeded();
        let dir = tempfile::tempdir().unwrap();
        let first = create_in(
            dir.path(),
            &crate::store::LocalStore(dir.path().to_path_buf()),
            &crate::vms::LocalVmReads(dir.path().to_path_buf()),
            &NET,
            &create_req("web-3", "rid-1"),
        )
        .unwrap();
        let again = create_in(
            dir.path(),
            &crate::store::LocalStore(dir.path().to_path_buf()),
            &crate::vms::LocalVmReads(dir.path().to_path_buf()),
            &NET,
            &create_req("web-3", "rid-1"),
        )
        .unwrap();
        assert_eq!(first.id, again.id);
        assert_eq!(again.state, OperationState::Succeeded as i32);
    }

    #[test]
    fn an_invalid_spec_is_refused_before_anything_is_acknowledged() {
        seeded();
        let dir = tempfile::tempdir().unwrap();
        let mut req = create_req("web-4", "");
        req.spec.as_mut().unwrap().image.clear();
        let err = create_in(
            dir.path(),
            &crate::store::LocalStore(dir.path().to_path_buf()),
            &crate::vms::LocalVmReads(dir.path().to_path_buf()),
            &NET,
            &req,
        )
        .unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(!dir.path().join("vms").exists());
        assert_eq!(operations_on_disk(dir.path()), 0);

        let mut two_nets = create_req("web-5", "");
        two_nets.spec.as_mut().unwrap().networks = vec![
            NetworkAttachment {
                network: "a".into(),
                ..Default::default()
            },
            NetworkAttachment {
                network: "b".into(),
                ..Default::default()
            },
        ];
        let err = create_in(
            dir.path(),
            &crate::store::LocalStore(dir.path().to_path_buf()),
            &crate::vms::LocalVmReads(dir.path().to_path_buf()),
            &NET,
            &two_nets,
        )
        .unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);

        let mut with_data = create_req("web-6", "");
        with_data.spec.as_mut().unwrap().cloud_init = Some(CloudInit {
            user_data: "password: hunter2\n".into(),
            ..Default::default()
        });
        let err = create_in(
            dir.path(),
            &crate::store::LocalStore(dir.path().to_path_buf()),
            &crate::vms::LocalVmReads(dir.path().to_path_buf()),
            &NET,
            &with_data,
        )
        .unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(!err.message().contains("hunter2"), "{}", err.message());
    }

    #[test]
    fn user_data_and_the_account_reach_the_engine_and_the_digest() {
        let mut cfg = VmConfig::default();
        let ci = |user: &str, data: &str| CloudInit {
            user: user.into(),
            user_data: data.into(),
            ..Default::default()
        };
        set_cloud_init(&mut cfg, Some(&ci("ana", "#!/bin/sh\nhunter2\n"))).unwrap();
        assert_eq!(cfg.ci_user.as_deref(), Some("ana"));
        assert_eq!(
            cfg.user_data.as_ref().unwrap().as_str(),
            "#!/bin/sh\nhunter2\n"
        );
        for bad in ["root; rm", "Ana", "-x"] {
            let e = set_cloud_init(&mut VmConfig::default(), Some(&ci(bad, ""))).unwrap_err();
            assert_eq!(e.code(), tonic::Code::InvalidArgument, "{bad}");
        }

        let none = std::collections::HashMap::new();
        let fp = |c: &VmConfig| create_fingerprint(c, &none, &none);
        let with = fp(&cfg);
        assert!(
            with.contains(";secret=") && !with.contains("hunter2"),
            "{with}"
        );
        cfg.user_data = None;
        assert_ne!(fp(&cfg), with);
        assert!(!fp(&cfg).contains(";secret="));
    }

    /// #1707: the client says how long the guest has, and the operation how it
    /// ended — also when the same request is replayed.
    #[test]
    fn a_stop_reads_the_grace_period_and_says_how_the_vm_stopped() {
        let dir = tempfile::tempdir().unwrap();
        seeded();
        let vms = crate::vms::LocalVmReads(dir.path().to_path_buf());
        create_in(
            dir.path(),
            &crate::store::LocalStore(dir.path().to_path_buf()),
            &vms,
            &NET,
            &create_req("web-g", ""),
        )
        .unwrap();
        let req = |seconds, nanos| StopVirtualMachineRequest {
            name: "web-g".into(),
            request_id: "r1".into(),
            grace_period: Some(pbjson_types::Duration { seconds, nanos }),
            ..Default::default()
        };
        for bad in [req(-1, 0), req(0, -1), req(3601, 0), req(0, 1_000_000_000)] {
            let e = stop_in(dir.path(), &vms, &bad).unwrap_err();
            assert_eq!(e.code(), tonic::Code::InvalidArgument, "{bad:?}");
        }
        for _ in 0..2 {
            let op = stop_in(dir.path(), &vms, &req(0, 0)).unwrap();
            assert_eq!(
                op.progress_message,
                "the power was cut: the guest did not shut down"
            );
        }
        assert!(
            stop_in(dir.path(), &vms, &req(9, 0)).is_err(),
            "the same request_id with another grace period is another request"
        );
    }

    #[test]
    fn stop_keeps_the_record_and_delete_removes_it() {
        seeded();
        let dir = tempfile::tempdir().unwrap();
        create_in(
            dir.path(),
            &crate::store::LocalStore(dir.path().to_path_buf()),
            &crate::vms::LocalVmReads(dir.path().to_path_buf()),
            &NET,
            &create_req("web-7", ""),
        )
        .unwrap();
        let stop = stop_in(
            dir.path(),
            &crate::vms::LocalVmReads(dir.path().to_path_buf()),
            &StopVirtualMachineRequest {
                name: "web-7".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(stop.state, OperationState::Succeeded as i32);
        assert_eq!(stop.progress_message, "the guest shut down");
        assert!(delonix_vm::exists(dir.path(), "web-7"));

        let delete = delete_in(
            dir.path(),
            &crate::vms::LocalVmReads(dir.path().to_path_buf()),
            &DeleteVirtualMachineRequest {
                name: "web-7".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(delete.state, OperationState::Succeeded as i32);
        assert!(!delonix_vm::exists(dir.path(), "web-7"));

        let err = delete_in(
            dir.path(),
            &crate::vms::LocalVmReads(dir.path().to_path_buf()),
            &DeleteVirtualMachineRequest {
                name: "web-7".into(),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[test]
    fn a_vm_in_another_namespace_is_not_found_by_start_stop_or_delete() {
        seeded();
        let dir = tempfile::tempdir().unwrap();
        create_in(
            dir.path(),
            &crate::store::LocalStore(dir.path().to_path_buf()),
            &crate::vms::LocalVmReads(dir.path().to_path_buf()),
            &NET,
            &create_req("web-8", ""),
        )
        .unwrap();
        let err = start_in(
            dir.path(),
            &crate::vms::LocalVmReads(dir.path().to_path_buf()),
            &StartVirtualMachineRequest {
                name: "web-8".into(),
                namespace: "team-a".into(),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[test]
    fn pause_and_resume_are_synchronous_and_report_the_vm_directly() {
        seeded();
        let dir = tempfile::tempdir().unwrap();
        create_in(
            dir.path(),
            &crate::store::LocalStore(dir.path().to_path_buf()),
            &crate::vms::LocalVmReads(dir.path().to_path_buf()),
            &NET,
            &create_req("web-9", ""),
        )
        .unwrap();
        // This fake does not implement `pause`/`unpause` (the default is
        // "unsupported") — asserts the refusal is surfaced, not swallowed.
        let err = pause_in(
            dir.path(),
            &crate::vms::LocalVmReads(dir.path().to_path_buf()),
            &PauseVirtualMachineRequest {
                name: "web-9".into(),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }

    #[test]
    fn snapshot_lifecycle_is_an_operation_and_a_missing_vm_is_refused() {
        seeded();
        let dir = tempfile::tempdir().unwrap();
        let err = create_snapshot_in(
            dir.path(),
            &crate::vms::LocalVmReads(dir.path().to_path_buf()),
            &CreateSnapshotRequest {
                virtual_machine: "nope".into(),
                snapshot: "s1".into(),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    /// D3's regression test (review 2026-10-09, ADR-0076): writes the exact
    /// on-disk shape `bins/delonix/src/cmd/vmimage.rs::
    /// VmImageStore::save` produces — `<root>/vm-images/<name>.json` —
    /// recommending 4 vCPUs / 4 GiB, and asks `config_from_spec` to resolve
    /// `vcpus: 0, memory_bytes: 0` against it. Before this fix, this always
    /// resolved to the fixed `(1, "1G")`, ignoring the fixture entirely; the
    /// node API and the CLI's own `resolve_vm_defaults` (`bins/delonix-
    /// runtime-bin/src/cmd/vm.rs`) now agree on the identical input. Goes
    /// through the REAL `delonix_vm::image_defaults`/`VmImageJsonDefaults`
    /// reader, not a fake — the port this fixes is exactly the thing under
    /// test.
    #[test]
    fn zero_vcpus_and_memory_resolve_the_named_images_own_recorded_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let images_dir = dir.path().join("vm-images");
        std::fs::create_dir_all(&images_dir).unwrap();
        std::fs::write(
            images_dir.join("golden.json"),
            serde_json::json!({
                "name": "golden",
                "tag": "latest",
                "digest": "sha256:0",
                "size": 0,
                "ubuntu_release": null,
                "k8s_version": null,
                "created_unix": 0,
                "default_vcpus": 4,
                "default_memory": "4G",
                "default_backend": null,
            })
            .to_string(),
        )
        .unwrap();

        let cfg = config_from_spec(
            dir.path(),
            &crate::vms::LocalVmReads(dir.path().to_path_buf()),
            &NET,
            "web",
            None,
            &VirtualMachineSpec {
                image: "golden".into(),
                vcpus: 0,
                memory_bytes: 0,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(cfg.vcpus, 4, "the image's own recorded vCPU default");
        // The disk is the store's qcow2 for that name, not the name read as a
        // path: the overlay would answer NOT_FOUND for an image the store lists.
        assert_eq!(
            cfg.disk,
            images_dir.join("golden.qcow2").to_string_lossy(),
            "a store reference resolves to the store's own disk"
        );
        assert_eq!(
            cfg.memory, "4G",
            "the image's own recorded memory default, verbatim — same as the \
             CLI's resolve_vm_defaults, which also never normalizes it"
        );

        // An EXPLICIT value still wins over the image, same as the CLI.
        let explicit = config_from_spec(
            dir.path(),
            &crate::vms::LocalVmReads(dir.path().to_path_buf()),
            &NET,
            "web",
            None,
            &VirtualMachineSpec {
                image: "golden".into(),
                vcpus: 2,
                memory_bytes: 2 * 1024 * 1024 * 1024,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(explicit.vcpus, 2);
        assert_eq!(explicit.memory, "2048M");

        // An image reference with no sidecar at all still falls back to the
        // fixed default — this scenario was never the gap.
        let unregistered = config_from_spec(
            dir.path(),
            &crate::vms::LocalVmReads(dir.path().to_path_buf()),
            &NET,
            "web",
            None,
            &VirtualMachineSpec {
                image: "unregistered-disk.qcow2".into(),
                vcpus: 0,
                memory_bytes: 0,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(unregistered.vcpus, 1);
        assert_eq!(unregistered.memory, "1G");
    }

    /// REGRESSION (cli-tester, 2026-10-21): a VM attached to a network the
    /// node declared (`delonix network create cf-net2 --subnet ...`) reached
    /// the libvirt provider with no subnet, the provider could not define a
    /// network libvirt did not know, and the create FAILED with DX-9501 "no
    /// network with matching name". The CLI resolves the subnet; this side
    /// must too. A network with no record, and no attachment at all, still
    /// carry none — the engine's own bridge is not a libvirt network.
    #[test]
    fn a_declared_network_carries_its_subnet_to_the_provider() {
        let dir = tempfile::tempdir().unwrap();
        delonix_sdn::NetworkStore::open(dir.path())
            .unwrap()
            .create_with_cidr(
                "cf-net2",
                delonix_sdn::Cidr::parse("10.231.78.0/24").unwrap(),
            )
            .unwrap();
        let on = |network: &str| {
            config_from_spec(
                dir.path(),
                &crate::vms::LocalVmReads(dir.path().to_path_buf()),
                &NET,
                "web",
                None,
                &VirtualMachineSpec {
                    image: "golden".into(),
                    provider: "libvirt".into(),
                    networks: if network.is_empty() {
                        vec![]
                    } else {
                        vec![NetworkAttachment {
                            network: network.into(),
                            ..Default::default()
                        }]
                    },
                    ..Default::default()
                },
            )
            .unwrap()
        };

        let declared = on("cf-net2");
        assert_eq!(declared.network, "cf-net2");
        assert_eq!(
            declared.network_subnet.as_deref(),
            Some("10.231.78.0/24"),
            "the registry's subnet, so the provider can define the libvirt network"
        );
        assert_eq!(on("not-declared").network_subnet, None);
        assert_eq!(on("").network_subnet, None, "no attachment, no subnet");
        assert_eq!(
            on("bridge").network_subnet,
            None,
            "the reserved default has no record: its subnet is the engine's bridge"
        );
    }

    /// cli-tester, 2026-10-21: the attachment's name is joined onto the
    /// registry's directory, and `../outside` read a record from outside it
    /// (its subnet reached the provider) while `/etc/hostname` answered 500.
    /// A name the registry would not accept is an invalid argument, refused
    /// before any operation exists and before the disk is read.
    #[test]
    fn a_network_name_outside_the_registry_alphabet_is_invalid_argument() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join("networks")).unwrap();
        // A record-shaped file beside the registry, where `networks/../outside`
        // lands: read, its subnet would reach the provider.
        std::fs::write(root.join("outside"), "cidr=10.237.143.0/24\n").unwrap();
        for bad in ["../outside", "/etc/hostname", "a/b", "a b"] {
            let err = config_from_spec(
                &root,
                &crate::vms::LocalVmReads(root.clone()),
                &NET,
                "web",
                None,
                &VirtualMachineSpec {
                    image: "golden".into(),
                    provider: "libvirt".into(),
                    networks: vec![NetworkAttachment {
                        network: bad.into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            )
            .expect_err(bad);
            assert_eq!(err.code(), tonic::Code::InvalidArgument, "{bad}: {err:?}");
        }
    }

    #[test]
    fn a_create_takes_its_ceilings_or_refuses_them() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = |vcpus_max: i32, memory_max_bytes: i64| {
            config_from_spec(
                dir.path(),
                &crate::vms::LocalVmReads(dir.path().to_path_buf()),
                &NET,
                "web",
                None,
                &VirtualMachineSpec {
                    image: "golden".into(),
                    vcpus: 2,
                    memory_bytes: 1 << 30,
                    vcpus_max,
                    memory_max_bytes,
                    ..Default::default()
                },
            )
        };
        let c = cfg(4, (2 << 30) - 1).unwrap();
        assert_eq!((c.vcpus_max, c.memory_max_mib), (Some(4), Some(2048)));
        // A provider that adds nothing live is refused by name by the engine.
        assert_eq!(
            c.required_capabilities,
            ["vm.hotplug.cpu.add", "vm.hotplug.memory.add"]
        );
        let c = cfg(0, 0).unwrap();
        assert_eq!((c.vcpus_max, c.memory_max_mib), (None, None));
        assert!(c.required_capabilities.is_empty());
        for (v, m) in [(1, 0), (-1, 0), (0, 1 << 20), (0, -1)] {
            let e = cfg(v, m).unwrap_err();
            assert_eq!(e.code(), tonic::Code::InvalidArgument, "{v} {m}: {e}");
        }
    }
}
