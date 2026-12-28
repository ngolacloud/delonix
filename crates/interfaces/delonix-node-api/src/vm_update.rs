//! `VirtualMachineService::UpdateVirtualMachine` (ADR-0152): vCPUs, memory and
//! boot disk of a VM that already exists.
//!
//! The order is the whole point. Everything that can be refused is refused
//! before the operation exists, with nothing touched: the mask, a stale etag, a
//! disk that would shrink, what the provider cannot do, and — unless the caller
//! said `allow_restart` — a change that would stop the guest. What fails after
//! that is the operation, `FAILED`, and its message says what the VM is now.
//!
//! The decisions about the VM are the engine's ([`crate::vms::VmPort::plan_shape`]);
//! this module owns the request: mask, etag, idempotency, permission to restart.

use std::path::Path;
use std::time::Duration;

use delonix_compute::vm::{ShapeChange, ShapePath, ShapePlan};
use tonic::Status;

use crate::network_ops::{stale_etag, status_of};
use crate::operations::{self, Begun};
use crate::proto::v1::{Operation, UpdateVirtualMachineRequest, VirtualMachineSpec};
use crate::vm_lock::{turn, Request, Turn};

/// How long a live addition waits for the guest to use it — `vm update`'s own
/// default (ADR-0068 D4), so the two entry points mean the same by «partial».
const GUEST_WAIT: Duration = Duration::from_secs(60);

/// The mask and the spec as the change to make, or the refusal. Pure.
fn change_of(paths: &[String], spec: &VirtualMachineSpec) -> Result<ShapeChange, Status> {
    if paths.is_empty() {
        return Err(Status::invalid_argument(
            "UpdateVirtualMachine: update_mask is required and must not be empty",
        ));
    }
    // A masked field with no value would be «clear it», and a size has no
    // cleared state. (0 means «the image's default» on create only.)
    let size = |path: &str, value: i64| match u64::try_from(value) {
        Ok(v) if v > 0 => Ok(v),
        _ => Err(Status::invalid_argument(format!(
            "UpdateVirtualMachine: '{path}' is in update_mask and {value} is not a size"
        ))),
    };
    let mut change = ShapeChange::default();
    for raw in paths {
        match raw.trim() {
            path @ "spec.vcpus" => {
                change.vcpus = Some(size(path, spec.vcpus.into())? as u32);
            }
            path @ "spec.memory_bytes" => {
                change.memory_mib = Some(size(path, spec.memory_bytes)?.div_ceil(1 << 20));
            }
            path @ "spec.disk_bytes" => {
                change.disk_bytes = Some(size(path, spec.disk_bytes)?);
            }
            path @ "spec.vcpus_max" => {
                change.vcpus_max = Some(match spec.vcpus_max {
                    0 => None,
                    n => Some(size(path, n.into())? as u32),
                });
            }
            path @ "spec.memory_max_bytes" => {
                change.memory_max_mib = Some(match spec.memory_max_bytes {
                    0 => None,
                    n => Some(size(path, n)?.div_ceil(1 << 20)),
                });
            }
            path @ ("spec"
            | "spec.image"
            | "spec.networks"
            | "spec.cloud_init"
            | "spec.provider"
            | "spec.required_capabilities"
            | "spec.extensions"
            | "spec.restart"
            | "meta.labels"
            | "meta.annotations") => {
                return Err(Status::unimplemented(format!(
                    "UpdateVirtualMachine: '{path}' cannot be changed here yet — this engine \
                     serves spec.vcpus, spec.memory_bytes, spec.disk_bytes, spec.vcpus_max and \
                     spec.memory_max_bytes"
                )))
            }
            other => {
                return Err(Status::invalid_argument(format!(
                    "UpdateVirtualMachine: '{other}' in update_mask is not a field that can be \
                     updated"
                )))
            }
        }
    }
    Ok(change)
}

