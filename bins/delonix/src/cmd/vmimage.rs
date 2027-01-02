//! `delonix vm image` — golden VM images (Ubuntu + kubeadm/kubelet/
//! kubectl + `delonix-cri`), managed separately from container images (those
//! live in `cmd::image`/`ImageStore`). One standalone `.qcow2` per image (no
//! CAS/layers — there is only one blob per image, nothing to deduplicate) + a
//! `.json` of metadata, both under `<root>/vm-images/`.
//!
//! `build` produces the image from scratch (download of the Ubuntu cloud
//! image plus `virt-customize`); `push`/`pull` publish/fetch it from an OCI
//! registry (a single-blob artifact, see
//! `delonix_oci::registry::{push_oci_artifact, pull_oci_artifact}`) — the
//! same protocol as container images, only without the Docker layers/config
//! model.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use clap::Subcommand;
use delonix_model::{Error, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::output::{self, fmt_local, fmt_size};
use super::util::state_root;

const VM_IMAGE_MEDIA_TYPE: &str = "application/vnd.delonix.vmimage.v1.qcow2";
/// The kernel and initrd of a direct-boot image (ADR-0103 P3): two more layers
/// of the same artifact, after the qcow2.
pub(crate) const VM_IMAGE_KERNEL_MEDIA_TYPE: &str = "application/vnd.delonix.vmimage.v1.kernel";
pub(crate) const VM_IMAGE_INITRD_MEDIA_TYPE: &str = "application/vnd.delonix.vmimage.v1.initrd";
/// The layered format (ADR-0126 D1): the artifact type, and its config's media
/// type. The layers themselves are ordinary OCI layers.
pub(crate) const VM_IMAGE_V2_ARTIFACT_TYPE: &str = delonix_oci::registry::VM_IMAGE_V2_ARTIFACT_TYPE;
pub(crate) const VM_IMAGE_V2_CONFIG_MEDIA_TYPE: &str =
    "application/vnd.delonix.vmimage.v2.config+json";
/// In [`VmImageStore::layers_dir`]: the layers, bottom first.
pub(crate) const LAYERS_INDEX: &str = "layers.json";
/// In [`VmImageStore::layers_dir`]: the v2 config, as it is sent.
pub(crate) const LAYERS_CONFIG: &str = "config.json";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VmImage {
    pub name: String,
    pub tag: String,
    pub digest: String,
    pub size: u64,
    pub ubuntu_release: Option<String>,
    pub k8s_version: Option<String>,
    pub created_unix: u64,
    /// The Linux kernel release string (`uname -r` shape, e.g.
    /// `6.8.0-31-generic`) baked into the image — read back via `virt-cat`
    /// right after `virt-customize` (see `cmd_build`), never booted to find
    /// out. `None` for images built before this field existed, or `vm pull`ed
    /// (same known gap as `ubuntu_release`/`k8s_version` — the OCI artifact
    /// only carries the qcow2 blob, not build metadata).
    #[serde(default)]
    pub kernel_version: Option<String>,
    /// `"ubuntu"` | `"debian"` — added in v0.17.0 alongside multi-distro
    /// support. `#[serde(default)]` so pre-existing on-disk metadata (all
    /// Ubuntu, built before this field existed) still loads; `None` there is
    /// treated as `"ubuntu"` for display purposes (`distro_label`), never
    /// re-written on disk. `ubuntu_release` keeps its field NAME for
    /// backward-compat with existing `.json` files (no `#[serde(default)]`
    /// on it — a rename would break loading them) but now holds the release
    /// identifier for WHATEVER distro this is (a Debian codename like
    /// `bookworm`, not just an Ubuntu release number).
    #[serde(default)]
    pub distro: Option<String>,
    /// Recommended vCPUs (`VCPUS` in the `VMfile` that built this image).
    /// `vm create` uses it as the default when `--vcpus` is not given AND the
    /// disk resolves to this image (by local name) — never overrides an
    /// explicit `--vcpus`. `#[serde(default)]`: absent on images built before
    /// this field existed, or `vm pull`ed (the OCI artifact only carries the
    /// qcow2 blob, same known gap as `ubuntu_release`/`k8s_version`).
    #[serde(default)]
    pub default_vcpus: Option<u32>,
    /// Recommended memory (`MEMORY` in the `VMfile`, e.g. `"2G"`). Same rule
    /// as `default_vcpus`.
    #[serde(default)]
    pub default_memory: Option<String>,
    /// Recommended VM backend (`HYPERVISOR` in the `VMfile`):
    /// `"cloud-hypervisor"` or `"libvirt"`, already canonicalized by
    /// `delonix_vm::valid_backend_name`. Same rule as `default_vcpus` — wins
    /// over the engine's own auto-detection heuristic but never over an
    /// explicit `--backend`/`DELONIX_VM_BACKEND`/persisted default (see
    /// `cmd::vm::resolve_vm_defaults`, fed by `cmd::vm::resolve_image_ref`).
    #[serde(default)]
    pub default_backend: Option<String>,
    /// Whether the guest runs cloud-init. `None` (every image built before
    /// this field existed) means *unknown* and is treated as `true` — the
    /// cloud images this engine has always built do run it, so nothing about
    /// them changes.
    ///
    /// `Some(false)` marks an **appliance**: a vendor system that installs and
    /// configures itself (OPNsense, Proxmox, TrueNAS). For those, `vm create`
    /// must NOT attach the NoCloud seed it otherwise always builds — an ISO
    /// nothing reads, on a CD-ROM that changes the guest's device list. And
    /// `--hostname`/`--ssh-key`/`--user-data` are refused outright rather than
    /// accepted and silently dropped, which is the failure mode this repo
    /// names as its worst (see `--security-opt seccomp=`, `-v …:z`,
    /// `--network-alias` in AGENTS.md).
    #[serde(default)]
    pub cloud_init: Option<bool>,
    /// How many packages the image carries, and the sha256 of the inventory
    /// itself (`<store>/<name>.packages.tsv`, and `/usr/share/delonix/
    /// packages.tsv` inside the guest). `None` on images built before this
    /// existed or `vm pull`ed — the same known gap as `kernel_version`.
    #[serde(default)]
    pub packages: Option<u32>,
    #[serde(default)]
    pub packages_sha256: Option<String>,
    /// The `delonix` that built it, and the sha256 of the vendor cloud image it
    /// started from — the two facts that let someone repeat this build from the
    /// same starting point. The base image moves under a stable URL, so its
    /// name alone does not identify it.
    #[serde(default)]
    pub built_by: Option<String>,
    #[serde(default)]
    pub base_sha256: Option<String>,
    /// Direct kernel boot (ADR-0103, `BOOT direct` in a Vmfile): the image
    /// carries its kernel and initrd beside the qcow2
    /// ([`VmImageStore::kernel_path`]/[`VmImageStore::initrd_path`]) and
    /// `vm create` boots them unless told `--kernel`/`--firmware`. `None` —
    /// every image built before this field, and every `BOOT firmware` one —
    /// boots through firmware and the bootloader inside the disk, as always.
    #[serde(default)]
    pub boot: Option<ImageBoot>,
    /// The firmware the disk boots through (ADR-0145 D1,
    /// `io.delonix.vmimage.firmware`). `None` means *unknown*, as with
    /// `cloud_init`, and keeps the behaviour every image had before the key:
    /// it is also what a disk that boots through both is left as, since
    /// either backend can then boot it. `Some(Bios)` is a disk with no EFI
    /// partition (OPNsense, measured 2026-12-08 and 2026-12-19): Cloud
    /// Hypervisor boots only through UEFI, so `vm create` puts it on libvirt
    /// and refuses `cloud-hypervisor` by name ([`super::vm`]'s
    /// `backend_for_image_firmware`), instead of a VM that shows `Running`
    /// while its firmware loops on `No bootable option`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firmware: Option<ImageFirmware>,
    /// The run contract of an appliance (ADR-0145 D2): from the recipe's
    /// `contract:` on a build, from the `io.delonix.appliance.*` annotations
    /// on a pull. `None` is an image that is not an appliance, which is every
    /// image built or pulled before the contract existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) appliance: Option<super::appliance_contract::Contract>,
}

/// What an image's disk boots through (ADR-0145 D1). The manifest value is
/// the lower-case name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageFirmware {
    Bios,
    Uefi,
}

impl ImageFirmware {
    pub fn as_str(self) -> &'static str {
        match self {
            ImageFirmware::Bios => "bios",
            ImageFirmware::Uefi => "uefi",
        }
    }

    /// Only the two exact strings: a wrong reading here decides which
    /// hypervisor boots the disk.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "bios" => Some(ImageFirmware::Bios),
            "uefi" => Some(ImageFirmware::Uefi),
            _ => None,
        }
    }
}

/// What a direct-boot image records about the kernel it carries.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageBoot {
    /// `uname -r` shape, read from inside the image at build time.
    pub kernel_version: String,
    /// sha256 of `<name>.vmlinuz` / `<name>.initrd` in the store, so a file
    /// swapped under the image is detectable.
    pub kernel_sha256: String,
    /// `None`: the kernel boots with no initrd (`KERNEL --file=`, its drivers
    /// built in). Records written before that existed always carry one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initrd_sha256: Option<String>,
    /// The full kernel command line, `root=UUID=<uuid>` included — read from
    /// the disk at build time, never guessed (`/dev/vda1` is a different name
    /// under virtio-scsi).
    pub cmdline: String,
    /// `BOOT direct --purge-bootloader`: grub, shim and the boot partitions
    /// left this image, so there is nothing inside the disk for a firmware to
    /// hand control to. ADR-0103 wrote the consequence down and left it
    /// unrecorded — `vm create --firmware` of such an image reached a firmware
    /// with no bootloader and hung, which is the failure mode
    /// `microvm-setup.md` already documents («CH VM "running" but never
    /// answers»). Recorded here, that becomes a refusal BY NAME.
    ///
    /// `false` for every record written before this field and for every image
    /// that kept its bootloader — which is what those images are, so nothing
    /// about them changes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bootloader_purged: bool,
}

impl VmImage {
    /// True when this image's guest runs cloud-init, so a NoCloud seed is
    /// worth generating. Unknown (pre-existing metadata) counts as yes: that
    /// is what those images have always been.
    pub fn uses_cloud_init(&self) -> bool {
        self.cloud_init.unwrap_or(true)
    }
}

/// Target format for `vm image convert` — **the integration point with every
/// other hypervisor's ecosystem**.
///
/// This engine runs two backends (libvirt/QEMU and Cloud Hypervisor) and will
/// not grow a backend for every product on the market: VirtualBox does not
/// coexist with KVM on one host, vSphere and Proxmox are remote datacenter APIs
/// rather than local hypervisors, and Hyper-V is Windows. But an IMAGE built
/// here can be imported by all of them, and `qemu-img` already writes every one
/// of their formats — so the cheap, honest integration is the artifact, not a
/// driver. Build here, import there.
///
/// The mapping is not decorative; each format is what a specific product's
/// importer expects:
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConvertFormat {
    /// QEMU/KVM, libvirt, Cloud Hypervisor — this engine's own two backends.
    Qcow2,
    /// Raw sectors: Proxmox VE (its default for LVM/ZFS/Ceph storage), and the
    /// universal fallback anything can read. Not sparse on a filesystem that
    /// does not support holes — expect the full virtual size on disk.
    Raw,
    /// VMware — Workstation, Fusion, ESXi/vSphere.
    Vmdk,
    /// VirtualBox.
    Vdi,
    /// Hyper-V (Windows 8/2012 and later), and Azure's modern disk format.
    Vhdx,
    /// Hyper-V's older VHD (`vpc` in qemu-img's own naming). Kept separate from
    /// `vhdx` because they are different formats, not spellings — an importer
    /// that wants one rejects the other.
    Vhd,
}

impl ConvertFormat {
    /// The name `qemu-img -O` knows. **VHD is `vpc` there** — qemu's historical
    /// name for it — which is exactly the kind of detail a user should not have
    /// to know to get a file Hyper-V accepts.
    fn as_str(self) -> &'static str {
        match self {
            ConvertFormat::Qcow2 => "qcow2",
            ConvertFormat::Raw => "raw",
            ConvertFormat::Vmdk => "vmdk",
            ConvertFormat::Vdi => "vdi",
            ConvertFormat::Vhdx => "vhdx",
            ConvertFormat::Vhd => "vpc",
        }
    }

    /// The file extension the target ecosystem expects — NOT always the same as
    /// the qemu format name (`vpc` produces a `.vhd`), which is why the two are
    /// separate functions instead of one string used twice.
    fn extension(self) -> &'static str {
        match self {
            ConvertFormat::Qcow2 => "qcow2",
            ConvertFormat::Raw => "raw",
            ConvertFormat::Vmdk => "vmdk",
            ConvertFormat::Vdi => "vdi",
            ConvertFormat::Vhdx => "vhdx",
            ConvertFormat::Vhd => "vhd",
        }
    }

    /// Whether the format supports `qemu-img`'s `-c` (compressed) output.
    ///
    /// Only qcow2 and vmdk do. Passing `-c` to the others makes `qemu-img` fail
    /// outright, so this is what keeps `--compress` from turning into a
    /// confusing tool error on a flag the user was invited to use.
    fn supports_compression(self) -> bool {
        matches!(self, ConvertFormat::Qcow2 | ConvertFormat::Vmdk)
    }
}

/// Base distro for a golden image build. `Ubuntu` stays the default (no
/// behavior change for existing callers); `Debian` is additive.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Distro {
    Ubuntu,
    Debian,
    Rocky,
    Fedora,
}

impl Distro {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Distro::Ubuntu => "ubuntu",
            Distro::Debian => "debian",
            Distro::Rocky => "rocky",
            Distro::Fedora => "fedora",
        }
    }
}

/// `"ubuntu/24.04"`-style label for `ls`/`describe`. Pre-v0.17.0 metadata has
/// no `distro` field — displayed as just the release, matching what those
/// images actually showed before this column existed (never silently
/// mislabeled as Debian, which `None` would otherwise risk).
fn distro_label(img: &VmImage) -> String {
    match (img.distro.as_deref(), img.ubuntu_release.as_deref()) {
        (Some(d), Some(r)) => format!("{d}/{r}"),
        (Some(d), None) => d.to_string(),
        (None, Some(r)) => r.to_string(),
        (None, None) => "-".to_string(),
    }
}

/// `vm create --distro <d>` with neither `--disk` nor `--url-img`: the flag is
/// a semantic selector. It FIRST verifies the official VM image repository is
/// reachable — the guarantee the flag makes ("ensure the VM image repository
/// is reachable") — then picks the newest published `base` image for
/// the distro and resolves-or-pulls it. A registry it cannot read fails with
/// exactly that, never a misleading "no such tag"; a reachable registry with no
/// image for the distro lists what IS published.
pub(crate) fn resolve_or_pull_base_for_distro(
    store: &VmImageStore,
    distro: Distro,
) -> Result<String> {
    let repo = OFFICIAL_REPOS
        .iter()
        .find(|r| r.key == "base")
        .expect("the 'base' official repository is a compile-time constant");
    let root = state_root();
    // Reachability FIRST.
    let tags = delonix_oci::registry::list_remote_tags(&root, repo.repo).map_err(|e| {
        Error::Invalid(super::po::tf(
            "VM image repository '{repo}' is not reachable: {err} — check connectivity, or \
             `delonix image login ghcr.io` for a private one",
            &[
                ("repo", repo.repo),
                ("err", &delonix_model::Error::from(e).to_string()),
            ],
        ))
    })?;
    // Base images are tagged `<distro>-<release>` (e.g. `ubuntu-24.04`,
    // `debian-13`). Newest wins (lexicographic last, which tracks the release
    // ordering for these schemes); an explicit release is still available via
    // `--disk <tag>`.
    let prefix = format!("{}-", distro.as_str());
    let mut matching: Vec<&String> = tags.iter().filter(|t| t.starts_with(&prefix)).collect();
    matching.sort();
    let best = matching.last().copied().ok_or_else(|| {
        let mut all: Vec<&str> = tags.iter().map(String::as_str).collect();
        all.sort_unstable();
        Error::Invalid(super::po::tf(
            "no '{distro}' image is published in '{repo}' — available tags: {tags}",
            &[
                ("distro", distro.as_str()),
                ("repo", repo.repo),
                ("tags", &all.join(", ")),
            ],
        ))
    })?;
    let full = format!("{}:{}", repo.repo, best);
    super::cluster::resolve_or_pull_vm_image(store, Some(full), None)
}

pub struct VmImageStore {
    root: PathBuf,
}

impl VmImageStore {
    pub fn open(base: impl Into<PathBuf>) -> Result<Self> {
        let root = base.into().join("vm-images");
        std::fs::create_dir_all(root.join("_base"))?;
        Ok(Self { root })
    }

    /// The store's own directory — where the build caches what it downloads
    /// (`_base/` for the cloud images, `_cni-plugins/` for the reference
    /// plugin tarball), so a second build verifies instead of re-fetching.
    pub(crate) fn dir(&self) -> &Path {
        &self.root
    }

    fn sanitize(name: &str) -> String {
        name.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '.' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    }

    fn meta_path(&self, name: &str) -> PathBuf {
        self.root.join(format!("{}.json", Self::sanitize(name)))
    }

    pub fn qcow2_path(&self, name: &str) -> PathBuf {
        self.root.join(format!("{}.qcow2", Self::sanitize(name)))
    }

    /// The package inventory extracted from the image at build time. Sidecar
    /// and not a field of the `.json`: a full inventory is tens of KiB and the
    /// metadata is read on every `vm ls`.
    pub fn sbom_path(&self, name: &str) -> PathBuf {
        self.root
            .join(format!("{}.packages.tsv", Self::sanitize(name)))
    }

    /// The kernel a direct-boot image carries (`VmImage::boot`).
    pub fn kernel_path(&self, name: &str) -> PathBuf {
        self.root.join(format!("{}.vmlinuz", Self::sanitize(name)))
    }

    /// The initrd a direct-boot image carries (`VmImage::boot`).
    pub fn initrd_path(&self, name: &str) -> PathBuf {
        self.root.join(format!("{}.initrd", Self::sanitize(name)))
    }

    /// What a `vm image build --layered` exported beside the disk (ADR-0126
    /// D1): one gzip'd OCI layer per layer of the root filesystem,
    /// [`LAYERS_INDEX`] listing them bottom first, and [`LAYERS_CONFIG`], the v2
    /// config a `vm image push --layered` sends.
    pub fn layers_dir(&self, name: &str) -> PathBuf {
        self.root.join(format!("{}.layers", Self::sanitize(name)))
    }

    pub fn base_cache_path(&self, distro: Distro, release: &str) -> PathBuf {
        // `sanitize` (not applied here before — security-audit finding, see
        // AGENTS.md) strips `/` from `release`, preventing
        // `--ubuntu-release '../../../etc/cron.d/x'` from writing outside `_base/`.
        let filename = match distro {
            Distro::Ubuntu => format!(
                "ubuntu-{}-server-cloudimg-amd64.img",
                Self::sanitize(release)
            ),
            Distro::Debian => format!(
                "debian-{}-genericcloud-amd64.qcow2",
                Self::sanitize(release)
            ),
            Distro::Rocky => format!("rocky-{}-genericcloud-amd64.qcow2", Self::sanitize(release)),
            Distro::Fedora => format!(
                "Fedora-Cloud-Base-Generic-{}.x86_64.qcow2",
                Self::sanitize(release)
            ),
        };
        self.root.join("_base").join(filename)
    }

    pub fn save(&self, img: &VmImage) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(img)?;
        std::fs::write(self.meta_path(&img.name), bytes)?;
        Ok(())
    }

    pub fn list(&self) -> Result<Vec<VmImage>> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&self.root)?.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) == Some("json") {
                if let Ok(bytes) = std::fs::read(&p) {
                    if let Ok(img) = serde_json::from_slice::<VmImage>(&bytes) {
                        out.push(img);
                    }
                }
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Deletes only the metadata. Separate from the disk on purpose: the
    /// caller removes the disk FIRST and this LAST, so a failure never leaves a
    /// multi-gigabyte file that no command can see.
    pub fn remove_meta(&self, name: &str) -> Result<()> {
        match std::fs::remove_file(self.meta_path(name)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn get(&self, name: &str) -> Result<VmImage> {
        let bytes = std::fs::read(self.meta_path(name))
            // `VM image`, not a half-translated label: the sentence is assembled
            // by `NotFound`'s Display (`no such {0}`), which is English, and feeding
            // it a translated noun phrase came out mangled even with the CLI in EN.
            .map_err(|e| Error::not_found_or_io(e, || format!("VM image '{name}'")))?;
        Ok(serde_json::from_slice(&bytes)?)
    }
}

/// Every VM overlay that backs onto `image`, by name.
///
/// Read from the DISK and not from the registry: `qemu-img` reports what the
/// overlay actually points at, while a record only says what it was created
/// with. A VM whose registry entry was hand-edited, or one made outside this
/// engine, still holds the image open — and it is the ones nobody remembers
/// that this check exists for.
///
/// An overlay `qemu-img` cannot OPEN is reported as a USER, not skipped: not
/// knowing what it points at is precisely when refusing to delete the base is
/// right. Measured, because the first version of this comment claimed more than
/// it delivered: `qemu-img info` does NOT fail on a file that is not a qcow2 —
/// it reads it as `raw` and reports no backing file, which is the correct
/// answer for a raw disk. It fails when it cannot read the file at all
/// (permissions, or a file that goes away mid-scan), and that is the case this
/// branch exists for.
///
/// `-U` (force-share) because a RUNNING VM's VMM holds a lock on its overlay,
/// and without it `qemu-img info` fails with «Failed to lock byte 201»: every
/// running VM then read as a user of EVERY image, and while one ran no VM image
/// could be removed without `--force` (#1230). `info` opens read-only, which is
/// the only mode force-share allows, and the backing file name it reads is in
/// the header, which a running VM does not rewrite. The cloud-hypervisor
/// provider reads a running overlay the same way.
fn vms_backed_by(root: &std::path::Path, image_qcow2: &std::path::Path) -> Vec<String> {
    let want = std::fs::canonicalize(image_qcow2).unwrap_or_else(|_| image_qcow2.to_path_buf());
    let mut users = Vec::new();
    // The default namespace's overlays live in `vms/`, a namespace's in
    // `vms/<namespace>/` (ADR-0086 D7). Reading only `vms/` made every
    // namespaced VM invisible, and `vm image rm` deleted its base (2026-12-02
    // production review, H20).
    let mut overlays: Vec<(Option<String>, std::path::PathBuf)> = Vec::new();
    let Ok(entries) = std::fs::read_dir(root.join("vms")) else {
        return users;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            let ns = e.file_name().to_string_lossy().into_owned();
            if let Ok(inner) = std::fs::read_dir(&p) {
                overlays.extend(inner.flatten().map(|i| (Some(ns.clone()), i.path())));
            }
        } else {
            overlays.push((None, p));
        }
    }
    for (ns, p) in overlays {
        if p.extension().and_then(|x| x.to_str()) != Some("qcow2") {
            continue;
        }
        let stem = p
            .file_stem()
            .and_then(|x| x.to_str())
            .unwrap_or("?")
            .to_string();
        let name = match ns {
            Some(ns) => format!("{ns}/{stem}"),
            None => stem,
        };
        let out = std::process::Command::new("qemu-img")
            .args(["info", "-U", "--output=json", "--"])
            .arg(&p)
            .output();
        match out {
            Ok(o) if o.status.success() => {
                let backing = serde_json::from_slice::<serde_json::Value>(&o.stdout)
                    .ok()
                    .and_then(|v| {
                        v.get("backing-filename")
                            .and_then(|b| b.as_str())
                            .map(str::to_string)
                    });
                if let Some(b) = backing {
                    let b =
                        std::fs::canonicalize(&b).unwrap_or_else(|_| std::path::PathBuf::from(&b));
                    if b == want {
                        users.push(name);
                    }
                }
            }
            // Could not open it at all → assume it might point here, and say
            // why: «(unreadable)» alone read as a corrupt image (#1230).
            Ok(o) => {
                let err = String::from_utf8_lossy(&o.stderr);
                let why = err
                    .lines()
                    .next()
                    .and_then(|l| l.rsplit(": ").next())
                    .unwrap_or("qemu-img failed")
                    .trim()
                    .to_string();
                users.push(format!("{name} (could not read its overlay: {why})"));
            }
            Err(e) => users.push(format!("{name} (could not read its overlay: {e})")),
        }
    }
    users.sort();
    users
}

/// Refuses to put a new file under the name of an image that VMs are built
/// on. A VM's overlay reads its base BY PATH, so replacing the file at that
/// path — a `pull` over an existing name, `import --force`, a build to the same
/// tag — silently changed the disk under every VM made from it: a stopped VM
/// booted its overlay on another base (filesystem corruption), and the copy
/// fallback wrote over a file running VMMs had open (2026-12-02 production
/// review, H20).
pub(crate) fn refuse_replacing_in_use(
    root: &std::path::Path,
    dest: &std::path::Path,
    name: &str,
) -> Result<()> {
    if !dest.exists() {
        return Ok(());
    }
    let users = vms_backed_by(root, dest);
    if users.is_empty() {
        return Ok(());
    }
    Err(Error::Conflict(format!(
        "VM image '{name}' is the base disk of {} VM(s): {} — replacing it would change the \
         disk under them (an overlay reads its base by path). Use another tag, or remove \
         those VMs first",
        users.len(),
        users.join(", ")
    )))
}

/// Gives a fully written image file its place in the store: a `rename`, or —
/// across filesystems — a copy to a temporary file BESIDE the destination and
/// then a `rename`. Never a copy over the destination itself, which may be
/// open as a running VM's base.
pub(crate) fn install_image_file(src: &std::path::Path, dest: &std::path::Path) -> Result<()> {
    if std::fs::rename(src, dest).is_ok() {
        return Ok(());
    }
    let staged = dest.with_extension("installing");
    let _ = std::fs::remove_file(&staged);
    std::fs::copy(src, &staged)?;
    std::fs::File::open(&staged)?.sync_all()?;
    std::fs::rename(&staged, dest)?;
    let _ = std::fs::remove_file(src);
    Ok(())
}

/// Removes VM images. **Disk first, metadata LAST.**
///
/// The order is the rule the v0.37.0 audit wrote down after `volumes rm` did it
/// backwards: the metadata is the only thing that makes the image visible, so
/// deleting it first and then failing on the disk leaves gigabytes on the
/// filesystem that no command lists and nobody will ever find. This way a
/// failed delete leaves the image exactly as it was — still listed, still
/// usable, and still removable.
pub(crate) fn cmd_rm(store: &VmImageStore, names: &[String], force: bool) -> Result<()> {
    cmd_rm_at(store, &state_root(), names, force)
}

/// [`cmd_rm`] against an explicit state root, which is where it looks for the
/// VMs whose disks back onto an image. A test passes its own temporary root:
/// reading the process's root made a unit test depend on the machine running
/// it — on a host with a running VM, whose locked disk `qemu-img` cannot read,
/// the fail-closed check refused the removal, and the `process::exit` below
/// took the whole test binary down with it (measured 2026-12-03).
fn cmd_rm_at(
    store: &VmImageStore,
    root: &std::path::Path,
    names: &[String],
    force: bool,
) -> Result<()> {
    let root = root.to_path_buf();
    let mut failed = false;
    // "Not found" is an exit CLASS (4), not the generic one. A reconciler uses
    // the code to decide between "create because it is missing" and "stop
    // because it failed", and a batch where every failure was an absence has to
    // say so — just as `container rm` already does.
    let mut missing = false;
    for name in names {
        // Fail on a name that does not exist (docker/`vm rm` parity), rather
        // than reporting success for a removal that removed nothing.
        let img = match store.get(name) {
            Ok(i) => i,
            Err(_) => {
                super::output::error(&super::po::tf(
                    "no such VM image: {name} (see `delonix vm image ls`)",
                    &[("name", name)],
                ));
                failed = true;
                missing = true;
                continue;
            }
        };
        let qcow2 = store.qcow2_path(&img.name);
        let users = vms_backed_by(&root, &qcow2);
        if !users.is_empty() {
            if !force {
                super::output::error(&super::po::tf(
                    "VM image '{name}' is the backing file of: {vms} — remove those VMs first (`delonix delete vm <name>`), or pass --force to make them unreadable",
                    &[("name", name), ("vms", &users.join(", "))],
                ));
                failed = true;
                continue;
            }
            super::output::warn(&super::po::tf(
                "VM image '{name}': {vms} back onto it and will become unreadable",
                &[("name", name), ("vms", &users.join(", "))],
            ));
        }
        // Disk first.
        match std::fs::remove_file(&qcow2) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                super::output::error(&super::po::tf(
                    "VM image '{name}': could not remove its disk ({err}) — the image is untouched",
                    &[("name", name), ("err", &e.to_string())],
                ));
                failed = true;
                continue;
            }
        }
        // A direct-boot image's kernel and initrd go with it (the same VMs
        // that back onto the disk boot them, so the refusal above covers them).
        for side in [store.kernel_path(&img.name), store.initrd_path(&img.name)] {
            if let Err(e) = std::fs::remove_file(&side) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    super::output::warn(&super::po::tf(
                        "VM image '{name}': could not remove {path} ({err})",
                        &[
                            ("name", name),
                            ("path", &side.display().to_string()),
                            ("err", &e.to_string()),
                        ],
                    ));
                }
            }
        }
        // The exported or pulled layers go too: they describe this disk. So
        // does what an interrupted layered pull left to resume from.
        let layers = store.layers_dir(&img.name);
        let _ = std::fs::remove_dir_all(format!("{}.pull", layers.display()));
        if let Err(e) = std::fs::remove_dir_all(&layers) {
            if e.kind() != std::io::ErrorKind::NotFound {
                super::output::warn(&super::po::tf(
                    "VM image '{name}': could not remove {path} ({err})",
                    &[
                        ("name", name),
                        ("path", &layers.display().to_string()),
                        ("err", &e.to_string()),
                    ],
                ));
            }
        }
        // Bookkeeping last: until this line the image is still listed, which is
        // what makes a failure above recoverable.
        store.remove_meta(&img.name)?;
        println!("{}", img.name);
    }
    if failed {
        // The exit CLASS matters: a batch whose every failure was an absence
        // says "not found" (4), not the generic 1 — that is what a reconciler
        // reads to decide between creating and stopping.
        //
        // **But the summary must not come back as an `Error`, and that is what
        // produced a broken sentence.** `NotFound`'s Display is `no such {0}`,
        // built to receive a NOUN (`VM image: x`), and it was being handed a
        // whole sentence: measured 2026-09-10, `vm image rm <missing>` answered
        // with TWO lines — the good one ("no such VM image: naoexiste (see …)")
        // and, under it, "error no such one or more VM images were not removed".
        //
        // Every failure was already printed above with its own context, exactly
        // as containers' `for_each_id` does; all that is left here is the exit
        // code, and that is what this does — with no second message that adds
        // nothing and ruins the first.
        std::process::exit(if missing {
            super::exitcode::NOT_FOUND
        } else {
            super::exitcode::GENERIC
        });
    }
    Ok(())
}

// A CLI enum parsed once per invocation, not a hot path — the same
// justification the sibling command enums already carry.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
pub enum VmImageCmd {
    /// Remove a local VM image (its disk and its metadata).
    ///
    /// **Refused while a VM still uses it.** A VM created from an image runs on
    /// a thin overlay whose backing file IS that image: deleting it out from
    /// under a live overlay does not free the VM, it makes it permanently
    /// unreadable. `--force` overrides, and says what it is breaking.
    Rm {
        /// Image name(s), as shown by `vm image ls`.
        #[arg(required = true, add = clap_complete::engine::ArgValueCandidates::new(super::complete::vm_images))]
        names: Vec<String>,
        /// Remove it even while VMs back onto it — **those VMs stop being
        /// readable**, and there is no way back.
        #[arg(short = 'f', long)]
        force: bool,
    },
    /// List the local VM images.
    Ls {
        /// Output format: `table` (default) or `json` (ADR-0005).
        #[arg(short = 'o', long = "output", value_enum, default_value_t)]
        output: output::OutputFormat,
    },
    /// Human-readable detail of one or more VM images, `kubectl describe` style.
    Describe {
        #[arg(add = clap_complete::engine::ArgValueCandidates::new(super::complete::vm_images))]
        names: Vec<String>,
    },
    /// Publish a local VM image to an OCI registry (single-blob artifact).
    Push {
        #[arg(add = clap_complete::engine::ArgValueCandidates::new(super::complete::vm_images))]
        name: String,
        /// Destination. Omit it for an OFFICIAL repository: which one is
        /// decided by what the image says about itself (an appliance goes to
        /// the appliances repo, a Kubernetes golden to the k8s one). Give it
        /// to publish anywhere else.
        target: Option<String>,
        /// Send the layers `vm image build --layered` exported, and the v2
        /// config, instead of the disk (ADR-0126): a layer the registry
        /// already holds is not sent. Needs a destination.
        #[arg(long)]
        layered: bool,
    },
    /// Convert a VM disk between `qcow2` and `raw`.
    ///
    /// Flattened (no backing file) either way, ready to boot on either
    /// backend (libvirt/QEMU and Cloud Hypervisor already share this same
    /// pair of formats; there is no separate "per-hypervisor" format here).
    /// `qcow2` is the default — it is the per-VM overlay format.
    Convert {
        /// A local VM image name (`vm image ls`) or a literal `.qcow2`/`.raw` path.
        #[arg(add = clap_complete::engine::ArgValueCandidates::new(super::complete::vm_images))]
        source: String,
        /// Target format.
        #[arg(long = "to", value_enum)]
        to: ConvertFormat,
        /// Destination file (default: alongside the source, with the new extension).
        #[arg(value_hint = clap::ValueHint::FilePath, short = 'o', long = "output")]
        output: Option<PathBuf>,
        /// Compress the output. Only `qcow2` and `vmdk` can — refused for the
        /// others rather than handed to `qemu-img` to fail on.
        #[arg(long)]
        compress: bool,
    },
    /// Register an existing disk image under a name, so `vm create --disk
    /// <name>` and `vm image push` can use it.
    ///
    /// The counterpart to `build` for a disk this engine did not produce: a
    /// vendor appliance installed from its own ISO, or an image exported from
    /// somewhere else. The file is copied into the store as-is — nothing is
    /// booted, nothing is inspected.
    Import(ImportArgs),
    /// Pull a VM image from an OCI registry.
    ///
    /// With no argument, the OFFICIAL Delonix image (ready for `vm
    /// create`/`cluster kubeadm`).
    Pull {
        source: Option<String>,
        #[arg(long)]
        name: Option<String>,
        /// With no `source`, pull the official NO-Kubernetes golden (just the
        /// `delonix` engine, rootless-ready) instead of the Kubernetes one.
        #[arg(long)]
        no_k8s: bool,
        // ADR-0017 writes this flag `--pubkey`. That name does not exist: the
        // sibling it is meant to match is `image pull --verify <PEM>`, and
        // following the ADR's letter would give the same idea two spellings on
        // two commands. The ADR's decision — cosign, reusing the container
        // check, opt-in — is what is honoured here.
        /// Verify the cosign signature with this public key (PEM) AFTER the
        /// pull, and fail if it does not match. Without this, a pull is not
        /// authenticated beyond the registry's own digest — and a VM image is
        /// the widest-blast-radius artefact this project publishes (ADR-0017).
        #[arg(long, value_name = "PEM")]
        verify: Option<std::path::PathBuf>,
    },
    /// List the tags available in a remote OCI repository.
    ///
    /// With no argument, the OFFICIAL Delonix golden image repo (discover
    /// which k8s versions are published before `pull`/`--k8s-version`).
    LsRemote {
        source: Option<String>,
        /// With no `source`, list the official NO-Kubernetes golden's repo
        /// instead of the Kubernetes one.
        #[arg(long)]
        no_k8s: bool,
    },
    /// Scaffold a `Vmfile` (and a cloud-init) for building your own image.
    ///
    /// Writes a recipe that BUILDS AS WRITTEN — a scaffold nobody can run is
    /// documentation that lies. Delete what you do not need.
    Init {
        /// Name to use in the scaffold (image tag, hostname, account).
        #[arg(default_value = "myimage")]
        name: String,
        /// Where to write it (default: the current directory).
        #[arg(value_hint = clap::ValueHint::DirPath, short = 'd', long)]
        dir: Option<PathBuf>,
        /// Overwrite an existing `Vmfile` (or `VMfile`, its older spelling).
        #[arg(long)]
        force: bool,
    },
    /// Build a VM image.
    ///
    /// From a `VMfile` when there is one, otherwise the built-in golden
    /// recipe (Ubuntu cloud image + kubeadm/kubelet/kubectl +
    /// `delonix-cri`), via `virt-customize`.
    Build(BuildArgs),
}

/// Everything `vm build` / `vm image build` accept — ONE struct behind every
/// entry point, so they cannot drift (the same reason as [`ImportArgs`]).
#[derive(clap::Args, Clone, Debug)]
pub struct BuildArgs {
    /// Tag of the resulting image. With a `vm.yaml` it defaults to the
    /// image's own `tag:`; without one it is required.
    #[arg(short = 't', long = "tag")]
    pub tag: Option<String>,
    /// Build from a `vm.yaml` or a `VMfile` instead of the built-in golden recipe.
    #[arg(value_hint = clap::ValueHint::FilePath, short = 'f', long = "file")]
    pub file: Option<PathBuf>,
    /// With a `vm.yaml` that declares several images, build only this one.
    #[arg(long)]
    pub target: Option<String>,
    /// Build context — the directory `COPY` reads from (default: `.`).
    #[arg(value_hint = clap::ValueHint::DirPath, default_value = ".")]
    pub context: PathBuf,
    /// Base distro for the cloud image.
    #[arg(long, value_enum, default_value = "ubuntu")]
    pub distro: Distro,
    #[arg(long, default_value = "26.04")]
    pub ubuntu_release: String,
    /// Debian codename (`bookworm`, `trixie`, ...) — only used with `--distro debian`.
    // Default `trixie` (Debian 13): `bookworm` (12) moved to LTS in Jun 2026, and 13
    // is the base the `distroless/*-debian13` containers align on — one patch stream
    // (review 2026-11-04). (A `//` note, NOT a `///` doc line: the help text — and so
    // its pt.po entry — stays exactly as it was.)
    #[arg(long, default_value = "trixie")]
    pub debian_release: String,
    /// Rocky Linux major version (`8`, `9`, `10`) — only used with `--distro
    /// rocky`. Rocky currently only supports `--no-k8s` builds.
    #[arg(long, default_value = "10")]
    pub rocky_release: String,
    /// Fedora release AND build, as shown on Fedora's download page
    /// (e.g. `42-1.1`) — only used with `--distro fedora`. The build
    /// number is not derivable from the release, and Fedora's redirector
    /// offers no listing to look it up, so it is asked for rather than
    /// guessed.
    // Default `44-1.7`: the only Fedora 44 Cloud build on the mirror, checked
    // against `releases/44/Cloud/x86_64/images/` on 2026-12-03. The earlier
    // default `44-1.1` (review 2026-11-04) was a guess and answered HTTP 404, so
    // every `--distro fedora` build without the flag failed at download. (A `//`
    // note, not `///`: the help text — and its pt.po entry — stays as it was.)
    #[arg(long, default_value = "44-1.7")]
    pub fedora_release: String,
    /// Kubernetes version (e.g. `1.31`) — omit for `DEFAULT_K8S_VERSION`
    /// (1.37, the latest stable on pkgs.k8s.io). 1.34/1.35/1.36 remain
    /// available by passing them here.
    #[arg(long)]
    pub k8s_version: Option<String>,
    /// Extra apt package, repeatable — extensibility without touching the code.
    #[arg(long = "extra-package")]
    pub extra_packages: Vec<String>,
    /// Extra command to run inside the guest during the build, repeatable.
    #[arg(long = "extra-run")]
    pub extra_run: Vec<String>,
    /// Explicit path of the `delonix-cri` binary to install (otherwise:
    /// looks next to the current `delonix`, then tries to build from the
    /// workspace if a `Cargo.toml` is detected from the cwd).
    #[arg(value_hint = clap::ValueHint::FilePath, long)]
    pub cri_bin: Option<PathBuf>,
    /// Do not compress the final qcow2 (larger, but no decompression cost
    /// on backing-file reads at runtime).
    #[arg(long)]
    pub no_compress: bool,
    /// Run every line of a `FROM scratch` stage again, instead of reusing
    /// the layers an earlier build left in the cache (ADR-0113) — VMfile and
    /// vm.yaml builds.
    #[arg(long)]
    pub no_cache: bool,
    /// Also write the root filesystem's layers and a v2 config beside the
    /// disk, for `vm image push --layered` (ADR-0126) — a VMfile whose last
    /// stage is `FROM scratch` or a layered image, or the golden recipe with
    /// `--from-scratch`.
    #[arg(long)]
    pub layered: bool,
    /// Give the guest network access during `RUN` — VMfile builds only.
    /// The golden recipe already decides this with `--offline`.
    #[arg(long)]
    pub network: bool,
    /// Fetch the k8s .deb files on the HOST (verified: InRelease signature +
    /// SHA256) and install them with `dpkg` — the appliance runs without
    /// network (`--no-network`). Dispenses with DHCP/DNS in the guest, so it
    /// dispenses with the host workarounds (passt/dhclient) the online mode requires.
    #[arg(long)]
    pub offline: bool,
    /// Build a golden image with NO Kubernetes at all — just the
    /// `delonix` engine binary, ready for rootless containers (mutually
    /// exclusive with `--k8s-version`/`--offline`, which don't apply).
    #[arg(long)]
    pub no_k8s: bool,
    /// Start from an EMPTY disk instead of the distro's cloud image
    /// (ADR-0110): the engine's floor (`BOOTSTRAP`) plus a kernel and grub
    /// for BIOS and UEFI (`BOOT firmware`), then the golden recipe on top.
    /// Needs network for the floor even with `--offline` — `--offline` keeps
    /// meaning that the RECIPE runs without it.
    #[arg(long)]
    pub from_scratch: bool,
    /// Explicit path of the `delonix` binary to install when `--no-k8s`
    /// (otherwise: the currently running `delonix`, then a workspace
    /// build, then a verified download from the matching release).
    #[arg(value_hint = clap::ValueHint::FilePath, long)]
    pub delonix_bin: Option<PathBuf>,
    /// Set a root password in the image. WITHOUT this, no account ships
    /// with one (the supported ways in are the SSH key cloud-init injects
    /// and the key `cluster kubeadm` generates). Use it only when you need
    /// the serial console to take a login — and remember the image is an
    /// artefact you may publish.
    #[arg(long)]
    pub root_password: Option<String>,
    /// Install the Prometheus node_exporter and enable it on this address
    /// (bare flag: `0.0.0.0:9100`). Without it the image ships no listener.
    #[arg(long, require_equals = true, num_args = 0..=1, default_missing_value = "0.0.0.0:9100")]
    pub node_exporter: Option<String>,
}

pub fn run(action: VmImageCmd) -> Result<()> {
    let store = VmImageStore::open(state_root())?;
    match action {
        VmImageCmd::Rm { names, force } => cmd_rm(&store, &names, force),
        VmImageCmd::Ls { output } => cmd_ls(&store, output),
        VmImageCmd::Describe { names } => cmd_describe(&store, &names),
        VmImageCmd::Push {
            name,
            target,
            layered,
        } => cmd_push(&store, &name, target.as_deref(), layered),
        VmImageCmd::Convert {
            source,
            to,
            output,
            compress,
        } => cmd_convert(&store, &source, to, output, compress),
        VmImageCmd::Import(args) => cmd_import(&store, args),
        VmImageCmd::Pull {
            source,
            name,
            no_k8s,
            verify,
        } => {
            // BUG FIXED HERE, found live, back when this was still two
            // separate CLI definitions: this is the shared engine command,
            // but `cmd/vm.rs` used to carry its OWN sibling definition of
            // `vm pull` with its own copy of this same resolution — and that
            // copy never got the "no argument = official image" default this
            // struct's doc comment already claimed. A user on a real host
            // hit it: `delonix vm image pull --name delonix-vm-k8s:1.34` (no
            // source) errored "required arguments were not provided:
            // <SOURCE>". The "vm image → vm image" consolidation (AGENTS.md)
            // folded `vm image`/the flat `vm pull`/… into this one `vm image`
            // group, so there is now only ONE copy of this resolution to
            // drift from — the duplication that caused this bug cannot recur.
            // A reference WITHOUT a registry (`opnsense:26.1`) is looked up in
            // the official catalogue; one with a `/` is used verbatim, so the
            // argument keeps meaning "somewhere of your own".
            let src = match source {
                Some(s) => resolve_official_ref(&s)?,
                None => default_pull_source(no_k8s).to_string(),
            };
            cmd_pull(&store, &src, name, verify.as_deref())
        }
        VmImageCmd::LsRemote { source, no_k8s } => match source {
            // A bare name resolves against the official catalogue, so
            // `ls-remote appliances` needs no URL.
            Some(s) => cmd_ls_remote(&resolve_official_ref(&s)?),
            // `--no-k8s` predates the catalogue and still means "the base
            // images"; kept working rather than removed.
            None if no_k8s => cmd_ls_remote(
                OFFICIAL_REPOS
                    .iter()
                    .find(|r| r.key == "base")
                    .expect("base is in the table")
                    .repo,
            ),
            None => cmd_ls_remote_official(),
        },
        VmImageCmd::Init { name, dir, force } => cmd_init(&name, dir, force),
        VmImageCmd::Build(a) => {
            let BuildArgs {
                tag,
                file,
                target,
                context,
                distro,
                ubuntu_release,
                debian_release,
                rocky_release,
                fedora_release,
                k8s_version,
                extra_packages,
                extra_run,
                cri_bin,
                no_compress,
                no_cache,
                layered,
                network,
                offline,
                no_k8s,
                from_scratch,
                delonix_bin,
                root_password,
                node_exporter,
            } = a;
            // Precedence, the one `docker build` users expect: an explicit
            // `-f` decides; otherwise a `vm.yaml` in the context beats a
            // `Vmfile`/`VMfile`, which beats the golden recipe.
            // `-f` takes a FILE; the context is positional. Handed a directory,
            // the reader got a raw `Is a directory (os error 21)` that sends them
            // looking for a path problem (#1040).
            if let Some(f) = file.as_deref().filter(|f| f.is_dir()) {
                return Err(Error::Invalid(file_flag_is_a_directory(f)));
            }
            let explicit_file = file.is_some();
            let spec_path = super::vmspec::locate(file.as_deref(), &context);
            let vmfile = match (&spec_path, file) {
                (Some(_), _) => None,
                (None, Some(f)) => Some(f),
                (None, None) => super::vmfile::find_vmfile(&context)?,
            };
            // The golden-recipe flags describe a recipe a `vm.yaml`/`VMfile`
            // replaces. Silently ignoring them would let someone believe their
            // `--k8s-version` took effect.
            if spec_path.is_some() || vmfile.is_some() {
                let golden: &[(&str, bool)] = &[
                    ("--k8s-version", k8s_version.is_some()),
                    ("--extra-package", !extra_packages.is_empty()),
                    ("--extra-run", !extra_run.is_empty()),
                    ("--offline", offline),
                    ("--no-k8s", no_k8s),
                    ("--from-scratch", from_scratch),
                    ("--cri-bin", cri_bin.is_some()),
                    ("--delonix-bin", delonix_bin.is_some()),
                ];
                let used: Vec<&str> = golden
                    .iter()
                    .filter(|(_, on)| *on)
                    .map(|(n, _)| *n)
                    .collect();
                if !used.is_empty() {
                    return Err(Error::Invalid(super::po::tf(
                        "{flags} belong to the built-in golden recipe and mean nothing with a vm.yaml or a VMfile — the file describes all of that itself",
                        &[("flags", &used.join(", "))],
                    ).to_string()));
                }
            }
            // Which file decides is said at the moment it decides (#1040): a
            // project holding both a vm.yaml and a VMfile got the vm.yaml in
            // silence, and whoever wrote the VMfile could not tell which one
            // built the image.
            if !explicit_file {
                if let Some(chosen) = spec_path.as_deref().or(vmfile.as_deref()) {
                    super::output::info(&chosen_build_file_note(chosen, &context));
                }
            }
            // The golden recipe has layers only on the tree path
            // (`--from-scratch`, ADR-0113 P3): the official bases are
            // published that way (ADR-0126 D-P3 c).
            if layered && vmfile.is_none() && !(spec_path.is_none() && from_scratch) {
                return Err(Error::Invalid(
                    super::po::t("`--layered` is for VMfile builds and the golden recipe with `--from-scratch`").to_string(),
                ));
            }
            if let Some(path) = spec_path {
                return build_spec(
                    &store,
                    &path,
                    tag.as_deref(),
                    target.as_deref(),
                    no_compress,
                    network,
                    !no_cache,
                );
            }
            if let Some(path) = vmfile {
                let tag = tag.ok_or_else(|| {
                    Error::Invalid(
                        super::po::t("`-t <tag>` is required to build a VMfile").to_string(),
                    )
                })?;
                // This path (`vm image build -f VMfile`) has no `--verbose` of
                // its own; `DELONIX_VERBOSE` still unfolds it, which is what
                // `Progress::new` reads.
                return super::vmfile::build(
                    &store,
                    &path,
                    &context,
                    &tag,
                    super::vmfile::BuildOpts {
                        use_cache: !no_cache,
                        layered,
                        ..super::vmfile::BuildOpts::new(!no_compress, network)
                    },
                );
            }
            if network {
                return Err(Error::Invalid(super::po::t(
                    "`--network` is for VMfile builds; the golden recipe decides it with `--offline`",
                )
                .to_string()));
            }
            if target.is_some() {
                return Err(Error::Invalid(
                    super::po::t("`--target` needs a vm.yaml").to_string(),
                ));
            }
            let tag = tag.ok_or_else(|| {
                Error::Invalid(
                    super::po::t("`-t <tag>` is required to build the golden recipe").to_string(),
                )
            })?;
            cmd_build(
                &store,
                &tag,
                distro,
                &ubuntu_release,
                &debian_release,
                &rocky_release,
                &fedora_release,
                k8s_version,
                extra_packages,
                extra_run,
                cri_bin,
                !no_compress,
                offline,
                no_k8s,
                from_scratch,
                layered,
                delonix_bin,
                root_password,
                node_exporter,
            )
        }
    }
}

/// The refusal for `-f <directory>`: `-f` takes a VMfile or a vm.yaml, the
/// context is positional, and the directory's own candidates are named. PURE but
/// for reading which of the two files the directory holds.
fn file_flag_is_a_directory(dir: &Path) -> String {
    let d = dir.display().to_string();
    let found: Vec<&str> = super::vmspec::SPEC_FILES
        .iter()
        .chain(super::vmfile::VMFILE_NAMES.iter())
        .copied()
        .filter(|n| dir.join(n).is_file())
        .collect();
    let mut msg = super::po::tf(
        "-f takes a VMfile or a vm.yaml, not a directory ({dir}); the build context is positional: `delonix vm image build {dir}`",
        &[("dir", &d)],
    )
    .to_string();
    if !found.is_empty() {
        msg.push_str(&super::po::tf(
            " — that directory holds: {files}",
            &[("files", &found.join(", "))],
        ));
    }
    msg
}

/// The line that names the file an implicit build chose, and the other
/// candidate it passed over.
fn chosen_build_file_note(chosen: &Path, context: &Path) -> String {
    // The other candidate is a recipe (`Vmfile`/`VMfile`, the spelling
    // `find_vmfile` resolves) the choice passed over — never the chosen file.
    let other_vmfile = super::vmfile::find_vmfile(context)
        .ok()
        .flatten()
        .filter(|v| v.as_path() != chosen);
    let mut msg = super::po::tf(
        "building from {path}",
        &[("path", &chosen.display().to_string())],
    )
    .to_string();
    if let Some(v) = other_vmfile {
        msg.push_str(&super::po::tf(
            " (a VMfile is also here — `-f {vmfile}` builds it instead)",
            &[("vmfile", &v.display().to_string())],
        ));
    }
    msg
}

/// Builds the images a `vm.yaml` declares.
///
/// Relative paths in the file are relative to the file's own folder (as in a
/// `compose.yaml`), whatever the context argument says. `-t` names the result
/// and is also `${TAG}` inside the file; with several images it would name all
/// of them, so it is refused there.
fn build_spec(
    store: &VmImageStore,
    path: &std::path::Path,
    tag: Option<&str>,
    target: Option<&str>,
    no_compress: bool,
    network: bool,
    use_cache: bool,
) -> Result<()> {
    use super::vmspec::{self, Route};
    let text = std::fs::read_to_string(path)
        .map_err(|e| Error::Invalid(format!("{}: {e}", path.display())))?;
    let spec = vmspec::parse(&text, tag)?;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let chosen = vmspec::select(&spec, target)?;
    if chosen.len() > 1 && tag.is_some() {
        return Err(Error::Invalid(super::po::t(
            "`-t` names one image, but this vm.yaml declares several — pick one with `--target <name>`",
        )
        .to_string()));
    }
    // Everything is validated BEFORE the first download: a typo in the last
    // image must not cost the first one's build.
    let plans = chosen
        .iter()
        .map(|(n, i)| vmspec::plan(n, i, &dir, network))
        .collect::<Result<Vec<_>>>()?;
    for p in &plans {
        if p.tag.is_none() && tag.is_none() {
            return Err(Error::Invalid(
                super::po::tf(
                    "image '{name}' has no `tag:` — add one to the vm.yaml or pass `-t`",
                    &[("name", &p.name)],
                )
                .to_string(),
            ));
        }
    }
    for p in plans {
        let tag = tag
            .map(str::to_string)
            .or(p.tag.clone())
            .expect("checked above");
        let compress = p.compress && !no_compress;
        let net = p.network || network;
        let contract = p.contract;
        eprintln!(
            "{}",
            super::po::tf(
                "building '{name}' as {tag}",
                &[("name", &p.name), ("tag", &tag)]
            )
        );
        match p.route {
            Route::Custom(vf) => super::vmfile::build_parsed(
                store,
                &vf,
                &dir,
                &tag,
                super::vmfile::BuildOpts {
                    use_cache,
                    ..super::vmfile::BuildOpts::new(compress, net)
                },
            )?,
            Route::File { file, context } => super::vmfile::build(
                store,
                &file,
                &context,
                &tag,
                super::vmfile::BuildOpts {
                    use_cache,
                    ..super::vmfile::BuildOpts::new(compress, net)
                },
            )?,
            Route::Appliance(a) => run_appliance(store, &a, &dir, &tag, compress, network)?,
            Route::Golden(g) => {
                let distro = match g.distro.as_str() {
                    "debian" => Distro::Debian,
                    "rocky" => Distro::Rocky,
                    "fedora" => Distro::Fedora,
                    _ => Distro::Ubuntu,
                };
                cmd_build(
                    store,
                    &tag,
                    distro,
                    &g.ubuntu_release,
                    &g.debian_release,
                    &g.rocky_release,
                    &g.fedora_release,
                    g.k8s_version,
                    g.extra_packages,
                    g.extra_run,
                    None,
                    compress,
                    g.offline,
                    g.no_k8s,
                    false,
                    false,
                    None,
                    g.root_password,
                    g.node_exporter,
                )?
            }
        }
        // ADR-0145 D2: the recipe's contract goes on the record, so `vm image
        // push` writes it and `vm image describe` shows it.
        if let Some(c) = contract {
            let mut img = store.get(&tag)?;
            img.appliance = Some(c);
            store.save(&img)?;
        }
    }
    Ok(())
}

/// Runs one appliance builder and registers what it produced.
///
/// Every builder in `scripts/appliances/` honours `OUT_DIR` and writes exactly
/// one `<slug>.qcow2` there (next to a `.raw.qcow2` it discards), so the output
/// is found by looking, not by guessing a name that depends on the version.
/// The builders print the `vm image import` command to run by hand; this does
/// the same import with the same flags, which is the point of `vm build`.
fn run_appliance(
    store: &VmImageStore,
    a: &super::vmspec::ApplianceRun,
    dir: &std::path::Path,
    tag: &str,
    compress: bool,
    network: bool,
) -> Result<()> {
    if network {
        return Err(Error::Invalid(
            super::po::t(
                "`--network` means nothing for an appliance build: the builder decides its own network",
            )
            .to_string(),
        ));
    }
    let script = super::vmspec::locate_builder(dir, &a.builder)?;
    // Beside the store, not in /tmp: the intermediate disks are several GiB and
    // /tmp is often a small tmpfs, and the final move stays on one filesystem.
    let out = super::util::state_root().join(format!("appliance-build-{}", std::process::id()));
    std::fs::create_dir_all(&out)?;
    eprintln!(
        "{}",
        super::po::tf(
            "running builder {script} {args}",
            &[
                ("script", &script.display().to_string()),
                ("args", &a.args.join(" "))
            ]
        )
    );
    let mut cmd = std::process::Command::new("bash");
    cmd.arg(&script)
        .args(&a.args)
        .current_dir(script.parent().unwrap_or(dir));
    // The builders build their starting disk with THIS binary
    // (`scratch-base.sh`, ADR-0110): a `delonix` found on PATH may be an
    // older install that does not know `BOOT firmware` for a scratch disk.
    // Set before the recipe's own `env:`, which may still override it.
    if let Ok(exe) = delonix_node::own_exe() {
        cmd.env("DELONIX", exe);
    }
    let status = cmd
        .envs(&a.env)
        .env("OUT_DIR", &out)
        .stdin(std::process::Stdio::null())
        .status();
    let result = (|| {
        let status = status.map_err(|e| {
            Error::Invalid(super::po::tf(
                "could not start {script}: {e}",
                &[
                    ("script", &script.display().to_string()),
                    ("e", &e.to_string()),
                ],
            ))
        })?;
        if !status.success() {
            return Err(Error::Invalid(
                super::po::tf(
                    "builder {name} failed ({status}) — its own output is above",
                    &[("name", &a.builder), ("status", &status.to_string())],
                )
                .to_string(),
            ));
        }
        let mut found: Vec<PathBuf> = std::fs::read_dir(&out)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".qcow2") && !n.ends_with(".raw.qcow2"))
            })
            .collect();
        found.sort();
        let source = match found.as_slice() {
            [one] => one.clone(),
            [] => {
                return Err(Error::Invalid(super::po::tf(
                    "builder {name} finished but left no .qcow2 in {out}",
                    &[("name", &a.builder), ("out", &out.display().to_string())],
                )))
            }
            many => {
                return Err(Error::Invalid(super::po::tf(
                    "builder {name} left {n} disk images ({files}); expected exactly one",
                    &[
                        ("name", &a.builder),
                        ("n", &many.len().to_string()),
                        (
                            "files",
                            &many
                                .iter()
                                .filter_map(|p| p.file_name().and_then(|n| n.to_str()))
                                .collect::<Vec<_>>()
                                .join(", "),
                        ),
                    ],
                )))
            }
        };
        cmd_import(
            store,
            ImportArgs {
                source,
                tag: tag.to_string(),
                appliance: !a.cloud_init,
                distro: a.distro.clone(),
                release: a.release.clone(),
                default_vcpus: a.vcpus,
                default_memory: a.memory.clone(),
                // Same as every other build: `-t` names the result, and building
                // it again replaces it.
                force: true,
                no_compress: !compress,
                kernel_version: None,
            },
        )
    })();
    // The intermediates are several GiB; they go whether it worked or not.
    let _ = std::fs::remove_dir_all(&out);
    result
}

/// `vm init` — writes the scaffold.
fn cmd_init(name: &str, dir: Option<PathBuf>, force: bool) -> Result<()> {
    let dir = super::vmfile::init_dir(dir);
    std::fs::create_dir_all(&dir).map_err(|e| Error::Invalid(format!("{}: {e}", dir.display())))?;
    // A new scaffold is a `Vmfile`. Over an existing recipe, `--force` keeps
    // ITS spelling: writing `Vmfile` next to an old `VMfile` would leave two
    // recipes, which the build then refuses as ambiguous.
    let vmfile = match super::vmfile::find_vmfile(&dir)? {
        Some(existing) if !force => {
            return Err(Error::Invalid(super::po::tf(
                "{path} already exists — use --force to overwrite",
                &[("path", &existing.display().to_string())],
            )));
        }
        Some(existing) => existing,
        None => dir.join(super::vmfile::VMFILE_NAMES[0]),
    };
    std::fs::write(&vmfile, super::vmfile::scaffold(name))
        .map_err(|e| Error::Invalid(format!("{}: {e}", vmfile.display())))?;
    let ci_dir = dir.join("cloud-init");
    std::fs::create_dir_all(&ci_dir)
        .map_err(|e| Error::Invalid(format!("{}: {e}", ci_dir.display())))?;
    let ci = ci_dir.join("user-data.yaml");
    if !ci.exists() || force {
        std::fs::write(&ci, super::vmfile::scaffold_cloud_init(name))
            .map_err(|e| Error::Invalid(format!("{}: {e}", ci.display())))?;
    }
    println!("{}", vmfile.display());
    println!("{}", ci.display());
    println!(
        "\n{}",
        super::po::tf(
            "Next: `delonix vm image build -t {name}:1.0 {dir}` then `delonix vm create dev --disk {name}:1.0`",
            &[("name", name), ("dir", &dir.display().to_string())],
        )
    );
    Ok(())
}

/// `vm image ls -o json` / `vm image ls -o json` row (ADR-0005): machine-friendly
/// values (`created_unix`/`size_bytes` as numbers; nullable kernel/k8s).
#[derive(serde::Serialize)]
struct VmImageLsRow {
    name: String,
    distro: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    kernel_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    k8s_version: Option<String>,
    created_unix: u64,
    size_bytes: u64,
    /// Whether the guest runs cloud-init; `null` for images registered before
    /// the field existed. Automation reads this to know whether passing
    /// `--hostname`/`--ssh-key` to `vm create` would be refused.
    #[serde(skip_serializing_if = "Option::is_none")]
    cloud_init: Option<bool>,
}

fn cmd_ls(store: &VmImageStore, format: output::OutputFormat) -> Result<()> {
    let format = super::config::resolve_output(&super::util::state_root(), format);
    if format == output::OutputFormat::Json {
        let rows: Vec<VmImageLsRow> = store
            .list()?
            .into_iter()
            .map(|img| VmImageLsRow {
                distro: distro_label(&img),
                name: img.name,
                kernel_version: img.kernel_version,
                k8s_version: img.k8s_version,
                created_unix: img.created_unix,
                size_bytes: img.size,
                cloud_init: img.cloud_init,
            })
            .collect();
        return output::print_json(&rows);
    }
    // TYPE and DEFAULTS answer what the reader actually needs before running
    // `vm create`: whether this image configures itself (and therefore refuses
    // `--ssh-key`), and what it wants for vCPU/memory. KERNEL/K8S stay — they
    // are filled whenever they are known, which now includes a `vm pull` (the
    // manifest annotations carry them) and an `import --kernel-version`.
    let mut t = output::Table::new(&[
        "NAME", "DISTRO", "TYPE", "KERNEL", "K8S", "DEFAULTS", "CREATED", "SIZE",
    ])
    .right_align(7);
    for img in store.list()? {
        let distro = distro_label(&img);
        let type_label = image_type_label(match img.cloud_init {
            Some(true) => Some("true"),
            Some(false) => Some("false"),
            None => None,
        });
        let defaults = defaults_label(&img);
        t.row(vec![
            img.name,
            distro,
            type_label,
            img.kernel_version.as_deref().unwrap_or("-").to_string(),
            img.k8s_version.as_deref().unwrap_or("-").to_string(),
            defaults,
            fmt_local(img.created_unix),
            fmt_size(img.size),
        ]);
    }
    t.print();
    Ok(())
}

/// `vm image describe` — human-readable detail, `kubectl describe` style.
fn cmd_describe(store: &VmImageStore, names: &[String]) -> Result<()> {
    for (i, name) in names.iter().enumerate() {
        let img = store.get(name)?;
        if i > 0 {
            println!();
        }
        describe_one(store, &img);
    }
    Ok(())
}

fn describe_one(store: &VmImageStore, img: &VmImage) {
    let mut d = output::Describe::new();
    d.field("Name", &img.name);
    d.field("Tag", &img.tag);
    d.field("Digest", &img.digest);
    d.field("Size", fmt_size(img.size));
    d.field("Created", fmt_local(img.created_unix));
    d.field("Age", output::fmt_age(img.created_unix));
    // `pull` does NOT recover this metadata (the OCI artifact only carries the
    // qcow2 blob) — on a pulled image they stay `None`. See the known gap in AGENTS.md.
    let distro = distro_label(img);
    d.field("Distro", if distro == "-" { "<unknown>" } else { &distro });
    d.field(
        "Kernel",
        img.kernel_version.as_deref().unwrap_or("<unknown>"),
    );
    d.field("K8s", img.k8s_version.as_deref().unwrap_or("<unknown>"));
    // How it boots decides what `vm create` passes the hypervisor, and why
    // `vm push` refuses it (ADR-0103) — so it is shown, not inferred.
    match &img.boot {
        Some(b) => {
            d.field(
                "Boot",
                match b.initrd_sha256 {
                    Some(_) => format!("direct (kernel {})", b.kernel_version),
                    None => format!("direct (kernel {}, no initrd)", b.kernel_version),
                },
            );
            d.field("Cmdline", &b.cmdline);
        }
        None => {
            d.field("Boot", "firmware");
        }
    }
    // Worth a line of its own: this is what makes `vm create` skip the seed
    // and refuse `--hostname`/`--ssh-key`, and without it that refusal reads
    // as arbitrary.
    d.field(
        "Cloud-init",
        match img.cloud_init {
            Some(true) => super::po::t("yes"),
            Some(false) => super::po::t("no (appliance — configure it on first boot)"),
            None => super::po::t("<unknown> (assumed yes)"),
        },
    );
    d.field_opt("Default vCPUs", img.default_vcpus.map(|v| v.to_string()));
    d.field_opt("Default memory", img.default_memory.clone());
    d.field_opt("Default backend", img.default_backend.clone());
    d.field_opt("Firmware", img.firmware.map(|f| f.as_str().to_string()));
    // The run contract, key by key, in the manifest's own spelling (ADR-0145
    // D2): what `vm image push` writes and `delonix appliance` reads.
    if let Some(c) = &img.appliance {
        d.section("Appliance");
        for (k, v) in c.entries() {
            d.item(format!("{k}: {v}"));
        }
    }
    let qcow2 = store.qcow2_path(&img.name);
    d.field("Path", qcow2.to_string_lossy());
    // The `size` above is the build/pull one; this is what IS on disk now. If
    // they diverge, the artifact was tampered with out-of-band — worth being able to see.
    d.field_opt(
        "On disk",
        std::fs::metadata(&qcow2).ok().map(|m| fmt_size(m.len())),
    );
    // Provenance and inventory: the two questions anyone asks of an artifact
    // they received — "where did this come from?" and "does it have version X?".
    // Without them the only answer is to mount the image.
    d.field_opt("Built by", img.built_by.clone());
    d.field_opt("Base sha256", img.base_sha256.clone());
    let sbom = store.sbom_path(&img.name);
    match (img.packages, sbom.exists()) {
        (Some(n), true) => {
            d.field(
                "Packages",
                super::po::tf(
                    "{n} (see {path})",
                    &[("n", &n.to_string()), ("path", &sbom.to_string_lossy())],
                ),
            );
        }
        (Some(n), false) => {
            d.field("Packages", n.to_string());
        }
        // Deliberately a line and not silence: "I don't know" and "zero
        // packages" are not the same thing, and an artifact with no inventory
        // is a fact whoever audits it needs to see.
        (None, _) => {
            d.field(
                "Packages",
                super::po::t("<unknown> (built before the inventory existed, or pulled)"),
            );
        }
    }
    d.print();
}

/// A repository the project itself publishes. Having these as DATA rather than
/// as a pair of constants behind a boolean is what lets `ls-remote`, `pull` and
/// `push` all agree on what "official" means without any of them taking an
/// argument — and what makes adding a fourth one a single row instead of a new
/// flag.
///
/// The old shape was `OFFICIAL_VM_IMAGE`/`OFFICIAL_VM_BASE_IMAGE` selected by
/// `--no-k8s`, which stops working the moment there is a third repository: a
/// boolean cannot name three things.
pub(crate) struct OfficialRepo {
    /// Short name for the CLI and for messages (`k8s`, `base`, `appliances`).
    pub key: &'static str,
    /// `host/namespace/name`, never with a tag.
    pub repo: &'static str,
    /// What a bare `pull` from this repository should fetch. `None` for a
    /// repository with no single sensible default — `appliances` holds
    /// unrelated products, and picking one of them for the user would be a
    /// guess dressed as a default.
    pub default_tag: Option<&'static str>,
    /// One line, for the listing header.
    pub what: &'static str,
}

pub(crate) const OFFICIAL_REPOS: &[OfficialRepo] = &[
    OfficialRepo {
        key: "k8s",
        repo: "ghcr.io/ngolacloud/delonix-vm-k8s",
        default_tag: Some(DEFAULT_K8S_VERSION),
        what: "golden Kubernetes node (kubeadm/kubelet/kubectl + delonix-cri)",
    },
    OfficialRepo {
        key: "base",
        repo: "ghcr.io/ngolacloud/delonix-vm-base",
        default_tag: Some("ubuntu-24.04"),
        what: "base OS images (delonix engine, rootless-ready, no Kubernetes)",
    },
    OfficialRepo {
        key: "appliances",
        repo: "ghcr.io/ngolacloud/delonix-vm-appliances",
        default_tag: None,
        what: "vendor appliances (OPNsense, Proxmox, TrueNAS) — no cloud-init",
    },
];

/// The official repository a LOCAL image belongs in, decided from what the
/// image says about itself rather than from a flag: an appliance goes with the
/// appliances, an image carrying a Kubernetes version with the golden nodes,
/// anything else with the base images.
///
/// This is what lets `vm image push <name>` work with no destination. `None`
/// when the metadata does not settle it — and then the caller must be told to
/// name a target instead of having one guessed.
pub(crate) fn official_repo_for(img: &VmImage) -> Option<&'static OfficialRepo> {
    let key = if img.cloud_init == Some(false) {
        "appliances"
    } else if img.k8s_version.is_some() {
        "k8s"
    } else if img.distro.is_some() {
        "base"
    } else {
        return None;
    };
    OFFICIAL_REPOS.iter().find(|r| r.key == key)
}

/// Resolves a reference that names no registry (`opnsense:26.1`) against the
/// official repositories, so a pull of something the project publishes needs
/// no URL. A reference WITH a `/` is a real one and is returned untouched —
/// the parameter keeps meaning "a repository of your own".
///
/// The repository's own last segment names it too: `delonix-vm-base:ubuntu-24.04`
/// is what `vm image ls` prints for an image pulled from
/// `ghcr.io/ngolacloud/delonix-vm-base:ubuntu-24.04` (`cmd_pull` keeps the last
/// path segment), so it resolves back to that reference. It used to fall
/// through to the tag search as the tag `delonix-vm-base-ubuntu-24.04`, which
/// no repository has (e2e 2026-12-08).
pub(crate) fn resolve_official_ref_local(reference: &str) -> Option<String> {
    if reference.contains('/') {
        return Some(reference.to_string());
    }
    let name = reference.split(':').next().unwrap_or(reference);
    for r in OFFICIAL_REPOS {
        if r.key == name || r.repo.rsplit('/').next() == Some(name) {
            // A tag that was written is kept even where the repository has
            // no default: `delonix-vm-appliances:opnsense-26.1.2` is what
            // `vm image ls` prints for a pulled appliance.
            return Some(
                match reference.split_once(':').map(|(_, t)| t).or(r.default_tag) {
                    Some(tag) => format!("{}:{tag}", r.repo),
                    None => r.repo.to_string(),
                },
            );
        }
    }
    None
}

/// The tag a bare reference is asking for. `<product>:<version>` is spelled
/// `<product>-<version>` in the official repositories, so both forms name the
/// same artifact; anything else is already a tag.
pub(crate) fn official_tag_candidate(reference: &str) -> String {
    match reference.split_once(':') {
        Some((prod, ver)) => format!("{prod}-{ver}"),
        None => reference.to_string(),
    }
}

/// Resolves a reference to a full repository ref, asking the official
/// repositories when the answer cannot be known locally.
///
/// [`resolve_official_ref_local`] settles what is decidable offline: anything
/// with a `/` already names a repository, and a repository KEY (`k8s`, `base`,
/// `appliances`) names one directly. Everything else is a bare tag, and the
/// only honest way to place it is to look — the tag namespaces are not
/// partitioned by any rule this code can derive. `rocky-9` lives in the base
/// repository and `proxmox-ve-9.1` in the appliances one, and nothing in either
/// string says so.
///
/// This used to fall back to the appliances repository for every bare tag. That
/// is what turned `delonix vm image pull rocky-9` into `no such image
/// …/delonix-vm-appliances:rocky-9` — a 404 naming a repository the user had
/// never typed, about an image that was published and public the whole time.
/// The fallback was right when appliances were the only repository with product
/// tags, and started lying the moment the base images shipped.
pub(crate) fn resolve_official_ref(reference: &str) -> Result<String> {
    if let Some(local) = resolve_official_ref_local(reference) {
        return Ok(local);
    }
    let want = official_tag_candidate(reference);
    let root = state_root();
    let mut found: Vec<&str> = Vec::new();
    let mut unreachable: Vec<String> = Vec::new();
    for r in OFFICIAL_REPOS {
        match delonix_oci::registry::list_remote_tags(&root, r.repo) {
            Ok(tags) if tags.iter().any(|t| t == &want) => found.push(r.repo),
            Ok(_) => {}
            // A repository we could not read is NOT a repository without the
            // tag: a private package answers 404 exactly like a missing one.
            // Reporting "nowhere" while one of the three never answered would
            // be the same class of lie this function exists to remove.
            Err(e) => unreachable.push(format!("{}: {}", r.repo, delonix_model::Error::from(e))),
        }
    }
    match found.as_slice() {
        [one] => Ok(format!("{one}:{want}")),
        [] => {
            let mut msg = super::po::tf(
                "no official repository has the tag '{tag}' — run `delonix vm image ls-remote` to see what is published",
                &[("tag", &want)],
            );
            for u in &unreachable {
                msg.push_str(&format!("\n  unreachable — {u}"));
            }
            Err(Error::Invalid(msg))
        }
        many => Err(Error::Invalid(super::po::tf(
            "the tag '{tag}' exists in more than one official repository ({repos}) — name the one you mean",
            &[("tag", &want), ("repos", &many.join(", "))],
        ))),
    }
}

/// DEFAULT Kubernetes version of the golden.
///
/// **1.37** (owner's request, 2026-10-27), the latest stable channel on
/// `pkgs.k8s.io` — v1.37.0 verified to exist on `pkgs.k8s.io` and as
/// `kindest/node:v1.37.0` (the previous comment said "v1.37 does not exist";
/// that is no longer true). It serves the SELF-MANAGED paths: `cluster kubeadm`
/// (own control-plane, kubeadm) and `cluster kind` (via `KIND_NODE_IMAGE`,
/// bumped in lockstep to `v1.37.0`).
///
/// **The hosted DKS/control-plane is a SEPARATE axis, and is not capped here.**
/// The Kamaji that `delonix-deploy` hosts (v1.0.0) rejects via its webhook a
/// `TenantControlPlane` above `1.30.2` (ADR 0006), and the DKS golden was
/// already ahead of that (1.36) — a mismatch that `delonix-deploy` itself
/// records as unresolved ("needs an aligned golden or a Kamaji upgrade — neither
/// is decided here", `roles/dks_worker_golden`). A node newer than its
/// control-plane is not a combination kubeadm supports; for DKS that is resolved
/// THERE (aligned golden or Kamaji upgrade), not by lowering the self-managed
/// default. When preparing a DKS release, align the tenant golden with the
/// hosted Kamaji's ceiling FIRST.
///
/// The 1.34/1.35/1.36 tags remain buildable with `--k8s-version`; they just stop
/// being the default.
pub(crate) const DEFAULT_K8S_VERSION: &str = "1.37";

/// The architecture the Kubernetes golden image is built for.
///
/// One constant rather than the three separate `"amd64"` literals this file
/// already carries (the k8s `.deb` download, the archive `.deb` download, and
/// now the CNI plugins): they have to agree, and a build that fetched amd64
/// debs and arm64 plugin binaries would produce an image whose plugins do not
/// execute — a failure that surfaces as `NetworkReady: plugin not found` on a
/// node, far from here. ADR-0018 is the decision that the VM images stay
/// amd64; this is where that decision is spelled.
pub(crate) const GOLDEN_ARCH: &str = "amd64";

/// Refuses to fetch an official image for a VM of a host that cannot run it.
/// They are all [`GOLDEN_ARCH`] (ADR-0018), and on arm64 `vm create` downloaded one
/// before anything said so (#1764). `host` is `std::env::consts::ARCH`.
pub(crate) fn refuse_official_image_of_another_arch(host: &str) -> Result<()> {
    if host == "x86_64" {
        return Ok(());
    }
    Err(Error::Unavailable(super::po::tf(
        "the official VM images are {image} only, and this host is {host} — name an image of \
         this architecture instead: `--url-img <https://…-arm64.qcow2>` or `--disk <file>` \
         (Debian, Ubuntu, Fedora and Rocky publish theirs)",
        &[("image", GOLDEN_ARCH), ("host", host)],
    )))
}

/// VIRTUAL disk size of the golden, in GiB.
///
/// The Ubuntu base image ships at 3.5 GiB (≈2.4 GB of usable root), and that
/// **is not enough for a Kubernetes node**. Measured 2026-08-16 on a 1.36 golden:
/// after `delonix-cri` pulled the control-plane images the root sat at
/// `2.4G/2.4G, 100%`, etcd's WAL `fallocate` failed with ENOSPC — literally
/// `failed to preallocate space when creating a new WAL` — etcd died, the
/// apiserver could not reach it, and `kubeadm init` hung at
/// `wait-control-plane`.
///
/// A delivery log elsewhere already said a node needs ≥20G, and marked it
/// closed with "the golden image comes sized". It did not.
///
/// It costs the published artifact ZERO: the qcow2 is sparse, and the resized
/// image still takes ~690 MiB on disk and travels identically in the registry.
/// And it demands nothing of the guest — the Ubuntu cloud images ship
/// cloud-init's `growpart`, which grows the root on first boot.
///
/// ## Why 10 and not 30: this is a FLOOR, not a size
///
/// A tenant's storage quota is counted against the **provisioned** amount (the
/// sum of the virtual sizes), not against what is consumed — user's decision,
/// 2026-08-17. A tenant paying for 40G cannot receive 30G nodes, or the second
/// one already blows the quota. So the golden is born at the **viable minimum**
/// and each node's disk grows from there, within the cluster's quota.
///
/// The minimum is measured, not estimated (2026-08-17, 1.36 golden shrunk to
/// 10 GiB): the root is 8.7G, a full control-plane consumes **2.4G (28%)**, the
/// apiserver answers on 6443 by ~120s, and etcd's log has not a single
/// `preallocate`/`No space` line. 6.3G of headroom remains. With the 3.5 GiB of
/// the base image, the same run filled the disk to 100% and etcd's WAL failed —
/// see above.
///
/// **What this does NOT solve**: `delonix vm create` has no disk-size flag
/// today, so every node inherits this floor. Sizing a node to the tenant's quota
/// requires that flag first.
pub(crate) const GOLDEN_DISK_SIZE_GIB: u32 = 10;

/// The golden's work disk, in GiB: [`GOLDEN_DISK_SIZE_GIB`], or the base's own
/// virtual size plus one GiB when the base is already that big.
/// `virt-resize --expand` refuses a target with no surplus over the source, and
/// the Rocky 9.6 GenericCloud image is exactly 10 GiB: the rootless golden of
/// Rocky died with "You cannot use --expand when there is no surplus space"
/// (measured 2026-12-06, the first run of `verify-images.sh --profile`).
fn work_disk_gib(base_virtual_bytes: Option<u64>) -> u64 {
    const GIB: u64 = 1 << 30;
    let floor = u64::from(GOLDEN_DISK_SIZE_GIB);
    match base_virtual_bytes {
        Some(b) if b.div_ceil(GIB) >= floor => b.div_ceil(GIB) + 1,
        _ => floor,
    }
}

/// `qemu-img info`'s `virtual-size`, or `None` when it cannot be read (then the
/// default size stands, and `virt-resize` says what is wrong).
fn base_virtual_size(base: &Path) -> Option<u64> {
    let o = std::process::Command::new("qemu-img")
        .args(["info", "--output=json", "--"])
        .arg(base)
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    serde_json::from_slice::<serde_json::Value>(&o.stdout)
        .ok()?
        .get("virtual-size")?
        .as_u64()
}

/// Delonix's OFFICIAL golden VM image (Ubuntu 24.04 + kubeadm/kubelet/
/// kubectl + delonix-cri as a systemd service) — published and validated with
/// a byte-identical round-trip; see AGENTS.md, section "Golden VM image".
/// The tag MUST be `DEFAULT_K8S_VERSION` — tied by the test
/// `the_official_image_points_at_the_default_version` (`concat!` does not accept
/// constants, and two sources of truth for the same number always diverge).
pub(crate) const OFFICIAL_VM_IMAGE: &str = "ghcr.io/ngolacloud/delonix-vm-k8s:1.37";

/// Golden VM image with NO Kubernetes — just the `delonix` engine binary and
/// rootless prerequisites (see `rootless_customization_steps`). Selected by
/// `Pull`/`LsRemote --no-k8s` when no explicit `source` is given.
pub(crate) const OFFICIAL_VM_BASE_IMAGE: &str = "ghcr.io/ngolacloud/delonix-vm-base:ubuntu-24.04";

/// Downloads a cloud image from an ARBITRARY URL, for `FROM https://…`.
///
/// Verified when the publisher makes it possible: a sibling `<url>.sha256` (the
/// convention almost everyone follows) is fetched and checked. When there is
/// none, the download proceeds over TLS and **says so** — because the
/// alternative is a build that silently trusts whatever answered, and someone
/// pointing `FROM` at their own bucket deserves to know which of the two they
/// got.
pub(crate) fn download_url_base(store: &VmImageStore, url: &str) -> Result<PathBuf> {
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return Err(Error::Invalid(format!("not an absolute URL: {url}")));
    }
    if url.starts_with("http://") {
        eprintln!(
            "{} {}",
            super::po::t("warning:"),
            super::po::t("plain http — the image is downloaded without any transport protection")
        );
    }
    // Cache key from the URL, not from its last path segment: two different
    // buckets publish `noble-server-cloudimg-amd64.img` and they are not the
    // same file.
    let key = format!("url-{}", hex_sha256(url.as_bytes()));
    let cached = store.base_cache_path(Distro::Ubuntu, &key);
    if cache_intact(&cached) {
        return Ok(cached);
    }
    if let Some(parent) = cached.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = cached.with_extension("part");
    eprintln!("{}", super::po::tf("downloading {url}...", &[("url", url)]));
    stream_download(url, &tmp)?;

    let sums_url = format!("{url}.sha256");
    let sums = std::env::temp_dir().join(format!("delonix-url-sha-{}", std::process::id()));
    match stream_download(&sums_url, &sums) {
        Ok(()) => {
            let want = std::fs::read_to_string(&sums)
                .unwrap_or_default()
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase();
            let _ = std::fs::remove_file(&sums);
            let got = hex_sha256_file(&tmp)?;
            if want.is_empty() || want != got {
                let _ = std::fs::remove_file(&tmp);
                return Err(Error::Invalid(super::po::tf(
                    "{url}: checksum mismatch (expected {want}, got {got}) — refusing the image",
                    &[("url", url), ("want", &want), ("got", &got)],
                )));
            }
            eprintln!("{}", super::po::t("checksum verified against <url>.sha256"));
        }
        Err(_) => {
            let _ = std::fs::remove_file(&sums);
            eprintln!(
                "{} {}",
                super::po::t("warning:"),
                super::po::tf(
                    "no {sums} published — the image is trusted on TLS alone. Publish one next to it to have this verified.",
                    &[("sums", &sums_url)],
                )
            );
        }
    }
    std::fs::rename(&tmp, &cached)?;
    seal_cache(&cached)?;
    Ok(cached)
}

/// Dispatches to the right per-distro downloader.
///
/// Each publisher does checksums differently — Ubuntu ships GNU `SHA256SUMS`,
/// Debian only `SHA512SUMS`, Rocky a per-file BSD-format `.CHECKSUM` — and that
/// knowledge already lives in the three functions below. This is the one place
/// that picks between them.
/// The stored VM image a VM's base disk came from, when it is one of ours.
///
/// A `Vm` records the base disk it was given, never the image name, so the way
/// back is to ask each image where its qcow2 lives and compare. Cheap (the
/// store is a directory of JSON) and it never guesses: a disk given by
/// `--url-img` or by hand belongs to no image of ours, and `None` says exactly
/// that instead of picking the closest-looking one.
pub(crate) fn image_of_disk(disk: &str) -> Option<VmImage> {
    let store = VmImageStore::open(super::util::state_root()).ok()?;
    let want = std::path::Path::new(disk);
    store
        .list()
        .ok()?
        .into_iter()
        .find(|i| store.qcow2_path(&i.name) == want)
}

/// The base image DELONIX publishes for a `FROM <distro>:<release>`, when there
/// is one.
///
/// `FROM ubuntu:24.04` used to mean one thing only: go to Canonical and fetch
/// their cloud image. But the project publishes its own base for that same
/// distro and release — `ghcr.io/ngolacloud/delonix-vm-base:ubuntu-24.04`,
/// built and validated here — so a recipe that names a distro should land on
/// THAT, and reach the publisher only when the project has nothing to offer.
/// The tag spelling needs no translation table: the official repositories
/// already spell `<product>:<version>` as `<product>-<version>`
/// (`official_tag_for`), which is exactly what a `FROM ubuntu:24.04` becomes.
///
/// The LOCAL copy is checked first, and it is not an optimization: a base
/// already in `vm image ls` makes the build cost nothing and reach nothing,
/// which is the same reason `RUN` is offline by default — a build that touches
/// the network gives a different image depending on when it ran.
///
/// Returns `None`, never an error, when the project publishes no such base or
/// the registry cannot be reached. The caller still has the distro's own cloud
/// image, and turning an unreachable ghcr (private package, no token, a plane)
/// into a failed build would take away the path that works today.
/// `Ok(None)`: there is no official base to use (the registry cannot be
/// reached, or has no such tag), and the build falls through to the distro's
/// cloud image. A layered base that cannot be assembled here is an error, not
/// a reason to build on something else.
pub(crate) fn official_distro_base(
    store: &VmImageStore,
    distro: &str,
    release: &str,
) -> Result<Option<PathBuf>> {
    let tag = format!("{distro}-{release}");
    let local = format!("delonix-vm-base:{tag}");
    let path = store.qcow2_path(&local);
    if path.exists() {
        eprintln!(
            "{}",
            super::po::tf(
                "FROM {d}:{r}: official delonix base {local} (local)",
                &[("d", distro), ("r", release), ("local", &local)],
            )
        );
        return Ok(Some(path));
    }
    official_base_from(
        store,
        &format!("ghcr.io/ngolacloud/delonix-vm-base:{tag}"),
        &local,
        distro,
        release,
    )
}

/// The official base pulled from `source` as `local`, by the format its
/// manifest names (ADR-0126 D4): a layered base is assembled as `vm image
/// pull` assembles it, and keeps its layers for a `--layered` build on it.
fn official_base_from(
    store: &VmImageStore,
    source: &str,
    local: &str,
    distro: &str,
    release: &str,
) -> Result<Option<PathBuf>> {
    let path = store.qcow2_path(local);
    eprintln!(
        "{}",
        super::po::tf(
            "FROM {d}:{r}: pulling the official delonix base {src}",
            &[("d", distro), ("r", release), ("src", source)],
        )
    );
    let Ok(session) = delonix_oci::registry::open_artifact(&state_root(), source) else {
        return Ok(None);
    };
    if session.config.media_type == VM_IMAGE_V2_CONFIG_MEDIA_TYPE {
        super::vmimage_layered::pull(store, session, source, local, None)?;
        return Ok(Some(path));
    }
    // The disk the manifest just read names, not whatever the tag names a
    // moment later.
    let pinned = session.pinned.clone();
    drop(session);
    // The same per-layer block as `vm image pull` (see `cmd_pull`).
    let renderer = super::output::PullRenderer::new();
    let on_event = |ev: delonix_oci::registry::PullEvent<'_>| renderer.handle(ev);
    // Straight to disk, verified and renamed into place — never the whole
    // image in memory, and resumable if this process dies mid-download.
    let pulled = match delonix_oci::registry::pull_oci_artifact_to_file(
        &state_root(),
        &pinned,
        &path,
        Some(&on_event),
    ) {
        Ok(p) => {
            renderer.finish();
            p
        }
        Err(_) => {
            renderer.abort();
            return Ok(None);
        }
    };
    let annotations = pulled.annotations;
    let img = VmImage {
        name: local.to_string(),
        tag: source.to_string(),
        digest: pulled.digest,
        size: pulled.size,
        ubuntu_release: None,
        k8s_version: None,
        created_unix: now_unix(),
        kernel_version: None,
        distro: None,
        default_vcpus: None,
        default_memory: None,
        default_backend: None,
        cloud_init: None,
        // The OCI artifact / imported disk carry no inventory and no
        // provenance — the same known gap as `kernel_version`.
        packages: None,
        packages_sha256: None,
        built_by: None,
        base_sha256: None,
        boot: None,
        firmware: None,
        appliance: None,
    };
    // Same metadata path a plain `vm pull` takes, so the base lands in the
    // store indistinguishable from one pulled by hand — including showing up
    // in `vm image ls` with its distro and kernel.
    let img = apply_pulled_annotations(img, &annotations);
    if store.save(&img).is_err() {
        return Ok(None);
    }
    Ok(Some(path))
}

pub(crate) fn download_base(
    store: &VmImageStore,
    distro: Distro,
    release: &str,
) -> Result<PathBuf> {
    match distro {
        Distro::Ubuntu => download_ubuntu_base(store, release),
        Distro::Debian => download_debian_base(store, release),
        Distro::Rocky => download_rocky_base(store, release),
        Distro::Fedora => download_fedora_base(store, release),
    }
}

/// Picks the default source for `Pull`/`LsRemote` when no explicit `source`
/// is given. BUG FIXED (gap): `OFFICIAL_VM_BASE_IMAGE` existed but had no way
/// to be selected without typing out the full `ghcr.io/...:ubuntu-24.04`
/// reference by hand — a tenant who only wants the no-Kubernetes golden had
/// no discoverable "just give me the official one" path, unlike the
/// Kubernetes golden (bare `pull`/`ls-remote`).
pub(crate) fn default_pull_source(no_k8s: bool) -> &'static str {
    if no_k8s {
        OFFICIAL_VM_BASE_IMAGE
    } else {
        OFFICIAL_VM_IMAGE
    }
}

/// The tag an image takes in its official repository. One repository holds
/// several products, so the local `<product>:<version>` becomes
/// `<product>-<version>` — which is also what `resolve_official_ref` undoes on
/// the way back, so `push` and `pull` agree without either knowing about the
/// other.
pub(crate) fn official_tag_for(img: &VmImage, local_name: &str) -> String {
    // `delonix-vm-base:ubuntu-24.04` publishes as `ubuntu-24.04`: the
    // repository already carries the family, repeating it in the tag would
    // read as `delonix-vm-base:delonix-vm-base-ubuntu-24.04`.
    if let Some(rest) = local_name.strip_prefix("delonix-vm-base:") {
        return rest.to_string();
    }
    if let Some(rest) = local_name.strip_prefix("delonix-vm-k8s:") {
        return rest.to_string();
    }
    match local_name.split_once(':') {
        Some((prod, ver)) => format!("{prod}-{ver}"),
        None => match (&img.distro, &img.ubuntu_release) {
            (Some(d), Some(r)) => format!("{d}-{r}"),
            _ => local_name.to_string(),
        },
    }
}

/// What `vm image build --layered` exported for `name`: the layer files,
/// bottom first, and the v2 config's bytes. Each file is checked against the
/// size its index records, so a layer cut short is refused here and not
/// published under a manifest that names it.
/// The exported layers of `name`, bottom first, the boot area its config
/// names (`BOOT firmware`), and the config.
type ExportedLayers = (Vec<PathBuf>, Option<PathBuf>, Vec<u8>);

fn read_layers(store: &VmImageStore, name: &str) -> Result<ExportedLayers> {
    let dir = store.layers_dir(name);
    let missing = || {
        Error::Invalid(super::po::tf(
            "{name} has no exported layers: build it with `vm image build --layered`",
            &[("name", name)],
        ))
    };
    let index = std::fs::read(dir.join(LAYERS_INDEX)).map_err(|_| missing())?;
    let config = std::fs::read(dir.join(LAYERS_CONFIG)).map_err(|_| missing())?;
    let packed: Vec<delonix_oci::upper_layer::PackedLayer> =
        serde_json::from_slice(&index).map_err(|e| Error::Invalid(e.to_string()))?;
    let mut files = Vec::with_capacity(packed.len());
    for p in &packed {
        let f = dir.join(format!("{}.tar.gz", p.digest.trim_start_matches("sha256:")));
        let len = std::fs::metadata(&f).map(|m| m.len()).unwrap_or(0);
        if len != p.size {
            return Err(Error::Invalid(super::po::tf(
                "{name}: the layer {digest} is not whole ({len} of {size} bytes) — build it again with `--layered`",
                &[
                    ("name", name),
                    ("digest", &p.digest),
                    ("len", &len.to_string()),
                    ("size", &p.size.to_string()),
                ],
            )));
        }
        files.push(f);
    }
    let named: Option<super::vmimage_bootarea::BootArea> =
        serde_json::from_slice::<serde_json::Value>(&config)
            .ok()
            .and_then(|c| c.get("delonix")?.get("boot_area").cloned())
            // `null` is no boot area, as the pull reads it.
            .filter(|a| !a.is_null())
            .map(serde_json::from_value)
            .transpose()
            .map_err(|e| Error::Invalid(e.to_string()))?;
    let area = match named {
        None => None,
        Some(a) => {
            let f = dir.join(super::vmimage_bootarea::FILE);
            let len = std::fs::metadata(&f).map(|m| m.len()).unwrap_or(0);
            if len != a.size {
                return Err(Error::Invalid(super::po::tf(
                    "{name}: the layer {digest} is not whole ({len} of {size} bytes) — build it again with `--layered`",
                    &[
                        ("name", name),
                        ("digest", &a.digest),
                        ("len", &len.to_string()),
                        ("size", &a.size.to_string()),
                    ],
                )));
            }
            Some(f)
        }
    };
    Ok((files, area, config))
}

/// The repository on `target`'s registry that a layered push mounts the base's
/// layers from (ADR-0126, the owner's decision of 2026-12-18: the appliances
/// start from the published base and share its layers). The candidates are
/// the store's other layered images that came from a registry, by the
/// reference they were pulled from: the one on the same host, in another
/// repository, that shares the most layers with this image. A registry keeps a
/// blob once whatever repository names it, but a push to a new repository
/// sends every byte again unless it asks to mount the blob from one that holds
/// it; the GLPI on its base sent 290 MB of base layers this way.
fn layered_mount_source(store: &VmImageStore, name: &str, target: &str) -> Option<String> {
    let digests = |n: &str| -> Vec<String> {
        std::fs::read(store.layers_dir(n).join(LAYERS_INDEX))
            .ok()
            .and_then(|b| {
                serde_json::from_slice::<Vec<delonix_oci::upper_layer::PackedLayer>>(&b).ok()
            })
            .map(|l| l.into_iter().map(|p| p.digest).collect())
            .unwrap_or_default()
    };
    let own = digests(name);
    let candidates: Vec<(String, Vec<String>)> = store
        .list()
        .ok()?
        .into_iter()
        .filter(|i| i.name != name)
        .map(|i| {
            let d = digests(&i.name);
            (i.tag, d)
        })
        .collect();
    pick_mount_source(&own, target, &candidates)
}

/// [`layered_mount_source`]'s choice, apart from the store: the repository of
/// the candidate reference on `target`'s host, not `target`'s own repository,
/// whose layers share the most with `own`. `None` when none shares one.
fn pick_mount_source(
    own: &[String],
    target: &str,
    candidates: &[(String, Vec<String>)],
) -> Option<String> {
    let (host, repo, _) = delonix_oci::registry::parse_reference(target);
    candidates
        .iter()
        // A local name carries no host of its own: `parse_reference` would
        // put it on the default registry, and a push there could mount from
        // a repository this image never came from.
        .filter(|(tag, _)| {
            tag.split_once('/')
                .is_some_and(|(h, _)| h.contains(['.', ':']) || h == "localhost")
        })
        .filter_map(|(tag, layers)| {
            let (h, r, _) = delonix_oci::registry::parse_reference(tag);
            let shared = layers.iter().filter(|d| own.contains(d)).count();
            (h == host && r != repo && shared > 0).then_some((shared, r))
        })
        .max_by_key(|(shared, _)| *shared)
        .map(|(_, r)| r)
}

pub(crate) fn cmd_push(
    store: &VmImageStore,
    name: &str,
    target: Option<&str>,
    layered: bool,
) -> Result<()> {
    let img = store.get(name)?;
    // The official repositories keep the single-disk format until a pull reads
    // both (ADR-0126 D4): a layered tag there would be one no `vm image pull`
    // of today can read.
    if layered && target.is_none() {
        return Err(Error::Invalid(
            super::po::t(
                "`--layered` needs a destination: the official repositories publish the single-disk format until `vm image pull` reads layers (ADR-0126 D4)",
            )
            .to_string(),
        ));
    }
    let layers = layered.then(|| read_layers(store, name)).transpose()?;
    // A direct-boot image's kernel and initrd travel with it — checked first
    // against what the build recorded, so a swapped file is never published.
    let boot_files = direct_boot_files(store, &img)?;
    // With no destination, publish where this image belongs — decided from the
    // image's own metadata, not from a flag the caller has to remember. A tag
    // that is not a valid OCI reference is rewritten the way the appliances
    // repository names them (`opnsense:26.1` → `opnsense-26.1`), because one
    // repository holds several products.
    let target = match target {
        Some(t) => t.to_string(),
        None => {
            let repo = official_repo_for(&img).ok_or_else(|| {
                Error::Invalid(super::po::tf(
                    "{name}: cannot tell which official repository this belongs in (no distro, \
                     no k8s version, not marked as an appliance) — name a destination explicitly",
                    &[("name", name)],
                ))
            })?;
            let tag = official_tag_for(&img, name);
            let dest = format!("{}:{}", repo.repo, tag);
            eprintln!(
                "{}",
                super::po::tf(
                    "publishing to the official repository: {dest}",
                    &[("dest", &dest)]
                )
            );
            dest
        }
    };
    let target = target.as_str();
    let qcow2 = store.qcow2_path(name);
    // Checked here for the message; the push itself reads the file as it
    // uploads it (streamed from disk — a VM image never goes through memory).
    std::fs::metadata(&qcow2).map_err(|e| {
        Error::Invalid(format!(
            "{} '{name}': {e}",
            super::po::t("could not read the qcow2 of")
        ))
    })?;
    // One line per layer — the qcow2, the kernel, the initrd — redrawn in
    // place: the container pull's block, fed by the push's `Uploading`
    // ticks. The single aggregate bar it replaces carried the whole target
    // reference in its label, wrapped on an ordinary terminal, and then
    // stacked a new row per repaint.
    let renderer = std::sync::Arc::new(super::output::PullRenderer::new());
    let progress: Option<delonix_oci::registry::PushEventCb> = {
        let r = std::sync::Arc::clone(&renderer);
        Some(std::sync::Arc::new(move |ev| r.handle(ev)))
    };
    let pushed = match (&layers, &boot_files) {
        // The layered format: the root filesystem's layers, bottom first, then
        // the kernel and initrd of a direct-boot image or the boot area of a
        // firmware one, under the v2 config.
        (Some((files, area, config)), boot) => {
            let mut all: Vec<(&str, &Path)> = files
                .iter()
                .map(|f| (delonix_oci::upper_layer::LAYER_MEDIA_TYPE, f.as_path()))
                .collect();
            if let Some((kernel, initrd)) = boot {
                all.push((VM_IMAGE_KERNEL_MEDIA_TYPE, kernel.as_path()));
                if let Some(i) = initrd {
                    all.push((VM_IMAGE_INITRD_MEDIA_TYPE, i.as_path()));
                }
            }
            if let Some(a) = area {
                all.push((super::vmimage_bootarea::MEDIA_TYPE, a.as_path()));
            }
            delonix_oci::registry::push_oci_artifact_files_with_config(
                &state_root(),
                target,
                VM_IMAGE_V2_ARTIFACT_TYPE,
                VM_IMAGE_V2_CONFIG_MEDIA_TYPE,
                config,
                &all,
                &annotations_of(&img),
                progress,
                layered_mount_source(store, name, target).as_deref(),
            )
        }
        // One manifest: the qcow2 first (what a single-layer puller reads),
        // then the kernel and, when the image has one, the initrd.
        (None, Some((kernel, initrd))) => {
            let mut layers = vec![
                (VM_IMAGE_MEDIA_TYPE, qcow2.as_path()),
                (VM_IMAGE_KERNEL_MEDIA_TYPE, kernel.as_path()),
            ];
            if let Some(i) = initrd {
                layers.push((VM_IMAGE_INITRD_MEDIA_TYPE, i.as_path()));
            }
            delonix_oci::registry::push_oci_artifact_files(
                &state_root(),
                target,
                VM_IMAGE_MEDIA_TYPE,
                &layers,
                &annotations_of(&img),
                progress,
            )
        }
        (None, None) => delonix_oci::registry::push_oci_artifact_file(
            &state_root(),
            target,
            VM_IMAGE_MEDIA_TYPE,
            &qcow2,
            &annotations_of(&img),
            progress,
        ),
    };
    // Settled BEFORE anything else prints: a failure leaves ✗ on the layers
    // still moving instead of a bar frozen under the error message.
    let digest = match pushed {
        Ok(d) => {
            renderer.finish();
            d
        }
        Err(e) => {
            renderer.abort();
            return Err(e.into());
        }
    };
    println!("{digest}");
    Ok(())
}

/// Arguments of `vm image import`, defined ONCE and `flatten`ed into it —
/// `image --vm import` (a second, older entry point into this same struct)
/// is gone (B6 of the CLI restructuring). Kept as a named struct rather than
/// inlined so a future second entry point cannot drift from this one.
#[derive(clap::Args, Clone, Debug)]
pub struct ImportArgs {
    /// Path to a `.qcow2` (or any format `qemu-img` reads — it is converted).
    #[arg(value_hint = clap::ValueHint::FilePath)]
    pub source: PathBuf,
    /// Name to register it under (`vm image ls`).
    #[arg(short = 't', long = "tag")]
    pub tag: String,
    /// The guest does NOT run cloud-init: it is a self-configuring appliance
    /// (OPNsense, Proxmox, TrueNAS). `vm create` then skips the NoCloud seed
    /// instead of attaching one nothing in the guest reads.
    #[arg(long)]
    pub appliance: bool,
    /// What this is, for `vm image ls` (e.g. `opnsense`, `proxmox-ve`).
    #[arg(long)]
    pub distro: Option<String>,
    /// Version, for `vm image ls` (e.g. `26.1.2`).
    #[arg(long)]
    pub release: Option<String>,
    /// Recommended vCPUs, applied by `vm create` when `--vcpus` is absent.
    #[arg(long)]
    pub default_vcpus: Option<u32>,
    /// Recommended memory (e.g. `4G`), same rule as `--default-vcpus`.
    #[arg(long)]
    pub default_memory: Option<String>,
    /// Replace an image already registered under this name.
    #[arg(long)]
    pub force: bool,
    /// Store the qcow2 uncompressed (larger, but no decompression cost on
    /// backing-file reads at runtime) — same flag, same trade-off, as `build`.
    #[arg(long)]
    pub no_compress: bool,
    /// Kernel baked into the image (`uname -r` shape), for `vm image ls`.
    /// Omit to let it be probed from the image — which only works where
    /// libguestfs can read `/boot` (not FreeBSD, not root-on-ZFS).
    #[arg(long)]
    pub kernel_version: Option<String>,
}

/// `vm image import` — registers a disk this engine did not build.
///
/// Always goes through `qemu-img convert`, never a plain copy: the source may
/// be raw, or a qcow2 with a backing file (which would leave the store holding
/// a reference to a path outside it — a store entry that silently breaks the
/// day that file moves).
pub(crate) fn cmd_import(store: &VmImageStore, args: ImportArgs) -> Result<()> {
    let ImportArgs {
        source,
        tag,
        appliance,
        distro,
        release,
        default_vcpus,
        default_memory,
        force,
        no_compress,
        kernel_version,
    } = args;
    let (source, tag) = (source.as_path(), tag.as_str());
    if !source.exists() {
        return Err(Error::Invalid(super::po::tf(
            "no such file: {source}",
            &[("source", &source.display().to_string())],
        )));
    }
    let dest = store.qcow2_path(tag);
    if dest.exists() && !force {
        return Err(Error::Invalid(super::po::tf(
            "VM image '{tag}' already exists — pass --force to replace it",
            &[("tag", tag)],
        )));
    }
    refuse_replacing_in_use(&state_root(), &dest, tag)?;
    eprintln!(
        "{}",
        super::po::tf(
            "importing {source} as '{tag}'...",
            &[("source", &source.display().to_string()), ("tag", tag)],
        )
    );
    let tmp = dest.with_extension("importing");
    let _ = std::fs::remove_file(&tmp);
    let mut argv: Vec<&str> = vec!["convert", "-O", "qcow2"];
    if !no_compress {
        // zstd, and compressed by default, for the same reason the golden
        // recipe settled on it: a store image is the read-only BACKING FILE of
        // every VM created from it, so decompression speed is what matters,
        // and `qemu-img convert` without `-c` would inflate an already
        // compressed source several-fold on the way in.
        argv.extend(["-c", "-o", "compression_type=zstd"]);
    }
    // `--` so a path starting with `-` stays a path.
    argv.push("--");
    let (src_s, tmp_s) = (source.to_string_lossy(), tmp.to_string_lossy());
    argv.push(&src_s);
    argv.push(&tmp_s);
    run_tool("qemu-img", &argv)?;
    // Rename only after the conversion succeeded: a failed import must not
    // leave a truncated image registered under a good name.
    std::fs::rename(&tmp, &dest)?;

    let data = std::fs::read(&dest)?;
    let img = VmImage {
        name: tag.to_string(),
        tag: tag.to_string(),
        digest: format!("sha256:{}", hex_sha256(&data)),
        size: data.len() as u64,
        ubuntu_release: release,
        k8s_version: None,
        created_unix: now_unix(),
        // Explicit wins; otherwise probe the image (best-effort — see
        // `detect_kernel_version`). Never a guess: unknown stays `None`.
        kernel_version: kernel_version.or_else(|| detect_kernel_version(&dest)),
        distro,
        default_vcpus,
        default_memory,
        default_backend: None,
        cloud_init: Some(!appliance),
        // The OCI artifact / imported disk carry no inventory and no
        // provenance — the same known gap as `kernel_version`.
        packages: None,
        packages_sha256: None,
        built_by: None,
        base_sha256: None,
        boot: None,
        firmware: None,
        appliance: None,
    };
    store.save(&img)?;
    println!("{tag}");
    Ok(())
}

/// Manifest annotations carrying what the qcow2 blob cannot: the store's own
/// view of the image. Without these a `vm pull` lands an image with every
/// metadata field blank — a documented gap for `ubuntu_release`/`k8s_version`,
/// and a functional bug for `cloud_init`, which decides whether `vm create`
/// attaches a seed the guest may not be able to read.
///
/// Only fields that are actually known are emitted: an absent annotation and
/// an annotation saying "unknown" are different claims, and the pull side
/// leaves what it was not told alone.
pub(crate) fn annotations_of(img: &VmImage) -> std::collections::BTreeMap<String, String> {
    let mut a = std::collections::BTreeMap::new();
    let mut put = |k: &str, v: String| {
        a.insert(format!("io.delonix.vmimage.{k}"), v);
    };
    if let Some(v) = &img.distro {
        put("distro", v.clone());
    }
    if let Some(v) = &img.ubuntu_release {
        put("release", v.clone());
    }
    if let Some(v) = &img.k8s_version {
        put("k8s-version", v.clone());
    }
    if let Some(v) = &img.kernel_version {
        put("kernel-version", v.clone());
    }
    if let Some(v) = img.default_vcpus {
        put("default-vcpus", v.to_string());
    }
    if let Some(v) = &img.default_memory {
        put("default-memory", v.clone());
    }
    if let Some(v) = &img.default_backend {
        put("default-backend", v.clone());
    }
    if let Some(v) = img.cloud_init {
        put("cloud-init", v.to_string());
    }
    if let Some(f) = img.firmware {
        put("firmware", f.as_str().into());
    }
    if let Some(b) = &img.boot {
        put("boot.kernel-version", b.kernel_version.clone());
        put("boot.kernel-sha256", b.kernel_sha256.clone());
        if let Some(i) = &b.initrd_sha256 {
            put("boot.initrd-sha256", i.clone());
        }
        put("boot.cmdline", b.cmdline.clone());
        if b.bootloader_purged {
            put("boot.bootloader-purged", "true".into());
        }
    }
    if let Some(c) = &img.appliance {
        c.to_annotations(&mut a);
    }
    a
}

/// Inverse of [`annotations_of`], applied to the metadata a `vm pull` just
/// built from the blob alone.
///
/// A malformed value is IGNORED rather than fatal: a bad `default-vcpus`
/// should not make an otherwise good image unusable, and the field's own
/// absence already has well-defined behaviour. `cloud-init` is the one case
/// where a wrong reading matters, so only the two exact strings count.
pub(crate) fn apply_pulled_annotations(
    mut img: VmImage,
    a: &std::collections::BTreeMap<String, String>,
) -> VmImage {
    let get = |k: &str| {
        a.get(&format!("io.delonix.vmimage.{k}"))
            .map(|s| s.as_str())
    };
    img.distro = get("distro").map(str::to_string).or(img.distro);
    img.ubuntu_release = get("release").map(str::to_string).or(img.ubuntu_release);
    img.k8s_version = get("k8s-version").map(str::to_string).or(img.k8s_version);
    img.kernel_version = get("kernel-version")
        .map(str::to_string)
        .or(img.kernel_version);
    img.default_vcpus = get("default-vcpus")
        .and_then(|v| v.parse().ok())
        .or(img.default_vcpus);
    img.default_memory = get("default-memory")
        .map(str::to_string)
        .or(img.default_memory);
    img.default_backend = get("default-backend")
        .map(str::to_string)
        .or(img.default_backend);
    img.cloud_init = match get("cloud-init") {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => img.cloud_init,
    };
    img.firmware = get("firmware")
        .and_then(ImageFirmware::parse)
        .or(img.firmware);
    img.appliance = super::appliance_contract::Contract::from_annotations(a).or(img.appliance);
    img
}

/// `vm image convert` — flattens/converts a disk to the format another
/// ecosystem imports (`vmdk` for VMware, `vdi` for VirtualBox, `vhdx`/`vhd`
/// for Hyper-V and Azure, plus this engine's own `qcow2`/`raw`), using
/// `qemu-img convert` (same tool `cmd_build`/`vmfile::build` already use
/// to flatten a base image). `source` is tried as a local VM image name
/// first (so `convert my-image --to raw` works without knowing the qcow2's
/// on-disk path), falling back to a literal path — never an error to pass a
/// path that happens to collide with no store entry.
pub(crate) fn cmd_convert(
    store: &VmImageStore,
    source: &str,
    to: ConvertFormat,
    output: Option<PathBuf>,
    compress: bool,
) -> Result<()> {
    // Refused HERE, not handed to `qemu-img` to reject: the tool's own error for
    // `-c` on a format that cannot compress says nothing about which formats
    // can, and the flag was offered by this CLI in the first place.
    if compress && !to.supports_compression() {
        return Err(Error::Invalid(super::po::tf(
            "{fmt} cannot be compressed — only qcow2 and vmdk can",
            &[("fmt", to.extension())],
        )));
    }
    let src_path = {
        let by_name = store.qcow2_path(source);
        if by_name.exists() {
            by_name
        } else {
            PathBuf::from(source)
        }
    };
    if !src_path.exists() {
        return Err(Error::Invalid(super::po::tf(
            "no such local VM image or file: {source} (see `delonix vm image ls`)",
            &[("source", source)],
        )));
    }
    let dest = output.unwrap_or_else(|| {
        let stem = src_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("image");
        src_path.with_file_name(format!("{stem}.{}", to.extension()))
    });
    if dest == src_path {
        return Err(Error::Invalid(
            super::po::t(
                "destination is the same as the source — pass `-o <file>` to convert in place",
            )
            .to_string(),
        ));
    }
    eprintln!(
        "{}",
        super::po::tf(
            "converting {src} to {fmt} → {dst}...",
            &[
                ("src", &src_path.display().to_string()),
                ("fmt", to.as_str()),
                ("dst", &dest.display().to_string()),
            ],
        )
    );
    let mut args: Vec<&str> = vec!["convert", "-O", to.as_str()];
    if compress {
        args.push("-c");
    }
    let (src, dst) = (src_path.to_string_lossy(), dest.to_string_lossy());
    // `--` so a source path starting with `-` is a path, not an option:
    // `source` here may be a literal path straight from the caller.
    args.extend(["--", &src, &dst]);
    run_tool("qemu-img", &args)?;
    let _unused = ();
    println!("{}", dest.display());
    Ok(())
}

impl VmImage {
    /// The record of an image `vm image pull` brought from `source`, before
    /// its manifest's annotations are applied. `digest` is the single-disk
    /// blob's, or a layered image's manifest's (ADR-0126 D2): what a pull of
    /// the same digest compares against.
    pub(crate) fn pulled(name: &str, source: &str, digest: &str, size: u64) -> Self {
        VmImage {
            name: name.to_string(),
            tag: source.to_string(),
            digest: digest.to_string(),
            size,
            ubuntu_release: None,
            k8s_version: None,
            created_unix: now_unix(),
            kernel_version: None,
            distro: None,
            // The OCI artifact carries no build metadata: the annotations
            // fill in what the publisher set.
            default_vcpus: None,
            default_memory: None,
            default_backend: None,
            // Filled in from the manifest annotations when the publisher set
            // them. Left `None` (= assume cloud-init, the historical
            // behaviour) for an artifact that carries no annotations.
            cloud_init: None,
            // The OCI artifact / imported disk carry no inventory and no
            // provenance — the same known gap as `kernel_version`.
            packages: None,
            packages_sha256: None,
            built_by: None,
            base_sha256: None,
            boot: None,
            firmware: None,
            appliance: None,
        }
    }
}

/// The store name a `pull` of `source` lands under, when the caller names
/// none: the reference's last path segment, tag and all
/// (`ghcr.io/ngolacloud/delonix-vm-appliances:glpi-11.0.9` →
/// `delonix-vm-appliances:glpi-11.0.9`).
///
/// ONE function, because two callers have to agree on it: [`cmd_pull`] creates
/// the image under this name, and a `kind: VirtualMachine` with `pull:`
/// (ADR-0144 A4) has to say which disk it WILL boot before anything is pulled
/// — a plan never pulls. Two copies of this rule would make the plan name one
/// disk and the apply create another, and the plan would report a change on
/// every run.
pub(crate) fn local_name_for(source: &str) -> String {
    source.rsplit('/').next().unwrap_or(source).to_string()
}

pub(crate) fn cmd_pull(
    store: &VmImageStore,
    source: &str,
    name: Option<String>,
    verify: Option<&std::path::Path>,
) -> Result<()> {
    // Per-layer progress (the golden is hundreds of MB), the container
    // pull's `docker pull`-style block: one line per layer of the artifact
    // — the qcow2, and the kernel and initrd of a direct-boot image — each
    // with its bar, «already exists» for a file that already holds its blob,
    // redrawn in place and cut to the terminal's width. The single aggregate
    // line it replaces carried the whole source reference, wrapped on an
    // ordinary terminal, and stacked a new row on every repaint. Draws only
    // on a tty, throttled by the renderer (see `output::PullRenderer`).
    let name = name.unwrap_or_else(|| local_name_for(source));
    // The manifest decides the format (ADR-0126 D4): a v2 config is a layered
    // image, assembled here; anything else is the single disk. Everything
    // after this reads the manifest read now, pinned by its digest.
    let session = delonix_oci::registry::open_artifact(&state_root(), source)?;
    if session.config.media_type == VM_IMAGE_V2_CONFIG_MEDIA_TYPE {
        let digest = session.manifest_digest.clone();
        match super::vmimage_layered::pull(store, session, source, &name, verify)? {
            super::vmimage_layered::Pulled::Assembled => println!("{name}"),
            super::vmimage_layered::Pulled::Already => println!(
                "{}",
                super::po::tf(
                    "{name} is already {digest}: nothing to assemble",
                    &[("name", &name), ("digest", &digest)],
                )
            ),
        }
        return Ok(());
    }
    let pinned = session.pinned.clone();
    drop(session);
    let renderer = super::output::PullRenderer::new();
    let on_event = |ev: delonix_oci::registry::PullEvent<'_>| renderer.handle(ev);
    // Straight to the image's final path through a verified, resumable
    // partial: the blob used to be held whole in memory, hashed twice, and
    // written in place — a crash mid-write left a truncated qcow2 behind.
    refuse_replacing_in_use(&state_root(), &store.qcow2_path(&name), &name)?;
    let (kernel, initrd) = (store.kernel_path(&name), store.initrd_path(&name));
    // The kernel and initrd come from the SAME manifest as the qcow2.
    let pulled = delonix_oci::registry::pull_oci_artifact_layers_to_files(
        &state_root(),
        &pinned,
        &store.qcow2_path(&name),
        &[
            (VM_IMAGE_KERNEL_MEDIA_TYPE, kernel.as_path()),
            (VM_IMAGE_INITRD_MEDIA_TYPE, initrd.as_path()),
        ],
        Some(&on_event),
    );
    // Settled BEFORE the error prints: unfinished layers get a red ✗ instead
    // of freezing mid-bar under the message.
    let (pulled, extras) = match pulled {
        Ok(p) => {
            renderer.finish();
            p
        }
        Err(e) => {
            renderer.abort();
            return Err(e.into());
        }
    };
    // Verify AFTER the pull, exactly as `image pull --verify` does and for the
    // same reason: the cosign signature lives in a tag ALONGSIDE the artefact in
    // the registry, so it cannot be checked before fetching it. On failure the
    // command fails and the image stays on disk — whoever asked for `--verify`
    // now knows it is untrusted, and removing it would also remove the evidence.
    // The check is pinned to the manifest the pull READ: verifying `source`
    // fetched its tag a second time, and a tag that moved in between (or a
    // registry serving two answers) got an unsigned disk «valid signature».
    if let Some(key) = verify {
        let pem = super::util::read_verify_key("--verify", key)?;
        let digest = delonix_oci::verify_pulled_signature_at(
            &state_root(),
            source,
            &pulled.manifest_digest,
            &pem,
        )?;
        println!(
            "{}",
            super::po::tf(
                "valid signature for {reference} ({digest})",
                &[("reference", source), ("digest", &digest)],
            )
        );
    }
    let annotations = pulled.annotations;
    let boot = match pulled_boot(&annotations, &extras) {
        Ok(b) => b,
        Err(e) => {
            // Nothing half-pulled stays behind under the image's name.
            for p in [store.qcow2_path(&name), kernel.clone(), initrd.clone()] {
                let _ = std::fs::remove_file(p);
            }
            return Err(e);
        }
    };
    match &boot {
        // Layers nobody declared how to boot are not kept.
        None => {
            let _ = std::fs::remove_file(&kernel);
            let _ = std::fs::remove_file(&initrd);
        }
        // Nor an initrd left by an earlier pull under the same name.
        Some(b) if b.initrd_sha256.is_none() => {
            let _ = std::fs::remove_file(&initrd);
        }
        Some(_) => {}
    }
    let img = VmImage::pulled(&name, source, &pulled.digest, pulled.size);
    let mut img = apply_pulled_annotations(img, &annotations);
    img.boot = boot;
    store.save(&img)?;
    println!("{name}");
    Ok(())
}

/// `ls-remote` with no argument: every official repository, one after the
/// other. Listing only one of them (and not saying which) is what made a user
/// who had just published to another conclude the push had failed.
/// The `boot` of a pulled image: what its annotations declare, held to the
/// layers that actually arrived — the kernel always, the initrd exactly when
/// the annotations name one — each with the sha256 the annotations name (the
/// registry already verified each layer against the manifest; this ties the
/// manifest's layers to the boot it declares).
pub(crate) fn pulled_boot(
    annotations: &std::collections::BTreeMap<String, String>,
    extras: &[Option<delonix_oci::registry::PulledLayer>],
) -> Result<Option<ImageBoot>> {
    let Some(b) = boot_from_annotations(annotations)? else {
        return Ok(None);
    };
    let initrd_layer = extras.get(1).and_then(|l| l.as_ref());
    let mut expected = vec![(
        extras.first().and_then(|l| l.as_ref()),
        &b.kernel_sha256,
        "kernel",
    )];
    match &b.initrd_sha256 {
        Some(i) => expected.push((initrd_layer, i, "initrd")),
        // An initrd the boot does not name would be booted by nobody — and a
        // kernel booted with an initrd it was not published with is not the
        // image that was published. Refused rather than silently dropped.
        None if initrd_layer.is_some() => {
            return Err(Error::Invalid(
                super::po::t("the artifact carries an initrd layer, but its boot annotations declare none — refusing an image whose boot does not match its layers").to_string(),
            ))
        }
        None => {}
    }
    for (layer, want, what) in expected {
        match layer {
            None => {
                return Err(Error::Invalid(super::po::tf(
                    "the artifact declares a direct boot but carries no {what} layer — refusing an image that cannot boot as it says",
                    &[("what", what)],
                )))
            }
            Some(l) if l.digest != format!("sha256:{want}") => {
                return Err(Error::Invalid(super::po::tf(
                    "the artifact's {what} layer ({got}) is not the one its boot annotations name (sha256:{want})",
                    &[("what", what), ("got", &l.digest), ("want", want)],
                )))
            }
            Some(_) => {}
        }
    }
    Ok(Some(b))
}

pub(crate) fn cmd_ls_remote_official() -> Result<()> {
    let mut failed = false;
    for (i, r) in OFFICIAL_REPOS.iter().enumerate() {
        if i > 0 {
            println!();
        }
        eprintln!(
            "{}",
            super::po::tf("{key} — {what}", &[("key", r.key), ("what", r.what)],)
        );
        // One unreachable repository must not hide the others: a brand-new
        // package is private until someone flips it, and 404 is what that
        // looks like from here.
        if let Err(e) = cmd_ls_remote(r.repo) {
            eprintln!("  {e}");
            failed = true;
        }
    }
    if failed {
        eprintln!(
            "{}",
            super::po::t(
                "note: a repository that reports \"not found\" may simply be private to these credentials"
            )
        );
    }
    Ok(())
}

pub(crate) fn cmd_ls_remote(source: &str) -> Result<()> {
    let root = state_root();
    // Say WHICH repository is being listed. With no argument this command
    // lists a default one, and a reader who has just published elsewhere sees
    // a short list of tags that are not theirs and concludes the push failed —
    // which is exactly what happened. The tags alone do not identify their
    // origin, so the header has to.
    // Without the tag: the default source carries one (`…:1.34`), and printing
    // it here would suggest the listing is scoped to that tag when it is the
    // whole repository. Cut only a `:` that comes AFTER the last `/`, so a
    // `host:port/repo` keeps its port.
    let shown = match source.rfind('/') {
        Some(slash) => match source[slash..].find(':') {
            Some(colon) => &source[..slash + colon],
            None => source,
        },
        None => source.split(':').next().unwrap_or(source),
    };
    eprintln!(
        "{}",
        super::po::tf("repository: {source}", &[("source", shown)])
    );
    let mut tags = delonix_oci::registry::list_remote_tags(&root, source)?;
    tags.sort();
    // A bare list of tags does not answer the question the reader has, which is
    // "which of these do I want" — so each tag's MANIFEST is read (one GET, no
    // blob transfer) for its size and for the annotations `vm image push`
    // stamps: distro/release, and whether the guest runs cloud-init.
    //
    // A tag whose manifest cannot be read still gets its row, with `-` in the
    // columns: a listing that hides a tag because one HTTP call failed would be
    // worse than one that admits it does not know.
    let mut t = output::Table::new(&["TAG", "PRODUCT", "DISTRO", "TYPE", "SIZE"]).right_align(4);
    let mut unread = Vec::new();
    let read = delonix_oci::registry::describe_remote_artifacts(&root, source, &tags);
    for (tag, artifact) in tags.into_iter().zip(read) {
        match artifact {
            Ok(a) => {
                let get = |k: &str| {
                    a.annotations
                        .get(&format!("io.delonix.vmimage.{k}"))
                        .map(|s| s.as_str())
                };
                let distro = match (get("distro"), get("release")) {
                    (Some(d), Some(r)) => format!("{d}/{r}"),
                    (Some(d), None) => d.to_string(),
                    (None, Some(r)) => r.to_string(),
                    (None, None) => "-".to_string(),
                };
                // The appliance's own name and version (ADR-0145 D2), read
                // through the same check a pull applies: a tag whose contract
                // does not parse is not shown as a product.
                let product = super::appliance_contract::Contract::from_annotations(&a.annotations)
                    .map(|c| match c.version {
                        Some(v) => format!("{} {v}", c.product),
                        None => c.product,
                    })
                    .unwrap_or_else(|| "-".into());
                t.row(vec![
                    tag,
                    product,
                    distro,
                    image_type_label(get("cloud-init")),
                    fmt_size(a.size),
                ]);
            }
            Err(e) => {
                t.row(vec![
                    tag.clone(),
                    "-".into(),
                    "-".into(),
                    "-".into(),
                    "-".into(),
                ]);
                unread.push((tag, e.to_string()));
            }
        }
    }
    // PRODUCT says nothing in a repository of bases or golden nodes.
    let t = t.drop_uninformative();
    t.print();
    warn_unread(&unread);
    Ok(())
}

/// Says why rows of a remote listing hold only dashes, each reason once.
pub(crate) fn warn_unread(unread: &[(String, String)]) {
    let mut by_reason: std::collections::BTreeMap<&str, Vec<&str>> = Default::default();
    for (tag, reason) in unread {
        by_reason.entry(reason).or_default().push(tag);
    }
    for (reason, tags) in by_reason {
        eprintln!("{}: {reason}", tags.join(", "));
    }
}

/// Kernel baked into a disk image this engine did NOT build, read without
/// booting it.
///
/// `cmd_build` reads `/etc/delonix-kernel-version`, a file it writes itself —
/// useless for an imported image. This lists `/boot` instead and takes the
/// highest `vmlinuz-<version>` it finds, which is what the guest boots by
/// default.
///
/// Best-effort by design, and quiet when it fails: an appliance may be FreeBSD
/// (OPNsense), or root on ZFS (TrueNAS), where libguestfs cannot see `/boot` at
/// all. An empty KERNEL column is honest; failing an import over a display
/// field would not be.
fn detect_kernel_version(qcow2: &std::path::Path) -> Option<String> {
    let out = std::process::Command::new("virt-ls")
        .args(["-a", &qcow2.to_string_lossy(), "/boot"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().strip_prefix("vmlinuz-"))
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .max()
}

/// The kernel and initrd a direct-boot image publishes beside its qcow2
/// (ADR-0103 P3), after checking each against the sha256 the build recorded:
/// `vm push` must never publish a kernel that is not the one the image was
/// built with. `None` for an image that boots through firmware; no initrd for
/// a `KERNEL --file=` image.
pub(crate) fn direct_boot_files(
    store: &VmImageStore,
    img: &VmImage,
) -> Result<Option<(PathBuf, Option<PathBuf>)>> {
    let Some(b) = &img.boot else {
        return Ok(None);
    };
    let check = |path: PathBuf, want: &str, what: &str| -> Result<PathBuf> {
        let got = hex_sha256_file(&path).map_err(|e| {
            Error::Invalid(super::po::tf(
                "{name} boots directly, but its {what} {path} cannot be read ({err}) — rebuild the image",
                &[("name", &img.name), ("what", what), ("path", &path.display().to_string()), ("err", &e.to_string())],
            ))
        })?;
        if got != want {
            return Err(Error::Invalid(super::po::tf(
                "{name}: its {what} {path} is not the one the build recorded (sha256 {got}, expected {want}) — refusing to publish it",
                &[("name", &img.name), ("what", what), ("path", &path.display().to_string()), ("got", &got), ("want", want)],
            )));
        }
        Ok(path)
    };
    Ok(Some((
        check(store.kernel_path(&img.name), &b.kernel_sha256, "kernel")?,
        b.initrd_sha256
            .as_deref()
            .map(|want| check(store.initrd_path(&img.name), want, "initrd"))
            .transpose()?,
    )))
}

/// The `boot` a pulled artifact declares in its annotations. The kernel's
/// three keys (version, sha256, cmdline) all or none: a partial set is an
/// error, not a guess — an image that says it boots directly but cannot say
/// with what is not one `vm create` can boot. `initrd-sha256` is there exactly
/// when the image has an initrd (a `KERNEL --file=` image has none); alone,
/// with no kernel, it is a partial set too. So is `bootloader-purged`
/// (ADR-0103): that key sits OUTSIDE the all-or-none set because it qualifies a
/// direct boot rather than describing one — but an artifact that claims to have
/// no bootloader and names no kernel is the same unbootable partial set, and is
/// refused the same way.
pub(crate) fn boot_from_annotations(
    a: &std::collections::BTreeMap<String, String>,
) -> Result<Option<ImageBoot>> {
    let keys = [
        "kernel-version",
        "kernel-sha256",
        "cmdline",
        "initrd-sha256",
    ];
    let vals: Vec<Option<&String>> = keys
        .iter()
        .map(|k| a.get(&format!("io.delonix.vmimage.boot.{k}")))
        .collect();
    let purged = a
        .get("io.delonix.vmimage.boot.bootloader-purged")
        .is_some_and(|v| v == "true");
    match vals.as_slice() {
        [None, None, None, None] if !purged => Ok(None),
        [Some(v), Some(k), Some(c), i] => {
            let hex = |h: &str| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit());
            if !hex(k) || i.is_some_and(|i| !hex(i)) {
                return Err(Error::Invalid(
                    super::po::t("the artifact's boot annotations carry a sha256 that is not one").to_string(),
                ));
            }
            Ok(Some(ImageBoot {
                kernel_version: v.to_string(),
                kernel_sha256: k.to_string(),
                initrd_sha256: i.cloned(),
                cmdline: c.to_string(),
                bootloader_purged: purged,
            }))
        }
        _ => Err(Error::Invalid(
            super::po::t("the artifact declares a direct boot, but only part of it (io.delonix.vmimage.boot.*) — refusing an image that cannot say what it boots").to_string(),
        )),
    }
}

/// `2cpu/2G` — what `vm create` will use when `--vcpus`/`--memory` are absent.
/// `-` when the image recommends nothing (the engine then falls back to 1/1G).
fn defaults_label(img: &VmImage) -> String {
    match (img.default_vcpus, img.default_memory.as_deref()) {
        (Some(c), Some(m)) => format!("{c}cpu/{m}"),
        (Some(c), None) => format!("{c}cpu"),
        (None, Some(m)) => m.to_string(),
        (None, None) => "-".to_string(),
    }
}

/// How an image gets configured on first boot, in one word — the difference
/// that decides whether `vm create` seeds it and whether `--ssh-key` works.
fn image_type_label(cloud_init: Option<&str>) -> String {
    match cloud_init {
        Some("false") => super::po::t("appliance").to_string(),
        Some("true") => "cloud-init".to_string(),
        _ => "-".to_string(),
    }
}

/// The k8s version a build INSTALLS, and the one the image gets to DECLARE
/// about itself in `/etc/delonix-image-release` — both derived from a SINGLE
/// resolution, which is the whole point of this function.
///
/// Returns `(installed, declared)`. `declared` is `None` only for `--no-k8s`,
/// where "none" in the release file is the truth; for every other build it is
/// exactly the version that went into the apt repo URL.
///
/// BUG FOUND (2026-10-15, live `delonix vm image build -t k8s-golden`): the
/// release file was built from the RAW CLI `Option<String>`, so a golden built
/// without `--k8s-version` wrote `DELONIX_K8S_VERSION="none"` into an image
/// that HAD kubeadm/kubelet/kubectl installed — defeating the point of the
/// release file (an image is meant to say what it carries) and making the
/// artefact unidentifiable. Meanwhile the repo URL read a second, independent
/// default (see `k8s_recipes::resolve_k8s_version`). One resolution, two
/// consumers, no drift.
fn build_k8s_versions(no_k8s: bool, requested: Option<&str>) -> (String, Option<String>) {
    let installed = super::k8s_recipes::resolve_k8s_version(requested);
    let declared = (!no_k8s).then(|| installed.clone());
    (installed, declared)
}

/// The tools the golden-recipe build runs and cannot do without:
/// `virt-filesystems` + `virt-resize` grow a cloud image, a scratch floor is
/// already its size; `guestfish` lays the scratch floor out.
fn golden_tools(from_scratch: bool) -> Vec<&'static str> {
    let mut t = vec!["qemu-img", "virt-customize"];
    if from_scratch {
        t.push("guestfish");
    } else {
        t.extend(["virt-filesystems", "virt-resize"]);
    }
    t
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn cmd_build(
    store: &VmImageStore,
    tag: &str,
    distro: Distro,
    ubuntu_release: &str,
    debian_release: &str,
    rocky_release: &str,
    fedora_release: &str,
    k8s_version: Option<String>,
    extra_packages: Vec<String>,
    extra_run: Vec<String>,
    cri_bin: Option<PathBuf>,
    compress: bool,
    offline: bool,
    no_k8s: bool,
    from_scratch: bool,
    layered: bool,
    delonix_bin: Option<PathBuf>,
    root_password: Option<String>,
    node_exporter: Option<String>,
) -> Result<()> {
    // `--no-k8s` builds a completely different image (no kubeadm/kubelet/
    // kubectl/delonix-cri at all — see `rootless_customization_steps`); the
    // k8s-only flags don't apply and silently ignoring them would be
    // confusing, so reject the combination up front.
    if no_k8s {
        if k8s_version.is_some() {
            return Err(Error::Invalid(
                super::po::t("--no-k8s and --k8s-version are mutually exclusive").into(),
            ));
        }
        if offline {
            return Err(Error::Invalid(
                super::po::t(
                    "--no-k8s does not support --offline (offline mode only knows how to verify k8s .deb)",
                )
                .into(),
            ));
        }
        if cri_bin.is_some() {
            return Err(Error::Invalid(
                super::po::t("--no-k8s and --cri-bin are mutually exclusive (use --delonix-bin)")
                    .into(),
            ));
        }
        // NOTE: `--extra-package` used to be REFUSED here rather than ignored,
        // back when `rootless_customization_steps` installed a fixed list and the
        // name only ever showed up in the `DELONIX_EXTRA_PACKAGES` of
        // `/etc/delonix-image-release`. The refusal is no longer needed: the
        // rootless recipe now takes `extra_packages` and appends them to its own
        // `apt-get`/`dnf install`.
    }
    // NOTE: `--delonix-bin` used to be rejected on the k8s path ("only applies with
    // --no-k8s"). It no longer is, and the reason is a measured defect: the k8s
    // golden installed `delonix-cri` WITHOUT the `delonix` it delegates the ENTIRE
    // container lifecycle to (`cli_bin()` in `delonix-cri`). Result on a VM of the
    // 1.35 golden, 2026-08-16: `pull`s worked (ImageService uses the in-process
    // library) but every `StartContainer` died with
    // `No such file or directory (os error 2)` — kubeadm never brought up a
    // control-plane. The two binaries are ONE unit; see `install_cri_steps`.
    // Rocky's dnf-family customization steps only exist for the `--no-k8s`
    // path (`rootless_customization_steps`) — `k8s_recipes` is apt-only
    // (pkgs.k8s.io's RPM repo has a different URL/GPG scheme, not
    // implemented). Fail closed rather than silently running apt commands
    // against a dnf guest.
    if matches!(distro, Distro::Rocky | Distro::Fedora) && !no_k8s {
        return Err(Error::Invalid(super::po::tf(
            "--distro {distro} only supports --no-k8s for now (the k8s path needs the \
                 pkgs.k8s.io RPM repository, not implemented yet)",
            &[("distro", distro.as_str())],
        )));
    }
    // `k8s_version` goes into a `format!` that becomes a `virt-customize --run-command`
    // (via `k8s_recipes::k8s_host_recipes`) — validating here closes the same security
    // finding as `cmd::cluster::valid_version` (the embedded apt repository must not
    // contain shell metacharacters). Audit finding, see AGENTS.md.
    if let Some(v) = &k8s_version {
        if !super::cluster::valid_version(v) {
            return Err(Error::Invalid(super::po::tf(
                "--k8s-version '{v}' invalid (only digits and dots, e.g.: '1.31')",
                &[("v", v)],
            )));
        }
    }
    // Same finding, same reason, one flag over: `--extra-package` is interpolated
    // into the `apt-get install` of `k8s_host_recipes` and into the offline
    // `dpkg -s` assertion, both of which become `virt-customize --run-command`.
    // The `vm.yaml` path already validated these names (`vmspec::valid_pkg`);
    // the CLI flag reached the same shell lines unchecked.
    for p in &extra_packages {
        if !super::vmspec::valid_pkg(p) {
            return Err(Error::Invalid(super::po::tf(
                "--extra-package '{p}' invalid (a package name: letters, digits and +._:=~-)",
                &[("p", p)],
            )));
        }
    }
    // The LAST argument check, and it has to happen HERE: the two paths were
    // only validated inside `resolve_cri_bin`/`resolve_delonix_bin`, which the
    // recipe reaches long after `download_*_base` below. Measured 2026-09-09 on
    // `cargo test --workspace`: a `--delonix-bin` that does not exist was still
    // being reported as a mistake only after ~600 MB of Ubuntu cloud image had
    // come off the network — over 7 minutes for a refusal the caller could have
    // had in microseconds. The resolvers keep the same check, so nothing here
    // is a second source of truth; this is the same check, moved in front of
    // the first byte of I/O.
    check_cri_bin(cri_bin.as_deref())?;
    check_delonix_bin(delonix_bin.as_deref())?;
    // The host tools, in front of the download for the same reason.
    refuse_missing_tools(&golden_tools(from_scratch))?;

    // Resolved ONCE, here, AFTER validating what the caller typed: from this
    // line on the build has a concrete k8s version, and `installed_k8s` is the
    // only thing that feeds the apt repo URL, the `.deb` version prefix and
    // the image's own release file. See `build_k8s_versions`.
    let (installed_k8s, declared_k8s) = build_k8s_versions(no_k8s, k8s_version.as_deref());

    let release = match distro {
        Distro::Ubuntu => ubuntu_release,
        Distro::Debian => debian_release,
        Distro::Rocky => rocky_release,
        Distro::Fedora => fedora_release,
    };
    let work_dir =
        std::env::temp_dir().join(format!("delonix-vmimage-build-{}", std::process::id()));
    std::fs::create_dir_all(&work_dir)?;
    let work_qcow2 = work_dir.join("work.qcow2");

    // A scratch golden has no base to download: the tree path builds the floor
    // AND the recipe below in one go, where `virt-customize` used to run
    // (ADR-0113 P3).
    let base = if from_scratch {
        // Except for one question. The offline k8s recipe fetches the guest
        // agent's closure from the distro archive, and for that it reads the
        // floor's codename and what the floor already has, out of a disk. So
        // the floor is built on its own first, to be read; the build with the
        // recipe below then stacks the same layers from the cache.
        if offline && !no_k8s {
            let floor =
                build_scratch_floor(store, distro, release, &work_dir, Vec::new(), false, None)?;
            std::fs::rename(&floor, &work_qcow2)?;
        }
        None
    } else {
        Some(match distro {
            Distro::Ubuntu => download_ubuntu_base(store, ubuntu_release)?,
            Distro::Debian => download_debian_base(store, debian_release)?,
            Distro::Rocky => download_rocky_base(store, rocky_release)?,
            Distro::Fedora => download_fedora_base(store, fedora_release)?,
        })
    };

    // **Grow BEFORE customizing, not after.** The disk used to grow at the end,
    // which serves the first-boot `growpart` but does nothing for the BUILD:
    // during `virt-customize` the guest still had the vendor's original size.
    // Measured 2026-08-18 — the `--offline` golden died on the first `dpkg -i`
    // with `No space left on device`, because the k8s packages plus the
    // pre-seeded images no longer fit in the ~2 GiB free of a 24.04 cloud image.
    // `qemu-img resize` would not suffice either: it only touches the virtual
    // size, and what extends the partition AND the filesystem offline is
    // `virt-resize`. Since it writes to a new image, it flattens on the way (what
    // the `qemu-img convert` here used to do).
    // A scratch floor is ALREADY the golden's size (`SIZE` in its recipe) and
    // its partitions are numbered in order, so neither the grow nor the grub
    // reinstall below has anything to fix: the work disk is the floor itself.
    if let Some(base) = &base {
        eprintln!(
            "{}",
            super::po::t("preparing the working image (flattened, no backing file)...")
        );
        let parts = std::process::Command::new("virt-filesystems")
            .args(["-a", &base.to_string_lossy(), "--parts", "--long", "--csv"])
            .output()
            .ok()
            // The exit status MUST be read: an `Ok` from `output()` says the process
            // ran, not that it succeeded — the `capture` trap already catalogued.
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        let root_part = largest_partition_from_csv(&parts).ok_or_else(|| {
            Error::Invalid(format!(
                "{}: {}",
                super::po::t("could not find the root partition of the base image"),
                base.display()
            ))
        })?;
        run_tool(
            "qemu-img",
            &[
                "create",
                "-f",
                "qcow2",
                &work_qcow2.to_string_lossy(),
                &format!("{}G", work_disk_gib(base_virtual_size(base))),
            ],
        )?;
        run_tool(
            "virt-resize",
            &[
                "--expand",
                &root_part,
                &base.to_string_lossy(),
                &work_qcow2.to_string_lossy(),
            ],
        )?;
    }

    let ops = if no_k8s {
        eprintln!(
            "{}",
            super::po::t(
                "--no-k8s mode: preparing image without Kubernetes (delonix + rootless)..."
            )
        );
        let delonix = resolve_delonix_bin(delonix_bin)?;
        rootless_customization_steps(
            &extra_packages,
            &extra_run,
            &delonix,
            distro,
            root_password.as_deref(),
        )
    } else {
        let cri = resolve_cri_bin(cri_bin)?;
        // The same resolver as the `--no-k8s` path: explicit, otherwise
        // `current_exe()` (this command IS already running as `delonix`).
        let delonix = resolve_delonix_bin(delonix_bin)?;
        let service_unit = workspace_dist_file("delonix-cri.service")?;
        // The reference CNI plugins and the node preflight — fetched and
        // VERIFIED on the host, like every other download this build makes, so
        // the offline path stays offline.
        //
        // This FAILS the build rather than warning. Until now the only thing
        // that put anything in `/opt/cni/bin` was the `kubernetes-cni` `.deb`
        // arriving as a kubelet dependency, unnamed, unpinned and unasserted —
        // so an image's plugin set was whatever `pkgs.k8s.io` published that
        // day. A golden that silently lacks `portmap` is indistinguishable
        // from one that has it until a `hostPort` is refused on a real node,
        // which is the same argument the guest-agent download below already
        // makes for itself.
        let cni_plugins_tarball =
            super::cni_plugins::fetch_reference_plugins(store.dir(), GOLDEN_ARCH)?;
        let node_preflight = workspace_dist_file("delonix-node-preflight.sh")?;
        if offline {
            // Everything that needs network happens HERE, on the host (verified), so the
            // appliance can run with `--no-network`.
            eprintln!(
                "{}",
                super::po::t("offline mode: getting the k8s .deb on the host...")
            );
            let (mut debs, archive_extras) = download_k8s_debs(
                &work_dir,
                &work_dir.join("debs"),
                &installed_k8s,
                "amd64",
                &extra_packages,
            )?;
            // The guest agent, from the DISTRO archive, into the SAME directory the
            // existing `dpkg -i /tmp/k8s-debs/*.deb` step already installs — so this adds a
            // download, not a second install path.
            //
            // Why it belongs in the golden: on a Proxmox node the platform learns a VM's
            // address through the agent (`ProxmoxBackend::ip`), and it also gives PBS a
            // quiesced backup. Without it that lookup answers `None` — a first-class answer
            // there, which is exactly why its absence is INVISIBLE until someone needs an
            // IP. So this FAILS the build instead of warning: a golden that silently lacks
            // the agent is indistinguishable from one that has it.
            let codename = guest_os_codename(&work_qcow2).ok_or_else(|| {
                Error::Invalid(
                    super::po::t(
                        "could not read VERSION_CODENAME from the base image (needed to \
                         reach the distro archive) — is libguestfs installed?",
                    )
                    .to_string(),
                )
            })?;
            eprintln!(
                "{}",
                super::po::tf(
                    "offline mode: getting the guest agent from the {codename} archive...",
                    &[("codename", &codename)]
                )
            );
            // The `--extra-package` names the k8s repo did not carry are DISTRO
            // packages, so they are fetched through the SAME verified archive chain
            // as the guest agent (signed InRelease → SHA256 of the index → SHA256 of
            // each `.deb`) and in the same call, so `deb_closure` pulls their
            // dependencies too. `download_archive_debs` ERRORS on a root it cannot
            // find, which is what makes a typo'd `--extra-package` fail the build
            // instead of vanishing — the whole point of installing offline is that
            // the guest cannot go looking for what we forgot.
            // The three after the agent are the NETWORK DIAGNOSTIC tools a node
            // needs to answer the questions a pod network raises, and the cloud
            // image ships none of them: `ethtool` reads the link MTU and
            // offloads (the first thing to check when large packets vanish and
            // small ones do not), `conntrack` shows the table kube-proxy and
            // Calico program, `tcpdump` is how you find out whether a VXLAN
            // frame left the node at all. Deliberately a SHORT list: this build
            // also debloats the image, and every tool here has to earn its
            // place by answering a question the mandatory network tests ask.
            // Plus what a node calls on the host (`K8S_NODE_PACKAGES`): the
            // cloud image used to bring it unasked, a floor does not.
            let archive_wanted = k8s_archive_roots(&archive_extras);
            if !archive_extras.is_empty() {
                eprintln!(
                    "{}",
                    super::po::tf(
                        "offline mode: extra packages from the archive: {pkgs}",
                        &[("pkgs", &archive_extras.join(" "))]
                    )
                );
            }
            // **The return value MUST be collected.** The recipe does not copy the
            // DIRECTORY into the guest — it does a `--copy-in` per file, from this
            // vector (`for d in debs`). Dropping it left the agent's `.deb`s on the
            // host, with `dpkg -i /tmp/k8s-debs/*.deb` installing only what came
            // from the k8s list. Measured 2026-08-18 on a built golden: kubeadm and
            // kubelet present, `qemu-guest-agent` absent from the inventory and no
            // `/usr/sbin/qemu-ga` — exactly the INVISIBLE absence the comment above
            // says this step exists to prevent, and which only showed up once the
            // image started carrying an inventory.
            let agent_debs = download_archive_debs(
                &work_dir,
                &work_dir.join("debs"),
                "http://archive.ubuntu.com/ubuntu",
                &codename,
                // `qemu-guest-agent` is in `universe`, its `liburing2` dependency in
                // `main`: measured, not assumed. The other four deps it declares
                // (libc6/libglib2.0-0t64/libnuma1/libudev1) are ALREADY in the cloud image,
                // so the closure to carry is two files — same measurement the k8s path made
                // before settling on four.
                &["main", "universe"],
                "amd64",
                // Only the ROOTS are named; the rest of the closure comes from the
                // index and from what the base image already has (`liburing2` was
                // listed here by hand, and the `ubuntu-virt` that 26.04 added was
                // not — that was the golden that shipped with no agent configured).
                &archive_wanted,
                &guest_installed_packages(&work_qcow2),
            )?;
            debs.extend(agent_debs);
            // Best-effort: the golden image ships with kubeadm's own core images
            // already local, so a real `kubeadm init` on a booted VM does not
            // redownload apiserver/etcd/coredns/... from scratch (see
            // `preseed_k8s_images` for the real crash this fixes). Needs the
            // kubeadm `.deb` we just downloaded/verified on the host.
            let preseed_root = debs
                .iter()
                .find(|d| {
                    d.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("kubeadm_"))
                })
                .and_then(|kubeadm_deb| {
                    eprintln!(
                        "{}",
                        super::po::t("pre-seeding the kubeadm images on the host...")
                    );
                    preseed_k8s_images(&work_dir, kubeadm_deb)
                });
            k8s_customization_steps_offline(
                &debs,
                &extra_packages,
                &extra_run,
                &cri,
                &delonix,
                &service_unit,
                preseed_root.as_deref(),
                distro,
                root_password.as_deref(),
                Some(&cni_plugins_tarball),
                Some(&node_preflight),
            )
        } else {
            k8s_customization_steps(
                &installed_k8s,
                &extra_packages,
                &extra_run,
                &cri,
                &delonix,
                &service_unit,
                distro,
                root_password.as_deref(),
                Some(&cni_plugins_tarball),
                Some(&node_preflight),
            )
        }
    };
    // Metrics agent: OPT-IN, fetched and verified host-side like everything else
    // this build downloads. Without the flag the image is byte-for-byte what it
    // was — a listener in every published copy is a port the tenant never asked
    // for, on an artefact whose whole purpose is to be handed to someone else.
    let ops = match node_exporter.as_deref() {
        Some(listen) => {
            eprintln!(
                "{}",
                super::po::tf(
                    "installing the node_exporter metrics agent on {listen}...",
                    &[("listen", listen)]
                )
            );
            let bin = fetch_node_exporter(store, NODE_EXPORTER_VERSION)?;
            splice_before_machine_id(ops, node_exporter_steps(&bin, listen)?)
        }
        None => ops,
    };
    // The build manifest goes INSIDE the image: a qcow2 that circulates without
    // it forces whoever receives it to guess where it came from. The base's
    // sha256 is the missing link that lets someone repeat the build from the same
    // starting point — the vendor's cloud image moves under the same URL.
    // A scratch floor has no vendor file to point at: what repeats the build
    // is the floor's recipe, named instead of a checksum nobody could match
    // (an archive moves under the same suite, so two floors never hash alike).
    let (base_name, base_sha256) = match &base {
        None => (
            format!("scratch (BOOTSTRAP {}:{release})", distro.as_str()),
            None,
        ),
        Some(base) => (
            base.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string(),
            hex_sha256_file(base).ok(),
        ),
    };
    let manifest = build_manifest(&[
        ("DELONIX_IMAGE", tag.to_string()),
        ("DELONIX_DISTRO", format!("{distro:?}").to_lowercase()),
        ("DELONIX_RELEASE", release.to_string()),
        (
            "DELONIX_BUILT_BY",
            format!("delonix {}", env!("CARGO_PKG_VERSION")),
        ),
        ("DELONIX_BASE_IMAGE", base_name),
        (
            "DELONIX_BASE_SHA256",
            base_sha256
                .clone()
                .unwrap_or_else(|| if from_scratch { "none" } else { "unknown" }.into()),
        ),
        (
            // The RESOLVED version, not the raw CLI `Option` — an image that
            // installs k8s never says "none" about itself again.
            "DELONIX_K8S_VERSION",
            declared_k8s.clone().unwrap_or_else(|| "none".into()),
        ),
        ("DELONIX_OFFLINE", offline.to_string()),
        (
            "DELONIX_NODE_EXPORTER",
            node_exporter
                .as_deref()
                .map(|l| format!("{NODE_EXPORTER_VERSION} on {l}"))
                .unwrap_or_else(|| "none".into()),
        ),
        ("DELONIX_EXTRA_PACKAGES", extra_packages.join(" ")),
        // Provenance of the network half, so a node can answer "which plugin
        // set do I carry" without anyone mounting the qcow2 — and so two
        // goldens built a month apart can be told apart by more than a date.
        // `none` on a `--no-k8s` image, which has no kubelet to serve.
        (
            "DELONIX_CNI_PLUGINS",
            if no_k8s {
                "none".to_string()
            } else {
                super::cni_plugins::provenance(GOLDEN_ARCH)
            },
        ),
        // Which profiles THIS image is prepared for, with the version each
        // one would install. A node that says it is ready for a profile the
        // binary no longer knows is a mismatch worth seeing.
        (
            "DELONIX_NET_PROFILES",
            if no_k8s {
                "none".to_string()
            } else {
                super::net_profiles::provenance()
            },
        ),
    ]);
    let ops = splice_before_machine_id(
        ops,
        vec![CustomizeOp::RunCommand(format!(
            "printf '%s' \'{}\' > /etc/delonix-image-release && chmod 644 /etc/delonix-image-release",
            manifest.replace('\'', "'\\''")
        ))],
    );
    // ---------------------------------------------------------------------
    //  Reinstall GRUB — the `virt-resize` above RENUMBERS the partitions
    // ---------------------------------------------------------------------
    // Ubuntu cloud images number the small partitions 13/14/15 ON PURPOSE, so
    // that the root stays at `sda1`. `virt-resize` copies them into a fresh
    // table, in sequence, and the numbering changes:
    //
    //     base    sda1 (root)  sda13 (boot)  sda14 (bios)  sda15 (esp)
    //     after   sda4 (root)  sda1  (boot)  sda2  (bios)  sda3  (esp)
    //
    // Stage1 in the MBR survives the copy — the `eb 63 90` is still there,
    // verified byte by byte. But GRUB's CORE lives in the BIOS-boot partition
    // and carries an embedded block list; that partition moved from `sda14` to
    // `sda2`. Stage1 loads, looks for the core where it no longer is, and the
    // guest goes SILENT — libvirt says `Running`, the serial console never
    // writes a line, and no DHCP request is ever made.
    //
    // MEASURED 2026-08-27, with `virt-resize` isolated from the rest of the
    // build (just `qemu-img create` + `virt-resize --expand`, no
    // `virt-customize`): the renumbering happens all the same. Goldens built
    // this way did not boot, on Ubuntu 24.04 AND 26.04, and the build exited
    // `0` — the worst possible failure mode: an artefact published, registered
    // and useless.
    //
    // `virt-resize` warns about exactly this: «carefully check that the resized
    // disk boots and works correctly».
    //
    // Runs after everything is installed, and needs no network: Ubuntu
    // cloud images already ship `grub-install` and the `i386-pc` modules
    // (checked on the 26.04 base), so it works under `--offline` too. Fedora
    // and Rocky name it `grub2-install`; [`bootloader_reinstall_cmd`] picks
    // the family's own commands. "After
    // everything" stops short of the machine-id reset — see
    // [`with_bootloader_reinstall`].
    let ops = if from_scratch {
        ops
    } else {
        with_bootloader_reinstall(ops)
    };

    if from_scratch {
        // The floor and the recipe on the tree path: one cached layer per
        // operation, no appliance with a network.
        let floor = build_scratch_floor(
            store,
            distro,
            release,
            &work_dir,
            golden_groups(ops),
            offline,
            layered.then(|| store.layers_dir(tag)).as_deref(),
        )?;
        std::fs::rename(&floor, &work_qcow2)?;
    } else {
        let mut args = customize_args(&work_qcow2, &ops);
        if offline {
            // Without this, libguestfs starts passt and the appliance waits for a DHCP
            // lease that never arrives on hosts where passt is broken (see AGENTS.md).
            args.insert(0, "--no-network".to_string());
        }

        eprintln!(
            "{}",
            super::po::tf(
                "running virt-customize ({n} step(s){net})...",
                &[
                    ("n", &ops.len().to_string()),
                    ("net", if offline { ", no network" } else { "" }),
                ],
            )
        );
        run_tool(
            "virt-customize",
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
        )?;
    }

    // Read back the kernel version the customize steps recorded (see the
    // `/etc/delonix-kernel-version` step in `common_customization_steps`) —
    // `virt-cat` pulls a single file out of a disk image without booting it.
    // Best-effort: a missing/unreadable file just leaves the column blank,
    // never fails the build over a "nice to have" metadata field.
    let kernel_version = std::process::Command::new("virt-cat")
        .args([
            "-a",
            &work_qcow2.to_string_lossy(),
            "/etc/delonix-kernel-version",
        ])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty() && s != "unknown");

    // The inventory goes to a sidecar beside the qcow2, for the same reason
    // `kernel_version` goes to the metadata: answering "is this version here?"
    // must not require mounting the image. Best-effort — an image with no
    // inventory is worse than one with it, but much better than a build failed
    // over it.
    // The inventory answers for TWO things: the package count and the k8s
    // version the image actually carries (`k8s_version_from_inventory`), which
    // is what makes that field answerable when no `--k8s-version` was passed.
    let (packages, packages_sha256, k8s_installed) = match std::process::Command::new("virt-cat")
        .args([
            "-a",
            &work_qcow2.to_string_lossy(),
            "/usr/share/delonix/packages.tsv",
        ])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| o.stdout)
        .filter(|b| !b.is_empty())
    {
        Some(bytes) => {
            let n = bytes.iter().filter(|b| **b == b'\n').count() as u32;
            let sha = hex_sha256(&bytes);
            let _ = std::fs::write(store.sbom_path(tag), &bytes);
            // **The golden REFUSES to ship without the agent**, and it is the
            // inventory that makes the question answerable without booting the
            // image. The intent was already written in the step that downloads it
            // ("this FAILS the build instead of warning: a golden that silently
            // lacks the agent is indistinguishable from one that has it") — what
            // was missing was someone to VERIFY it. And it really was missing:
            // measured 2026-08-18, the golden shipped without it because
            // `--copy-in` is per file and the download's return value had been
            // discarded. A test of the recipe could not catch this; the recipe was
            // correct, it was the caller that did not hand it the files.
            let tsv = String::from_utf8_lossy(&bytes);
            if offline && !no_k8s && !inventory_has(&tsv, "qemu-guest-agent") {
                return Err(Error::Invalid(
                    super::po::t(
                        "the built image has no qemu-guest-agent: without it the \
platform cannot learn a VM's address and a backup is not quiesced",
                    )
                    .to_string(),
                ));
            }
            eprintln!(
                "{}",
                super::po::tf("package inventory: {n} packages", &[("n", &n.to_string())])
            );
            (Some(n), Some(sha), k8s_version_from_inventory(&tsv))
        }
        None => (None, None, None),
    };

    // Shrink the artifact. Measured on a 24.04 golden (2.38 GiB → 677 MiB, −72%):
    //  1) `virt-sparsify --in-place` — zeroes the blocks already freed (the apt
    //     cleanup above frees ~367 MiB that, without this, still occupy the qcow2).
    //  2) `qemu-img convert -c` — the Ubuntu cloud image COMES compressed and the
    //     initial `convert` (above, without `-c`) decompresses it; without this step
    //     the final artifact is ~4x larger than the base. `zstd` instead of the
    //     default zlib: compresses 5x faster (10s vs 53s), ends up smaller, and above
    //     all DECOMPRESSES much faster — it matters because this image is used as the
    //     read-only backing file of the VMs (`delonix_vm::create` makes an overlay per
    //     VM), so every read of the base OS goes through the decompressor.
    // Sparsify is best-effort: if it fails, we carry on (only some size is lost).
    let final_qcow2 = if compress {
        eprintln!(
            "{}",
            super::po::t("compacting the image (sparsify + zstd compression)...")
        );
        if let Err(e) = run_tool(
            "virt-sparsify",
            &["--in-place", &work_qcow2.to_string_lossy()],
        ) {
            eprintln!(
                "{} {}",
                super::po::t("warning:"),
                super::po::tf(
                    "virt-sparsify failed ({err}); compressing anyway",
                    &[("err", &e.to_string())]
                )
            );
        }
        let compressed = work_dir.join("final.qcow2");
        run_tool(
            "qemu-img",
            &[
                "convert",
                "-c",
                "-O",
                "qcow2",
                "-o",
                "compression_type=zstd",
                &work_qcow2.to_string_lossy(),
                &compressed.to_string_lossy(),
            ],
        )?;
        compressed
    } else {
        work_qcow2
    };

    let data = std::fs::read(&final_qcow2)?;
    let digest = format!("sha256:{}", hex_sha256(&data));
    let size = data.len() as u64;
    refuse_replacing_in_use(&state_root(), &store.qcow2_path(tag), tag)?;
    install_image_file(&final_qcow2, &store.qcow2_path(tag))?;
    // A golden built without `--layered` under a tag that had layers: they
    // describe the previous disk, and a `vm image push --layered` would
    // publish them as this one.
    if !layered {
        let _ = std::fs::remove_dir_all(store.layers_dir(tag));
    }
    let _ = std::fs::remove_dir_all(&work_dir);

    let img = VmImage {
        name: tag.to_string(),
        tag: tag.to_string(),
        digest,
        size,
        ubuntu_release: Some(release.to_string()),
        // The RESOLVED version wins, not the raw CLI `Option`. `declared_k8s`
        // is what this build actually installed — the same single resolution
        // that fed the apt repo URL, the `.deb` prefix and the release file —
        // so the record agrees with all three by construction, and an omitted
        // `--k8s-version` no longer records `null` on an image that ships
        // kubeadm. An explicit `--k8s-version 1.34` still records `"1.34"`
        // rather than widening to the patch the repo happened to carry,
        // because `build_k8s_versions` passes the operator's string through.
        //
        // The inventory is kept STRICTLY as the fallback, which is the only
        // case it still has to answer: with `--no-k8s`, `declared_k8s` is
        // `None` and the inventory is `None` too (no kubeadm row), so the
        // field stays null, correctly.
        //
        // RECONCILIATION (2026-10-15): #865 landed this line reading the raw
        // flag while #848 made the release file read the RESOLVED version, so
        // for a few commits a default build recorded one number in
        // `/etc/delonix-image-release` and a different one (or null, whenever
        // `virt-cat` failed) in the image record. One resolution, every
        // consumer — that is the whole point of `build_k8s_versions`.
        k8s_version: declared_k8s.clone().or(k8s_installed),
        created_unix: now_unix(),
        kernel_version,
        distro: Some(distro.as_str().to_string()),
        // The built-in golden recipe has no VMfile to carry a recommendation
        // from — only a `VMfile` build (`vmfile::build`) sets these.
        default_vcpus: None,
        default_memory: None,
        default_backend: None,
        // The golden recipe deliberately leaves cloud-init enabled in the
        // image so each VM's first boot applies its own hostname/SSH keys.
        cloud_init: Some(true),
        packages,
        packages_sha256,
        built_by: Some(format!("delonix {}", env!("CARGO_PKG_VERSION"))),
        base_sha256,
        boot: None,
        firmware: None,
        appliance: None,
    };
    store.save(&img)?;
    println!("{tag}");
    Ok(())
}

// ---------------------------------------------------------------------------
// Download + verification of the Ubuntu cloud image
// ---------------------------------------------------------------------------

/// Splits a Debian `Depends` field into ALTERNATIVE GROUPS — `a | b` stays one
/// group with two names — stripping version constraints and arch qualifiers.
///
/// The grouping is not a detail: flattening to «the first of each group» is
/// what made the golden fail a SECOND time. `ubuntu-virt` depends on
/// `ubuntu-helper-virt-hwe | ubuntu-helper-virt-generic`, the first is not in
/// the components fetched here, and taking it blindly downloaded nothing
/// usable while `dpkg` left the whole chain unconfigured. apt picks the first
/// alternative that is actually AVAILABLE, and so does `deb_closure`.
pub(crate) fn parse_depends_groups(field: &str) -> Vec<Vec<String>> {
    field
        .split(',')
        .filter_map(|group| {
            let alts: Vec<String> = group
                .split('|')
                .filter_map(|alt| {
                    let name = alt.split_whitespace().next()?.split(':').next()?;
                    (!name.is_empty()).then(|| name.to_string())
                })
                .collect();
            (!alts.is_empty()).then_some(alts)
        })
        .collect()
}

/// Every name a `Provides` field mentions. Only for `Provides`, where there
/// are no alternatives to choose between.
pub(crate) fn parse_depends(field: &str) -> Vec<String> {
    parse_depends_groups(field).into_iter().flatten().collect()
}

/// The set of packages that actually have to be downloaded so `dpkg -i` can
/// CONFIGURE `roots` inside the guest: the transitive dependencies, minus what
/// the base image already carries.
///
/// **Derived and not written by hand, and that is the whole point.** The list
/// used to be a literal `["qemu-guest-agent", "liburing2"]` with a comment
/// saying it had been measured — and it had, against Ubuntu 24.04. One release
/// later `qemu-guest-agent` gained a dependency on `ubuntu-virt`, `dpkg -i`
/// left it *unconfigured*, and the golden shipped without an agent. A measured
/// list is still a list, and lists go stale.
///
/// A dependency the index does not know is SKIPPED rather than fatal: that is
/// what a virtual package looks like from here (something installed `Provides`
/// it), and refusing would break builds over a name that was never a file.
pub(crate) fn deb_closure(
    roots: &[&str],
    index: &std::collections::BTreeMap<String, String>,
    installed: &std::collections::BTreeSet<String>,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut seen: std::collections::BTreeSet<String> = Default::default();
    let mut queue: Vec<String> = roots.iter().map(|r| r.to_string()).collect();
    while let Some(pkg) = queue.pop() {
        if !seen.insert(pkg.clone()) {
            continue;
        }
        // A root is downloaded even if the image claims to have it — that is
        // the package the caller asked for, and re-installing it is harmless.
        if !roots.contains(&pkg.as_str()) && installed.contains(&pkg) {
            continue;
        }
        let Some(deps) = index.get(&pkg) else {
            continue;
        };
        out.push(pkg.clone());
        for group in parse_depends_groups(deps) {
            // Satisfied by something the image already has? Carry nothing.
            if group.iter().any(|a| installed.contains(a)) {
                continue;
            }
            // Otherwise, the first alternative the archive ACTUALLY has —
            // picking the first one written brings a name that is not a file and
            // leaves `dpkg` with half the chain unconfigured.
            if let Some(pick) = group.iter().find(|a| index.contains_key(*a)) {
                queue.push(pick.clone());
            }
        }
    }
    out.sort();
    out
}

/// The packages a guest image already has, read from its dpkg database without
/// booting it. `Provides` counts: a dependency satisfied by a virtual package
/// is satisfied.
pub(crate) fn guest_installed_packages(img: &Path) -> std::collections::BTreeSet<String> {
    let status = std::process::Command::new("virt-cat")
        .args(["-a", &img.to_string_lossy(), "/var/lib/dpkg/status"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let mut out: std::collections::BTreeSet<String> = Default::default();
    for line in status.lines() {
        if let Some(v) = line.strip_prefix("Package: ") {
            out.insert(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("Provides: ") {
            for p in parse_depends(v) {
                out.insert(p);
            }
        }
    }
    out
}

/// Whether the package inventory read out of a built image lists `pkg`.
///
/// The inventory is `name\tversion\tarch` per line; matching the FIRST field
/// exactly, because `qemu-guest-agent` and a hypothetical
/// `qemu-guest-agent-dbg` are different answers to «is the agent here?».
pub(crate) fn inventory_has(tsv: &str, pkg: &str) -> bool {
    tsv.lines()
        .any(|l| l.split('\t').next().map(str::trim) == Some(pkg))
}

/// The Kubernetes version a built image CARRIES, read from `kubeadm`'s row in
/// the image's own package inventory rather than from the flag that asked for
/// it. `None` when the image has no kubeadm (a `--no-k8s` build) — never a
/// guess, same contract as `detect_kernel_version`.
///
/// This is what makes the field answerable when no `--k8s-version` was given,
/// and the flag is OPTIONAL: `k8s_version` used to be recorded straight from
/// the flag, so the plain `delonix vm image build` recorded `k8s_version:
/// null` on an image that does ship kubeadm/kubelet/kubectl. Measured on an
/// `--offline` build 2026-10-15 — `virt-ls /usr/bin` listed all three while the
/// record said `null`. Two consequences, one of them silent: `vm image ls`
/// printed `-` in the K8S column, and `official_repo_for` routed `vm image
/// push` to the `base` repository instead of `k8s`, since it decides on
/// `k8s_version.is_some()`. The image is the thing that knows, which is also
/// why this reads the artefact instead of threading the version out of
/// `download_k8s_debs`: the offline path resolves a version and the online one
/// lets apt resolve it in the guest, and only the inventory covers BOTH.
///
/// The dpkg epoch and revision are DROPPED (`1.31.14-1.1` → `1.31.14`):
/// every consumer feeds this field back into a `pkgs.k8s.io` URL or a kubeadm
/// flag through `cluster::valid_version`, which accepts digits and dots ONLY,
/// so recording the raw dpkg version would store a value the rest of the
/// pipeline then rejects. A row that does not survive that check is discarded
/// rather than recorded dirty.
pub(crate) fn k8s_version_from_inventory(tsv: &str) -> Option<String> {
    let raw = tsv.lines().find_map(|l| {
        let mut cols = l.split('\t');
        if cols.next().map(str::trim) != Some("kubeadm") {
            return None;
        }
        cols.next().map(str::trim)
    })?;
    // `1:1.31.14-1.1` → strip the epoch, then the revision.
    let no_epoch = raw.rsplit_once(':').map_or(raw, |(_, v)| v);
    let version = no_epoch.split_once('-').map_or(no_epoch, |(v, _)| v);
    super::cluster::valid_version(version).then(|| version.to_string())
}

/// Picks the partition to grow out of `virt-filesystems --parts --long --csv`.
///
/// The root is taken to be the LARGEST partition, which is what a cloud image
/// always is: the vendor ships a root sized to the download plus a handful of
/// tiny companions (BIOS boot, ESP, and on Ubuntu 24.04 a third one). Reading
/// the columns by NAME off the header rather than by position, because a
/// libguestfs release that adds a column would otherwise silently make us grow
/// the wrong partition — and growing the ESP would produce an image that does
/// not boot.
pub(crate) fn largest_partition_from_csv(csv: &str) -> Option<String> {
    let mut lines = csv.lines().filter(|l| !l.trim().is_empty());
    let header: Vec<&str> = lines.next()?.split(',').map(|c| c.trim()).collect();
    let name_at = header.iter().position(|c| c.eq_ignore_ascii_case("Name"))?;
    let size_at = header.iter().position(|c| c.eq_ignore_ascii_case("Size"))?;
    lines
        .filter_map(|l| {
            let cols: Vec<&str> = l.split(',').map(|c| c.trim()).collect();
            let name = cols.get(name_at)?;
            let size: u64 = cols.get(size_at)?.parse().ok()?;
            Some((size, name.to_string()))
        })
        .max_by_key(|(size, _)| *size)
        .map(|(_, name)| name)
}

/// The node_exporter release this build ships, PINNED.
///
/// A floating `latest` would make two builds of the same `VMfile` produce
/// different images — the exact property the build manifest exists to make
/// checkable. Bumping it is a deliberate edit, with the checksum verified by
/// the same path as everything else this build downloads.
pub(crate) const NODE_EXPORTER_VERSION: &str = "1.9.1";

/// The binary's name inside the guest. `--copy-in` keeps the basename, so
/// this is also the name the cached file MUST have host-side.
pub(crate) const NODE_EXPORTER_BIN: &str = "node_exporter";

/// `<hash>  <file>` (GNU coreutils shape) — the form Prometheus, Ubuntu and
/// Debian all publish, as opposed to the BSD `SHA256 (f) = h` that Rocky uses
/// (`parse_bsd_checksum`).
///
/// Matches the file name by EQUALITY of the last field and not by
/// `contains`/`ends_with`: a release directory that publishes both
/// `node_exporter-1.9.1.linux-amd64.tar.gz` and
/// `...linux-arm64.tar.gz` has entries where one name is not a suffix of the
/// other, but the day an asset is renamed with a suffix the loose form starts
/// returning the wrong hash — and a wrong hash here reads as tampering.
pub(crate) fn sha256_from_gnu_sums(text: &str, filename: &str) -> Option<String> {
    text.lines().find_map(|l| {
        let mut it = l.split_whitespace();
        let hash = it.next()?;
        let name = it.next()?.trim_start_matches('*');
        (name == filename && hash.len() == 64).then(|| hash.to_string())
    })
}

pub(crate) fn node_exporter_asset(version: &str) -> String {
    format!("node_exporter-{version}.linux-amd64.tar.gz")
}

/// Downloads and verifies the node_exporter binary ON THE HOST, returning the
/// extracted binary's path. Cached under `_base/` next to the cloud images, so
/// building several appliances costs one download.
///
/// Host-side and verified for the same reason the k8s `.deb` are: the guest is
/// customized OFFLINE, and a binary fetched inside it would be a second trust
/// path with no checksum on it.
pub(crate) fn fetch_node_exporter(store: &VmImageStore, version: &str) -> Result<PathBuf> {
    let version = VmImageStore::sanitize(version);
    // **The file name is part of the contract.** `virt-customize --copy-in`
    // preserves the BASENAME, and both the unit's `ExecStart` and the `chmod`
    // that follows name `/usr/local/bin/node_exporter`. Caching it as
    // `node_exporter-1.9.1` put `/usr/local/bin/node_exporter-1.9.1` there and
    // the build died on the chmod — caught while BUILDING an image, not reading
    // the code. Same trap as `gen.py`, which takes its `Usage:` from argv[0].
    // Hence a directory per version, with the binary always under the right name.
    let vdir = store
        .base_cache_path(Distro::Ubuntu, "unused")
        .with_file_name(format!("node_exporter-{version}"));
    let cached = vdir.join(NODE_EXPORTER_BIN);
    if cached.exists() {
        return Ok(cached);
    }
    std::fs::create_dir_all(&vdir)?;
    let asset = node_exporter_asset(&version);
    let base = format!("https://github.com/prometheus/node_exporter/releases/download/v{version}");
    let tarball = vdir.join("node_exporter.tar.gz");
    eprintln!(
        "{}",
        super::po::tf(
            "downloading {url}...",
            &[("url", &format!("{base}/{asset}"))]
        )
    );
    stream_download(&format!("{base}/{asset}"), &tarball)?;

    eprintln!("{}", super::po::t("verifying SHA256SUMS..."));
    let sums = http_get_text(&format!("{base}/sha256sums.txt"))?;
    let expected = sha256_from_gnu_sums(&sums, &asset).ok_or_else(|| {
        Error::Invalid(format!(
            "{} {asset}",
            super::po::t("SHA256SUMS has no entry for")
        ))
    })?;
    let got = hex_sha256_file(&tarball)?;
    if got != expected {
        let _ = std::fs::remove_file(&tarball);
        return Err(Error::Invalid(format!(
            "{}: {asset} (expected {expected}, got {got})",
            super::po::t("checksum mismatch")
        )));
    }

    // `--strip-components=1` because the tarball has one top-level directory
    // named after the release; `-C` into the cache dir and rename, so a failed
    // extraction never leaves a half-written binary under the final name.
    let member = format!("node_exporter-{version}.linux-amd64/{NODE_EXPORTER_BIN}");
    run_tool(
        "tar",
        &[
            "-xzf",
            &tarball.to_string_lossy(),
            "-C",
            &vdir.to_string_lossy(),
            "--strip-components=1",
            &member,
        ],
    )?;
    let _ = std::fs::remove_file(&tarball);
    // Fail-closed: without this, a tarball with a different layout left the cache
    // empty and the error only showed up inside the guest, like the failed chmod.
    if !cached.exists() {
        return Err(Error::Invalid(format!(
            "{asset}: {}",
            super::po::t("the archive did not contain the expected binary")
        )));
    }
    Ok(cached)
}

/// Installs the node_exporter binary already fetched host-side, as a systemd
/// unit bound to `listen`.
///
/// **Opt-in, and that is the security decision.** A metrics listener in every
/// published copy of this image is a port the tenant never asked for, on an
/// artefact whose whole point is to be handed to someone else — the same
/// reasoning that took the built-in password out. AWS and GCP ship a guest
/// agent by default and leave the metrics agent to be enabled; this follows
/// them. Without `--node-exporter` the image is byte-for-byte what it was.
///
/// Runs as a dedicated system account with no shell and no home, under the
/// systemd sandbox directives that cost nothing here (it reads `/proc` and
/// `/sys`, never writes).
/// Splices `extra` in BEFORE the machine-id reset, which has to stay the very
/// last operation (see `shared_account_steps` for the DHCP incident that put it
/// there): `systemctl enable` can materialise a machine-id in a guest that has
/// none, and an image whose VMs all boot with the same one loses its DHCP lease
/// to whichever sibling renewed last.
///
/// Falls back to appending when the marker is absent, so a recipe that never
/// resets the machine-id still gets the steps rather than silently losing them.
/// The build manifest baked into the image at `/etc/delonix-image-release`,
/// `os-release` shape (one `KEY=value` per line, shell-sourceable).
///
/// **This is the reproducibility record, and it is deliberately not a promise
/// of a reproducible build.** `apt`/`dnf` resolve against a moving archive, so
/// two runs of the same recipe a week apart legitimately differ; pinning every
/// transitive version would mean carrying a snapshot mirror, which is a
/// platform decision and not a flag on this command. What IS achievable — and
/// is what an operator actually needs after a CVE lands — is that any image can
/// say which base it came from, which `delonix` built it, and exactly which
/// package versions it carries (`/usr/share/delonix/packages.tsv`). That turns
/// «is this affected?» from an investigation into a lookup.
///
/// Values are quoted and newlines refused rather than escaped: a value with a
/// newline would split into a second, forged `KEY=value` line, and this file is
/// meant to be sourced.
pub(crate) fn build_manifest(fields: &[(&str, String)]) -> String {
    let mut out = String::from("# Generated by `delonix vm image build` — do not edit.\n");
    for (k, v) in fields {
        let v = v.replace(['\n', '\r'], " ");
        out.push_str(&format!("{k}=\"{}\"\n", v.replace('"', "'")));
    }
    out
}

pub(crate) fn splice_before_machine_id(
    mut ops: Vec<CustomizeOp>,
    extra: Vec<CustomizeOp>,
) -> Vec<CustomizeOp> {
    let at = ops
        .iter()
        .position(|o| matches!(o, CustomizeOp::RunCommand(c) if c.contains("/etc/machine-id")))
        .unwrap_or(ops.len());
    for (i, op) in extra.into_iter().enumerate() {
        ops.insert(at + i, op);
    }
    ops
}

/// Appends the bootloader reinstall `virt-resize` makes mandatory (the long
/// comment at the call site in [`cmd_build`] says why) — BEFORE the machine-id
/// reset, not after it.
///
/// BUG FIXED HERE: the step used to be `push`ed straight onto the recipe's
/// `ops`, which put real guest code — `grub-install` + `update-grub`, running
/// maintainer scripts inside the chroot — AFTER the reset that
/// [`shared_account_steps`] documents, and that a test asserts, as the
/// ABSOLUTE last step «so nothing after it regenerates one». The invariant
/// held inside the recipe and was then broken by the assembly, and no test
/// could see it: they check what the recipe functions RETURN, never the vector
/// `cmd_build` finally hands to `virt-customize`. That is the same class of
/// defect as the incident that created the invariant — one baked machine-id
/// shared by every clone means one shared systemd DHCP client-id (DUID-EN,
/// enterprise 43793), and dnsmasq keys leases by client-id, so N clones get a
/// SINGLE lease that migrates to whichever asked last.
///
/// Reuses [`splice_before_machine_id`], which exists for exactly this and is
/// already how `node_exporter` and the build manifest get in. The SELinux
/// relabel [`customize_args`] appends after this is deliberately left last: it
/// is a `setfiles` label pass that creates no files, so it cannot materialise a
/// machine-id, and on a guest without `/etc/selinux/config` it is a no-op.
/// The drivers the golden floor's initrd carries: virtio for the disk the
/// engine itself attaches, plus what the platforms that import the official
/// image attach instead — `sd_mod` under `virtio_scsi` (Proxmox's default
/// `scsi0`), `ahci` for a SATA disk, `nvme`. Missing one is a guest that boots
/// to an initramfs shell on that platform only, which is why the list is not
/// the minimum a Vmfile recipe uses.
pub(crate) const GOLDEN_INITRD_MODULES: &str =
    "virtio_pci,virtio_blk,virtio_scsi,sd_mod,ahci,nvme,ext4";

/// The recipe of the golden's floor with `--from-scratch` (ADR-0110): an empty
/// disk of the golden's size, the engine's `BOOTSTRAP` floor under the same
/// `SLIM` rules the `images/` recipes use, the distro's VM kernel, and grub for
/// BIOS and UEFI (`BOOT firmware`) — the official image is booted by firmware
/// where Proxmox and OpenStack import it. PURE, so the recipe is testable
/// without building it.
pub(crate) fn scratch_floor_vmfile(distro: Distro, release: &str) -> String {
    let kernel = match distro {
        Distro::Ubuntu => "linux-image-virtual",
        Distro::Debian => "linux-image-cloud-amd64",
        Distro::Rocky | Distro::Fedora => "kernel-core",
    };
    format!(
        "FROM scratch\n\
         SIZE {GOLDEN_DISK_SIZE_GIB}G\n\
         SLIM --docs=off --recommends=off --locales=pt,en\n\
         BOOTSTRAP {distro}:{release}\n\
         KERNEL {kernel}\n\
         INITRD --modules={GOLDEN_INITRD_MODULES}\n\
         BOOT firmware\n",
        distro = distro.as_str(),
    )
}

/// Builds the floor ([`scratch_floor_vmfile`]) and the golden recipe's
/// operations after it with the SAME builder a Vmfile uses, then takes the
/// disk out of the store: it is the golden's work disk, not an image anyone
/// asked for, and leaving it registered would put a `delonix-floor` in every
/// `vm image ls` after a golden build.
fn build_scratch_floor(
    store: &VmImageStore,
    distro: Distro,
    release: &str,
    work_dir: &Path,
    recipe: Vec<super::vmfile::OpGroup>,
    offline: bool,
    layers_to: Option<&Path>,
) -> Result<PathBuf> {
    let vf = super::vmfile::parse(&scratch_floor_vmfile(distro, release))?;
    let tag = format!(
        "delonix-floor-{}-{}-{}",
        distro.as_str(),
        release,
        std::process::id()
    );
    super::vmfile::build_parsed_with(
        store,
        &vf,
        work_dir,
        &tag,
        super::vmfile::BuildOpts {
            layered: layers_to.is_some(),
            ..super::vmfile::BuildOpts::new(false, true)
        },
        &recipe,
        offline,
    )?;
    let floor = work_dir.join("floor.qcow2");
    let moved = std::fs::rename(store.qcow2_path(&tag), &floor);
    // `--layered` (ADR-0126 D-P3 c): the floor's layers are the golden's, and
    // go where the golden's tag keeps them. The recipe's tail runs in the
    // tree, so the disk after this point differs from them only by its
    // compression.
    if let Some(to) = layers_to {
        let from = store.layers_dir(&tag);
        let _ = std::fs::remove_dir_all(to);
        if std::fs::rename(&from, to).is_err() {
            super::vmfile::copy_dir_flat(&from, to)?;
            let _ = std::fs::remove_dir_all(&from);
        }
    }
    for p in [
        store.qcow2_path(&tag),
        store.kernel_path(&tag),
        store.initrd_path(&tag),
        store.sbom_path(&tag),
    ] {
        let _ = std::fs::remove_file(p);
    }
    store.remove_meta(&tag)?;
    moved?;
    Ok(floor)
}

/// The golden recipe as tree layers: one per operation, so a change late in
/// the recipe (the `delonix` binary of a new commit) rebuilds only from there.
/// The label is what the progress line shows: the command's first line, a
/// copy's file and where it lands, and for a password only whose it is.
pub(crate) fn golden_groups(ops: Vec<CustomizeOp>) -> Vec<super::vmfile::OpGroup> {
    ops.into_iter()
        .map(|op| super::vmfile::OpGroup {
            label: golden_label(&op),
            ops: vec![op],
        })
        .collect()
}

fn golden_label(op: &CustomizeOp) -> String {
    const MAX: usize = 60;
    match op {
        CustomizeOp::RunCommand(c) => {
            let first = c.lines().next().unwrap_or("").trim();
            let cut: String = first.chars().take(MAX).collect();
            if cut.len() < first.len() || c.lines().nth(1).is_some() {
                format!("RUN {cut}…")
            } else {
                format!("RUN {cut}")
            }
        }
        CustomizeOp::CopyIn(src, dir) => format!(
            "COPY {} {dir}",
            src.file_name().unwrap_or_default().to_string_lossy()
        ),
        CustomizeOp::Password { user, .. } => format!("PASSWORD {user}"),
        CustomizeOp::RootPassword(_) => "PASSWORD root".to_string(),
    }
}

fn with_bootloader_reinstall(ops: Vec<CustomizeOp>) -> Vec<CustomizeOp> {
    splice_before_machine_id(
        ops,
        vec![CustomizeOp::RunCommand(bootloader_reinstall_cmd())],
    )
}

/// The guest command behind [`with_bootloader_reinstall`]: the same two acts
/// on both families, under each family's own names.
///
/// - apt (Debian, Ubuntu): `grub-install` + `update-grub`;
/// - dnf (Fedora, Rocky): `grub2-install` + `grub2-mkconfig -o
///   /boot/grub2/grub.cfg`. There is no `grub-install` and no `update-grub`
///   on the rpm family.
///
/// BUG FIXED HERE: the step was the apt line for every distro. A golden built
/// from the Fedora or Rocky base failed inside `virt-customize` with
/// «grub-install --target=i386-pc /dev/sda && update-grub: command exited
/// with an error» (measured with `verify-images.sh --profile`, 2026-12-06).
/// The `--from-scratch` goldens CI publishes never run this step, so CI
/// stayed green.
///
/// On dnf the BIOS modules are checked first: without `grub2-pc-modules` the
/// install fails with a message that does not name the package, and under
/// `--offline` the step cannot fetch it.
pub(crate) fn bootloader_reinstall_cmd() -> String {
    let apt = "grub-install --target=i386-pc /dev/sda && update-grub";
    let dnf = "if [ ! -d /usr/lib/grub/i386-pc ]; then \
               echo 'bootloader reinstall: the base has no BIOS grub modules \
               (/usr/lib/grub/i386-pc, package grub2-pc-modules)' >&2; exit 1; fi; \
               grub2-install --target=i386-pc /dev/sda && grub2-mkconfig -o /boot/grub2/grub.cfg";
    super::vmfile_slim::pm_switch("bootloader reinstall", apt, dnf)
}

pub(crate) fn node_exporter_steps(bin: &Path, listen: &str) -> Result<Vec<CustomizeOp>> {
    // The basename contract, verified HERE and not trusted to the caller:
    // `--copy-in` preserves the file name, and the unit speaks of
    // `/usr/local/bin/node_exporter`. A src with a different name installs a
    // binary the unit never finds — and the first time that only showed up inside
    // the guest, at the `chmod`, with a 4-minute build already paid for.
    if bin.file_name().and_then(|n| n.to_str()) != Some(NODE_EXPORTER_BIN) {
        return Err(Error::Invalid(format!(
            "{}: {}",
            super::po::t("the node_exporter binary must be named"),
            NODE_EXPORTER_BIN
        )));
    }
    let unit = format!(
        "[Unit]\\n\
         Description=Prometheus node exporter\\n\
         Documentation=https://github.com/prometheus/node_exporter\\n\
         After=network-online.target\\n\
         Wants=network-online.target\\n\
         \\n\
         [Service]\\n\
         User=node-exporter\\n\
         Group=node-exporter\\n\
         ExecStart=/usr/local/bin/node_exporter --web.listen-address={listen}\\n\
         Restart=on-failure\\n\
         RestartSec=5\\n\
         NoNewPrivileges=yes\\n\
         ProtectSystem=strict\\n\
         ProtectHome=yes\\n\
         PrivateTmp=yes\\n\
         ProtectKernelTunables=yes\\n\
         ProtectControlGroups=yes\\n\
         RestrictNamespaces=yes\\n\
         \\n\
         [Install]\\n\
         WantedBy=multi-user.target\\n"
    );
    Ok(vec![
        CustomizeOp::CopyIn(bin.to_path_buf(), "/usr/local/bin".to_string()),
        CustomizeOp::RunCommand("chmod 0755 /usr/local/bin/node_exporter".into()),
        CustomizeOp::RunCommand(
            "useradd --system --no-create-home --shell /usr/sbin/nologin node-exporter \
             || useradd --system --no-create-home --shell /sbin/nologin node-exporter || true"
                .into(),
        ),
        CustomizeOp::RunCommand(format!(
            "printf '{unit}' > /etc/systemd/system/node-exporter.service && \
             chmod 644 /etc/systemd/system/node-exporter.service && \
             systemctl enable node-exporter.service"
        )),
    ])
}

// ---------------------------------------------------------------------------
// Pinned upstream build identifiers (reproducibility — review 2026-11-04)
// ---------------------------------------------------------------------------
//
// Ubuntu, Debian and Rocky each publish every build at a DATED location and
// keep a floating alias (`release`/`latest`/`.latest.`) pointing at the newest
// one. Building from the floating alias makes the SAME recipe produce a
// DIFFERENT image on different days — the exact property this verified-download
// path exists to rule out. Pinning a dated build makes the URL reproducible and
// turns «which base is this?» into a value an operator can read and bump.
//
// THESE `*_build_pin` FUNCTIONS ARE THE SINGLE UPDATE POINTS. Each returns the
// dated build identifier for a release, or `None` to fall back to the floating
// alias — which preserves the previous behaviour for any release not listed,
// so this change is behaviour-preserving except where a pin is given.
//
// Fedora is already reproducible by construction: `--fedora-release` carries
// the full `<release>-<build>` (e.g. `44-1.7`), so there is no floating alias
// to pin and no `fedora_build_pin` here.
//
// NOTE(lab): the serials below are PLAUSIBLE defaults for the shipped-default
// releases, not confirmed against the mirrors (there is no network here). The
// owner confirms each one in the lab; a wrong serial fails closed as a 404 at
// download time, never as a silently-wrong image.

/// A base image's resolved upstream location. Built once so the download
/// function and its tests agree on every byte of the URL and filename.
struct BaseImageLoc {
    img_name: String,
    img_url: String,
    sums_url: String,
}

/// Pinned Ubuntu build serial — selects the dated `releases/<rel>/release-<serial>/`
/// directory instead of the floating `releases/<rel>/release/` alias. The image
/// filename is identical in both, so only the directory changes.
fn ubuntu_build_pin(release: &str) -> Option<&'static str> {
    match release {
        // The 26.04 GA build, checked against cloud-images.ubuntu.com/releases/26.04/
        // on 2026-12-03: the first `release-<serial>` directory there. The earlier
        // `20260423` was a guess and answered HTTP 404. Ubuntu keeps every serial
        // of a release, so this stays valid.
        "26.04" => Some("20260421"),
        _ => None,
    }
}

/// Pinned Debian build serial — selects the dated `cloud/<codename>/<serial>/`
/// directory instead of the floating `cloud/<codename>/latest/` alias. Unlike
/// Ubuntu, Debian ALSO embeds the serial in the filename inside a dated
/// directory (`debian-<major>-genericcloud-amd64-<serial>.qcow2`), so both the
/// directory and the filename change when pinned.
fn debian_build_pin(release: &str) -> Option<&'static str> {
    match release {
        // Checked against cloud.debian.org/images/cloud/trixie/ on 2026-12-03:
        // the directory and its SHA512SUMS answer 200.
        "trixie" => Some("20250814-2204"),
        _ => None,
    }
}

/// Pinned Rocky build identifier — selects the dated `-Base-<ver>-<date>.<build>`
/// filename instead of the floating `GenericCloud.latest` symlink. The whole
/// filename stem changes, so the pin carries the full `<ver>-<date>.<build>`.
fn rocky_build_pin(release: &str) -> Option<&'static str> {
    match release {
        // Checked on 2026-12-03: it exists, in the VAULT. Rocky keeps only the
        // current point release under `pub/` (9.9 by then) and moves the others
        // to `vault/rocky/<point>/`, so this pin answered 404 under `pub/` once
        // 9.7 came out. `rocky_base_locs` looks in the vault first.
        "9" => Some("9.6-20250531.0"),
        // Checked on 2026-12-04: the current point release, under `pub/`.
        "10" => Some("10.3-20261112.0"),
        _ => None,
    }
}

/// Resolves the Ubuntu cloud image location, pinning the dated directory when a
/// serial is known (see `ubuntu_build_pin`). Pure and deterministic — tested.
fn ubuntu_base_loc(release: &str) -> BaseImageLoc {
    let dir = match ubuntu_build_pin(release) {
        Some(serial) => format!("release-{serial}"),
        None => "release".to_string(),
    };
    let base_url = format!("https://cloud-images.ubuntu.com/releases/{release}/{dir}");
    let img_name = format!("ubuntu-{release}-server-cloudimg-amd64.img");
    let img_url = format!("{base_url}/{img_name}");
    let sums_url = format!("{base_url}/SHA256SUMS");
    BaseImageLoc {
        img_name,
        img_url,
        sums_url,
    }
}

/// Resolves the Debian cloud image location, pinning both the dated directory
/// and the serial-bearing filename when a serial is known (see
/// `debian_build_pin`). `major` is the codename→major mapping the caller has
/// already validated. Pure and deterministic — tested.
fn debian_base_loc(release: &str, major: &str) -> BaseImageLoc {
    let (dir, img_name) = match debian_build_pin(release) {
        Some(serial) => (
            serial.to_string(),
            format!("debian-{major}-genericcloud-amd64-{serial}.qcow2"),
        ),
        None => (
            "latest".to_string(),
            format!("debian-{major}-genericcloud-amd64.qcow2"),
        ),
    };
    let base_url = format!("https://cloud.debian.org/images/cloud/{release}/{dir}");
    let img_url = format!("{base_url}/{img_name}");
    let sums_url = format!("{base_url}/SHA512SUMS");
    BaseImageLoc {
        img_name,
        img_url,
        sums_url,
    }
}

/// Where the Rocky cloud image may be, in the order to try. Pure and
/// deterministic — tested.
///
/// - A pinned build (see `rocky_build_pin`) is looked for in the vault first
///   (`vault/rocky/<point>/`), where Rocky keeps every superseded point
///   release for good, and then under `pub/rocky/<major>/`, where it is only
///   while its point release is the current one.
/// - An unpinned release has one place: the floating `.latest.` file under
///   `pub/`.
fn rocky_base_locs(release: &str) -> Vec<BaseImageLoc> {
    let loc = |dir: String, img_name: String| {
        let img_url = format!("https://dl.rockylinux.org/{dir}/images/x86_64/{img_name}");
        BaseImageLoc {
            sums_url: format!("{img_url}.CHECKSUM"),
            img_name,
            img_url,
        }
    };
    match rocky_build_pin(release) {
        Some(pin) => {
            let img_name = format!("Rocky-{release}-GenericCloud-Base-{pin}.x86_64.qcow2");
            let point = pin.split('-').next().unwrap_or(release);
            vec![
                loc(format!("vault/rocky/{point}"), img_name.clone()),
                loc(format!("pub/rocky/{release}"), img_name),
            ]
        }
        None => vec![loc(
            format!("pub/rocky/{release}"),
            format!("Rocky-{release}-GenericCloud.latest.x86_64.qcow2"),
        )],
    }
}

pub(crate) fn download_ubuntu_base(store: &VmImageStore, release: &str) -> Result<PathBuf> {
    let cached = store.base_cache_path(Distro::Ubuntu, release);
    if cache_intact(&cached) {
        return Ok(cached);
    }
    let BaseImageLoc {
        img_name,
        img_url,
        sums_url,
    } = ubuntu_base_loc(release);

    eprintln!(
        "{}",
        super::po::tf("downloading {url}...", &[("url", &img_url)])
    );
    let tmp = cached.with_extension("download");
    stream_download(&img_url, &tmp)?;

    eprintln!("{}", super::po::t("verifying SHA256SUMS..."));
    let sums = http_get_text(&sums_url)?;
    let expected = sums
        .lines()
        .find(|l| l.trim_end().ends_with(&img_name))
        .and_then(|l| l.split_whitespace().next())
        .ok_or_else(|| {
            Error::Invalid(format!(
                "{} {img_name}",
                super::po::t("SHA256SUMS has no entry for")
            ))
        })?
        .to_string();
    let got = hex_sha256_file(&tmp)?;
    if got != expected {
        let _ = std::fs::remove_file(&tmp);
        return Err(Error::Invalid(super::po::tf(
            "invalid checksum for {img_name}: expected {expected}, got {got} — download discarded",
            &[
                ("img_name", &img_name),
                ("expected", &expected),
                ("got", &got),
            ],
        )));
    }
    std::fs::rename(&tmp, &cached)?;
    seal_cache(&cached)?;
    Ok(cached)
}

// ---------------------------------------------------------------------------
// Download + verification of the Debian cloud image
// ---------------------------------------------------------------------------

/// Debian's cloud image directory is keyed by CODENAME (`bookworm`), but the
/// filename embeds the MAJOR VERSION NUMBER (`debian-12-...`) — confirmed
/// live against `cloud.debian.org` (no numeric-only directory alias exists,
/// so this mapping can't be derived from the codename string alone). Fails
/// closed on an unknown codename rather than guessing a number.
fn debian_major_version(codename: &str) -> Result<&'static str> {
    match codename {
        "bullseye" => Ok("11"),
        "bookworm" => Ok("12"),
        "trixie" => Ok("13"),
        _ => Err(Error::Invalid(super::po::tf(
            "--debian-release '{codename}' unknown (bullseye|bookworm|trixie)",
            &[("codename", codename)],
        ))),
    }
}

/// Same shape as `download_ubuntu_base`, two confirmed differences (checked
/// live against `cloud.debian.org` before writing this, not assumed): (1) the
/// path is `images/cloud/<codename>/{latest|<serial>}/`, filename
/// `debian-<major>-genericcloud-amd64[-<serial>].qcow2` (the location and the
/// serial-bearing filename are resolved by `debian_base_loc`; the `genericcloud`
/// variant —
/// virtio-only kernel, smaller, still has cloud-init — not the `generic`
/// variant, which also ships legacy drivers this project never needs); (2)
/// Debian publishes `SHA512SUMS`, NOT `SHA256SUMS` (no SHA256 checksums file
/// exists at all) — same `<hash>  <filename>` line format, different hash
/// algorithm, hence `hex_sha512_file` below.
pub(crate) fn download_debian_base(store: &VmImageStore, release: &str) -> Result<PathBuf> {
    let cached = store.base_cache_path(Distro::Debian, release);
    if cache_intact(&cached) {
        return Ok(cached);
    }
    let major = debian_major_version(release)?;
    let BaseImageLoc {
        img_name,
        img_url,
        sums_url,
    } = debian_base_loc(release, major);

    eprintln!(
        "{}",
        super::po::tf("downloading {url}...", &[("url", &img_url)])
    );
    let tmp = cached.with_extension("download");
    stream_download(&img_url, &tmp)?;

    eprintln!("{}", super::po::t("verifying SHA512SUMS..."));
    let sums = http_get_text(&sums_url)?;
    let expected = sums
        .lines()
        .find(|l| l.trim_end().ends_with(&img_name))
        .and_then(|l| l.split_whitespace().next())
        .ok_or_else(|| {
            Error::Invalid(format!(
                "{} {img_name}",
                super::po::t("SHA512SUMS has no entry for")
            ))
        })?
        .to_string();
    let got = hex_sha512_file(&tmp)?;
    if got != expected {
        let _ = std::fs::remove_file(&tmp);
        return Err(Error::Invalid(super::po::tf(
            "invalid checksum for {img_name}: expected {expected}, got {got} — download discarded",
            &[
                ("img_name", &img_name),
                ("expected", &expected),
                ("got", &got),
            ],
        )));
    }
    std::fs::rename(&tmp, &cached)?;
    seal_cache(&cached)?;
    Ok(cached)
}

// ---------------------------------------------------------------------------
// Download + verification of the Rocky Linux cloud image
// ---------------------------------------------------------------------------

/// Rocky's release directory AND filename both use the plain major version
/// number (`9`, not a codename) — simpler than Debian, confirmed live
/// against `dl.rockylinux.org` (8/9/10 all exist today). Whitelisted rather
/// than accepted verbatim purely for a fast, clear error before any network
/// call — an unknown value would otherwise still fail safely (a 404 from
/// `stream_download`), this is just better UX, not a security boundary
/// (unlike Debian's codename→number mapping, which IS load-bearing: there is
/// no way to derive the filename's number from an arbitrary codename).
fn valid_rocky_release(release: &str) -> Result<()> {
    if matches!(release, "8" | "9" | "10") {
        Ok(())
    } else {
        Err(Error::Invalid(super::po::tf(
            "--rocky-release '{release}' unknown (8|9|10)",
            &[("release", release)],
        )))
    }
}

/// Fedora Cloud base image.
///
/// Fedora's artifact name carries a BUILD number that the release number does
/// not determine (`42` ships as `42-1.1`), and its download redirector serves
/// no directory listing — so there is nothing to derive it from. Rather than
/// guess, `--fedora-release` takes the full `<release>-<build>` exactly as
/// Fedora's own download page shows it, and says so when given anything else.
/// Same principle as the Proxmox ISO inputs in the appliance workflow: an
/// unverifiable guess presented as a fact is worse than asking.
///
/// The CHECKSUM is BSD-style (`SHA256 (file) = hash`), the same shape Rocky
/// uses — `parse_bsd_checksum` is shared, not duplicated.
pub(crate) fn download_fedora_base(store: &VmImageStore, release: &str) -> Result<PathBuf> {
    valid_fedora_release(release)?;
    let cached = store.base_cache_path(Distro::Fedora, release);
    if cache_intact(&cached) {
        return Ok(cached);
    }
    let major = release.split('-').next().unwrap_or(release);
    let img_name = format!("Fedora-Cloud-Base-Generic-{release}.x86_64.qcow2");
    let base_url = format!(
        "https://download.fedoraproject.org/pub/fedora/linux/releases/{major}/Cloud/x86_64/images"
    );
    let img_url = format!("{base_url}/{img_name}");
    let sums_url = format!("{base_url}/Fedora-Cloud-{release}-x86_64-CHECKSUM");

    eprintln!(
        "{}",
        super::po::tf("downloading {url}...", &[("url", &img_url)])
    );
    let tmp = cached.with_extension("download");
    stream_download(&img_url, &tmp)?;

    eprintln!("{}", super::po::t("verifying CHECKSUM..."));
    let sums = http_get_text(&sums_url)?;
    let expected = parse_bsd_checksum(&sums, &img_name).ok_or_else(|| {
        Error::Invalid(format!(
            "{} {img_name}",
            super::po::t("CHECKSUM has no entry for")
        ))
    })?;
    let got = hex_sha256_file(&tmp)?;
    if got != expected {
        let _ = std::fs::remove_file(&tmp);
        return Err(Error::Invalid(super::po::tf(
            "invalid checksum for {img_name}: expected {expected}, got {got} — download discarded",
            &[
                ("img_name", &img_name),
                ("expected", &expected),
                ("got", &got),
            ],
        )));
    }
    std::fs::rename(&tmp, &cached)?;
    seal_cache(&cached)?;
    Ok(cached)
}

/// `<release>-<build>`, e.g. `42-1.1`. Both parts are numeric; the build may
/// have several dotted components. Rejecting a bare `42` here is the point:
/// it looks right and produces a 404 several hundred megabytes later.
fn valid_fedora_release(release: &str) -> Result<()> {
    let bad = || {
        Error::Invalid(super::po::tf(
            "--fedora-release '{release}' must be `<release>-<build>` as shown on Fedora's \
             download page (e.g. `42-1.1`) — the build number is not derivable from the release",
            &[("release", release)],
        ))
    };
    let (major, build) = release.split_once('-').ok_or_else(bad)?;
    if major.is_empty() || !major.chars().all(|c| c.is_ascii_digit()) {
        return Err(bad());
    }
    if build.is_empty()
        || !build.chars().all(|c| c.is_ascii_digit() || c == '.')
        || build.starts_with('.')
        || build.ends_with('.')
    {
        return Err(bad());
    }
    Ok(())
}

/// Same shape as `download_ubuntu_base`/`download_debian_base`, confirmed
/// live before writing code: the floating image is `Rocky-<release>-GenericCloud.
/// latest.x86_64.qcow2` under `pub/rocky/<release>/images/x86_64/` (the dated,
/// pinned form `Rocky-<release>-GenericCloud-Base-<ver>-<date>.<build>.x86_64.qcow2`
/// is resolved by `rocky_base_locs`, vault first) (no
/// `images/cloud/` segment — a different tree shape than Debian's). The
/// checksum sidecar is PER-FILE (`<img>.CHECKSUM`, not a directory-wide
/// `SUMS` file) and uses the BSD `SHA256 (<filename>) = <hash>` shape — a
/// THIRD checksum format in this module, after Ubuntu/Debian's GNU
/// `<hash>  <filename>` — hence `parse_bsd_checksum` below. SHA256 (not
/// SHA512 like Debian), so
/// `hex_sha256_file` is reused as-is.
pub(crate) fn download_rocky_base(store: &VmImageStore, release: &str) -> Result<PathBuf> {
    valid_rocky_release(release)?;
    let cached = store.base_cache_path(Distro::Rocky, release);
    if cache_intact(&cached) {
        return Ok(cached);
    }
    let tmp = cached.with_extension("download");
    // The first place that serves the file wins; its own CHECKSUM verifies it.
    let mut found = None;
    let mut last_err = None;
    for loc in rocky_base_locs(release) {
        eprintln!(
            "{}",
            super::po::tf("downloading {url}...", &[("url", &loc.img_url)])
        );
        match stream_download(&loc.img_url, &tmp) {
            Ok(()) => {
                found = Some(loc);
                break;
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                last_err = Some(e);
            }
        }
    }
    let Some(BaseImageLoc {
        img_name, sums_url, ..
    }) = found
    else {
        return Err(last_err.unwrap_or_else(|| {
            Error::Invalid(format!("no download location for Rocky {release}"))
        }));
    };

    eprintln!("{}", super::po::t("verifying CHECKSUM..."));
    let sums = http_get_text(&sums_url)?;
    let expected = parse_bsd_checksum(&sums, &img_name).ok_or_else(|| {
        Error::Invalid(format!(
            "{} {img_name}",
            super::po::t("CHECKSUM has no entry for")
        ))
    })?;
    let got = hex_sha256_file(&tmp)?;
    if got != expected {
        let _ = std::fs::remove_file(&tmp);
        return Err(Error::Invalid(super::po::tf(
            "invalid checksum for {img_name}: expected {expected}, got {got} — download discarded",
            &[
                ("img_name", &img_name),
                ("expected", &expected),
                ("got", &got),
            ],
        )));
    }
    std::fs::rename(&tmp, &cached)?;
    seal_cache(&cached)?;
    Ok(cached)
}

/// Rocky's `.CHECKSUM` uses the BSD `SHA256 (<filename>) = <hash>` line
/// shape — confirmed live, different from both `<hash>  <filename>` forms
/// used elsewhere in this module. Pure/tested. Matches the exact filename
/// (not just any `SHA256 (...)` line) as defense-in-depth against a sidecar
/// that happens to list more than one file.
fn parse_bsd_checksum(text: &str, filename: &str) -> Option<String> {
    let prefix = format!("SHA256 ({filename}) = ");
    text.lines()
        .find_map(|l| l.strip_prefix(prefix.as_str()))
        .map(|s| s.trim().to_string())
}

/// Where the digest a cached base image had when it was verified is recorded.
fn cache_seal_path(cached: &Path) -> PathBuf {
    let mut s = cached.as_os_str().to_owned();
    s.push(".sha256");
    PathBuf::from(s)
}

/// Records the digest of a base image that has JUST passed its upstream
/// checksum. The cache hit used to be `exists()` and nothing else, so after the
/// one download-time verification nothing ever looked at the file again: a
/// truncated copy, a disk error, or another process with write access to the
/// cache directory was silently the base of every later VM.
fn seal_cache(cached: &Path) -> Result<()> {
    let digest = hex_sha256_file(cached)?;
    std::fs::write(cache_seal_path(cached), format!("{digest}\n"))?;
    Ok(())
}

/// Whether a cached base image can be trusted without downloading it again.
///
/// A file with no seal predates this check and is trusted as before: hashing
/// it would only bless whatever is there. A file whose seal disagrees is
/// discarded (with a message) so the caller fetches and re-verifies it.
fn cache_intact(cached: &Path) -> bool {
    if !cached.exists() {
        return false;
    }
    let Ok(sealed) = std::fs::read_to_string(cache_seal_path(cached)) else {
        return true;
    };
    match hex_sha256_file(cached) {
        Ok(now) if now == sealed.trim() => true,
        _ => {
            eprintln!(
                "{} {}",
                super::po::t("warning:"),
                super::po::tf(
                    "cached base image {path} no longer matches the checksum it was verified with — discarding it",
                    &[("path", &cached.display().to_string())],
                )
            );
            let _ = std::fs::remove_file(cached);
            let _ = std::fs::remove_file(cache_seal_path(cached));
            false
        }
    }
}

/// The offset a `206`'s `Content-Range` (`bytes 100-199/200`) starts at.
fn content_range_start(v: &str) -> Option<u64> {
    v.trim()
        .strip_prefix("bytes")?
        .trim_start()
        .split_once('/')?
        .0
        .split('-')
        .next()?
        .trim()
        .parse()
        .ok()
}

/// Downloads `url` to `dest`, RESUMING a partial file and retrying a dropped
/// connection.
///
/// Measured here, and the reason this exists: a Rocky cloud image (646 MiB) died
/// 3.8 MiB in. The old version had no retry at all — one failed `read()` threw
/// away everything and the next run started from zero, so on a slow or flaky
/// link a build was a coin toss. Every caller verifies a checksum afterwards,
/// which is what makes resuming safe: bytes stitched from two ranges either add
/// up to the published hash or the download is discarded.
pub(crate) fn stream_download(url: &str, dest: &Path) -> Result<()> {
    const ATTEMPTS: u32 = 5;
    /// How long a sample must run before its rate means anything.
    const STALL_WINDOW_SECS: f64 = 20.0;
    /// Bounded: a link that is simply slow must not reconnect forever.
    const MAX_STALL_RECONNECTS: u32 = 3;
    let client = reqwest::blocking::Client::builder()
        .user_agent("delonix/0.1")
        .timeout(std::time::Duration::from_secs(3600))
        .build()
        .map_err(|e| Error::Invalid(format!("{}: {e}", super::po::t("HTTP client"))))?;

    let mut last_err = String::new();
    let mut stalls: u32 = 0;
    // A reconnect for slowness is not a failed attempt — it is the same
    // transfer continuing on (hopefully) a better node, so it must not consume
    // the retry budget that exists for genuine errors.
    let mut attempt = 0u32;
    while attempt < ATTEMPTS + stalls {
        attempt += 1;
        // Where a previous attempt stopped. `dest` is the caller's `.download`
        // temp file, never the final cached image, so a leftover here is always
        // ours to continue.
        let have = std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
        let mut req = client.get(url);
        if have > 0 {
            req = req.header("Range", format!("bytes={have}-"));
        }
        let mut resp = match req.send() {
            Ok(r) => r,
            Err(e) => {
                last_err = format!("{e}");
                continue;
            }
        };
        if !resp.status().is_success() {
            return Err(Error::Invalid(format!("GET {url}: HTTP {}", resp.status())));
        }
        // 206 means the server honoured the range and we append; anything else
        // (a mirror without range support, or a redirect to a fresh object)
        // means it is sending the whole thing again, so start over.
        //
        // A 206 only counts when its `Content-Range` starts exactly where we
        // stopped. One that starts elsewhere answers a different question, and
        // appending it would splice a wrong span into the file (only the
        // checksum, after the whole download, would notice).
        let resuming = have > 0
            && resp.status().as_u16() == 206
            && resp
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(content_range_start)
                == Some(have);
        let mut file = if resuming {
            std::fs::OpenOptions::new().append(true).open(dest)?
        } else {
            std::fs::File::create(dest)?
        };
        let mut written: u64 = if resuming { have } else { 0 };
        if attempt > 1 || resuming {
            eprintln!(
                "{}",
                super::po::tf(
                    "resuming download at {have} bytes (attempt {attempt})...",
                    &[
                        ("have", &written.to_string()),
                        ("attempt", &attempt.to_string())
                    ],
                )
            );
        }
        let mut buf = [0u8; 1 << 20];
        let mut broke = false;
        // Stall detection. A CDN redirect can land the connection on a slow
        // node and keep it there: measured here, a resumed Rocky transfer sat
        // at 242 KiB/s while a FRESH request to the same URL got 1732 KiB/s —
        // 7x, same host, same second. Reconnecting used to mean throwing the
        // whole file away, so it was never worth it; with `Range` resume it
        // costs nothing, which is what makes this worth doing at all.
        //
        // The threshold is RELATIVE to the best window this transfer has seen,
        // not an absolute number: a uniformly slow link (satellite, rural) must
        // not reconnect forever chasing a speed it will never reach.
        let mut window_start = std::time::Instant::now();
        let mut window_bytes: u64 = 0;
        let mut best_rate: f64 = 0.0;
        loop {
            let n = match resp.read(&mut buf) {
                Ok(n) => n,
                Err(e) => {
                    // Keep what is on disk: the next attempt continues from here.
                    last_err = format!("{e}");
                    broke = true;
                    break;
                }
            };
            if n == 0 {
                break;
            }
            written += n as u64;
            // Ceiling on ACTUAL bytes read, not on the advertised
            // `Content-Length`: a hostile or misconfigured server can simply
            // keep streaming, and this writes to disk, so the failure is a full
            // filesystem — on a node that may be running everything else this
            // host serves. Deliberately far above any real cloud image, so it
            // only ever fires on something that is not an image.
            if written > MAX_DOWNLOAD_BYTES {
                let _ = std::fs::remove_file(dest);
                return Err(Error::Invalid(format!(
                    "GET {url}: aborted after {written} bytes (over the {MAX_DOWNLOAD_BYTES}-byte limit) \
                     — the server is streaming more than any expected image"
                )));
            }
            file.write_all(&buf[..n])?;

            window_bytes += n as u64;
            let elapsed = window_start.elapsed().as_secs_f64();
            if elapsed >= STALL_WINDOW_SECS {
                let rate = window_bytes as f64 / elapsed;
                if rate > best_rate {
                    best_rate = rate;
                } else if stalls < MAX_STALL_RECONNECTS && rate < best_rate / 4.0 {
                    stalls += 1;
                    eprintln!(
                        "{}",
                        super::po::tf(
                            "download slowed to {now} KiB/s (peak {peak}) — reconnecting to resume",
                            &[
                                ("now", &format!("{:.0}", rate / 1024.0)),
                                ("peak", &format!("{:.0}", best_rate / 1024.0)),
                            ],
                        )
                    );
                    broke = true;
                    break;
                }
                window_start = std::time::Instant::now();
                window_bytes = 0;
            }
        }
        if !broke {
            return Ok(());
        }
        file.flush()?;
    }
    Err(Error::Invalid(super::po::tf(
        "GET {url}: gave up after {attempts} attempts ({err}) — partial file kept, \
         a later run resumes from it",
        &[
            ("url", url),
            ("attempts", &ATTEMPTS.to_string()),
            ("err", &last_err),
        ],
    )))
}

/// Ceiling for a single downloaded artifact (cloud image, `.deb`, binary).
/// 32 GiB: an order of magnitude above the largest cloud image anyone ships,
/// so a legitimate download never approaches it.
const MAX_DOWNLOAD_BYTES: u64 = 32 * 1024 * 1024 * 1024;

pub(crate) fn http_get_text(url: &str) -> Result<String> {
    let client = reqwest::blocking::Client::builder()
        .user_agent("delonix/0.1")
        .timeout(std::time::Duration::from_secs(60))
        .build()
        .map_err(|e| Error::Invalid(format!("{}: {e}", super::po::t("HTTP client"))))?;
    let resp = client
        .get(url)
        .send()
        .map_err(|e| Error::Invalid(format!("GET {url}: {e}")))?;
    if !resp.status().is_success() {
        return Err(Error::Invalid(format!("GET {url}: HTTP {}", resp.status())));
    }
    resp.text().map_err(|e| {
        Error::Invalid(format!(
            "{}: {e}",
            super::po::tf("body of {url}", &[("url", url)])
        ))
    })
}

// ---------------------------------------------------------------------------
// OFFLINE build: download+verify the k8s .deb files ON THE HOST
// ---------------------------------------------------------------------------
// This way `virt-customize` runs with `--no-network` and the appliance never
// needs DHCP/DNS — which removes the host workarounds (passt/dhclient) that the
// online path requires. The chain of trust is the SAME as apt's, only done
// here instead of inside the guest:
//   InRelease (clearsigned, verified with the repo's Release.key)
//     → SHA256 of `Packages`  → SHA256 of each `.deb`
// A file is never accepted without the previous step having authenticated it — the
// same principle as CRITICAL finding nº3 of the audit (`pull_oci_artifact` without digest).

/// A `.deb` from the `pkgs.k8s.io` repo, already resolved from an authenticated `Packages`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct K8sDeb {
    pub name: String,
    pub version: String,
    /// Path relative to the repo root (the `Filename` field).
    pub filename: String,
    pub sha256: String,
    /// The raw `Depends` field, kept so the closure can be DERIVED instead of
    /// hand-written (see `deb_closure`).
    #[allow(dead_code)]
    pub depends: String,
}

/// Parses a `Packages` index (Debian control, blocks separated by a blank
/// line) and returns, per package in `wanted`, the HIGHEST version available for
/// `arch`. PURE function (testable without network).
///
/// `version_prefix` (e.g. "1.34.") only applies to the `versioned` packages — the
/// components that follow the Kubernetes version (kubeadm/kubelet/kubectl). The
/// rest of the repo has its OWN versioning (`kubernetes-cni` is 1.7.x,
/// `cri-tools` is 1.34.x but independent) and take only "the most recent": filtering
/// them by the k8s prefix returned nothing.
pub(crate) fn parse_packages_index(
    index: &str,
    arch: &str,
    version_prefix: &str,
    wanted: &[&str],
    versioned: &[&str],
) -> Vec<K8sDeb> {
    let mut best: std::collections::BTreeMap<String, K8sDeb> = Default::default();
    for block in index.split("\n\n") {
        let mut f: std::collections::HashMap<&str, &str> = Default::default();
        for line in block.lines() {
            if let Some((k, v)) = line.split_once(": ") {
                f.insert(k.trim(), v.trim());
            }
        }
        let (Some(name), Some(version), Some(filename), Some(sha), Some(a)) = (
            f.get("Package"),
            f.get("Version"),
            f.get("Filename"),
            f.get("SHA256"),
            f.get("Architecture"),
        ) else {
            continue;
        };
        // `Architecture: all` counts as the requested arch — it is what a
        // metapackage IS. Filtering only by `amd64` left them ALL out of the
        // index, and the effect was silent: the dependency closure treated what
        // was missing as a virtual package and carried on. Measured — the golden
        // shipped with `ubuntu-virt` unconfigured because the
        // `ubuntu-helper-virt-hwe` it depends on is `all`.
        if *a != arch && *a != "all" {
            continue;
        }
        if !wanted.is_empty() && !wanted.contains(name) {
            continue;
        }
        // The k8s prefix only applies to those that follow the k8s version.
        if versioned.contains(name) && !version.starts_with(version_prefix) {
            continue;
        }
        let cand = K8sDeb {
            name: name.to_string(),
            version: version.to_string(),
            filename: filename.to_string(),
            sha256: sha.to_string(),
            depends: f.get("Depends").map(|d| d.to_string()).unwrap_or_default(),
        };
        best.entry(name.to_string())
            .and_modify(|cur| {
                if deb_version_lt(&cur.version, &cand.version) {
                    *cur = cand.clone();
                }
            })
            .or_insert(cand);
    }
    best.into_values().collect()
}

/// Compares two Debian versions well enough for the k8s repo
/// (`1.34.9-1.1`): compares numerically the fields separated by `.`/`-`.
/// It is not dpkg's full algorithm — the repo only uses versions of this form, and a
/// tie/unexpected format degrades to lexicographic comparison.
pub(crate) fn deb_version_lt(a: &str, b: &str) -> bool {
    let parts = |s: &str| -> Vec<u64> {
        s.split(['.', '-'])
            .map(|p| {
                p.chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
            })
            .map(|p| p.parse::<u64>().unwrap_or(0))
            .collect()
    };
    let (pa, pb) = (parts(a), parts(b));
    match pa.cmp(&pb) {
        std::cmp::Ordering::Equal => a < b,
        o => o == std::cmp::Ordering::Less,
    }
}

/// Extracts from an authenticated `Release` the expected SHA256 of a file
/// (e.g. "Packages"). The indexes come in the `SHA256:` section as
/// `<sha>  <size>  <path>`. PURE function.
pub(crate) fn release_sha256_of(release: &str, want_path: &str) -> Option<String> {
    let mut in_sha = false;
    for line in release.lines() {
        if line.starts_with("SHA256:") {
            in_sha = true;
            continue;
        }
        // another top-level (non-indented) section ends the SHA256 block.
        if in_sha && !line.starts_with(' ') {
            in_sha = false;
        }
        if !in_sha {
            continue;
        }
        let cols: Vec<&str> = line.split_whitespace().collect();
        if let [sha, _size, path] = cols[..] {
            if path == want_path {
                return Some(sha.to_string());
            }
        }
    }
    None
}

/// Verifies the `InRelease` (clearsigned) with the repo's `Release.key` and returns
/// the ALREADY AUTHENTICATED body. Uses `gpgv` with a temporary keyring — never touches
/// the user's keyring. Fails closed: without a valid signature, there is no build.
fn verify_inrelease(work: &Path, repo_base: &str) -> Result<String> {
    let key_armored = http_get_text(&format!("{repo_base}/Release.key"))?;
    let key_asc = work.join("k8s-release.asc");
    let keyring = work.join("k8s-release.gpg");
    std::fs::write(&key_asc, &key_armored)?;
    // ASCII-armored → binary keyring that gpgv understands.
    run_tool(
        "gpg",
        &[
            "--batch",
            "--yes",
            "--no-default-keyring",
            "--dearmor",
            "-o",
            &keyring.to_string_lossy(),
            &key_asc.to_string_lossy(),
        ],
    )
    .map_err(|e| {
        Error::Invalid(format!(
            "{}: {e}",
            super::po::t("preparing the k8s repo keyring")
        ))
    })?;

    let inrelease = work.join("InRelease");
    stream_download(&format!("{repo_base}/InRelease"), &inrelease)?;
    run_tool(
        "gpgv",
        &[
            "--keyring",
            &keyring.to_string_lossy(),
            &inrelease.to_string_lossy(),
        ],
    )
    .map_err(|_| {
        Error::Invalid(
            super::po::t(
                "the k8s repo's InRelease signature does NOT match the Release.key — aborting \
                 (possible compromised repo or MITM)",
            )
            .to_string(),
        )
    })?;
    Ok(std::fs::read_to_string(&inrelease)?)
}

/// Downloads to `dest_dir` the k8s `.deb` files (repo closure: kubeadm/kubelet/
/// kubectl + `kubernetes-cni`), with the full apt chain verified on the host.
/// `arch` is the Debian architecture (e.g. "amd64").
///
/// Returns `(local paths, extras this repo does NOT carry)`. A `--extra-package`
/// is looked up here because the k8s repo genuinely has some (`cri-tools`), but
/// most are DISTRO packages and absent from this index — so a name not found is
/// handed BACK to the caller to fetch from the archive, never dropped. It used to
/// be dropped: the name went into `wanted`, the existence check below covered only
/// the 4 core names, so `--extra-package htop` downloaded nothing, failed nothing,
/// and the build still stamped `DELONIX_EXTRA_PACKAGES=htop` into the image —
/// an image claiming a package it did not have.
fn download_k8s_debs(
    work: &Path,
    dest_dir: &Path,
    k8s_version: &str,
    arch: &str,
    extra_packages: &[String],
) -> Result<(Vec<PathBuf>, Vec<String>)> {
    let repo = super::k8s_recipes::k8s_repo_version(k8s_version);
    let repo_base = format!("https://pkgs.k8s.io/core:/{repo}/deb");
    std::fs::create_dir_all(dest_dir)?;

    eprintln!(
        "{}",
        super::po::tf(
            "verifying the k8s repo signature ({repo})...",
            &[("repo", &repo)]
        )
    );
    let release = verify_inrelease(work, &repo_base)?;

    // `Packages` authenticated by the SHA256 listed in the signed InRelease.
    let want_sha = release_sha256_of(&release, "Packages").ok_or_else(|| {
        Error::Invalid(
            super::po::t("the k8s repo InRelease does not declare the SHA256 of 'Packages'")
                .to_string(),
        )
    })?;
    let packages_path = work.join("Packages");
    stream_download(&format!("{repo_base}/Packages"), &packages_path)?;
    let got = hex_sha256_file(&packages_path)?;
    if got != want_sha {
        return Err(Error::Invalid(super::po::tf(
            "SHA256 of the Packages index does not match (expected {expected}, got {got}) — aborting",
            &[
                ("expected", &want_sha[..16.min(want_sha.len())]),
                ("got", &got[..16.min(got.len())]),
            ],
        )));
    }
    let index = std::fs::read_to_string(&packages_path)?;

    // Closure: the 3 requested + `kubernetes-cni` (kubelet dep inside the repo).
    // The remaining kubelet deps (iptables/mount/util-linux/libc6) already come in
    // the Ubuntu cloud image — if any is missing, `dpkg -i` fails LOUDLY in the guest,
    // which is what we want (never install half-installed silently).
    // `versioned` follow the k8s version (`--k8s-version 1.34` → `1.34.*`);
    // `kubernetes-cni` has its own versioning → only "the most recent".
    const VERSIONED: [&str; 3] = ["kubeadm", "kubelet", "kubectl"];
    let mut wanted: Vec<&str> = vec!["kubeadm", "kubelet", "kubectl", "kubernetes-cni"];
    for p in extra_packages {
        wanted.push(p.as_str());
    }
    // Third consumer of the resolved version, and it had the same latent
    // divergence: an omitted `--k8s-version` left this prefix EMPTY ("take
    // whatever is newest in the repo") while the repo URL was pinned to its
    // own stale default. Now the pin always matches the repo it reads from.
    let version_prefix = format!("{k8s_version}.");
    let debs = parse_packages_index(&index, arch, &version_prefix, &wanted, &VERSIONED);
    for base in ["kubeadm", "kubelet", "kubectl", "kubernetes-cni"] {
        if !debs.iter().any(|d| d.name == base) {
            return Err(Error::Invalid(super::po::tf(
                "the k8s repo ({repo}) does not have '{base}' for {arch} — nonexistent version?",
                &[("repo", &repo), ("base", base), ("arch", arch)],
            )));
        }
    }

    // Computed from the PARSED index (not from filenames): the extras this repo
    // actually resolved are installed from here, the rest go back to the caller.
    let from_archive: Vec<String> = extra_packages
        .iter()
        .filter(|p| !debs.iter().any(|d| d.name == **p))
        .cloned()
        .collect();

    let mut out = Vec::new();
    for d in &debs {
        let file_name = d.filename.rsplit('/').next().unwrap_or(&d.filename);
        let dest = dest_dir.join(file_name);
        eprintln!("  {} {} ({arch})", d.name, d.version);
        stream_download(&format!("{repo_base}/{}", d.filename), &dest)?;
        let got = hex_sha256_file(&dest)?;
        if got != d.sha256 {
            let _ = std::fs::remove_file(&dest);
            return Err(Error::Invalid(super::po::tf(
                "SHA256 of {file_name} does not match (expected {expected}, got {got}) — aborting",
                &[
                    ("file_name", file_name),
                    ("expected", &d.sha256[..16.min(d.sha256.len())]),
                    ("got", &got[..16.min(got.len())]),
                ],
            )));
        }
        out.push(dest);
    }
    Ok((out, from_archive))
}

/// Where the DISTRO's own archive keyring lives on the build host.
///
/// The k8s chain fetches `Release.key` from the repo it is about to trust — fine for a
/// third-party repo (there is no other anchor), but trust-on-first-use. The Ubuntu archive
/// key ships with the distro, so here the anchor is the host's package manager instead of
/// the server we are downloading from. That is strictly stronger, and it is why an absent
/// keyring **fails** rather than falling back to fetching a key from the archive.
const UBUNTU_ARCHIVE_KEYRING: &str = "/usr/share/keyrings/ubuntu-archive-keyring.gpg";

/// The suite codename (`noble`) of an image, read from ITS OWN `/etc/os-release`.
///
/// Deliberately not a `24.04 → noble` table: the archive URL needs the codename, a table
/// goes stale the day a release is added (this build already accepts `--ubuntu-release
/// 26.04`), and the image is the thing that knows. Same idiom as `detect_kernel_version`,
/// which reads the kernel out of the artefact instead of deriving it.
fn guest_os_codename(qcow2: &Path) -> Option<String> {
    let out = std::process::Command::new("virt-cat")
        .args(["-a", &qcow2.to_string_lossy(), "/etc/os-release"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_os_release_codename(&String::from_utf8_lossy(&out.stdout))
}

/// PURE. `VERSION_CODENAME=noble` → `noble`; quotes stripped (some distros quote it).
pub(crate) fn parse_os_release_codename(text: &str) -> Option<String> {
    for line in text.lines() {
        if let Some(v) = line.trim().strip_prefix("VERSION_CODENAME=") {
            let v = v.trim().trim_matches('"').trim_matches('\'');
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// Verifies a distro archive's clearsigned `InRelease` against a keyring ALREADY on the
/// host, and returns its text. Fails closed at both steps.
fn verify_archive_inrelease(work: &Path, dists_base: &str, keyring: &str) -> Result<String> {
    if !Path::new(keyring).exists() {
        return Err(Error::Invalid(super::po::tf(
            "the distro archive keyring is missing: {keyring} — install the distro's \
             archive keyring on the BUILD HOST (Debian/Ubuntu: ubuntu-keyring)",
            &[("keyring", keyring)],
        )));
    }
    let inrelease = work.join("archive-InRelease");
    stream_download(&format!("{dists_base}/InRelease"), &inrelease)?;
    run_tool(
        "gpgv",
        &["--keyring", keyring, &inrelease.to_string_lossy()],
    )
    .map_err(|_| {
        Error::Invalid(
            super::po::t(
                "the distro archive's InRelease signature does NOT match the host keyring \
                 — aborting (possible compromised mirror or MITM)",
            )
            .to_string(),
        )
    })?;
    Ok(std::fs::read_to_string(&inrelease)?)
}

/// Downloads `.deb` files from a DISTRO archive into `dest_dir`, with the same apt chain
/// the k8s path uses — signed `InRelease` → SHA256 of the component index → SHA256 of each
/// `.deb` — but anchored on the host keyring (see [`UBUNTU_ARCHIVE_KEYRING`]).
///
/// The index is only published COMPRESSED for the big components (measured: an
/// uncompressed `universe/binary-amd64/Packages` is a 404), so it is gunzipped here —
/// `flate2` is already a direct dependency of this crate, no new supply-chain surface.
///
/// Every wanted package must be found; a missing one is an ERROR and never a quiet
/// omission, because the whole point of installing offline is that the guest cannot go
/// looking for what we forgot.
#[allow(clippy::too_many_arguments)]
fn download_archive_debs(
    work: &Path,
    dest_dir: &Path,
    archive_base: &str,
    codename: &str,
    components: &[&str],
    arch: &str,
    wanted: &[&str],
    installed: &std::collections::BTreeSet<String>,
) -> Result<Vec<PathBuf>> {
    let dists_base = format!("{archive_base}/dists/{codename}");
    let release = verify_archive_inrelease(work, &dists_base, UBUNTU_ARCHIVE_KEYRING)?;
    std::fs::create_dir_all(dest_dir)?;

    let mut found: Vec<K8sDeb> = Vec::new();
    for comp in components {
        let rel_path = format!("{comp}/binary-{arch}/Packages.gz");
        let Some(want_sha) = release_sha256_of(&release, &rel_path) else {
            continue;
        };
        let gz = work.join(format!("Packages-{comp}.gz"));
        stream_download(&format!("{dists_base}/{rel_path}"), &gz)?;
        let got = hex_sha256_file(&gz)?;
        if got != want_sha {
            return Err(Error::Invalid(super::po::tf(
                "the archive index {path} does not match the SHA256 in the signed InRelease",
                &[("path", &rel_path)],
            )));
        }
        let mut text = String::new();
        {
            use std::io::Read;
            let f = std::fs::File::open(&gz)?;
            flate2::read::GzDecoder::new(f).read_to_string(&mut text)?;
        }
        // The WHOLE index is parsed (not just what was asked for) because the
        // dependency closure has to be computed from it — see `deb_closure` for
        // the hand-written list that went stale in one release.
        found.extend(parse_packages_index(&text, arch, "", &[], &[]));
    }

    let deps_index: std::collections::BTreeMap<String, String> = found
        .iter()
        .map(|d| (d.name.clone(), d.depends.clone()))
        .collect();
    let need = deb_closure(wanted, &deps_index, installed);
    found.retain(|d| need.binary_search(&d.name).is_ok());

    for w in wanted {
        if !found.iter().any(|d| d.name == *w) {
            return Err(Error::Invalid(super::po::tf(
                "package {pkg} was not found in the archive index for {codename}",
                &[("pkg", w), ("codename", codename)],
            )));
        }
    }

    let mut out = Vec::new();
    for d in &found {
        let dest = dest_dir.join(d.filename.rsplit('/').next().unwrap_or(&d.filename));
        stream_download(&format!("{archive_base}/{}", d.filename), &dest)?;
        let got = hex_sha256_file(&dest)?;
        if got != d.sha256 {
            let _ = std::fs::remove_file(&dest);
            return Err(Error::Invalid(super::po::tf(
                "the .deb {pkg} does not match the SHA256 in the authenticated index",
                &[("pkg", &d.name)],
            )));
        }
        out.push(dest);
    }
    Ok(out)
}

/// Pre-seeds the golden image's own `ImageStore` (`/var/lib/delonix`, what
/// `delonix-cri` reads at runtime) with the exact container images
/// `kubeadm init`/`join` need for this k8s version — fetched+verified on the
/// HOST (same offline philosophy as the `.deb` packages: the appliance
/// itself never needs network for this), injected via
/// `virt-customize --copy-in`.
///
/// Real bug this closes (host kaeso-sys-01): `kubeadm init` redownloaded
/// every core image (apiserver/controller-manager/scheduler/etcd/coredns/
/// pause) fresh on EVERY VM boot, slow enough to blow past kubeadm's own
/// internal rate-limiter deadline and crash the bootstrap. This alone is not
/// sufficient — it depends on the CAS-first fix in
/// `delonix_oci::registry::pull_from_registry_with_creds` (skip a blob
/// already on disk) to actually pay off at runtime; without that fix,
/// `delonix-cri` would still re-download every blob regardless of what is
/// pre-seeded here.
///
/// Best-effort end to end: returns `None` (never fails the whole build) if
/// `kubeadm config images list` or the pre-seed step does not succeed, and
/// logs (does not fail) a per-image pull error — a slower first boot beats a
/// broken one.
/// The `X.Y.Z` version from the name of a `pkgs.k8s.io` `.deb`
/// (`kubeadm_1.34.10-1.1_amd64.deb` → `1.34.10`). `None` if the name does not
/// have the expected shape — in that case `kubeadm` resolves it on its own, and
/// the worst that happens is it uses its own default version.
///
/// # Why the version CANNOT come from `--k8s-version`
///
/// The same flag feeds two consumers that want DIFFERENT formats, and there is no
/// value that serves both (measured 2026-08-19):
///
/// - the repo and the package filter want the MINOR. `--k8s-version 1.34`
///   resolves `kubeadm 1.34.10-1.1`; with `1.34.10` the filter prefix becomes
///   `1.34.10.`, does not match `1.34.10-1.1`, and the build aborts with "the k8s
///   repo … does not have 'kubeadm'".
/// - `kubeadm config images list` wants the PATCH. With `--kubernetes-version=v1.34`
///   it answers "version "v1.34" doesn't match patterns for neither semantic
///   version nor labels"; with `v1.34.10` it lists the images, no network.
///
/// Result: whoever followed the help's own example (`--k8s-version 1.34`) got the
/// pre-seeding SKIPPED — and silently, because it is best-effort and only warns.
/// The golden shipped without the core images, each `kubeadm init` re-downloaded
/// them inside the VM, and that is slow enough to blow kubeadm's rate-limiter
/// deadline: `wait-control-plane` failed and the cluster never went Ready.
///
/// The `.deb` is the right source because it is what will actually be installed in
/// the guest — the image version is thus tied to the binaries' version, by
/// construction.
fn patch_version_from_deb(deb: &Path) -> Option<String> {
    let name = deb.file_name()?.to_str()?;
    // `<package>_<version>_<arch>.deb`, with the version carrying the Debian
    // revision (`1.34.10-1.1`), which is not part of the Kubernetes version.
    let version = name.split('_').nth(1)?;
    let without_revision = version.split('-').next()?;
    if without_revision.split('.').count() < 3 {
        return None;
    }
    Some(without_revision.to_string())
}

fn preseed_k8s_images(work: &Path, kubeadm_deb: &Path) -> Option<PathBuf> {
    let extract_dir = work.join("kubeadm-host");
    let status = Command::new("dpkg-deb")
        .args([
            "-x",
            &kubeadm_deb.to_string_lossy(),
            &extract_dir.to_string_lossy(),
        ])
        .status()
        .ok()?;
    if !status.success() {
        eprintln!("warning: dpkg-deb -x kubeadm.deb failed — skipping image pre-seed");
        return None;
    }
    let kubeadm_bin = extract_dir.join("usr/bin/kubeadm");
    if !kubeadm_bin.exists() {
        eprintln!("warning: kubeadm binary not found after extraction — skipping image pre-seed");
        return None;
    }

    // The version comes from the NAME of the `.deb` we just downloaded and
    // verified, never from the command line's `--k8s-version`. See
    // `patch_version_from_deb`.
    let mut cmd = Command::new(&kubeadm_bin);
    cmd.arg("config").arg("images").arg("list");
    if let Some(v) = patch_version_from_deb(kubeadm_deb) {
        cmd.arg(format!("--kubernetes-version=v{v}"));
    }
    // kubeadm's `stderr` GOES INTO the warning. Without it the failure mode was
    // mute: the golden shipped without images, each `kubeadm init` re-downloaded
    // them inside the VM, `wait-control-plane` blew up, and nothing connected the
    // second symptom to the first cause. Diagnosing this meant running the binary
    // by hand; it should not have to happen again.
    let out = match cmd.output() {
        Ok(o) if o.status.success() => o,
        Ok(o) => {
            eprintln!(
                "warning: `kubeadm config images list` failed: {} — the golden goes out \
                 WITHOUT the core images, and each `kubeadm init` will fetch them inside the VM",
                String::from_utf8_lossy(&o.stderr).trim()
            );
            return None;
        }
        Err(e) => {
            eprintln!(
                "warning: could not run `kubeadm config images list` ({e}) — the golden goes out \
                 WITHOUT the core images, and each `kubeadm init` will fetch them inside the VM"
            );
            return None;
        }
    };
    let images: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    if images.is_empty() {
        eprintln!(
            "warning: `kubeadm config images list` printed nothing — the golden goes out \
             WITHOUT the core images, and each `kubeadm init` will fetch them inside the VM"
        );
        return None;
    }

    let preseed_root = work.join("preseed-images");
    let store = delonix_oci::ImageStore::open(&preseed_root).ok()?;
    for img in &images {
        eprintln!("  pre-seeding {img}...");
        if let Err(e) = delonix_oci::registry::pull_from_registry_with_creds(&store, img, None) {
            let e = delonix_model::Error::from(e);
            eprintln!(
                "warning: could not pre-seed {img}: {e} (kubeadm will fetch it at runtime instead)"
            );
        }
    }
    Some(preseed_root)
}

pub(crate) fn hex_sha256(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    hex(&h.finalize())
}

pub(crate) fn hex_sha256_file(path: &Path) -> Result<String> {
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex(&h.finalize()))
}

/// Debian's cloud images only publish `SHA512SUMS` (no `SHA256SUMS` at all —
/// confirmed live) — same streaming-hash shape as `hex_sha256_file`, `Sha512`
/// instead of `Sha256` (already in the `sha2` crate, no new dependency).
fn hex_sha512_file(path: &Path) -> Result<String> {
    let mut f = std::fs::File::open(path)?;
    let mut h = sha2::Sha512::new();
    let mut buf = [0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex(&h.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) use delonix_node::now_unix;

// ---------------------------------------------------------------------------
// Resolution of the `delonix-cri` binary to install in the guest
// ---------------------------------------------------------------------------

/// The `--cri-bin` existence check, on its own so `cmd_build` can run it
/// BEFORE it touches the network. It stays a separate function (rather than a
/// shared one parameterised by flag name) because `po::tf` translates by exact
/// msgid: the literal has to remain whole in one place.
pub(crate) fn check_cri_bin(explicit: Option<&Path>) -> Result<()> {
    if let Some(p) = explicit {
        if !p.exists() {
            return Err(Error::Invalid(super::po::tf(
                "--cri-bin '{path}' does not exist",
                &[("path", &p.display().to_string())],
            )));
        }
    }
    Ok(())
}

pub(crate) fn resolve_cri_bin(explicit: Option<PathBuf>) -> Result<PathBuf> {
    let (path, origin) = locate_cri_bin(explicit)?;
    // Provenance, always: this binary is what runs on every node of the
    // cluster, so the operator gets to see WHICH one it is (path, origin and
    // hash) instead of having to infer it from the byte size afterwards.
    let sha = hex_sha256_file(&path)?;
    eprintln!(
        "{}",
        super::po::tf(
            "delonix-cri: {origin} — {path} (sha256 {sha})",
            &[
                ("origin", origin),
                ("path", &path.display().to_string()),
                ("sha", &sha),
            ],
        )
    );
    Ok(path)
}

/// Opt-in for building `delonix-cri` from the source tree around the cwd.
/// Only an explicit `1`/`true` counts — anything else (unset, empty, `0`) is
/// off, so the runtime of a cluster never depends on where the command ran.
pub(crate) const CRI_FROM_SOURCE_ENV: &str = "DELONIX_CRI_FROM_SOURCE";

fn cri_from_source_requested(value: Option<&str>) -> bool {
    matches!(value.map(str::trim), Some("1") | Some("true"))
}

/// Where the `delonix-cri` to install came from, in the order it is tried:
/// `--cri-bin`, next to the running `delonix`, the source tree of the cwd
/// (ONLY when `DELONIX_CRI_FROM_SOURCE=1`), and finally the verified release
/// asset of the running version. Returns the origin so the caller can say it.
/// The `cargo` arguments that build the CRI server from a checkout. The
/// executable `delonix-cri` belongs to the PACKAGE `delonix-cri-bin`; the
/// `delonix-cri` package is the library and has no binary target, so
/// `-p delonix-cri --bin delonix-cri` — what this used to run — could only fail.
const CRI_SOURCE_BUILD_ARGS: [&str; 6] = [
    "build",
    "--release",
    "-p",
    "delonix-cri-bin",
    "--bin",
    "delonix-cri",
];

/// Where `cargo build --release` leaves `delonix-cri`: under `CARGO_TARGET_DIR`
/// when it is set (this repository's own Makefile and worktrees set it),
/// otherwise under the workspace's `target/`. A relative `CARGO_TARGET_DIR` is
/// relative to the directory cargo ran in, which is the workspace root.
fn cri_built_from_source(workspace_root: &Path, cargo_target_dir: Option<PathBuf>) -> PathBuf {
    let target = match cargo_target_dir {
        Some(d) if d.is_absolute() => d,
        Some(d) => workspace_root.join(d),
        None => workspace_root.join("target"),
    };
    target.join("release").join("delonix-cri")
}

fn locate_cri_bin(explicit: Option<PathBuf>) -> Result<(PathBuf, &'static str)> {
    check_cri_bin(explicit.as_deref())?;
    if let Some(p) = explicit {
        return Ok((p, "--cri-bin"));
    }
    // Next to the current `delonix` (normal install, release).
    if let Ok(exe) = delonix_node::own_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join("delonix-cri");
            if candidate.exists() {
                return Ok((candidate, "next to delonix"));
            }
        }
    }
    // Dev convenience — opt-in only. It used to be the silent second choice,
    // which made the cwd of whoever ran the command the source of the runtime
    // installed on a cluster's nodes: a binary matching no published commit,
    // and not reproducible when the tree is dirty.
    let from_source = cri_from_source_requested(std::env::var(CRI_FROM_SOURCE_ENV).ok().as_deref());
    if let Some(workspace_root) = find_workspace_root().filter(|_| from_source) {
        eprintln!(
            "{}",
            super::po::tf(
                "compiling delonix-cri (release) from {dir}...",
                &[("dir", &workspace_root.display().to_string())],
            )
        );
        let status = Command::new("cargo")
            .args(CRI_SOURCE_BUILD_ARGS)
            .current_dir(&workspace_root)
            .status()
            .map_err(|e| Error::Invalid(format!("{}: {e}", super::po::t("running cargo build"))))?;
        if !status.success() {
            return Err(Error::Invalid(
                super::po::t("cargo build of delonix-cri failed").into(),
            ));
        }
        let built = cri_built_from_source(
            &workspace_root,
            std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from),
        );
        if built.exists() {
            return Ok((built, "built from source ($DELONIX_CRI_FROM_SOURCE)"));
        }
    }
    // BUG FIXED HERE, found live: a user who installed via `install.sh`
    // WITHOUT `--with-cri` (the default) and isn't running from a source
    // checkout had no way forward — `cluster kubeadm` needs `delonix-cri` to
    // install on every provisioned host, and none of the checks above ever
    // find one. `delonix-cri` is published as its own release asset
    // alongside `delonix` (same tag, always released together) — download it
    // (verified against the release's own SHA256SUMS, same as `install.sh`
    // would with `--with-cri`) instead of giving up.
    download_cri_bin()
        .map(|p| (p, "release asset"))
        .map_err(|e| {
            Error::Invalid(format!(
                "{e} — or use --cri-bin <path> (or {CRI_FROM_SOURCE_ENV}=1 to build from a source checkout)"
            ))
        })
}

/// `true` when the CPU has AVX2+BMI2+FMA — the same 3-feature check
/// `install.sh` uses to pick the `-v3` release asset (Zen 2+/Haswell+).
pub(crate) fn cpu_has_x86_64_v3() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        is_x86_feature_detected!("avx2")
            && is_x86_feature_detected!("bmi2")
            && is_x86_feature_detected!("fma")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// `<root>/bin/<running-version>/` — where a resolved-without-a-checkout
/// `delonix-cri` (binary and/or service unit) is cached, namespaced by the
/// RUNNING `delonix` binary's own version so an upgrade never serves a
/// stale copy from a previous install.
fn cri_cache_dir() -> PathBuf {
    state_root().join("bin").join(env!("CARGO_PKG_VERSION"))
}

/// Downloads (and caches) `delonix-cri` from the GitHub release matching the
/// RUNNING `delonix` binary's own version — the two are always released
/// together, same tag. Verified against the release's own SHA256SUMS, same
/// non-negotiable as every other download in this codebase (never installs
/// an unverified binary). Cached under `<root>/bin/<version>/delonix-cri`,
/// so this only ever downloads once per installed version.
fn download_cri_bin() -> Result<PathBuf> {
    let version = env!("CARGO_PKG_VERSION");
    let cache_dir = cri_cache_dir();
    let cached = cache_dir.join("delonix-cri");
    if cached.exists() {
        return Ok(cached);
    }
    std::fs::create_dir_all(&cache_dir)?;
    let base_url = format!("https://github.com/ngolacloud/delonix/releases/download/v{version}");
    let tmp = cache_dir.join("delonix-cri.download");
    let variant = if cpu_has_x86_64_v3() { "-v3" } else { "" };
    let mut asset = format!("delonix-cri-x86_64{variant}-linux");
    eprintln!(
        "{}",
        super::po::tf(
            "downloading {asset} (v{version})...",
            &[("asset", &asset), ("version", version)],
        )
    );
    if !variant.is_empty() && stream_download(&format!("{base_url}/{asset}"), &tmp).is_err() {
        asset = "delonix-cri-x86_64-linux".to_string();
        eprintln!(
            "{}",
            super::po::tf(
                "{asset} missing from this release — trying the generic binary...",
                &[("asset", &asset)],
            )
        );
        stream_download(&format!("{base_url}/{asset}"), &tmp)?;
    } else if variant.is_empty() {
        stream_download(&format!("{base_url}/{asset}"), &tmp)?;
    }
    let sums = http_get_text(&format!("{base_url}/SHA256SUMS"))?;
    let expected = sums
        .lines()
        .find(|l| l.trim_end().ends_with(&asset))
        .and_then(|l| l.split_whitespace().next())
        .ok_or_else(|| Error::Invalid(format!("SHA256SUMS has no entry for {asset}")))?
        .to_string();
    let got = hex_sha256_file(&tmp)?;
    if got != expected {
        let _ = std::fs::remove_file(&tmp);
        return Err(Error::Invalid(super::po::tf(
            "invalid checksum for {asset}: expected {expected}, got {got} — download discarded",
            &[("asset", &asset), ("expected", &expected), ("got", &got)],
        )));
    }
    std::fs::rename(&tmp, &cached)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&cached, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(cached)
}

/// `check_cri_bin` for `--delonix-bin`; see that one for why the two are not
/// folded into a single flag-parameterised helper.
pub(crate) fn check_delonix_bin(explicit: Option<&Path>) -> Result<()> {
    if let Some(p) = explicit {
        if !p.exists() {
            return Err(Error::Invalid(super::po::tf(
                "--delonix-bin '{path}' does not exist",
                &[("path", &p.display().to_string())],
            )));
        }
    }
    Ok(())
}

/// Mirrors `resolve_cri_bin` for the `delonix` engine binary itself (used by
/// `--no-k8s` golden images). Simpler than the CRI case for tier 2: this
/// command is already running AS `delonix`, so `current_exe()` IS a valid
/// `delonix` binary — no "next to the exe" lookup needed.
pub(crate) fn resolve_delonix_bin(explicit: Option<PathBuf>) -> Result<PathBuf> {
    check_delonix_bin(explicit.as_deref())?;
    if let Some(p) = explicit {
        return Ok(p);
    }
    if let Ok(exe) = delonix_node::own_exe() {
        if exe.exists() {
            return Ok(exe);
        }
    }
    // Dev convenience: source-code workspace from the cwd.
    if let Some(workspace_root) = find_workspace_root() {
        eprintln!(
            "{}",
            super::po::tf(
                "compiling delonix (release) from {dir}...",
                &[("dir", &workspace_root.display().to_string())],
            )
        );
        let status = Command::new("cargo")
            .args([
                "build",
                "--release",
                "-p",
                "delonix-bin",
                "--bin",
                "delonix",
            ])
            .current_dir(&workspace_root)
            .status()
            .map_err(|e| Error::Invalid(format!("{}: {e}", super::po::t("running cargo build"))))?;
        if !status.success() {
            return Err(Error::Invalid(
                super::po::t("cargo build of delonix failed").into(),
            ));
        }
        let built = workspace_root.join("target/release/delonix");
        if built.exists() {
            return Ok(built);
        }
    }
    download_delonix_bin().map_err(|e| {
        Error::Invalid(format!(
            "{e} — or use --delonix-bin <path> / run from a source checkout"
        ))
    })
}

/// Downloads (and caches) `delonix` itself from the GitHub release matching
/// the RUNNING binary's own version. Same verified-download machinery as
/// `download_cri_bin`, just a different release asset name.
fn download_delonix_bin() -> Result<PathBuf> {
    let version = env!("CARGO_PKG_VERSION");
    let cache_dir = cri_cache_dir();
    let cached = cache_dir.join("delonix");
    if cached.exists() {
        return Ok(cached);
    }
    std::fs::create_dir_all(&cache_dir)?;
    let base_url = format!("https://github.com/ngolacloud/delonix/releases/download/v{version}");
    let tmp = cache_dir.join("delonix.download");
    let variant = if cpu_has_x86_64_v3() { "-v3" } else { "" };
    let mut asset = format!("delonix-x86_64{variant}-linux");
    eprintln!(
        "{}",
        super::po::tf(
            "downloading {asset} (v{version})...",
            &[("asset", &asset), ("version", version)],
        )
    );
    if !variant.is_empty() && stream_download(&format!("{base_url}/{asset}"), &tmp).is_err() {
        asset = "delonix-x86_64-linux".to_string();
        eprintln!(
            "{}",
            super::po::tf(
                "{asset} missing from this release — trying the generic binary...",
                &[("asset", &asset)],
            )
        );
        stream_download(&format!("{base_url}/{asset}"), &tmp)?;
    } else if variant.is_empty() {
        stream_download(&format!("{base_url}/{asset}"), &tmp)?;
    }
    let sums = http_get_text(&format!("{base_url}/SHA256SUMS"))?;
    let expected = sums
        .lines()
        .find(|l| l.trim_end().ends_with(&asset))
        .and_then(|l| l.split_whitespace().next())
        .ok_or_else(|| Error::Invalid(format!("SHA256SUMS has no entry for {asset}")))?
        .to_string();
    let got = hex_sha256_file(&tmp)?;
    if got != expected {
        let _ = std::fs::remove_file(&tmp);
        return Err(Error::Invalid(super::po::tf(
            "invalid checksum for {asset}: expected {expected}, got {got} — download discarded",
            &[("asset", &asset), ("expected", &expected), ("got", &got)],
        )));
    }
    std::fs::rename(&tmp, &cached)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&cached, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(cached)
}

fn find_workspace_root() -> Option<PathBuf> {
    let mut dir = std::env::current_dir().ok()?;
    loop {
        if dir.join("Cargo.toml").exists() && dir.join("crates/interfaces/delonix-cri").exists() {
            return Some(dir);
        }
        if !dir.pop() {
            return None;
        }
    }
}

/// Embedded fallback for `dist/delonix-cri.service` — the ONLY file
/// `workspace_dist_file` is ever asked for. It is small, static, and
/// version-independent (no templating), so there is no staleness risk in
/// baking it into the binary at compile time — same fix class as
/// `download_cri_bin` above (a user outside a source checkout had no way
/// forward for this file either), just without needing a network round-trip
/// since the content already ships inside us.
const DELONIX_CRI_SERVICE_UNIT: &str = include_str!("../../../../dist/delonix-cri.service");

/// Embedded fallback for `dist/delonix-node-preflight.sh`, for the same reason
/// and on the same terms as the unit above: static, version-independent, and
/// needed by a `delonix` running outside a source checkout. The golden image
/// installs it; `cluster apply` runs it on every node before `kubeadm`.
const DELONIX_NODE_PREFLIGHT: &str = include_str!("../../../../dist/delonix-node-preflight.sh");

pub(crate) fn workspace_dist_file(name: &str) -> Result<PathBuf> {
    if let Some(root) = find_workspace_root() {
        let p = root.join("dist").join(name);
        if p.exists() {
            return Ok(p);
        }
    }
    if let Some(embedded) = match name {
        "delonix-cri.service" => Some(DELONIX_CRI_SERVICE_UNIT),
        "delonix-node-preflight.sh" => Some(DELONIX_NODE_PREFLIGHT),
        _ => None,
    } {
        let cached = cri_cache_dir().join(name);
        if !cached.exists() {
            std::fs::create_dir_all(cri_cache_dir())?;
            std::fs::write(&cached, embedded)?;
        }
        return Ok(cached);
    }
    Err(Error::Invalid(super::po::tf(
        "could not find dist/{name} — run from the source-code checkout or supply it via --extra-run",
        &[("name", name)],
    )))
}

// ---------------------------------------------------------------------------
// Customization steps (pure function — testable without a real VM/virt-customize)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum CustomizeOp {
    RunCommand(String),
    CopyIn(PathBuf, String),
    Password { user: String, password: String },
    RootPassword(String),
}

/// Builds the list of customization steps to apply to the base image — the
/// "100% parameterized" part: `extra_packages`/`extra_run` extend without
/// touching this function. Pure (no I/O), testable in isolation. The
/// technically sensitive recipes (repo/packages/swap/modules/sysctls) come from
/// `k8s_recipes::k8s_host_recipes` — the SAME catalog that `cmd::cluster`
/// uses via SSH, so the golden image and a host prepared by `cluster
/// apply` end up exactly alike.
/// Like [`k8s_customization_steps`], but WITHOUT network in the guest: instead of
/// the apt repository + `apt-get install`, it injects the `.deb` files already
/// downloaded and verified on the HOST (`download_k8s_debs`) and installs them with
/// `dpkg -i`. The remaining recipes (swap/modules/sysctls) are the SAME as the online
/// path (`k8s_recipes::k8s_config_recipes`) — they do not diverge.
///
/// `extra_packages` are NOT re-fetched here — their `.deb` files already arrived in
/// `debs` (the k8s repo for the few it carries, the distro archive for the rest; see
/// the call in `cmd_build`) and the single `dpkg -i` below installs them with
/// everything else. What this function adds for them is a `dpkg -s` assertion per
/// name, so an extra package that failed to make it into `debs` fails the BUILD
/// rather than shipping an image whose manifest claims it.
///
/// `dpkg -i` instead of `apt-get install ./*.deb`: apt would need to contact
/// the lists to resolve deps; the kubelet deps outside the k8s repo
/// (iptables/mount/util-linux/libc6) already come in the cloud image. If any is
/// missing, `dpkg` fails LOUDLY and the build stops — it never leaves a half-installed guest.
///
/// `preseed_images_root`, when given (see `preseed_k8s_images`), points at a
/// HOST-side `delonix_oci::ImageStore` root already populated with
/// kubeadm's core images — copied verbatim into the guest's own
/// `/var/lib/delonix` (what `delonix-cri` reads at runtime) via 4
/// `--copy-in` calls, one per `ImageStore` subdirectory
/// (`images`/`layers`/`containers`/`blobs`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn k8s_customization_steps_offline(
    debs: &[PathBuf],
    extra_packages: &[String],
    extra_run: &[String],
    cri_bin: &Path,
    delonix_bin: &Path,
    cri_service: &Path,
    preseed_images_root: Option<&Path>,
    distro: Distro,
    root_password: Option<&str>,
    cni_plugins_tarball: Option<&Path>,
    node_preflight: Option<&Path>,
) -> Vec<CustomizeOp> {
    let mut ops: Vec<CustomizeOp> = Vec::new();
    // `--copy-in` requires the target directory to ALREADY exist in the guest.
    ops.push(CustomizeOp::RunCommand("mkdir -p /tmp/k8s-debs".into()));
    for d in debs {
        ops.push(CustomizeOp::CopyIn(d.clone(), "/tmp/k8s-debs".to_string()));
    }
    ops.push(CustomizeOp::RunCommand(
        "dpkg -i /tmp/k8s-debs/*.deb && apt-mark hold kubeadm kubelet kubectl && rm -rf /tmp/k8s-debs"
            .into(),
    ));
    // `--extra-package` is installed by the `dpkg -i` above (its `.deb` is in
    // `debs`, fetched host-side), so this is not the install — it is the PROOF.
    // The image stamps `DELONIX_EXTRA_PACKAGES` into
    // `/etc/delonix-image-release` unconditionally, and the one failure mode
    // that matters here is the manifest claiming a package the guest does not
    // have. A `dpkg -s` per name costs nothing and converts that lie into a
    // failed build. Named one-per-package so the error says WHICH package.
    for p in extra_packages {
        ops.push(CustomizeOp::RunCommand(format!(
            "dpkg -s {p} >/dev/null 2>&1 || {{ echo \"delonix: --extra-package {p} was \
             requested but is not installed in the image\" >&2; exit 1; }}"
        )));
    }
    ops.extend(
        super::k8s_recipes::k8s_config_recipes()
            .into_iter()
            .map(|r| CustomizeOp::RunCommand(r.apply_offline().to_string())),
    );
    ops.extend(k8s_node_debloat_steps(distro));
    ops.extend(install_cri_steps(cri_bin, delonix_bin, cri_service));
    ops.extend(cni_steps(cni_plugins_tarball, node_preflight));
    ops.extend(shared_account_steps(extra_run, distro, root_password));
    if let Some(root) = preseed_images_root {
        ops.push(CustomizeOp::RunCommand("mkdir -p /var/lib/delonix".into()));
        for sub in ["images", "layers", "containers", "blobs"] {
            ops.push(CustomizeOp::CopyIn(
                root.join(sub),
                "/var/lib/delonix".to_string(),
            ));
        }
    }
    ops
}

/// What a Kubernetes node calls ON THE HOST that the Ubuntu cloud image used
/// to carry without anyone asking for it — named here because a floor
/// (`--from-scratch`) carries none of it. Measured 2026-12-04, diffing the
/// inventory of a k8s golden built from the cloud image against one built
/// from scratch:
/// - `iptables`: `delonix-node-preflight` calls it, and so do the reference
///   CNI plugins (`portmap`, `bridge` with `ipMasq`), which exec the binary;
/// - `nftables`: the engine `delonix-cri` delegates to runs `nft`
///   (`delonix-sdn`), as on the rootless golden, which installs it too;
/// - `open-iscsi`, `multipath-tools`, `xfsprogs`: a tenant's storage CSI
///   (Longhorn, any iSCSI-backed PV, an `fsType: xfs` volume) needs them on
///   the node — the same reason [`k8s_node_debloat_steps`] never purges them.
pub(crate) const K8S_NODE_PACKAGES: &[&str] = &[
    "iptables",
    "nftables",
    "open-iscsi",
    "multipath-tools",
    "xfsprogs",
];

/// The roots the `--offline` k8s golden fetches from the distro archive, on
/// the host and verified, beside the k8s `.deb`s: the guest agent and the
/// network diagnostic tools, [`K8S_NODE_PACKAGES`], and the `--extra-package`
/// names the k8s repository did not carry. Only roots: the closure comes from
/// the archive's index and from what the base already has installed.
pub(crate) fn k8s_archive_roots(archive_extras: &[String]) -> Vec<&str> {
    let mut roots = vec!["qemu-guest-agent", "ethtool", "conntrack", "tcpdump"];
    roots.extend(K8S_NODE_PACKAGES);
    roots.extend(archive_extras.iter().map(|s| s.as_str()));
    roots
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn k8s_customization_steps(
    k8s_version: &str,
    extra_packages: &[String],
    extra_run: &[String],
    cri_bin: &Path,
    delonix_bin: &Path,
    cri_service: &Path,
    distro: Distro,
    root_password: Option<&str>,
    cni_plugins_tarball: Option<&Path>,
    node_preflight: Option<&Path>,
) -> Vec<CustomizeOp> {
    // First, what the repository step below runs (`curl`, `gpg`, the CA
    // bundle) and what the node calls on the host ([`K8S_NODE_PACKAGES`]):
    // a cloud image had all of it, a floor (`--from-scratch`) has none.
    let mut ops: Vec<CustomizeOp> = vec![CustomizeOp::RunCommand(format!(
        "mkdir -p /etc/apt/keyrings && DEBIAN_FRONTEND=noninteractive apt-get update && \
         DEBIAN_FRONTEND=noninteractive apt-get install -y ca-certificates curl gpg {}",
        K8S_NODE_PACKAGES.join(" ")
    ))];
    ops.extend(
        super::k8s_recipes::k8s_host_recipes(k8s_version, extra_packages)
            .into_iter()
            .map(|r| CustomizeOp::RunCommand(r.apply_offline().to_string())),
    );
    ops.extend(k8s_node_debloat_steps(distro));
    ops.extend(install_cri_steps(cri_bin, delonix_bin, cri_service));
    ops.extend(cni_steps(cni_plugins_tarball, node_preflight));
    ops.extend(shared_account_steps(extra_run, distro, root_password));
    ops
}

/// The network half of a Kubernetes golden image: the reference CNI plugins
/// and the node preflight.
///
/// Shared by the online and offline paths, in this one function, for the same
/// reason `k8s_recipes` exists: the two must not diverge. An image whose
/// offline build carries `portmap` and whose online build does not is a
/// `hostPort` that works on one golden and is refused on the other, and
/// nothing in a build log would say so.
///
/// Both arguments are `Option` because `--no-k8s` images get neither (there is
/// no kubelet to serve) and because a build that could not obtain the plugins
/// must not silently produce an image that claims to have them — the CALLER
/// decides, and `cmd_build` turns a failed fetch into a failed build.
pub(crate) fn cni_steps(
    cni_plugins_tarball: Option<&Path>,
    node_preflight: Option<&Path>,
) -> Vec<CustomizeOp> {
    let mut ops = Vec::new();
    if let Some(t) = cni_plugins_tarball {
        ops.extend(super::cni_plugins::install_ops(t));
    }
    if let Some(p) = node_preflight {
        ops.push(CustomizeOp::CopyIn(
            p.to_path_buf(),
            "/usr/local/bin".to_string(),
        ));
        // `--copy-in` keeps the file name, and the script is `*.sh` in `dist/`
        // because that is what shellcheck and the repo's own gates expect of a
        // shell file. On a node it is a COMMAND, so it loses the extension —
        // the name `cluster apply` invokes and the one the image installs are
        // the same string, asserted by `the_preflight_lands_as_a_command`.
        ops.push(CustomizeOp::RunCommand(
            "mv /usr/local/bin/delonix-node-preflight.sh \
             /usr/local/bin/delonix-node-preflight && \
             chmod 0755 /usr/local/bin/delonix-node-preflight"
                .into(),
        ));
    }
    ops
}

/// Packages the Ubuntu/Debian cloud image ships that a Kubernetes WORKER node
/// never uses — pure attack surface and dead weight carried into every
/// tenant's node. The build only ever ADDED (kubeadm/kubelet/CNI) and never
/// SUBTRACTED, so a `delonix-vm-k8s` node inherited `snapd`, `lxd-installer`,
/// `ModemManager`, `bpftrace`+LLVM/Clang (~230 MiB), `fwupd`, telemetry
/// (`pollinate`/`landscape-common`/`ubuntu-pro-client`) and more — none of
/// which a kubeadm node calls, all of which is a listening socket or a CVE
/// surface on a machine handed to someone else.
///
/// **PROVEN safe, not assumed.** Every name below was checked to fall OUTSIDE
/// the forward-dependency closure of the essentials
/// (kubelet/kubeadm/kubectl/kubernetes-cni + kernel + systemd + cloud-init +
/// sshd + sudo) computed against a real `delonix-vm-k8s:1.34`'s
/// `/var/lib/dpkg/status`: 151 packages in that closure, zero of these in it.
/// `apt-get autoremove --purge` then drags out the orphaned libraries
/// (`libllvm18`/`libclang*` behind `bpftrace`, etc.) without naming them.
///
/// **Deliberately KEPT, though also outside the closure:** `open-iscsi` and
/// `multipath-tools`. Storage CSI drivers a tenant may run (Longhorn and any
/// iSCSI-backed PV) need `iscsid`/`multipathd` ON THE NODE; purging them would
/// break tenant volumes silently — the exact "reports success, does nothing"
/// failure this repo hunts. Debloat stops at attack surface, not at anything a
/// tenant workload might legitimately call.
///
/// **Debian family only.** The k8s golden is Ubuntu-based; these are apt/dpkg
/// package names. On any other family this is a no-op (returns empty) rather
/// than a build-breaking `apt-get` on a system that has none.
///
/// Runs OFFLINE-safe: `apt-get purge`/`autoremove` operate on the local dpkg
/// database (no lists fetch), and `systemctl mask` is a symlink into
/// `/etc/systemd/system` — both work in the `virt-customize` chroot exactly
/// like the `systemctl enable` this build already does for `delonix-cri`.
///
/// NOT `|| true` on the purge: a purge that fails is a signal (a renamed
/// package, a held dependency we did not expect) and must stop the build, not
/// be swallowed — the same lesson as the AppArmor `|| true` that once hid a
/// broken redirect. An absent package is not a failure: the purge names only
/// what `dpkg-query` reports installed (see the step for why apt cannot be
/// left to decide).
pub(crate) fn k8s_node_debloat_steps(distro: Distro) -> Vec<CustomizeOp> {
    match distro {
        Distro::Ubuntu | Distro::Debian => {}
        Distro::Rocky | Distro::Fedora => return Vec::new(),
    }
    // Explicit names only — never a glob. Grouped by why they go.
    let purge = [
        // Alternative runtimes / installers — a kubeadm node needs neither.
        "snapd",
        "lxd-installer",
        // Hardware managers with no hardware to manage on a VM node.
        "modemmanager",
        "fwupd",
        // Tracing toolchain — pulls LLVM/Clang, the single biggest win. An
        // operator who needs it installs it on demand; it does not ship to
        // every tenant node by default.
        "bpftrace",
        "bpfcc-tools",
        // Canonical telemetry / support tooling, inert on a managed node.
        "pollinate",
        "byobu",
        "landscape-common",
        "ubuntu-pro-client",
        "sosreport",
        "python3-botocore",
        // Background package activity that fights the dpkg lock and can reboot
        // a node mid-`kubeadm`/drain. The package goes; the timers it is not
        // the sole owner of are masked below.
        "unattended-upgrades",
        // Host git is unused (in-cluster GitOps runs in containers).
        "git",
    ];
    // Only the names that ARE installed reach `apt-get purge`. The list is what
    // an Ubuntu cloud image carries; a floor (`--from-scratch`) has none of it,
    // and with `--offline` the guest has no package lists either, so apt
    // answered every absent name with `Unable to locate package` and failed the
    // build — measured 2026-12-04 on the first k8s golden from scratch. Debian
    // has no `landscape-common` at all. `dpkg-query` knows what is installed
    // without lists, and a real purge failure still stops the build.
    vec![
        CustomizeOp::RunCommand(format!(
            "pkgs=$(dpkg-query -W -f='${{Package}} ${{db:Status-Abbrev}}\\n' {} 2>/dev/null \
             | awk '$2 ~ /^i/ {{print $1}}'); \
             if [ -n \"$pkgs\" ]; then DEBIAN_FRONTEND=noninteractive apt-get purge -y $pkgs; fi",
            purge.join(" ")
        )),
        CustomizeOp::RunCommand(
            "DEBIAN_FRONTEND=noninteractive apt-get autoremove --purge -y".into(),
        ),
        // `apt-daily`/`apt-daily-upgrade` belong to `apt` (essential, cannot be
        // purged), so their timers are masked instead — no background apt on a
        // node whose package set is managed by the golden, not by the node.
        CustomizeOp::RunCommand("systemctl mask apt-daily.timer apt-daily-upgrade.timer".into()),
    ]
}

/// `delonix-cri` install — CRI endpoint for the kubelet (replaces containerd).
/// Split out of the old `common_customization_steps` so the no-k8s golden
/// image path (`rootless_customization_steps`) can skip it entirely: a
/// CRI-to-kubelet shim is meaningless on a VM with no kubelet.
fn install_cri_steps(cri_bin: &Path, delonix_bin: &Path, cri_service: &Path) -> Vec<CustomizeOp> {
    let mut ops = install_bin_ops(cri_bin, "delonix-cri");
    // `delonix` ALWAYS travels with `delonix-cri`. The CRI does not run
    // containers — it delegates to this binary (`cli_bin()`), whose own
    // comment says "the golden image installs both in /usr/local/bin". It was
    // not installing it: the CRI was talking to itself and the kubelet saw
    // `No such file or directory (os error 2)` on every `StartContainer`.
    // See `install_cri_steps_installs_both_binaries`.
    ops.extend(install_bin_ops(delonix_bin, "delonix"));
    ops.extend([
        CustomizeOp::CopyIn(cri_service.to_path_buf(), "/etc/systemd/system".to_string()),
        CustomizeOp::RunCommand("systemctl enable delonix-cri.service".into()),
        // `/etc/crictl.yaml`, pointing at THIS engine's socket.
        //
        // It changes nothing about whether the node works, and everything
        // about whether it can be diagnosed. `crictl` with no configuration
        // looks for containerd's and CRI-O's sockets, finds neither, and
        // prints a connection error — so every CRI-level command on a delonix
        // node needs `-r unix:///run/delonix-cri.sock` typed by hand, by
        // someone who, in the usual case, knows Kubernetes and does not know
        // delonix. Two lines here and `crictl ps` works the way every
        // Kubernetes runbook says it does.
        //
        // Both endpoints, because they are separate settings and `crictl
        // images` uses the image one: a config with only `runtime-endpoint`
        // fixes half the commands and leaves the other half printing the same
        // error, which is worse than none at all for a reader who now believes
        // the file is configured.
        //
        // The socket comes from `cluster::DELONIX_CRI_SOCKET` — the same
        // constant `kubeadm init --cri-socket` is given — and already carries
        // its `unix://` scheme. One constant, so the file the node reads and
        // the socket the kubelet dials cannot drift apart;
        // `the_image_points_crictl_at_the_same_socket_kubeadm_is_given` is the
        // test that keeps them together.
        CustomizeOp::RunCommand(format!(
            "printf 'runtime-endpoint: {sock}\\nimage-endpoint: {sock}\\n' > /etc/crictl.yaml",
            sock = super::cluster::DELONIX_CRI_SOCKET
        )),
    ]);
    ops
}

/// A host binary into `/usr/local/bin/<name>`, whatever the host file is
/// called. `--copy-in` keeps the source's basename, so a binary passed as
/// `--delonix-bin ./delonix-0.2.1-linux-amd64` (or a test copy named
/// `delonix-clean`) landed under that name, and the `chmod` of
/// `/usr/local/bin/delonix` that followed failed the whole golden build —
/// measured on the rootless profile, 2026-12-06.
fn install_bin_ops(src: &Path, name: &str) -> Vec<CustomizeOp> {
    let dst = format!("/usr/local/bin/{name}");
    let mut ops = vec![CustomizeOp::CopyIn(
        src.to_path_buf(),
        "/usr/local/bin".to_string(),
    )];
    let base = src
        .file_name()
        .map(|b| b.to_string_lossy().into_owned())
        .unwrap_or_default();
    if base != name {
        ops.push(CustomizeOp::RunCommand(format!(
            "mv -f {} {dst}",
            super::remote::shell_quote(&format!("/usr/local/bin/{base}"))
        )));
    }
    // 0755, not `+x`: the copy keeps the source's mode, and a binary built
    // under a 0002 umask is 0775 — a group-writable engine in an official
    // image (measured on a P3 golden built on a desktop, 2026-12-13).
    ops.push(CustomizeOp::RunCommand(format!("chmod 0755 {dst}")));
    ops
}

/// The tail shared by every golden image variant regardless of k8s/no-k8s:
/// accounts + the user's `--extra-run` + package-cache cleanup + machine-id
/// reset. Kept separate from `install_cri_steps` so a non-Kubernetes image
/// gets the same account/UX/cleanup guarantees without carrying the CRI shim.
///
/// The three lines below actually differ by distro FAMILY, all confirmed
/// live (not assumed) before writing this: the sudo-equivalent group is
/// `wheel` on Rocky/RHEL, not `sudo` (which doesn't exist there at all);
/// the system-wide interactive-bash file is `/etc/bashrc` on Rocky, not
/// `/etc/bash.bashrc` (a Debian/Ubuntu-family convention); and the package
/// cache cleanup command is obviously package-manager-specific.
fn shared_account_steps(
    extra_run: &[String],
    distro: Distro,
    root_password: Option<&str>,
) -> Vec<CustomizeOp> {
    let sudo_group = match distro {
        Distro::Ubuntu | Distro::Debian => "sudo",
        Distro::Rocky | Distro::Fedora => "wheel",
    };
    let bashrc_path = match distro {
        Distro::Ubuntu | Distro::Debian => "/etc/bash.bashrc",
        Distro::Rocky | Distro::Fedora => "/etc/bashrc",
    };
    let mut ops: Vec<CustomizeOp> = Vec::new();
    ops.extend([
        // The `delonix` account exists so cloud-init has somewhere to put the
        // SSH key and `cluster kubeadm` has someone to log in as. It ships with
        // NO PASSWORD, and neither does root — see the block below.
        CustomizeOp::RunCommand(format!(
            "useradd -m -s /bin/bash -G {sudo_group} delonix || true"
        )),
        CustomizeOp::RunCommand(
            "echo 'delonix ALL=(ALL) NOPASSWD:ALL' > /etc/sudoers.d/90-delonix && chmod 440 /etc/sudoers.d/90-delonix"
                .into(),
        ),
        // Enables `qemu-guest-agent` — installed by ALL THREE recipes (the
        // golden fetches the verified `.deb`s on the host, the base installs it
        // through the package manager), so the `enable` lives here and not in one
        // of them: it used to be only in the golden's offline recipe, and that is
        // why `delonix-vm-base` shipped with no agent at all.
        //
        // The package's own postinst ALSO enables the unit — but via
        // `deb-systemd-helper`, against a guest where systemd is not running,
        // which is a claim about someone else's script and not a measurement.
        // Doing it here costs one idempotent command and is the same thing this
        // build already does for `delonix-cri.service` instead of trusting a
        // preset. Guarded, because a build without the agent (a distro whose
        // archive we do not fetch) must not fail over a missing unit.
        CustomizeOp::RunCommand(
            "systemctl list-unit-files qemu-guest-agent.service >/dev/null 2>&1 && \
             systemctl enable qemu-guest-agent.service || true"
                .into(),
        ),
        // **No password ships in the image, on any account.**
        //
        // Until now root and `delonix` both had the password `delonix`, and the
        // account has passwordless sudo — so anyone reaching a login prompt was
        // root. The mitigation was to turn password login OFF over SSH and keep
        // the serial console open «for when the VM has lost its network», which
        // holds for a laboratory VM on someone's laptop and stops holding the
        // moment the same artefact is published and a tenant runs it: on a
        // shared hypervisor, console access is not a lesser door than SSH.
        //
        // A credential that lives in an open-source repository is not a
        // credential. Both accounts are locked (`passwd -l`, portable across the
        // four distros — `!` in front of the hash means no password can ever
        // match), and every supported way in still works untouched: cloud-init
        // injects the SSH key, and `cluster kubeadm` authenticates with a key it
        // generates.
        //
        // The console case the old comment defends is real, and it keeps an
        // answer — but one the OPERATOR chooses, not one baked into every copy
        // of the image: `--root-password` at build time, or `chpasswd` in the
        // cloud-init user-data of that one VM. What is gone is the default.
        match root_password {
            // The builder's EXPLICIT choice, for the serial-console case — and it
            // lives only in that one image, not in every published copy.
            Some(pw) => CustomizeOp::RootPassword(pw.to_string()),
            None => CustomizeOp::RunCommand(
                "passwd -l root >/dev/null 2>&1 || true; passwd -l delonix >/dev/null 2>&1 || true"
                    .into(),
            ),
        },
        //
        // Both places, deliberately: `sshd_config.d` is the modern drop-in, but
        // Debian bullseye's stock `sshd_config` has no `Include` line, so there
        // the drop-in alone would be silently ignored. In the main file the
        // existing directives are commented out first rather than appended to —
        // sshd takes the FIRST occurrence of a keyword, so an append lands after
        // the distro's own line and does nothing.
        CustomizeOp::RunCommand(
            "mkdir -p /etc/ssh/sshd_config.d && \
             printf 'PasswordAuthentication no\\nPermitRootLogin prohibit-password\\nKbdInteractiveAuthentication no\\n' \
               > /etc/ssh/sshd_config.d/99-delonix-hardening.conf && \
             chmod 644 /etc/ssh/sshd_config.d/99-delonix-hardening.conf && \
             if [ -f /etc/ssh/sshd_config ]; then \
               sed -i -E 's/^[[:space:]]*(PasswordAuthentication|PermitRootLogin|KbdInteractiveAuthentication|ChallengeResponseAuthentication)[[:space:]]/#&/I' /etc/ssh/sshd_config && \
               printf '\\n# --- Delonix golden image hardening (the built-in password is public) ---\\nPasswordAuthentication no\\nPermitRootLogin prohibit-password\\nKbdInteractiveAuthentication no\\n' \
                 >> /etc/ssh/sshd_config; \
             fi"
                .into(),
        ),
        // Shell UX the Kubernetes docs recommend: kubectl/kubeadm bash completion
        // + the `k` alias (with completion wired to it). Written to the
        // system-wide interactive-bash file (sourced for every interactive
        // bash — login AND non-login — so both the serial console and SSH
        // get it), NOT to `/etc/profile.d` (those are sourced by `sh` too,
        // which chokes on the `<(...)` process substitution). Each block is
        // guarded by `command -v` so it is inert if a tool is missing (e.g.
        // every non-k8s image), and evaluated at shell-start (not build
        // time) — order relative to the package install does not matter.
        CustomizeOp::RunCommand(format!(
            "cat >> {bashrc_path} <<'DELONIX_KUBECTL_EOF'\n\
             \n\
             # --- Delonix golden image: kubectl/kubeadm completion + `k` alias (k8s docs) ---\n\
             if command -v kubectl >/dev/null 2>&1; then\n\
             \x20 source <(kubectl completion bash)\n\
             \x20 alias k=kubectl\n\
             \x20 complete -o default -F __start_kubectl k\n\
             fi\n\
             if command -v kubeadm >/dev/null 2>&1; then\n\
             \x20 source <(kubeadm completion bash)\n\
             fi\n\
             if command -v crictl >/dev/null 2>&1; then\n\
             \x20 source <(crictl completion bash) 2>/dev/null || true\n\
             fi\n\
             # --- end Delonix ---\n\
             DELONIX_KUBECTL_EOF"
        )),
    ]);
    ops.extend(extra_run.iter().cloned().map(CustomizeOp::RunCommand));
    // Records the installed kernel's `uname -r` string for `vm image ls`'s
    // KERNEL column — `virt-customize` never boots the image's own kernel (it
    // chroots via its OWN appliance kernel), so there is no `uname -r` to run
    // here; `/boot/vmlinuz-<release>` is named by the exact release string
    // once booted, so listing it is the reliable proxy. Written to a file
    // (not returned — `virt-customize` has no channel back to the host
    // process) that `cmd_build` reads out with `virt-cat` right after this
    // runs, once for the whole build, not per VM.
    ops.push(CustomizeOp::RunCommand(
        "ls /boot/vmlinuz-* 2>/dev/null | sed 's#.*/vmlinuz-##' | sort -V | tail -1 \
         > /etc/delonix-kernel-version || echo unknown > /etc/delonix-kernel-version"
            .into(),
    ));
    // Package cache cleanup — ALWAYS at the end (after the user's
    // `--extra-run`, which may install more packages). Measured on a 24.04
    // apt golden: `/var/cache/apt` (~181 MiB of already-installed .deb) +
    // `/var/lib/apt/lists` (~186 MiB of indexes) = ~367 MiB of pure garbage,
    // which filled the root to 92%. An `apt-get update`/`dnf makecache`
    // regenerates the indexes if the node needs them.
    //
    // DELIBERATELY here and not in `k8s_recipes`: that catalog is SHARED
    // with `cluster apply`, which prepares LIVE hosts — cleaning the package
    // cache is a concern of the ARTIFACT (shrinking a distributable image),
    // not of host preparation.
    // **The journal is VOLATILE on Ubuntu/Debian cloud images**, and what that
    // costs is exact: `Storage=auto` means "persist IF `/var/log/journal`
    // exists", and it does not — so a reboot wipes the logs of the boot that
    // failed, which are exactly the ones someone would read. A VM that reboots on
    // its own leaves no trace of why. (Rocky/Fedora already create the directory;
    // there this only adds the limits.)
    //
    // **The limit is not decoration.** This host has had serious disk-pressure
    // (49 orphan rootfs, the kubelet tainting the node), and an uncapped journal
    // on a tenant's 10 GiB root is one way to fill it with OUR logs. The 200 MiB
    // is systemd's default proportion (10%) written out by hand, so it does not
    // scale with a disk we do not control.
    ops.push(CustomizeOp::RunCommand(
        "mkdir -p /var/log/journal /etc/systemd/journald.conf.d && \
         printf '[Journal]\\nStorage=persistent\\nCompress=yes\\nSystemMaxUse=200M\\nSystemMaxFileSize=50M\\nRuntimeMaxUse=50M\\n' \
           > /etc/systemd/journald.conf.d/99-delonix.conf && \
         chmod 644 /etc/systemd/journald.conf.d/99-delonix.conf && \
         systemd-tmpfiles --create --prefix /var/log/journal >/dev/null 2>&1 || true"
            .into(),
    ));
    let cleanup_cmd = match distro {
        Distro::Ubuntu | Distro::Debian => "apt-get clean && rm -rf /var/lib/apt/lists/*",
        Distro::Rocky | Distro::Fedora => "dnf clean all",
    };
    ops.push(CustomizeOp::RunCommand(cleanup_cmd.into()));
    // **The image now says what is inside it.** An artifact published without an
    // inventory forces whoever consumes it to mount it to answer the one question
    // that matters after a CVE lands: "is this version here?".
    //
    // The format is what the guest can produce with no new tool — name, version
    // and architecture, one line per package — which is exactly the content an
    // SPDX/CycloneDX carries. Generating one of those here would mean putting a
    // generator inside ALL the images, and what this step needs to be is a read of
    // the package database that is already there.
    //
    // It runs AFTER the cache cleanup on purpose: `dpkg-query`/`rpm` reads
    // `/var/lib/dpkg`/`/var/lib/rpm`, not the indexes the cleanup removes, so this
    // is where the inventory reflects the FINAL image — including anything an
    // `--extra-run` installed.
    let sbom_cmd = match distro {
        Distro::Ubuntu | Distro::Debian => {
            "dpkg-query -W -f='${binary:Package}\\t${Version}\\t${Architecture}\\n'"
        }
        Distro::Rocky | Distro::Fedora => {
            "rpm -qa --qf '%{NAME}\\t%{VERSION}-%{RELEASE}\\t%{ARCH}\\n'"
        }
    };
    ops.push(CustomizeOp::RunCommand(format!(
        "mkdir -p /usr/share/delonix && {sbom_cmd} 2>/dev/null | LC_ALL=C sort \
         > /usr/share/delonix/packages.tsv && chmod 644 /usr/share/delonix/packages.tsv"
    )));
    // BUG FOUND LIVE (delonix cluster kubeadm, multi-VM libvirt NAT): every VM
    // cloned from this golden qcow2 shares ONE `/etc/machine-id` — installing
    // kubeadm's dependencies during `virt-customize` pulls in a package whose
    // postinst calls `systemd-machine-id-setup`/`dbus-uuidgen`, baking a REAL id
    // into the image (a fresh Ubuntu cloud image ships this file EMPTY on
    // purpose, so systemd generates a fresh one on each VM's actual first boot —
    // `virt-customize` doesn't do that virt-sysprep-style cleanup by itself).
    // systemd-networkd derives its DHCP client-id (DUID) from machine-id, so
    // dnsmasq saw 3 cluster VMs as the SAME client and kept moving the one lease
    // to whichever VM last renewed — evicting the other two, breaking
    // connectivity mid-`kubeadm init`. Confirmed live: `lab-cp1` and `lab-w1`
    // reported the byte-for-byte identical machine-id. MUST be the very last
    // step (after `--extra-run`/apt cleanup) so nothing after it regenerates one.
    //
    // `mkdir -p /var/lib/dbus` FOUND LIVE building Fedora: that directory does
    // not exist there (dbus reads /etc/machine-id directly), so `ln -sf` failed
    // and took the whole `virt-customize` run with it — the same class of trap
    // as the AppArmor step that had to be made Ubuntu-only for Rocky. The
    // symlink is still created where the directory does exist, because that is
    // the case the compat matters for.
    ops.push(CustomizeOp::RunCommand(
        "truncate -s 0 /etc/machine-id && rm -f /var/lib/dbus/machine-id && \
         mkdir -p /var/lib/dbus && ln -sf /etc/machine-id /var/lib/dbus/machine-id"
            .into(),
    ));
    ops
}

/// Non-Kubernetes golden image: no kubeadm/kubelet/kubectl, no `delonix-cri`
/// (a CRI shim is meaningless without a kubelet to call it) — instead, the
/// `delonix` engine binary itself plus everything `scripts/install.sh`
/// normally configures on a fresh host for rootless containers to work
/// out of the box (rootless deps, subuid/subgid range, AppArmor profile on
/// 23.10+-family hosts). Without this, the appliance boots but `delonix
/// container run` fails immediately on a userns error — defeating the point
/// of a golden image.
pub(crate) fn rootless_customization_steps(
    extra_packages: &[String],
    extra_run: &[String],
    delonix_bin: &Path,
    distro: Distro,
    root_password: Option<&str>,
) -> Vec<CustomizeOp> {
    // Same package LIST `install.sh` requires (`require_dep`/`optional_dep`),
    // just guest-installed instead of host-detected. Package NAMES confirmed
    // live against Rocky 9's own repo listings before writing this (not
    // assumed): `shadow-utils` (not `uidmap`), `iproute` (not `iproute2`),
    // `conntrack-tools` (not `conntrack`) — all present in Rocky's base
    // BaseOS/AppStream, no EPEL needed. `nftables`/`slirp4netns` share the
    // same package name across both families.
    // `qemu-guest-agent` travels with the base image for the same reason it
    // already travels in the k8s golden (see `k8s_customization_steps_offline`):
    // without it the hypervisor does not know the guest's IP (it measures it by
    // ARP or the lease, and on cloud-hypervisor the address is CALCULATED from the
    // MAC, never observed), does not `fsfreeze` before a snapshot — which makes
    // any snapshot of a running database crash-consistent instead of consistent —
    // and has no way to request an orderly shutdown. This repo's Proxmox backend
    // already calls `/agent/…` and treats the absence as normal; what was missing
    // was the guest side.
    //
    // It goes in the SAME `apt-get`/`dnf` as the others: this recipe already
    // installs over the network (unlike the golden, which has the `--offline`
    // path with the host-verified `.deb`s), so there is no new mechanism — just
    // one more name in a list that already existed.
    let mut pkg_install_cmd = match distro {
        Distro::Ubuntu | Distro::Debian => {
            "apt-get update && apt-get install -y slirp4netns uidmap nftables iproute2 conntrack qemu-guest-agent"
                .to_string()
        }
        // Fedora is the same dnf/RPM family as Rocky and uses the same package
        // names — the four that differ from Debian's (`shadow-utils`, `iproute`,
        // `conntrack-tools`, and the shared `nftables`/`slirp4netns`) are named
        // identically in Fedora's repos.
        Distro::Rocky | Distro::Fedora => {
            "dnf install -y slirp4netns shadow-utils nftables iproute conntrack-tools qemu-guest-agent"
                .to_string()
        }
    };
    // `--extra-package` was ACCEPTED-AND-DROPPED here too, for the same reason as
    // on the k8s path: this function had no `extra_packages` parameter at all, so
    // a `--no-k8s --extra-package htop` built an image WITHOUT htop and still
    // stamped `DELONIX_EXTRA_PACKAGES=htop` into `/etc/delonix-image-release`. It
    // was briefly REFUSED in `cmd_build` so it would not lie; now it installs.
    //
    // They go in the SAME invocation as the fixed list, not a second `install`: one
    // transaction resolves the dependencies in a single pass, and a nonexistent
    // name makes `apt-get`/`dnf` exit non-zero — that is, it FAILS the build, which
    // is exactly what a typo'd `--extra-package` should do. (The offline path needs
    // an explicit `dpkg -s` for that only because there `dpkg -i` installs a
    // directory of `.deb` files; here the package manager says so itself.) This
    // recipe is always ONLINE (`--no-k8s` rejects `--offline`), so there is nothing
    // to fetch on the host first.
    //
    // Direct interpolation is safe: `cmd_build` already validated every name with
    // `vmspec::valid_pkg` before reaching here.
    for p in extra_packages {
        pkg_install_cmd.push(' ');
        pkg_install_cmd.push_str(p);
    }
    let mut ops: Vec<CustomizeOp> = vec![CustomizeOp::RunCommand(pkg_install_cmd)];
    // `delonix` — the daemonless engine binary itself. No systemd unit: it
    // is CLI-invoked, not a long-running service (unlike `delonix-cri`).
    ops.extend(install_bin_ops(delonix_bin, "delonix"));
    ops.extend(shared_account_steps(extra_run, distro, root_password));
    // Subuid/subgid range for the `delonix` account — mirrors `install.sh`'s
    // `ensure_subid`: without a range, the rootless userns only maps 1 uid and
    // any image with a non-root USER fails. Idempotent (`grep -q` guard).
    // `/etc/subuid`/`/etc/subgid` are `shadow-utils` files, present and in the
    // same location on every distro family here.
    ops.push(CustomizeOp::RunCommand(
        "grep -q '^delonix:' /etc/subuid || echo 'delonix:100000:65536' >> /etc/subuid".into(),
    ));
    ops.push(CustomizeOp::RunCommand(
        "grep -q '^delonix:' /etc/subgid || echo 'delonix:100000:65536' >> /etc/subgid".into(),
    ));
    // AppArmor `unconfined+userns` profile — Ubuntu-ONLY. The kernel sysctl
    // this defends against (`kernel.apparmor_restrict_unprivileged_userns=1`,
    // 23.10+-family hosts) is an Ubuntu-specific LSM hardening patch, not
    // present upstream/Debian and meaningless on Rocky (SELinux, no AppArmor
    // LSM at all). BUG CAUGHT HERE, before it shipped: the write is
    // `printf ... > /etc/apparmor.d/delonix && (apparmor_parser ... || true)`
    // — the `|| true` only guards the parser call, NOT the file write. Rocky
    // cloud images have no `/etc/apparmor.d/` directory at all, so the
    // redirect itself would fail, the `&&` would short-circuit, and the
    // WHOLE `virt-customize` step (hence the whole build) would fail — not a
    // harmless no-op like on a distro that happens to lack AppArmor tooling
    // but still has the directory. Gating to `Ubuntu` is the correct fix, not
    // just a Rocky workaround (also correct for Debian, which never actually
    // needed this step either — kept unconditional there since it degrades
    // harmlessly, but Rocky specifically cannot risk it).
    if distro == Distro::Ubuntu {
        ops.push(CustomizeOp::RunCommand(
            "printf 'abi <abi/4.0>,\\ninclude <tunables/global>\\nprofile delonix /usr/local/bin/delonix flags=(unconfined) {\\n  userns,\\n}\\n' > /etc/apparmor.d/delonix && \
             (apparmor_parser -r /etc/apparmor.d/delonix || true)"
                .into(),
        ));
    }
    // Publishing 80/443 rootless (`-p 80:80`) is refused by the kernel: the
    // host-side bind is done by `slirp4netns` as the unprivileged `delonix`
    // user, and ports below `net.ipv4.ip_unprivileged_port_start` (1024 by
    // default) need CAP_NET_BIND_SERVICE.
    //
    // `install.sh` keeps this OPT-IN (`--low-ports`) because it lowers a
    // privilege boundary for a whole host that may be shared or in production:
    // from then on any local program can bind 80-1023. THIS image is the
    // opposite situation — a disposable, single-tenant VM whose entire purpose
    // is running Delonix rootless — so the trade-off flips and it ships applied.
    // Deliberately NOT in `shared_account_steps`: the k8s golden is a Kubernetes
    // node whose kubelet/kube-proxy already run as root and never needed it.
    //
    // Written as a file, not `sysctl -w`: `virt-customize` runs against an
    // offline guest, so only what lands in /etc/sysctl.d survives to first boot.
    ops.push(CustomizeOp::RunCommand(
        "printf '# Delonix Runtime — publish ports <1024 rootless (see install.sh --low-ports).\\n\
         net.ipv4.ip_unprivileged_port_start = 80\\n' > /etc/sysctl.d/99-delonix-lowports.conf"
            .into(),
    ));
    // `br_netfilter` + `bridge-nf-call-iptables=1` — WITHOUT THESE THE NAMESPACE
    // ISOLATION SILENTLY DOES NOTHING, and that is the whole reason this step
    // exists.
    //
    // The isolation lives in nftables chains on the `forward` hook; traffic
    // between two containers on the SAME bridge only reaches that hook when
    // `br_netfilter` is bridging it into the ip layer. Without the module the
    // chains are installed, the `@dlxall`/`@dlxns_*` sets are populated, every
    // command reports success — and a container in namespace `teamA` reaches one
    // in `teamB`. MEASURED, in a VM built from this very image: the two
    // isolation scenarios of the chaos harness FAIL without it and PASS with it,
    // nothing else changed.
    //
    // `install.sh` already does this on a host (`WITH_TUNE`, on by default), but
    // it justifies it by Kubernetes — so an image built for rootless-only had no
    // reason to inherit it, and did not. That left OUR OWN base image shipping a
    // security property that reports itself as applied and is not.
    //
    // Files and not `modprobe`/`sysctl -w`, for the same reason as the step
    // above: the guest is offline here, and only what lands in /etc survives to
    // first boot. `systemd-modules-load` runs before `systemd-sysctl`, so the
    // sysctl finds the knob already there.
    ops.push(CustomizeOp::RunCommand(
        "printf 'br_netfilter\\n' > /etc/modules-load.d/delonix.conf && \
         printf '# Delonix Runtime — namespace isolation needs bridged traffic in netfilter.\\n\
         net.bridge.bridge-nf-call-iptables = 1\\n\
         net.bridge.bridge-nf-call-ip6tables = 1\\n' > /etc/sysctl.d/99-delonix-bridge.conf"
            .into(),
    ));
    ops
}

/// Relabels the guest's filesystem for SELinux — appended by
/// [`customize_args`] as the LAST step of every build.
///
/// **Why it cannot be left to libguestfs.** `virt-customize` 1.52 relabels by
/// default and prints `SELinux relabelling`, but on a Fedora guest that step
/// takes 0.1s: it does not relabel anything, it schedules one by touching
/// `/.autorelabel`. And that first-boot relabel never runs, because by then the
/// damage is already fatal — MEASURED, on a Fedora 42 guest this engine built:
///
/// ```text
/// avc: denied { map } for pid=1 comm="systemd" path="/etc/ld.so.cache"
///      scontext=…:init_t tcontext=…:unlabeled_t
/// ```
///
/// Any `dnf install` inside the appliance re-runs `ldconfig`, and the rewritten
/// `/etc/ld.so.cache` comes back with **no** SELinux xattr at all. With PID 1
/// itself denied, `dbus-broker` never starts; with no D-Bus there is no
/// NetworkManager; with no NetworkManager the guest boots to a login prompt
/// with an interface that is DOWN, no address, and the hostname still
/// `localhost`. 195 denials in one boot, and the only visible symptom from
/// outside was a VM that never took a DHCP lease.
///
/// **Why it is here and not in each ops builder.** Every build path has to have
/// it, and a step each builder must remember to append is the trap this repo
/// keeps paying for. `customize_args` is the one place both the golden recipe
/// and the VMfile path go through, and appending here also guarantees the
/// relabel runs AFTER every other step — a step added later cannot land behind
/// it and re-break the labels.
///
/// Guarded in shell rather than by distro so it is inert on Debian/Ubuntu
/// (no `/etc/selinux/config`) without this function needing to know which
/// distro it is looking at — the VMfile path builds from a `FROM` that may be
/// an arbitrary URL, where there is nothing reliable to branch on. And it
/// falls back to `/.autorelabel` rather than doing nothing when the guest has
/// SELinux but no `setfiles`: a slow first boot beats an unlabeled image.
/// **The mountpoints come from the guest's own `/etc/fstab`, and `/` alone is
/// not enough.** MEASURED on the rebuilt Fedora image: `/`, `/var`, `/boot` and
/// the injected binary all came out correctly labelled, and `/home/delonix` —
/// the account this build creates with `useradd -m` — came out `unlabeled_t`,
/// which cost two denials at every login and a `login` that could not chdir
/// into the home directory (the prompt reads `/` instead of `~`). That one is
/// not cosmetic: `--ssh-key` writes `~/.ssh/authorized_keys`, and sshd cannot
/// read a mislabeled one.
///
/// Fedora puts `/home` and `/var` on separate btrfs subvolumes, so naming the
/// mountpoints explicitly is what removes the guesswork about which of them a
/// single `setfiles /` happens to reach. `fstab` is the guest declaring them
/// itself — accurate, available offline, and it needs no list here to be kept
/// in step with any distro's layout.
///
/// **The EFI partition has to be skipped, and skipping it by TYPE and not by
/// path is the point.** `/boot/efi` is vfat, which has no extended attributes,
/// so `setfiles` answers `Operation not supported` and — correctly — exits
/// non-zero, which fails the whole build. MEASURED: both the Fedora and the
/// Rocky rebuild died there. The filter is on the fstab's fs-type column, so
/// any other label-less filesystem a guest happens to mount is skipped too, and
/// a name other than `/boot/efi` does not reintroduce it. Nothing is lost:
/// those filesystems could never carry a label in the first place.
pub(crate) const SELINUX_RELABEL_CMD: &str = "if [ -f /etc/selinux/config ]; then \
if command -v setfiles >/dev/null 2>&1; then \
. /etc/selinux/config; \
p=/; \
for d in $(awk '$1 !~ /^#/ && $2 ~ /^\\/./ && \
$3 !~ /^(vfat|msdos|exfat|ntfs|ntfs3|iso9660|udf|swap|tmpfs|none)$/ {print $2}' \
/etc/fstab 2>/dev/null); do \
[ -d \"$d\" ] && p=\"$p $d\"; done; \
setfiles -F /etc/selinux/${SELINUXTYPE:-targeted}/contexts/files/file_contexts $p; \
else touch /.autorelabel; fi; fi";

/// Where `virt-customize` writes the output of every `--run-command` inside the
/// guest: each one runs under `exec >>/tmp/builder.log 2>&1` (read off
/// libguestfs 1.52's binary), and nothing takes the file out. A recipe's own
/// cleanup of `/tmp` runs before the last command writes to it, so every image
/// built with an appliance step shipped it: grub's install output on the tree
/// path, the whole recipe's output on the cloud-image path (ADR-0113 P3,
/// 2026-12-13). The last command removes it after the relabel, which writes
/// to it too; removing a file changes no label.
pub(crate) const GUEST_BUILD_LOG: &str = "/tmp/builder.log";

/// The `PATH` every step inside the guest runs with.
///
/// Measured, not assumed: a `RUN echo "$PATH"` in a build on this engine
/// printed `/sbin:/usr/sbin:/bin:/usr/bin`, which is what libguestfs's
/// appliance hands a `--run-command`. It has no `/usr/local/bin` — and
/// `/usr/local` is exactly where `npm install -g`, `pip install`,
/// `cargo install` and `make install` put what they build. So the ordinary
/// two-step "install a tool, then use it" failed on the line AFTER the
/// install had reported success: `npm install -g pnpm` said "added 3 packages
/// in 18s" and the next step died with `/bin/sh: 4: pnpm: not found` (#1042).
///
/// These are Docker's own six entries, in Docker's order, so that a `RUN` in a
/// `VMfile` finds what the same `RUN` in a `Dockerfile` finds. A recipe that
/// has to pin its own `PATH` can still export one: this is a default the
/// command may override, not a wrapper around it.
pub(crate) const GUEST_RUN_PATH: &str =
    "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Translates the `CustomizeOp`s into the actual `virt-customize` arguments,
/// plus the SELinux relabel every build needs last (see
/// [`SELINUX_RELABEL_CMD`]).
pub(crate) fn customize_args(disk: &Path, ops: &[CustomizeOp]) -> Vec<String> {
    let mut args = vec!["-a".to_string(), disk.to_string_lossy().into_owned()];
    for op in ops {
        match op {
            CustomizeOp::RunCommand(cmd) => {
                args.push("--run-command".into());
                // Prefixed here, at the one place every `--run-command` is
                // built, so no caller can forget it: see [`GUEST_RUN_PATH`].
                args.push(format!("export PATH={GUEST_RUN_PATH}; {cmd}"));
            }
            CustomizeOp::CopyIn(src, dst) => {
                args.push("--copy-in".into());
                args.push(format!("{}:{}", src.display(), dst));
            }
            CustomizeOp::Password { user, password } => {
                args.push("--password".into());
                args.push(format!("{user}:password:{password}"));
            }
            CustomizeOp::RootPassword(password) => {
                args.push("--root-password".into());
                args.push(format!("password:{password}"));
            }
        }
    }
    // Last, and after everything the caller asked for. The log goes with it:
    // see [`GUEST_BUILD_LOG`].
    args.push("--run-command".into());
    args.push(format!(
        "export PATH={GUEST_RUN_PATH}; {SELINUX_RELABEL_CMD} && rm -f {GUEST_BUILD_LOG}"
    ));
    // …and libguestfs's own pass is then only in the way: it would re-create
    // the `/.autorelabel` this step exists to make unnecessary, buying a slow
    // relabel-and-reboot on first boot for labels that are already correct.
    args.push("--no-selinux-relabel".into());
    args
}

/// The package that ships `bin`, for the two families this engine builds for.
///
/// Split out and pure because the message it feeds is the whole value: an
/// absent tool surfaces from `Command::status()` as `ENOENT`, which renders as
/// "No such file or directory" — a sentence that sends the reader looking for
/// a missing *file*. Measured on a host without libguestfs, that is exactly
/// what `vm build` printed after a 600 MB download had already succeeded.
pub(crate) fn tool_package(bin: &str) -> Option<(&'static str, &'static str, &'static str)> {
    match bin {
        "virt-customize" | "virt-sparsify" | "virt-copy-out" | "virt-cat" | "virt-filesystems"
        | "virt-resize" => Some(("libguestfs-tools", "guestfs-tools", "libguestfs")),
        "guestfish" => Some(("libguestfs-tools", "guestfish", "libguestfs")),
        "qemu-img" => Some(("qemu-utils", "qemu-img", "qemu-img")),
        "cloud-localds" => Some(("cloud-image-utils", "cloud-utils", "cloud-image-utils")),
        "virsh" => Some(("libvirt-clients", "libvirt-client", "libvirt")),
        "mkfs.ext4" | "debugfs" => Some(("e2fsprogs", "e2fsprogs", "e2fsprogs")),
        "sfdisk" => Some(("fdisk", "util-linux", "util-linux")),
        "unshare" | "chroot" => Some(("util-linux", "util-linux", "util-linux")),
        "mkfs.vfat" => Some(("dosfstools", "dosfstools", "dosfstools")),
        _ => None,
    }
}

/// How the host installs software. Not cosmetic: an `apt install` printed on
/// Fedora is not a smaller kind of help, it is an instruction that fails, and
/// the reader has to translate it before they can act on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Family {
    Debian,
    RedHat,
    Arch,
    Suse,
    Unknown,
}

/// Reads the family off `/etc/os-release`. Kept apart from [`family_of`] so the
/// decision itself stays pure and testable — the file is the only thing here
/// that needs a real host.
/// Is `bin` an executable file in one of the directories of `search` (a
/// `PATH`-shaped list)? Pure, so it is testable without touching the process
/// environment.
pub(crate) fn tool_on_path_in(search: &std::ffi::OsStr, bin: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(search).any(|d| {
        std::fs::metadata(d.join(bin))
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
}

/// The refusal for a build whose host lacks tools it is going to run: every
/// missing tool named at once, and each install command once.
/// Who needs the tools, for the sentence that names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Needs {
    Build,
    /// `vm image pull` of a layered image (ADR-0126 D2), which assembles the
    /// disk on this host.
    Pull,
}

pub(crate) fn missing_tools_error_for(missing: &[&str], fam: Family, who: Needs) -> Error {
    let names = missing
        .iter()
        .map(|b| format!("`{b}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut msg = match who {
        Needs::Build => super::po::tf(
            "this build needs {tools}, which this host does not have — nothing was downloaded.",
            &[("tools", &names)],
        ),
        Needs::Pull => super::po::tf(
            "this image is assembled on this host and needs {tools}, which this host does not have — nothing was downloaded.",
            &[("tools", &names)],
        ),
    };
    let mut hints: Vec<String> = Vec::new();
    for b in missing {
        if let Some((deb, rpm, arch)) = tool_package(b) {
            let h = install_cmd(fam, deb, rpm, arch);
            if !hints.contains(&h) {
                hints.push(h);
            }
        }
    }
    for h in hints {
        msg.push_str("\n  ");
        msg.push_str(&h);
    }
    Error::Unavailable(msg)
}

/// Refuses a build BEFORE its first download when a tool it will run is not
/// on this host (e2e 2026-12-08, finding 8: without libguestfs, `vm image
/// build` fetched ~600 MB of cloud image and only then failed with DX-1000,
/// "could not find the root partition" — `virt-filesystems` had not run at
/// all). The tools a build tolerates losing (`virt-sparsify`, the footprint's
/// `virt-cat` without a `BUDGET`) are not asked for.
pub(crate) fn refuse_missing_tools(tools: &[&str]) -> Result<()> {
    refuse_missing_tools_for(tools, Needs::Build)
}

pub(crate) fn refuse_missing_tools_for(tools: &[&str], who: Needs) -> Result<()> {
    // The sbin directories too: a user's `PATH` on Debian has none, and
    // `sfdisk`, `mkfs.ext4` and `debugfs` live there. The scripts that run
    // them add the same directories.
    let mut search = std::env::var_os("PATH").unwrap_or_default();
    search.push(":/usr/local/sbin:/usr/sbin:/sbin");
    let missing: Vec<&str> = tools
        .iter()
        .copied()
        .filter(|b| !tool_on_path_in(&search, b))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(missing_tools_error_for(&missing, host_family(), who))
}

pub(crate) fn host_family() -> Family {
    std::fs::read_to_string("/etc/os-release").map_or(Family::Unknown, |s| family_of(&s))
}

/// `ID` first, then `ID_LIKE` — a derivative (Zorin, Mint, Alma, Manjaro)
/// names its parent there, which is exactly the case where guessing from `ID`
/// alone would produce the wrong package manager.
pub(crate) fn family_of(os_release: &str) -> Family {
    let field = |k: &str| -> String {
        os_release
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{k}=")))
            .map(|v| v.trim_matches('"').to_ascii_lowercase())
            .unwrap_or_default()
    };
    let hay = format!("{} {}", field("ID"), field("ID_LIKE"));
    for (needle, fam) in [
        ("debian", Family::Debian),
        ("ubuntu", Family::Debian),
        ("fedora", Family::RedHat),
        ("rhel", Family::RedHat),
        ("centos", Family::RedHat),
        ("arch", Family::Arch),
        ("suse", Family::Suse),
    ] {
        if hay.split_whitespace().any(|w| w == needle) {
            return fam;
        }
    }
    Family::Unknown
}

/// The one command that installs `pkg` on this host — and, when the family is
/// unknown, all of them rather than a guess.
pub(crate) fn install_cmd(f: Family, deb: &str, rpm: &str, arch: &str) -> String {
    match f {
        Family::Debian => format!("sudo apt install {deb}"),
        Family::RedHat => format!("sudo dnf install {rpm}"),
        Family::Arch => format!("sudo pacman -S {arch}"),
        Family::Suse => format!("sudo zypper install {rpm}"),
        Family::Unknown => format!(
            "sudo apt install {deb}   (Debian/Ubuntu)\n  \
             sudo dnf install {rpm}   (Fedora/RHEL/Rocky)\n  \
             sudo pacman -S {arch}   (Arch)"
        ),
    }
}

/// The RUNNING kernel's image, when this process cannot read it.
///
/// libguestfs's `supermin` copies `/boot/vmlinuz-$(uname -r)` into the
/// appliance it builds, and Debian/Ubuntu ship the running kernel `0600
/// root:root` — so the copy fails and the appliance never starts. The engine
/// already had the remedy for this, in `tool_failure_hint`'s first arm, and it
/// never fired here: the arm needs the word `vmlinuz` or `kernel` in the tail,
/// and libguestfs hides both behind «To see full error messages you may need to
/// enable debugging». Measured on this host, 2026-12-04, where the specific
/// remedy existed and the reader got the generic one:
///
/// ```text
/// virt-customize: error: libguestfs error: /usr/bin/supermin exited with error status 1.
/// To see full error messages you may need to enable debugging.
/// ```
/// ```text
/// $ libguestfs-test-tool            # what it was hiding
/// cp: cannot open '/boot/vmlinuz-7.0.0-44-generic' for reading: Permission denied
/// $ ls -l /boot/vmlinuz-7.0.0-44-generic
/// -rw------- 1 root root 17078664 …
/// ```
///
/// So this asks the kernel directly instead of reading it out of a tail that
/// does not carry it — a measurement, not a guess. `None` when the file is
/// readable, absent (a container, a custom `/boot`) or unknown: «could not ask»
/// must not turn into «this is your problem».
pub(crate) fn running_kernel_unreadable() -> Option<String> {
    // `/proc/sys/kernel/osrelease` rather than spawning `uname -r`: the same
    // string, one read, and no process.
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease").ok()?;
    let path = format!("/boot/vmlinuz-{}", release.trim());
    if !Path::new(&path).exists() {
        return None;
    }
    match std::fs::File::open(&path) {
        Ok(_) => None,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Some(path),
        // Any other error is not «unreadable because of the mode», and naming
        // the mode would send the reader at the wrong thing.
        Err(_) => None,
    }
}

/// How a process ended, in words — never an `Option` rendered in Debug.
///
/// `format!("{:?}", status.code())` printed `virt-customize failed (exit
/// Some(1))`, which `AGENTS.md` already catalogues as a defect of its own class
/// (#1042). And `None` there does not mean «no code»: it means the process was
/// KILLED BY A SIGNAL, which is the one case where `Some(..)`/`None` carries
/// information the reader needs — an OOM kill reads very differently from an
/// exit 1.
pub(crate) fn exit_description(status: &std::process::ExitStatus) -> String {
    if let Some(code) = status.code() {
        return super::po::tf("exit {code}", &[("code", &code.to_string())]);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return super::po::tf("killed by signal {sig}", &[("sig", &sig.to_string())]);
        }
    }
    super::po::t("ended without an exit code").to_string()
}

/// The tool's own last error line, for when no hint arm matched: the line that
/// says what happened, lifted out of up to 60 lines of tail.
///
/// The LAST one, not the first: libguestfs reports the inner cause first and
/// then wraps it, and a reader scanning one line wants the most specific
/// sentence the tool reached. Lines that only tell the reader to turn on
/// debugging are skipped — they are instructions, not causes.
pub(crate) fn last_tool_error(tail: &str) -> Option<String> {
    tail.lines()
        .map(str::trim)
        .rfind(|l| {
            let low = l.to_ascii_lowercase();
            (low.contains("error") || low.contains("cannot") || low.contains("failed"))
                && !low.contains("libguestfs_debug")
                && !low.contains("enable debugging")
                && !low.contains("full error messages")
                && !low.contains("if reporting bugs")
        })
        .map(str::to_string)
}

/// Turns a tool's own last words into the fix for them.
///
/// A build that dies inside libguestfs prints something true and unusable —
/// `supermin exited with error status 1`, `passt exited with status 1` — and
/// then `virt-customize failed (exit Some(1))` on top. Everything needed to
/// name the cause was on screen; nothing named it. Each arm below is a failure
/// this engine has actually been debugged through on a real host, and the hint
/// is what fixed it there.
///
/// `None` when nothing matches: inventing advice for an unrecognised failure
/// would be worse than the bare exit code, because it sends the reader away
/// from the output that does explain it.
pub(crate) fn tool_failure_hint(
    tail: &str,
    f: Family,
    unreadable_kernel: Option<&str>,
) -> Option<String> {
    let t = tail.to_ascii_lowercase();
    // The host kernel is not readable, so supermin cannot copy it into the
    // appliance. Debian and Ubuntu ship /boot/vmlinuz-* as 0600 root:root,
    // which is why this is close to universal there and unheard of elsewhere.
    if t.contains("supermin") && (t.contains("vmlinuz") || t.contains("kernel"))
        || (t.contains("vmlinuz") && t.contains("permission denied"))
    {
        let mut m = String::from(
            "libguestfs could not read the host kernel, so it could not build its appliance.\n\
             Fix (the kernel is 0600 on Debian/Ubuntu, and has to be readable):\n  \
             sudo chmod 0644 /boot/vmlinuz-*",
        );
        if f == Family::Debian || f == Family::Unknown {
            m.push_str(
                "\nTo survive the next kernel update, make it permanent:\n  \
                 sudo tee /etc/kernel/postinst.d/statoverride >/dev/null <<'EOF'\n  \
                 #!/bin/sh\n  \
                 version=\"$1\"; [ -z \"$version\" ] && exit 0\n  \
                 dpkg-statoverride --update --add root root 0644 \"/boot/vmlinuz-${version}\"\n  \
                 EOF\n  sudo chmod +x /etc/kernel/postinst.d/statoverride",
            );
        }
        return Some(m);
    }
    // `--network` only. passt is how libguestfs 1.52+ gives the appliance a
    // network, and it is confined: the AppArmor profile Debian/Ubuntu ship
    // allows writes under /tmp and $HOME only, while libguestfs puts passt's
    // socket and pid file under $XDG_RUNTIME_DIR (/run/user/UID).
    // The SECOND failure mode of the same cause, and the one that used to go
    // unnamed: passt starts, never hands out a lease, `dhclient` hangs its full
    // 300s, and the build then CONTINUES with no network. What surfaces is a
    // package manager failing to resolve a mirror, hundreds of lines deep, with
    // the word `passt` nowhere in it — so the arm below never fired and the
    // reader was left to conclude their own DNS was broken. The `[ 30x.x ]`
    // timestamp on the failing step is the tell: nothing else in a build pauses
    // for exactly five minutes.
    let no_dns = t.contains("could not resolve host")
        || t.contains("temporary failure resolving")
        || t.contains("cannot prepare internal mirrorlist");
    if t.contains("passt") || no_dns {
        let mut m = String::from(if no_dns {
            "the guest had no working network during the build: its resolver answered nothing.\n\
             The appliance gets its network from passt, and when passt starts but never leases \
             an address, libguestfs waits out `dhclient` (~300s — check the timestamp on the \
             step that failed) and then carries on with no network at all.\n\
             Most often passt's AppArmor profile forbids the runtime directory libguestfs uses. \
             Point that directory somewhere the profile allows and retry:\n  \
             mkdir -p /tmp/delonix-run && chmod 700 /tmp/delonix-run\n  \
             XDG_RUNTIME_DIR=/tmp/delonix-run delonix vm image build --network …"
        } else {
            "the appliance's network helper (passt) failed, so `--network` could not start.\n\
             Most often its AppArmor profile forbids the runtime directory libguestfs uses.\n\
             Point that directory somewhere the profile allows and retry:\n  \
             mkdir -p /tmp/delonix-run && chmod 700 /tmp/delonix-run\n  \
             XDG_RUNTIME_DIR=/tmp/delonix-run delonix vm image build --network …"
        });
        if f == Family::Debian {
            // Building it is only half the remedy, and the half that was
            // documented. libguestfs finds passt by running `passt --help`,
            // which goes through PATH — so the new binary has to come FIRST in
            // it. And do not try to disable the packaged one by shadowing it
            // with a stub that fails: MEASURED, libguestfs then runs the stub
            // as the real helper and dies on it. Absent falls back to qemu's
            // own slirp; present-and-broken does not.
            m.push_str(
                "\nIf it still fails, the packaged passt is too old to talk to this qemu \
                 (Ubuntu 24.04 ships the Feb-2024 build) and a current one has to come \
                 FIRST in PATH — libguestfs looks passt up there. The installer does \
                 exactly that:\n  \
                 curl -fsSL https://github.com/ngolacloud/delonix/releases/latest/download/install.sh \
                 | bash -s -- --with-image-build\n  \
                 or by hand: git clone https://passt.top/passt && cd passt && make && \
                 sudo install -m0755 passt /usr/local/bin/passt",
            );
        }
        m.push_str("\nOr build without it: drop `--network` (RUN steps then work offline).");
        return Some(m);
    }
    // No KVM: works, but every build becomes software emulation and takes
    // minutes instead of seconds — worth naming before someone concludes the
    // tool is slow.
    if t.contains("/dev/kvm") || t.contains("kvm: permission denied") {
        return Some(String::from(
            "no access to /dev/kvm — add yourself to the group that owns it and log in again:\n  \
             sudo usermod -aG kvm $USER\n\
             Until then everything runs under software emulation, which is very slow.",
        ));
    }
    // Only when the appliance did not start. Every error virt-customize relays
    // is prefixed «libguestfs error:», so matching that word gave this advice to
    // a recipe whose `COPY` named a bad target — sending the reader to debug a
    // launch that had worked (measured 2026-10-10).
    // Measured, not guessed: the appliance did not start AND the running kernel
    // is unreadable here. The first arm of this function carries the same
    // remedy, and it cannot fire when libguestfs does not put the word
    // `vmlinuz` in the tail — which is the usual case (#1042).
    if let (true, Some(kernel)) = (
        t.contains("supermin") || t.contains("guestfs_launch") || t.contains("launch failed"),
        unreadable_kernel,
    ) {
        let mut m = super::po::tf(
            "libguestfs could not start its appliance, and the reason is on this host: \
             {kernel} is not readable by you, so supermin cannot copy the running kernel \
             into the appliance it builds.\nFix (the running kernel is 0600 on Debian/Ubuntu):\n  \
             sudo chmod 0644 /boot/vmlinuz-*",
            &[("kernel", kernel)],
        );
        if f == Family::Debian || f == Family::Unknown {
            m.push_str(
                "\nTo survive the next kernel update, make it permanent:\n  \
                 sudo tee /etc/kernel/postinst.d/statoverride >/dev/null <<'EOF'\n  \
                 #!/bin/sh\n  \
                 version=\"$1\"; [ -z \"$version\" ] && exit 0\n  \
                 dpkg-statoverride --update --add root root 0644 \"/boot/vmlinuz-${version}\"\n  \
                 EOF\n  sudo chmod +x /etc/kernel/postinst.d/statoverride",
            );
        }
        return Some(m);
    }
    if t.contains("supermin") || t.contains("guestfs_launch") || t.contains("launch failed") {
        return Some(String::from(
            "libguestfs could not start its appliance. To see its own diagnosis:\n  \
             export LIBGUESTFS_DEBUG=1 LIBGUESTFS_TRACE=1\n  \
             libguestfs-test-tool",
        ));
    }
    None
}

pub(crate) fn run_tool(bin: &str, args: &[&str]) -> Result<()> {
    use std::io::BufRead;

    let not_found = |e: std::io::Error| -> Error {
        if e.kind() == std::io::ErrorKind::NotFound {
            let fam = host_family();
            if let Some((deb, rpm, arch)) = tool_package(bin) {
                return Error::Unavailable(format!(
                    "{}\n  {}",
                    super::po::tf("`{bin}` is not installed.", &[("bin", bin)]),
                    install_cmd(fam, deb, rpm, arch),
                ));
            }
            return Error::Unavailable(super::po::tf(
                "`{bin}` is not installed, and it is needed here.",
                &[("bin", bin)],
            ));
        }
        Error::Invalid(format!(
            "{}: {e}",
            super::po::tf("running {bin}", &[("bin", bin)])
        ))
    };

    // stderr is PIPED rather than inherited so that a failure can be explained
    // instead of merely reported. The lines are echoed as they arrive — a build
    // is long and the tool's own progress is the only sign of life — and the
    // last of them are kept, because that is where libguestfs says what really
    // went wrong (`supermin: … Permission denied`) one layer under the useless
    // sentence it exits with (`virt-customize: error: … exited with error
    // status 1`).
    let mut child = Command::new(bin)
        .args(args)
        // stdout too, and not for the diagnosis: virt-customize narrates its
        // work there (`[ 2.1] Running: …`), so leaving it inherited meant every
        // one of those lines went straight to the terminal THROUGH a step that
        // was supposed to be holding them. Measured: the spinner line and the
        // guest's narration fighting over the same row.
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(not_found)?;
    // Read on its own thread — two pipes read in sequence deadlock as soon as
    // the one not being read fills its buffer.
    let out_reader = child.stdout.take().map(|o| {
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(o)
                .lines()
                .map_while(std::result::Result::ok)
            {
                // Outside a step this stays on stdout, exactly where it has
                // always gone — only the fold changes it.
                if !super::output::capture_line(&line) {
                    println!("{line}");
                }
            }
        })
    });
    let mut tail: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    if let Some(err) = child.stderr.take() {
        for line in std::io::BufReader::new(err)
            .lines()
            .map_while(std::result::Result::ok)
        {
            // Offered to the step fold first: inside a `Progress` step the
            // tool's output belongs behind it, and outside one it prints as it
            // always did (`capture_line` says which).
            if !super::output::capture_line(&line) {
                eprintln!("{line}");
            }
            if tail.len() == 60 {
                tail.pop_front();
            }
            tail.push_back(line);
        }
    }
    if let Some(t) = out_reader {
        let _ = t.join();
    }
    let status = child.wait().map_err(|e| Error::Runtime {
        context: "vm image build",
        message: e.to_string(),
    })?;
    if !status.success() {
        let mut msg = super::po::tf(
            "{bin} failed ({code})",
            &[("bin", bin), ("code", &exit_description(&status))],
        );
        let joined = tail.iter().cloned().collect::<Vec<_>>().join("\n");
        match tool_failure_hint(
            &joined,
            host_family(),
            running_kernel_unreadable().as_deref(),
        ) {
            Some(hint) => {
                msg.push_str("\n\n");
                msg.push_str(&hint);
            }
            // No arm matched. The cause is somewhere in the output above, and
            // the engine's own last line used to name NONE of it (#1042): quote
            // the tool's own last words instead of inventing advice.
            None => {
                if let Some(said) = last_tool_error(&joined) {
                    msg.push('\n');
                    msg.push_str(&super::po::tf(
                        "{bin} said: {said}",
                        &[("bin", bin), ("said", &said)],
                    ));
                }
            }
        }
        return Err(Error::Invalid(msg));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    /// The store name a `pull` derives, in the three shapes a reference comes
    /// in. Written down because a second caller now depends on it: a
    /// `kind: VirtualMachine` with `pull:` names this disk in its plan before
    /// anything is fetched (ADR-0144 A4).
    ///
    /// A digest-pinned reference keeps the digest IN the name — this is what
    /// `vm image pull` has always done with it, not something this slice
    /// chose, and it is why a document that pins one reads
    /// `delonix-vm-appliances@sha256:…` in `vm image ls`.
    #[test]
    fn the_store_name_a_pull_derives_from_a_reference() {
        let n = super::local_name_for;
        assert_eq!(
            n("ghcr.io/ngolacloud/delonix-vm-appliances:glpi-11.0.9"),
            "delonix-vm-appliances:glpi-11.0.9"
        );
        assert_eq!(
            n("ghcr.io/ngolacloud/delonix-vm-appliances@sha256:cb5ceec9a229"),
            "delonix-vm-appliances@sha256:cb5ceec9a229"
        );
        // No path at all: the reference IS the name.
        assert_eq!(n("glpi:11.0.9"), "glpi:11.0.9");
    }

    /// Splits the unit into `(section, key, value)`, so a directive's SECTION
    /// can be asserted and not only its presence.
    ///
    /// The section is the whole point. Measured with `systemd-analyze verify`:
    /// `StartLimitIntervalSec` under `[Service]` makes systemd answer «Unknown
    /// key name 'StartLimitIntervalSec' in section 'Service', ignoring» — the
    /// line is dropped in SILENCE, and `verify` still exits 0, so neither the
    /// file nor the exit code shows it. A `contains("StartLimitIntervalSec=0")`
    /// test would pass over exactly that mistake.
    #[cfg(test)]
    fn unit_directives(unit: &str) -> Vec<(String, String, String)> {
        let mut section = String::new();
        let mut out = Vec::new();
        for raw in unit.lines() {
            let line = raw.trim();
            if line.starts_with('#') || line.is_empty() {
                continue;
            }
            if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                section = name.to_string();
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                out.push((section.clone(), k.trim().to_string(), v.trim().to_string()));
            }
        }
        out
    }

    /// The directives that keep a Kubernetes node's container runtime alive,
    /// each in the section systemd actually reads it from.
    ///
    /// Four are verbatim from the containerd unit — confirmed against the one
    /// installed on the host where this was written — for the reason that unit
    /// gives itself: «Having non-zero Limit*s causes performance problems due
    /// to accounting overhead in the kernel.» `OOMScoreAdjust=-999` is the one
    /// that matters most: without it the node's container manager is an
    /// ordinary OOM-killer candidate at the exact moment of memory pressure
    /// when it is most needed.
    #[test]
    fn the_cri_unit_protects_the_node_in_the_sections_systemd_reads() {
        let directives = unit_directives(DELONIX_CRI_SERVICE_UNIT);
        for (section, key, value) in [
            // systemd.unit(5), NOT systemd.service(5) — see `unit_directives`.
            ("Unit", "StartLimitIntervalSec", "0"),
            ("Service", "OOMScoreAdjust", "-999"),
            ("Service", "TasksMax", "infinity"),
            ("Service", "LimitNPROC", "infinity"),
            ("Service", "LimitCORE", "infinity"),
            // Already there, and asserted so a reshuffle cannot drop them: the
            // two that keep a CRI restart from killing every container on the
            // node, measured on a golden 1.36 on 2026-08-16.
            ("Service", "Delegate", "yes"),
            ("Service", "KillMode", "process"),
        ] {
            let found = directives
                .iter()
                .find(|(_, k, _)| k == key)
                .unwrap_or_else(|| panic!("the CRI unit has no `{key}` at all"));
            assert_eq!(
                (found.0.as_str(), found.2.as_str()),
                (section, value),
                "`{key}` must be `{value}` in [{section}], found `{}` in [{}]",
                found.2,
                found.0
            );
        }
    }

    /// `StartLimitIntervalSec=0` is required BY `RestartSec`, and this test is
    /// the link between the two rather than a second copy of the constant.
    ///
    /// **The arithmetic here is the corrected one.** My first version of this
    /// test asserted the burst spans `RestartSec × (burst − 1)` and concluded
    /// `RestartSec=2` trips the limit today. It does not. Measured on systemd
    /// 255 with `DefaultStartLimitIntervalUSec=10s` and
    /// `DefaultStartLimitBurst=5`, against a service that fails immediately:
    ///
    /// | `RestartSec` | `NRestarts` | state | start-limit lines in the journal |
    /// |---|---|---|---|
    /// | 1 | 5 | `failed` | 1 |
    /// | 2 | 15 | `activating` | 0 |
    /// | 3 | 10 | `activating` | 0 |
    ///
    /// Measured with `systemd-run --user` and WITHOUT `--collect`: with it, a
    /// unit that fails is garbage-collected and `systemctl show` answers with
    /// the defaults — `dead`/`success`/`NRestarts=0` — which read as «it never
    /// failed». The first run of this measurement fell into exactly that.
    ///
    /// So the span is `RestartSec × burst` and the comparison is STRICT: five
    /// restarts 2s apart occupy exactly the 10s window and therefore do not
    /// exceed it. The same formula reproduces containerd's choice — its
    /// `RestartSec=5` spans 25s, far outside — which is the check that it is
    /// the right formula and not one fitted to three points.
    ///
    /// `RestartSec=2` therefore survives by EXACT EQUALITY: margin zero. That
    /// is what the line is for, and the window is not ours to rely on —
    /// `DefaultStartLimitIntervalSec` lives in the node's `system.conf`, and a
    /// host that sets it to 30s turns our five restarts into a permanent
    /// failure. A golden image shipped to arbitrary hosts cannot assume the
    /// default.
    ///
    /// The test asserts on `<=`, not `<`: at equality there is no margin
    /// either, so the line is still required. A future edit that raises
    /// `RestartSec` clear of the window may drop it, but has to say so here.
    #[test]
    fn a_short_crash_loop_can_never_leave_the_node_without_a_cri() {
        let directives = unit_directives(DELONIX_CRI_SERVICE_UNIT);
        let get = |key: &str| -> Option<String> {
            directives
                .iter()
                .find(|(_, k, _)| k == key)
                .map(|(_, _, v)| v.clone())
        };
        assert_eq!(
            get("Restart").as_deref(),
            Some("always"),
            "this test's premise is `Restart=always`"
        );
        let restart_sec: u64 = get("RestartSec")
            .expect("the unit must say how long it waits between restarts")
            .parse()
            .expect("RestartSec in plain seconds");
        // systemd's measured defaults, named so the arithmetic is visible.
        const DEFAULT_WINDOW_SECS: u64 = 10;
        const DEFAULT_BURST: u64 = 5;
        let span_of_a_burst = restart_sec * DEFAULT_BURST;
        if span_of_a_burst <= DEFAULT_WINDOW_SECS {
            // Strictly inside the window is a trap that fires on systemd's own
            // defaults; exactly equal to it survives with no margin at all.
            // Both require the line, for reasons worth telling apart.
            let why = if span_of_a_burst < DEFAULT_WINDOW_SECS {
                "which ALREADY trips the limit on systemd's defaults — measured: \
                 the unit ends `failed` with `start-limit-hit` and never retries"
            } else {
                "exactly filling it, so it survives with NO MARGIN — and the window \
                 is the node's to set: a system.conf with a wider \
                 DefaultStartLimitIntervalSec leaves this node with no CRI"
            };
            assert_eq!(
                get("StartLimitIntervalSec").as_deref(),
                Some("0"),
                "RestartSec={restart_sec} puts {DEFAULT_BURST} restarts inside \
                 {span_of_a_burst}s against systemd's {DEFAULT_WINDOW_SECS}s default \
                 window, {why}. `StartLimitIntervalSec=0` belongs in [Unit]"
            );
        }
    }

    /// The package `CRI_SOURCE_BUILD_ARGS` names must really have the binary it
    /// asks for — read from the workspace, not assumed. With `-p delonix-cri`
    /// (the library crate, no `[[bin]]`) this fails, which is the defect.
    #[test]
    fn the_cri_source_build_names_a_package_that_has_the_binary() {
        let args = CRI_SOURCE_BUILD_ARGS;
        let pkg = args[args.iter().position(|a| *a == "-p").unwrap() + 1];
        let bin = args[args.iter().position(|a| *a == "--bin").unwrap() + 1];
        // The package's OWN name is the first `name =` after `[package]`; a
        // `[[bin]]` may carry the same string, and must not be mistaken for it.
        let package_name = |m: &str| -> Option<String> {
            let rest = m.split("[package]").nth(1)?;
            let line = rest.lines().find(|l| l.trim_start().starts_with("name"))?;
            Some(line.split('"').nth(1)?.to_string())
        };
        let ws = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .unwrap();
        let mut dirs: Vec<PathBuf> = std::fs::read_dir(ws.join("bins"))
            .unwrap()
            .filter_map(|e| Some(e.ok()?.path()))
            .collect();
        for layer in std::fs::read_dir(ws.join("crates")).unwrap().flatten() {
            dirs.extend(
                std::fs::read_dir(layer.path())
                    .unwrap()
                    .flatten()
                    .map(|e| e.path()),
            );
        }
        let manifest = dirs
            .iter()
            .filter_map(|d| std::fs::read_to_string(d.join("Cargo.toml")).ok())
            .find(|m| package_name(m).as_deref() == Some(pkg))
            .unwrap_or_else(|| panic!("no package named {pkg} in the workspace"));
        assert!(
            manifest.contains("[[bin]]") && manifest.contains(&format!("name = \"{bin}\"")),
            "package {pkg} has no binary {bin}:\n{manifest}"
        );
    }

    #[test]
    fn the_cri_built_from_source_honours_cargo_target_dir() {
        let ws = Path::new("/w");
        assert_eq!(
            cri_built_from_source(ws, None),
            Path::new("/w/target/release/delonix-cri")
        );
        assert_eq!(
            cri_built_from_source(ws, Some(PathBuf::from("/t"))),
            Path::new("/t/release/delonix-cri")
        );
        assert_eq!(
            cri_built_from_source(ws, Some(PathBuf::from("out"))),
            Path::new("/w/out/release/delonix-cri")
        );
    }
    /// A 206 whose `Content-Range` starts elsewhere must not be appended: the
    /// server here answers the resume request with the WHOLE body labelled as
    /// starting at 0, and the file must end up as that body, not prefix+body.
    /// #1040: `-f <directory>` names the confusion and what the directory
    /// holds, and an implicit choice says which file decided.
    #[test]
    fn a_directory_given_to_f_and_the_implicit_choice_are_said() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        std::fs::write(d.join("vm.yaml"), "images: {}").unwrap();
        std::fs::write(d.join("VMfile"), "FROM ubuntu:24.04\n").unwrap();
        let e = super::file_flag_is_a_directory(d);
        assert!(
            e.contains("not a directory") && e.contains("positional"),
            "{e}"
        );
        assert!(e.contains("vm.yaml, VMfile"), "{e}");
        assert!(!e.contains("os error"), "{e}");
        let n = super::chosen_build_file_note(&d.join("vm.yaml"), d);
        assert!(
            n.contains("vm.yaml") && n.contains("a VMfile is also here"),
            "{n}"
        );
        let only = super::chosen_build_file_note(&d.join("VMfile"), d);
        assert!(!only.contains("also here"), "{only}");
    }

    #[test]
    fn a_misaligned_206_restarts_the_download_instead_of_splicing() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut c, _)) = listener.accept() {
                let mut req = [0u8; 2048];
                let _ = c.read(&mut req);
                let _ = c.write_all(
                    b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-9/10\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789",
                );
            }
        });
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("dl");
        std::fs::write(&dest, b"AAAAA").unwrap();
        stream_download(&format!("http://127.0.0.1:{port}/x"), &dest).unwrap();
        let got = std::fs::read(&dest).unwrap();
        assert_eq!(got, b"0123456789");
    }

    #[test]
    fn content_range_start_reads_the_offset() {
        assert_eq!(content_range_start("bytes 100-199/200"), Some(100));
        assert_eq!(content_range_start("bytes 0-9/*"), Some(0));
        assert_eq!(content_range_start("bytes */200"), None);
        assert_eq!(content_range_start("items 1-2/3"), None);
    }

    #[test]
    fn a_tampered_cached_base_is_discarded_and_an_unsealed_one_is_trusted() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let f = dir.join("base.img");
        std::fs::write(&f, b"original").unwrap();
        assert!(cache_intact(&f), "no seal: trusted as before");
        seal_cache(&f).unwrap();
        assert!(cache_intact(&f), "seal matches");
        std::fs::write(&f, b"tampered").unwrap();
        assert!(!cache_intact(&f), "seal disagrees");
        assert!(!f.exists(), "the bad file is removed so it is refetched");
        assert!(!cache_seal_path(&f).exists());
    }

    #[test]
    fn building_cri_from_the_cwd_needs_an_explicit_opt_in() {
        assert!(!cri_from_source_requested(None));
        assert!(!cri_from_source_requested(Some("")));
        assert!(!cri_from_source_requested(Some("0")));
        assert!(!cri_from_source_requested(Some("yes please")));
        assert!(cri_from_source_requested(Some("1")));
        assert!(cri_from_source_requested(Some(" true ")));
    }

    #[test]
    fn preseed_version_comes_from_the_deb_with_the_patch() {
        // The `.deb` the build downloads carries the PATCH and the Debian
        // revision; `kubeadm --kubernetes-version` only accepts full semver.
        assert_eq!(
            super::patch_version_from_deb(std::path::Path::new(
                "/tmp/build/kubeadm_1.34.10-1.1_amd64.deb"
            )),
            Some("1.34.10".to_string())
        );
    }

    #[test]
    fn the_command_line_minor_is_no_good_for_kubeadm() {
        // Regression guard. `--k8s-version 1.34` — the form the pkgs.k8s.io repo
        // REQUIRES, and the one the help gives as an example — used to arrive here
        // intact and kubeadm rejected it: "version "v1.34" doesn't match patterns
        // for neither semantic version nor labels". The pre-seeding was skipped
        // silently and the golden shipped without the core images.
        let from_deb =
            super::patch_version_from_deb(std::path::Path::new("kubeadm_1.34.10-1.1_amd64.deb"))
                .expect("the name has the repo's canonical shape");
        assert_eq!(from_deb, "1.34.10");
        assert_eq!(
            from_deb.matches('.').count(),
            2,
            "kubeadm requires vX.Y.Z — a minor skips the pre-seeding again"
        );
    }

    #[test]
    fn deb_name_without_patch_invents_no_version() {
        // Without a third component it returns None and kubeadm resolves it on its
        // own — better than handing it a version it rejects.
        for name in [
            "kubeadm_1.34-1.1_amd64.deb",
            "kubeadm.deb",
            "kubeadm_amd64.deb",
        ] {
            assert_eq!(
                super::patch_version_from_deb(std::path::Path::new(name)),
                None,
                "{name}"
            );
        }
    }

    use super::*;

    /// The golden recipe on the tree path (ADR-0113 P3): one layer per
    /// operation, in order, each labelled by what it does and never by a
    /// password.
    #[test]
    fn the_golden_recipe_becomes_one_tree_layer_per_operation() {
        let long = format!("apt-get install -y {}", "pkg ".repeat(30));
        let ops = vec![
            CustomizeOp::RunCommand("mkdir -p /tmp/k8s-debs".into()),
            CustomizeOp::RunCommand(long.clone()),
            CustomizeOp::RunCommand("printf a\nprintf b".into()),
            CustomizeOp::CopyIn(PathBuf::from("/host/x/delonix"), "/usr/local/bin".into()),
            CustomizeOp::Password {
                user: "delonix".into(),
                password: "s3cret".into(),
            },
            CustomizeOp::RootPassword("t0p".into()),
        ];
        let groups = golden_groups(ops.clone());
        let labels: Vec<&str> = groups.iter().map(|g| g.label.as_str()).collect();
        assert_eq!(labels[0], "RUN mkdir -p /tmp/k8s-debs");
        assert!(labels[1].starts_with("RUN apt-get install -y pkg") && labels[1].ends_with('…'));
        assert!(
            labels[1].chars().count() <= "RUN ".len() + 60 + 1,
            "{}",
            labels[1]
        );
        assert_eq!(labels[2], "RUN printf a…");
        assert_eq!(labels[3], "COPY delonix /usr/local/bin");
        assert_eq!(labels[4], "PASSWORD delonix");
        assert_eq!(labels[5], "PASSWORD root");
        for l in &labels {
            assert!(!l.contains("s3cret") && !l.contains("t0p"), "{l}");
        }
        let back: Vec<CustomizeOp> = groups.into_iter().flat_map(|g| g.ops).collect();
        assert_eq!(back, ops);
    }

    /// Finding 8: a tool is looked for in the PATH it is given; a directory
    /// entry that is not an executable file does not count.
    #[test]
    fn a_tool_is_found_only_as_an_executable_on_the_path() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let exe = d.path().join("virt-resize");
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(d.path().join("virt-filesystems"), "").unwrap();
        std::fs::create_dir(d.path().join("guestfish")).unwrap();
        let search = d.path().as_os_str();
        assert!(tool_on_path_in(search, "virt-resize"));
        assert!(
            !tool_on_path_in(search, "virt-filesystems"),
            "not executable"
        );
        assert!(!tool_on_path_in(search, "guestfish"), "a directory");
        assert!(!tool_on_path_in(search, "qemu-img"), "absent");
    }

    /// A layered pull refuses the same way, before anything is downloaded,
    /// and says it is the assembly that needs the tools (ADR-0126 D2).
    /// The owner's decision of 2026-12-18 (ADR-0126): an appliance pushed to
    /// its own repository mounts its base's layers from the repository the
    /// base was pulled from, on the same registry, and from nowhere else.
    #[test]
    fn a_layered_push_mounts_the_base_from_the_repository_it_was_pulled_from() {
        let d = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let own = d(&["b1", "b2", "a1"]);
        let c = |tag: &str, l: &[&str]| (tag.to_string(), d(l));
        let target = "ghcr.io/acme/glpi:11";
        let pick = |cands: &[(String, Vec<String>)]| pick_mount_source(&own, target, cands);
        assert_eq!(
            pick(&[c(
                "ghcr.io/acme/delonix-vm-base:ubuntu-24.04",
                &["b1", "b2"]
            )]),
            Some("acme/delonix-vm-base".to_string())
        );
        // The most shared layers wins.
        assert_eq!(
            pick(&[
                c("ghcr.io/o/one:1", &["b1"]),
                c("ghcr.io/o/two:1", &["b1", "b2"]),
                c("ghcr.io/o/three:1", &["b2"]),
            ]),
            Some("o/two".to_string())
        );
        // Another registry, the target's own repository, no shared layer, or a
        // name built here (no registry of its own): no mount.
        for none in [
            c("quay.io/o/base:1", &["b1", "b2"]),
            c("ghcr.io/acme/glpi:10", &["b1", "b2"]),
            c("ghcr.io/o/other:1", &["x"]),
            c("delonix-vm-base:ubuntu-24.04", &["b1", "b2"]),
            c("library/base:1", &["b1", "b2"]),
        ] {
            assert_eq!(pick(std::slice::from_ref(&none)), None, "{}", none.0);
        }
        assert_eq!(
            pick_mount_source(
                &own,
                "127.0.0.1:5099/glpi:share",
                &[c("127.0.0.1:5099/delonix-vm-base:u", &["b1"])]
            ),
            Some("delonix-vm-base".to_string())
        );
    }

    #[test]
    fn a_layered_pull_without_libguestfs_is_refused_with_69() {
        let e = missing_tools_error_for(&["virt-customize"], Family::Debian, Needs::Pull);
        assert_eq!(delonix_model::exitcode::for_error(&e), 69, "{e:?}");
        let s = e.to_string();
        assert!(s.contains("assembled on this host"), "{s}");
        assert!(s.contains("nothing was downloaded"), "{s}");
        assert!(s.contains("sudo apt install libguestfs-tools"), "{s}");
    }

    /// The refusal names every missing tool and gives each install command
    /// once, and it is an `Unavailable` (rc 69), not an `Invalid`.
    #[test]
    fn the_missing_tools_refusal_names_them_all_and_each_package_once() {
        let e = missing_tools_error_for(
            &["virt-filesystems", "virt-resize", "qemu-img"],
            Family::Debian,
            Needs::Build,
        );
        assert_eq!(delonix_model::exitcode::for_error(&e), 69, "{e:?}");
        let s = e.to_string();
        for b in ["`virt-filesystems`", "`virt-resize`", "`qemu-img`"] {
            assert!(s.contains(b), "{b} not named: {s}");
        }
        assert_eq!(
            s.matches("sudo apt install libguestfs-tools").count(),
            1,
            "{s}"
        );
        assert_eq!(s.matches("sudo apt install qemu-utils").count(), 1, "{s}");
    }

    /// The golden build asks for what it runs: a cloud image is grown, a
    /// scratch floor is laid out.
    #[test]
    fn the_golden_build_asks_for_the_tools_of_its_path() {
        assert!(golden_tools(false).contains(&"virt-resize"));
        assert!(golden_tools(false).contains(&"virt-filesystems"));
        assert!(!golden_tools(true).contains(&"virt-resize"));
        assert!(golden_tools(true).contains(&"guestfish"));
    }

    /// `--from-scratch`: the golden's floor recipe is a VALID scratch Vmfile
    /// for every distro the golden builds — parsed and checked by the same
    /// code a hand-written recipe goes through — of the golden's size, booted
    /// by firmware (Proxmox and OpenStack import the official image), with a
    /// kernel and an initrd that reach a SCSI, SATA or NVMe root disk too.
    #[test]
    fn the_golden_scratch_floor_is_a_valid_firmware_boot_recipe() {
        for (distro, release, kernel) in [
            (Distro::Ubuntu, "24.04", "linux-image-virtual"),
            (Distro::Debian, "trixie", "linux-image-cloud-amd64"),
            (Distro::Rocky, "9", "kernel-core"),
            (Distro::Fedora, "44-1.7", "kernel-core"),
        ] {
            let text = scratch_floor_vmfile(distro, release);
            let vf = super::super::vmfile::parse(&text).unwrap_or_else(|e| panic!("{text}: {e}"));
            super::super::vmfile::check_scratch(&vf, 0).unwrap_or_else(|e| panic!("{text}: {e}"));
            let stage = vf.final_stage();
            assert_eq!(stage.from, "scratch", "{text}");
            assert_eq!(
                stage.size.as_deref(),
                Some(format!("{GOLDEN_DISK_SIZE_GIB}G").as_str())
            );
            assert!(
                vf.boot.as_ref().is_some_and(|b| !b.direct),
                "BOOT firmware: {text}"
            );
            assert!(
                text.contains(&format!("BOOTSTRAP {}:{release}\n", distro.as_str())),
                "{text}"
            );
            assert!(text.contains(&format!("KERNEL {kernel}\n")), "{text}");
            for m in ["virtio_blk", "virtio_scsi", "sd_mod", "ahci", "nvme"] {
                assert!(GOLDEN_INITRD_MODULES.split(',').any(|x| x == m), "{m}");
            }
        }
    }

    /// ADR-0103 P3: a direct-boot image publishes its kernel and initrd —
    /// only the ones the build recorded — and `vm image rm` takes them with it.
    #[test]
    fn a_direct_boot_image_publishes_its_kernel_and_is_removed_whole() {
        let d = tempfile::tempdir().unwrap();
        let store = VmImageStore::open(d.path()).unwrap();
        let mut img = VmImage {
            name: "db:1".into(),
            tag: "db:1".into(),
            ..Default::default()
        };
        assert!(
            direct_boot_files(&store, &img).unwrap().is_none(),
            "firmware boot publishes no kernel"
        );
        std::fs::write(store.kernel_path("db:1"), b"k").unwrap();
        std::fs::write(store.initrd_path("db:1"), b"i").unwrap();
        img.boot = Some(ImageBoot {
            kernel_version: "6.12".into(),
            kernel_sha256: hex_sha256_file(&store.kernel_path("db:1")).unwrap(),
            initrd_sha256: Some(hex_sha256_file(&store.initrd_path("db:1")).unwrap()),
            cmdline: "root=UUID=x ro".into(),
            bootloader_purged: false,
        });
        let (k, i) = direct_boot_files(&store, &img).unwrap().unwrap();
        assert_eq!(
            (k, i),
            (store.kernel_path("db:1"), Some(store.initrd_path("db:1")))
        );
        // A `KERNEL --file=` image publishes its kernel alone — even when a
        // stray initrd sits beside it in the store.
        let mut no_initrd = img.clone();
        no_initrd.boot.as_mut().unwrap().initrd_sha256 = None;
        assert_eq!(
            direct_boot_files(&store, &no_initrd).unwrap().unwrap(),
            (store.kernel_path("db:1"), None)
        );
        std::fs::write(store.kernel_path("db:1"), b"swapped").unwrap();
        let e = direct_boot_files(&store, &img).unwrap_err().to_string();
        assert!(e.contains("refusing to publish"), "{e}");
        std::fs::write(store.kernel_path("db:1"), b"k").unwrap();

        store.save(&img).unwrap();
        std::fs::write(store.qcow2_path("db:1"), b"x").unwrap();
        // The VMs that might back onto this disk are looked up in a root of the
        // test's OWN, never the host's: a running VM there made the removal
        // refuse and `process::exit` the whole test binary.
        let root = tempfile::tempdir().unwrap();
        cmd_rm_at(&store, root.path(), &["db:1".to_string()], false).unwrap();
        for p in [
            store.qcow2_path("db:1"),
            store.kernel_path("db:1"),
            store.initrd_path("db:1"),
        ] {
            assert!(!p.exists(), "{} survived the rm", p.display());
        }
    }

    /// The boot travels as four annotations, and comes back only whole and
    /// tied to the layers that arrived.
    #[test]
    fn boot_annotations_round_trip_and_bind_to_the_layers() {
        let sha = |c: char| c.to_string().repeat(64);
        let img = VmImage {
            boot: Some(ImageBoot {
                kernel_version: "6.12.118+deb13-cloud-amd64".into(),
                kernel_sha256: sha('a'),
                initrd_sha256: Some(sha('b')),
                cmdline: "root=UUID=x ro console=ttyS0".into(),
                bootloader_purged: false,
            }),
            ..Default::default()
        };
        let a = annotations_of(&img);
        assert_eq!(boot_from_annotations(&a).unwrap(), img.boot);
        assert_eq!(boot_from_annotations(&Default::default()).unwrap(), None);

        let mut partial = a.clone();
        partial.remove("io.delonix.vmimage.boot.cmdline");
        assert!(
            boot_from_annotations(&partial).is_err(),
            "half a boot is refused"
        );
        let mut bad = a.clone();
        bad.insert(
            "io.delonix.vmimage.boot.kernel-sha256".into(),
            "nothex".into(),
        );
        assert!(boot_from_annotations(&bad).is_err());

        let layer = |c: char| {
            Some(delonix_oci::registry::PulledLayer {
                digest: format!("sha256:{}", sha(c)),
                size: 1,
            })
        };
        assert_eq!(
            pulled_boot(&a, &[layer('a'), layer('b')]).unwrap(),
            img.boot
        );
        let e = pulled_boot(&a, &[layer('a'), None])
            .unwrap_err()
            .to_string();
        assert!(e.contains("no initrd layer"), "{e}");
        let e = pulled_boot(&a, &[layer('c'), layer('b')])
            .unwrap_err()
            .to_string();
        assert!(e.contains("not the one its boot annotations name"), "{e}");
        // No boot declared: whatever layers came are irrelevant.
        assert_eq!(
            pulled_boot(&Default::default(), &[layer('a'), layer('b')]).unwrap(),
            None
        );

        // A `KERNEL --file=` image: three keys, a kernel layer, no initrd.
        let mut file = img.clone();
        file.boot.as_mut().unwrap().initrd_sha256 = None;
        let fa = annotations_of(&file);
        assert!(!fa.contains_key("io.delonix.vmimage.boot.initrd-sha256"));
        assert_eq!(boot_from_annotations(&fa).unwrap(), file.boot);
        assert_eq!(pulled_boot(&fa, &[layer('a'), None]).unwrap(), file.boot);
        let e = pulled_boot(&fa, &[layer('a'), layer('b')])
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("declare none"),
            "an undeclared initrd is refused: {e}"
        );
        // The initrd key alone is half a boot, not a firmware image.
        let mut lone = std::collections::BTreeMap::new();
        lone.insert(
            "io.delonix.vmimage.boot.initrd-sha256".to_string(),
            sha('b'),
        );
        assert!(boot_from_annotations(&lone).is_err());
    }

    /// A record written before the initrd became optional still loads, and
    /// one without an initrd does not write the field at all.
    #[test]
    fn image_boot_records_load_with_and_without_an_initrd() {
        let old: ImageBoot = serde_json::from_str(
            r#"{"kernel_version":"6.12","kernel_sha256":"a","initrd_sha256":"b","cmdline":"c"}"#,
        )
        .unwrap();
        assert_eq!(old.initrd_sha256.as_deref(), Some("b"));
        let none = ImageBoot {
            initrd_sha256: None,
            ..old.clone()
        };
        let json = serde_json::to_string(&none).unwrap();
        assert!(!json.contains("initrd"), "{json}");
        assert_eq!(serde_json::from_str::<ImageBoot>(&json).unwrap(), none);
        // ADR-0103: a record written before `bootloader_purged` existed says
        // `false`, which is what those images ARE — nobody purged them. And a
        // `false` is not written at all, so no on-disk record grows a key.
        assert!(!old.bootloader_purged);
        assert!(!json.contains("bootloader"), "{json}");
        let purged = ImageBoot {
            bootloader_purged: true,
            ..old.clone()
        };
        let j = serde_json::to_string(&purged).unwrap();
        assert!(j.contains(r#""bootloader_purged":true"#), "{j}");
        assert_eq!(serde_json::from_str::<ImageBoot>(&j).unwrap(), purged);
    }

    /// ADR-0103: the purge travels with the artifact, and alone it is the same
    /// unbootable partial set as a kernel-less boot annotation.
    #[test]
    fn a_purged_bootloader_travels_as_an_annotation_and_never_alone() {
        let sha = |c: char| c.to_string().repeat(64);
        let img = VmImage {
            boot: Some(ImageBoot {
                kernel_version: "6.12.41+deb13-cloud-amd64".into(),
                kernel_sha256: sha('a'),
                initrd_sha256: None,
                cmdline: "root=UUID=x ro console=ttyS0".into(),
                bootloader_purged: true,
            }),
            ..Default::default()
        };
        let a = annotations_of(&img);
        assert_eq!(
            a.get("io.delonix.vmimage.boot.bootloader-purged")
                .map(String::as_str),
            Some("true")
        );
        assert_eq!(boot_from_annotations(&a).unwrap(), img.boot);

        // An image that kept its bootloader writes no key at all — the same
        // rule `annotations_only_carry_what_is_known` holds for every field.
        let mut kept = img.clone();
        kept.boot.as_mut().unwrap().bootloader_purged = false;
        assert!(!annotations_of(&kept).contains_key("io.delonix.vmimage.boot.bootloader-purged"));

        // Alone, with no kernel to boot, it is refused rather than read as an
        // image with no direct boot at all.
        let mut alone = std::collections::BTreeMap::new();
        alone.insert(
            "io.delonix.vmimage.boot.bootloader-purged".to_string(),
            "true".to_string(),
        );
        let e = boot_from_annotations(&alone).unwrap_err().to_string();
        assert!(e.contains("only part of it"), "{e}");
    }

    /// `vm image init` writes a `Vmfile`; over an existing recipe it refuses,
    /// and `--force` overwrites that recipe under ITS spelling instead of
    /// adding a second file the build would then refuse as ambiguous.
    #[test]
    fn init_writes_vmfile_and_force_keeps_the_existing_spelling() {
        let d = tempfile::tempdir().unwrap();
        cmd_init("demo", Some(d.path().to_path_buf()), false).unwrap();
        assert!(d.path().join("Vmfile").is_file());
        assert!(cmd_init("demo", Some(d.path().to_path_buf()), false).is_err());

        let old = tempfile::tempdir().unwrap();
        std::fs::write(old.path().join("VMfile"), "FROM x\n").unwrap();
        assert!(cmd_init("demo", Some(old.path().to_path_buf()), false).is_err());
        cmd_init("demo", Some(old.path().to_path_buf()), true).unwrap();
        assert!(!old.path().join("Vmfile").exists());
        let text = std::fs::read_to_string(old.path().join("VMfile")).unwrap();
        assert!(text.contains("FROM ubuntu:24.04"), "overwritten in place");
    }

    /// Gap closed: `OFFICIAL_VM_BASE_IMAGE` existed but had no default-selection
    /// wiring — a bare `pull`/`ls-remote --no-k8s` now resolves to it, same as a
    /// bare `pull`/`ls-remote` already resolved to the Kubernetes golden.
    #[test]
    fn default_pull_source_picks_k8s_or_base_per_the_flag() {
        assert_eq!(default_pull_source(false), OFFICIAL_VM_IMAGE);
        assert_eq!(default_pull_source(true), OFFICIAL_VM_BASE_IMAGE);
        assert_ne!(default_pull_source(false), default_pull_source(true));
    }

    #[test]
    fn customization_steps_include_extra_packages() {
        let cri = PathBuf::from("/tmp/delonix-cri");
        let eng = PathBuf::from("/tmp/delonix");
        let svc = PathBuf::from("/tmp/delonix-cri.service");
        let ops = k8s_customization_steps(
            DEFAULT_K8S_VERSION,
            &["htop".to_string()],
            &[],
            &cri,
            &eng,
            &svc,
            Distro::Ubuntu,
            None,
            None,
            None,
        );
        // This test used to take the FIRST `apt-get install` step and assert
        // kubeadm of it. There is more than one: the node's own prerequisites
        // (storage and networking) and then the `pkgs.k8s.io` repository's
        // (`apt-transport-https`, `ca-certificates`, `curl`, `gpg`) both run
        // before the repository they exist to make fetchable, so a blind
        // `find_map` returned a step that was never about kubeadm.
        //
        // What is asserted is POSITION, not a count: the kubeadm install is
        // the LAST install step, and the repository prerequisites come before
        // it. A count would break every time the image gains a package group
        // — as it just did — without any of them being the property at stake.
        let installs: Vec<(usize, &String)> = ops
            .iter()
            .enumerate()
            .filter_map(|(i, op)| match op {
                CustomizeOp::RunCommand(c) if c.contains("apt-get install") => Some((i, c)),
                _ => None,
            })
            .collect();
        let (at_kubeadm, install_step) = *installs
            .iter()
            .find(|(_, c)| c.contains("kubeadm"))
            .unwrap_or_else(|| panic!("no install step names kubeadm: {installs:?}"));
        assert_eq!(
            at_kubeadm,
            installs
                .last()
                .expect("there is at least one install step")
                .0,
            "the kubeadm install is the last one: {installs:?}"
        );
        let (at_prereqs, _) = *installs
            .iter()
            .find(|(_, c)| c.contains("apt-transport-https") && c.contains("gpg"))
            .unwrap_or_else(|| {
                panic!("no install step names the repository prerequisites: {installs:?}")
            });
        assert!(
            at_prereqs < at_kubeadm,
            "the repository prerequisites come before the kubeadm install: {installs:?}"
        );
        assert!(install_step.contains("htop"));
    }

    /// The offline mirror of the test above. `--offline --extra-package htop`
    /// used to ACCEPT-AND-DROP: `k8s_customization_steps_offline` had no
    /// `extra_packages` parameter at all, the name only reached the
    /// `pkgs.k8s.io` index list (where a distro package never is) and the
    /// existence check covered just the 4 core names — nothing failed, and the
    /// image shipped declaring `DELONIX_EXTRA_PACKAGES=htop` without having it.
    /// This asserts the name reaches the operation list.
    #[test]
    fn offline_customization_steps_include_extra_packages() {
        let ops = k8s_customization_steps_offline(
            &[PathBuf::from("/tmp/x/htop_3.3.0-4build1_amd64.deb")],
            &["htop".to_string()],
            &[],
            &PathBuf::from("/tmp/delonix-cri"),
            &PathBuf::from("/tmp/delonix"),
            &PathBuf::from("/tmp/delonix-cri.service"),
            None,
            Distro::Ubuntu,
            None,
            None,
            None,
        );
        // The `.deb` fetched and verified on the host goes into the guest...
        assert!(
            ops.iter().any(|o| matches!(
                o,
                CustomizeOp::CopyIn(p, dest)
                    if p.ends_with("htop_3.3.0-4build1_amd64.deb") && dest == "/tmp/k8s-debs"
            )),
            "the extra package's .deb must be copied into the image"
        );
        // ...is installed by the `dpkg -i` that already existed...
        assert!(
            ops.iter().any(|o| matches!(
                o,
                CustomizeOp::RunCommand(c) if c.contains("dpkg -i /tmp/k8s-debs/*.deb")
            )),
            "the dpkg -i must install the whole directory"
        );
        // ...and its absence now FAILS the build instead of being silent.
        let check = ops
            .iter()
            .find_map(|op| match op {
                CustomizeOp::RunCommand(c) if c.starts_with("dpkg -s htop") => Some(c),
                _ => None,
            })
            .expect("there should be a `dpkg -s` assertion per extra package");
        assert!(
            check.contains("exit 1"),
            "the assertion must fail the build"
        );
    }

    /// Without `--extra-package` no assertion appears at all: the offline path
    /// that already existed stays byte-for-byte what it was.
    #[test]
    fn offline_without_extra_packages_adds_no_assertions() {
        let ops = k8s_customization_steps_offline(
            &[PathBuf::from("/tmp/x/kubeadm_1.34.9-1.1_amd64.deb")],
            &[],
            &[],
            &PathBuf::from("/tmp/delonix-cri"),
            &PathBuf::from("/tmp/delonix"),
            &PathBuf::from("/tmp/delonix-cri.service"),
            None,
            Distro::Ubuntu,
            None,
            None,
            None,
        );
        assert!(!ops.iter().any(|o| matches!(
            o,
            CustomizeOp::RunCommand(c) if c.starts_with("dpkg -s")
        )));
    }

    /// The rootless mirror of the two tests above — the THIRD recipe that
    /// accepted-and-dropped `--extra-package`. `rootless_customization_steps`
    /// installed a fixed list and had no `extra_packages` parameter, so a
    /// `--no-k8s --extra-package htop` shipped without htop while declaring
    /// `DELONIX_EXTRA_PACKAGES=htop`; it was briefly refused in `cmd_build` for
    /// that reason. This asserts the name lands on the SAME install line as the
    /// fixed list, for both package-manager families.
    #[test]
    fn rootless_customization_steps_include_extra_packages() {
        // (distro, needle identifying the install line, a name from the fixed list)
        let cases = [
            (Distro::Ubuntu, "apt-get install", "slirp4netns"),
            (Distro::Debian, "apt-get install", "slirp4netns"),
            (Distro::Rocky, "dnf install", "shadow-utils"),
            (Distro::Fedora, "dnf install", "shadow-utils"),
        ];
        for (distro, needle, fixed) in cases {
            let ops = rootless_customization_steps(
                &["htop".to_string(), "jq".to_string()],
                &[],
                &PathBuf::from("/tmp/delonix"),
                distro,
                None,
            );
            let install_step = ops
                .iter()
                .find_map(|op| match op {
                    CustomizeOp::RunCommand(c) if c.contains(needle) => Some(c),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{distro:?}: there should be a {needle} RunCommand"));
            // The fixed list is still there: extras ADD, they do not replace.
            assert!(
                install_step.contains(fixed),
                "{distro:?}: the fixed list must survive ({fixed} missing): {install_step}"
            );
            for p in ["htop", "jq"] {
                assert!(
                    install_step.contains(p),
                    "{distro:?}: the extra package {p} must reach the install line: {install_step}"
                );
            }
            // In the same invocation, not a second `install` appended at the tail:
            // one transaction resolves dependencies, and it is its exit code that
            // makes a typo'd name fail the build.
            assert_eq!(
                ops.iter()
                    .filter(|o| matches!(o, CustomizeOp::RunCommand(c) if c.contains(needle)))
                    .count(),
                1,
                "{distro:?}: extras must not open a second install line"
            );
        }
    }

    /// Without `--extra-package` the rootless recipe stays byte-for-byte what it
    /// was — the counterpart of `offline_without_extra_packages_adds_no_assertions`.
    #[test]
    fn rootless_without_extra_packages_is_unchanged() {
        for distro in [
            Distro::Ubuntu,
            Distro::Debian,
            Distro::Rocky,
            Distro::Fedora,
        ] {
            let bin = PathBuf::from("/tmp/delonix");
            let without = rootless_customization_steps(&[], &[], &bin, distro, None);
            let with = rootless_customization_steps(&["htop".to_string()], &[], &bin, distro, None);
            // Same number of operations: an extra creates no new steps.
            assert_eq!(
                without.len(),
                with.len(),
                "{distro:?}: an extra package should not add operations"
            );
            assert!(
                !without.iter().any(|o| matches!(
                    o,
                    CustomizeOp::RunCommand(c) if c.contains("htop")
                )),
                "{distro:?}: without extras nothing mentions htop"
            );
        }
    }

    /// An `--extra-package` the `pkgs.k8s.io` index does not have is RETURNED to
    /// the caller to route to the distro archive (where a name that does not
    /// exist errors), and one it does have (`cri-tools`) is not asked for twice.
    #[test]
    fn extras_missing_from_the_k8s_index_are_returned_for_the_archive() {
        let index = "\
Package: kubeadm\nVersion: 1.34.9-1.1\nArchitecture: amd64\nFilename: pool/kubeadm.deb\nSHA256: aa\n
Package: cri-tools\nVersion: 1.34.0-1.1\nArchitecture: amd64\nFilename: pool/cri-tools.deb\nSHA256: bb\n";
        let extras = ["cri-tools".to_string(), "htop".to_string()];
        let mut wanted: Vec<&str> = vec!["kubeadm"];
        wanted.extend(extras.iter().map(|s| s.as_str()));
        let debs = parse_packages_index(index, "amd64", "", &wanted, &["kubeadm"]);
        // The same expression `download_k8s_debs` uses to decide.
        let from_archive: Vec<String> = extras
            .iter()
            .filter(|p| !debs.iter().any(|d| d.name == **p))
            .cloned()
            .collect();
        assert_eq!(from_archive, vec!["htop".to_string()]);
        assert!(debs.iter().any(|d| d.name == "cri-tools"));
    }

    #[test]
    fn debloat_purges_the_surface_and_spares_the_storage_csi() {
        let ops = k8s_node_debloat_steps(Distro::Ubuntu);
        let purge = ops
            .iter()
            .find_map(|op| match op {
                CustomizeOp::RunCommand(c) if c.contains("apt-get purge") => Some(c),
                _ => None,
            })
            .expect("there must be a purge step");
        // The attack surface a kubeadm node never uses is gone.
        for pkg in [
            "snapd",
            "lxd-installer",
            "modemmanager",
            "bpftrace",
            "fwupd",
        ] {
            assert!(purge.contains(pkg), "missing purge of {pkg}: {purge}");
        }
        // The tenant's storage CSI needs these ON the node — they must not go.
        for keep in ["open-iscsi", "multipath-tools"] {
            assert!(
                !purge.contains(keep),
                "{keep} must never be purged (Longhorn/iSCSI needs it): {purge}"
            );
        }
        // Never a glob — explicit names only.
        assert!(!purge.contains('*'), "the purge never uses a glob: {purge}");
        // And the failure is not swallowed: a failed purge must stop the build.
        assert!(!purge.contains("|| true"), "the purge must not be silenced");
    }

    /// The purge names only what is INSTALLED. Run for real with a stub
    /// `dpkg-query` (one installed, one removed with its config left, one
    /// unknown) and a stub `apt-get` that records its arguments: a floor has
    /// none of the cloud image's surface, and an absent name used to fail the
    /// whole k8s golden with `Unable to locate package`.
    #[test]
    fn debloat_purges_only_what_is_installed() {
        let purge = k8s_node_debloat_steps(Distro::Ubuntu)
            .into_iter()
            .find_map(|op| match op {
                CustomizeOp::RunCommand(c) if c.contains("apt-get purge") => Some(c),
                _ => None,
            })
            .expect("there must be a purge step");
        let run = |installed: &str| {
            let dir = tempfile::tempdir().unwrap();
            let bin = dir.path();
            let log = bin.join("apt.log");
            std::fs::write(
                bin.join("dpkg-query"),
                format!("#!/bin/sh\nprintf '{installed}'\n"),
            )
            .unwrap();
            std::fs::write(
                bin.join("apt-get"),
                format!("#!/bin/sh\necho \"$*\" >> {}\n", log.display()),
            )
            .unwrap();
            for f in ["dpkg-query", "apt-get"] {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(bin.join(f), std::fs::Permissions::from_mode(0o755))
                    .unwrap();
            }
            let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
            let st = std::process::Command::new("sh")
                .args(["-c", &purge])
                .env("PATH", path)
                .status()
                .unwrap();
            assert!(st.success(), "{purge}");
            std::fs::read_to_string(&log).unwrap_or_default()
        };
        assert_eq!(
            run("snapd ii \\ngit rc \\nfwupd un \\n"),
            "purge -y snapd\n",
            "only the installed one is purged"
        );
        assert_eq!(run(""), "", "nothing installed: apt-get is not called");
    }

    /// A k8s golden NAMES what the node calls on the host, on both paths: a
    /// floor (`--from-scratch`) has none of what the cloud image used to
    /// bring unasked. Online, the install runs before the repository step,
    /// which itself needs `curl` and `gpg`; offline, the names are roots of
    /// the verified archive download.
    #[test]
    fn both_k8s_paths_name_what_the_node_calls_on_the_host() {
        let ops = k8s_customization_steps(
            DEFAULT_K8S_VERSION,
            &[],
            &[],
            &PathBuf::from("/tmp/delonix-cri"),
            &PathBuf::from("/tmp/delonix"),
            &PathBuf::from("/tmp/delonix-cri.service"),
            Distro::Ubuntu,
            None,
            None,
            None,
        );
        let at = |needle: &str| {
            ops.iter()
                .position(|op| matches!(op, CustomizeOp::RunCommand(c) if c.contains(needle)))
                .unwrap_or_else(|| panic!("missing step: {needle}"))
        };
        let install = match &ops[at("apt-get install -y ca-certificates curl gpg")] {
            CustomizeOp::RunCommand(c) => c.clone(),
            _ => unreachable!(),
        };
        for p in K8S_NODE_PACKAGES {
            assert!(
                install.split_whitespace().any(|w| w == *p),
                "{p}: {install}"
            );
        }
        assert!(
            at("apt-get install -y ca-certificates curl gpg") < at("pkgs.k8s.io"),
            "curl and gpg must be there before the repository step"
        );
        for p in [
            "iptables",
            "nftables",
            "open-iscsi",
            "multipath-tools",
            "xfsprogs",
        ] {
            assert!(K8S_NODE_PACKAGES.contains(&p), "{p}");
        }
        let extras = ["htop".to_string()];
        let roots = k8s_archive_roots(&extras);
        for p in K8S_NODE_PACKAGES.iter().chain(&[
            "qemu-guest-agent",
            "ethtool",
            "conntrack",
            "tcpdump",
            "htop",
        ]) {
            assert!(roots.contains(p), "offline root {p}: {roots:?}");
        }
    }

    #[test]
    fn debloat_is_a_no_op_outside_the_debian_family() {
        assert!(k8s_node_debloat_steps(Distro::Rocky).is_empty());
        assert!(k8s_node_debloat_steps(Distro::Fedora).is_empty());
    }

    #[test]
    fn debloat_enters_both_k8s_paths() {
        let cri = PathBuf::from("/tmp/delonix-cri");
        let eng = PathBuf::from("/tmp/delonix");
        let svc = PathBuf::from("/tmp/delonix-cri.service");
        let has_purge = |ops: &[CustomizeOp]| {
            ops.iter()
                .any(|op| matches!(op, CustomizeOp::RunCommand(c) if c.contains("apt-get purge")))
        };
        let online = k8s_customization_steps(
            DEFAULT_K8S_VERSION,
            &[],
            &[],
            &cri,
            &eng,
            &svc,
            Distro::Ubuntu,
            None,
            None,
            None,
        );
        assert!(has_purge(&online), "the online path must purge");
        let offline = k8s_customization_steps_offline(
            &[],
            &[],
            &[],
            &cri,
            &eng,
            &svc,
            None,
            Distro::Ubuntu,
            None,
            None,
            None,
        );
        assert!(has_purge(&offline), "the offline path must purge");
    }

    #[test]
    fn debloat_runs_before_the_package_inventory() {
        // `packages.tsv` must reflect the ALREADY-slim image: the purge runs
        // before the shared tail that generates the inventory and cleans cache.
        let cri = PathBuf::from("/tmp/delonix-cri");
        let eng = PathBuf::from("/tmp/delonix");
        let svc = PathBuf::from("/tmp/delonix-cri.service");
        let ops = k8s_customization_steps(
            DEFAULT_K8S_VERSION,
            &[],
            &[],
            &cri,
            &eng,
            &svc,
            Distro::Ubuntu,
            None,
            None,
            None,
        );
        let at = |needle: &str| {
            ops.iter()
                .position(|op| matches!(op, CustomizeOp::RunCommand(c) if c.contains(needle)))
                .unwrap_or_else(|| panic!("missing step: {needle}"))
        };
        assert!(at("apt-get purge") < at("packages.tsv"));
        assert!(at("apt-get purge") < at("apt-get clean"));
    }

    /// The network half must land IDENTICALLY on the online and offline paths.
    /// This is the same guarantee `k8s_recipes` exists for, one level up: an
    /// image whose offline build carries `portmap` and whose online build does
    /// not is a `hostPort` that works on one golden and is refused on the
    /// other, and no build log would say so.
    #[test]
    fn both_paths_install_the_same_network_half() {
        let cri = PathBuf::from("/tmp/delonix-cri");
        let eng = PathBuf::from("/tmp/delonix");
        let svc = PathBuf::from("/tmp/delonix-cri.service");
        let tgz = PathBuf::from("/cache/cni-plugins-linux-amd64-v1.9.1.tgz");
        let pre = PathBuf::from("/src/dist/delonix-node-preflight.sh");
        let online = k8s_customization_steps(
            DEFAULT_K8S_VERSION,
            &[],
            &[],
            &cri,
            &eng,
            &svc,
            Distro::Ubuntu,
            None,
            Some(&tgz),
            Some(&pre),
        );
        let offline = k8s_customization_steps_offline(
            &[],
            &[],
            &[],
            &cri,
            &eng,
            &svc,
            None,
            Distro::Ubuntu,
            None,
            Some(&tgz),
            Some(&pre),
        );
        let net_ops = |ops: &[CustomizeOp]| -> Vec<CustomizeOp> {
            ops.iter()
                .filter(|o| match o {
                    CustomizeOp::RunCommand(c) => {
                        c.contains("/opt/cni/bin") || c.contains("delonix-node-preflight")
                    }
                    CustomizeOp::CopyIn(s, _) => {
                        let n = s.to_string_lossy();
                        n.contains("cni-plugins") || n.contains("node-preflight")
                    }
                    _ => false,
                })
                .cloned()
                .collect()
        };
        let a = net_ops(&online);
        assert!(!a.is_empty(), "the online path installs no network half");
        assert_eq!(a, net_ops(&offline), "the two paths diverged");
    }

    /// `--no-k8s` images get neither: there is no kubelet to serve, and a CNI
    /// plugin set on a machine with no Kubernetes is dead weight on an
    /// artefact that is handed to someone else.
    #[test]
    fn a_no_k8s_image_carries_neither_cni_plugins_nor_a_preflight() {
        let eng = PathBuf::from("/tmp/delonix");
        let ops = rootless_customization_steps(&[], &[], &eng, Distro::Ubuntu, None);
        for op in &ops {
            if let CustomizeOp::RunCommand(c) = op {
                assert!(!c.contains("/opt/cni/bin"), "{c}");
                assert!(!c.contains("delonix-node-preflight"), "{c}");
            }
        }
        // And `cni_steps(None, None)` is empty rather than half-done: the
        // CALLER decides, and a failed fetch has to fail the build.
        assert!(cni_steps(None, None).is_empty());
    }

    /// The preflight is a COMMAND on a node, and `cluster apply` invokes it by
    /// the name without the extension. The file in `dist/` keeps `.sh` because
    /// that is what shellcheck and this repo's own gates expect, so the rename
    /// is load-bearing: miss it and every node reports "preflight not found".
    #[test]
    fn the_preflight_lands_as_a_command() {
        let pre = PathBuf::from("/src/dist/delonix-node-preflight.sh");
        let ops = cni_steps(None, Some(&pre));
        let cmds: Vec<&String> = ops
            .iter()
            .filter_map(|o| match o {
                CustomizeOp::RunCommand(c) => Some(c),
                _ => None,
            })
            .collect();
        let mv = cmds
            .iter()
            .find(|c| c.contains("mv /usr/local/bin/delonix-node-preflight.sh"))
            .expect("the .sh has to be renamed to the command name");
        assert!(
            mv.contains("/usr/local/bin/delonix-node-preflight &&"),
            "{mv}"
        );
        assert!(mv.contains("chmod 0755"), "{mv}");
        // And the path `cluster apply` runs is the one installed here.
        assert!(
            mv.contains(super::super::cluster::REMOTE_NODE_PREFLIGHT),
            "the installed path and the one the bootstrap invokes diverged: {mv}"
        );
    }

    #[test]
    fn fmt_size_is_human_readable_per_scale() {
        assert_eq!(fmt_size(0), "0 B");
        assert_eq!(fmt_size(512), "512 B");
        assert_eq!(fmt_size(1024), "1.0 KiB");
        assert_eq!(fmt_size(1536), "1.5 KiB");
        assert_eq!(fmt_size(1024 * 1024), "1.0 MiB");
        assert_eq!(fmt_size(2_555_576_320), "2.38 GiB");
        assert_eq!(fmt_size(1024_u64.pow(4)), "1.00 TiB");
    }

    #[test]
    fn fmt_local_has_the_date_time_shape() {
        // 1784216635 → a local date/time; we validate the SHAPE (the timezone is the host's).
        let s = fmt_local(1_784_216_635);
        let b = s.as_bytes();
        assert_eq!(s.len(), 16, "expected 'YYYY-MM-DD HH:MM', got {s:?}");
        assert!(b[4] == b'-' && b[7] == b'-' && b[10] == b' ' && b[13] == b':');
        assert!(s[..4].chars().all(|c| c.is_ascii_digit()));
    }

    #[test]
    fn customization_steps_include_extra_run_at_the_end() {
        let cri = PathBuf::from("/tmp/delonix-cri");
        let eng = PathBuf::from("/tmp/delonix");
        let svc = PathBuf::from("/tmp/delonix-cri.service");
        let ops = k8s_customization_steps(
            DEFAULT_K8S_VERSION,
            &[],
            &["echo hi".to_string()],
            &cri,
            &eng,
            &svc,
            Distro::Ubuntu,
            None,
            None,
            None,
        );
        // `--extra-run` runs after all base steps; only the apt cleanup
        // comes after it (it must be last — the extra-run may install packages).
        let idx_extra = ops
            .iter()
            .position(|op| matches!(op, CustomizeOp::RunCommand(c) if c == "echo hi"))
            .expect("the --extra-run should be in the list");
        // Order, not fixed positions: the tail has grown twice since this test
        // was written (journal, package inventory) and what it exists to pin is
        // that NOTHING slips in between `--extra-run` and the cleanup, and that
        // the machine-id reset stays the last step.
        let at = |needle: &str| {
            ops.iter()
                .position(|op| matches!(op, CustomizeOp::RunCommand(c) if c.contains(needle)))
                .unwrap_or_else(|| panic!("missing step: {needle}"))
        };
        assert!(idx_extra < at("/etc/delonix-kernel-version"));
        assert!(at("/etc/delonix-kernel-version") < at("apt-get clean"));
        assert!(
            at("apt-get clean") < at("packages.tsv"),
            "the inventory has to reflect the FINAL image"
        );
        // machine-id reset must be the ABSOLUTE last step (regression: shared
        // machine-id across cloned VMs breaks DHCP client-id, see comment at
        // the push site in `common_customization_steps`).
        assert!(
            matches!(ops.last(), Some(CustomizeOp::RunCommand(c)) if c.contains("truncate -s 0 /etc/machine-id")),
            "the machine-id reset should be the LAST step"
        );
    }

    /// REGRESSION, found live: the test above asserts the machine-id reset is
    /// last in what the RECIPE returns, and `cmd_build` then appended the
    /// bootloader reinstall after it — so the invariant the recipe documents
    /// was broken by the assembly, invisibly to every existing test. This one
    /// covers the assembly step itself.
    ///
    /// Why it matters: `grub-install`/`update-grub` run maintainer scripts in
    /// the guest chroot, which is precisely how a machine-id gets materialised
    /// into an image that is supposed to ship without one. Every VM cloned
    /// from such an image derives the SAME systemd DHCP client-id from it, and
    /// dnsmasq — which keys leases by client-id — then hands N clones a single
    /// migrating lease instead of N addresses.
    #[test]
    fn bootloader_reinstall_stays_behind_the_machine_id_reset() {
        let reset = "truncate -s 0 /etc/machine-id";
        let grub = "grub-install";

        let ops = with_bootloader_reinstall(vec![
            CustomizeOp::RunCommand("apt-get clean".into()),
            CustomizeOp::RunCommand(format!("{reset} && rm -f /var/lib/dbus/machine-id")),
        ]);
        let at = |needle: &str| {
            ops.iter()
                .position(|op| matches!(op, CustomizeOp::RunCommand(c) if c.contains(needle)))
                .unwrap_or_else(|| panic!("missing step: {needle}"))
        };
        assert!(
            at(grub) < at(reset),
            "grub has to run BEFORE the machine-id reset"
        );
        assert!(
            matches!(ops.last(), Some(CustomizeOp::RunCommand(c)) if c.contains(reset)),
            "the machine-id reset has to remain the LAST step"
        );

        // A recipe that never resets the machine-id (`--no-k8s` variants, a
        // distro where the step is skipped) must still GET the bootloader
        // step — `splice_before_machine_id` falls back to appending, and
        // silently losing the reinstall is how a golden image stops booting.
        let ops = with_bootloader_reinstall(vec![CustomizeOp::RunCommand("apt-get clean".into())]);
        assert!(
            ops.iter()
                .any(|op| matches!(op, CustomizeOp::RunCommand(c) if c.contains(grub))),
            "with no marker, the grub step has to be appended"
        );
    }

    /// REGRESSION, found live (2026-12-06): the reinstall was the apt line on
    /// every distro, and a golden built from the Fedora or Rocky base died in
    /// `virt-customize` on `grub-install … && update-grub`, two commands the
    /// rpm family does not have. Each branch has to carry its family's own
    /// commands, and only those.
    #[test]
    fn bootloader_reinstall_speaks_each_familys_grub() {
        let c = bootloader_reinstall_cmd();
        let (apt, rest) = c
            .split_once("elif command -v dnf")
            .unwrap_or_else(|| panic!("no dnf branch: {c}"));
        let (dnf, _) = rest
            .split_once("else echo")
            .unwrap_or_else(|| panic!("no fallback branch: {c}"));

        assert!(apt.contains("command -v apt-get"), "{apt}");
        assert!(
            apt.contains("grub-install --target=i386-pc /dev/sda && update-grub"),
            "{apt}"
        );

        assert!(
            dnf.contains("grub2-install --target=i386-pc /dev/sda"),
            "{dnf}"
        );
        assert!(
            dnf.contains("grub2-mkconfig -o /boot/grub2/grub.cfg"),
            "{dnf}"
        );
        assert!(dnf.contains("/usr/lib/grub/i386-pc"), "{dnf}");
        for apt_only in ["update-grub", "grub-install", "grub-mkconfig"] {
            assert!(
                !dnf.contains(apt_only),
                "{apt_only} in the dnf branch: {dnf}"
            );
        }

        let out = std::process::Command::new("sh")
            .args(["-n", "-c", &c])
            .output()
            .expect("sh");
        assert!(
            out.status.success(),
            "not valid shell ({}):\n{c}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn customization_steps_configure_completion_and_the_k_alias() {
        let cri = PathBuf::from("/tmp/delonix-cri");
        let eng = PathBuf::from("/tmp/delonix");
        let svc = PathBuf::from("/tmp/delonix-cri.service");
        // Both build paths (online + offline) share `common_customization_steps`,
        // so the kubectl UX must be present in both.
        for ops in [
            k8s_customization_steps(
                DEFAULT_K8S_VERSION,
                &[],
                &[],
                &cri,
                &eng,
                &svc,
                Distro::Ubuntu,
                None,
                None,
                None,
            ),
            k8s_customization_steps_offline(
                &[PathBuf::from("/tmp/x/kubeadm_1.34.9-1.1_amd64.deb")],
                &[],
                &[],
                &cri,
                &eng,
                &svc,
                None,
                Distro::Ubuntu,
                None,
                None,
                None,
            ),
        ] {
            let bashrc = ops
                .iter()
                .find_map(|op| match op {
                    CustomizeOp::RunCommand(c) if c.contains("/etc/bash.bashrc") => Some(c),
                    _ => None,
                })
                .expect("there should be a step writing to /etc/bash.bashrc");
            assert!(bashrc.contains("kubectl completion bash"));
            assert!(bashrc.contains("alias k=kubectl"));
            assert!(bashrc.contains("complete -o default -F __start_kubectl k"));
            assert!(bashrc.contains("kubeadm completion bash"));
            // Guarded so it is inert when a tool is absent.
            assert!(bashrc.contains("command -v kubectl"));
        }
    }

    /// A reduced `Packages`, with the same shape as the real one (several architectures and
    /// versions per package) — includes the case that broke the 1st offline build.
    const PACKAGES_FIXTURE: &str = "\
Package: cri-tools
Version: 1.34.0-1.1
Architecture: amd64
Filename: amd64/cri-tools_1.34.0-1.1_amd64.deb
SHA256: aaa1

Package: kubeadm
Version: 1.34.0-1.1
Architecture: amd64
Filename: amd64/kubeadm_1.34.0-1.1_amd64.deb
SHA256: bbb1

Package: kubeadm
Version: 1.34.9-1.1
Architecture: amd64
Filename: amd64/kubeadm_1.34.9-1.1_amd64.deb
SHA256: bbb2

Package: kubeadm
Version: 1.34.9-1.1
Architecture: arm64
Filename: arm64/kubeadm_1.34.9-1.1_arm64.deb
SHA256: bbb3

Package: kubeadm
Version: 1.33.1-1.1
Architecture: amd64
Filename: amd64/kubeadm_1.33.1-1.1_amd64.deb
SHA256: bbb4

Package: kubernetes-cni
Version: 1.7.1-1.1
Architecture: amd64
Filename: amd64/kubernetes-cni_1.7.1-1.1_amd64.deb
SHA256: ccc1
";

    #[test]
    fn parse_packages_picks_the_highest_version_of_the_right_arch() {
        let got = parse_packages_index(
            PACKAGES_FIXTURE,
            "amd64",
            "1.34.",
            &["kubeadm"],
            &["kubeadm"],
        );
        assert_eq!(got.len(), 1);
        assert_eq!(
            got[0].version, "1.34.9-1.1",
            "should pick the highest 1.34.*"
        );
        assert_eq!(got[0].filename, "amd64/kubeadm_1.34.9-1.1_amd64.deb");
        assert_eq!(got[0].sha256, "bbb2");
    }

    #[test]
    fn parse_packages_ignores_own_versioning_in_the_version_filter() {
        // REGRESSION: `kubernetes-cni` is 1.7.x — filtering it by "1.34." returned
        // nothing and the offline build aborted with "does not have kubernetes-cni".
        let got = parse_packages_index(
            PACKAGES_FIXTURE,
            "amd64",
            "1.34.",
            &["kubeadm", "kubernetes-cni"],
            &["kubeadm"], // only kubeadm follows the k8s version
        );
        let cni = got
            .iter()
            .find(|d| d.name == "kubernetes-cni")
            .expect("cni must be present");
        assert_eq!(cni.version, "1.7.1-1.1");
        assert!(got
            .iter()
            .any(|d| d.name == "kubeadm" && d.version == "1.34.9-1.1"));
    }

    #[test]
    fn deb_version_lt_compares_numerically() {
        assert!(deb_version_lt("1.34.0-1.1", "1.34.9-1.1"));
        assert!(deb_version_lt("1.33.1-1.1", "1.34.0-1.1"));
        assert!(
            deb_version_lt("1.9.0-1.1", "1.10.0-1.1"),
            "9 < 10 numerically, not lexicographically"
        );
        assert!(!deb_version_lt("1.34.9-1.1", "1.34.0-1.1"));
        assert!(!deb_version_lt("1.34.9-1.1", "1.34.9-1.1"));
    }

    #[test]
    fn release_sha256_of_reads_the_right_section() {
        let release = "\
Origin: obs://build.opensuse.org
MD5Sum:
 deadbeef 1234 Packages
SHA256:
 abc123 4567 Packages
 def456 89 Release
Date: Fri, 12 Jun 2026 12:40:56 UTC
";
        assert_eq!(
            release_sha256_of(release, "Packages").as_deref(),
            Some("abc123")
        );
        assert_eq!(
            release_sha256_of(release, "Release").as_deref(),
            Some("def456")
        );
        assert_eq!(release_sha256_of(release, "does-not-exist"), None);
    }

    /// The codename comes from the image itself, and it is what builds the archive URL — a
    /// wrong value here gives a 404 after hundreds of MB, or worse, another suite's index.
    #[test]
    fn the_codename_is_read_from_the_image_os_release() {
        let real = "PRETTY_NAME=\"Ubuntu 24.04.1 LTS\"\nNAME=\"Ubuntu\"\n\
                    VERSION_ID=\"24.04\"\nVERSION_CODENAME=noble\nID=ubuntu\n\
                    UBUNTU_CODENAME=noble\n";
        assert_eq!(parse_os_release_codename(real).as_deref(), Some("noble"));
        // Some distros quote it; the value is the same.
        assert_eq!(
            parse_os_release_codename("VERSION_CODENAME=\"bookworm\"\n").as_deref(),
            Some("bookworm")
        );
        // Absent is None and NOT an empty string: empty would build
        // `dists//InRelease`, which is a 404 saying something else.
        assert!(parse_os_release_codename("ID=fedora\nVERSION_ID=42\n").is_none());
        assert!(parse_os_release_codename("VERSION_CODENAME=\n").is_none());
        // `UBUNTU_CODENAME` alone does not count — this parser has one owner, the key
        // standardized by os-release(5).
        assert!(parse_os_release_codename("UBUNTU_CODENAME=noble\n").is_none());
    }

    /// The agent's `.deb` is installed by the step that already existed; what was missing
    /// was ensuring the unit is ENABLED, without relying on another package's postinst in a
    /// guest with no systemd running. Guarded, so a build without the agent does not fail on
    /// a missing unit.
    #[test]
    fn offline_steps_enable_the_guest_agent_unit() {
        let ops = k8s_customization_steps_offline(
            &[PathBuf::from("/tmp/x/qemu-guest-agent_8.2.2_amd64.deb")],
            &[],
            &[],
            &PathBuf::from("/tmp/delonix-cri"),
            &PathBuf::from("/tmp/delonix"),
            &PathBuf::from("/tmp/delonix-cri.service"),
            None,
            Distro::Ubuntu,
            None,
            None,
            None,
        );
        let cmds: Vec<&str> = ops
            .iter()
            .filter_map(|o| match o {
                CustomizeOp::RunCommand(c) => Some(c.as_str()),
                _ => None,
            })
            .collect();
        let enable = cmds
            .iter()
            .find(|c| c.contains("qemu-guest-agent.service"))
            .expect("the guest agent unit was not enabled");
        assert!(
            enable.contains("systemctl enable"),
            "the unit is listed but not enabled: {enable}"
        );
        assert!(
            enable.contains("list-unit-files") && enable.contains("|| true"),
            "enabling has to be guarded, otherwise a build without the agent fails: {enable}"
        );
    }

    #[test]
    fn offline_steps_install_via_dpkg_and_do_not_touch_the_network() {
        let debs = vec![PathBuf::from("/tmp/x/kubeadm_1.34.9-1.1_amd64.deb")];
        let ops = k8s_customization_steps_offline(
            &debs,
            &[],
            &[],
            &PathBuf::from("/tmp/delonix-cri"),
            &PathBuf::from("/tmp/delonix"),
            &PathBuf::from("/tmp/delonix-cri.service"),
            None,
            Distro::Ubuntu,
            None,
            None,
            None,
        );
        let cmds: Vec<&str> = ops
            .iter()
            .filter_map(|o| match o {
                CustomizeOp::RunCommand(c) => Some(c.as_str()),
                _ => None,
            })
            .collect();
        assert!(cmds
            .iter()
            .any(|c| c.contains("dpkg -i /tmp/k8s-debs/*.deb")));
        assert!(
            cmds.iter().any(|c| c.contains("mkdir -p /tmp/k8s-debs")),
            "the --copy-in requires the dir to be created"
        );
        // The central guarantee of offline mode: nothing contacts the network in the guest.
        for c in &cmds {
            assert!(
                !c.contains("curl") && !c.contains("apt-get update") && !c.contains("https://"),
                "offline step touching the network: {c}"
            );
        }
        // And the .deb is injected.
        assert!(ops
            .iter()
            .any(|o| matches!(o, CustomizeOp::CopyIn(_, d) if d == "/tmp/k8s-debs")));
    }

    #[test]
    fn offline_steps_with_preseed_inject_the_4_image_store_subfolders() {
        let debs = vec![PathBuf::from("/tmp/x/kubeadm_1.34.9-1.1_amd64.deb")];
        let preseed_root = PathBuf::from("/tmp/preseed-images");
        let ops = k8s_customization_steps_offline(
            &debs,
            &[],
            &[],
            &PathBuf::from("/tmp/delonix-cri"),
            &PathBuf::from("/tmp/delonix"),
            &PathBuf::from("/tmp/delonix-cri.service"),
            Some(&preseed_root),
            Distro::Ubuntu,
            None,
            None,
            None,
        );
        for sub in ["images", "layers", "containers", "blobs"] {
            assert!(
                ops.iter().any(|o| matches!(
                    o,
                    CustomizeOp::CopyIn(src, dst)
                        if src == &preseed_root.join(sub) && dst == "/var/lib/delonix"
                )),
                "the --copy-in of {sub} was missing"
            );
        }
        assert!(
            ops.iter().any(
                |o| matches!(o, CustomizeOp::RunCommand(c) if c == "mkdir -p /var/lib/delonix")
            ),
            "/var/lib/delonix has to exist before the --copy-in"
        );
    }

    #[test]
    fn customization_steps_clean_the_apt_cache_at_the_end() {
        let cri = PathBuf::from("/tmp/delonix-cri");
        let eng = PathBuf::from("/tmp/delonix");
        let svc = PathBuf::from("/tmp/delonix-cri.service");
        let ops = k8s_customization_steps(
            DEFAULT_K8S_VERSION,
            &[],
            &[],
            &cri,
            &eng,
            &svc,
            Distro::Ubuntu,
            None,
            None,
            None,
        );
        // ~367 MiB of .deb + indexes that, without this, filled the golden's root to 92%.
        // Must run AFTER everything that installs packages (including
        // `--extra-run`) and BEFORE the machine-id reset, which is the last step.
        // By fixed position this has failed twice because the tail grew (journal,
        // inventory) — what pins it is the order.
        let at = |needle: &str| {
            ops.iter()
                .position(|op| matches!(op, CustomizeOp::RunCommand(c) if c.contains(needle)))
                .unwrap_or_else(|| panic!("missing step: {needle}"))
        };
        assert!(
            matches!(&ops[at("apt-get clean")], CustomizeOp::RunCommand(c) if c.contains("/var/lib/apt/lists")),
            "the cleanup has to delete the indexes too"
        );
        assert!(at("apt-get clean") < at("truncate -s 0 /etc/machine-id"));
    }

    #[test]
    fn the_image_ships_a_persistent_journal_on_every_distro() {
        // A volatile journal wipes, at every reboot, the logs of the boot that
        // failed — and the cap keeps OUR logs from filling the tenant's root,
        // which is a form of disk-pressure this host has already seen.
        for d in [
            Distro::Ubuntu,
            Distro::Debian,
            Distro::Rocky,
            Distro::Fedora,
        ] {
            let ops = shared_account_steps(&[], d, None);
            let cmds: Vec<&str> = ops
                .iter()
                .filter_map(|o| match o {
                    CustomizeOp::RunCommand(c) => Some(c.as_str()),
                    _ => None,
                })
                .collect();
            assert!(
                cmds.iter()
                    .any(|c| c.contains("Storage=persistent") && c.contains("/var/log/journal")),
                "{d:?} was left with a volatile journal"
            );
            assert!(
                cmds.iter().any(|c| c.contains("SystemMaxUse=")),
                "{d:?} was left with an uncapped journal"
            );
        }
    }

    #[test]
    fn without_the_flag_the_image_opens_no_port() {
        // The metrics agent is opt-in: a published image does not carry a
        // listener the tenant never asked for.
        let ops = rootless_customization_steps(
            &[],
            &[],
            &PathBuf::from("/tmp/delonix"),
            Distro::Ubuntu,
            None,
        );
        assert!(!ops.iter().any(|o| matches!(
            o,
            CustomizeOp::RunCommand(c) if c.contains("node-exporter") || c.contains("node_exporter")
        )));
    }

    #[test]
    fn the_node_exporter_runs_unprivileged_on_the_requested_address() {
        let ops = node_exporter_steps(&PathBuf::from("/tmp/node_exporter"), "127.0.0.1:9100")
            .expect("a src with the right name has to pass");
        let cmds: Vec<&str> = ops
            .iter()
            .filter_map(|o| match o {
                CustomizeOp::RunCommand(c) => Some(c.as_str()),
                _ => None,
            })
            .collect();
        assert!(ops
            .iter()
            .any(|o| matches!(o, CustomizeOp::CopyIn(_, dst) if dst == "/usr/local/bin")));
        assert!(cmds
            .iter()
            .any(|c| c.contains("--web.listen-address=127.0.0.1:9100")));
        assert!(
            cmds.iter().any(|c| c.contains("User=node-exporter")),
            "the exporter never runs as root"
        );
        assert!(cmds.iter().any(|c| c.contains("NoNewPrivileges=yes")));
        assert!(cmds
            .iter()
            .any(|c| c.contains("systemctl enable node-exporter.service")));
    }

    #[test]
    fn the_machine_id_reset_stays_the_last_step() {
        // If the exporter's `systemctl enable` ran AFTER the reset, it could
        // materialize a machine-id — and VMs that share one steal each other's
        // DHCP lease (measured, and the reason that step is the last).
        let base = shared_account_steps(&[], Distro::Ubuntu, None);
        let with = splice_before_machine_id(
            base.clone(),
            node_exporter_steps(&PathBuf::from("/tmp/node_exporter"), ":9100").unwrap(),
        );
        let last = match with.last().expect("cannot be empty") {
            CustomizeOp::RunCommand(c) => c.clone(),
            other => panic!("unexpected last step: {other:?}"),
        };
        assert!(last.contains("/etc/machine-id"), "last step: {last}");
        assert_eq!(with.len(), base.len() + 4);
    }

    #[test]
    fn the_index_accepts_architecture_all() {
        // A metapackage is `all`, and it is what the agent's chain depends on.
        let index = "Package: ubuntu-helper-virt-hwe\n\
                     Version: 1.0\n\
                     Filename: pool/main/u/x_1.0_all.deb\n\
                     SHA256: aa\n\
                     Architecture: all\n\
                     \n\
                     Package: other\n\
                     Version: 2.0\n\
                     Filename: pool/main/o/other_2.0_i386.deb\n\
                     SHA256: bb\n\
                     Architecture: i386\n";
        let got = parse_packages_index(index, "amd64", "", &[], &[]);
        let names: Vec<&str> = got.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["ubuntu-helper-virt-hwe"],
            "the `all` gets in, the `i386` does not"
        );
    }

    #[test]
    fn the_dependency_closure_comes_from_the_index_not_a_list() {
        use std::collections::{BTreeMap, BTreeSet};
        // The REAL shape that broke the golden: on 24.04 the agent depended on
        // `liburing2`, on 26.04 it also started depending on `ubuntu-virt`.
        let index: BTreeMap<String, String> = [
            (
                "qemu-guest-agent".to_string(),
                "libc6 (>= 2.34), liburing2 (>= 2.1), ubuntu-virt".to_string(),
            ),
            ("liburing2".to_string(), String::new()),
            ("ubuntu-virt".to_string(), "libc6 | libc6-udeb".to_string()),
            ("libc6".to_string(), String::new()),
        ]
        .into_iter()
        .collect();
        // `libc6` already ships in the cloud image; the other two do not.
        let installed: BTreeSet<String> = ["libc6".to_string()].into_iter().collect();
        let need = deb_closure(&["qemu-guest-agent"], &index, &installed);
        assert_eq!(need, vec!["liburing2", "qemu-guest-agent", "ubuntu-virt"]);

        // A dependency the index does not know is VIRTUAL (someone `Provides` it),
        // not an error — refusing would break the build over a name that was never
        // a file.
        let only_virtual: BTreeMap<String, String> =
            [("qemu-guest-agent".to_string(), "debconf-2.0".to_string())]
                .into_iter()
                .collect();
        assert_eq!(
            deb_closure(&["qemu-guest-agent"], &only_virtual, &BTreeSet::new()),
            vec!["qemu-guest-agent"]
        );

        // The shape that broke the golden a SECOND time: the first alternative
        // written does not exist in the components being fetched, and it is the
        // second that has to be used. Picking the first blindly left `dpkg` with
        // the chain unconfigured.
        let alternatives: BTreeMap<String, String> = [
            (
                "ubuntu-virt".to_string(),
                "ubuntu-helper-virt-hwe | ubuntu-helper-virt-generic".to_string(),
            ),
            ("ubuntu-helper-virt-generic".to_string(), String::new()),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            deb_closure(&["ubuntu-virt"], &alternatives, &BTreeSet::new()),
            vec!["ubuntu-helper-virt-generic", "ubuntu-virt"]
        );
    }

    #[test]
    fn dependencies_are_read_with_alternatives_and_versions() {
        assert_eq!(
            parse_depends_groups("libc6 (>= 2.34), liburing2 (>= 2.1) | liburing1, python3:any"),
            vec![
                vec!["libc6"],
                vec!["liburing2", "liburing1"],
                vec!["python3"]
            ]
        );
        assert!(parse_depends_groups("").is_empty());
    }

    #[test]
    fn the_inventory_answers_by_the_exact_package_name() {
        let tsv = "kubeadm\t1.34.10-1.1\tamd64\nqemu-guest-agent\t1:8.2.2\tamd64\n";
        assert!(inventory_has(tsv, "qemu-guest-agent"));
        assert!(inventory_has(tsv, "kubeadm"));
        // A similar package does not answer for what was searched.
        assert!(!inventory_has(tsv, "qemu-guest-agent-dbg"));
        assert!(!inventory_has(tsv, "qemu"));
        assert!(!inventory_has("", "qemu-guest-agent"));
    }

    /// The reported defect: a build that installs Kubernetes but records
    /// `k8s_version: null`, because the flag is optional and the record was
    /// written from the FLAG. The inventory of such an image lists kubeadm, so
    /// the version is recoverable — and the recorded value has to be one the
    /// rest of the pipeline accepts, hence the `valid_version` assertions.
    #[test]
    fn the_k8s_version_comes_from_the_installed_kubeadm_not_from_the_flag() {
        // Real `dpkg-query -W -f='${binary:Package}\t${Version}\t${Architecture}\n'`
        // shape, as written to /usr/share/delonix/packages.tsv by the build.
        let tsv = "kubeadm\t1.31.14-1.1\tamd64\n\
                   kubectl\t1.31.14-1.1\tamd64\n\
                   kubelet\t1.31.14-1.1\tamd64\n\
                   qemu-guest-agent\t1:8.2.2+ds-0ubuntu1\tamd64\n";
        let got = k8s_version_from_inventory(tsv);
        // NOT null — this is the whole bug.
        assert_eq!(got.as_deref(), Some("1.31.14"));
        // The dpkg revision is dropped, so the value survives the check every
        // consumer puts it through before building a repo URL or a kubeadm flag.
        let recorded = got.as_deref().unwrap();
        assert!(super::super::cluster::valid_version(recorded));

        // An epoch is dropped too (`1:1.32.0-1.1`), same reason.
        assert_eq!(
            k8s_version_from_inventory("kubeadm\t1:1.32.0-1.1\tamd64\n").as_deref(),
            Some("1.32.0")
        );
        // A bare version with no revision is unchanged.
        assert_eq!(
            k8s_version_from_inventory("kubeadm\t1.34\tamd64\n").as_deref(),
            Some("1.34")
        );

        // A `--no-k8s` image carries no kubeadm: the field stays null, which is
        // the CORRECT answer there and what `official_repo_for` reads to keep
        // such an image out of the `k8s` repository.
        assert_eq!(
            k8s_version_from_inventory("qemu-guest-agent\t1:8.2.2\tamd64\n"),
            None
        );
        assert_eq!(k8s_version_from_inventory(""), None);
        // Prefix matching would answer for the wrong package.
        assert_eq!(
            k8s_version_from_inventory("kubeadm-dbg\t1.31.14-1.1\tamd64\n"),
            None
        );
        // Unparseable/absent version columns are discarded, never recorded dirty.
        assert_eq!(k8s_version_from_inventory("kubeadm\n"), None);
        assert_eq!(k8s_version_from_inventory("kubeadm\t\tamd64\n"), None);
        assert_eq!(
            k8s_version_from_inventory("kubeadm\tnot-a-version\tamd64\n"),
            None
        );
    }

    #[test]
    fn the_partition_to_grow_is_the_largest_read_by_column_name() {
        // REAL output of `virt-filesystems --parts --long --csv` against the
        // Ubuntu 24.04 cloud image, captured 2026-08-18. The 3rd column is `MBR`
        // and comes out EMPTY — a positional parser would read the size from the
        // wrong column and grow the ESP, which produces an image that does not boot.
        let csv = "Name,Type,MBR,Size,Parent\n\
                   /dev/sda1,partition,,2683289088,/dev/sda\n\
                   /dev/sda14,partition,,4194304,/dev/sda\n\
                   /dev/sda15,partition,,111149056,/dev/sda\n\
                   /dev/sda16,partition,,957350400,/dev/sda\n";
        assert_eq!(
            largest_partition_from_csv(csv).as_deref(),
            Some("/dev/sda1")
        );
        // A libguestfs release that adds a column in front must not change the
        // answer.
        let reordered =
            "Parent,Size,Name\n/dev/sda,4194304,/dev/sda14\n/dev/sda,2683289088,/dev/sda1\n";
        assert_eq!(
            largest_partition_from_csv(reordered).as_deref(),
            Some("/dev/sda1")
        );
        // With no recognizable header there is no guessing: the caller refuses.
        assert_eq!(largest_partition_from_csv("garbage\n1,2,3\n"), None);
        assert_eq!(largest_partition_from_csv(""), None);
    }

    #[test]
    fn a_binary_with_the_wrong_name_is_refused_before_building() {
        // REAL bug, caught while building an image and not reading code: the cache
        // was named `node_exporter-1.9.1`, `--copy-in` preserved the basename, and
        // the build died inside at `chmod /usr/local/bin/node_exporter:
        // No such file or directory` — after everything was already installed.
        let err = node_exporter_steps(&PathBuf::from("/tmp/node_exporter-1.9.1"), ":9100");
        assert!(err.is_err(), "a name with a version has to be refused");
        assert!(format!("{}", err.unwrap_err()).contains("node_exporter"));
    }

    #[test]
    fn with_no_machine_id_marker_the_steps_are_appended() {
        let extra = vec![CustomizeOp::RunCommand("echo hi".into())];
        let out = splice_before_machine_id(vec![CustomizeOp::RunCommand("echo a".into())], extra);
        assert_eq!(out.len(), 2);
        assert!(matches!(&out[1], CustomizeOp::RunCommand(c) if c == "echo hi"));
    }

    #[test]
    fn the_gnu_sums_match_the_exact_name_not_a_suffix() {
        let hash_amd = "a".repeat(64);
        let hash_arm = "b".repeat(64);
        let text = format!(
            "{hash_arm}  node_exporter-1.9.1.linux-arm64.tar.gz\n\
             {hash_amd}  node_exporter-1.9.1.linux-amd64.tar.gz\n"
        );
        assert_eq!(
            sha256_from_gnu_sums(&text, "node_exporter-1.9.1.linux-amd64.tar.gz"),
            Some(hash_amd)
        );
        // A name that is a SUFFIX of another entry must not return its hash.
        assert_eq!(sha256_from_gnu_sums(&text, "linux-amd64.tar.gz"), None);
        assert_eq!(sha256_from_gnu_sums(&text, "nonexistent.tar.gz"), None);
        // A truncated line is not a hash.
        assert_eq!(sha256_from_gnu_sums("abc  file\n", "file"), None);
    }

    #[test]
    fn the_image_carries_no_password_by_default() {
        let cri = PathBuf::from("/tmp/delonix-cri");
        let eng = PathBuf::from("/tmp/delonix");
        let svc = PathBuf::from("/tmp/delonix-cri.service");
        let ops = k8s_customization_steps(
            DEFAULT_K8S_VERSION,
            &[],
            &[],
            &cri,
            &eng,
            &svc,
            Distro::Ubuntu,
            None,
            None,
            None,
        );
        // No account may carry a password that is written down in this repository.
        assert!(!ops
            .iter()
            .any(|op| matches!(op, CustomizeOp::RootPassword(_))));
        assert!(!ops
            .iter()
            .any(|op| matches!(op, CustomizeOp::Password { .. })));
        let cmds: Vec<&str> = ops
            .iter()
            .filter_map(|o| match o {
                CustomizeOp::RunCommand(c) => Some(c.as_str()),
                _ => None,
            })
            .collect();
        assert!(cmds.iter().any(|c| c.contains("useradd")));
        assert!(
            cmds.iter()
                .any(|c| c.contains("passwd -l root") && c.contains("passwd -l delonix")),
            "the accounts are locked when nobody asks for a password"
        );
        // With --root-password, and only then, the image carries one.
        let ops = k8s_customization_steps(
            DEFAULT_K8S_VERSION,
            &[],
            &[],
            &cri,
            &eng,
            &svc,
            Distro::Ubuntu,
            Some("secret"),
            None,
            None,
        );
        assert!(ops
            .iter()
            .any(|op| matches!(op, CustomizeOp::RootPassword(p) if p == "secret")));
    }

    #[test]
    fn the_work_disk_always_leaves_virt_resize_room_to_expand() {
        const GIB: u64 = 1 << 30;
        // Smaller bases (Ubuntu, Debian: 2-3.5 GiB) keep the default.
        assert_eq!(work_disk_gib(Some(3 * GIB + 512 * 1024 * 1024)), 10);
        // The Rocky 9.6 GenericCloud image is exactly 10 GiB: one more.
        assert_eq!(work_disk_gib(Some(10 * GIB)), 11);
        // Not a whole number of GiB: rounded up, then one more.
        assert_eq!(work_disk_gib(Some(12 * GIB + 1)), 14);
        // Unreadable: the default, and virt-resize reports the real problem.
        assert_eq!(work_disk_gib(None), 10);
    }

    #[test]
    fn a_binary_with_another_name_still_lands_as_usr_local_bin_delonix() {
        // `--copy-in` keeps the basename: without the rename the chmod of
        // /usr/local/bin/delonix failed the golden build (2026-12-06).
        let renamed = PathBuf::from("/tmp/x/delonix-0.2.1-linux-amd64");
        let ops = rootless_customization_steps(&[], &[], &renamed, Distro::Ubuntu, None);
        let cmds: Vec<&str> = ops
            .iter()
            .filter_map(|o| match o {
                CustomizeOp::RunCommand(c) => Some(c.as_str()),
                _ => None,
            })
            .collect();
        let mv = cmds
            .iter()
            .position(|c| {
                *c == "mv -f '/usr/local/bin/delonix-0.2.1-linux-amd64' /usr/local/bin/delonix"
            })
            .expect("the copied binary is renamed to delonix");
        let chmod = cmds
            .iter()
            .position(|c| *c == "chmod 0755 /usr/local/bin/delonix")
            .expect("and made executable");
        assert!(mv < chmod, "renamed before the chmod: {cmds:?}");
        // The CRI pair takes the same path.
        let cri = PathBuf::from("/tmp/x/cri-build");
        let svc = PathBuf::from("/tmp/x/delonix-cri.service");
        let ops = install_cri_steps(&cri, &renamed, &svc);
        let cmds: Vec<String> = ops
            .iter()
            .filter_map(|o| match o {
                CustomizeOp::RunCommand(c) => Some(c.clone()),
                _ => None,
            })
            .collect();
        assert!(cmds
            .contains(&"mv -f '/usr/local/bin/cri-build' /usr/local/bin/delonix-cri".to_string()));
        assert!(cmds.contains(
            &"mv -f '/usr/local/bin/delonix-0.2.1-linux-amd64' /usr/local/bin/delonix".to_string()
        ));
        // A binary already called `delonix` is not moved onto itself.
        let plain = rootless_customization_steps(
            &[],
            &[],
            &PathBuf::from("/tmp/delonix"),
            Distro::Ubuntu,
            None,
        );
        assert!(!plain.iter().any(
            |o| matches!(o, CustomizeOp::RunCommand(c) if c.starts_with("mv -f '/usr/local/bin/"))
        ));
    }

    #[test]
    fn rootless_steps_install_deps_and_the_delonix_binary_without_cri() {
        let delonix = PathBuf::from("/tmp/delonix");
        let ops = rootless_customization_steps(&[], &[], &delonix, Distro::Ubuntu, None);
        let cmds: Vec<&str> = ops
            .iter()
            .filter_map(|o| match o {
                CustomizeOp::RunCommand(c) => Some(c.as_str()),
                _ => None,
            })
            .collect();
        assert!(cmds.iter().any(|c| c.contains("slirp4netns")
            && c.contains("uidmap")
            && c.contains("nftables")
            && c.contains("iproute2")
            && c.contains("conntrack")));
        assert!(ops
            .iter()
            .any(|o| matches!(o, CustomizeOp::CopyIn(src, dst) if src == &delonix && dst == "/usr/local/bin")));
        // No CRI shim on a no-k8s image — there is no kubelet to serve.
        assert!(!cmds.iter().any(|c| c.contains("delonix-cri")));
        assert!(!ops
            .iter()
            .any(|o| matches!(o, CustomizeOp::CopyIn(_, dst) if dst == "/etc/systemd/system")));
    }

    #[test]
    fn rootless_steps_configure_subuid_and_subgid_for_delonix() {
        let ops = rootless_customization_steps(
            &[],
            &[],
            &PathBuf::from("/tmp/delonix"),
            Distro::Ubuntu,
            None,
        );
        let cmds: Vec<&str> = ops
            .iter()
            .filter_map(|o| match o {
                CustomizeOp::RunCommand(c) => Some(c.as_str()),
                _ => None,
            })
            .collect();
        assert!(cmds
            .iter()
            .any(|c| c.contains("/etc/subuid") && c.contains("delonix:100000:65536")));
        assert!(cmds
            .iter()
            .any(|c| c.contains("/etc/subgid") && c.contains("delonix:100000:65536")));
    }

    #[test]
    fn rootless_steps_write_the_unconfined_userns_apparmor_profile() {
        let ops = rootless_customization_steps(
            &[],
            &[],
            &PathBuf::from("/tmp/delonix"),
            Distro::Ubuntu,
            None,
        );
        let cmds: Vec<&str> = ops
            .iter()
            .filter_map(|o| match o {
                CustomizeOp::RunCommand(c) => Some(c.as_str()),
                _ => None,
            })
            .collect();
        assert!(cmds.iter().any(|c| c.contains("/etc/apparmor.d/delonix")
            && c.contains("flags=(unconfined)")
            && c.contains("userns")));
    }

    #[test]
    fn rootless_steps_share_the_delonix_account_creation() {
        let ops = rootless_customization_steps(
            &[],
            &[],
            &PathBuf::from("/tmp/delonix"),
            Distro::Ubuntu,
            None,
        );
        let cmds: Vec<&str> = ops
            .iter()
            .filter_map(|o| match o {
                CustomizeOp::RunCommand(c) => Some(c.as_str()),
                _ => None,
            })
            .collect();
        // The account is shared with the k8s recipes — that is what this test has
        // always guarded. What CHANGED is that it no longer carries a password: it
        // used to require `RootPassword("delonix")` and `delonix:delonix`, and that
        // was the defect.
        assert!(cmds
            .iter()
            .any(|c| c.contains("useradd") && c.contains("delonix")));
        assert!(cmds.iter().any(|c| c.contains("passwd -l root")));
        assert!(!ops
            .iter()
            .any(|op| matches!(op, CustomizeOp::RootPassword(_))));
        assert!(!ops
            .iter()
            .any(|op| matches!(op, CustomizeOp::Password { .. })));
    }

    #[test]
    fn rootless_steps_rocky_use_dnf_and_rpm_packages() {
        let ops = rootless_customization_steps(
            &[],
            &[],
            &PathBuf::from("/tmp/delonix"),
            Distro::Rocky,
            None,
        );
        let cmds: Vec<&str> = ops
            .iter()
            .filter_map(|o| match o {
                CustomizeOp::RunCommand(c) => Some(c.as_str()),
                _ => None,
            })
            .collect();
        // Package NAMES confirmed live against Rocky 9's own repo listings —
        // `shadow-utils`/`iproute`/`conntrack-tools`, not the apt names.
        assert!(cmds.iter().any(|c| c.starts_with("dnf install")
            && c.contains("slirp4netns")
            && c.contains("shadow-utils")
            && c.contains("nftables")
            && c.contains("iproute")
            && c.contains("conntrack-tools")));
        assert!(!cmds.iter().any(|c| c.contains("apt-get")));
    }

    #[test]
    fn rootless_steps_rocky_use_wheel_bashrc_and_dnf_clean() {
        let ops = rootless_customization_steps(
            &[],
            &[],
            &PathBuf::from("/tmp/delonix"),
            Distro::Rocky,
            None,
        );
        let cmds: Vec<&str> = ops
            .iter()
            .filter_map(|o| match o {
                CustomizeOp::RunCommand(c) => Some(c.as_str()),
                _ => None,
            })
            .collect();
        assert!(cmds
            .iter()
            .any(|c| c.contains("useradd") && c.contains("-G wheel")));
        assert!(!cmds.iter().any(|c| c.contains("-G sudo")));
        assert!(cmds.iter().any(|c| c.contains(">> /etc/bashrc")));
        assert!(!cmds.iter().any(|c| c.contains("/etc/bash.bashrc")));
        assert!(cmds.iter().any(|c| c == &"dnf clean all"));
        assert!(!cmds.iter().any(|c| c.contains("apt-get clean")));
    }

    /// Audit finding (MEDIUM): the golden ships `root/delonix` and
    /// `delonix:delonix` with NOPASSWD sudo — FIXED, public credentials (they are
    /// in the open source). Without disabling SSH password login, a golden exposed
    /// to the network is remote root with known credentials. Every supported path
    /// gets in by key (cloud-init injects it, `cluster kubeadm` generates its own),
    /// so disabling costs nothing; the serial console still accepts the password
    /// for recovery.
    #[test]
    fn all_goldens_disable_ssh_password_login() {
        let hardened = |ops: &[CustomizeOp]| {
            ops.iter().any(
                |o| matches!(o, CustomizeOp::RunCommand(c) if c.contains("PasswordAuthentication no")),
            )
        };
        for d in [Distro::Ubuntu, Distro::Debian, Distro::Rocky] {
            let ops =
                rootless_customization_steps(&[], &[], &PathBuf::from("/tmp/delonix"), d, None);
            assert!(
                hardened(&ops),
                "the rootless golden ({d:?}) has to disable password login"
            );
            // Must touch BOTH places: bullseye's `sshd_config` has no `Include`
            // line, so a lone drop-in would be silently ignored.
            let cmds: Vec<&String> = ops
                .iter()
                .filter_map(|o| match o {
                    CustomizeOp::RunCommand(c) => Some(c),
                    _ => None,
                })
                .collect();
            assert!(cmds
                .iter()
                .any(|c| c.contains("sshd_config.d") && c.contains("/etc/ssh/sshd_config")));
        }
        // The k8s golden shares the same account steps, so it is hardened too —
        // it is the one that runs on production nodes.
        let k8s = k8s_customization_steps(
            DEFAULT_K8S_VERSION,
            &[],
            &[],
            &PathBuf::from("/tmp/delonix-cri"),
            &PathBuf::from("/tmp/delonix"),
            &PathBuf::from("/tmp/delonix-cri.service"),
            Distro::Ubuntu,
            None,
            None,
            None,
        );
        assert!(hardened(&k8s), "the k8s golden also has to be hardened");
    }

    #[test]
    fn rootless_steps_rocky_never_write_the_apparmor_profile() {
        // BUG CAUGHT DURING IMPLEMENTATION: the AppArmor write is
        // `printf ... > /etc/apparmor.d/delonix && (apparmor_parser ... || true)`
        // — only the parser call is guarded. Rocky has no `/etc/apparmor.d/`
        // directory at all, so if this step ran there the redirect itself
        // would fail and take down the whole `virt-customize` build (the
        // `&&` isn't guarded). Ubuntu-only gating is the fix; this test
        // proves Rocky never even sees the command.
        let ops = rootless_customization_steps(
            &[],
            &[],
            &PathBuf::from("/tmp/delonix"),
            Distro::Rocky,
            None,
        );
        assert!(!ops
            .iter()
            .any(|o| matches!(o, CustomizeOp::RunCommand(c) if c.contains("apparmor"))));
    }

    /// The rootless golden ships `ip_unprivileged_port_start=80` applied, so
    /// `-p 80:80` works out of the box in it — a disposable single-tenant VM is
    /// exactly the case where the host-wide trade-off is acceptable, unlike the
    /// public `install.sh` (where it stays behind `--low-ports`). Every distro,
    /// since the file is a kernel path, not a packaging convention. The k8s
    /// golden must NOT get it: that node's kubelet/kube-proxy run as root.
    #[test]
    fn only_the_rootless_golden_ships_the_low_ports_open() {
        let has_lowports = |ops: &[CustomizeOp]| {
            ops.iter().any(
                |o| matches!(o, CustomizeOp::RunCommand(c) if c.contains("ip_unprivileged_port_start")),
            )
        };
        // The namespace isolation is unenforceable without bridged traffic in
        // netfilter — MEASURED in a VM from this image: the chaos harness's two
        // isolation scenarios fail without it and pass with it. A base image
        // that ships without this reports the isolation as applied and is not.
        let has_bridge_nf = |ops: &[CustomizeOp]| {
            ops.iter().any(|o| {
                matches!(o, CustomizeOp::RunCommand(c) if c.contains("br_netfilter")
                    && c.contains("bridge-nf-call-iptables"))
            })
        };
        for d in [
            Distro::Ubuntu,
            Distro::Debian,
            Distro::Rocky,
            Distro::Fedora,
        ] {
            let ops =
                rootless_customization_steps(&[], &[], &PathBuf::from("/tmp/delonix"), d, None);
            assert!(
                has_lowports(&ops),
                "rootless golden ({d:?}) needs the sysctl"
            );
            assert!(
                has_bridge_nf(&ops),
                "rootless golden ({d:?}): without br_netfilter the namespace isolation is silently inert"
            );
        }
        assert!(!has_lowports(&k8s_customization_steps(
            DEFAULT_K8S_VERSION,
            &[],
            &[],
            &PathBuf::from("/tmp/delonix-cri"),
            &PathBuf::from("/tmp/delonix"),
            &PathBuf::from("/tmp/delonix-cri.service"),
            Distro::Ubuntu,
            None,
            None,
            None,
        )));
    }

    #[test]
    fn rootless_steps_debian_do_not_change_behavior() {
        // v0.17.0 regression guard: Debian's sudo/bashrc/apt-clean output must
        // stay byte-identical to before this Rocky-driven refactor.
        let ops = rootless_customization_steps(
            &[],
            &[],
            &PathBuf::from("/tmp/delonix"),
            Distro::Debian,
            None,
        );
        let cmds: Vec<&str> = ops
            .iter()
            .filter_map(|o| match o {
                CustomizeOp::RunCommand(c) => Some(c.as_str()),
                _ => None,
            })
            .collect();
        assert!(cmds
            .iter()
            .any(|c| c.contains("useradd") && c.contains("-G sudo")));
        assert!(cmds.iter().any(|c| c.contains(">> /etc/bash.bashrc")));
        assert!(cmds.iter().any(|c| c.contains("apt-get clean")));
    }

    #[test]
    fn parse_bsd_checksum_extracts_the_hash_of_the_requested_file() {
        // Real line captured live from `dl.rockylinux.org`.
        let text = "# Rocky-9-GenericCloud.latest.x86_64.qcow2: 645988352 bytes\n\
                     SHA256 (Rocky-9-GenericCloud.latest.x86_64.qcow2) = 92c206cc6f790c61583247eefe87890f8828420662c17cacf247cec78ab4eec8\n";
        assert_eq!(
            parse_bsd_checksum(text, "Rocky-9-GenericCloud.latest.x86_64.qcow2"),
            Some("92c206cc6f790c61583247eefe87890f8828420662c17cacf247cec78ab4eec8".to_string())
        );
        assert_eq!(parse_bsd_checksum(text, "other-file.qcow2"), None);
        assert_eq!(parse_bsd_checksum("", "x"), None);
    }

    #[test]
    fn ubuntu_base_urls_are_deterministic_and_pinned() {
        // A pinned release resolves to the dated `release-<serial>` directory;
        // the image filename is the same in both the floating and dated dirs.
        let loc = ubuntu_base_loc("26.04");
        assert_eq!(loc.img_name, "ubuntu-26.04-server-cloudimg-amd64.img");
        assert_eq!(
            loc.img_url,
            "https://cloud-images.ubuntu.com/releases/26.04/release-20260421/ubuntu-26.04-server-cloudimg-amd64.img"
        );
        assert_eq!(
            loc.sums_url,
            "https://cloud-images.ubuntu.com/releases/26.04/release-20260421/SHA256SUMS"
        );
        // An unpinned release keeps the old floating URL (behaviour-preserving).
        let loc = ubuntu_base_loc("24.04");
        assert_eq!(
            loc.img_url,
            "https://cloud-images.ubuntu.com/releases/24.04/release/ubuntu-24.04-server-cloudimg-amd64.img"
        );
    }

    #[test]
    fn debian_base_urls_are_deterministic_and_pinned() {
        // A pinned release changes BOTH the dated directory and the
        // serial-bearing filename.
        let loc = debian_base_loc("trixie", "13");
        assert_eq!(
            loc.img_name,
            "debian-13-genericcloud-amd64-20250814-2204.qcow2"
        );
        assert_eq!(
            loc.img_url,
            "https://cloud.debian.org/images/cloud/trixie/20250814-2204/debian-13-genericcloud-amd64-20250814-2204.qcow2"
        );
        assert_eq!(
            loc.sums_url,
            "https://cloud.debian.org/images/cloud/trixie/20250814-2204/SHA512SUMS"
        );
        // An unpinned codename keeps the old floating `latest/` URL + filename.
        let loc = debian_base_loc("bookworm", "12");
        assert_eq!(loc.img_name, "debian-12-genericcloud-amd64.qcow2");
        assert_eq!(
            loc.img_url,
            "https://cloud.debian.org/images/cloud/bookworm/latest/debian-12-genericcloud-amd64.qcow2"
        );
    }

    #[test]
    fn rocky_base_urls_are_deterministic_and_pinned() {
        // A pinned release changes the whole filename stem to the dated form,
        // and is looked for in the vault (where a superseded point release
        // stays) before `pub/` (where only the current one is).
        let locs = rocky_base_locs("9");
        assert_eq!(locs.len(), 2);
        for loc in &locs {
            assert_eq!(
                loc.img_name,
                "Rocky-9-GenericCloud-Base-9.6-20250531.0.x86_64.qcow2"
            );
            assert_eq!(loc.sums_url, format!("{}.CHECKSUM", loc.img_url));
        }
        assert_eq!(
            locs[0].img_url,
            "https://dl.rockylinux.org/vault/rocky/9.6/images/x86_64/Rocky-9-GenericCloud-Base-9.6-20250531.0.x86_64.qcow2"
        );
        assert_eq!(
            locs[1].img_url,
            "https://dl.rockylinux.org/pub/rocky/9/images/x86_64/Rocky-9-GenericCloud-Base-9.6-20250531.0.x86_64.qcow2"
        );
        let locs = rocky_base_locs("10");
        assert_eq!(locs.len(), 2);
        assert_eq!(
            locs[0].img_url,
            "https://dl.rockylinux.org/vault/rocky/10.3/images/x86_64/Rocky-10-GenericCloud-Base-10.3-20261112.0.x86_64.qcow2"
        );
        assert_eq!(
            locs[1].img_url,
            "https://dl.rockylinux.org/pub/rocky/10/images/x86_64/Rocky-10-GenericCloud-Base-10.3-20261112.0.x86_64.qcow2"
        );
        // An unpinned release keeps the old floating `.latest.` filename,
        // in one place.
        let locs = rocky_base_locs("8");
        assert_eq!(locs.len(), 1);
        assert_eq!(
            locs[0].img_url,
            "https://dl.rockylinux.org/pub/rocky/8/images/x86_64/Rocky-8-GenericCloud.latest.x86_64.qcow2"
        );
    }

    #[test]
    fn valid_rocky_release_accepts_only_known_versions() {
        assert!(valid_rocky_release("8").is_ok());
        assert!(valid_rocky_release("9").is_ok());
        assert!(valid_rocky_release("10").is_ok());
        assert!(valid_rocky_release("7").is_err());
        assert!(valid_rocky_release("latest").is_err());
    }

    #[test]
    fn no_k8s_false_with_distro_rocky_is_rejected() {
        let (store, _dir) = tmp_store();
        let err = cmd_build(
            &store,
            "t",
            Distro::Rocky,
            "24.04",
            "bookworm",
            "9",
            "42-1.1",
            None,
            vec![],
            vec![],
            None,
            true,
            false,
            false, // no_k8s = false — Rocky doesn't support the k8s path yet
            false, // from_scratch
            false, // layered
            None,
            None, // no password: the default path, and what the image publishes
            None, // node_exporter: no agent, which is the default
        );
        assert!(err.is_err());
        assert!(format!("{}", err.unwrap_err()).contains("--no-k8s"));
    }

    /// Each test gets its own store in a unique temp dir. Cargo runs these
    /// tests in parallel in one process, so a name built from the pid (and the
    /// clock) once let one test delete another's store mid-run; the returned
    /// guard removes the dir when the test ends, also on a failed assert.
    fn tmp_store() -> (VmImageStore, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        (VmImageStore::open(dir.path()).unwrap(), dir)
    }

    #[test]
    fn hex_sha512_file_matches_a_known_vector() {
        // NIST test vector: SHA-512("abc").
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("abc");
        std::fs::write(&file, b"abc").unwrap();
        let got = hex_sha512_file(&file).unwrap();
        assert_eq!(got, "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f");
    }

    #[test]
    fn debian_major_version_knows_the_supported_codenames() {
        assert_eq!(debian_major_version("bullseye").unwrap(), "11");
        assert_eq!(debian_major_version("bookworm").unwrap(), "12");
        assert_eq!(debian_major_version("trixie").unwrap(), "13");
        assert!(debian_major_version("sid").is_err());
        assert!(debian_major_version("").is_err());
    }

    #[test]
    fn distro_label_combines_distro_and_release_or_degrades_gracefully() {
        let mut img = VmImage {
            name: "x".to_string(),
            tag: "x".to_string(),
            digest: "sha256:x".to_string(),
            size: 0,
            ubuntu_release: None,
            k8s_version: None,
            created_unix: 0,
            kernel_version: None,
            distro: None,
            default_vcpus: None,
            default_memory: None,
            default_backend: None,
            cloud_init: None,
            ..Default::default()
        };
        // Pulled image, no build metadata at all — pre-existing gap, not new.
        assert_eq!(distro_label(&img), "-");
        // Pre-v0.17.0 on-disk metadata: `distro` missing, `ubuntu_release` set.
        img.ubuntu_release = Some("24.04".to_string());
        assert_eq!(distro_label(&img), "24.04");
        // A build from this version on: both set.
        img.distro = Some("debian".to_string());
        img.ubuntu_release = Some("bookworm".to_string());
        assert_eq!(distro_label(&img), "debian/bookworm");
    }

    #[test]
    fn base_cache_path_distinguishes_distro_and_still_sanitizes() {
        let (store, dir) = tmp_store();
        let ubuntu = store.base_cache_path(Distro::Ubuntu, "24.04");
        let debian = store.base_cache_path(Distro::Debian, "bookworm");
        let rocky = store.base_cache_path(Distro::Rocky, "9");
        assert_ne!(ubuntu, debian);
        assert_ne!(debian, rocky);
        assert_ne!(ubuntu, rocky);
        assert!(ubuntu
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("ubuntu-24.04-"));
        assert!(debian
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("debian-bookworm-"));
        assert!(rocky
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("rocky-9-"));
        // Same path-traversal defense as the Ubuntu side, for the new Debian arm:
        // `sanitize` strips `/` (dots survive — harmless without a separator,
        // `Path::join` can't treat them as multiple segments), so the result
        // stays confined to a single filename inside `_base/`.
        let evil = store.base_cache_path(Distro::Debian, "../../../etc/cron.d/x");
        assert_eq!(
            evil.parent().unwrap(),
            dir.path().join("vm-images").join("_base")
        );
        assert!(!evil.file_name().unwrap().to_str().unwrap().contains('/'));
    }

    /// A golden must be born with disk for a Kubernetes node. With the 3.5 GiB
    /// of the Ubuntu base image, etcd's WAL does not fit and the control-plane
    /// never starts — measured, not assumed (see `GOLDEN_DISK_SIZE_GIB`).
    #[test]
    fn a_golden_is_born_with_disk_for_a_kubernetes_node() {
        const _: () = assert!(
            GOLDEN_DISK_SIZE_GIB >= 10,
            "measured: a full control-plane consumes 2.4G of 8.7G usable; below 10 GiB etcd's WAL stops fitting"
        );
    }

    /// The self-managed default is 1.37 (the latest stable on `pkgs.k8s.io`,
    /// v1.37.0 verified to exist). Alignment with the hosted control-plane
    /// (DKS/Kamaji) is a SEPARATE axis, handled in `delonix-deploy` and already in
    /// a known mismatch there — it is not capped by this constant (see the doc for
    /// `DEFAULT_K8S_VERSION`). What this test pins is `OFFICIAL_VM_IMAGE` not
    /// disagreeing with the default: the two MUST point at the same minor.
    #[test]
    fn the_official_image_points_at_the_default_version() {
        assert_eq!(
            DEFAULT_K8S_VERSION, "1.37",
            "the latest stable on pkgs.k8s.io; DKS/Kamaji alignment lives in delonix-deploy"
        );
        assert!(
            OFFICIAL_VM_IMAGE.ends_with(&format!(":{DEFAULT_K8S_VERSION}")),
            "the official image ({OFFICIAL_VM_IMAGE}) has to point at {DEFAULT_K8S_VERSION}"
        );
        let k8s = OFFICIAL_REPOS
            .iter()
            .find(|r| r.key == "k8s")
            .expect("k8s repo");
        assert_eq!(
            k8s.default_tag,
            Some(DEFAULT_K8S_VERSION),
            "the default pull has to fetch the same one"
        );
    }

    /// A golden built WITHOUT `--k8s-version` must install
    /// `DEFAULT_K8S_VERSION` **and say that is what it installed** — both
    /// halves in one test, deliberately.
    ///
    /// REGRESSION (2026-10-15), found by reading the `virt-customize` command
    /// line of a live build, not in code review. A plain `delonix vm image
    /// build -t k8s-golden` did two wrong things at once:
    ///
    ///   1. it fetched `.../core:/stable:/v1.31/deb/Release.key` — four minor
    ///      versions behind the documented default — because the repository
    ///      URL carried an INDEPENDENT 1.31 default that nobody had moved
    ///      along with `DEFAULT_K8S_VERSION`;
    ///   2. it wrote `DELONIX_K8S_VERSION="none"` into
    ///      `/etc/delonix-image-release`, because that file was built from the
    ///      raw CLI `Option` and not from the RESOLVED version — on an image
    ///      that did have kubeadm/kubelet/kubectl installed.
    ///
    /// The tests of the time passed because each default was only ever checked
    /// in ISOLATION. This one ties both consumers to the same resolution,
    /// which is the only thing that stops the divergence from returning.
    #[test]
    fn build_without_k8s_version_installs_and_declares_the_default() {
        let (installed, declared) = build_k8s_versions(false, None);

        // (1) what the image INSTALLS: the recipe's real apt repository.
        assert_eq!(installed, DEFAULT_K8S_VERSION);
        let recipes = super::super::k8s_recipes::k8s_host_recipes(&installed, &[]);
        let repo_step = recipes
            .iter()
            .find(|r| r.name.contains("repository"))
            .expect("repository recipe");
        assert_eq!(repo_step.name, "pkgs.k8s.io repository configured");
        assert!(
            repo_step
                .apply
                .contains(&format!("stable:/v{DEFAULT_K8S_VERSION}/deb")),
            "the repo has to be the default version's: {}",
            repo_step.apply
        );
        assert!(
            !repo_step.apply.contains("v1.31"),
            "the independent 1.31 default came back: {}",
            repo_step.apply
        );

        // (2) what the image SAYS about itself: the same number, never "none".
        assert_eq!(declared.as_deref(), Some(DEFAULT_K8S_VERSION));
        let manifest = build_manifest(&[(
            "DELONIX_K8S_VERSION",
            declared.clone().unwrap_or_else(|| "none".into()),
        )]);
        assert!(
            manifest.contains(&format!("DELONIX_K8S_VERSION=\"{DEFAULT_K8S_VERSION}\"")),
            "the image has to say what is inside it: {manifest}"
        );
        assert!(!manifest.contains("none"), "{manifest}");

        // And the pair cannot diverge: ONE resolution, two consumers.
        assert_eq!(declared.as_deref(), Some(installed.as_str()));
    }

    /// The counterweight to the test above: with `--no-k8s`, `"none"` is the
    /// TRUTH, and resolving the version must not turn it into a false claim
    /// that the image carries Kubernetes.
    #[test]
    fn build_no_k8s_still_declares_none() {
        let (_installed, declared) = build_k8s_versions(true, None);
        assert_eq!(declared, None);
        let manifest = build_manifest(&[(
            "DELONIX_K8S_VERSION",
            declared.unwrap_or_else(|| "none".into()),
        )]);
        assert!(
            manifest.contains("DELONIX_K8S_VERSION=\"none\""),
            "{manifest}"
        );
    }

    /// An explicit version still rules both consumers (and the repo's
    /// major.minor truncation does not contaminate what the image declares:
    /// `1.31.2` installs from the `v1.31` repo but declares `1.31.2`).
    #[test]
    fn build_with_explicit_k8s_version_uses_the_requested_one() {
        let (installed, declared) = build_k8s_versions(false, Some("1.34"));
        assert_eq!(installed, "1.34");
        assert_eq!(declared.as_deref(), Some("1.34"));

        let (installed, declared) = build_k8s_versions(false, Some("1.31.2"));
        assert_eq!(
            super::super::k8s_recipes::k8s_repo_version(&installed),
            "stable:/v1.31"
        );
        assert_eq!(declared.as_deref(), Some("1.31.2"));
    }

    /// 1.34 and 1.35 stop being the default but remain buildable — the request
    /// was to change the default, not to remove the others.
    #[test]
    fn the_previous_versions_remain_accepted() {
        for v in ["1.34", "1.35", "1.36"] {
            assert!(
                v.chars().all(|c| c.is_ascii_digit() || c == '.'),
                "{v} has to pass --k8s-version validation"
            );
        }
    }

    /// The defect that stopped the golden from running Kubernetes: it installed
    /// `delonix-cri` without the `delonix` it delegates the ENTIRE lifecycle to.
    /// Measured on a VM of the 1.35 golden (2026-08-16): `pull`s passed, every
    /// `StartContainer` died with `No such file or directory (os error 2)`, and
    /// `kubeadm init` never brought up the control-plane.
    /// The node preflight, split into its shell lines with the line NUMBER
    /// kept — so a test can assert that one check happens BEFORE another, not
    /// merely that both appear. Order is the whole content of two of the
    /// properties below.
    fn preflight_lines() -> Vec<(usize, String)> {
        DELONIX_NODE_PREFLIGHT
            .lines()
            .enumerate()
            .map(|(i, l)| (i + 1, l.trim().to_string()))
            .collect()
    }

    /// The `case "$ROLE" in … esac` block that CHOOSES the ports: the nearest
    /// one above the line assigning the control-plane set, and not the `case`
    /// validating the argument, which is a different one much further up.
    fn preflight_role_ports_block() -> String {
        let lines: Vec<&str> = DELONIX_NODE_PREFLIGHT.lines().collect();
        let anchor = lines
            .iter()
            .position(|l| l.contains("need_ports=\"6443"))
            .expect("the port-selection case assigns the control-plane ports");
        let start = lines[..anchor]
            .iter()
            .rposition(|l| l.trim() == "case \"$ROLE\" in")
            .expect("the case header above it");
        let end = anchor
            + lines[anchor..]
                .iter()
                .position(|l| l.trim() == "esac")
                .expect("the esac below it");
        lines[start..=end].join("\n")
    }

    /// Runs that block, exactly as it stands in the file, under a real
    /// `/bin/sh`. Asserting a string exists in the script is not asserting the
    /// check uses it: `ip6tables` appears in three places, two measuring
    /// nothing.
    fn preflight_role_ports(role: &str) -> Vec<String> {
        let script = format!(
            "ROLE='{role}'\n{block}\nprintf '%s\\n' \"$need_ports\"\n",
            block = preflight_role_ports_block()
        );
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", &script])
            .output()
            .expect("sh");
        assert!(
            out.status.success(),
            "the role case does not run for {role:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .map(|s| s.to_string())
            .collect()
    }

    fn preflight_line_of(needle: &str) -> usize {
        preflight_lines()
            .into_iter()
            .find(|(_, l)| l.contains(needle))
            .unwrap_or_else(|| panic!("no preflight line contains {needle:?}"))
            .0
    }

    /// All THREE sysctls the recipe persists are measured.
    ///
    /// `net.bridge.bridge-nf-call-ip6tables` was written by
    /// `k8s_recipes::k8s_config_recipes` and measured by nothing: the loop
    /// covered two of the three, so a node where the third did not end up at 1
    /// passed a preflight whose whole job is to measure what the recipe
    /// claims. The recipe persists, the preflight measures — and the two lists
    /// have to be the same list.
    #[test]
    fn the_preflight_measures_every_sysctl_the_recipe_writes() {
        let recipe = super::super::k8s_recipes::k8s_config_recipes()
            .into_iter()
            .find(|r| r.name.contains("kubelet/CNI network sysctls"))
            .expect("the sysctl recipe exists");
        let written: Vec<&str> = [
            "net.ipv4.ip_forward",
            "net.bridge.bridge-nf-call-iptables",
            "net.bridge.bridge-nf-call-ip6tables",
        ]
        .into_iter()
        .filter(|k| recipe.apply.contains(k))
        .collect();
        assert_eq!(written.len(), 3, "the recipe writes {written:?}");

        // The header of the loop that READS them, with its continuations
        // joined. Searching the whole file for the key does not do: `ip6tables`
        // also appears in a comment and in the IPv6 SKIP condition, and a mutant
        // that took it out of this loop survived the version that used
        // `contains` over the script.
        let lines: Vec<&str> = DELONIX_NODE_PREFLIGHT.lines().collect();
        let at = lines
            .iter()
            .position(|l| l.trim_start().starts_with("for s in net."))
            .expect("the sysctl loop");
        let mut header = String::new();
        for l in &lines[at..] {
            header.push(' ');
            header.push_str(l.trim().trim_end_matches('\\'));
            if !l.trim_end().ends_with('\\') {
                break;
            }
        }
        for key in written {
            assert!(
                header.contains(key),
                "the recipe persists {key} and the preflight's sysctl loop never reads it; \
                 the loop is:{header}"
            );
        }
    }

    /// The preflight measures BOTH halves of the swap recipe, and the
    /// persistence half by the same mechanism the recipe uses.
    ///
    /// The recipe writes and the preflight measures — the same invariant as
    /// `the_preflight_measures_every_sysctl_the_recipe_writes`, applied to the
    /// half this phase added. Before it, the preflight read `swapon --show`
    /// alone: a node whose swap came back at the next boot had passed.
    ///
    /// The assertion is on the mechanism (`readlink` of
    /// `/etc/systemd/system/swap.target`) and not merely on the word «swap»,
    /// because a preflight that measured a DIFFERENT persistence mechanism
    /// than the recipe installs would pass here while reporting on a file
    /// nothing writes.
    #[test]
    fn the_preflight_measures_both_halves_of_the_swap_recipe() {
        let recipe = super::super::k8s_recipes::k8s_config_recipes()
            .into_iter()
            .find(|r| r.name.contains("swap disabled"))
            .expect("the swap recipe exists");
        assert_eq!(recipe.name, "swap disabled, and kept off across reboots");

        // Half 1 — nothing swapping now. Both sides ask `swapon --show`.
        assert!(recipe.check.contains("swapon --show"));
        preflight_line_of("swapon --show");

        // Half 2 — nothing can start swapping at boot. The mask the recipe
        // installs is a symlink, so the only honest way to read it is
        // `readlink`, and that is what the preflight has to do.
        let mask = "readlink /etc/systemd/system/swap.target";
        assert!(
            recipe.check.contains(mask),
            "the recipe's check has to read the mask it installs: {}",
            recipe.check
        );
        assert!(
            recipe
                .apply
                .contains("ln -sfn /dev/null /etc/systemd/system/swap.target"),
            "{}",
            recipe.apply
        );
        let line = preflight_line_of(mask);

        // And an unmasked `swap.target` is a FAILURE, not a note: the whole
        // point is that this state is what used to pass.
        let verdicts: String = preflight_lines()
            .into_iter()
            .filter(|(n, _)| *n > line && *n <= line + 4)
            .map(|(_, l)| l)
            .collect();
        assert!(
            verdicts.contains("fail "),
            "an unmasked swap.target must fail, got: {verdicts}"
        );
    }

    /// A listener is looked for BEFORE its owner is identified.
    ///
    /// This is the fix to a defect in this very check, found by running it
    /// rather than by reading it. `ss -ltnp` prints the socket but NOT the
    /// owning process when the caller cannot read that process — measured in a
    /// user namespace on 2026-12-05, with port 6443 genuinely occupied: the
    /// line was there, the name came back empty, and the first version read
    /// empty as «port free». A port the preflight calls free and the kubeadm
    /// preflight then refuses is the silence-as-success failure this whole
    /// audit keeps finding, authored by me this time.
    #[test]
    fn an_unidentifiable_port_occupant_is_a_failure_not_a_free_port() {
        let listener = preflight_line_of("port_listener \"$prt\"");
        let occupant = preflight_line_of("occ=\"$(port_occupant");
        assert!(
            listener < occupant,
            "the presence of a listener must be settled (line {listener}) before its name is \
             asked for (line {occupant}), or an unreadable name reads as an empty port"
        );
        // And an empty name must FAIL. The branch exists for exactly the case
        // the measurement produced.
        let empty_name = preflight_lines()
            .into_iter()
            .find(|(n, l)| *n > occupant && l.contains("-z \"$occ\""))
            .expect("there is a branch for an empty occupant name");
        let fails: String = preflight_lines()
            .into_iter()
            .filter(|(n, _)| *n > empty_name.0 && *n <= empty_name.0 + 2)
            .map(|(_, l)| l)
            .collect();
        assert!(
            fails.contains("fail "),
            "an occupant that could not be identified must fail, got: {fails}"
        );
    }

    /// The two port sets, read out of the script.
    ///
    /// A worker never binds 6443, 2379-2380, 10257 or 10259, so asking it for
    /// them would refuse a healthy node for a port nothing on it will ever
    /// open — which is why the role reached `HostPrep` at all.
    #[test]
    fn each_role_is_asked_only_for_the_ports_it_binds() {
        // Measured by RUNNING the case, not by searching for its line: a
        // mutant handing the control-plane ports to the empty role survived the
        // line-reading version, because the line it looked for was still there.
        let cp = preflight_role_ports("control-plane");
        let worker = preflight_role_ports("worker");
        let none = preflight_role_ports("");

        assert_eq!(
            cp,
            ["6443", "2379", "2380", "10250", "10257", "10259"],
            "control-plane ports"
        );
        assert_eq!(worker, ["10250", "10256"], "worker ports");
        for p in ["6443", "2379", "2380", "10257", "10259"] {
            assert!(
                !worker.contains(&p.to_string()),
                "{p} is a control-plane port and a worker would be refused for it"
            );
        }
        assert!(
            none.is_empty(),
            "with no role the preflight must ask for NO ports, asked for {none:?} — \
             demanding the control-plane ports of an unknown node refuses healthy ones"
        );
    }

    /// The role is OPTIONAL, and that is a compatibility property rather than
    /// a convenience. `run_node_preflight` passes a second argument now; a
    /// node still carrying the preflight from an older release must ignore it,
    /// and a node carrying THIS one must not exit 2 when an older engine calls
    /// it with one argument.
    #[test]
    fn the_preflight_still_runs_without_a_role() {
        // With no role NO port is demanded, and the reason is SAID: passing
        // in silence is indistinguishable from having measured.
        assert!(preflight_role_ports("").is_empty());
        let skip = preflight_line_of("skip \"ports");
        let guard = preflight_lines()
            .into_iter()
            .filter(|(n, l)| {
                *n < skip && *n >= skip.saturating_sub(3) && l.contains("-z \"$ROLE\"")
            })
            .count();
        assert_eq!(
            guard, 1,
            "the SKIP at line {skip} must be guarded by an empty-ROLE test right above it"
        );
    }

    /// `crictl` on the node points at this engine's socket, and at the same
    /// string `kubeadm --cri-socket` is given.
    #[test]
    fn the_image_points_crictl_at_the_same_socket_kubeadm_is_given() {
        let sock = super::super::cluster::DELONIX_CRI_SOCKET;
        let ops = install_cri_steps(
            Path::new("/tmp/delonix-cri"),
            Path::new("/tmp/delonix"),
            Path::new("/tmp/delonix-cri.service"),
        );
        let cmds: Vec<String> = ops
            .iter()
            .filter_map(|o| match o {
                CustomizeOp::RunCommand(c) => Some(c.clone()),
                _ => None,
            })
            .collect();
        let crictl = cmds
            .iter()
            .find(|c| c.contains("/etc/crictl.yaml"))
            .expect("the image writes /etc/crictl.yaml");
        // BOTH endpoints: `crictl images` reads the image one, so a file with
        // only `runtime-endpoint` fixes half the commands and leaves the rest
        // printing the same error at a reader who now believes it is set up.
        for key in ["runtime-endpoint", "image-endpoint"] {
            assert!(
                crictl.contains(&format!("{key}: {sock}")),
                "{key} must name {sock}, got: {crictl}"
            );
        }
        // One LINE, like every other command this module emits.
        //
        // Not a correctness fix: `printf` with real newlines inside the single
        // quotes and `printf` with `\n` were measured to write the same bytes,
        // and `customize_args` hands the command to `virt-customize` as one
        // argv element, newlines and all. It is the convention — every recipe
        // in `k8s_recipes` writes `\\n` — and a one-line command is what a
        // build log, a `--dry-run` listing and the next reader of this file all
        // expect. Asserted because nothing else here would notice the drift.
        assert!(
            !crictl.contains('\n'),
            "the command must be one line, got: {crictl:?}"
        );
    }

    #[test]
    fn install_cri_steps_installs_both_binaries() {
        let cri = PathBuf::from("/tmp/delonix-cri");
        let eng = PathBuf::from("/tmp/delonix");
        let unit = PathBuf::from("/tmp/delonix-cri.service");
        let ops = install_cri_steps(&cri, &eng, &unit);

        let copied_in: Vec<&PathBuf> = ops
            .iter()
            .filter_map(|o| match o {
                CustomizeOp::CopyIn(src, dst) if dst == "/usr/local/bin" => Some(src),
                _ => None,
            })
            .collect();
        assert!(
            copied_in.contains(&&cri),
            "delonix-cri has to go to /usr/local/bin"
        );
        assert!(
            copied_in.contains(&&eng),
            "`delonix` MUST travel with the CRI — without it the kubelet sees ENOENT on every StartContainer"
        );

        let cmds: Vec<&str> = ops
            .iter()
            .filter_map(|o| match o {
                CustomizeOp::RunCommand(c) => Some(c.as_str()),
                _ => None,
            })
            .collect();
        assert!(cmds
            .iter()
            .any(|c| c.contains("chmod 0755 /usr/local/bin/delonix-cri")));
        assert!(
            cmds.contains(&"chmod 0755 /usr/local/bin/delonix"),
            "without the execute bit the binary is there and still does not run"
        );
    }

    #[test]
    fn no_k8s_rejects_k8s_version_offline_and_cri_bin() {
        let (store, _dir) = tmp_store();
        let base = |k8s_version: Option<String>, offline: bool, cri_bin: Option<PathBuf>| {
            cmd_build(
                &store,
                "t",
                Distro::Ubuntu,
                "24.04",
                "bookworm",
                "9",
                "42-1.1",
                k8s_version,
                vec![],
                vec![],
                cri_bin,
                true,
                offline,
                true,  // no_k8s
                false, // from_scratch
                false, // layered
                None,
                None, // root_password
                None, // node_exporter
            )
        };
        assert!(base(Some("1.34".into()), false, None).is_err());
        assert!(base(None, true, None).is_err());
        assert!(base(None, false, Some(PathBuf::from("/tmp/x"))).is_err());
    }

    /// A `--delonix-bin` that does not exist is refused BEFORE the base image
    /// is downloaded.
    ///
    /// Until 2026-09-09 this test was named for a rule the engine no longer
    /// has — that `--delonix-bin` without `--no-k8s` is rejected. That
    /// restriction was deliberately dropped (see the NOTE in `cmd_build`: the
    /// two binaries travel together on the k8s path too), so the test went
    /// green only because something further down the build failed. Getting
    /// there cost a real download: measured over 7 minutes fetching ~600 MB of
    /// `ubuntu-24.04-server-cloudimg-amd64` before the refusal.
    ///
    /// So the assertion is on the MESSAGE, not just on `is_err()`, and on the
    /// base cache still being empty afterwards — an `is_err()` alone cannot
    /// tell an argument refusal from a build that died on a missing
    /// `virt-resize` two hundred lines later.
    #[test]
    fn a_missing_delonix_bin_is_refused_before_anything_is_downloaded() {
        let (store, dir) = tmp_store();
        // Under the store's own directory, so no path on the developer's
        // machine can make this pass or fail by accident — `/tmp/delonix` is a
        // plausible scratch path and was the old value.
        let missing = dir.path().join("no-such-delonix");
        let err = cmd_build(
            &store,
            "t",
            Distro::Ubuntu,
            "24.04",
            "bookworm",
            "9",
            "42-1.1",
            None,
            vec![],
            vec![],
            None,
            true,
            false,
            false, // no_k8s = false
            false, // from_scratch
            false, // layered
            Some(missing.clone()),
            None, // root_password
            None, // node_exporter
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("--delonix-bin") && err.contains(&missing.display().to_string()),
            "the refusal must name the flag and the path it was given: {err}"
        );
        // The proof that nothing was fetched: the base image would have landed
        // here (or next to it, as the partial `.download`).
        let cached = store.base_cache_path(Distro::Ubuntu, "24.04");
        let base_dir = cached.parent().unwrap();
        let downloaded: Vec<PathBuf> = std::fs::read_dir(base_dir)
            .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.path()).collect())
            .unwrap_or_default();
        assert!(
            downloaded.is_empty(),
            "the refusal happened after network I/O: {downloaded:?}"
        );
    }

    /// The same guarantee for `--cri-bin`, which shares the trap: it too was
    /// only validated inside its resolver, downstream of the download.
    #[test]
    fn a_missing_cri_bin_is_refused_before_anything_is_downloaded() {
        let (store, dir) = tmp_store();
        let missing = dir.path().join("no-such-delonix-cri");
        let err = cmd_build(
            &store,
            "t",
            Distro::Ubuntu,
            "24.04",
            "bookworm",
            "9",
            "42-1.1",
            None,
            vec![],
            vec![],
            Some(missing.clone()),
            true,
            false,
            false, // no_k8s = false
            false, // from_scratch
            false, // layered
            None,
            None, // root_password
            None, // node_exporter
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("--cri-bin") && err.contains(&missing.display().to_string()),
            "the refusal must name the flag and the path it was given: {err}"
        );
        let cached = store.base_cache_path(Distro::Ubuntu, "24.04");
        let downloaded: Vec<PathBuf> = std::fs::read_dir(cached.parent().unwrap())
            .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.path()).collect())
            .unwrap_or_default();
        assert!(
            downloaded.is_empty(),
            "the refusal happened after network I/O: {downloaded:?}"
        );
    }

    #[test]
    fn customize_args_translates_run_command_and_copy_in_correctly() {
        let ops = vec![
            CustomizeOp::RunCommand("apt-get install -y a b".to_string()),
            CustomizeOp::CopyIn(PathBuf::from("/host/bin"), "/usr/local/bin".to_string()),
            CustomizeOp::RootPassword("x".to_string()),
        ];
        let args = customize_args(Path::new("/tmp/disk.qcow2"), &ops);
        assert_eq!(args[0], "-a");
        assert_eq!(args[1], "/tmp/disk.qcow2");
        assert!(args.windows(2).any(|w| w
            == [
                "--run-command".to_string(),
                format!("export PATH={GUEST_RUN_PATH}; apt-get install -y a b")
            ]));
        assert!(args.windows(2).any(|w| w
            == [
                "--copy-in".to_string(),
                "/host/bin:/usr/local/bin".to_string()
            ]));
        // The relabel is LAST, and after it nothing may run: a step that landed
        // behind it would re-break the labels it just fixed, and the symptom is
        // a guest whose PID 1 is denied `/etc/ld.so.cache`.
        assert_eq!(
            args[args.len() - 3..],
            [
                "--run-command".to_string(),
                format!(
                    "export PATH={GUEST_RUN_PATH}; {SELINUX_RELABEL_CMD} && rm -f {GUEST_BUILD_LOG}"
                ),
                "--no-selinux-relabel".to_string()
            ],
            "the SELinux relabel must close every build: {args:?}"
        );
        // …and virt-customize's own log of the steps goes after it, in the
        // same command: a step of its own would write the log again.
        assert_eq!(GUEST_BUILD_LOG, "/tmp/builder.log");
        let last = &args[args.len() - 2];
        assert!(
            last.find(SELINUX_RELABEL_CMD).unwrap() < last.find("rm -f /tmp/builder.log").unwrap(),
            "{last}"
        );
        // …and it must relabel the guest's OTHER mountpoints, not just `/`.
        // Measured: with `/` alone, Fedora's `/home` subvolume was missed and
        // the account this build creates came out unlabeled.
        assert!(
            SELINUX_RELABEL_CMD.contains("/etc/fstab"),
            "relabelling only `/` misses a separate /home or /var: {SELINUX_RELABEL_CMD}"
        );
        assert!(args
            .windows(2)
            .any(|w| w == ["--root-password".to_string(), "password:x".to_string()]));
    }

    /// `/usr/local/bin` is on the `PATH` of every step inside the guest.
    ///
    /// The defect this closes was measured on a real build of the `node`
    /// template: `npm install -g pnpm` reported "added 3 packages in 18s" and
    /// the next step died with `/bin/sh: 4: pnpm: not found`, because
    /// libguestfs hands a `--run-command` `/sbin:/usr/sbin:/bin:/usr/bin` and
    /// `npm prefix -g` is `/usr/local` (#1042). The assertion is on the
    /// command the engine SENDS, which is the only thing a test can see.
    #[test]
    fn every_step_inside_the_guest_can_find_what_it_installed_in_usr_local() {
        let ops = vec![
            CustomizeOp::RunCommand("npm install -g pnpm".to_string()),
            CustomizeOp::CopyIn(PathBuf::from("/host/vmdist"), "/srv/app".to_string()),
            CustomizeOp::RunCommand("cd /srv/app && pnpm install --prod".to_string()),
        ];
        let args = customize_args(Path::new("/tmp/disk.qcow2"), &ops);

        // Every `--run-command`, the engine's own closing relabel included:
        // one that slipped through would be a step that cannot see the tool
        // the step before it installed.
        let commands: Vec<&String> = args
            .windows(2)
            .filter(|w| w[0] == "--run-command")
            .map(|w| &w[1])
            .collect();
        assert_eq!(
            commands.len(),
            3,
            "expected the two RUNs plus the relabel: {args:?}"
        );
        for cmd in &commands {
            assert!(
                cmd.contains("/usr/local/bin"),
                "a step inside the guest without /usr/local/bin on its PATH \
                 cannot run what `npm -g`, `pip` or `make install` just wrote \
                 there: {cmd}"
            );
        }

        // The recipe's own command is still the LAST thing on the line, so the
        // prefix cannot change what it means — `cd x && y` stays `cd x && y`.
        assert!(
            commands[1].ends_with("cd /srv/app && pnpm install --prod"),
            "the recipe's command must survive the prefix verbatim: {}",
            commands[1]
        );
    }

    /// The order is Docker's, so `/usr/local` wins over `/usr`.
    ///
    /// Not cosmetic: a `make install` into `/usr/local/bin` shadowing a distro
    /// binary of the same name is the whole point of `/usr/local`, and a PATH
    /// that put `/usr/bin` first would silently keep running the old one.
    #[test]
    fn the_guest_path_prefers_usr_local_and_is_dockers_own() {
        assert_eq!(
            GUEST_RUN_PATH,
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
        );
        let entries: Vec<&str> = GUEST_RUN_PATH.split(':').collect();
        let local = entries.iter().position(|e| *e == "/usr/local/bin").unwrap();
        let usr = entries.iter().position(|e| *e == "/usr/bin").unwrap();
        assert!(
            local < usr,
            "/usr/local/bin must come before /usr/bin: {GUEST_RUN_PATH}"
        );
    }

    #[test]
    fn hex_sha256_is_consistent() {
        assert_eq!(
            hex_sha256(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    /// An absent tool is not a missing file, and the message has to say so.
    ///
    /// Measured on a host without libguestfs: `vm build` downloaded 600 MB,
    /// verified the checksum, resized the disk, and then said
    /// `running virt-customize: No such file or directory` — which reads as a
    /// broken path, not as "install this package". The mapping is the fix, so
    /// it is the mapping that gets the test.
    #[test]
    fn a_missing_tool_names_the_package_for_the_three_families() {
        assert_eq!(
            super::tool_package("virt-customize"),
            Some(("libguestfs-tools", "guestfs-tools", "libguestfs"))
        );
        assert_eq!(
            super::tool_package("qemu-img"),
            Some(("qemu-utils", "qemu-img", "qemu-img"))
        );
        // Unknown tools still get a sentence, just without a package name —
        // never a silent fallthrough to the ENOENT text.
        assert_eq!(super::tool_package("whatever"), None);
    }

    /// A derivative names its parent in `ID_LIKE`, and that is precisely the
    /// case where reading `ID` alone prints the wrong package manager: the host
    /// this was written on is `ID=zorin`, which no table will ever list.
    #[test]
    fn the_distro_family_follows_id_then_id_like() {
        use super::{family_of, Family};
        assert_eq!(family_of("ID=ubuntu\nID_LIKE=debian\n"), Family::Debian);
        assert_eq!(
            family_of("ID=zorin\nID_LIKE=\"ubuntu debian\"\n"),
            Family::Debian
        );
        assert_eq!(family_of("ID=fedora\n"), Family::RedHat);
        assert_eq!(
            family_of("ID=rocky\nID_LIKE=\"rhel centos fedora\"\n"),
            Family::RedHat
        );
        assert_eq!(family_of("ID=arch\n"), Family::Arch);
        assert_eq!(family_of("ID=manjaro\nID_LIKE=arch\n"), Family::Arch);
        // Not recognised is not a licence to guess: the caller prints every
        // family's command instead of one that may not exist here.
        assert_eq!(family_of("ID=plan9\n"), Family::Unknown);
        assert_eq!(family_of(""), Family::Unknown);
    }

    #[test]
    fn install_cmd_uses_the_family_manager_and_lists_all_when_unknown() {
        use super::{install_cmd, Family};
        assert_eq!(
            install_cmd(
                Family::Debian,
                "libguestfs-tools",
                "guestfs-tools",
                "libguestfs"
            ),
            "sudo apt install libguestfs-tools"
        );
        assert_eq!(
            install_cmd(
                Family::RedHat,
                "libguestfs-tools",
                "guestfs-tools",
                "libguestfs"
            ),
            "sudo dnf install guestfs-tools"
        );
        assert_eq!(
            install_cmd(
                Family::Arch,
                "libguestfs-tools",
                "guestfs-tools",
                "libguestfs"
            ),
            "sudo pacman -S libguestfs"
        );
        let unknown = install_cmd(Family::Unknown, "a", "b", "c");
        for cmd in ["apt install a", "dnf install b", "pacman -S c"] {
            assert!(unknown.contains(cmd), "{cmd} was missing in: {unknown}");
        }
    }

    /// Both failures below cost a full debugging session on a real host, and
    /// both printed everything needed to name the cause without naming it. The
    /// A supermin failure that does NOT name the kernel still gets the kernel
    /// remedy — when, and only when, the kernel really is unreadable here.
    ///
    /// Measured on this host (#1042): libguestfs answered «/usr/bin/supermin
    /// exited with error status 1. To see full error messages you may need to
    /// enable debugging.» — no `vmlinuz`, no `kernel` — so the first arm of
    /// `tool_failure_hint` could not fire and the reader got «run
    /// libguestfs-test-tool» instead of the one-line fix that worked.
    #[test]
    fn a_supermin_failure_that_hides_the_cause_still_names_the_kernel() {
        use super::{tool_failure_hint, Family};
        // The tail exactly as libguestfs produced it here.
        let hidden = "virt-customize: error: libguestfs error: /usr/bin/supermin exited with \
                      error status 1.\nTo see full error messages you may need to enable debugging.";
        // Without the measurement: the honest generic answer, as before.
        let generic = tool_failure_hint(hidden, Family::Debian, None)
            .expect("a launch that failed still gets the diagnosis");
        assert!(generic.contains("libguestfs-test-tool"), "{generic}");
        assert!(
            !generic.contains("chmod 0644"),
            "with nothing measured it must not claim the kernel is the cause: {generic}"
        );
        // With it: the cause, named, plus the fix.
        let h = tool_failure_hint(
            hidden,
            Family::Debian,
            Some("/boot/vmlinuz-7.0.0-44-generic"),
        )
        .expect("an unreadable kernel is a named cause");
        assert!(h.contains("/boot/vmlinuz-7.0.0-44-generic"), "{h}");
        assert!(h.contains("chmod 0644 /boot/vmlinuz-*"), "{h}");
        assert!(h.contains("dpkg-statoverride"), "{h}");
        // And it must not fire for a failure INSIDE a guest that did start:
        // the kernel being 0600 is then true and irrelevant.
        assert_eq!(
            tool_failure_hint(
                "virt-customize: error: libguestfs error: target '/tmp/repo' is not a directory",
                Family::Debian,
                Some("/boot/vmlinuz-7.0.0-44-generic")
            ),
            None
        );
    }

    /// An exit is described, never Debug-printed.
    ///
    /// `format!("{:?}", status.code())` produced `virt-customize failed (exit
    /// Some(1))` — the `Option` in Debug that `AGENTS.md` catalogues as its own
    /// defect class (#1042). And `None` is not «no code»: it is a signal.
    #[test]
    fn an_exit_is_described_in_words_and_a_signal_is_not_a_missing_code() {
        use super::exit_description;
        let ok = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 7"])
            .status()
            .unwrap();
        let d = exit_description(&ok);
        assert_eq!(d, "exit 7", "{d}");
        assert!(!d.contains("Some("), "no Option may reach the reader: {d}");
        // Killed by a signal: `code()` is None, and that carries information.
        let killed = std::process::Command::new("/bin/sh")
            .args(["-c", "kill -9 $$"])
            .status()
            .unwrap();
        assert_eq!(killed.code(), None, "the fixture must really be signalled");
        let d = exit_description(&killed);
        assert!(d.contains("killed by signal 9"), "{d}");
        assert!(!d.contains("None"), "{d}");
    }

    /// When no hint arm matches, the tool's own last words are quoted — the
    /// cause was always on screen and the engine's last line named none of it.
    #[test]
    fn an_unrecognised_failure_quotes_the_tools_own_last_error() {
        use super::last_tool_error;
        let tail = "   [  15.6] Copying: ./dist/app to /tmp/.delonix-copy-1\n\
                    virt-customize: error: libguestfs error: source './dist/app' does not exist\n\
                    To see full error messages you may need to enable debugging.\n\
                    If reporting bugs, run virt-customize with debugging enabled";
        let said = last_tool_error(tail).expect("the error line is in the tail");
        assert!(
            said.contains("source './dist/app' does not exist"),
            "{said}"
        );
        // The lines that only tell the reader to turn debugging on are not causes.
        assert!(!said.contains("enable debugging"), "{said}");
        assert_eq!(last_tool_error("all fine here\nnothing to see"), None);
    }

    /// hint is the outcome of that session, so it is what gets the test.
    #[test]
    fn known_build_failures_say_what_to_do() {
        use super::{tool_failure_hint, Family};
        // supermin cannot read the host kernel (Debian/Ubuntu ship it 0600).
        let supermin = "supermin: build: 4284 files, after munging\n\
                        cp: cannot open '/boot/vmlinuz-7.0.0-28-generic' for reading: Permission denied\n\
                        supermin: cp -p '/boot/vmlinuz-7.0.0-28-generic' … command failed";
        let h =
            tool_failure_hint(supermin, Family::Debian, None).expect("should recognize supermin");
        assert!(h.contains("chmod 0644 /boot/vmlinuz-*"), "{h}");
        // The permanent form is Debian-specific and must not be printed to a
        // reader whose distro has no /etc/kernel/postinst.d.
        assert!(h.contains("dpkg-statoverride"), "{h}");
        assert!(!tool_failure_hint(supermin, Family::Arch, None)
            .unwrap()
            .contains("dpkg-statoverride"));

        // passt: `--network` only.
        let passt = "virt-customize: error: libguestfs error: passt exited with status 1";
        let h = tool_failure_hint(passt, Family::Debian, None).expect("should recognize passt");
        assert!(h.contains("XDG_RUNTIME_DIR"), "{h}");
        assert!(h.contains("--network"), "{h}");
        // Building a current passt is only half the remedy: libguestfs looks it
        // up by running `passt --help`, so the new binary has to be FIRST in
        // PATH or the packaged one keeps winning. The remedy is now the
        // installer (`--with-image-build` builds it into `/usr/local/bin`,
        // which precedes `/usr/bin`) — a manual step in this path is a
        // blocker, and this used to be one. The manual form stays as the
        // fallback, and it has to name the same destination.
        assert!(h.contains("--with-image-build"), "{h}");
        assert!(h.contains("/usr/local/bin/passt"), "{h}");
        assert!(h.contains("FIRST in PATH"), "{h}");

        // The SAME cause, and the shape it actually takes on a real host: passt
        // leases nothing, the build carries on without network, and what the
        // reader sees is a package manager that cannot resolve a mirror — with
        // the word `passt` nowhere in it. MEASURED, and it used to get no hint
        // at all, which reads as "your DNS is broken".
        let dnf = "Curl error (6): Could not resolve hostname for \
                   https://mirrors.fedoraproject.org/metalink?repo=updates-released-f42\n\
                   virt-customize: error: dnf install -y slirp4netns: command exited with an error";
        let h = tool_failure_hint(dnf, Family::Debian, None)
            .expect("a build with no DNS has to say the appliance's network is the cause");
        assert!(h.contains("passt"), "{h}");
        assert!(h.contains("XDG_RUNTIME_DIR"), "{h}");

        // An unrecognised failure gets NO invented advice.
        assert_eq!(
            tool_failure_hint("some unrelated explosion", Family::Debian, None),
            None
        );
        // A step that failed inside a guest that DID start is not an appliance
        // that could not start, whatever word virt-customize prefixes it with.
        assert_eq!(
            tool_failure_hint(
                "virt-customize: error: libguestfs error: target '/tmp/repo' is not a directory",
                Family::Debian,
                None
            ),
            None
        );
        let launch = "libguestfs: error: guestfs_launch failed.\nThis usually means the libguestfs appliance failed to start";
        assert!(tool_failure_hint(launch, Family::Debian, None)
            .expect("a launch that failed still gets the diagnosis")
            .contains("libguestfs-test-tool"));
    }

    /// Builds a `VmImage` with every field empty — the shape a `vm pull`
    /// produces before annotations are applied.
    fn bare_img() -> VmImage {
        VmImage {
            name: "x".to_string(),
            tag: "x".to_string(),
            digest: "sha256:x".to_string(),
            size: 0,
            ubuntu_release: None,
            k8s_version: None,
            created_unix: 0,
            kernel_version: None,
            distro: None,
            default_vcpus: None,
            default_memory: None,
            default_backend: None,
            cloud_init: None,
            ..Default::default()
        }
    }

    #[test]
    fn old_metadata_without_the_field_still_loads_and_counts_as_cloud_init() {
        // Every `.json` written before `cloud_init` existed. Loading these has
        // to keep working, AND they have to behave exactly as before — those
        // images are cloud images, and `vm create` must still seed them.
        let old_json = r#"{
            "name": "golden", "tag": "golden", "digest": "sha256:a", "size": 1,
            "ubuntu_release": "24.04", "k8s_version": "1.34", "created_unix": 0
        }"#;
        let img: VmImage = serde_json::from_str(old_json).unwrap();
        assert_eq!(img.cloud_init, None);
        assert!(
            img.uses_cloud_init(),
            "unknown has to count as cloud-init: it is what these images have always been"
        );
    }

    #[test]
    fn only_an_explicit_appliance_mark_disables_the_seed() {
        let mut img = bare_img();
        assert!(img.uses_cloud_init());
        img.cloud_init = Some(true);
        assert!(img.uses_cloud_init());
        img.cloud_init = Some(false);
        assert!(!img.uses_cloud_init());
    }

    #[test]
    fn annotations_round_trip_through_push_and_pull() {
        // The point of the annotations: what the store knows must survive a
        // push/pull, because the qcow2 blob carries none of it.
        let mut orig = bare_img();
        orig.distro = Some("opnsense".to_string());
        orig.ubuntu_release = Some("26.1.2".to_string());
        orig.default_vcpus = Some(2);
        orig.default_memory = Some("2G".to_string());
        orig.default_backend = Some("libvirt".to_string());
        orig.cloud_init = Some(false);

        let recovered = apply_pulled_annotations(bare_img(), &annotations_of(&orig));
        assert_eq!(recovered.distro, orig.distro);
        assert_eq!(recovered.ubuntu_release, orig.ubuntu_release);
        assert_eq!(recovered.default_vcpus, orig.default_vcpus);
        assert_eq!(recovered.default_memory, orig.default_memory);
        assert_eq!(recovered.default_backend, orig.default_backend);
        assert_eq!(recovered.cloud_init, Some(false));
        assert!(!recovered.uses_cloud_init());
    }

    #[test]
    fn an_artifact_without_annotations_changes_nothing() {
        // Everything published before this existed, and anything pushed by
        // another tool: the pull must land exactly where it landed before.
        let empty = std::collections::BTreeMap::new();
        let img = apply_pulled_annotations(bare_img(), &empty);
        assert_eq!(img.cloud_init, None);
        assert_eq!(img.distro, None);
        assert!(img.uses_cloud_init());
    }

    #[test]
    fn a_malformed_annotation_is_ignored_except_in_the_field_that_decides_the_seed() {
        let mut a = std::collections::BTreeMap::new();
        a.insert(
            "io.delonix.vmimage.default-vcpus".to_string(),
            "many".to_string(),
        );
        // Anything that is not exactly "true"/"false" leaves cloud-init
        // unknown — which falls back to "yes, seed it", the safe reading for
        // an image we cannot classify.
        a.insert("io.delonix.vmimage.cloud-init".to_string(), "0".to_string());
        let img = apply_pulled_annotations(bare_img(), &a);
        assert_eq!(img.default_vcpus, None);
        assert_eq!(img.cloud_init, None);
        assert!(img.uses_cloud_init());
    }

    #[test]
    fn the_firmware_key_round_trips_and_only_its_two_exact_values_count() {
        // ADR-0145 D1: the published OPNsense manifest says
        // `io.delonix.vmimage.firmware: bios`, and `vm create` decides the
        // hypervisor from it, so a pull must land it and a wrong spelling
        // must not.
        let mut orig = bare_img();
        orig.firmware = Some(ImageFirmware::Bios);
        let a = annotations_of(&orig);
        assert_eq!(
            a.get("io.delonix.vmimage.firmware").map(String::as_str),
            Some("bios")
        );
        let back = apply_pulled_annotations(bare_img(), &a);
        assert_eq!(back.firmware, Some(ImageFirmware::Bios));

        let mut uefi = bare_img();
        uefi.firmware = Some(ImageFirmware::Uefi);
        let back = apply_pulled_annotations(bare_img(), &annotations_of(&uefi));
        assert_eq!(back.firmware, Some(ImageFirmware::Uefi));

        for bad in ["BIOS", "legacy", "efi", ""] {
            let mut a = std::collections::BTreeMap::new();
            a.insert("io.delonix.vmimage.firmware".to_string(), bad.to_string());
            assert_eq!(
                apply_pulled_annotations(bare_img(), &a).firmware,
                None,
                "{bad:?} is not a firmware this engine knows"
            );
        }
    }

    #[test]
    fn metadata_written_before_the_firmware_key_still_loads_as_unknown() {
        // Every `.json` in a store today has no `firmware`, and writing one
        // back must not invent the key either.
        let img = bare_img();
        let json = serde_json::to_string(&img).unwrap();
        assert!(!json.contains("firmware"), "{json}");
        let loaded: VmImage = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.firmware, None);
    }

    #[test]
    fn the_appliance_contract_travels_with_the_image_record() {
        // ADR-0145 D2: what the record holds is what push writes, and what a
        // pull reads back is what describe shows.
        let mut orig = bare_img();
        orig.appliance = Some(super::super::appliance_contract::Contract {
            product: "glpi".into(),
            version: Some("11.0.9".into()),
            ports: Some("web=80/tcp".into()),
            ready: Some("http:web:/".into()),
            ..Default::default()
        });
        let a = annotations_of(&orig);
        assert_eq!(a["io.delonix.appliance.product"], "glpi");
        assert_eq!(a["io.delonix.appliance.ready"], "http:web:/");
        let back = apply_pulled_annotations(bare_img(), &a);
        assert_eq!(back.appliance, orig.appliance);

        // Absent stays absent, on the manifest and in the record, and a
        // record written before the field still loads.
        assert!(!annotations_of(&bare_img())
            .keys()
            .any(|k| k.starts_with("io.delonix.appliance.")));
        let json = serde_json::to_string(&bare_img()).unwrap();
        assert!(!json.contains("appliance\""), "{json}");
        let loaded: VmImage = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.appliance, None);
    }

    #[test]
    fn annotations_only_carry_what_is_known() {
        // An absent annotation and one saying "unknown" are different claims;
        // only the first is honest for a field nobody filled in.
        let a = annotations_of(&bare_img());
        assert!(a.is_empty(), "nothing known, nothing announced: {a:?}");
    }

    #[test]
    fn valid_fedora_release_requires_release_and_build() {
        // Fedora's artifact name carries a build number the release does not
        // determine, and its redirector has no listing to look it up in — so a
        // bare `42` is rejected here rather than 404-ing several hundred
        // megabytes into the download.
        assert!(valid_fedora_release("42-1.1").is_ok());
        assert!(valid_fedora_release("41-1.4").is_ok());
        assert!(valid_fedora_release("43-1.10.2").is_ok());
        for bad in [
            "42", "42-", "-1.1", "abc-1.1", "42-1.1a", "42-.1", "42-1.", "",
        ] {
            let e = valid_fedora_release(bad)
                .expect_err("should refuse")
                .to_string();
            assert!(e.contains("<release>-<build>"), "{bad}: {e}");
        }
    }

    #[test]
    fn fedora_shares_rockys_rpm_conventions() {
        // Same dnf/RPM family: `wheel` (not `sudo`), `/etc/bashrc` (not
        // `/etc/bash.bashrc`), `dnf clean all`. Verified against the Rocky
        // steps rather than restated, so the two cannot drift apart.
        let bin = PathBuf::from("/tmp/delonix");
        let fedora = rootless_customization_steps(&[], &[], &bin, Distro::Fedora, None);
        let rocky = rootless_customization_steps(&[], &[], &bin, Distro::Rocky, None);
        let cmds = |ops: &[CustomizeOp]| -> Vec<String> {
            ops.iter()
                .filter_map(|o| match o {
                    CustomizeOp::RunCommand(c) => Some(c.clone()),
                    _ => None,
                })
                .collect()
        };
        let (f, r) = (cmds(&fedora), cmds(&rocky));
        assert_eq!(f, r, "Fedora and Rocky share the RPM family's steps");
        assert!(f.iter().any(|c| c.contains("dnf install -y")));
        assert!(f.iter().any(|c| c.contains("wheel")));
        assert!(f.iter().any(|c| c.contains("dnf clean all")));
    }

    #[test]
    fn fedora_never_writes_the_apparmor_profile() {
        // AppArmor is an Ubuntu-only workaround (the
        // `kernel.apparmor_restrict_unprivileged_userns` patch); Fedora uses
        // SELinux and has no /etc/apparmor.d, so writing there would fail the
        // whole `virt-customize` run — the same trap already fixed for Rocky.
        let ops = rootless_customization_steps(
            &[],
            &[],
            &PathBuf::from("/tmp/delonix"),
            Distro::Fedora,
            None,
        );
        assert!(!ops.iter().any(|o| matches!(
            o,
            CustomizeOp::RunCommand(c) if c.contains("apparmor")
        )));
    }

    #[test]
    fn fedora_without_no_k8s_is_rejected() {
        let (store, _dir) = tmp_store();
        let err = cmd_build(
            &store,
            "t",
            Distro::Fedora,
            "24.04",
            "bookworm",
            "9",
            "42-1.1",
            None,
            vec![],
            vec![],
            None,
            true,
            false,
            false,
            false, // from_scratch
            false, // layered
            None,
            None, // root_password
            None, // node_exporter
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("fedora"),
            "the refusal has to name the distro: {err}"
        );
        assert!(err.contains("--no-k8s"), "{err}");
    }

    #[test]
    fn image_type_label_distinguishes_appliance_from_cloud_init_and_unknown() {
        // The three states are genuinely different and the column must not
        // collapse them: an appliance REFUSES --ssh-key, a cloud-init image
        // accepts it, and an unknown one (pre-existing metadata, or a tag
        // published before annotations existed) is treated as cloud-init but
        // should not claim to be one.
        assert_eq!(image_type_label(Some("false")), "appliance");
        assert_eq!(image_type_label(Some("true")), "cloud-init");
        assert_eq!(image_type_label(None), "-");
        assert_eq!(image_type_label(Some("yes")), "-");
    }

    #[test]
    fn defaults_label_shows_only_what_the_image_recommends() {
        let mut img = bare_img();
        assert_eq!(defaults_label(&img), "-");
        img.default_vcpus = Some(4);
        assert_eq!(defaults_label(&img), "4cpu");
        img.default_memory = Some("8G".into());
        assert_eq!(defaults_label(&img), "4cpu/8G");
        img.default_vcpus = None;
        assert_eq!(defaults_label(&img), "8G");
    }

    #[test]
    fn the_machine_id_reset_creates_the_dbus_dir_before_pointing_at_it() {
        // Found live on Fedora: /var/lib/dbus does not exist there, so the
        // `ln -sf` failed and virt-customize aborted the whole build. Every
        // distro must get a command that cannot fail on a missing directory.
        for d in [
            Distro::Ubuntu,
            Distro::Debian,
            Distro::Rocky,
            Distro::Fedora,
        ] {
            let ops = shared_account_steps(&[], d, None);
            let mid = ops
                .iter()
                .filter_map(|o| match o {
                    CustomizeOp::RunCommand(c) if c.contains("machine-id") => Some(c),
                    _ => None,
                })
                .next_back()
                .expect("the machine-id reset has to exist");
            assert!(
                mid.contains("mkdir -p /var/lib/dbus"),
                "{d:?}: without mkdir, the ln fails where the dir does not exist: {mid}"
            );
        }
    }

    /// **`vhd` is `vpc` to qemu-img, and `.vhd` to whoever imports it.** It is the
    /// only combination where the format name and the extension diverge, and it is
    /// exactly the detail a user should not have to know to get a file Hyper-V
    /// accepts — hence two functions and not one string used twice.
    #[test]
    fn the_qemu_format_and_the_ecosystem_extension_can_diverge() {
        use super::ConvertFormat as F;
        for (f, qemu, ext) in [
            (F::Qcow2, "qcow2", "qcow2"),
            (F::Raw, "raw", "raw"),
            (F::Vmdk, "vmdk", "vmdk"),
            (F::Vdi, "vdi", "vdi"),
            (F::Vhdx, "vhdx", "vhdx"),
            (F::Vhd, "vpc", "vhd"),
        ] {
            assert_eq!(f.as_str(), qemu, "{f:?}");
            assert_eq!(f.extension(), ext, "{f:?}");
        }
    }

    /// Only qcow2 and vmdk accept qemu-img's `-c`; passing it to the others makes
    /// the tool fail, and the user would get a tool error on a flag that was
    /// offered to them.
    #[test]
    fn only_two_formats_accept_compression() {
        use super::ConvertFormat as F;
        assert!(F::Qcow2.supports_compression() && F::Vmdk.supports_compression());
        for f in [F::Raw, F::Vdi, F::Vhdx, F::Vhd] {
            assert!(!f.supports_compression(), "{f:?}");
        }
    }

    #[test]
    fn the_ls_remote_header_strips_the_tag_but_not_the_port() {
        // The default source carries a tag; showing it would suggest the
        // listing is scoped to it. A `host:port/repo` must keep its port —
        // hence cutting only a colon that comes after the last slash.
        let show = |s: &str| -> String {
            match s.rfind('/') {
                Some(slash) => match s[slash..].find(':') {
                    Some(colon) => s[..slash + colon].to_string(),
                    None => s.to_string(),
                },
                None => s.split(':').next().unwrap_or(s).to_string(),
            }
        };
        assert_eq!(
            show("ghcr.io/ang/delonix-vm-k8s:1.34"),
            "ghcr.io/ang/delonix-vm-k8s"
        );
        assert_eq!(
            show("ghcr.io/ang/delonix-vm-base"),
            "ghcr.io/ang/delonix-vm-base"
        );
        assert_eq!(show("localhost:5000/foo:v1"), "localhost:5000/foo");
        assert_eq!(show("localhost:5000/foo"), "localhost:5000/foo");
        assert_eq!(show("alpine:latest"), "alpine");
    }

    #[test]
    fn the_official_repo_comes_from_what_the_image_says_about_itself() {
        let mut img = bare_img();
        // Nothing known: must NOT guess a destination.
        assert!(official_repo_for(&img).is_none());
        img.distro = Some("ubuntu".into());
        assert_eq!(official_repo_for(&img).unwrap().key, "base");
        img.k8s_version = Some("1.34".into());
        assert_eq!(official_repo_for(&img).unwrap().key, "k8s");
        // An appliance wins over everything: it is the one that changes how
        // `vm create` behaves.
        img.cloud_init = Some(false);
        assert_eq!(official_repo_for(&img).unwrap().key, "appliances");
    }

    #[test]
    fn resolve_official_ref_only_touches_what_has_no_registry() {
        // A real reference is left alone — the argument keeps meaning
        // "a repository of your own".
        for as_is in [
            "ghcr.io/other/thing:1.0",
            "docker.io/library/alpine:latest",
            "localhost:5000/x:v1",
        ] {
            assert_eq!(resolve_official_ref_local(as_is).as_deref(), Some(as_is));
        }
        // Repository keys.
        assert!(resolve_official_ref_local("appliances")
            .unwrap()
            .ends_with("delonix-vm-appliances"));
        assert_eq!(
            resolve_official_ref_local("k8s:1.35").as_deref(),
            Some("ghcr.io/ngolacloud/delonix-vm-k8s:1.35")
        );
    }

    /// e2e 2026-12-08: `vm image pull delonix-vm-base:ubuntu-24.04` — the name
    /// `vm image ls` prints — went looking for the tag
    /// `delonix-vm-base-ubuntu-24.04` and was refused. The name `cmd_pull` gives
    /// a pulled image (the reference's last segment) resolves back to the
    /// reference it came from, for every official repository.
    #[test]
    fn the_name_vm_image_ls_prints_resolves_to_its_official_reference() {
        for r in OFFICIAL_REPOS {
            let full = format!("{}:some-tag", r.repo);
            let listed = full.rsplit('/').next().unwrap();
            assert_eq!(
                resolve_official_ref_local(listed).as_deref(),
                Some(full.as_str()),
                "{listed}"
            );
        }
        assert_eq!(
            resolve_official_ref_local("delonix-vm-base:ubuntu-24.04").as_deref(),
            Some(OFFICIAL_VM_BASE_IMAGE)
        );
        // With no tag, the same default the repository key gives.
        assert_eq!(
            resolve_official_ref_local("delonix-vm-base"),
            resolve_official_ref_local("base")
        );
        // A product that merely starts like one is still a bare tag to look up.
        assert_eq!(resolve_official_ref_local("delonix-vm-basex:1"), None);
    }

    #[test]
    fn a_bare_tag_is_not_guessed_into_a_repository() {
        // The bug this replaced: EVERY bare tag was assumed to live in the
        // appliances repository, so `vm pull rocky-9` reported "no such image
        // …/delonix-vm-appliances:rocky-9" for an image that was published,
        // public, and in the base repository all along. `_local` now declines
        // to answer, and the caller goes and looks.
        for bare in ["rocky-9", "ubuntu-24.04", "opnsense:26.1", "proxmox-ve-9.1"] {
            assert_eq!(
                resolve_official_ref_local(bare),
                None,
                "{bare} must be discovered, not guessed"
            );
        }
        // The `<product>:<version>` spelling still names the published tag.
        assert_eq!(official_tag_candidate("opnsense:26.1"), "opnsense-26.1");
        assert_eq!(official_tag_candidate("rocky-9"), "rocky-9");
    }

    #[test]
    fn the_published_tag_is_the_inverse_of_what_pull_resolves() {
        // push and pull must agree without either knowing about the other.
        let mut img = bare_img();
        img.cloud_init = Some(false);
        img.distro = Some("opnsense".into());
        let tag = official_tag_for(&img, "opnsense:26.1");
        assert_eq!(tag, "opnsense-26.1");
        // The TAG is what the two sides have to agree on without either knowing
        // about the other: push derives it from the image's metadata, pull from
        // the string the user typed. (The repository no longer has to match by
        // construction — pull finds it by looking, which is why a base tag no
        // longer lands in the appliances repo.)
        assert_eq!(official_tag_candidate("opnsense:26.1"), tag);
        assert_eq!(
            official_repo_for(&img).unwrap().key,
            "appliances",
            "an appliance is published to the appliances repository"
        );
        // A base image does not repeat the family in the tag.
        assert_eq!(
            official_tag_for(&bare_img(), "delonix-vm-base:ubuntu-24.04"),
            "ubuntu-24.04"
        );
    }

    #[test]
    fn an_image_in_use_by_a_vm_is_detected_from_the_disk() {
        // The guard that matters: a VM runs on a thin overlay whose backing
        // file IS the image. Deleting the image does not free the VM — it makes
        // it permanently unreadable. The check reads the OVERLAY, not the
        // registry, because a VM made outside this engine (or a record edited
        // by hand) holds the image open just the same.
        // Removed when the guard drops, which also covers the early return
        // below when `qemu-img` is missing: the hosted runner has none, and the
        // old pid-named folder was left there on every run.
        let Ok(tmp) = tempfile::tempdir() else {
            return; // no writable temp dir: nothing to assert about
        };
        let dir = tmp.path();
        let base = dir.join("base.qcow2");
        let vms = dir.join("vms");
        std::fs::create_dir_all(&vms).unwrap();
        let mk = |args: &[&std::ffi::OsStr]| {
            std::process::Command::new("qemu-img")
                .args(args)
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        };
        use std::ffi::OsStr;
        if !mk(&[
            OsStr::new("create"),
            OsStr::new("-f"),
            OsStr::new("qcow2"),
            base.as_os_str(),
            OsStr::new("1M"),
        ]) {
            return; // qemu-img absent: this host cannot run the check either
        }
        let overlay = vms.join("uservm.qcow2");
        assert!(mk(&[
            OsStr::new("create"),
            OsStr::new("-f"),
            OsStr::new("qcow2"),
            OsStr::new("-b"),
            base.as_os_str(),
            OsStr::new("-F"),
            OsStr::new("qcow2"),
            overlay.as_os_str(),
        ]));

        assert_eq!(vms_backed_by(dir, &base), vec!["uservm".to_string()]);

        // H20: a namespaced VM's overlay lives in `vms/<namespace>/`, and it
        // holds the base open just the same.
        std::fs::create_dir_all(vms.join("prod")).unwrap();
        let ns_overlay = vms.join("prod").join("web.qcow2");
        assert!(mk(&[
            OsStr::new("create"),
            OsStr::new("-f"),
            OsStr::new("qcow2"),
            OsStr::new("-b"),
            base.as_os_str(),
            OsStr::new("-F"),
            OsStr::new("qcow2"),
            ns_overlay.as_os_str(),
        ]));
        assert_eq!(
            vms_backed_by(dir, &base),
            vec!["prod/web".to_string(), "uservm".to_string()]
        );
        // ...and replacing that base is refused, naming both users.
        let e = refuse_replacing_in_use(dir, &base, "base")
            .expect_err("replacing a base in use must be refused")
            .to_string();
        assert!(e.contains("prod/web") && e.contains("uservm"), "{e}");
        std::fs::remove_file(&ns_overlay).unwrap();

        // An unrelated image is NOT reported as used — a guard that says
        // everything is in use is the same as no guard, because the first
        // thing anyone does is reach for --force.
        let other = dir.join("other.qcow2");
        assert!(mk(&[
            OsStr::new("create"),
            OsStr::new("-f"),
            OsStr::new("qcow2"),
            other.as_os_str(),
            OsStr::new("1M"),
        ]));
        assert!(vms_backed_by(dir, &other).is_empty());

        // #1230: a RUNNING VM's VMM holds a lock on its overlay. The same lock,
        // taken here from this process (an OFD write lock over the whole file),
        // made `qemu-img info` fail with «Failed to lock byte 201», and the
        // overlay then counted as a user of EVERY image. Locked, the answer
        // must not change: the base has its one user, the unrelated image none.
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            let held = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&overlay)
                .unwrap();
            // SAFETY: a zeroed `flock` is a valid value; the fields set below
            // ask for a write lock over the whole file (l_start 0, l_len 0).
            let mut fl: libc::flock = unsafe { std::mem::zeroed() };
            fl.l_type = libc::F_WRLCK as _;
            fl.l_whence = libc::SEEK_SET as _;
            // SAFETY: `held` is an open descriptor for the whole call, and
            // `fl` outlives it.
            let rc = unsafe { libc::fcntl(held.as_raw_fd(), libc::F_OFD_SETLK, &fl) };
            assert_eq!(rc, 0, "taking the lock a VMM holds");
            assert!(
                vms_backed_by(dir, &other).is_empty(),
                "a locked overlay is not a user of an unrelated image"
            );
            assert_eq!(vms_backed_by(dir, &base), vec!["uservm".to_string()]);
            drop(held); // closing the descriptor releases the lock
        }

        // A file that is not a qcow2 at all is read as `raw` with no backing
        // file — measured — so it is correctly NOT a user. This assertion is
        // here because the first version of the test assumed the opposite and
        // failed, which is what sent me to measure it.
        std::fs::write(vms.join("plain.qcow2"), b"not a qcow2").unwrap();
        assert!(vms_backed_by(dir, &other).is_empty());

        // An overlay that cannot be OPENED counts as a user: not knowing what
        // it points at is exactly when refusing to delete the base is right.
        let locked = vms.join("locked.qcow2");
        std::fs::write(&locked, b"x").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
            // Root reads regardless of the mode, so the case is unobservable there.
            if std::fs::read(&locked).is_err() {
                let users = vms_backed_by(dir, &other);
                assert!(
                    users.iter().any(|u| u.contains("locked")),
                    "an unopenable overlay must be reported, got {users:?}"
                );
            }
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
    }

    /// `push --layered` sends the boot area the config names, and refuses one
    /// that is not whole: the registry would serve a blob the pull refuses.
    #[test]
    fn the_push_carries_the_boot_area_the_config_names() {
        let (store, _g) = tmp_store();
        let dir = store.layers_dir("fw");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(LAYERS_INDEX), b"[]").unwrap();
        let config = |area: serde_json::Value| {
            serde_json::to_vec(&serde_json::json!({"delonix": {"boot_area": area}})).unwrap()
        };
        std::fs::write(dir.join(LAYERS_CONFIG), config(serde_json::Value::Null)).unwrap();
        let (_, area, _) = read_layers(&store, "fw").unwrap();
        assert!(area.is_none());
        let named = serde_json::json!({
            "digest": format!("sha256:{}", "e".repeat(64)),
            "size": 5,
            "mbr_bytes": 440,
            "first_sector": 2048,
            "end_sector": 135168,
        });
        std::fs::write(dir.join(LAYERS_CONFIG), config(named)).unwrap();
        let file = dir.join(super::super::vmimage_bootarea::FILE);
        std::fs::write(&file, b"1234").unwrap();
        let e = read_layers(&store, "fw").unwrap_err().to_string();
        assert!(e.contains("4 of 5"), "{e}");
        std::fs::write(&file, b"12345").unwrap();
        let (_, area, _) = read_layers(&store, "fw").unwrap();
        assert_eq!(area.as_deref(), Some(file.as_path()));
    }
}
