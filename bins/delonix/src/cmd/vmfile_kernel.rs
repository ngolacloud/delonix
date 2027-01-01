//! `KERNEL` and `INITRD` — the kernel is declared in the Vmfile (ADR-0103, P1).
//!
//! `KERNEL <package> [--purge-others]` installs the kernel the image boots and,
//! with `--purge-others`, removes every other kernel with its modules.
//! `INITRD --modules=<list>` rebuilds that kernel's initrd with exactly those
//! drivers. `BOOT direct` (P2) extracts that kernel and initrd beside the qcow2
//! so `vm create` boots them with no firmware and no bootloader.
//!
//! `KERNEL --file=<path>` brings a kernel built outside the image (a microVM
//! kernel with virtio built in): it is read from the build context, never
//! installed in the guest, and booted directly with no initrd — so the root is
//! named by its partition (`root=PARTUUID=`), which the kernel resolves on its
//! own, instead of `root=UUID=`, which only an initrd can (measured: the same
//! kernel and disk mount the root at 0.21 s with one and stop at «Cannot open
//! root device» with the other).
//!
//! **Never `uname -r`.** Inside `virt-customize` the running kernel is the
//! libguestfs appliance's, not the guest's: an initrd built for it would not
//! boot the VM, and a version read from it would be recorded as the image's.
//! The version always comes from the files the package owns, and is written to
//! [`KERNEL_VERSION_PATH`] — the same file the golden recipe already writes —
//! for `INITRD` and the measurement to read.

use super::vmimage::CustomizeOp;

/// Where the image records which kernel it boots. Shared with the golden
/// recipe (`vmimage::common_customization_steps` writes it too).
pub(crate) const KERNEL_VERSION_PATH: &str = "/etc/delonix-kernel-version";

/// Where the kernel an image boots comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum KernelSource {
    /// `KERNEL <package>`: installed in the guest by its package manager.
    Package(String),
    /// `KERNEL --file=<path>`: a file of the build context, booted directly.
    File(String),
}

/// `KERNEL <package>|--file=<path> [--purge-others]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KernelSpec {
    pub(crate) source: KernelSource,
    /// With a package: every OTHER kernel goes. With `--file`: every packaged
    /// kernel goes, since none of them is the one the image boots.
    pub(crate) purge_others: bool,
}

impl KernelSpec {
    /// The context path of a `--file` kernel.
    pub(crate) fn file(&self) -> Option<&str> {
        match &self.source {
            KernelSource::File(f) => Some(f),
            KernelSource::Package(_) => None,
        }
    }
}

/// `KERNEL linux-image-cloud-amd64 --purge-others`, `KERNEL --file=./bzImage`.
pub(crate) fn parse_kernel(rest: &str) -> std::result::Result<KernelSpec, String> {
    let mut source: Option<KernelSource> = None;
    let mut purge_others = false;
    for w in rest.split_whitespace() {
        let next = match w {
            "--purge-others" => {
                purge_others = true;
                continue;
            }
            f if f.starts_with("--file=") => {
                let path = &f["--file=".len()..];
                if path.is_empty() {
                    return Err("KERNEL --file= needs a path in the build context".into());
                }
                KernelSource::File(path.to_string())
            }
            f if f.starts_with("--") => {
                return Err(format!(
                    "KERNEL: unknown flag {f} — supported: --file=<path>, --purge-others"
                ))
            }
            p => {
                if !super::vmspec::valid_pkg(p) {
                    return Err(format!("KERNEL: '{p}' is not a package name"));
                }
                KernelSource::Package(p.to_string())
            }
        };
        if source.is_some() {
            return Err(
                "KERNEL takes exactly one kernel: a package or --file=<path>, not both".into(),
            );
        }
        source = Some(next);
    }
    let source = source.ok_or_else(|| {
        "KERNEL needs a package (linux-image-cloud-amd64, linux-image-virtual, kernel-core) \
         or --file=<path>"
            .to_string()
    })?;
    Ok(KernelSpec {
        source,
        purge_others,
    })
}

/// What `KERNEL --file=` accepts, as read from the file's own header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum KernelFormat {
    /// The x86 boot protocol's bzImage (`HdrS`): what distros ship as `vmlinuz`.
    BzImage,
    /// An uncompressed x86-64 ELF `vmlinux` with a PVH entry note.
    ElfPvh,
}

/// A `KERNEL --file=` kernel, inspected before any disk work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileKernel {
    pub(crate) format: KernelFormat,
    /// `uname -r` shape: the first word of the kernel's own version string.
    pub(crate) version: String,
}

fn le16(b: &[u8], at: usize) -> Option<usize> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?) as usize)
}

fn le32(b: &[u8], at: usize) -> Option<usize> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?) as usize)
}

fn le64(b: &[u8], at: usize) -> Option<usize> {
    usize::try_from(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?)).ok()
}

/// The first word of a kernel version string, if it looks like `uname -r`.
fn version_word(s: &[u8]) -> Option<String> {
    let end = s
        .iter()
        .position(|&c| c == 0 || c == b' ')
        .unwrap_or(s.len());
    let w = std::str::from_utf8(&s[..end]).ok()?;
    let ok = (1..=64).contains(&w.len())
        && w.chars().next().is_some_and(|c| c.is_ascii_digit())
        && w.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+' | '~'));
    ok.then(|| w.to_string())
}

/// Whether an ELF64 image carries the PVH entry note (`Xen`, type 18,
/// `XEN_ELFNOTE_PHYS32_ENTRY`) — what Cloud Hypervisor and QEMU need to boot
/// an ELF `vmlinux` directly.
fn has_pvh_note(b: &[u8]) -> bool {
    let (Some(phoff), Some(phentsize), Some(phnum)) = (le64(b, 32), le16(b, 54), le16(b, 56))
    else {
        return false;
    };
    (0..phnum).any(|i| {
        let ph = phoff + i * phentsize;
        // PT_NOTE
        if le32(b, ph) != Some(4) {
            return false;
        }
        let (Some(off), Some(size)) = (le64(b, ph + 8), le64(b, ph + 32)) else {
            return false;
        };
        let mut at = off;
        let end = off.saturating_add(size).min(b.len());
        while at + 12 <= end {
            let (Some(namesz), Some(descsz), Some(kind)) =
                (le32(b, at), le32(b, at + 4), le32(b, at + 8))
            else {
                return false;
            };
            let name = b.get(at + 12..at + 12 + namesz).unwrap_or_default();
            if kind == 18 && name == b"Xen\0" {
                return true;
            }
            at += 12 + namesz.div_ceil(4) * 4 + descsz.div_ceil(4) * 4;
        }
        false
    })
}

/// Reads what kind of kernel `bytes` is and its version. Fail-closed: anything
/// that is not a bzImage or a PVH-bootable x86-64 ELF is refused, by name —
/// a compressed `vmlinux.gz` or an arm64 `Image` would only fail later, inside
/// the hypervisor, with a far less useful message (VM images stay amd64,
/// ADR-0018).
pub(crate) fn inspect_kernel_file(bytes: &[u8]) -> std::result::Result<FileKernel, String> {
    if bytes.get(0x202..0x206) == Some(b"HdrS") {
        let protocol = le16(bytes, 0x206).unwrap_or(0);
        // XLF_KERNEL_64 (boot protocol 2.12+): a 64-bit entry point.
        if protocol >= 0x020c && le16(bytes, 0x236).unwrap_or(0) & 1 == 0 {
            return Err("this bzImage has no 64-bit entry point — VM images are x86-64".into());
        }
        let version = le16(bytes, 0x20e)
            .filter(|&o| o != 0)
            .and_then(|o| version_word(bytes.get(o + 0x200..)?))
            .ok_or("this bzImage does not say which kernel version it is")?;
        return Ok(FileKernel {
            format: KernelFormat::BzImage,
            version,
        });
    }
    if bytes.starts_with(b"\x7fELF") {
        if bytes.get(4) != Some(&2) || bytes.get(5) != Some(&1) || le16(bytes, 18) != Some(62) {
            return Err(
                "this ELF is not a little-endian x86-64 kernel — VM images are x86-64".into(),
            );
        }
        if !has_pvh_note(bytes) {
            return Err(
                "this vmlinux has no PVH entry note, so a hypervisor cannot boot it directly — \
                 use the bzImage of the same build"
                    .into(),
            );
        }
        let marker = b"Linux version ";
        let version = bytes
            .windows(marker.len())
            .position(|w| w == marker)
            .and_then(|at| version_word(&bytes[at + marker.len()..]))
            .ok_or("this vmlinux carries no «Linux version» string")?;
        return Ok(FileKernel {
            format: KernelFormat::ElfPvh,
            version,
        });
    }
    Err(
        "not a kernel a VM can boot directly: neither a bzImage nor an x86-64 ELF vmlinux \
         (a compressed vmlinux.gz or an arm64 Image is refused)"
            .into(),
    )
}

