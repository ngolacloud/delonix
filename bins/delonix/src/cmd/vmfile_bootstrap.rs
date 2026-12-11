//! `FROM scratch` + `BOOTSTRAP <distro>:<release>` (ADR-0110): a root
//! filesystem built from packages into an empty disk, instead of a cloud image
//! edited down.
//!
//! The work happens inside the distro's own cloud image, used as a throwaway
//! **builder**: the target disk is attached to it, found by a filesystem UUID
//! this build generated, and filled by the distro's bootstrapper (mmdebstrap
//! for Debian and Ubuntu, `dnf --installroot` for Fedora) with the engine's
//! **floor** — the packages and files a
//! VM needs to boot directly and be reached — plus the recipe's `--include`.
//! A floor check ends the step: what the engine relies on is there, or the
//! build fails naming what is missing. Nothing of the builder ships.

use super::vmfile_slim::{self as slim, Slim};
use super::vmimage::CustomizeOp;

/// `BOOTSTRAP <distro>:<release> [--include=<pkg,…>]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Bootstrap {
    pub(crate) release: &'static Release,
    /// Packages added to the floor, in the same transaction.
    pub(crate) include: Vec<String>,
}

/// A release the floor has been booted on. Only these are accepted: a floor
/// that was never booted is a guess, and a guess here is an image that does
/// not come up (ADR-0110, "proven per distro release by a real boot").
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Release {
    /// What the recipe writes, the same reference `FROM` takes.
    pub(crate) reference: &'static str,
    /// `debian/trixie` — what `VmImage.distro` records.
    pub(crate) distro: &'static str,
    /// Which bootstrapper, floor and floor check.
    pub(crate) family: Family,
    /// apt: the archive's suite name. dnf: the `--releasever`.
    suite: &'static str,
    /// apt: `deb` lines for the target's sources (archive, updates,
    /// security). dnf: none — the builder's own repositories are the
    /// release's, so the target is installed with them.
    sources: &'static [&'static str],
}

/// The package family of a release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Family {
    /// Debian, Ubuntu: mmdebstrap.
    Apt,
    /// Fedora, Rocky: `dnf --installroot`, with the release's own floor.
    Dnf(&'static RpmFloor),
}

/// What differs between the rpm releases: the floor's packages, the services
/// it enables, how dnf is told to use the builder's repositories, and who
/// writes `/etc/resolv.conf`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct RpmFloor {
    packages: &'static [&'static str],
    /// The floor check: commands the engine and the rpm steps call.
    commands: &'static [&'static str],
    /// Enabled with `systemctl --root`: the release's presets are applied by
    /// the packages' scriptlets in install order, so they cannot be relied on.
    services: &'static [&'static str],
    /// dnf 5 reads the target's configuration unless told otherwise; dnf 4
    /// already takes the host's configuration, repositories, variables and
    /// keys for an empty install root.
    host_config: &'static str,
    /// `/etc/resolv.conf` is systemd-resolved's stub. Otherwise NetworkManager
    /// writes the file itself.
    resolved_stub: bool,
}

pub(crate) const RELEASES: &[Release] = &[
    Release {
        reference: "debian:trixie",
        distro: "debian/trixie",
        family: Family::Apt,
        suite: "trixie",
        sources: &[
            "deb http://deb.debian.org/debian trixie main",
            "deb http://deb.debian.org/debian trixie-updates main",
            "deb http://security.debian.org/debian-security trixie-security main",
        ],
    },
    Release {
        reference: "ubuntu:24.04",
        distro: "ubuntu/24.04",
        family: Family::Apt,
        suite: "noble",
        sources: &[
            "deb http://archive.ubuntu.com/ubuntu noble main universe",
            "deb http://archive.ubuntu.com/ubuntu noble-updates main universe",
            "deb http://security.ubuntu.com/ubuntu noble-security main universe",
        ],
    },
    Release {
        reference: "debian:bookworm",
        distro: "debian/bookworm",
        family: Family::Apt,
        suite: "bookworm",
        sources: &[
            "deb http://deb.debian.org/debian bookworm main",
            "deb http://deb.debian.org/debian bookworm-updates main",
            "deb http://security.debian.org/debian-security bookworm-security main",
        ],
    },
    Release {
        reference: "ubuntu:26.04",
        distro: "ubuntu/26.04",
        family: Family::Apt,
        suite: "resolute",
        sources: &[
            "deb http://archive.ubuntu.com/ubuntu resolute main universe",
            "deb http://archive.ubuntu.com/ubuntu resolute-updates main universe",
            "deb http://security.ubuntu.com/ubuntu resolute-security main universe",
        ],
    },
    Release {
        reference: "fedora:44-1.7",
        distro: "fedora/44",
        family: Family::Dnf(&FEDORA_FLOOR),
        suite: "44",
        sources: &[],
    },
    Release {
        reference: "rocky:9",
        distro: "rocky/9",
        family: Family::Dnf(&EL_FLOOR),
        suite: "9",
        sources: &[],
    },
    Release {
        reference: "rocky:10",
        distro: "rocky/10",
        family: Family::Dnf(&EL_FLOOR),
        suite: "10",
        sources: &[],
    },
];

