//! One change of a VM's size, whatever its power state (ADR-0152).
//!
//! `vm resize` is cold and `vm update` is live, and each refuses what belongs to
//! the other: a person at a terminal reads the refusal and picks the next
//! command. A program has to know BEFORE anything happens whether its change
//! costs a reboot. So this is two steps:
//!
//! - [`VmEngine::plan_shape`] decides, changing nothing: which values really
//!   change, whether the backend can make them, and whether they fit the running
//!   guest. Everything that can be refused is refused here.
//! - [`VmEngine::apply_shape`] carries the plan out through the two paths that
//!   already exist, and when it fails says what it left behind.
//!
//! The caller serializes the two: nothing here holds a lock between them.

use super::*;
use crate::vm_backend::{qcow2_header_virtual_size, QCOW2_HEADER_LEN};

/// The size a VM is asked to have, as absolute values. `None` leaves a field alone.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ShapeChange {
    pub vcpus: Option<u32>,
    pub memory_mib: Option<u64>,
    /// The boot disk. Rounded UP to a whole GiB when it grows.
    pub disk_bytes: Option<u64>,
    /// The hotplug ceilings (ADR-0068 D3); `Some(None)` removes one.
    pub vcpus_max: Option<Option<u32>>,
    pub memory_max_mib: Option<Option<u64>>,
}

/// How a planned change is made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShapePath {
    /// The VM already has every value asked for.
    Unchanged,
    /// The VM is off: its next boot has the new size. It is not started.
    Cold,
    /// Added to the running guest.
    Live,
    /// The guest has to stop and start again; the reasons, one per field.
    Restart(Vec<String>),
}

/// What [`VmEngine::plan_shape`] decided. Only the values that change are `Some`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShapePlan {
    pub path: ShapePath,
    pub vcpus: Option<u32>,
    pub memory_mib: Option<u64>,
    pub disk_gib: Option<u32>,
    pub vcpus_max: Option<Option<u32>>,
    pub memory_max_mib: Option<Option<u64>>,
}

impl ShapePlan {
    /// Whether anything but the disk changes: what a failed restart has to undo.
    fn sizes(&self) -> bool {
        self.vcpus.is_some()
            || self.memory_mib.is_some()
            || self.vcpus_max.is_some()
            || self.memory_max_mib.is_some()
    }

    fn request(&self) -> ResizeRequest {
        ResizeRequest {
            vcpus: self.vcpus,
            memory: self.memory_mib.map(|m| format!("{m}M")),
            disk_size_gib: self.disk_gib,
            vcpus_max: self.vcpus_max,
            memory_max_mib: self.memory_max_mib,
        }
    }
}

/// What an applied change gave.
#[derive(Debug, Clone)]
pub struct ShapeOutcome {
    pub vm: Vm,
    /// Why the guest is not confirmed to use a live addition (ADR-0068 D4), one
    /// entry per field. Empty when everything asked for is in use.
    pub partial: Vec<String>,
}

/// A change that failed after it started: the cause, and what the VM is now.
#[derive(Debug)]
pub struct ShapeFailure {
    pub error: Error,
    pub left: String,
}

/// The virtual size in bytes of the qcow2 image at `path`, from its header (see
/// [`qcow2_header_virtual_size`]): readable while a hypervisor holds the file.
pub fn qcow2_virtual_size_of(path: &Path) -> Result<u64> {
    use std::io::Read;
    let refuse = |why: String| Error::Command {
        context: "vm disk size",
        message: format!("{}: {why}", path.display()),
    };
    let mut header = [0u8; QCOW2_HEADER_LEN];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut header))
        .map_err(|e| refuse(e.to_string()))?;
    qcow2_header_virtual_size(&header).ok_or_else(|| refuse("not a qcow2 image".into()))
}

