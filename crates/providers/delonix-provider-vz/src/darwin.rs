//! The Virtualization.framework implementation, compiled only on macOS.
//!
//! Every call here is an Objective-C message into a system framework, so the
//! whole body is `unsafe` by nature. Two rules hold it together:
//!
//! * **The framework is the authority on validity.** The configuration is
//!   handed to `validateWithError` before any machine exists, and its own
//!   message is what reaches the caller — this crate does not re-implement
//!   Apple's rules, so it cannot disagree with them.
//! * **Everything stays on the thread that built the machine.** A
//!   `VZVirtualMachine` created without an explicit queue must be driven from
//!   the main queue, so the run loop is pumped in slices on this same thread
//!   rather than parked with a delegate on another one.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

use block2::StackBlock;
use objc2::rc::Retained;
use objc2::{AnyThread, ClassType};
use objc2_foundation::{NSArray, NSDate, NSError, NSRunLoop, NSString, NSURL};
use objc2_virtualization::{
    VZDirectorySharingDeviceConfiguration, VZDiskImageCachingMode,
    VZDiskImageStorageDeviceAttachment, VZDiskImageSynchronizationMode, VZEFIBootLoader,
    VZEFIVariableStore, VZEFIVariableStoreInitializationOptions, VZFileSerialPortAttachment,
    VZGenericPlatformConfiguration, VZMACAddress, VZNATNetworkDeviceAttachment, VZSharedDirectory,
    VZSingleDirectoryShare, VZVirtioBlockDeviceConfiguration,
    VZVirtioConsoleDeviceSerialPortConfiguration, VZVirtioEntropyDeviceConfiguration,
    VZVirtioFileSystemDeviceConfiguration, VZVirtioNetworkDeviceConfiguration,
    VZVirtioTraditionalMemoryBalloonDeviceConfiguration, VZVirtualMachine,
    VZVirtualMachineConfiguration, VZVirtualMachineState,
};

use crate::{Error, GuestSpec, Result};

/// How long the run loop is pumped before the guest's state is read again.
/// Short enough that a power-down is noticed promptly, long enough that the
/// supervisor is not a spin loop.
const PUMP_SECONDS: f64 = 0.25;

/// A file URL for a path. `NSURL::fileURLWithPath` is used rather than string
/// concatenation so a path with a space or a `#` survives.
fn file_url(path: &Path) -> Retained<NSURL> {
    let s = NSString::from_str(&path.to_string_lossy());
    NSURL::fileURLWithPath(&s)
}

/// Carry an `NSError` out as the engine's own error, keeping the framework's
/// wording — it is more precise than anything restated here.
fn from_ns(context: &str, err: &NSError) -> Error {
    let detail = err.localizedDescription().to_string();
    let reason = err
        .localizedFailureReason()
        .map(|r| r.to_string())
        .unwrap_or_default();
    let detail = if reason.is_empty() {
        detail
    } else {
        format!("{detail} {reason}")
    };
    Error::Framework {
        context: context.to_string(),
        detail,
    }
}

/// Attach the guest's root disk, with the caching mode NAMED.
///
/// `initWithURL:readOnly:` leaves the mode to the framework ("automatic"), and
/// under host load guests failed their first boot that way. Measured on an M5
/// Pro with macOS 26.5.1, in automatic/cached pairs while another guest
/// compiled: 8 failures in 50 with automatic, 0 in 49 with cached. Seven of the
/// eight were ext4 refusing a block bitmap that `resize2fs` had just created,
/// which remounts the root read-only. In the five of those images that were
/// kept, the refused bitmap was correct on disk, which points at the read.
/// Lima pins `Cached` for the same class of corruption (lima-vm/lima#1957).
///
/// `Full` keeps the guest's flushes going all the way to the storage, so using
/// the host's page cache does not weaken what an `fsync` in the guest promises.
fn attach_root_disk(disk: &Path) -> Result<Retained<VZDiskImageStorageDeviceAttachment>> {
    // SAFETY: an initializer message to a freshly allocated object. The URL is
    // retained across the call and the framework copies what it keeps.
    unsafe {
        VZDiskImageStorageDeviceAttachment::initWithURL_readOnly_cachingMode_synchronizationMode_error(
            VZDiskImageStorageDeviceAttachment::alloc(),
            &file_url(disk),
            false,
            VZDiskImageCachingMode::Cached,
            VZDiskImageSynchronizationMode::Full,
        )
    }
    .map_err(|e| from_ns("attaching the guest disk", &e))
}

/// Whether this Mac can give the guest its own `/dev/kvm`. The API arrived in
/// macOS 15, and calling it on an older one aborts the process.
pub fn nested_virtualization() -> bool {
    // SAFETY: a class property with no arguments, called only where it exists.
    objc2::available!(macos = 15.0)
        && unsafe { VZGenericPlatformConfiguration::isNestedVirtualizationSupported() }
}