/// The floor's packages (Debian and Ubuntu name them alike). Each one is
/// there for a reason the engine depends on — see ADR-0110:
///
/// - `systemd-sysv`, `udev`, `libpam-systemd`: init, devices, ssh sessions
///   registered with logind;
/// - `systemd-resolved`, `netplan.io`: the network cloud-init renders;
/// - `systemd-timesyncd`: the image's only time sync;
/// - `openssh-server`, `sudo`, `cloud-init`: how `vm create` reaches the VM
///   (NoCloud seed: user, key, hostname, network);
/// - `e2fsprogs`, `cloud-guest-utils`: `resize2fs` and `growpart`, so the root
///   grows to the disk — trixie no longer marks `e2fsprogs` required, and the
///   spike's first boot was degraded without it;
/// - `initramfs-tools`, `zstd`: the initrd `KERNEL`/`INITRD` build;
/// - `apparmor`: the confinement `AUTOSTART` already keeps;
/// - `vim-tiny`: an editor;
/// - `lsb-release`: cloud-init's apt module reads the codename from
///   `lsb_release --all` (`util.lsb_release`, cloud-init 26.2 on 24.04) and,
///   without it, writes `Suites: UNAVAILABLE` into the apt sources, so no
///   `apt` worked on a fresh VM of the official `delonix-vm-base` (e2e
///   2026-12-08, finding 9). A cloud image ships it; `SLIM --recommends=off`
///   is why this floor did not.
pub(crate) const FLOOR_PACKAGES: &[&str] = &[
    "systemd-sysv",
    "udev",
    "libpam-systemd",
    "systemd-resolved",
    "netplan.io",
    "systemd-timesyncd",
    "openssh-server",
    "sudo",
    "cloud-init",
    "e2fsprogs",
    "cloud-guest-utils",
    "initramfs-tools",
    "zstd",
    "apparmor",
    "vim-tiny",
    "lsb-release",
];

/// What the floor check requires inside the new root: the commands the engine
/// and cloud-init call. A missing one fails the build by name.
pub(crate) const FLOOR_COMMANDS: &[&str] = &[
    "systemctl",
    "sshd",
    "cloud-init",
    "resize2fs",
    "growpart",
    "update-initramfs",
    "lsb_release",
];

/// The rpm family's floor (Fedora names), confirmed against Fedora 44 by
/// spike S1 (ADR-0110). The same jobs as [`FLOOR_PACKAGES`], with:
///
/// - `systemd-udev`, which also carries `systemd-timesyncd` on Fedora;
/// - `dracut` instead of initramfs-tools, `selinux-policy-targeted` and
///   `policycoreutils` (`setfiles`, which the build's last SELinux relabel
///   needs) instead of apparmor, and `vim-minimal` instead of vim-tiny;
/// - `dnf5` and `fedora-release-cloud`, so `INSTALL` and `KERNEL` reach the
///   image afterwards with the release's own repositories.
pub(crate) const FEDORA_PACKAGES: &[&str] = &[
    "systemd",
    "systemd-udev",
    // systemd only RECOMMENDS the system bus on Fedora, so `SLIM
    // --recommends=off` dropped it: spike S1's first boot had no D-Bus, and
    // hostnamectl, logind and every `systemctl` query failed or hung.
    "dbus-broker",
    "dbus-common",
    "systemd-resolved",
    // The network, as Fedora's cloud image has it. Spike S1 tried the two
    // lighter stacks first, and both left a libvirt VM without an address:
    // - cloud-init's networkd renderer writes `Name=<config id>` beside the
    //   MAC, so the `nic0` + MAC config of delonix's libvirt seed matched no
    //   interface;
    // - with netplan, cloud-init writes the YAML after netplan's generator
    //   has run and does not run `netplan generate` itself, so networkd
    //   started with no configuration, on both backends.
    // NetworkManager matches by MAC and is the renderer cloud-init is tested
    // with on Fedora (about 16 MiB).
    "NetworkManager",
    "openssh-server",
    "sudo",
    "cloud-init",
    "e2fsprogs",
    "cloud-utils-growpart",
    "dracut",
    "zstd",
    "selinux-policy-targeted",
    "policycoreutils",
    "vim-minimal",
    "dnf5",
    "fedora-release-cloud",
];

