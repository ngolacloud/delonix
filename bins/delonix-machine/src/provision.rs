//! Building a machine: the base image, the disk, the seed and the key.
//!
//! Everything here runs once, at `init`. It shells out to tools macOS itself
//! ships (`curl`, `shasum`, `hdiutil`, `ssh-keygen`) rather than taking a
//! dependency for each job — the same posture the Linux side takes with `ip`,
//! `nft` and `qemu-img`.

use std::path::{Path, PathBuf};
use std::process::Command;

use delonix_model::Error;

use crate::guest::spawn_error;
use crate::machine::{Config, Paths};

type Result<T> = std::result::Result<T, Error>;

/// The pinned base image.
///
/// A **dated** snapshot, not `latest`, and its digest is embedded HERE rather
/// than fetched alongside the download. That distinction is the whole point: a
/// checksum that arrives with the bytes proves transfer, while one that arrives
/// with the source code proves origin. It is the same reason the release
/// verification takes its signing key from the repository and not from the
/// release it is checking.
///
/// `genericcloud` is deliberate: a virtio-only kernel with cloud-init kept, and
/// Debian publishes it as **raw**, which is the only disk format
/// Virtualization.framework attaches — so no `qemu-img` conversion is needed on
/// a host that does not ship one.
///
/// **Debian 13, not 12, and the reason is a hard engine requirement.** The
/// engine mounts a container's overlay through the new mount API with
/// overlayfs's incremental `lowerdir+` (ADR-0037), which landed in **Linux
/// 6.5**. Debian 12 ships 6.1, and a container there fails with
/// `overlayfs: unrecognized mount option "lowerdir+=…"` surfacing as
/// `failed to prepare the rootfs: EINVAL` — measured on a Debian 12 arm64
/// guest before this was pinned to 13 (kernel 6.12).
pub const IMAGE_NAME: &str = "debian-13-genericcloud-arm64-20261123-2671.raw";
/// Its size on disk, known before it is downloaded: a guest disk smaller than this
/// cannot hold it.
pub const IMAGE_BYTES: u64 = 3 << 30;
pub const IMAGE_URL: &str = "https://cloud.debian.org/images/cloud/trixie/20261123-2671/debian-13-genericcloud-arm64-20261123-2671.raw";
pub const IMAGE_SHA512: &str = "27983b34f06534021024990ff1b13af9d1d1c98426b0428513360e83b55183da4b4f8e6ded868eff394ef440171932b789a1f01925c60b05bd6fc45488c94c70";

/// Install Debian's 16 KiB kernel and make it the next one to boot.
///
/// By name and not by order: GRUB's default is the highest version, which says
/// nothing about page size.
pub const KERNEL_16K_INSTALL: &str = r#"
set -e -o pipefail
export DEBIAN_FRONTEND=noninteractive
apt-get install -y -q linux-image-arm64-16k 2>&1 | tail -n 4
v=$(ls /boot/vmlinuz-*-16k | sort -V | tail -n 1); v=${v#/boot/vmlinuz-}
u=$(findmnt -no UUID /)
echo "GRUB_DEFAULT='gnulinux-advanced-$u>gnulinux-$v-advanced-$u'" > /etc/default/grub.d/98-delonix-kernel.cfg
update-grub 2>&1 | tail -n 2
grep -q "gnulinux-$v-advanced-$u" /boot/grub/grub.cfg
sync
"#;

/// Once running on the 16 KiB kernel, remove every other one.
///
/// The name written above holds a version, so it stops matching at the first
/// kernel update, and GRUB would then be free to pick a 4 KiB kernel again. With
/// only 16 KiB kernels installed, any choice is right and no name is needed.
pub const KERNEL_4K_REMOVE: &str = r#"
set -e -o pipefail
case $(uname -r) in *-16k) ;; *) echo "still running $(uname -r)"; exit 1;; esac
export DEBIAN_FRONTEND=noninteractive
old=$(dpkg-query -W -f '${db:Status-Abbrev} ${Package}\n' 'linux-image-*' | awk '/^ii/ && $2 !~ /-16k$/ {print $2}')
[ -z "$old" ] || apt-get purge -y -q $old 2>&1 | tail -n 4
rm -f /etc/default/grub.d/98-delonix-kernel.cfg
update-grub 2>&1 | tail -n 2
if ls /boot/vmlinuz-* | grep -v -e '-16k$'; then echo 'a 4 KiB kernel is still there'; exit 1; fi
sync
"#;

