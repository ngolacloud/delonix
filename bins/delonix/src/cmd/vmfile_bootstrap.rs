//! `FROM scratch` + `BOOTSTRAP <distro>:<release>` (ADR-0110): a root
//! filesystem built from packages into an empty disk, instead of a cloud image
//! edited down.
//!
//! The work happens inside the distro's own cloud image, used as a throwaway
//! **builder**: the target disk is attached to it, found by a filesystem UUID
//! this build generated, and filled by the distro's bootstrapper (mmdebstrap
//! for Debian and Ubuntu) with the engine's **floor** — the packages and files a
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
    /// The archive's suite name, for the bootstrapper.
    suite: &'static str,
    /// `deb` lines for the target's sources (archive, updates, security).
    sources: &'static [&'static str],
}

pub(crate) const RELEASES: &[Release] = &[
    Release {
        reference: "debian:trixie",
        distro: "debian/trixie",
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
        suite: "noble",
        sources: &[
            "deb http://archive.ubuntu.com/ubuntu noble main universe",
            "deb http://archive.ubuntu.com/ubuntu noble-updates main universe",
            "deb http://security.ubuntu.com/ubuntu noble-security main universe",
        ],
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
/// - `vim-tiny`: an editor.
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
];

/// Where the builder mounts the target while it fills it.
const MOUNT: &str = "/mnt/delonix-target";

/// `BOOTSTRAP debian:trixie --include=ca-certificates,curl`.
pub(crate) fn parse_bootstrap(rest: &str) -> std::result::Result<Bootstrap, String> {
    let mut words = rest.split_whitespace();
    let reference = words
        .next()
        .ok_or_else(|| format!("BOOTSTRAP needs a release — supported: {}", supported()))?;
    let release = RELEASES
        .iter()
        .find(|r| r.reference == reference)
        .ok_or_else(|| {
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
            if !valid_package(p) {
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

/// What runs inside the builder (one `virt-customize --run-command`):
///
/// 1. install mmdebstrap there (the builder is a throwaway overlay);
/// 2. find the target by the filesystem UUID this build generated — never by
///    device name, order or shape, which the spike found unstable inside the
///    appliance (ADR-0110, finding 2) — and refuse it unless it is empty;
/// 3. bootstrap the floor plus `--include` under `SLIM`'s dpkg rules and with
///    no Recommends when `SLIM` says so;
/// 4. write the files a cloud image builder would have written: `/etc/fstab`
///    (the root by UUID, grown by systemd), `/etc/hosts`, an empty
///    machine-id, a hostname, and cloud-init's `manage_etc_hosts`;
/// 5. the floor check; then unmount.
pub(crate) fn bootstrap_op(b: &Bootstrap, slim: Option<&Slim>, fs_uuid: &str) -> CustomizeOp {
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
    let fstab = format!("UUID={fs_uuid} / ext4 rw,discard,errors=remount-ro,x-systemd.growfs 0 1");
    let hosts = "127.0.0.1\\tlocalhost\\n::1\\t\\tlocalhost ip6-localhost ip6-loopback\\nff02::1\\t\\tip6-allnodes\\nff02::2\\t\\tip6-allrouters\\n";
    let commands = FLOOR_COMMANDS.join(" ");
    CustomizeOp::RunCommand(format!(
        "export DEBIAN_FRONTEND=noninteractive; \
         command -v mmdebstrap >/dev/null 2>&1 || {{ apt-get update -q && apt-get install -y -q --no-install-recommends mmdebstrap; }} \
         || {{ echo 'BOOTSTRAP: cannot install mmdebstrap in the builder' >&2; exit 1; }}; \
         dev=$(blkid -t UUID={fs_uuid} -o device); \
         if [ -z \"$dev\" ] || [ \"$(printf '%s\\n' \"$dev\" | wc -l)\" != 1 ]; then echo 'BOOTSTRAP: the target filesystem {fs_uuid} is not attached exactly once' >&2; exit 1; fi; \
         mkdir -p {MOUNT} && mount \"$dev\" {MOUNT} || exit 1; \
         if [ -n \"$(ls -A {MOUNT} | grep -vx lost+found)\" ]; then echo \"BOOTSTRAP: refusing $dev — the target is not empty\" >&2; umount {MOUNT}; exit 1; fi; \
         mmdebstrap --mode=root --variant=apt {opts} --include={pkgs} \
         --customize-hook='rm -rf \"$1\"/var/lib/apt/lists/* \"$1\"/var/cache/apt/*.bin' \
         {suite} {MOUNT} {sources} || {{ echo 'BOOTSTRAP: mmdebstrap failed' >&2; umount {MOUNT}; exit 1; }}; \
         printf '%s\\n' '{fstab}' > {MOUNT}/etc/fstab; \
         printf '{hosts}' > {MOUNT}/etc/hosts; \
         : > {MOUNT}/etc/machine-id; echo localhost > {MOUNT}/etc/hostname; \
         mkdir -p {MOUNT}/etc/cloud/cloud.cfg.d && printf '%s\\n' 'manage_etc_hosts: true' > {MOUNT}/etc/cloud/cloud.cfg.d/01_delonix.cfg; \
         missing=$(chroot {MOUNT} /usr/bin/env PATH=/usr/sbin:/usr/bin:/sbin:/bin sh -c 'for c in {commands}; do command -v \"$c\" >/dev/null 2>&1 || printf \"%s \" \"$c\"; done'); \
         grep -q '^UUID={fs_uuid} / ' {MOUNT}/etc/fstab || missing=\"$missing /etc/fstab\"; \
         umount {MOUNT} || exit 1; \
         if [ -n \"$missing\" ]; then echo \"BOOTSTRAP: the floor is incomplete — missing: $missing\" >&2; exit 1; fi",
        opts = opts.join(" "),
        pkgs = packages.join(","),
        suite = r.suite,
    ))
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
            ("debian:bookworm", "no floor has been booted"),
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
        assert!(c.contains(",vim-tiny,samba "), "floor then --include: {c}");
        assert!(c.contains("'deb http://security.debian.org/debian-security trixie-security main'"));
        assert!(
            c.contains("UUID=5f0c7a1e-0000-4000-8000-000000000001 / ext4"),
            "{c}"
        );
        assert!(c.contains("manage_etc_hosts: true"), "{c}");
        for cmd in FLOOR_COMMANDS {
            assert!(c.contains(cmd), "{cmd}");
        }
        // No SLIM: what a cloud image would have installed, Recommends included.
        let plain = cmd(bootstrap_op(&b, None, "u"));
        assert!(plain.contains("APT::Install-Recommends"), "{plain}");
        assert!(!plain.contains("--dpkgopt"), "{plain}");
    }

    #[test]
    fn the_script_is_valid_shell() {
        let s = slim::parse_slim("--docs=off --recommends=off --locales=pt,en").unwrap();
        for b in [
            parse_bootstrap("debian:trixie").unwrap(),
            parse_bootstrap("ubuntu:24.04 --include=curl").unwrap(),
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