pub(crate) const FEDORA_FLOOR: RpmFloor = RpmFloor {
    packages: FEDORA_PACKAGES,
    commands: RPM_FLOOR_COMMANDS,
    services: &[
        "NetworkManager.service",
        "systemd-resolved.service",
        "systemd-timesyncd.service",
        "sshd.service",
    ],
    host_config: "--use-host-config",
    resolved_stub: true,
};

/// The Enterprise Linux floor, booted unchanged on Rocky 9 and Rocky 10: the
/// same jobs as [`FEDORA_PACKAGES`], with what EL ships for them:
///
/// - `chrony` for time, because EL has no `systemd-timesyncd`;
/// - no `systemd-resolved`: NetworkManager writes `/etc/resolv.conf`, as on
///   Rocky's cloud image;
/// - `dnf` (dnf 4) and `rocky-release`;
/// - `hostname`: EL's cloud-init (9 and 10) runs the `hostname` command, not
///   only `hostnamectl`. Without it the Rocky 9 spike's first boot failed
///   cloud-init's network stage (`update_hostname`).
pub(crate) const EL_PACKAGES: &[&str] = &[
    "systemd",
    "systemd-udev",
    "dbus-broker",
    "dbus-common",
    "NetworkManager",
    "chrony",
    "openssh-server",
    "sudo",
    "cloud-init",
    "e2fsprogs",
    "cloud-utils-growpart",
    "dracut",
    "zstd",
    "selinux-policy-targeted",
    "policycoreutils",
    "vim-minimal",
    "dnf",
    "rocky-release",
    "hostname",
];

/// [`RPM_FLOOR_COMMANDS`] plus `hostname`, which EL's cloud-init runs.
pub(crate) const EL_COMMANDS: &[&str] = &[
    "systemctl",
    "sshd",
    "cloud-init",
    "resize2fs",
    "growpart",
    "dracut",
    "dnf",
    "setfiles",
    "dbus-broker",
    "NetworkManager",
    "hostname",
];

pub(crate) const EL_FLOOR: RpmFloor = RpmFloor {
    packages: EL_PACKAGES,
    commands: EL_COMMANDS,
    services: &["NetworkManager.service", "chronyd.service", "sshd.service"],
    host_config: "",
    resolved_stub: false,
};

/// The rpm family's floor check: dracut builds the initrd, and dnf is how
/// `INSTALL` and `KERNEL` reach the image afterwards.
pub(crate) const RPM_FLOOR_COMMANDS: &[&str] = &[
    "systemctl",
    "sshd",
    "cloud-init",
    "resize2fs",
    "growpart",
    "dracut",
    "dnf",
    "setfiles",
    "dbus-broker",
    "NetworkManager",
];

/// Where the builder mounts the target while it fills it.
const MOUNT: &str = "/mnt/delonix-target";

/// The release a reference names: the exact reference, or — for a release
/// whose reference pins a build (`fedora:44-1.7`) — the version alone
/// (`fedora:44`) when exactly ONE booted floor carries it. That is how the
/// official tag (`fedora-44`, the major only) and a `vm.yaml` with
/// `release: 44` reach the floor without spelling a build number the version
/// does not determine. Two builds of one version would make the short form
/// ambiguous, and it is refused then rather than resolved to either.
fn find_release(reference: &str) -> Option<&'static Release> {
    if let Some(r) = RELEASES.iter().find(|r| r.reference == reference) {
        return Some(r);
    }
    let prefix = format!("{reference}-");
    let mut pinned = RELEASES.iter().filter(|r| r.reference.starts_with(&prefix));
    match (pinned.next(), pinned.next()) {
        (Some(r), None) => Some(r),
        _ => None,
    }
}