/// Where base images are cached, shared by every machine on this host so a
/// second `init` costs no download.
pub fn image_cache(root: &Path) -> PathBuf {
    root.join("machine-images")
}

/// Fetch the base image if it is not cached, and verify it either way.
///
/// Fails **closed**: a digest mismatch removes the file and refuses, so a
/// corrupt or substituted image can never become a guest. Verification runs on
/// the cached copy too — a cache is state on disk like any other, and trusting
/// it because it is local is how a bad download survives the check that was
/// supposed to catch it.
pub fn ensure_base_image(root: &Path, progress: bool) -> Result<PathBuf> {
    let dir = image_cache(root);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(IMAGE_NAME);

    if !path.exists() {
        if progress {
            eprintln!("fetching the base image ({IMAGE_NAME})");
        }
        let tmp = path.with_extension("raw.part");
        let status = Command::new("curl")
            .args(["-fL", "--retry", "3", "-C", "-", "-o"])
            .arg(&tmp)
            .arg(IMAGE_URL)
            .status()
            .map_err(|e| spawn_error("curl", e))?;
        if !status.success() {
            let _ = std::fs::remove_file(&tmp);
            return Err(Error::Unavailable(format!(
                "could not download the base image from {IMAGE_URL}"
            )));
        }
        std::fs::rename(&tmp, &path)?;
    }

    let got = sha512(&path)?;
    if !got.eq_ignore_ascii_case(IMAGE_SHA512) {
        // Remove it: leaving it means the next run "finds a cached image" and
        // fails the same way forever, with no hint that the file is the problem.
        let _ = std::fs::remove_file(&path);
        return Err(Error::Invalid(format!(
            "the base image failed verification and was discarded\n  \
             expected {IMAGE_SHA512}\n  got      {got}"
        )));
    }
    Ok(path)
}