/// A kernel module name as `modprobe` takes it. Strict: it is written into a
/// config file and a dracut argument.
fn valid_module(m: &str) -> bool {
    !m.is_empty()
        && m.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && m.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// `INITRD --modules=virtio_pci,virtio_blk,ext4`.
pub(crate) fn parse_initrd(rest: &str) -> std::result::Result<Vec<String>, String> {
    let mut modules: Option<Vec<String>> = None;
    for w in rest.split_whitespace() {
        let list = w
            .strip_prefix("--modules=")
            .ok_or_else(|| format!("INITRD takes only --modules=<a,b,…>, got '{w}'"))?;
        if modules.is_some() {
            return Err("INITRD: --modules given twice — put the whole list in one".into());
        }
        let m: Vec<String> = list
            .split(',')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        if let Some(bad) = m.iter().find(|x| !valid_module(x)) {
            return Err(format!("INITRD --modules: '{bad}' is not a module name"));
        }
        modules = Some(m);
    }
    match modules {
        Some(m) if !m.is_empty() => Ok(m),
        _ => Err(
            "INITRD needs --modules=<list> — the drivers the VM needs to reach its root \
             (virtio_pci,virtio_blk and the root filesystem's module)"
                .into(),
        ),
    }
}

/// A shell function `kver` that prints the image's kernel version: the one
/// `KERNEL` recorded, when its kernel is still there, otherwise the highest
/// version installed (`/boot/vmlinuz-*` on Debian/Ubuntu,
/// `/lib/modules/*/vmlinuz` on Fedora/RHEL). Never `uname -r`.
pub(crate) fn kver_fn() -> String {
    let path = KERNEL_VERSION_PATH;
    format!(
        "kver() {{ v=; if [ -s {path} ]; then v=$(cat {path}); \
         if [ ! -e \"/boot/vmlinuz-$v\" ] && [ ! -e \"/lib/modules/$v/vmlinuz\" ]; then v=; fi; fi; \
         if [ -z \"$v\" ]; then v=$({{ ls /boot/vmlinuz-* 2>/dev/null | sed 's#.*/vmlinuz-##'; \
         ls -d /lib/modules/*/vmlinuz 2>/dev/null | sed 's#^/lib/modules/##; s#/vmlinuz$##'; }} | sort -uV | tail -1); fi; \
         printf '%s' \"$v\"; }}"
    )
}

/// `BOOT firmware|direct [--purge-bootloader] [--cmdline=<…>]`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct BootSpec {
    /// `direct`: the kernel and initrd are extracted beside the qcow2 and
    /// booted with no firmware. `firmware`: today's path, stated explicitly.
    pub(crate) direct: bool,
    /// What goes after `root=… ro` (default `console=ttyS0`).
    pub(crate) cmdline: Option<String>,
    /// `direct --purge-bootloader`: grub, shim, `/boot/grub`, the ESP and the
    /// BIOS boot partition leave the image ([`purge_bootloader_op`]). Only the
    /// recipe removes what makes an image bootable through firmware.
    pub(crate) purge_bootloader: bool,
}

/// The kernel command line `BOOT direct` uses when the recipe gives none:
/// `vm console` is a serial console.
pub(crate) const DEFAULT_CMDLINE: &str = "console=ttyS0";

/// `BOOT direct --cmdline="console=ttyS0 quiet"`,
/// `BOOT direct --purge-bootloader --cmdline="console=ttyS0 quiet"`.
pub(crate) fn parse_boot(rest: &str) -> std::result::Result<BootSpec, String> {
    let rest = rest.trim();
    let (mode, tail) = match rest.split_once(char::is_whitespace) {
        Some((m, t)) => (m, t.trim()),
        None => (rest, ""),
    };
    let direct = match mode {
        "direct" => true,
        "firmware" => false,
        "" => return Err("BOOT needs a mode: firmware or direct".into()),
        other => {
            return Err(format!(
                "BOOT: '{other}' is not a mode — firmware or direct"
            ))
        }
    };
    let (purge_bootloader, raw) = boot_flags(tail)?;
    if purge_bootloader && !direct {
        return Err(
            "BOOT firmware --purge-bootloader: the bootloader is how a firmware boot finds the \
             kernel — purging it leaves an image nothing can boot (use BOOT direct)"
                .into(),
        );
    }
    let cmdline = match raw {
        None => None,
        Some(v) => {
            if !direct {
                return Err(
                    "BOOT firmware --cmdline: with firmware boot the bootloader inside the disk owns \
                     the command line — use BOOT direct, or set it in the image (grub)"
                        .into(),
                );
            }
            if v.is_empty() {
                return Err("BOOT --cmdline= is empty — drop it to get console=ttyS0".into());
            }
            if !v.chars().all(|c| c.is_ascii_graphic() || c == ' ') || v.contains(['"', '\'', '\\'])
            {
                return Err(
                    "BOOT --cmdline: printable ASCII only, no quotes or backslashes".into(),
                );
            }
            if v.split_whitespace().any(|w| w.starts_with("root=")) {
                return Err(
                    "BOOT --cmdline must not set root= — the build reads the root filesystem's UUID \
                     from the disk and adds it"
                        .into(),
                );
            }
            Some(v.to_string())
        }
    };
    Ok(BootSpec {
        direct,
        cmdline,
        purge_bootloader,
    })
}

const PURGE_BOOTLOADER: &str = "--purge-bootloader";

/// What follows `BOOT`'s mode: `--purge-bootloader` and `--cmdline=<…>`, in
/// any order. The command line is the rest of the line unless it is quoted;
/// a bare `--purge-bootloader` word ends it (no kernel argument is spelled so).
fn boot_flags(mut t: &str) -> std::result::Result<(bool, Option<&str>), String> {
    let (mut purge, mut cmdline) = (false, None);
    while !t.is_empty() {
        if let Some(r) = t
            .strip_prefix(PURGE_BOOTLOADER)
            .filter(|r| r.is_empty() || r.starts_with(char::is_whitespace))
        {
            purge = true;
            t = r.trim_start();
        } else if let Some(v) = t.strip_prefix("--cmdline=") {
            if cmdline.is_some() {
                return Err("BOOT: --cmdline= given twice".into());
            }
            // One pair of surrounding quotes is the recipe's, not the kernel's.
            let quoted = v
                .chars()
                .next()
                .filter(|q| *q == '"' || *q == '\'')
                .and_then(|q| v[1..].find(q).map(|end| (&v[1..1 + end], &v[2 + end..])));
            let (value, rest) = match quoted {
                Some((value, rest)) if rest.is_empty() || rest.starts_with(char::is_whitespace) => {
                    (value, rest)
                }
                Some(_) => return Err("BOOT --cmdline: text right after the closing quote".into()),
                None => match v.find(&format!(" {PURGE_BOOTLOADER}")) {
                    Some(i) => (&v[..i], &v[i..]),
                    None => (v, ""),
                },
            };
            cmdline = Some(value.trim());
            t = rest.trim_start();
        } else {
            return Err(format!(
                "BOOT takes only {PURGE_BOOTLOADER} and --cmdline=<…> after the mode, got '{t}'"
            ));
        }
    }
    Ok((purge, cmdline))
}

/// How the kernel command line names the root filesystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RootRef {
    /// The filesystem's UUID: resolved by the initrd (a distro kernel).
    Uuid(String),
    /// The GPT partition's GUID: resolved by the kernel itself, so a kernel
    /// with no initrd (`KERNEL --file=`) can find its root.
    PartUuid(String),
}