/// `BOOTSTRAP debian:trixie --include=ca-certificates,curl`. The package
/// names are checked by the release's family rules.
pub(crate) fn parse_bootstrap(rest: &str) -> std::result::Result<Bootstrap, String> {
    let mut words = rest.split_whitespace();
    let reference = words
        .next()
        .ok_or_else(|| format!("BOOTSTRAP needs a release — supported: {}", supported()))?;
    let release = find_release(reference).ok_or_else(|| {
        format!(
            "BOOTSTRAP {reference}: no floor has been booted on that release — supported: {}",
            supported()
        )
    })?;
    let mut include = Vec::new();
    for w in words {
        let list = w
            .strip_prefix("--include=")
            .ok_or_else(|| format!("BOOTSTRAP: unknown argument '{w}' — only --include=<pkg,…>"))?;
        for p in list.split(',') {
            let ok = match release.family {
                Family::Apt => valid_package(p),
                Family::Dnf(_) => valid_rpm_package(p),
            };
            if !ok {
                return Err(format!("BOOTSTRAP --include: '{p}' is not a package name"));
            }
            include.push(p.to_string());
        }
    }
    Ok(Bootstrap { release, include })
}

fn supported() -> String {
    RELEASES
        .iter()
        .map(|r| r.reference)
        .collect::<Vec<_>>()
        .join(", ")
}

/// A Debian package name (policy §5.6.1), optionally with `:arch`. Strict:
/// it is written into a shell command.
fn valid_package(p: &str) -> bool {
    let name = p.split_once(':').map_or(p, |(n, _)| n);
    let arch_ok = p
        .split_once(':')
        .is_none_or(|(_, a)| !a.is_empty() && a.chars().all(|c| c.is_ascii_alphanumeric()));
    name.len() >= 2
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "+-.".contains(c))
        && arch_ok
}

/// An rpm package name: letters (either case), digits and `._+-`, starting
/// with a letter or digit. Strict: it is written into a shell command.
fn valid_rpm_package(p: &str) -> bool {
    p.len() >= 2
        && p.starts_with(|c: char| c.is_ascii_alphanumeric())
        && p.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c))
}

/// What runs inside the builder (one `virt-customize --run-command`):
///
/// 1. make sure the builder has its bootstrapper: mmdebstrap is installed
///    (the builder is a throwaway overlay), dnf is already there;
/// 2. find the target by the filesystem UUID this build generated — never by
///    device name, order or shape, which the spike found unstable inside the
///    appliance (ADR-0110, finding 2) — and refuse it unless it is empty;
/// 3. bootstrap the floor plus `--include` under `SLIM`'s rules (dpkg path
///    rules and no Recommends; or dnf's `nodocs`, no weak dependencies and
///    rpm's `%_install_langs`), and on the rpm family enable the floor's
///    services;
/// 4. write the files a cloud image builder would have written: `/etc/fstab`
///    (the root by UUID, grown by systemd), `/etc/hosts`, an empty
///    machine-id, a hostname, and cloud-init's `manage_etc_hosts`;
/// 5. the floor check; then unmount.
pub(crate) fn bootstrap_op(b: &Bootstrap, slim: Option<&Slim>, fs_uuid: &str) -> CustomizeOp {
    let (install, commands) = match b.release.family {
        Family::Apt => (apt_install(b, slim), FLOOR_COMMANDS),
        Family::Dnf(floor) => (dnf_install(b, floor, slim), floor.commands),
    };
    let fstab = format!("UUID={fs_uuid} / ext4 rw,discard,errors=remount-ro,x-systemd.growfs 0 1");
    let hosts = "127.0.0.1\\tlocalhost\\n::1\\t\\tlocalhost ip6-localhost ip6-loopback\\nff02::1\\t\\tip6-allnodes\\nff02::2\\t\\tip6-allrouters\\n";
    let commands = commands.join(" ");
    CustomizeOp::RunCommand(format!(
        "{install_tool} \
         dev=$(blkid -t UUID={fs_uuid} -o device); \
         if [ -z \"$dev\" ] || [ \"$(printf '%s\\n' \"$dev\" | wc -l)\" != 1 ]; then echo 'BOOTSTRAP: the target filesystem {fs_uuid} is not attached exactly once' >&2; exit 1; fi; \
         mkdir -p {MOUNT} && mount \"$dev\" {MOUNT} || exit 1; \
         if [ -n \"$(ls -A {MOUNT} | grep -vx lost+found)\" ]; then echo \"BOOTSTRAP: refusing $dev — the target is not empty\" >&2; umount {MOUNT}; exit 1; fi; \
         {install_root} \
         printf '%s\\n' '{fstab}' > {MOUNT}/etc/fstab; \
         printf '{hosts}' > {MOUNT}/etc/hosts; \
         : > {MOUNT}/etc/machine-id; echo localhost > {MOUNT}/etc/hostname; \
         mkdir -p {MOUNT}/etc/cloud/cloud.cfg.d && printf '%s\\n' 'manage_etc_hosts: true' > {MOUNT}/etc/cloud/cloud.cfg.d/01_delonix.cfg; \
         missing=$(chroot {MOUNT} /usr/bin/env PATH=/usr/sbin:/usr/bin:/sbin:/bin sh -c 'for c in {commands}; do command -v \"$c\" >/dev/null 2>&1 || printf \"%s \" \"$c\"; done'); \
         grep -q '^UUID={fs_uuid} / ' {MOUNT}/etc/fstab || missing=\"$missing /etc/fstab\"; \
         umount {MOUNT} || exit 1; \
         if [ -n \"$missing\" ]; then echo \"BOOTSTRAP: the floor is incomplete — missing: $missing\" >&2; exit 1; fi",
        install_tool = install.0,
        install_root = install.1,
    ))
}

