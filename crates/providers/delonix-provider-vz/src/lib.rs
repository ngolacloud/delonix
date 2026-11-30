//! Apple Virtualization.framework as a Delonix guest provider (ADR-0036 Phase 2).
//!
//! This is the macOS half of "run Delonix on a non-Linux laptop". It does NOT
//! port the engine: every load-bearing primitive of `delonix-linux` /
//! `delonix-sdn` is a Linux kernel interface with no equivalent on XNU. What it
//! does is boot a real Linux guest on the host's own hypervisor, so the
//! unmodified engine can run inside it — the same shape `podman machine`,
//! Colima and Lima all take, and the same shape a `kind: Vm` already has on
//! Linux, pointed at the engine's own binary instead of a tenant's.
//!
//! # Why a framework binding and not a VMM subprocess
//!
//! On Linux a VM backend shells out (`virsh`, `cloud-hypervisor`, `qemu-img`).
//! On macOS there is no VMM binary to shell out to: the hypervisor IS a
//! framework, reached in-process. Two consequences this crate is built around:
//!
//! 1. **The calling process must carry the `com.apple.security.virtualization`
//!    entitlement.** Measured on macOS 15.5 / Apple M4: without it the
//!    configuration refuses at `validateWithError` with `VZErrorDomain Code=2`,
//!    naming the entitlement; with an **ad-hoc** signature carrying it
//!    (`codesign --sign - --entitlements …`) the same configuration validates
//!    and the machine instantiates. No Apple Developer account, no provisioning
//!    profile and no notarisation are involved — see `docs/macos.md`.
//! 2. **The VM's lifetime is the process's lifetime.** The framework holds the
//!    guest in-process, so [`boot_blocking`] does not return while the guest
//!    runs. The caller is expected to be a dedicated supervisor process, the
//!    same role the Cloud Hypervisor VMM process plays on Linux.
//!
//! Everything else about the guest — provisioning it, reaching it, running
//! engine commands in it — is the host CLI's business, not this crate's.

use std::path::PathBuf;

/// What can go wrong booting a guest, in this crate's own terms.
///
/// Each variant names a DIFFERENT remedy, which is the whole reason it is not
/// one opaque string: a missing file is the operator's to create, a refused
/// configuration is the framework's verdict to read, and an unsupported target
/// is neither. The composition root maps these onto the engine's classed exit
/// codes; this crate does not reach for the shared error class, so it cannot
/// lose that distinction on the way out.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// This build cannot boot a guest here at all.
    #[error("{0}")]
    Unsupported(String),
    /// Something the guest needs is not on disk.
    #[error("{0}")]
    Missing(String),
    /// A value handed to this crate is not usable.
    #[error("{0}")]
    Invalid(String),
    /// The hypervisor refused, and its own wording is carried through.
    #[error("{context}: {detail}")]
    Framework { context: String, detail: String },
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// The result of every fallible operation here.
pub type Result<T> = std::result::Result<T, Error>;

/// What the guest is, in the terms the hypervisor needs.
///
/// Deliberately flat and owned: the supervisor process reads it from disk and
/// boots, with no engine state in between.
#[derive(Debug, Clone)]
pub struct GuestSpec {
    /// Virtual CPUs handed to the guest.
    pub cpus: u32,
    /// Guest RAM, in bytes.
    pub memory_bytes: u64,
    /// The guest's root disk: a **raw** image. Virtualization.framework attaches
    /// raw images only, which is why the provisioning side picks a distribution
    /// that publishes one instead of converting a qcow2 with a tool macOS does
    /// not ship.
    pub disk: PathBuf,
    /// A cloud-init NoCloud seed, attached read-only when present. Absent after
    /// first boot: cloud-init has already run and re-attaching it would re-run
    /// the one-time provisioning.
    pub seed: Option<PathBuf>,
    /// The EFI variable store. Created on first boot and reused afterwards, so
    /// the guest's boot entries survive a restart.
    pub nvram: PathBuf,
    /// The guest's MAC, in `aa:bb:cc:dd:ee:ff` form. Persisted by the caller
    /// rather than randomised per boot, because the host finds the guest's
    /// address by looking this MAC up in the shared-network lease table.
    pub mac: String,
    /// Where the guest's serial console is appended. It is the only thing that
    /// explains a guest that boots and never answers, so it is always attached.
    pub console: PathBuf,
}

#[cfg(target_os = "macos")]
mod darwin;

/// Boot the guest and hold it until it stops.
///
/// Returns `Ok(())` once the guest has powered down of its own accord; returns
/// an error if the configuration is rejected, the host refuses the start, or the
/// guest enters the framework's error state.
///
/// On a target that is not macOS this refuses by name. It says "not available
/// here", never "impossible": the engine's own doctrine is that a capability is
/// built behind a platform or a privilege, never dropped — on Linux the same job
/// is already done by the Cloud Hypervisor and libvirt providers.
pub fn boot_blocking(spec: &GuestSpec) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        darwin::boot_blocking(spec)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = spec;
        Err(Error::Unsupported(
            "Virtualization.framework is a macOS interface; this host is not macOS. \
             On Linux a guest is booted by the cloud-hypervisor or libvirt provider."
                .into(),
        ))
    }
}

/// Whether this build can boot a guest at all, without touching the host.
///
/// A caller uses it to tell "this platform has no hypervisor of ours" from "the
/// hypervisor is there and refused", which are different diagnoses with
/// different remedies.
pub const fn supported_on_this_target() -> bool {
    cfg!(target_os = "macos")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_target_support_flag_matches_the_boot_path_compiled_in() {
        // The two must never disagree: a caller that is told "supported" and
        // then gets the refusal has no way to diagnose which is lying.
        assert_eq!(supported_on_this_target(), cfg!(target_os = "macos"));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn off_macos_the_provider_refuses_by_name_instead_of_pretending() {
        let spec = GuestSpec {
            cpus: 2,
            memory_bytes: 2 << 30,
            disk: PathBuf::from("/nonexistent/disk.raw"),
            seed: None,
            nvram: PathBuf::from("/nonexistent/nvram.bin"),
            mac: "aa:bb:cc:dd:ee:ff".into(),
            console: PathBuf::from("/nonexistent/console.log"),
        };
        let err = boot_blocking(&spec).expect_err("must refuse off macOS");
        let msg = err.to_string();
        assert!(
            msg.contains("macOS"),
            "the refusal must name the platform: {msg}"
        );
        // And it must point at what DOES do the job, so the reader does not
        // conclude the engine cannot boot a guest at all.
        assert!(
            msg.contains("cloud-hypervisor") || msg.contains("libvirt"),
            "the refusal must name the Linux path: {msg}"
        );
    }
}