pub(crate) fn limits() -> crate::Limits {
    // SAFETY: four class properties, read-only and valid on any thread.
    unsafe {
        crate::Limits {
            cpus: (
                VZVirtualMachineConfiguration::minimumAllowedCPUCount() as u32,
                VZVirtualMachineConfiguration::maximumAllowedCPUCount() as u32,
            ),
            memory_bytes: (
                VZVirtualMachineConfiguration::minimumAllowedMemorySize(),
                VZVirtualMachineConfiguration::maximumAllowedMemorySize(),
            ),
        }
    }
}

pub(crate) fn boot_blocking(spec: &GuestSpec) -> Result<()> {
    // Fail on the inputs before asking the hypervisor for anything: a missing
    // disk read back as a framework error would name the framework, not the
    // file the operator has to go and look at.
    if !spec.disk.exists() {
        return Err(Error::Missing(format!(
            "no guest disk at {} (a raw image; `machine init` creates it)",
            spec.disk.display()
        )));
    }
    if let Some(seed) = &spec.seed {
        if !seed.exists() {
            return Err(Error::Missing(format!(
                "no cloud-init seed at {}",
                seed.display()
            )));
        }
    }

    // SAFETY: every call below is an Objective-C message to
    // Virtualization.framework, which objc2 exposes as `unsafe` because it
    // cannot prove the receiver's thread or the argument's lifetime for us.
    // Three obligations are met here, and they are the whole reason this is one
    // block rather than many:
    //
    // * **Thread.** `VZVirtualMachine` built without an explicit queue must be
    //   messaged from the main queue. Nothing in this block moves to another
    //   thread, and the run loop at the end is pumped on this same thread, so
    //   the machine is only ever touched from where it was created.
    // * **Lifetimes.** Every object is held in a `Retained<_>` for as long as
    //   the configuration references it; the device arrays are built from
    //   retained slices, so the framework never sees a freed object.
    // * **Pointers.** The only raw pointer is the `NSError` the start
    //   completion block is handed, dereferenced solely after a null check and
    //   only inside the block the framework calls.
    unsafe {
        let cfg = VZVirtualMachineConfiguration::new();
        cfg.setCPUCount(spec.cpus as usize);
        cfg.setMemorySize(spec.memory_bytes);

        // ---- boot: EFI, so a stock cloud image boots with no kernel extraction
        let boot = VZEFIBootLoader::new();
        let nvram_url = file_url(&spec.nvram);
        let store = if spec.nvram.exists() {
            VZEFIVariableStore::initWithURL(VZEFIVariableStore::alloc(), &nvram_url)
        } else {
            VZEFIVariableStore::initCreatingVariableStoreAtURL_options_error(
                VZEFIVariableStore::alloc(),
                &nvram_url,
                VZEFIVariableStoreInitializationOptions::AllowOverwrite,
            )
            .map_err(|e| from_ns("creating the EFI variable store", &e))?
        };
        boot.setVariableStore(Some(&store));
        cfg.setBootLoader(Some(boot.as_super()));
        let platform = VZGenericPlatformConfiguration::new();
        if nested_virtualization() {
            platform.setNestedVirtualizationEnabled(true);
        }
        cfg.setPlatform(platform.as_super());

        // ---- storage: the root disk, plus the one-time cloud-init seed
        let root_att = attach_root_disk(&spec.disk)?;
        let root = VZVirtioBlockDeviceConfiguration::initWithAttachment(
            VZVirtioBlockDeviceConfiguration::alloc(),
            root_att.as_super(),
        );

        let mut storage = vec![Retained::into_super(root)];
        if let Some(seed) = &spec.seed {
            let seed_att = VZDiskImageStorageDeviceAttachment::initWithURL_readOnly_error(
                VZDiskImageStorageDeviceAttachment::alloc(),
                &file_url(seed),
                true,
            )
            .map_err(|e| from_ns("attaching the cloud-init seed", &e))?;
            let dev = VZVirtioBlockDeviceConfiguration::initWithAttachment(
                VZVirtioBlockDeviceConfiguration::alloc(),
                seed_att.as_super(),
            );
            storage.push(Retained::into_super(dev));
        }
        cfg.setStorageDevices(&NSArray::from_retained_slice(&storage));

        // ---- network: the host's shared NAT. The MAC is the caller's, because
        // it is the key the host uses to find the guest's leased address.
        let net = VZVirtioNetworkDeviceConfiguration::new();
        let mac =
            VZMACAddress::initWithString(VZMACAddress::alloc(), &NSString::from_str(&spec.mac))
                .ok_or_else(|| Error::Invalid(format!("not a MAC address: {}", spec.mac)))?;
        net.setMACAddress(&mac);
        net.setAttachment(Some(VZNATNetworkDeviceAttachment::new().as_super()));
        cfg.setNetworkDevices(&NSArray::from_retained_slice(&[Retained::into_super(net)]));

        // ---- console: appended, never truncated. A boot that fails leaves the
        // only evidence there is, and truncating on restart would erase it.
        let console_att = VZFileSerialPortAttachment::initWithURL_append_error(
            VZFileSerialPortAttachment::alloc(),
            &file_url(&spec.console),
            true,
        )
        .map_err(|e| from_ns("opening the serial console log", &e))?;
        let console = VZVirtioConsoleDeviceSerialPortConfiguration::new();
        console.setAttachment(Some(console_att.as_super()));
        cfg.setSerialPorts(&NSArray::from_retained_slice(&[Retained::into_super(
            console,
        )]));

        cfg.setEntropyDevices(&NSArray::from_retained_slice(&[Retained::into_super(
            VZVirtioEntropyDeviceConfiguration::new(),
        )]));
        cfg.setMemoryBalloonDevices(&NSArray::from_retained_slice(&[Retained::into_super(
            VZVirtioTraditionalMemoryBalloonDeviceConfiguration::new(),
        )]));

        // ---- shared directories (ADR-0111). Empty is the normal case and
        // attaches no device at all, so a guest that declares no mount is
        // configured exactly as before this existed.
        if !spec.mounts.is_empty() {
            let mut devices: Vec<Retained<VZDirectorySharingDeviceConfiguration>> =
                Vec::with_capacity(spec.mounts.len());
            for m in &spec.mounts {
                // The host side is checked HERE, not left to the framework: it
                // takes a URL and fails at boot, which reads as the guest
                // refusing to start rather than as a path that is not there.
                if !m.host.is_dir() {
                    return Err(Error::Missing(format!(
                        "shared directory {} does not exist, or is not a directory",
                        m.host.display()
                    )));
                }
                // The tag's rules are the framework's, asked rather than copied.
                let tag = NSString::from_str(&m.tag);
                VZVirtioFileSystemDeviceConfiguration::validateTag_error(&tag)
                    .map_err(|e| from_ns(&format!("the share tag {:?} was refused", m.tag), &e))?;

                let dir = VZSharedDirectory::initWithURL_readOnly(
                    VZSharedDirectory::alloc(),
                    &file_url(&m.host),
                    !m.writable,
                );
                let share = VZSingleDirectoryShare::initWithDirectory(
                    VZSingleDirectoryShare::alloc(),
                    &dir,
                );
                let dev = VZVirtioFileSystemDeviceConfiguration::initWithTag(
                    VZVirtioFileSystemDeviceConfiguration::alloc(),
                    &tag,
                );
                dev.setShare(Some(share.as_super()));
                devices.push(Retained::into_super(dev));
            }
            cfg.setDirectorySharingDevices(&NSArray::from_retained_slice(&devices));
        }

        // The framework decides validity. Its message is carried out verbatim —
        // this is also where a missing entitlement surfaces, by name.
        cfg.validateWithError()
            .map_err(|e| from_ns("the guest configuration was refused", &e))?;

        let vm = VZVirtualMachine::initWithConfiguration(VZVirtualMachine::alloc(), &cfg);

        // `start` is asynchronous: the completion block is the only place a
        // start failure is reported, so it is captured and checked below rather
        // than inferred from the state.
        let start_err: Rc<RefCell<Option<Error>>> = Rc::new(RefCell::new(None));
        let sink = Rc::clone(&start_err);
        let handler = StackBlock::new(move |err: *mut NSError| {
            if !err.is_null() {
                let e = &*err;
                *sink.borrow_mut() = Some(from_ns("the host refused to start the guest", e));
            }
        });
        vm.startWithCompletionHandler(&handler);

        let run_loop = NSRunLoop::currentRunLoop();
        loop {
            let until = NSDate::dateWithTimeIntervalSinceNow(PUMP_SECONDS);
            run_loop.runUntilDate(&until);

            if let Some(e) = start_err.borrow_mut().take() {
                return Err(e);
            }
            match vm.state() {
                // Powered down of its own accord: that is this function's
                // success, and the supervisor process exits with it.
                VZVirtualMachineState::Stopped => return Ok(()),
                VZVirtualMachineState::Error => {
                    return Err(Error::Framework {
                        context: "the guest entered the hypervisor's error state".into(),
                        detail: "see the console log".into(),
                    })
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_root_disk_never_leaves_its_caching_mode_to_the_framework() {
        // Read back from the framework's own object, not from our arguments: the
        // defect was a mode nobody had chosen, and only the attachment says
        // which one is in force.
        let disk =
            std::env::temp_dir().join(format!("delonix-vz-caching-{}.raw", std::process::id()));
        std::fs::File::create(&disk)
            .and_then(|f| f.set_len(1 << 20))
            .expect("a raw image to attach");
        let attached = attach_root_disk(&disk);
        let _ = std::fs::remove_file(&disk);
        let att = attached.expect("the framework accepts a raw image");

        // SAFETY: property reads on an object this test holds retained.
        unsafe {
            assert_eq!(att.cachingMode(), VZDiskImageCachingMode::Cached);
            assert_eq!(
                att.synchronizationMode(),
                VZDiskImageSynchronizationMode::Full
            );
            assert!(!att.isReadOnly());
        }
    }
}