/// SHA-512 of a file, via the `shasum` macOS ships.
fn sha512(path: &Path) -> Result<String> {
    let out = Command::new("shasum")
        .args(["-a", "512"])
        .arg(path)
        .output()
        .map_err(|e| spawn_error("shasum", e))?;
    if !out.status.success() {
        return Err(Error::Unavailable(format!(
            "shasum failed on {}",
            path.display()
        )));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.split_whitespace()
        .next()
        .map(|s| s.to_string())
        .ok_or_else(|| Error::Unavailable("shasum printed nothing".into()))
}

/// Refuses a guest disk that cannot hold the base image.
pub fn check_disk(disk_bytes: u64, image_bytes: u64) -> Result<()> {
    if disk_bytes < image_bytes {
        return Err(Error::Invalid(format!(
            "a {} disk is smaller than the base image ({}); ask for more",
            human(disk_bytes),
            human(image_bytes)
        )));
    }
    Ok(())
}

/// Copy the base image into the machine's own disk and grow it.
///
/// The copy is what keeps the cached base pristine, so a second machine starts
/// from the verified bytes rather than from the first machine's writes. On APFS
/// this costs almost nothing: the filesystem clones the blocks and only
/// divergence is written.
///
/// Growing the file only enlarges the block device; the partition and
/// filesystem are grown by cloud-init's own `growpart`/`resize2fs` on first
/// boot, which is why the image has to be one that keeps cloud-init.
pub fn create_disk(base: &Path, paths: &Paths, disk_bytes: u64) -> Result<()> {
    let disk = paths.disk();
    check_disk(disk_bytes, std::fs::metadata(base)?.len())?;
    std::fs::copy(base, &disk)?;
    {
        let f = std::fs::OpenOptions::new().write(true).open(&disk)?;
        f.set_len(disk_bytes)?;
    }
    flush_to_device(&disk)
}

/// Push a file the virtual machine will read as a BLOCK DEVICE out of the
/// host's page cache.
///
/// This is not hygiene; it is the difference between a guest that boots and
/// one that does not. Dropping a `File` closes the descriptor and does NOT
/// flush, `std::fs::copy` (which is `fcopyfile` on macOS, a real data copy
/// and not an APFS clone) leaves its bytes in the page cache, and
/// Virtualization.framework, left to pick its own caching mode, read the image
/// past that cache. So the firmware could be handed a device whose contents had
/// not reached it yet, find no bootloader, and fall into its boot manager.
///
/// The provider now attaches the disk with the cached mode. The flush stays:
/// it was not re-measured without it, and it costs one `fsync` per `init`.
///
/// Measured on this host on 2026-11-30, on three fresh guests. `init` boots
/// straight after creating the disk: the guest sat for the whole 300s
/// timeout with **0.19s of CPU in six minutes**, 296 bytes of firmware
/// terminal probes (8 cycles) and ZERO writes to its own disk. The same code
/// with `--no-start`, a `sync` and 30s of settling, then `start`: a DHCP
/// lease in **20 seconds** and the 128-byte console of a healthy boot. Only
/// the flush differed — same disk, same fresh variable store, same seed.
///
/// `sync_all` is `fsync`, which is what makes the bytes visible to a reader
/// that bypasses the cache. `F_FULLFSYNC` would additionally flush the
/// DRIVE's own write cache, which buys protection against power loss and
/// nothing for this, so its cost is not paid here.
fn flush_to_device(path: &Path) -> Result<()> {
    let f = std::fs::OpenOptions::new().write(true).open(path)?;
    f.sync_all()?;
    Ok(())
}

/// A locally-administered MAC, stable for the life of the machine.
///
/// The second nibble is forced to `2` so the address is locally administered
/// and unicast — a universally-administered or multicast address would be
/// rejected by the framework, and the failure would arrive at boot rather than
/// here.
pub fn random_mac() -> Result<String> {
    let mut b = [0u8; 6];
    // `/dev/urandom` rather than a crate: six bytes do not justify a dependency.
    // Read fully, and fail if it is short — a partial read would silently make
    // the tail of the address constant across machines.
    use std::io::Read;
    std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    b[0] = (b[0] & 0xfe) | 0x02;
    Ok(format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5]
    ))
}

/// Generate the machine's own ssh key.
///
/// Per machine, never the operator's: a guest is disposable, and giving it the
/// operator's identity would let a compromised guest act as them.
pub fn create_key(paths: &Paths) -> Result<String> {
    let key = paths.key();
    if !key.exists() {
        let status = Command::new("ssh-keygen")
            .args([
                "-q",
                "-t",
                "ed25519",
                "-N",
                "",
                "-C",
                "delonix-machine",
                "-f",
            ])
            .arg(&key)
            .status()
            .map_err(|e| spawn_error("ssh-keygen", e))?;
        if !status.success() {
            return Err(Error::Unavailable("ssh-keygen failed".into()));
        }
    }
    Ok(std::fs::read_to_string(key.with_extension("pub"))?
        .trim()
        .to_string())
}