/// apt family: the builder gets mmdebstrap, and mmdebstrap fills the target
/// under `SLIM`'s dpkg rules, with Recommends only when `SLIM` allows them.
///
/// Then two things a cloud image ships and a bootstrap does not:
/// - `systemd-networkd` enabled. Up to Ubuntu 24.04 and Debian trixie,
///   netplan's systemd generator enabled it at boot. Ubuntu 26.04 replaces the
///   generator with `netplan-configure.service`, which does not, and its
///   first boot had a NIC that never came up.
/// - The locale: `LANG=C.UTF-8` in `/etc/default/locale`, and `locale:
///   C.UTF-8` for cloud-init. C.UTF-8 is built into glibc, so nothing has to
///   be generated. Without them, cloud-init's `locale` module failed the
///   first boot of bookworm (its default `en_US.UTF-8` is not generated) and
///   of Ubuntu 26.04 (it tried to install `locales` to set C.UTF-8).
fn apt_install(b: &Bootstrap, slim: Option<&Slim>) -> (String, String) {
    let r = b.release;
    let mut opts: Vec<String> = Vec::new();
    if let Some(s) = slim {
        for rule in slim::dpkg_rules(s) {
            opts.push(format!("--dpkgopt='{rule}'"));
        }
    }
    // mmdebstrap installs no Recommends unless told to; `SLIM --recommends=on`
    // (or no `SLIM`) is the recipe asking for them, as on a cloud image.
    let recommends = slim.and_then(|s| s.recommends).unwrap_or(true);
    if recommends {
        opts.push("--aptopt='APT::Install-Recommends \"true\"'".into());
    }
    let packages: Vec<&str> = FLOOR_PACKAGES
        .iter()
        .copied()
        .chain(b.include.iter().map(String::as_str))
        .collect();
    let sources = r
        .sources
        .iter()
        .map(|l| format!("'{l}'"))
        .collect::<Vec<_>>()
        .join(" ");
    (
        "export DEBIAN_FRONTEND=noninteractive; \
         command -v mmdebstrap >/dev/null 2>&1 || { apt-get update -q && apt-get install -y -q --no-install-recommends mmdebstrap; } \
         || { echo 'BOOTSTRAP: cannot install mmdebstrap in the builder' >&2; exit 1; };"
            .to_string(),
        format!(
            "mmdebstrap --mode=root --variant=apt {opts} --include={pkgs} \
             --customize-hook='rm -rf \"$1\"/var/lib/apt/lists/* \"$1\"/var/cache/apt/*.bin' \
             {suite} {MOUNT} {sources} || {{ echo 'BOOTSTRAP: mmdebstrap failed' >&2; umount {MOUNT}; exit 1; }}; \
             systemctl --root={MOUNT} enable systemd-networkd.service \
             || {{ echo 'BOOTSTRAP: cannot enable systemd-networkd' >&2; umount {MOUNT}; exit 1; }}; \
             printf '%s\\n' 'LANG=C.UTF-8' > {MOUNT}/etc/default/locale; \
             mkdir -p {MOUNT}/etc/cloud/cloud.cfg.d && printf '%s\\n' 'locale: C.UTF-8' > {MOUNT}/etc/cloud/cloud.cfg.d/02_delonix_locale.cfg;",
            opts = opts.join(" "),
            pkgs = packages.join(","),
            suite = r.suite,
        ),
    )
}