impl<R, B, D, S> VmEngine<'_, R, B, D, S>
where
    R: StateRepository<Vm>,
    B: VmBackends,
    D: LocalDiskImages,
    S: SeedBuilder,
{
    /// Decides how `change` would be made, or refuses it. Changes nothing.
    pub fn plan_shape(&self, name: &str, change: &ShapeChange) -> Result<ShapePlan> {
        if *change == ShapeChange::default() {
            return Err(Error::InvalidResize(format!(
                "nothing to change on VM '{name}': name a vCPU count, a memory size and/or a \
                 disk size"
            )));
        }
        if change.vcpus == Some(0) || change.memory_mib == Some(0) || change.disk_bytes == Some(0) {
            return Err(Error::InvalidResize(format!(
                "VM '{name}' cannot have a size of 0"
            )));
        }
        let vm = self.status(name)?;
        refuse_suspended(&vm, "its size cannot change")?;
        let current_mib = mem_mib(&vm.memory);
        let mut plan = ShapePlan {
            path: ShapePath::Unchanged,
            vcpus: change.vcpus.filter(|v| *v != vm.vcpus),
            memory_mib: change.memory_mib.filter(|m| *m != current_mib),
            disk_gib: match change.disk_bytes {
                Some(bytes) => self.disk_growth(&vm, bytes)?,
                None => None,
            },
            vcpus_max: change.vcpus_max.filter(|m| *m != vm.vcpus_max),
            memory_max_mib: change.memory_max_mib.filter(|m| *m != vm.memory_max_mib),
        };
        if !plan.sizes() && plan.disk_gib.is_none() {
            return Ok(plan);
        }
        self.refuse_what_the_boot_ignores(&vm, &plan)?;
        // The rules of the cold path hold for every path: a ceiling a value
        // would pass is the same refusal live and across a restart.
        let (vcpus, mib, _, _) = check_shape(name, &vm, &plan.request())?;
        // A ceiling nothing can reach would be accepted and ignored.
        let mut needed = Vec::new();
        if matches!(plan.vcpus_max, Some(Some(max)) if max > vcpus) {
            needed.push(Capability::VmHotplugCpuAdd);
        }
        if matches!(plan.memory_max_mib, Some(Some(max)) if max > mib) {
            needed.push(Capability::VmHotplugMemoryAdd);
        }
        if !needed.is_empty() {
            self.backends.require(&vm.backend, &needed)?;
        }
        plan.path = match vm.status {
            Status::Paused => {
                return Err(Error::ResizeNeedsStopped(format!(
                    "VM '{name}' is paused: resume it or stop it before changing its size"
                )))
            }
            Status::Running => match self.restart_reasons(&vm, &plan) {
                reasons if reasons.is_empty() => ShapePath::Live,
                reasons => ShapePath::Restart(reasons),
            },
            _ => ShapePath::Cold,
        };
        if plan.path != ShapePath::Live {
            self.backends
                .require(&vm.backend, &[Capability::VmResizeCold])?;
        }
        // Refused here when the host clearly lacks the memory: at the next boot
        // the refusal would come after the stop. An estimate, because a guest
        // may hold less than its size; the boot itself still checks. A remote
        // guest gives nothing back to THIS host, which is the one checked.
        if let (Status::Running, Some(target)) = (&vm.status, plan.memory_mib) {
            if target > current_mib {
                let returned = if self.backends.for_vm(&vm)?.manages_own_storage() {
                    0
                } else {
                    current_mib
                };
                admission_verdict(
                    &VmConfig {
                        name: name.to_string(),
                        memory: format!("{target}M"),
                        ..VmConfig::default()
                    },
                    delonix_node::mem_available_mib().map(|a| a.saturating_add(returned)),
                    std::env::var("DELONIX_VM_RESERVE_MIB").ok().as_deref(),
                )?;
            }
        }
        Ok(plan)
    }

    /// Refuses a size the VM's own boot definition would override or
    /// contradict: accepted, it would be a record that lies or a VM that no
    /// longer boots.
    fn refuse_what_the_boot_ignores(&self, vm: &Vm, plan: &ShapePlan) -> Result<()> {
        let name = &vm.name;
        if vm.boot.libvirt_xml.is_some() && plan.sizes() {
            return Err(Error::InvalidResize(format!(
                "VM '{name}' boots from a whole domain definition (libvirtXml), which sets its \
                 vCPUs and memory: change them there"
            )));
        }
        let cpus_change = plan.vcpus.is_some() || plan.vcpus_max.is_some();
        if let (true, Some(t)) = (cpus_change, &vm.boot.cpu_topology) {
            let cpus = [t.sockets, t.cores, t.threads]
                .iter()
                .fold(1u32, |n, v| n.saturating_mul((*v).max(1)));
            let max = plan
                .vcpus_max
                .unwrap_or(vm.vcpus_max)
                .unwrap_or(plan.vcpus.unwrap_or(vm.vcpus));
            if cpus != max {
                return Err(Error::InvalidResize(format!(
                    "VM '{name}' declares a CPU topology of {cpus} CPUs, which contradicts \
                     {max} vCPUs — it would not boot"
                )));
            }
        }
        // What cannot be read back as bytes is not a size, on a stopped VM too.
        let sizes = [plan.memory_mib, plan.memory_max_mib.flatten()];
        if sizes.iter().flatten().any(|m| *m > (i64::MAX >> 20) as u64) {
            return Err(Error::InvalidResize(format!(
                "VM '{name}': that memory size is larger than this engine can record"
            )));
        }
        Ok(())
    }

    /// The whole GiB the boot disk grows to, `None` when it already has `bytes`.
    fn disk_growth(&self, vm: &Vm, bytes: u64) -> Result<Option<u32>> {
        self.backends
            .require(&vm.backend, &[Capability::VmDiskResize])?;
        let current = self
            .backends
            .for_vm(vm)?
            .boot_disk_bytes(&self.vmdir(), vm)?;
        // The second half is a request sent again: 2.5 GiB became 3 GiB, and
        // asking for 2.5 GiB once more is the size it has, not a shrink.
        if bytes == current || bytes.div_ceil(GIB_BYTES).saturating_mul(GIB_BYTES) == current {
            return Ok(None);
        }
        if bytes < current {
            return Err(Error::InvalidResize(format!(
                "VM '{}' disk is already {current} bytes — a disk can grow, never shrink (asked \
                 for {bytes} bytes)",
                vm.name
            )));
        }
        u32::try_from(bytes.div_ceil(GIB_BYTES))
            .map(Some)
            .map_err(|_| {
                Error::InvalidResize(format!(
                    "VM '{}': a disk of {bytes} bytes is larger than this engine can ask for",
                    vm.name
                ))
            })
    }

    /// Why `plan` cannot be made on the RUNNING `vm`. Empty when it can.
    fn restart_reasons(&self, vm: &Vm, plan: &ShapePlan) -> Vec<String> {
        let mut why = Vec::new();
        let mut field = |what: &str, now: u64, target: u64, ceiling: u64, cap: Capability| {
            if target < now {
                why.push(format!("{what} {now} -> {target} is a decrease"));
            } else if target > ceiling {
                why.push(format!(
                    "{what} {now} -> {target} has no hotplug headroom declared"
                ));
            } else if !self.backends.declares(&vm.backend, cap) {
                why.push(format!(
                    "the '{}' backend does not add {what} to a running guest",
                    vm.backend
                ));
            }
        };
        if let Some(v) = plan.vcpus {
            let now = u64::from(vm.vcpus);
            let ceiling = vm.vcpus_max.map_or(now, u64::from);
            field("vCPUs", now, v.into(), ceiling, Capability::VmHotplugCpuAdd);
        }
        if let Some(m) = plan.memory_mib {
            let now = mem_mib(&vm.memory);
            let ceiling = vm.memory_max_mib.unwrap_or(now);
            field(
                "memory (MiB)",
                now,
                m,
                ceiling,
                Capability::VmHotplugMemoryAdd,
            );
        }
        if plan.vcpus_max.is_some() || plan.memory_max_mib.is_some() {
            why.push("a hotplug ceiling is fixed when the VM boots".into());
        }
        if let Some(gib) = plan.disk_gib {
            why.push(format!(
                "the boot disk grows to {gib} GiB only while stopped"
            ));
        }
        why
    }

    /// Makes the change `plan` describes. The VM must not have moved since the
    /// plan was made; every step still applies its own refusals.
    pub fn apply_shape(
        &self,
        name: &str,
        plan: &ShapePlan,
        wait: Duration,
    ) -> std::result::Result<ShapeOutcome, ShapeFailure> {
        let done = |vm| ShapeOutcome {
            vm,
            partial: Vec::new(),
        };
        let failed = |error, left: &str| ShapeFailure {
            error,
            left: left.to_string(),
        };
        match &plan.path {
            ShapePath::Unchanged => self
                .status(name)
                .map(done)
                .map_err(|e| failed(e, "nothing was changed")),
            ShapePath::Live => self.apply_live(name, plan, wait),
            ShapePath::Cold => {
                let disk = self.disk_now(name);
                self.resize_shape(name, &plan.request())
                    .map(done)
                    .map_err(|e| failed(e, self.disk_note(name, disk)))
            }
            ShapePath::Restart(_) => self.apply_across_restart(name, plan).map(done),
        }
    }

    fn apply_live(
        &self,
        name: &str,
        plan: &ShapePlan,
        wait: Duration,
    ) -> std::result::Result<ShapeOutcome, ShapeFailure> {
        let req = plan.request();
        match self.update(name, req.vcpus, req.memory.as_deref(), wait) {
            Ok((vm, outcomes)) => Ok(ShapeOutcome {
                partial: outcomes
                    .into_iter()
                    .filter_map(|(field, outcome)| match outcome {
                        HotplugOutcome::Complete => None,
                        HotplugOutcome::Partial { reason } => Some(format!("{field}: {reason}")),
                    })
                    .collect(),
                vm,
            }),
            // vCPUs go first and are recorded as soon as they are in, so a
            // failure on memory leaves them: there is no hot remove to undo it.
            Err(error) => Err(ShapeFailure {
                left: match self.load_vm(name) {
                    Ok(vm) => format!(
                        "the VM is still running, with {} vCPUs and {} of memory on record",
                        vm.vcpus, vm.memory
                    ),
                    Err(e) => format!("the VM could not be read back ({e})"),
                },
                error,
            }),
        }
    }

    /// Stop, reshape, start. A failure after the stop tries to bring the guest
    /// back on the size it had, and says whether it did.
    fn apply_across_restart(
        &self,
        name: &str,
        plan: &ShapePlan,
    ) -> std::result::Result<Vm, ShapeFailure> {
        let before = self.load_vm(name).map_err(|error| ShapeFailure {
            error,
            left: "nothing was changed".into(),
        })?;
        let disk = self.disk_now(name);
        if let Err(error) = self.stop(name) {
            // A stop also reports a damaged disk AFTER the guest is down. Then
            // the guest stays down: starting it would write to that disk.
            let left = match self.status(name) {
                Ok(vm) if vm.status == Status::Running => {
                    "the VM was not stopped and nothing was changed".into()
                }
                Ok(vm) => format!("the VM is {} and its size was not changed", vm.status),
                Err(e) => format!("the VM could not be read back ({e})"),
            };
            return Err(ShapeFailure { error, left });
        }
        let sized = plan.sizes();
        let old_size = ResizeRequest {
            vcpus: Some(before.vcpus),
            memory: Some(before.memory.clone()),
            vcpus_max: Some(before.vcpus_max),
            memory_max_mib: Some(before.memory_max_mib),
            disk_size_gib: None,
        };
        if let Err(error) = self.resize_shape(name, &plan.request()) {
            // A backend with a definition of its own may have taken part of it
            // before it failed, so the old size is written again.
            let undone = match sized.then(|| self.resize_shape(name, &old_size)) {
                Some(Err(e)) => format!("; writing its previous size again also failed ({e})"),
                _ => String::new(),
            };
            let back = self.put_back(name);
            return Err(ShapeFailure {
                error,
                left: format!("{}{undone}; {back}", self.disk_note(name, disk)),
            });
        }
        // Memory that did not grow was in this host a moment ago: refusing it
        // now would take down a guest that was running.
        let grew = plan.memory_mib.is_some_and(|m| m > mem_mib(&before.memory));
        self.boot_again(name, grew).map_err(|error| {
            let undone = match sized.then(|| self.resize_shape(name, &old_size)) {
                Some(Err(e)) => Err(e),
                _ => Ok(()),
            };
            let left = match undone {
                Ok(()) => format!("{}; {}", self.disk_note(name, disk), self.put_back(name)),
                Err(e) => {
                    format!("the VM is STOPPED with the new size, which could not be undone ({e})")
                }
            };
            ShapeFailure { error, left }
        })
    }

    /// [`Self::start`] of a VM this change stopped.
    fn boot_again(&self, name: &str, admit: bool) -> Result<Vm> {
        let vm = self.load_vm(name)?;
        self.create_admitted(&self.restart_config(&vm), &|_| {}, admit)
    }

    /// Starts the guest on the size it had, and says how that went.
    fn put_back(&self, name: &str) -> String {
        match self.boot_again(name, false) {
            Ok(_) => "the VM was started again".into(),
            Err(e) => format!("the VM is STOPPED and could not be started again ({e})"),
        }
    }

    fn disk_now(&self, name: &str) -> Option<u64> {
        let vm = self.load_vm(name).ok()?;
        self.backends
            .for_vm(&vm)
            .ok()?
            .boot_disk_bytes(&self.vmdir(), &vm)
            .ok()
    }

    /// What a failed change did to the disk, which cannot be undone.
    fn disk_note(&self, name: &str, before: Option<u64>) -> &'static str {
        match (before, self.disk_now(name)) {
            (Some(was), Some(is)) if is > was => {
                "vCPUs and memory on record are as they were, but the disk HAS grown and stays grown"
            }
            _ => "vCPUs and memory on record are as they were",
        }
    }
}