/// The cloud-init user-data for a fresh guest.
///
/// Pure, so what the guest is told can be asserted without building an ISO.
/// The packages are exactly the rootless prerequisites the engine's own
/// installer requires — installing them here means the guest is ready for a
/// rootless engine on first boot instead of after a manual step.
pub fn user_data(cfg: &Config, pubkey: &str) -> String {
    format!(
        "#cloud-config
hostname: {name}
preserve_hostname: false
users:
  - name: {user}
    shell: /bin/bash
    sudo: 'ALL=(ALL) NOPASSWD:ALL'
    groups: [sudo]
    lock_passwd: true
    ssh_authorized_keys:
      - {pubkey}
ssh_pwauth: false
disable_root: true
growpart:
  mode: auto
  devices: ['/']
resize_rootfs: true
package_update: true
packages:
  - ca-certificates
  - conntrack
  - curl
  - iproute2
  - nftables
  - slirp4netns
  - uidmap
write_files:
  - path: /etc/default/grub.d/99-delonix-hvc0.cfg
    content: |
      # Virtualization.framework exposes its serial port as a virtio console,
      # which Linux names hvc0. Measured on a stock Debian 12 arm64 guest: its
      # cmdline carries no `console=` at all, so the kernel logs only to tty0 —
      # which nothing on the host can read, leaving the console log empty
      # exactly when a guest that never answers has to be explained.
      GRUB_CMDLINE_LINUX_DEFAULT=\"${{GRUB_CMDLINE_LINUX_DEFAULT}} console=tty0 console=hvc0\"
  - path: /etc/sysctl.d/99-delonix-bridge.conf
    content: |
      net.bridge.bridge-nf-call-iptables = 1
      net.bridge.bridge-nf-call-ip6tables = 1
  - path: /etc/sysctl.d/99-delonix-inotify.conf
    content: |
      fs.inotify.max_user_instances = 8192
      fs.inotify.max_user_watches = 1048576
  - path: /etc/ssh/sshd_config.d/10-delonix-sessions.conf
    content: |
      # Every engine command from the host is one session of a shared connection.
      MaxSessions 200
  - path: /etc/modules-load.d/delonix.conf
    content: |
      br_netfilter
runcmd:
  # Takes effect from the SECOND boot: this runs after the kernel it is
  # configuring has already started. The first boot still shows the guest's own
  # login prompt — Debian 13 puts a getty on the virtio console itself — but not
  # the kernel log. Measured: 128 bytes on boot one, 27 kB with 76 kernel and
  # systemd lines on boot two. Stated in docs/macos.md too.
  - [ sh, -c, 'command -v update-grub >/dev/null 2>&1 && update-grub || true' ]
",
        name = cfg.name,
        user = cfg.guest_user,
        pubkey = pubkey,
    )
}

/// The cloud-init meta-data. The instance id includes the machine name so two
/// machines never look like the same instance to cloud-init.
pub fn meta_data(cfg: &Config) -> String {
    format!(
        "instance-id: delonix-{name}\nlocal-hostname: {name}\n",
        name = cfg.name
    )
}

/// Build the NoCloud seed as an ISO.
///
/// The volume name MUST be `cidata` — that label is how cloud-init's NoCloud
/// datasource finds the seed at all. `hdiutil` ships with macOS, so no image
/// tool has to be installed.
pub fn create_seed(paths: &Paths, cfg: &Config, pubkey: &str) -> Result<()> {
    let stage = paths.dir.join("seed.d");
    let _ = std::fs::remove_dir_all(&stage);
    std::fs::create_dir_all(&stage)?;
    std::fs::write(stage.join("user-data"), user_data(cfg, pubkey))?;
    std::fs::write(stage.join("meta-data"), meta_data(cfg))?;

    let seed = paths.seed();
    let _ = std::fs::remove_file(&seed);
    let status = Command::new("hdiutil")
        .args([
            "makehybrid",
            "-iso",
            "-joliet",
            "-default-volume-name",
            "cidata",
            "-o",
        ])
        .arg(&seed)
        .arg(&stage)
        .status()
        .map_err(|e| spawn_error("hdiutil", e))?;
    if !status.success() {
        return Err(Error::Unavailable(
            "hdiutil could not build the cloud-init seed".into(),
        ));
    }
    std::fs::remove_dir_all(&stage)?;
    // The same rule as the disk, for the same reason: the guest reads this
    // ISO as a block device, and `hdiutil` exiting does not mean its bytes
    // have left the page cache. A seed read as garbage is worse than a disk
    // read as garbage, because the machine BOOTS and then quietly has no
    // user, no key and no hostname.
    flush_to_device(&seed)
}