/// dnf family: the builder IS the release, so the target is installed with
/// the builder's own repositories and keys ([`RpmFloor::host_config`]). `SLIM`
/// becomes dnf's own switches, and rpm's `%_install_langs` — which rpm reads
/// from the builder's macros, so it is written there for the transaction.
fn dnf_install(b: &Bootstrap, floor: &RpmFloor, slim: Option<&Slim>) -> (String, String) {
    let r = b.release;
    let mut opts: Vec<String> = Vec::new();
    let mut langs = String::new();
    if let Some(s) = slim {
        if s.recommends == Some(false) {
            opts.push("--setopt=install_weak_deps=False".into());
        }
        if s.docs == Some(false) {
            opts.push("--setopt=tsflags=nodocs".into());
        }
        if let Some(codes) = &s.locales {
            langs = format!(
                "mkdir -p /etc/rpm && printf '%%_install_langs %s\\n' '{}' > /etc/rpm/macros.image-language-conf;",
                codes.join(":")
            );
        }
    }
    let packages: Vec<&str> = floor
        .packages
        .iter()
        .copied()
        .chain(b.include.iter().map(String::as_str))
        .collect();
    (
        format!(
            "command -v dnf >/dev/null 2>&1 || {{ echo 'BOOTSTRAP: the builder has no dnf' >&2; exit 1; }}; {langs}"
        ),
        format!(
            "dnf -y -q --installroot={MOUNT} {host}--releasever={rv} {opts} install {pkgs} \
             || {{ echo 'BOOTSTRAP: dnf --installroot failed' >&2; umount {MOUNT}; exit 1; }}; \
             rm -rf {MOUNT}/var/cache/dnf/* {MOUNT}/var/cache/libdnf5/*; \
             systemctl --root={MOUNT} enable {services} \
             || {{ echo 'BOOTSTRAP: cannot enable the floor services' >&2; umount {MOUNT}; exit 1; }}; \
             {resolv}\
             if [ -n '{langs_on}' ]; then mkdir -p {MOUNT}/etc/rpm && cp /etc/rpm/macros.image-language-conf {MOUNT}/etc/rpm/; fi;",
            host = if floor.host_config.is_empty() {
                String::new()
            } else {
                format!("{} ", floor.host_config)
            },
            rv = r.suite,
            services = floor.services.join(" "),
            resolv = if floor.resolved_stub {
                format!("ln -sf ../run/systemd/resolve/stub-resolv.conf {MOUNT}/etc/resolv.conf; ")
            } else {
                String::new()
            },
            opts = opts.join(" "),
            pkgs = packages.join(" "),
            langs_on = if langs.is_empty() { "" } else { "y" },
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(op: CustomizeOp) -> String {
        match op {
            CustomizeOp::RunCommand(c) => c,
            other => panic!("{other:?}"),
        }
    }

    /// `fedora:44` reaches the one booted Fedora 44 build; a prefix that is
    /// not a whole version, or a version with no booted floor, does not.
    #[test]
    fn a_pinned_build_is_reached_by_its_version_alone() {
        let f = parse_bootstrap("fedora:44").unwrap();
        assert_eq!(f.release.reference, "fedora:44-1.7");
        assert_eq!(
            parse_bootstrap("fedora:44-1.7").unwrap().release.reference,
            "fedora:44-1.7"
        );
        for bad in ["fedora:4", "fedora:42", "rocky:1", "debian:trix", "fedora"] {
            assert!(parse_bootstrap(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_bootstrap("rocky:10").unwrap().release.suite, "10");
    }

    #[test]
    fn only_booted_releases_are_accepted() {
        let b = parse_bootstrap("debian:trixie").unwrap();
        assert_eq!(b.release.suite, "trixie");
        assert!(b.include.is_empty());
        let u = parse_bootstrap("ubuntu:24.04 --include=ca-certificates,curl").unwrap();
        assert_eq!(u.release.suite, "noble");
        assert_eq!(u.include, vec!["ca-certificates", "curl"]);

        for (line, why) in [
            ("", "needs a release"),
            ("debian:bullseye", "no floor has been booted"),
            ("fedora:42", "no floor has been booted"),
            ("debian:trixie --with=x", "unknown argument"),
            ("debian:trixie --include=", "not a package name"),
            ("debian:trixie --include=a;reboot", "not a package name"),
            ("debian:trixie --include=Curl", "not a package name"),
        ] {
            let e = parse_bootstrap(line).unwrap_err();
            assert!(e.contains(why), "{line}: {e}");
        }
        assert!(parse_bootstrap("debian:trixie --include=libc6:amd64,g++").is_ok());

        // Fedora: rpm's names, which Debian's rules would refuse.
        let f = parse_bootstrap("fedora:44-1.7 --include=NetworkManager-tui,perl-Foo_Bar").unwrap();
        assert_eq!(f.release.family, Family::Dnf(&FEDORA_FLOOR));
        assert_eq!(f.release.distro, "fedora/44");
        assert!(parse_bootstrap("debian:trixie --include=NetworkManager").is_err());
        for bad in ["a;b", "-rf", "x y", "a$b"] {
            let e = parse_bootstrap(&format!("fedora:44-1.7 --include={bad}"))
                .map(|_| String::new())
                .unwrap_or_else(|e| e);
            assert!(!e.is_empty(), "{bad} accepted");
        }
        let e = parse_bootstrap("fedora:43-1.6").unwrap_err();
        assert!(e.contains("no floor has been booted"), "{e}");
        let r = parse_bootstrap("rocky:9 --include=samba").unwrap();
        assert_eq!(r.release.family, Family::Dnf(&EL_FLOOR));
        assert_eq!(r.release.distro, "rocky/9");
        let r10 = parse_bootstrap("rocky:10").unwrap();
        assert_eq!(r10.release.family, Family::Dnf(&EL_FLOOR));
        assert_eq!(r10.release.distro, "rocky/10");
        for line in ["rocky:8", "rocky:9.6", "rocky:10.3"] {
            let e = parse_bootstrap(line).unwrap_err();
            assert!(e.contains("no floor has been booted"), "{line}: {e}");
        }
    }

    /// Rocky 9 and 10: dnf 4 takes the builder's configuration for an empty
    /// root on its own (it has no `--use-host-config`), chrony keeps the time,
    /// and NetworkManager — not a resolved stub — writes `/etc/resolv.conf`.
    #[test]
    fn the_el_script_uses_dnf4_and_its_own_floor() {
        let b = parse_bootstrap("rocky:9 --include=samba").unwrap();
        let c = cmd(bootstrap_op(&b, None, "u-1"));
        assert!(
            c.contains("dnf -y -q --installroot=/mnt/delonix-target --releasever=9 "),
            "{c}"
        );
        assert!(!c.contains("--use-host-config"), "{c}");
        assert!(
            c.contains(" rocky-release hostname samba "),
            "floor then --include: {c}"
        );
        assert!(
            c.contains("enable NetworkManager.service chronyd.service sshd.service "),
            "{c}"
        );
        assert!(!c.contains("stub-resolv.conf"), "{c}");
        assert!(!c.contains("timesyncd"), "{c}");
        for p in EL_PACKAGES {
            assert!(c.contains(&format!(" {p} ")), "{p}");
        }
        assert!(EL_COMMANDS.starts_with(RPM_FLOOR_COMMANDS));
        for cmd in EL_COMMANDS {
            assert!(c.contains(cmd), "{cmd}");
        }
        assert!(c.contains("for c in systemctl sshd cloud-init resize2fs growpart dracut dnf setfiles dbus-broker NetworkManager hostname; do"), "{c}");
        let ten = cmd(bootstrap_op(
            &parse_bootstrap("rocky:10").unwrap(),
            None,
            "u-1",
        ));
        assert!(
            ten.contains("dnf -y -q --installroot=/mnt/delonix-target --releasever=10 "),
            "{ten}"
        );
        assert_eq!(
            ten.replace("--releasever=10 ", "--releasever=9 "),
            cmd(bootstrap_op(
                &parse_bootstrap("rocky:9").unwrap(),
                None,
                "u-1"
            )),
            "one floor for both"
        );
    }

    /// The rpm family: dnf fills the target with the builder's own
    /// repositories for this release; `SLIM` becomes dnf's switches and rpm's
    /// `%_install_langs`, carried into the image for later `INSTALL`s; the
    /// services Fedora's presets leave off are enabled; the floor check names
    /// what the engine and the rpm steps call.
    #[test]
    fn the_rpm_script_uses_dnf_installroot_and_honours_slim() {
        let b = parse_bootstrap("fedora:44-1.7 --include=samba").unwrap();
        let s = slim::parse_slim("--docs=off --recommends=off --locales=pt,en").unwrap();
        let c = cmd(bootstrap_op(&b, Some(&s), "u-1"));
        assert!(
            c.contains(
                "dnf -y -q --installroot=/mnt/delonix-target --use-host-config --releasever=44"
            ),
            "{c}"
        );
        assert!(c.contains("--setopt=install_weak_deps=False"), "{c}");
        assert!(c.contains("--setopt=tsflags=nodocs"), "{c}");
        assert!(c.contains("%%_install_langs %s"), "{c}");
        assert!(c.contains("'pt:en'"), "{c}");
        assert!(
            c.contains(" fedora-release-cloud samba "),
            "floor then --include: {c}"
        );
        assert!(
            c.contains("systemctl --root=/mnt/delonix-target enable NetworkManager.service"),
            "{c}"
        );
        assert!(c.contains("stub-resolv.conf"), "{c}");
        for cmd in RPM_FLOOR_COMMANDS {
            assert!(c.contains(cmd), "{cmd}");
        }
        assert!(!c.contains("mmdebstrap"), "{c}");
        assert!(c.contains("blkid -t UUID=u-1 -o device"), "{c}");
        assert!(c.contains("the target is not empty"), "{c}");
        // No SLIM: weak dependencies and docs, as on Fedora's cloud image.
        let plain = cmd(bootstrap_op(&b, None, "u"));
        assert!(!plain.contains("install_weak_deps"), "{plain}");
        assert!(!plain.contains("nodocs"), "{plain}");
        assert!(!plain.contains("_install_langs"), "{plain}");
    }

    /// The target is found by this build's UUID and refused unless empty;
    /// `SLIM` becomes the same dpkg rules it writes into a cloud image.
    #[test]
    fn the_script_finds_the_target_by_uuid_and_honours_slim() {
        let b = parse_bootstrap("debian:trixie --include=samba").unwrap();
        let s = slim::parse_slim("--docs=off --recommends=off --locales=pt,en").unwrap();
        let c = cmd(bootstrap_op(
            &b,
            Some(&s),
            "5f0c7a1e-0000-4000-8000-000000000001",
        ));
        assert!(
            c.contains("blkid -t UUID=5f0c7a1e-0000-4000-8000-000000000001 -o device"),
            "{c}"
        );
        assert!(c.contains("the target is not empty"), "{c}");
        for rule in slim::dpkg_rules(&s) {
            assert!(c.contains(&format!("--dpkgopt='{rule}'")), "{rule}: {c}");
        }
        assert!(
            !c.contains("Install-Recommends"),
            "SLIM --recommends=off: {c}"
        );
        assert!(
            c.contains(",lsb-release,samba "),
            "floor then --include: {c}"
        );
        assert!(c.contains("'deb http://security.debian.org/debian-security trixie-security main'"));
        assert!(
            c.contains("UUID=5f0c7a1e-0000-4000-8000-000000000001 / ext4"),
            "{c}"
        );
        assert!(c.contains("manage_etc_hosts: true"), "{c}");
        assert!(
            c.contains("systemctl --root=/mnt/delonix-target enable systemd-networkd.service"),
            "{c}"
        );
        assert!(
            c.contains("'LANG=C.UTF-8' > /mnt/delonix-target/etc/default/locale"),
            "{c}"
        );
        assert!(c.contains("'locale: C.UTF-8'"), "{c}");
        for cmd in FLOOR_COMMANDS {
            assert!(c.contains(cmd), "{cmd}");
        }
        // No SLIM: what a cloud image would have installed, Recommends included.
        let plain = cmd(bootstrap_op(&b, None, "u"));
        assert!(plain.contains("APT::Install-Recommends"), "{plain}");
        assert!(!plain.contains("--dpkgopt"), "{plain}");
    }

    /// Finding 9: the apt floor carries `lsb-release`, and the floor check
    /// asks for `lsb_release` by name, so a floor without it fails the build
    /// instead of shipping an image whose apt sources say `UNAVAILABLE`.
    #[test]
    fn the_apt_floor_has_what_cloud_init_reads_the_codename_with() {
        assert!(FLOOR_PACKAGES.contains(&"lsb-release"));
        assert!(FLOOR_COMMANDS.contains(&"lsb_release"));
        let c = cmd(bootstrap_op(
            &parse_bootstrap("ubuntu:24.04").unwrap(),
            None,
            "u",
        ));
        assert!(c.contains("lsb-release"), "{c}");
    }

    #[test]
    fn the_script_is_valid_shell() {
        let s = slim::parse_slim("--docs=off --recommends=off --locales=pt,en").unwrap();
        for b in [
            parse_bootstrap("debian:trixie").unwrap(),
            parse_bootstrap("ubuntu:24.04 --include=curl").unwrap(),
            parse_bootstrap("fedora:44-1.7 --include=samba").unwrap(),
            parse_bootstrap("rocky:9 --include=samba").unwrap(),
            parse_bootstrap("rocky:10").unwrap(),
        ] {
            for slim in [None, Some(&s)] {
                let c = cmd(bootstrap_op(
                    &b,
                    slim,
                    "5f0c7a1e-0000-4000-8000-000000000001",
                ));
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
    }
}