/// The full command line of a direct-boot image: the root the build read from
/// the disk, mounted read-only as a distro's bootloader does (systemd remounts
/// it as `/etc/fstab` says), then the recipe's own arguments.
pub(crate) fn boot_cmdline(root: &RootRef, extra: Option<&str>) -> String {
    let root = match root {
        RootRef::Uuid(u) => format!("UUID={u}"),
        RootRef::PartUuid(u) => format!("PARTUUID={u}"),
    };
    format!("root={root} ro {}", extra.unwrap_or(DEFAULT_CMDLINE))
}

/// A filesystem UUID (`guestfish vfs-uuid`) or a GPT partition GUID
/// (`part-get-gpt-guid`). Strict, since it becomes part of every VM's kernel
/// command line.
pub(crate) fn valid_uuid(u: &str) -> bool {
    (8..=64).contains(&u.len()) && u.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

/// `BOOT direct` holds the kernel packages: with direct boot the kernel the VM
/// runs is the one extracted at build time, so a kernel upgraded inside the
/// guest is never booted — and its modules would replace the running kernel's
/// on the next autoremove, leaving the VM without drivers after a reboot.
/// Changing the kernel is rebuilding the image (ADR-0103).
///
/// apt: `apt-mark hold` on every installed `linux-image-*`/`linux-modules-*`
/// (the metapackage included). dnf: `exclude=kernel*` in `dnf.conf` — the
/// versionlock plugin is not in every cloud image, `exclude` is core dnf.
pub(crate) fn hold_op() -> CustomizeOp {
    let apt = "pkgs=$(dpkg-query -W -f='${binary:Package} ${db:Status-Abbrev}\\n' 'linux-image-*' 'linux-modules-*' 2>/dev/null \
               | while read -r p s; do if [ \"$s\" = ii ]; then printf '%s ' \"$p\"; fi; done); \
               if [ -n \"$pkgs\" ]; then apt-mark hold $pkgs >/dev/null; fi";
    let dnf = super::vmfile_slim::dnf_conf("exclude", "kernel*");
    CustomizeOp::RunCommand(super::vmfile_slim::pm_switch("BOOT", apt, &dnf))
}

/// The packages of a bootloader, by name: grub (Debian's `grub-*`, Fedora's
/// `grub2-*`) and shim, with their helpers. Nothing else goes by this rule.
///
/// **`os-prober` is in the set because on rpm the set is not closed without
/// it**, measured inside a stock Rocky 9 cloud image (2026-12-16): its only
/// consumer is grub (`rpm -q --whatrequires os-prober` answers
/// `grub2-tools`), it needs grub itself (`rpm -qR os-prober` lists
/// `grub2-tools-minimal`), and its own summary is «Probes disks on the system
/// for installed operating systems» — it exists to fill grub's menu with the
/// other systems on the disk and has no purpose once grub is gone. Without it
/// the guard below refused the whole purge by name, so
/// `BOOT direct --purge-bootloader` could not complete on ANY rpm guest:
/// `rpm -e --test` answered «grub2-tools-minimal is needed by (installed)
/// os-prober». With it, the same `rpm -e --test` exits 0 and nothing outside
/// the bootloader is touched — which is the property, not the width of the
/// pattern.
const BOOTLOADER_PKGS: &str = "^(grub|grub2|shim|os-prober)(-|$)";

/// `BOOT direct --purge-bootloader`, inside the guest. One command, so a
/// failure at any point fails the step:
///
/// 1. the bootloader's packages ([`BOOTLOADER_PKGS`]) are purged — and ONLY
///    they: apt is asked first what it would take (`apt-get -s`), rpm whether
///    anything else needs them (`rpm -e --test`), and anything outside the
///    bootloader is refused by name. That check is what makes it safe to pass
///    `--allow-remove-essential`: Debian marks `grub-efi-amd64-signed`
///    Protected, so a plain `apt-get purge -y` refuses it (measured on trixie's
///    cloud image, 2026-12-01). What only they needed follows (`autoremove`;
///    dnf's `clean_requirements_on_remove`);
/// 2. `/boot/grub` and `/boot/grub2` (written by `grub-install`, owned by no
///    package) go, and the ESP's mount point when it is empty;
/// 3. the `/boot/efi` (or `/efi`) vfat line leaves `/etc/fstab`: the build
///    then deletes the ESP itself, and a missing device in `fstab` would drop
///    the boot into emergency mode.
pub(crate) fn purge_bootloader_op() -> CustomizeOp {
    let apt = format!(
        "export DEBIAN_FRONTEND=noninteractive; \
         pkgs=$(dpkg-query -W -f='${{Package}} ${{db:Status-Abbrev}}\\n' 2>/dev/null | while read -r p s; do \
         [ \"$s\" = ii ] && printf '%s\\n' \"$p\"; done | grep -E '{BOOTLOADER_PKGS}' | tr '\\n' ' '); \
         if [ -n \"$pkgs\" ]; then \
         sim=$(apt-get -s purge $pkgs) || {{ echo 'BOOT --purge-bootloader: apt cannot plan the purge' >&2; exit 1; }}; \
         extra=$(printf '%s\\n' \"$sim\" | sed -n 's/^Purg \\([^ :]*\\).*/\\1/p' | grep -vE '{BOOTLOADER_PKGS}' | tr '\\n' ' '); \
         if [ -n \"$extra\" ]; then echo \"BOOT --purge-bootloader: purging the bootloader would also remove $extra— refused\" >&2; exit 1; fi; \
         apt-get purge -y --allow-remove-essential $pkgs && apt-get autoremove -y --purge || exit 1; fi"
    );
    let dnf = format!(
        "pkgs=$(rpm -qa --qf '%{{NAME}}\\n' | grep -E '{BOOTLOADER_PKGS}' | sort -u | tr '\\n' ' '); \
         if [ -n \"$pkgs\" ]; then \
         if ! need=$(rpm -e --test $pkgs 2>&1); then echo \"BOOT --purge-bootloader: other packages need the bootloader: $need\" >&2; exit 1; fi; \
         dnf remove -y --setopt=protected_packages= $pkgs || exit 1; fi"
    );
    let tidy = "rm -rf /boot/grub /boot/grub2; rmdir /boot/efi /efi 2>/dev/null; \
                if [ -f /etc/fstab ]; then awk '!($3 == \"vfat\" && ($2 == \"/boot/efi\" || $2 == \"/efi\"))' /etc/fstab > /etc/fstab.delonix \
                && cat /etc/fstab.delonix > /etc/fstab && rm -f /etc/fstab.delonix || exit 1; fi";
    CustomizeOp::RunCommand(format!(
        "{}; {tidy}",
        super::vmfile_slim::pm_switch("BOOT", &apt, &dnf)
    ))
}

/// `FROM scratch` + `BOOT firmware`, first half: grub's packages, installed
/// in the TREE as one more cached layer (ADR-0113 P3), so the appliance that
/// writes grub to the disk afterwards ([`bootloader_op`]) needs no network.
/// Until P3 the whole step ran in the appliance, and the appliance's network
/// is passt: the official images' CI needed a passt built from source because
/// the runner's own refuses libguestfs (see `vm-image.yml`'s history).
///
/// 1. install the packages (apt: `grub-pc-bin`, `grub-efi-amd64-bin`; rpm:
///    `grub2-pc`, `grub2-efi-x64-modules`), and on rpm put the kernel in
///    `/boot`, where `grub2-mkconfig` looks for it and where the golden
///    recipe, which runs next, records its version (an rpm `kernel-core`
///    leaves it in `/lib/modules/<v>/vmlinuz`: measured on rocky:9, whose
///    `/etc/delonix-kernel-version` came out empty while the copy was the
///    appliance's);
/// 2. drop the package lists and metadata this step fetched: it runs after
///    the stage's own package-cache cleanup, and the first spike left
///    hundreds of MiB of them in the image;
/// 3. leave `/usr/share/man` and `/usr/share/info` as it found them: absent
///    stays absent. The step runs after the recipe's `REMOVE`, and dpkg
///    recreated the directories the recipe had removed (empty, under
///    `SLIM --docs=off`) — measured on `images/ubuntu` built from scratch.
pub(crate) fn bootloader_packages_op() -> CustomizeOp {
    let apt = "export DEBIAN_FRONTEND=noninteractive; \
               apt-get update -q && apt-get install -y -q --no-install-recommends grub-pc-bin grub-efi-amd64-bin grub2-common \
               || { echo 'BOOT firmware: cannot install grub' >&2; exit 1; }; \
               apt-get clean; rm -rf /var/lib/apt/lists/*";
    let dnf = "dnf -y -q install grub2-pc grub2-pc-modules grub2-efi-x64-modules grub2-tools \
               || { echo 'BOOT firmware: cannot install grub' >&2; exit 1; }; \
               for v in $(ls /lib/modules); do [ -e \"/boot/vmlinuz-$v\" ] || cp \"/lib/modules/$v/vmlinuz\" \"/boot/vmlinuz-$v\"; done; \
               dnf clean all >/dev/null; rm -rf /var/cache/dnf/* /var/cache/libdnf5/*";
    CustomizeOp::RunCommand(format!(
        "gone=; for d in /usr/share/man /usr/share/info; do [ -e \"$d\" ] || gone=\"$gone $d\"; done; \
         {pm}; \
         for d in $gone; do rm -rf -- \"$d\"; done",
        pm = super::vmfile_slim::pm_switch("BOOT firmware", apt, dnf),
    ))
}

/// `FROM scratch` + `BOOT firmware`, second half: grub, for BIOS and UEFI, on
/// a disk the build laid out for it (ADR-0110, "a bootloader in a scratch
/// image"). The official images carry one so they still boot by firmware
/// where they are imported, Proxmox and OpenStack included. The packages are
/// already in the image ([`bootloader_packages_op`]); this runs in the
/// appliance because it needs the disk, and nothing in it needs the network.
///
/// The disk has three partitions (see `vmfile::bootstrap_disk`): a 1 MiB BIOS
/// boot partition for grub's core image, an ESP labelled `esp`, and the root.
/// One command, so a failure at any point fails the step:
///
/// 1. mount the ESP on `/boot/efi`, and put it in `/etc/fstab` by `PARTLABEL`
///    with `nofail`, so a later grub update finds it and a missing ESP never
///    stops a boot;
/// 2. write `/etc/default/grub`: a serial and a VGA console, one second of
///    menu, no os-prober, and on rpm no BLS, so grub's menu does not depend on
///    `kernel-install` having written loader entries;
/// 3. `grub-install` twice: BIOS on the disk, and UEFI `--removable`
///    (`EFI/BOOT/BOOTX64.EFI`, found by any firmware with no NVRAM entry);
/// 4. generate `grub.cfg`, which finds the root by UUID itself.
pub(crate) fn bootloader_op(cmdline: Option<&str>) -> CustomizeOp {
    let extra = cmdline.unwrap_or("");
    let grub_default = format!(
        "printf '%s\\n' 'GRUB_DEFAULT=0' 'GRUB_TIMEOUT=1' 'GRUB_TIMEOUT_STYLE=menu'          'GRUB_DISTRIBUTOR=\"$(. /etc/os-release; echo $NAME)\"'          'GRUB_CMDLINE_LINUX_DEFAULT=\"\"'          'GRUB_CMDLINE_LINUX=\"console=tty0 console=ttyS0,115200n8 {extra}\"'          'GRUB_TERMINAL=\"console serial\"' 'GRUB_SERIAL_COMMAND=\"serial --speed=115200\"'          'GRUB_DISABLE_OS_PROBER=true' 'GRUB_ENABLE_BLSCFG=false' > /etc/default/grub"
    );
    let apt = "grub-install --target=i386-pc \"$disk\" \
               && grub-install --target=x86_64-efi --efi-directory=/boot/efi --removable --no-nvram \
               && grub-mkconfig -o /boot/grub/grub.cfg \
               || { echo 'BOOT firmware: grub-install failed' >&2; exit 1; }";
    let dnf = "grub2-install --target=i386-pc \"$disk\" \
               && grub2-install --target=x86_64-efi --efi-directory=/boot/efi --removable --no-nvram --force \
               && grub2-mkconfig -o /boot/grub2/grub.cfg \
               || { echo 'BOOT firmware: grub2-install failed' >&2; exit 1; }";
    CustomizeOp::RunCommand(format!(
        "esp=$(blkid -t PARTLABEL=esp -o device | head -n1); \
         if [ -z \"$esp\" ]; then echo 'BOOT firmware: the disk has no ESP (PARTLABEL=esp)' >&2; exit 1; fi; \
         disk=\"/dev/$(lsblk -no pkname \"$esp\" | head -n1)\"; \
         if [ ! -b \"$disk\" ]; then echo \"BOOT firmware: cannot find the disk of $esp\" >&2; exit 1; fi; \
         mkdir -p /boot/efi && mount \"$esp\" /boot/efi || exit 1; \
         grep -q '^PARTLABEL=esp ' /etc/fstab || printf '%s\\n' 'PARTLABEL=esp /boot/efi vfat umask=0077,nofail 0 2' >> /etc/fstab; \
         {grub_default}; \
         {pm}; \
         umount /boot/efi",
        pm = super::vmfile_slim::pm_switch("BOOT firmware", apt, dnf),
    ))
}

/// What `KERNEL` becomes inside the guest. One command, so a failure at any
/// point fails the step:
///
/// 1. install the package (apt or dnf, under `SLIM`'s rules);
/// 2. resolve the version it brings from the files it owns — on apt, a
///    metapackage (`linux-image-cloud-amd64`) owns no kernel, so its
///    installed dependency `linux-image-<version>` is followed;
/// 3. with `--purge-others`, remove every other kernel image and module
///    package, then check the chosen kernel is still there;
/// 4. record the version in [`KERNEL_VERSION_PATH`].
pub(crate) fn kernel_op(k: &KernelSpec) -> Option<CustomizeOp> {
    let pkg = match &k.source {
        KernelSource::Package(p) => p,
        // Nothing to install: the kernel stays outside the guest. Only the
        // packaged kernels go, when the recipe says so.
        KernelSource::File(_) => return k.purge_others.then(purge_all_kernels_op),
    };
    let path = KERNEL_VERSION_PATH;
    let apt_purge = if k.purge_others {
        "others=$(dpkg-query -W -f='${binary:Package} ${db:Status-Abbrev}\\n' \
         'linux-image-[0-9]*' 'linux-image-unsigned-[0-9]*' 'linux-modules-[0-9]*' 'linux-modules-extra-[0-9]*' 2>/dev/null \
         | while read -r p s; do [ \"$s\" = ii ] || continue; case \"$p\" in *-\"$v\") ;; *) printf '%s\\n' \"$p\" ;; esac; done); \
         if [ -n \"$others\" ]; then apt-get purge -y $others && apt-get autoremove -y --purge || exit 1; fi; "
    } else {
        ""
    };
    let apt = format!(
        "export DEBIAN_FRONTEND=noninteractive; apt-get update -q && apt-get install -y -q {pkg} || exit 1; \
         case {pkg} in linux-image-[0-9]*) img={pkg} ;; \
         *) img=$(apt-cache depends --installed --recurse --no-recommends --no-suggests --no-conflicts \
              --no-breaks --no-replaces --no-enhances {pkg} 2>/dev/null | grep -o 'linux-image-[0-9][^ <>]*' | sort -uV | tail -1) ;; esac; \
         v=$(dpkg -L \"$img\" 2>/dev/null | sed -n 's#^/boot/vmlinuz-##p' | head -1); \
         if [ -z \"$v\" ]; then echo 'KERNEL: {pkg} installs no /boot/vmlinuz-<version>' >&2; exit 1; fi; \
         {apt_purge}"
    );
    let dnf_purge = if k.purge_others {
        "others=$(rpm -q --qf '%{NAME}-%{VERSION}-%{RELEASE}.%{ARCH}\\n' kernel kernel-core kernel-modules \
         kernel-modules-core kernel-modules-extra 2>/dev/null | while read -r p; do \
         case \"$p\" in *' '*|*'not installed'*) ;; *-\"$v\") ;; *) printf '%s\\n' \"$p\" ;; esac; done); \
         if [ -n \"$others\" ]; then dnf remove -y $others || exit 1; fi; "
    } else {
        ""
    };
    let dnf = format!(
        "dnf install -y {pkg} || exit 1; \
         v=$(rpm -ql {pkg} 2>/dev/null | sed -n 's#^/lib/modules/\\([^/]*\\)/vmlinuz$#\\1#p' | head -1); \
         [ -n \"$v\" ] || v=$(rpm -q --requires {pkg} 2>/dev/null | sed -n 's/^kernel-core-uname-r = //p' | head -1); \
         if [ -z \"$v\" ]; then echo 'KERNEL: cannot tell which kernel {pkg} installs' >&2; exit 1; fi; \
         {dnf_purge}"
    );
    let record = format!(
        "if [ ! -e \"/boot/vmlinuz-$v\" ] && [ ! -e \"/lib/modules/$v/vmlinuz\" ]; then \
         echo \"KERNEL: kernel $v is gone after the purge\" >&2; exit 1; fi; \
         printf '%s\\n' \"$v\" > {path}"
    );
    // `pm_switch` puts each branch between `then … ;` itself: a branch that
    // already ends in `;` would make `; ;`, a shell syntax error — found on
    // the first real build, and now caught by `generated_shell_parses`.
    let trim = |b: &str| b.trim_end().trim_end_matches(';').to_string();
    Some(CustomizeOp::RunCommand(format!(
        "{}; {record}",
        super::vmfile_slim::pm_switch("KERNEL", &trim(&apt), &trim(&dnf))
    )))
}

/// `KERNEL --file= --purge-others`: every packaged kernel image and module
/// package is purged, since the image boots none of them. What the recipe
/// keeps to boot through firmware is its own choice (`REMOVE --packages=grub-…`
/// is separate), and a guest with no kernel package left boots only through
/// the file — which is what the line says.
pub(crate) fn purge_all_kernels_op() -> CustomizeOp {
    let apt = "export DEBIAN_FRONTEND=noninteractive; \
               pkgs=$(dpkg-query -W -f='${binary:Package} ${db:Status-Abbrev}\\n' 'linux-image-*' 'linux-modules-*' 2>/dev/null \
               | while read -r p s; do if [ \"$s\" = ii ]; then printf '%s\\n' \"$p\"; fi; done); \
               if [ -n \"$pkgs\" ]; then apt-get purge -y $pkgs && apt-get autoremove -y --purge || exit 1; fi";
    let dnf = "pkgs=$(rpm -q --qf '%{NAME}-%{VERSION}-%{RELEASE}.%{ARCH}\\n' kernel kernel-core kernel-modules \
               kernel-modules-core kernel-modules-extra 2>/dev/null | while read -r p; do \
               case \"$p\" in *' '*|*'not installed'*) ;; *) printf '%s\\n' \"$p\" ;; esac; done); \
               if [ -n \"$pkgs\" ]; then dnf remove -y $pkgs || exit 1; fi";
    CustomizeOp::RunCommand(super::vmfile_slim::pm_switch("KERNEL", apt, dnf))
}

/// What `INITRD` becomes inside the guest: the image's initrd rebuilt for the
/// image's kernel ([`kver_fn`]) with exactly `modules`, never host-only (the
/// host, inside `virt-customize`, is the appliance). The rule is also written
/// to the generator's configuration, so a later rebuild of the initrd keeps it.
///
/// - initramfs-tools (Debian/Ubuntu): `MODULES=list` + `/etc/initramfs-tools/modules`;
/// - dracut (Fedora/RHEL): `hostonly="no"` and `drivers+=` — dracut's exclusive
///   list, so the generic image's hundreds of drivers do not come along.
pub(crate) fn initrd_op(modules: &[String]) -> CustomizeOp {
    // Both generators take an EXACT list — `MODULES=list` for initramfs-tools,
    // `--drivers` for dracut — so a list that does not name the ROOT
    // filesystem's driver produces an image that builds cleanly, boots, and
    // then stops at «Failed to mount /sysroot» in emergency mode. Measured
    // twice on 2026-12-16 while proving `--purge-bootloader` on Rocky 9: once
    // with no filesystem at all in the list, once with `xfs` because the distro
    // suggested it when the base is `ext4`. The refusal below is not a
    // heuristic: it fires only when the filesystem is neither in the list NOR
    // built into this kernel, which is exactly when the mount cannot work.
    // `fsck` «finishing OK» earlier in the boot proves nothing — `fsck.xfs` is
    // a script that exits 0 without reading anything.
    //
    // On the tree path of a `FROM scratch` stage (ADR-0113) the step runs in a
    // chroot of the build's overlay, so `/` reads `overlay`, and the disk it
    // becomes is ext4 (`mkfs.ext4 -d`, `vmfile_tree::DISK_SH`). No VM disk has
    // an overlay root. Read literally, every recipe whose list names `ext4`
    // and not `overlay` was refused (measured 2026-12-18 with
    // `scripts/appliances/scratch-base.sh`'s own recipe: «the root filesystem
    // is overlay … Add overlay to --modules=»).
    let lines = modules
        .iter()
        .map(|m| format!("'{m}'"))
        .collect::<Vec<_>>()
        .join(" ");
    let spaced = modules.join(" ");
    CustomizeOp::RunCommand(format!(
        "{kver}; v=$(kver); if [ -z \"$v\" ]; then echo 'INITRD: the image has no kernel' >&2; exit 1; fi; \
         rootfs=$(findmnt -no FSTYPE / 2>/dev/null || true); \
         if [ \"$rootfs\" = overlay ]; then rootfs=ext4; fi; \
         if [ -n \"$rootfs\" ] && ! printf '%s\\n' {lines} | grep -qx \"$rootfs\"; then \
           if ! grep -q \"/$rootfs[.]ko\" \"/lib/modules/$v/modules.builtin\" 2>/dev/null; then \
             echo \"INITRD: the root filesystem is $rootfs and --modules= does not name it, and this kernel carries it as a module rather than built in — the image would build and then boot into emergency mode with 'Failed to mount /sysroot'. Add $rootfs to --modules=.\" >&2; exit 1; \
           fi; \
         fi; \
         if command -v update-initramfs >/dev/null 2>&1; then \
           mkdir -p /etc/initramfs-tools/conf.d && printf 'MODULES=list\\n' > /etc/initramfs-tools/conf.d/90-delonix.conf \
           && printf '%s\\n' {lines} > /etc/initramfs-tools/modules \
           && rm -f \"/boot/initrd.img-$v\" && update-initramfs -c -k \"$v\"; \
         elif command -v dracut >/dev/null 2>&1; then \
           mkdir -p /etc/dracut.conf.d && printf 'hostonly=\"no\"\\ndrivers+=\" %s \"\\n' '{spaced}' > /etc/dracut.conf.d/90-delonix.conf \
           && dracut --force --no-hostonly --drivers '{spaced}' \"/boot/initramfs-$v.img\" \"$v\"; \
         else echo 'INITRD: the guest has neither update-initramfs nor dracut' >&2; exit 1; fi",
        kver = kver_fn(),
    ))
}

/// The footprint lines for the kernel: `kernel\t<version>` and
/// `initrd\t<bytes>`, so every build records its kernel (not only those whose
/// base was a local image) and the initrd's size is in the build log.
pub(crate) fn footprint_lines() -> String {
    format!(
        "{kver}; v=$(kver); if [ -n \"$v\" ]; then printf 'kernel\\t%s\\n' \"$v\"; \
         for f in \"/boot/initrd.img-$v\" \"/boot/initramfs-$v.img\"; do \
         if [ -f \"$f\" ]; then printf 'initrd\\t%s\\n' \"$(stat -c %s \"$f\")\"; fi; done; fi",
        kver = kver_fn(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `BOOT firmware` on a scratch disk: grub for BIOS and UEFI on both
    /// families, the ESP mounted and in `fstab` without stopping a boot, and
    /// the recipe's command line after the consoles.
    #[test]
    fn the_bootloader_step_installs_grub_for_bios_and_uefi() {
        let c = match bootloader_op(Some("quiet")) {
            CustomizeOp::RunCommand(c) => c,
            other => panic!("{other:?}"),
        };
        for needle in [
            "blkid -t PARTLABEL=esp -o device",
            "PARTLABEL=esp /boot/efi vfat umask=0077,nofail 0 2",
            "grub-install --target=i386-pc \"$disk\"",
            "grub-install --target=x86_64-efi --efi-directory=/boot/efi --removable --no-nvram",
            "grub-mkconfig -o /boot/grub/grub.cfg",
            "grub2-install --target=i386-pc \"$disk\"",
            "grub2-install --target=x86_64-efi --efi-directory=/boot/efi --removable --no-nvram",
            "grub2-mkconfig -o /boot/grub2/grub.cfg",
            "GRUB_ENABLE_BLSCFG=false",
            "console=tty0 console=ttyS0,115200n8 quiet",
            "umount /boot/efi",
        ] {
            assert!(c.contains(needle), "{needle}: {c}");
        }
        // The appliance half has no network (ADR-0113 P3): no package
        // manager may reach for it (`command -v` only tells the family).
        for net in ["apt-get update", "apt-get install", "dnf -y", "dnf install"] {
            assert!(!c.contains(net), "{net} in the appliance half: {c}");
        }
        let at = |n: &str| c.find(n).unwrap_or_else(|| panic!("{n}: {c}"));
        assert!(at("grub2-mkconfig") < at("umount /boot/efi"));
        valid_shell(&c);
    }

    /// The tree half: the packages, the caches they leave dropped, and the doc
    /// directories left as found.
    #[test]
    fn the_bootloader_packages_go_into_the_tree() {
        let c = match bootloader_packages_op() {
            CustomizeOp::RunCommand(c) => c,
            other => panic!("{other:?}"),
        };
        for needle in [
            // The step before it (the package cache) leaves no apt lists.
            "apt-get update -q && apt-get install -y -q --no-install-recommends grub-pc-bin",
            "grub-efi-amd64-bin grub2-common",
            "dnf -y -q install grub2-pc grub2-pc-modules grub2-efi-x64-modules grub2-tools",
            "rm -rf /var/lib/apt/lists/*",
            "rm -rf /var/cache/dnf/* /var/cache/libdnf5/*",
            "cp \"/lib/modules/$v/vmlinuz\" \"/boot/vmlinuz-$v\"",
        ] {
            assert!(c.contains(needle), "{needle}: {c}");
        }
        assert!(!c.contains("grub-install"), "{c}");
        // Absent doc directories stay absent: noted BEFORE the install, removed
        // AFTER it (and after grub2's too).
        let at = |n: &str| c.find(n).unwrap_or_else(|| panic!("{n}: {c}"));
        assert!(at("|| gone=") < at("apt-get update -q"));
        assert!(at("dnf clean all") < at("for d in $gone; do rm -rf"));
        valid_shell(&c);
    }

    fn valid_shell(c: &str) {
        let out = std::process::Command::new("sh")
            .args(["-n", "-c", c])
            .output()
            .expect("sh");
        assert!(
            out.status.success(),
            "not valid shell ({}):\n{c}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn cmd(op: CustomizeOp) -> String {
        match op {
            CustomizeOp::RunCommand(c) => c,
            other => panic!("unexpected op {other:?}"),
        }
    }

    #[test]
    fn kernel_parses_one_package_or_one_file() {
        assert_eq!(
            parse_kernel("linux-image-cloud-amd64 --purge-others").unwrap(),
            KernelSpec {
                source: KernelSource::Package("linux-image-cloud-amd64".into()),
                purge_others: true
            }
        );
        assert!(!parse_kernel("kernel-core").unwrap().purge_others);
        assert!(parse_kernel("").is_err());
        assert!(
            parse_kernel("--purge-others").is_err(),
            "a flag is not a package"
        );
        assert!(parse_kernel("a b").is_err(), "exactly one package");
        assert!(parse_kernel("k;reboot").is_err());
        assert!(parse_kernel("k --keep").is_err(), "unknown flag");
        let f = parse_kernel("--file=kernels/bzImage --purge-others").unwrap();
        assert_eq!(f.file(), Some("kernels/bzImage"));
        assert!(f.purge_others);
        assert_eq!(
            parse_kernel("--file=./vmlinux").unwrap().file(),
            Some("./vmlinux")
        );
        assert!(parse_kernel("--file=").is_err(), "a path is required");
        let both = parse_kernel("linux-image-cloud-amd64 --file=./bzImage").unwrap_err();
        assert!(both.contains("not both"), "{both}");
        assert!(parse_kernel("--file=a --file=b").is_err());
    }

    /// A minimal bzImage header: `HdrS`, boot protocol 2.15, a 64-bit entry
    /// point, and the version string where `kernel_version` points.
    fn bzimage(version: &str, xlf64: bool) -> Vec<u8> {
        let mut b = vec![0u8; 0x1000];
        b[0x202..0x206].copy_from_slice(b"HdrS");
        b[0x206..0x208].copy_from_slice(&0x020fu16.to_le_bytes());
        b[0x20e..0x210].copy_from_slice(&0x0400u16.to_le_bytes());
        b[0x236..0x238].copy_from_slice(&(xlf64 as u16).to_le_bytes());
        let v = format!("{version} (builder@host) #1 SMP\0");
        b[0x600..0x600 + v.len()].copy_from_slice(v.as_bytes());
        b
    }

    /// A minimal ELF64 x86-64 image with one PT_NOTE program header, holding a
    /// note of `kind` named `name`, and a `Linux version` string.
    fn elf(machine: u16, name: &[u8], kind: u32) -> Vec<u8> {
        let mut b = vec![0u8; 0x400];
        b[..4].copy_from_slice(b"\x7fELF");
        b[4] = 2;
        b[5] = 1;
        b[18..20].copy_from_slice(&machine.to_le_bytes());
        b[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
        b[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
        b[56..58].copy_from_slice(&1u16.to_le_bytes()); // e_phnum
        let ph = 64;
        b[ph..ph + 4].copy_from_slice(&4u32.to_le_bytes()); // PT_NOTE
        b[ph + 8..ph + 16].copy_from_slice(&0x100u64.to_le_bytes()); // p_offset
        b[ph + 32..ph + 40].copy_from_slice(&0x20u64.to_le_bytes()); // p_filesz
        let n = 0x100;
        b[n..n + 4].copy_from_slice(&(name.len() as u32).to_le_bytes());
        b[n + 4..n + 8].copy_from_slice(&4u32.to_le_bytes());
        b[n + 8..n + 12].copy_from_slice(&kind.to_le_bytes());
        b[n + 12..n + 12 + name.len()].copy_from_slice(name);
        let v = b"Linux version 6.12.8-ch (gcc) #1 SMP\0";
        b[0x200..0x200 + v.len()].copy_from_slice(v);
        b
    }

    #[test]
    fn a_file_kernel_is_read_from_its_own_header() {
        assert_eq!(
            inspect_kernel_file(&bzimage("7.2.8+", true)).unwrap(),
            FileKernel {
                format: KernelFormat::BzImage,
                version: "7.2.8+".into()
            }
        );
        let e = inspect_kernel_file(&bzimage("7.2.8+", false)).unwrap_err();
        assert!(e.contains("64-bit"), "{e}");
        assert!(inspect_kernel_file(&bzimage("; rm -rf /", true)).is_err());

        assert_eq!(
            inspect_kernel_file(&elf(62, b"Xen\0", 18)).unwrap(),
            FileKernel {
                format: KernelFormat::ElfPvh,
                version: "6.12.8-ch".into()
            }
        );
        let e = inspect_kernel_file(&elf(62, b"GNU\0", 3)).unwrap_err();
        assert!(e.contains("PVH"), "an ELF without the note is refused: {e}");
        let e = inspect_kernel_file(&elf(183, b"Xen\0", 18)).unwrap_err();
        assert!(e.contains("x86-64"), "aarch64 is refused: {e}");

        for junk in [&b""[..], b"\x1f\x8b\x08\x00gzip", &[0u8; 0x300]] {
            let e = inspect_kernel_file(junk).unwrap_err();
            assert!(e.contains("neither a bzImage nor"), "{e}");
        }
    }

    /// The same check against real kernels, when they are on this machine:
    /// Cloud Hypervisor's published `bzImage-x86_64` and `vmlinux-x86_64`
    /// (`DELONIX_TEST_CH_KERNELS=<dir>`), and the host's own `/boot/vmlinuz-*`
    /// when readable. Skipped, not failed, without them.
    #[test]
    fn real_kernels_are_recognised_when_present() {
        let mut files: Vec<std::path::PathBuf> = std::env::var_os("DELONIX_TEST_CH_KERNELS")
            .map(std::path::PathBuf::from)
            .map(|d| vec![d.join("bzImage-x86_64"), d.join("vmlinux-x86_64")])
            .unwrap_or_default();
        // An arm64 host's own kernel is an Image, which direct boot refuses.
        if let (true, Ok(rd)) = (cfg!(target_arch = "x86_64"), std::fs::read_dir("/boot")) {
            files.extend(
                rd.flatten()
                    .map(|e| e.path())
                    .filter(|p| p.to_string_lossy().contains("vmlinuz-")),
            );
        }
        for f in files {
            let Ok(bytes) = std::fs::read(&f) else {
                continue;
            };
            let k = inspect_kernel_file(&bytes).unwrap_or_else(|e| panic!("{}: {e}", f.display()));
            let name = f.file_name().unwrap().to_string_lossy().into_owned();
            if let Some(v) = name.strip_prefix("vmlinuz-") {
                assert_eq!(k.version, v, "{}", f.display());
            }
        }
    }

    #[test]
    fn a_file_kernel_installs_nothing_and_purges_every_packaged_kernel_when_asked() {
        assert!(kernel_op(&parse_kernel("--file=./bzImage").unwrap()).is_none());
        let c = cmd(kernel_op(&parse_kernel("--file=./bzImage --purge-others").unwrap()).unwrap());
        assert!(!c.contains("apt-get install"), "{c}");
        assert!(c.contains("'linux-image-*' 'linux-modules-*'"), "{c}");
        assert!(c.contains("apt-get purge -y $pkgs"), "{c}");
        assert!(c.contains("dnf remove -y $pkgs"), "{c}");
        assert!(c.contains("neither apt-get nor dnf"), "fail-closed: {c}");
    }

    #[test]
    fn initrd_parses_a_module_list() {
        assert_eq!(
            parse_initrd("--modules=virtio_pci,virtio_blk,ext4").unwrap(),
            vec!["virtio_pci", "virtio_blk", "ext4"]
        );
        assert!(parse_initrd("").is_err());
        assert!(parse_initrd("--modules=").is_err());
        assert!(parse_initrd("virtio_blk").is_err(), "only --modules=");
        assert!(parse_initrd("--modules=a --modules=b").is_err());
        for bad in ["VIRTIO", "a;b", "-x", "a b", "*"] {
            assert!(parse_initrd(&format!("--modules={bad}")).is_err(), "{bad}");
        }
    }

    #[test]
    fn kernel_op_resolves_the_version_from_package_files_never_uname() {
        let c = cmd(
            kernel_op(&parse_kernel("linux-image-cloud-amd64 --purge-others").unwrap()).unwrap(),
        );
        assert!(
            !c.contains("uname -r") && !c.contains("$(uname"),
            "the appliance's kernel is not the guest's: {c}"
        );
        assert!(c.contains("apt-get install -y -q linux-image-cloud-amd64"));
        // A metapackage is followed to the image package it depends on.
        assert!(c.contains("apt-cache depends --installed --recurse"), "{c}");
        assert!(c.contains("dpkg -L \"$img\""), "{c}");
        assert!(c.contains("rpm -ql linux-image-cloud-amd64"), "{c}");
        assert!(c.contains("kernel-core-uname-r = "), "{c}");
        // --purge-others removes the other kernels and checks the chosen one survived.
        assert!(
            c.contains("apt-get purge -y $others && apt-get autoremove -y --purge"),
            "{c}"
        );
        // Kept by an exact `-<version>` suffix, never a substring match.
        assert!(c.contains("*-\"$v\") ;;"), "{c}");
        assert!(!c.contains("grep -vF"), "{c}");
        assert!(c.contains("dnf remove -y $others"), "{c}");
        assert!(c.contains("is gone after the purge"), "{c}");
        assert!(c.ends_with(&format!("> {KERNEL_VERSION_PATH}")), "{c}");
        assert!(c.contains("neither apt-get nor dnf"), "fail-closed: {c}");

        let keep = cmd(kernel_op(&parse_kernel("kernel-core").unwrap()).unwrap());
        assert!(!keep.contains("purge -y $others") && !keep.contains("remove -y $others"));
    }

    /// An `INITRD --modules=` list that does not name the root filesystem's
    /// driver is refused INSIDE the guest, before the initrd is built.
    ///
    /// The refusal is conditional on the driver not being built in, so a kernel
    /// that carries the filesystem needs no mention of it; and it is ordered
    /// before both generators, because an image that cannot mount its root must
    /// not be produced at all.
    #[test]
    fn initrd_refuses_a_list_without_the_root_filesystem_driver() {
        let c = cmd(initrd_op(&["virtio_blk".into(), "ext4".into()]));
        assert!(c.contains("findmnt -no FSTYPE /"), "{c}");
        assert!(c.contains("modules.builtin"), "{c}");
        assert!(c.contains("Failed to mount /sysroot"), "{c}");
        // Before the build, not after it: both generators come later.
        let check = c.find("findmnt -no FSTYPE").expect("the check is there");
        assert!(
            check < c.find("update-initramfs").expect("apt branch"),
            "{c}"
        );
        assert!(check < c.find("dracut").expect("dnf branch"), "{c}");
        // The tree path's overlay is the ext4 the disk will be, read before
        // the membership test.
        let mapped = c
            .find("if [ \"$rootfs\" = overlay ]; then rootfs=ext4; fi")
            .expect("overlay reads as ext4");
        assert!(
            check < mapped && mapped < c.find("grep -qx").unwrap(),
            "{c}"
        );
        // The membership test is against the SAME quoted list the generators
        // get, so the two can never disagree about what was asked for.
        assert!(
            c.contains("printf '%s\\n' 'virtio_blk' 'ext4' | grep -qx"),
            "{c}"
        );
    }

    #[test]
    fn initrd_op_targets_the_image_kernel_and_is_never_host_only() {
        let c = cmd(initrd_op(&[
            "virtio_pci".into(),
            "virtio_blk".into(),
            "ext4".into(),
        ]));
        assert!(!c.contains("uname -r") && !c.contains("$(uname"), "{c}");
        assert!(c.contains("v=$(kver)"), "{c}");
        assert!(c.contains("MODULES=list"), "{c}");
        assert!(
            c.contains(
                "printf '%s\\n' 'virtio_pci' 'virtio_blk' 'ext4' > /etc/initramfs-tools/modules"
            ),
            "{c}"
        );
        assert!(c.contains("update-initramfs -c -k \"$v\""), "{c}");
        assert!(
            c.contains("dracut --force --no-hostonly --drivers 'virtio_pci virtio_blk ext4'"),
            "{c}"
        );
        assert!(c.contains("hostonly=\"no\""), "{c}");
        assert!(c.contains("neither update-initramfs nor dracut"), "{c}");
    }

    /// Every command these directives generate is valid shell. The string
    /// tests above check WHAT a command says; this checks the guest's `sh`
    /// can read it at all — the first real KERNEL build failed on a `; ;` no
    /// string assertion could see.
    #[test]
    fn generated_shell_parses() {
        let mut cmds = vec![
            cmd(
                kernel_op(&parse_kernel("linux-image-cloud-amd64 --purge-others").unwrap())
                    .unwrap(),
            ),
            cmd(kernel_op(&parse_kernel("kernel-core").unwrap()).unwrap()),
            cmd(purge_all_kernels_op()),
            cmd(initrd_op(&["virtio_blk".into(), "ext4".into()])),
            format!("{}; true", footprint_lines()),
            cmd(hold_op()),
            cmd(purge_bootloader_op()),
        ];
        cmds.extend(super::super::vmfile_slim::tests::all_generated_commands());
        for c in cmds {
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
    }

    /// The bootloader set names `os-prober`, and the pattern still refuses
    /// everything else.
    ///
    /// The regression this pins is not hypothetical: without `os-prober` the
    /// rpm guard refused the purge by name on a stock Rocky 9 cloud image
    /// — `grub2-tools-minimal is needed by (installed) os-prober` — so
    /// `BOOT direct --purge-bootloader` could not complete on any rpm guest,
    /// while the dnf branch's only coverage was that the generated shell
    /// parses. A name added to this set has to be bootloader machinery; the
    /// negative half below is what says the set did not simply get wider.
    #[test]
    fn the_bootloader_set_is_grub_shim_and_os_prober_and_nothing_else() {
        // Matched by `grep -E`, the tool the generated command uses inside the
        // guest — not by a Rust regex engine that would only agree by luck.
        let matches = |pkg: &str| -> bool {
            let out = std::process::Command::new("grep")
                .args(["-qE", BOOTLOADER_PKGS])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .spawn()
                .and_then(|mut c| {
                    use std::io::Write;
                    c.stdin
                        .as_mut()
                        .expect("stdin")
                        .write_all(format!("{pkg}\n").as_bytes())?;
                    c.wait()
                })
                .expect("grep");
            out.success()
        };
        for pkg in [
            "grub-efi-amd64-signed",
            "grub-common",
            "grub2-pc",
            "grub2-tools-minimal",
            "shim-x64",
            "shim",
            "os-prober",
        ] {
            assert!(matches(pkg), "{pkg} is bootloader machinery");
        }
        // Neighbours a wider pattern would swallow. `grubby` is the one that
        // matters: it is RHEL's kernel-entry editor, it is NOT grub, and the
        // `(-|$)` boundary is the only thing keeping it out.
        for pkg in [
            "grubby",
            "kernel-core",
            "linux-image-cloud-amd64",
            "dracut",
            "efibootmgr",
            "mokutil",
        ] {
            assert!(!matches(pkg), "{pkg} is not the bootloader");
        }
    }

    /// The footprint's kernel lines must EXIT 0 whatever `/boot` holds: they
    /// end a `{ …; } > footprint.tsv` group, whose status is the build step's.
    /// The first real build failed because a `[ -f ] && …` loop ended on the
    /// initrd name the other generator uses. Run here for real — it only reads
    /// `/boot` and `/lib/modules` — so a host with a kernel exercises the loop,
    /// and one without exercises the empty case.
    #[test]
    fn footprint_lines_exit_zero_on_a_real_system() {
        let out = std::process::Command::new("sh")
            .args(["-c", &footprint_lines()])
            .output()
            .expect("sh");
        assert!(
            out.status.success(),
            "exit {:?}, stderr: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        for l in text.lines() {
            assert!(
                l.starts_with("kernel\t") || l.starts_with("initrd\t"),
                "{l}"
            );
        }
    }

    #[test]
    fn boot_parses_mode_and_cmdline_and_refuses_root() {
        assert_eq!(
            parse_boot("direct").unwrap(),
            BootSpec {
                direct: true,
                ..Default::default()
            }
        );
        assert_eq!(
            parse_boot("direct --cmdline=\"console=ttyS0 quiet\"")
                .unwrap()
                .cmdline
                .as_deref(),
            Some("console=ttyS0 quiet")
        );
        assert_eq!(
            parse_boot("direct --cmdline=console=ttyS0")
                .unwrap()
                .cmdline
                .as_deref(),
            Some("console=ttyS0")
        );
        assert!(!parse_boot("firmware").unwrap().direct);
        assert!(parse_boot("").is_err());
        assert!(parse_boot("uki").is_err(), "not a mode (yet)");
        assert!(
            parse_boot("firmware --cmdline=quiet").is_err(),
            "the bootloader owns it"
        );
        assert!(parse_boot("direct --cmdline=\"root=/dev/vda1\"").is_err());
        assert!(parse_boot("direct --cmdline=\"a\\nb\"").is_err());
        assert!(parse_boot("direct --cmdline=").is_err());
        assert!(parse_boot("direct quiet").is_err(), "only --cmdline=");
    }

    #[test]
    fn purge_bootloader_is_a_direct_boot_flag_in_any_order() {
        let want = BootSpec {
            direct: true,
            cmdline: Some("console=ttyS0 quiet".into()),
            purge_bootloader: true,
        };
        for line in [
            "direct --purge-bootloader --cmdline=\"console=ttyS0 quiet\"",
            "direct --cmdline=\"console=ttyS0 quiet\" --purge-bootloader",
            "direct --cmdline='console=ttyS0 quiet' --purge-bootloader",
            "direct --cmdline=console=ttyS0 quiet --purge-bootloader",
            "direct --purge-bootloader --cmdline=console=ttyS0 quiet",
        ] {
            assert_eq!(parse_boot(line).unwrap(), want, "{line}");
        }
        let bare = parse_boot("direct --purge-bootloader").unwrap();
        assert!(bare.purge_bootloader && bare.cmdline.is_none());
        assert!(!parse_boot("direct").unwrap().purge_bootloader);

        let e = parse_boot("firmware --purge-bootloader").unwrap_err();
        assert!(e.contains("leaves an image nothing can boot"), "{e}");
        assert!(parse_boot("direct --purge-bootloaderx").is_err());
        assert!(parse_boot("direct --cmdline=\"quiet\" --cmdline=\"quiet\"").is_err());
        assert!(parse_boot("direct --cmdline=\"quiet\"x").is_err());
        assert!(parse_boot("direct --cmdline=\"quiet\" extra").is_err());
    }

    /// Only the bootloader goes: what apt or rpm would take besides it is
    /// refused, and the ESP's fstab line leaves with the partition.
    #[test]
    fn purge_bootloader_removes_only_the_bootloader() {
        let c = cmd(purge_bootloader_op());
        assert!(c.contains("apt-get -s purge $pkgs"), "{c}");
        // Derived from the constant, not a second copy of it: the set grew once
        // (`os-prober`, 2026-12-16) and a literal here would have to be
        // remembered every time it does.
        assert!(c.contains(&format!("grep -vE '{BOOTLOADER_PKGS}'")), "{c}");
        assert!(
            c.contains(
                "apt-get purge -y --allow-remove-essential $pkgs && apt-get autoremove -y --purge"
            ),
            "{c}"
        );
        // The check comes before the purge it makes safe.
        assert!(c.find("apt-get -s purge").unwrap() < c.find("--allow-remove-essential").unwrap());
        assert!(c.find("rpm -e --test").unwrap() < c.find("dnf remove -y").unwrap());
        assert!(c.contains("rm -rf /boot/grub /boot/grub2"), "{c}");
        assert!(c.contains("$2 == \"/boot/efi\""), "{c}");
        assert!(!c.contains("linux-image"), "never a kernel: {c}");
    }

    #[test]
    fn the_direct_cmdline_puts_the_disk_root_first() {
        assert_eq!(
            boot_cmdline(
                &RootRef::Uuid("8cef17d9-1ddd-49fb-86ee-3870a67b9b3d".into()),
                None
            ),
            "root=UUID=8cef17d9-1ddd-49fb-86ee-3870a67b9b3d ro console=ttyS0"
        );
        assert_eq!(
            boot_cmdline(
                &RootRef::Uuid("abcd-1234".into()),
                Some("console=ttyS0 quiet")
            ),
            "root=UUID=abcd-1234 ro console=ttyS0 quiet"
        );
        // A kernel with no initrd resolves PARTUUID= itself, never UUID=.
        assert_eq!(
            boot_cmdline(
                &RootRef::PartUuid("17b4d016-4dff-469b-bb05-776ecd0a63d4".into()),
                None
            ),
            "root=PARTUUID=17b4d016-4dff-469b-bb05-776ecd0a63d4 ro console=ttyS0"
        );
        assert!(valid_uuid("8cef17d9-1ddd-49fb-86ee-3870a67b9b3d"));
        assert!(valid_uuid("A5A2-2102"));
        for bad in ["", "abc", "8cef17d9 rm", "../../x", "zzzzzzzz"] {
            assert!(!valid_uuid(bad), "{bad}");
        }
    }

    #[test]
    fn hold_keeps_the_kernel_the_image_boots() {
        let c = cmd(hold_op());
        assert!(c.contains("apt-mark hold $pkgs"), "{c}");
        assert!(c.contains("'linux-image-*' 'linux-modules-*'"), "{c}");
        assert!(c.contains("exclude=kernel*"), "{c}");
    }

    #[test]
    fn kver_prefers_the_recorded_kernel_only_while_it_exists() {
        let f = kver_fn();
        assert!(f.contains(&format!("cat {KERNEL_VERSION_PATH}")), "{f}");
        assert!(
            f.contains("/boot/vmlinuz-$v") && f.contains("/lib/modules/$v/vmlinuz"),
            "{f}"
        );
        assert!(f.contains("sort -uV | tail -1"), "{f}");
    }
}