/// Everything that makes two updates of one VM different requests. The etag is
/// left out: a retry that read the VM again is still the same change.
fn fingerprint(namespace: &str, change: &ShapeChange, allow_restart: bool) -> String {
    let text = |v: Option<u64>| v.map(|n| n.to_string()).unwrap_or_default();
    operations::fingerprint_of(&[
        ("namespace", namespace),
        ("vcpus", &text(change.vcpus.map(u64::from))),
        ("memory_mib", &text(change.memory_mib)),
        ("disk_bytes", &text(change.disk_bytes)),
        // `0` is a change of its own here: it removes the ceiling.
        (
            "vcpus_max",
            &text(change.vcpus_max.map(|m| m.unwrap_or(0).into())),
        ),
        (
            "memory_max_mib",
            &text(change.memory_max_mib.map(|m| m.unwrap_or(0))),
        ),
        ("allow_restart", if allow_restart { "true" } else { "" }),
    ])
}

/// Refuses a plan that stops the guest without the caller's permission.
fn check_restart(name: &str, plan: &ShapePlan, allowed: bool) -> Result<(), Status> {
    match &plan.path {
        ShapePath::Restart(why) if !allowed => {
            let e: delonix_model::Error =
                delonix_compute::vm_error::Error::ResizeNeedsStopped(format!(
                    "virtual machine '{name}' would have to restart: {} — set allow_restart, or \
                     stop it first",
                    why.join("; ")
                ))
                .into();
            Err(status_of(&e))
        }
        _ => Ok(()),
    }
}

/// `UpdateVirtualMachine` under `root`.
pub fn update_in(
    root: &Path,
    vms: &dyn crate::vms::VmPort,
    req: &UpdateVirtualMachineRequest,
) -> Result<Operation, Status> {
    let namespace = if req.namespace.is_empty() {
        "default"
    } else {
        &req.namespace
    };
    // Both become part of a path below, so they are held to their alphabet first.
    if !delonix_compute::vm::valid_vm_name(&req.name)
        || !delonix_compute::vm::valid_vm_namespace(namespace)
    {
        return Err(Status::invalid_argument(format!(
            "UpdateVirtualMachine: '{namespace}/{}' is not a valid virtual machine name",
            req.name
        )));
    }
    let paths = req.update_mask.as_ref().map_or(&[][..], |m| &m.paths[..]);
    let change = change_of(paths, &req.spec.clone().unwrap_or_default())?;
    let target = format!("VirtualMachine/{}", req.name);
    let fp = fingerprint(namespace, &change, req.allow_restart);
    // Before the lock: a retry of a request still running is answered with that
    // operation, not made to wait for it.
    if let Some(found) = operations::replay(root, "update", &target, &req.request_id, &fp)? {
        return Ok(operations::message(&found));
    }

    // Qualified: a VM's name is unique in its namespace, not on the node.
    let vm_ref = format!("{namespace}/{}", req.name);
    let load = || crate::vms::find(vms, root, namespace, &req.name);
    // Asked before the lock too, so a name that is not there leaves no file.
    load()?;
    // The same request may have run while this one waited: its own etag is then
    // stale by its own doing, and the answer is its operation.
    let _lock = match turn(
        root,
        namespace,
        &req.name,
        &Request {
            verb: "update",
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
            return Err(stale_etag(format!(
                "virtual machine '{}' changed since etag '{}' was read (it is now '{current}')",
                req.name, req.etag
            )));
        }
    }
    let plan = vms
        .plan_shape(&vm_ref, &change)
        .map_err(|e| status_of(&e))?;
    check_restart(&req.name, &plan, req.allow_restart)?;

    let rec = match operations::begin(root, "update", &target, &req.request_id, &fp)? {
        Begun::Replay(found) => return Ok(operations::message(&found)),
        Begun::New(rec) => rec,
    };
    let (outcome, note) = match vms.apply_shape(&vm_ref, &plan, GUEST_WAIT) {
        Ok(out) if out.partial.is_empty() => (
            Ok(crate::vm_ops::target_href(&req.namespace, &req.name)),
            String::new(),
        ),
        // ADR-0068 D4: never a success. The record has the new size.
        Ok(out) => (
            Err(delonix_model::Error::coded(
                8504,
                delonix_model::Error::Timeout(out.partial.join("; ")),
            )),
            format!(
                "the VM has {} vCPUs and {} of memory assigned",
                out.vm.vcpus, out.vm.memory
            ),
        ),
        Err(f) => (Err(f.error.into()), f.left),
    };
    Ok(operations::message(&operations::finish_noted(
        root, rec, outcome, &note,
    )?))
}

#[cfg(test)]
mod tests;