/// Human-readable bytes, for messages only.
pub fn human(b: u64) -> String {
    const U: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i + 1 < U.len() {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        Config {
            name: "default".into(),
            cpus: 2,
            memory_bytes: 4 << 30,
            disk_bytes: 40 << 30,
            mac: "52:54:00:12:34:56".into(),
            guest_user: "delonix".into(),
            image: IMAGE_NAME.into(),
            seeded: false,
            engine: String::new(),
            mounts: Vec::new(),
            amd64: Default::default(),
            docker_api: false,
        }
    }

    #[test]
    fn the_pinned_image_carries_a_kernel_the_engine_can_actually_use() {
        // The pin is Debian 13 BECAUSE 12's 6.1 cannot mount the overlay. If
        // the pin ever goes back to a bookworm image this fails, instead of a
        // container failing with EINVAL on someone's laptop.
        assert!(IMAGE_NAME.starts_with("debian-13-"), "{IMAGE_NAME}");
        assert!(IMAGE_URL.contains("/trixie/"), "{IMAGE_URL}");
    }

    #[test]
    fn the_pinned_image_is_a_dated_snapshot_and_not_latest() {
        // `latest` moves, so a digest embedded in the source could only ever
        // match by luck. The URL has to name the snapshot the digest belongs to.
        assert!(!IMAGE_URL.contains("/latest/"), "{IMAGE_URL}");
        assert!(
            IMAGE_URL.ends_with(IMAGE_NAME),
            "the URL must fetch the pinned name"
        );
        assert_eq!(IMAGE_SHA512.len(), 128, "a SHA-512 is 128 hex digits");
        assert!(IMAGE_SHA512.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn the_kernel_scripts_are_valid_bash() {
        // They only ever run in a guest, where a typo costs a whole boot to see.
        for script in [KERNEL_16K_INSTALL, KERNEL_4K_REMOVE] {
            let ok = Command::new("bash").args(["-n", "-c", script]).status();
            assert!(ok.expect("bash").success(), "{script}");
        }
    }

    #[test]
    fn a_locally_administered_unicast_mac_is_generated() {
        for _ in 0..16 {
            let m = random_mac().expect("/dev/urandom");
            let first = u8::from_str_radix(&m[0..2], 16).unwrap();
            // Locally administered (bit 1 set) and unicast (bit 0 clear): the
            // framework rejects anything else, at boot rather than here.
            assert_eq!(first & 0x02, 0x02, "{m} must be locally administered");
            assert_eq!(first & 0x01, 0x00, "{m} must be unicast");
            assert_eq!(m.len(), 17, "{m}");
        }
    }

    #[test]
    fn the_seed_carries_the_key_and_no_password_login() {
        let d = user_data(&cfg(), "ssh-ed25519 AAAAC3Nz test");
        assert!(
            d.starts_with("#cloud-config"),
            "cloud-init needs the header"
        );
        assert!(d.contains("ssh-ed25519 AAAAC3Nz test"));
        assert!(d.contains("ssh_pwauth: false"), "no password login");
        assert!(
            d.contains("lock_passwd: true"),
            "the account carries no password"
        );
        assert!(d.contains("disable_root: true"));
    }

    #[test]
    fn the_seed_installs_exactly_the_rootless_prerequisites() {
        // These are what the engine's own installer requires for a rootless
        // host. Installing them at first boot is what makes the guest ready
        // without a manual step afterwards.
        let d = user_data(&cfg(), "k");
        for p in ["uidmap", "slirp4netns", "nftables", "iproute2", "conntrack"] {
            assert!(d.contains(p), "the guest must get {p}");
        }
    }

    #[test]
    fn the_seed_turns_on_bridge_netfilter_because_isolation_is_inert_without_it() {
        // Measured on the Linux side: without br_netfilter the engine's
        // namespace isolation installs rules that filter nothing. A guest built
        // here must not inherit that silent hole.
        let d = user_data(&cfg(), "k");
        assert!(d.contains("br_netfilter"));
        assert!(d.contains("bridge-nf-call-iptables = 1"));
    }

    /// Debian's 128 instances per user do not hold a four-node cluster (#1782).
    #[test]
    fn the_seed_raises_the_inotify_limit() {
        assert!(user_data(&cfg(), "k").contains("fs.inotify.max_user_instances = 8192"));
    }

    /// #1748: found only after the 3 GiB download.
    #[test]
    fn a_disk_smaller_than_the_image_is_refused_by_size_alone() {
        assert!(check_disk(1 << 20, IMAGE_BYTES).is_err());
        assert!(check_disk(IMAGE_BYTES, IMAGE_BYTES).is_ok());
    }

    /// sshd's default of 10 refused the eleventh concurrent command (#1750).
    #[test]
    fn the_seed_lets_many_commands_share_one_connection() {
        assert!(user_data(&cfg(), "k").contains("MaxSessions 200"));
    }

    #[test]
    fn the_guest_is_told_to_log_to_the_console_the_host_can_read() {
        // Measured: a stock Debian arm64 cloud image has no `console=` in its
        // cmdline, so the host's console log stays empty. Without this the one
        // diagnostic for "booted and never answered" does not exist.
        let d = user_data(&cfg(), "k");
        assert!(
            d.contains("console=hvc0"),
            "the virtio console must get the kernel log"
        );
        assert!(
            d.contains("update-grub"),
            "and the change has to be applied"
        );
    }

    #[test]
    fn two_machines_are_two_cloud_init_instances() {
        let mut a = cfg();
        a.name = "a".into();
        let mut b = cfg();
        b.name = "b".into();
        assert_ne!(meta_data(&a), meta_data(&b));
        assert!(meta_data(&a).contains("instance-id: delonix-a"));
    }

    /// The copy-and-grow contract, pinned so a refactor cannot quietly change
    /// what the firmware is handed. The fsync itself is not observable from
    /// in-process — its proof is the live measurement in `flush_to_device`'s
    /// own doc comment — but losing the size or the content would be.
    #[test]
    fn a_created_disk_is_the_base_grown_to_the_asked_size() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = dir.path().join("base.raw");
        let head = b"EFI PART and then some bytes";
        std::fs::write(&base, head).expect("write base");
        let paths = Paths::new(dir.path(), "m");
        std::fs::create_dir_all(&paths.dir).expect("mkdir");

        create_disk(&base, &paths, 1 << 20).expect("create_disk");
        let disk = paths.disk();
        assert_eq!(std::fs::metadata(&disk).expect("stat").len(), 1 << 20);
        let got = std::fs::read(&disk).expect("read");
        assert_eq!(&got[..head.len()], head, "the base must be at the front");
        assert!(
            got[head.len()..].iter().all(|b| *b == 0),
            "the rest is zeros"
        );
    }

    /// Asking for less than the base is refused before anything is written.
    #[test]
    fn a_disk_smaller_than_the_base_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = dir.path().join("base.raw");
        std::fs::write(&base, vec![0u8; 4096]).expect("write base");
        let paths = Paths::new(dir.path(), "m");
        std::fs::create_dir_all(&paths.dir).expect("mkdir");
        let e = create_disk(&base, &paths, 1024).expect_err("must refuse");
        assert!(e.to_string().contains("smaller than the base"), "{e}");
        assert!(!paths.disk().exists(), "nothing may be left behind");
    }

    /// Fails closed: a flush that cannot happen is an error, never a silent
    /// `let _ =`. Without this the whole fix would be unenforced.
    #[test]
    fn flushing_a_file_that_is_not_there_is_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(flush_to_device(&dir.path().join("absent")).is_err());
    }
}
