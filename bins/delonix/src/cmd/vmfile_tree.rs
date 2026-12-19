//! `FROM scratch` stages on the tree path (ADR-0113, phase P1).
//!
//! A scratch stage's root filesystem is built as a directory tree, one cached
//! layer per line of the recipe, and becomes a disk only at the end:
//!
//! 1. `BOOTSTRAP` runs in a chroot of the release's **container image** (the
//!    builder), with the stage's tree mounted where the disk path mounted the
//!    target disk ([`super::vmfile_bootstrap::bootstrap_tree_script`]).
//! 2. Every other line runs in a chroot of the tree, with the operations the
//!    disk path hands to `virt-customize` ([`super::vmfile::stage_op_groups`]):
//!    the same commands, run somewhere else.
//! 3. The tree becomes an ext4 filesystem with `mkfs.ext4 -d`, inside the
//!    build's user namespace, where the files the tree gives to root are
//!    root's again. What an unprivileged namespace cannot create (the static
//!    device nodes, the root directory's mode) is written into the filesystem
//!    with `debugfs`.
//! 4. Only the steps that need a disk, or a kernel of their own, run in an
//!    appliance afterwards: grub (`BOOT firmware`) and the SELinux relabel.
//!
//! The layers are the rootless `delonix build`'s (ADR-0122): a cache hit
//! stacks a directory and copies nothing. The cache follows Docker's rule
//! (ADR-0113, decided 2026-12-11): an entry stays until `--no-cache`. A build
//! as root runs the same path without the cache.

use std::path::{Path, PathBuf};

use delonix_linux as runtime;
use delonix_model::{Error, Result};
use delonix_oci::ImageStore;

use super::build::hash_link;
use super::build::layers::{self, Layers, StepDir};
use super::vmfile::{Stage, VmFile};
use super::vmfile_bootstrap::{self as bootstrap, Bootstrap, Family};
use super::vmfile_slim as slim;
use super::vmimage::CustomizeOp;

/// Linked into every chain after the image's own: a change of how a step runs
/// here must never meet an entry the previous way made.
const FORMAT: &str = "VMTREE:v2"; // v2: steps run under umask 022

/// The filesystem UUID the cached bootstrap writes into `/etc/fstab`. Every
/// build writes its own over it ([`FINISH_SH`]): one chosen before the
/// bootstrap would be part of its cached layer, and every image built from
/// that layer would share it.
const PLACEHOLDER_UUID: &str = "00000000-0000-4000-8000-0000000d1e00";

/// Runs `$2` in a chroot of the tree `$1`, with `$3` as its `PATH`, as
/// `virt-customize --run-command` runs it in the guest:
///
/// - a pid namespace of its own, so nothing the command leaves running (a
///   daemon a package started) outlives it;
/// - `/dev` a fresh tmpfs with only the harmless nodes bound in from the host
///   (`null`, `zero`, `full`, `random`, `urandom`, `tty`): the host's disks
///   are not the build's business, and nothing written under `/dev` lands in
///   the layer;
/// - `/proc` of that pid namespace, the host's `/sys` (a sysfs of its own needs
///   a network namespace, and the build keeps the host's for its downloads),
///   and a tmpfs on `/run`, which is one at boot too, with the `/run/lock`
///   (mode 1777) a booted system has: `/var/lock` is a link to it, and a
///   package that ships a directory under `/var/lock` cannot be unpacked
///   through a dangling link (carbonio-message-dispatcher-ce, measured
///   2026-12-19);
/// - the host's `resolv.conf` swapped in and the image's put back after, as
///   libguestfs does.
/// - with a 4th argument `off`, a network namespace of its own with nothing
///   in it: the golden recipe under `--offline` (ADR-0113 P3), whose packages
///   were fetched and verified on the host, runs where it cannot reach for
///   more.
///
/// A tree whose `/dev`, `/proc`, `/sys`, `/run` or `/etc` is a symbolic link is
/// refused: mounting on it would mount on whatever it points at.
const CHROOT_SH: &str = r#"
PATH="$PATH:/usr/local/sbin:/usr/sbin:/sbin"; export PATH
in_chroot() {
  T="$1"; CMD="$2"; P="$3"; NET="${4:-}"
  for d in dev proc sys run etc; do
    if [ -L "$T/$d" ]; then echo "refusing: /$d is a symbolic link in the image" >&2; return 90; fi
    mkdir -p "$T/$d" || return 90
  done
  set --; if [ "$NET" = off ]; then set -- --net; fi
  unshare "$@" --pid --fork --kill-child -- /bin/sh -c '
    T="$1"; CMD="$2"; P="$3"
    mount -t tmpfs -o mode=0755,nosuid tmpfs "$T/dev" || exit 90
    for n in null zero full random urandom tty; do
      : > "$T/dev/$n" && mount --bind "/dev/$n" "$T/dev/$n" || exit 90
    done
    mkdir "$T/dev/pts" "$T/dev/shm" || exit 90
    ln -s /proc/self/fd "$T/dev/fd"; ln -s /proc/self/fd/0 "$T/dev/stdin"
    ln -s /proc/self/fd/1 "$T/dev/stdout"; ln -s /proc/self/fd/2 "$T/dev/stderr"
    if mount -t devpts -o newinstance,ptmxmode=0666,mode=0620 devpts "$T/dev/pts"; then ln -s pts/ptmx "$T/dev/ptmx"; fi
    mount -t tmpfs -o mode=1777,nosuid,nodev tmpfs "$T/dev/shm" || exit 90
    mount -t proc proc "$T/proc" || exit 90
    mount --rbind /sys "$T/sys" || exit 90
    mount -t tmpfs -o mode=0755,nosuid,nodev tmpfs "$T/run" || exit 90
    mkdir -m 1777 "$T/run/lock" || exit 90
    saved=
    if [ -e "$T/etc/resolv.conf" ] || [ -L "$T/etc/resolv.conf" ]; then
      mv -f "$T/etc/resolv.conf" "$T/etc/.delonix-resolv.conf" || exit 90; saved=1
    fi
    cat /etc/resolv.conf > "$T/etc/resolv.conf" || exit 90
    env -i PATH="$P" HOME=/root TERM=dumb LANG=C chroot "$T" /bin/sh -c "$CMD"; rc=$?
    rm -f "$T/etc/resolv.conf"
    if [ -n "$saved" ]; then mv -f "$T/etc/.delonix-resolv.conf" "$T/etc/resolv.conf"; fi
    exit $rc
  ' delonix-chroot "$T" "$CMD" "$P"
}
"#;

/// The tail every tree shares before it becomes a disk, run on the tree from
/// outside (`$1`): the build's filesystem UUID (`$2`) over the placeholder
/// (`$3`) in `/etc/fstab`; `/dev` as a bootstrapper run as root leaves it
/// (`$4` = 1, the apt family: its directories and links here, its nodes by
/// `debugfs` later), with no regular file where a node belongs; and the
/// device nodes dracut could not create put in front of each initramfs (`$5`,
/// a cpio, or empty).
///
/// It also takes out the build host's resolver configuration. When the floor
/// installs systemd-resolved, its postinst finds the `/etc/resolv.conf` the
/// bootstrapper copied from the build host and saves it as
/// `/etc/.resolv.conf.systemd-resolved.bak` before linking the stub. Every
/// image built from that floor carried it: this desktop's nameserver and
/// search domain, and the Azure runner's on the published Debian base
/// (ADR-0113 P3, 2026-12-13). Nothing in the guest reads it.
const FINISH_SH: &str = r#"
set -eu
PATH="$PATH:/usr/local/sbin:/usr/sbin:/sbin"; export PATH
T="$1"; U="$2"; PH="$3"; APT="$4"; CPIO="$5"
for d in etc dev boot etc/fstab; do
  if [ -L "$T/$d" ]; then echo "refusing: /$d is a symbolic link in the image" >&2; exit 1; fi
done
sed -i "s/$PH/$U/g" "$T/etc/fstab"
rm -f "$T/etc/.resolv.conf.systemd-resolved.bak"
mkdir -p "$T/dev"
for n in console full null ptmx random tty urandom zero fd stdin stdout stderr; do
  if [ -L "$T/dev/$n" ] || [ -f "$T/dev/$n" ]; then rm -f "$T/dev/$n"; fi
done
if [ "$APT" = 1 ]; then
  mkdir -p "$T/dev/pts" "$T/dev/shm"
  chmod 0755 "$T/dev" "$T/dev/pts" "$T/dev/shm"
  ln -s /proc/self/fd "$T/dev/fd"; ln -s /proc/self/fd/0 "$T/dev/stdin"
  ln -s /proc/self/fd/1 "$T/dev/stdout"; ln -s /proc/self/fd/2 "$T/dev/stderr"
fi
if [ -n "$CPIO" ]; then
  for f in "$T"/boot/initramfs-*.img; do
    if [ -f "$f" ] && [ ! -L "$f" ]; then
      cat "$CPIO" "$f" > "$f.delonix" && chmod --reference="$f" "$f.delonix" && mv -f "$f.delonix" "$f"
    fi
  done
fi
"#;

/// The tree (`$1`) as a raw GPT disk in `$2/disk.raw` of size `$3`, its root an
/// ext4 filesystem labelled `root` with the UUID `$4`. `$5` is the layout:
/// `plain` (one partition, as `guestfish part-disk` made it) or `firmware`
/// (BIOS boot, ESP, root, as `vmfile::bootstrap_disk` made them). `$6` = 1
/// writes the static device nodes of a Debian-family `/dev`.
///
/// `mkfs.ext4 -d` copies owners, modes, links, hard links and extended
/// attributes, but not the root directory's own mode, and an unprivileged
/// namespace cannot `mknod`: both are written with `debugfs` into the finished
/// filesystem, and any error it reports fails the build.
pub(super) const DISK_SH: &str = r#"
set -eu
PATH="$PATH:/usr/local/sbin:/usr/sbin:/sbin"; export PATH
T="$1"; O="$2"; SIZE="$3"; U="$4"; L="$5"; NODES="$6"
raw="$O/disk.raw"; part="$O/root.ext4"
rm -f "$raw" "$part" "$O/esp.vfat"
truncate -s "$SIZE" "$raw"
total=$(( $(stat -c %s "$raw") / 512 ))
last=$(( total - 34 ))
if [ "$L" = firmware ]; then
  first=135168
  printf 'label: gpt\nstart=2048, size=2048, type=21686148-6449-6E6F-744E-656564454649, name=bios\nstart=4096, size=131072, type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B, name=esp\nstart=%s, size=%s, name=root\n' \
    "$first" "$(( last - first + 1 ))" | sfdisk -q "$raw"
  truncate -s $(( 131072 * 512 )) "$O/esp.vfat"
  mkfs.vfat "$O/esp.vfat" >/dev/null
  dd if="$O/esp.vfat" of="$raw" bs=1M seek=$(( 4096 * 512 )) oflag=seek_bytes conv=notrunc,sparse status=none
  rm -f "$O/esp.vfat"
else
  first=2048
  printf 'label: gpt\nstart=%s, size=%s, name=root\n' "$first" "$(( last - first + 1 ))" | sfdisk -q "$raw"
fi
truncate -s $(( (last - first + 1) * 512 )) "$part"
mkfs.ext4 -q -F -d "$T" -L root -U "$U" "$part"
{
  printf 'sif <2> mode 0x%s\n' "$(stat -c %f "$T")"
  if [ "$NODES" = 1 ]; then
    # From inside /dev: debugfs's `mknod` takes the whole argument as the
    # entry's name, so `mknod /dev/null` made an entry called `/dev/null` in
    # the root directory.
    printf 'cd /dev\n'
    for n in console:5:1 full:1:7 null:1:3 ptmx:5:2 random:1:8 tty:5:0 urandom:1:9 zero:1:5; do
      name=${n%%:*}; rest=${n#*:}; major=${rest%%:*}; minor=${rest#*:}
      printf 'mknod %s c %s %s\nsif %s mode 020666\n' "$name" "$major" "$minor" "$name"
    done
    printf 'cd /\n'
  fi
} > "$O/debugfs.cmd"
debugfs -w -f "$O/debugfs.cmd" "$part" >/dev/null 2>"$O/debugfs.err" || { cat "$O/debugfs.err" >&2; exit 1; }
if grep -v '^debugfs [0-9]' "$O/debugfs.err" | grep -q .; then cat "$O/debugfs.err" >&2; exit 1; fi
rm -f "$O/debugfs.cmd" "$O/debugfs.err"
dd if="$part" of="$raw" bs=1M seek=$(( first * 512 )) oflag=seek_bytes conv=notrunc,sparse status=none
rm -f "$part"
"#;

/// What grub wrote inside the root filesystem of the raw firmware disk `$1`
/// (root partition at sector `$3`), copied out into `$2` as an upper: the
/// layer a pull applies with the boot area (ADR-0126 D2). `/boot/grub` (or
/// `/boot/grub2`) whole, `/etc/default/grub`, `/etc/fstab` with the ESP's line,
/// and the `/boot/efi` mount point. `debugfs` keeps each file's owner, mode
/// and times; the directories above them get the image's own, read with
/// `stat`. debugfs reports a failure on stderr and exits 0, so any line there
/// but its banner fails the build.
const BOOT_FILES_SH: &str = r#"
set -eu
PATH="$PATH:/usr/local/sbin:/usr/sbin:/sbin"; export PATH
R="$1"; U="$2"; FIRST="$3"
# debugfs reads the root partition in place (e2fsprogs' `?offset=`): no copy
# of a partition the size of the disk.
P="$R?offset=$(( FIRST * 512 ))"; E="$U.err"
rm -rf "$U"; mkdir -p "$U/boot" "$U/etc/default"
dfs() { debugfs -R "$1" "$P" 2>"$E" >"$E.out" || { cat "$E" >&2; exit 1; }
        if grep -v '^debugfs [0-9]' "$E" | grep -q .; then cat "$E" >&2; exit 1; fi; }
have() { debugfs -R "stat /$1" "$P" 2>/dev/null | grep -q '^Inode:'; }
meta() {
  dfs "stat /$1"
  mode=$(sed -n 's/.*Mode: *\([0-7]*\).*/\1/p' "$E.out" | head -n1)
  uid=$(sed -n 's/^User: *\([0-9]*\).*/\1/p' "$E.out" | head -n1)
  gid=$(sed -n 's/^User: *[0-9]* *Group: *\([0-9]*\).*/\1/p' "$E.out" | head -n1)
  [ -n "$mode" ] && [ -n "$uid" ] && [ -n "$gid" ] || { echo "cannot read /$1 in the disk" >&2; exit 1; }
  chown "$uid:$gid" "$U/$1"; chmod "$mode" "$U/$1"
}
found=
for g in boot/grub boot/grub2; do
  if have "$g"; then dfs "rdump /$g $U/boot"; found=1; fi
done
[ -n "$found" ] || { echo "BOOT firmware: the disk has no /boot/grub" >&2; exit 1; }
for f in etc/default/grub etc/fstab; do dfs "dump -p /$f $U/$f"; done
if have boot/efi; then mkdir -p "$U/boot/efi"; meta boot/efi; fi
for d in etc/default etc boot; do meta "$d"; done
rm -f "$E" "$E.out"
"#;

/// What [`build_stage`] needs from the build.
pub(super) struct TreeStage<'a> {
    pub(super) vf: &'a VmFile,
    pub(super) stage: &'a Stage,
    pub(super) start: TreeStart<'a>,
    /// The recipe's last stage: it gets the tail ([`super::vmfile::final_stage_tail`]).
    pub(super) last: bool,
    /// Run after the stage's own lines, one cached layer each
    /// ([`super::vmfile::build_parsed_with`]): the official images' recipe.
    pub(super) extra: &'a [super::vmfile::OpGroup],
    /// `extra` runs without a network (`vm image build --offline`).
    pub(super) extra_offline: bool,
    pub(super) context: &'a Path,
    pub(super) built: &'a super::vmfile::Built,
    pub(super) work_dir: &'a Path,
    pub(super) label: &'a str,
    /// Where the stage's qcow2 goes.
    pub(super) disk: &'a Path,
    pub(super) use_cache: bool,
    /// The version of a `KERNEL --file=` kernel, for the measurement.
    pub(super) file_kernel: Option<&'a str>,
    /// `vm image build --layered` (ADR-0126 D1): where the last stage's
    /// layers and v2 config are written, beside the disk.
    pub(super) layered: Option<&'a Path>,
}

/// Where a tree stage's tree starts.
pub(super) enum TreeStart<'a> {
    /// `FROM scratch` + `BOOTSTRAP`: the floor, from the distro's archive.
    Bootstrap(&'a Bootstrap),
    /// `FROM <a layered image>` under `--layered` (ADR-0126, the owner's
    /// decision of 2026-12-18): the base's own layers, so the image this
    /// builds publishes them under the digests the base has.
    Base(&'a LayeredBase),
}

/// A layered image of the store a `--layered` build starts from: its layers
/// as published (`<name>.layers/`), and what its config says about the disk.
#[derive(Debug)]
pub(super) struct LayeredBase {
    pub(super) name: String,
    pub(super) release: &'static bootstrap::Release,
    pub(super) dir: PathBuf,
    pub(super) layers: Vec<PackedLayer>,
    pub(super) facts: super::vmimage_layered::BaseFacts,
}

impl TreeStage<'_> {
    /// The last stage boots through grub: a `BOOT firmware` recipe, or a
    /// base that does.
    fn firmware(&self) -> bool {
        self.last
            && match &self.start {
                TreeStart::Bootstrap(_) => super::vmfile::scratch_firmware(self.vf),
                TreeStart::Base(b) => b.facts.firmware,
            }
    }

    fn direct(&self) -> bool {
        match &self.start {
            TreeStart::Bootstrap(_) => self.vf.boot.as_ref().is_some_and(|b| b.direct),
            TreeStart::Base(b) => b.facts.direct,
        }
    }

    fn cmdline(&self) -> Option<&str> {
        self.vf
            .boot
            .as_ref()
            .and_then(|b| b.cmdline.as_deref())
            .or(match &self.start {
                TreeStart::Bootstrap(_) => None,
                TreeStart::Base(b) => b.facts.cmdline.as_deref(),
            })
    }

    /// The `SIZE` of the stage, or the base's.
    fn size(&self) -> &str {
        match (&self.stage.size, &self.start) {
            (Some(s), _) => s,
            (None, TreeStart::Base(b)) => &b.facts.size,
            (None, TreeStart::Bootstrap(_)) => {
                unreachable!("parse refuses FROM scratch without SIZE")
            }
        }
    }

    /// The filesystem UUID the tree's files name, which the finish replaces
    /// with the new disk's: a placeholder for a bootstrapped tree, the base's
    /// own for one built on a base.
    fn tree_uuid(&self) -> &str {
        match &self.start {
            TreeStart::Bootstrap(_) => PLACEHOLDER_UUID,
            TreeStart::Base(b) => &b.facts.fs_uuid,
        }
    }

    fn base(&self) -> Option<&LayeredBase> {
        match &self.start {
            TreeStart::Base(b) => Some(b),
            TreeStart::Bootstrap(_) => None,
        }
    }
}

/// The layered image whose disk is `qcow2`, when it has its layers in the
/// store; `None` when it is a single disk. A base this engine cannot build on
/// (a direct boot, a release it does not know, layers not whole) is refused.
pub(super) fn layered_base(qcow2: &Path) -> Result<Option<LayeredBase>> {
    let dir = qcow2.with_extension("layers");
    let Ok(config) = std::fs::read(dir.join(super::vmimage::LAYERS_CONFIG)) else {
        return Ok(None);
    };
    let meta: super::vmimage::VmImage =
        serde_json::from_slice(&std::fs::read(qcow2.with_extension("json"))?)?;
    let name = meta.name.clone();
    let refuse = |why: String| {
        Error::Invalid(super::po::tf(
            "--layered cannot build on {name}: {why}",
            &[("name", &name), ("why", &why)],
        ))
    };
    let facts = super::vmimage_layered::base_facts(&config)?;
    let index = std::fs::read(dir.join(super::vmimage::LAYERS_INDEX))?;
    let layers: Vec<PackedLayer> =
        serde_json::from_slice(&index).map_err(|e| refuse(e.to_string()))?;
    let ids: Vec<&str> = layers.iter().map(|l| l.diff_id.as_str()).collect();
    if ids
        != facts
            .diff_ids
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
    {
        return Err(refuse(
            "its layers and its config name different diff_ids".into(),
        ));
    }
    for l in &layers {
        let f = dir.join(layer_file(l));
        if std::fs::metadata(&f).map(|m| m.len()).unwrap_or(0) != l.size {
            return Err(refuse(format!("the layer {} is not whole", l.digest)));
        }
    }
    if facts.direct {
        return Err(refuse(
            "it boots directly, and a derived image is built on a base that boots from its disk"
                .into(),
        ));
    }
    // Two records name the same release: a `FROM scratch` Vmfile writes the
    // table's own `ubuntu/24.04` in `distro`, and the golden recipe, which
    // `vm-image.yml` publishes, writes `ubuntu` there and `24.04` beside it.
    // Read only the first, the published bases were refused (measured
    // 2026-12-19, the GLPI on `delonix-vm-base:ubuntu-24.04`).
    let distro = match (meta.distro.as_deref(), meta.ubuntu_release.as_deref()) {
        (Some(d), Some(r)) if !d.contains('/') => format!("{d}/{r}"),
        (d, _) => d.unwrap_or_default().to_string(),
    };
    let release = bootstrap::RELEASES
        .iter()
        .find(|r| r.distro == distro)
        .ok_or_else(|| {
            refuse(format!(
                "its release ({distro}) is not one this engine bootstraps"
            ))
        })?;
    Ok(Some(LayeredBase {
        name,
        release,
        dir,
        layers,
        facts,
    }))
}

/// `<hex>.tar.gz`: the name of a layer's blob in a `.layers` directory.
fn layer_file(p: &PackedLayer) -> String {
    format!("{}.tar.gz", p.digest.trim_start_matches("sha256:"))
}

/// Builds a scratch stage into `t.disk`, and returns what the last stage
/// measured inside the image.
pub(super) fn build_stage(
    t: &TreeStage<'_>,
    prog: &mut super::output::Progress,
) -> Result<Option<slim::Footprint>> {
    // Rootless, the tree is written in the build's user namespace, and the
    // package managers hand their downloads to an unprivileged account of the
    // image (apt's `_apt`, uid 42): one mapped uid is not enough.
    if runtime::is_rootless() && !runtime::can_map_id_range() {
        return Err(Error::Invalid(
            super::po::t(
                "FROM scratch builds the image's tree in a user namespace, and this user has no subordinate id range: add one to /etc/subuid and /etc/subgid (`usermod --add-subuids 100000-165535 --add-subgids 100000-165535 $USER`)",
            )
            .to_string(),
        ));
    }
    let (images, _store) = super::util::open_stores()?;
    let mut run = Run {
        images: &images,
        use_cache: t.use_cache && runtime::is_rootless(),
        ids: Vec::new(),
        logs: logs_dir(t.work_dir, t.label),
    };
    std::fs::create_dir_all(&run.logs)?;
    let result = run.stage(t, prog);
    for id in &run.ids {
        layers::remove_dir(&images.root().join("containers").join(id));
    }
    // The raw disk and the filesystem image are each `SIZE` long: they go
    // whether the build worked or not.
    let _ = std::fs::remove_dir_all(t.work_dir.join(format!("{}-disk", t.label)));
    // The logs stay when a step failed: the error names the one to read.
    if result.is_ok() {
        let _ = std::fs::remove_dir_all(&run.logs);
        if let Some(parent) = run.logs.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
    result
}

/// Where a stage's step logs go: beside the build's work directory, not in
/// it. That directory is removed on every exit, a failed one included, so a
/// log kept inside it was gone by the time the error naming it was read (a
/// carbonio build, 2026-12-19).
fn logs_dir(work_dir: &Path, label: &str) -> PathBuf {
    let name = work_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "delonix-vmfile".to_string());
    work_dir
        .with_file_name(format!("{name}-logs"))
        .join(format!("{label}-tree-logs"))
}

/// One stage's build: the directories it made, for the cleanup, and whether
/// it reads and writes the cache.
struct Run<'a> {
    images: &'a ImageStore,
    use_cache: bool,
    ids: Vec<String>,
    logs: PathBuf,
}

impl Run<'_> {
    fn stage(
        &mut self,
        t: &TreeStage<'_>,
        prog: &mut super::output::Progress,
    ) -> Result<Option<slim::Footprint>> {
        let (family, mut chain, mut tree) = match &t.start {
            TreeStart::Bootstrap(b) => self.bootstrap(t, b, prog)?,
            TreeStart::Base(base) => self.on_base(base, prog)?,
        };

        // One layer per line of the recipe, keyed by what it runs and by the
        // bytes it copies. A password is never part of a key: the line runs
        // every time, and so does every line after it.
        let groups =
            super::vmfile::stage_op_groups(t.stage, t.context, t.built, t.work_dir, t.label)?;
        let firmware = t.firmware();
        // grub's packages are a layer of the tree like any other line, so the
        // appliance that writes grub to the disk needs no network (P3). They go
        // after the recipe's own lines (its `REMOVE` included) and before the
        // operations handed in: the golden recipe writes the image's package
        // inventory, and grub belongs in it (measured: 215 listed of 229).
        // A base that boots through grub brought its packages with it.
        let grub = (firmware && t.base().is_none()).then(|| super::vmfile::OpGroup {
            label: super::po::t("BOOT firmware: grub's packages").to_string(),
            ops: vec![super::vmfile_kernel::bootloader_packages_op()],
        });
        let mut cacheable = true;
        let own = groups.len() + usize::from(grub.is_some());
        let ours = groups.iter().chain(grub.as_ref()).chain(t.extra);
        // The operations handed in are one layer each but ONE line on a live
        // terminal, renamed as it goes, as `delonix build` shows a stage: the
        // k8s golden has 77 of them. Off a terminal (a CI log) each keeps its
        // own line, so the log still says which one ran and how long it took.
        let fold = prog.live() && !t.extra.is_empty();
        let mut from_cache = 0usize;
        for (n, g) in ours.enumerate() {
            let handed_in = n >= own;
            // Only the recipe handed in from outside runs offline, and an entry
            // made with the network is never one made without it.
            let offline = t.extra_offline && handed_in;
            if g.ops.iter().any(is_secret) {
                cacheable = false;
            }
            let key = if cacheable {
                let repr = group_repr(&g.ops)?;
                let repr = if offline {
                    format!("OFFLINE\n{repr}")
                } else {
                    repr
                };
                chain = hash_link(&chain, &repr);
                Some(chain.clone())
            } else {
                None
            };
            let folded = fold && handed_in;
            if folded {
                let title = super::po::tf(
                    "golden recipe [{i}/{n}] {step}",
                    &[
                        ("i", &(n - own + 1).to_string()),
                        ("n", &t.extra.len().to_string()),
                        ("step", &g.label),
                    ],
                );
                if n == own {
                    prog.step(&title, "🔧");
                } else {
                    prog.retitle(&title);
                }
                if key
                    .as_deref()
                    .is_some_and(|k| self.stack_cached_quiet(&mut tree, k))
                {
                    from_cache += 1;
                    continue;
                }
            } else if let Some(k) = &key {
                if self.stack_cached(&mut tree, k, &g.label, prog) {
                    continue;
                }
            }
            if !folded {
                prog.step(&g.label, "🔧");
            }
            let log = self.log(&format!("step-{n}"));
            self.layer(&mut tree, key.as_deref(), |run, step| {
                for op in &g.ops {
                    run.op(step, op, offline, &log)?;
                }
                Ok(())
            })?;
            if !folded {
                prog.ok();
            }
        }
        if fold {
            let total = t.extra.len().to_string();
            let title = if from_cache == 0 {
                super::po::tf("golden recipe ({n} steps)", &[("n", &total)])
            } else {
                super::po::tf(
                    "golden recipe ({n} steps, {c} from the cache)",
                    &[("n", &total), ("c", &from_cache.to_string())],
                )
            };
            prog.retitle(&title);
            prog.ok();
        }

        // The tail: never cached, it is cheap and per build.
        let mut tail = Vec::new();
        // grub goes on the disk whenever the image boots through it: a
        // `FROM scratch` + `BOOT firmware` recipe, or one on a firmware base.
        let measure = t.last
            && super::vmfile::final_stage_tail_with(
                t.vf,
                t.firmware().then(|| t.cmdline()),
                &mut tail,
            );
        // SELinux needs the relabel, and grub a disk: both are the appliance's.
        let appliance = firmware || matches!(family, Family::Dnf(_));
        let uuid = super::vmfile::new_fs_uuid()?;
        let cpio = self.logs.join("devnodes.cpio");
        let dracut = matches!(family, Family::Dnf(_));
        if dracut {
            std::fs::write(&cpio, dracut_devnodes_cpio())?;
        }
        prog.step(super::po::t("finishing the tree"), "🧾");
        let log = self.log("finish");
        let apt = matches!(family, Family::Apt);
        // The tail goes into the tree unless the appliance runs it on the disk.
        // A layered build puts it in the tree EITHER WAY (the appliance still
        // runs it on the disk afterwards): the layers are published, and they
        // must say what the disk says (no build's machine-id or host keys).
        // Grub alone stays the appliance's: it writes a disk, not files.
        let bootloader = firmware.then(|| super::vmfile_kernel::bootloader_op(t.cmdline()));
        let in_tree: Vec<&CustomizeOp> = if !appliance {
            tail.iter().collect()
        } else if t.layered.is_some() {
            tail.iter()
                .filter(|op| Some(*op) != bootloader.as_ref())
                .collect()
        } else {
            Vec::new()
        };
        self.layer(&mut tree, None, |run, step| {
            for op in in_tree {
                run.op(step, op, false, &log)?;
            }
            run.sh(
                &[&step.dir],
                FINISH_SH,
                &[
                    &path(&step.merged()),
                    &uuid,
                    t.tree_uuid(),
                    if apt { "1" } else { "0" },
                    &if dracut { path(&cpio) } else { String::new() },
                ],
                &log,
            )
        })?;
        prog.ok();

        let size = t.size();
        if let Some(out) = t.layered {
            prog.step(super::po::t("packing the layers (--layered)"), "📦");
            let config = LayeredConfig {
                size,
                fs_uuid: &uuid,
                root_mode: mode_of(tree.top().unwrap_or(Path::new("/")))?,
                boot: if firmware {
                    "firmware"
                } else if t.direct() {
                    "direct"
                } else {
                    "plain"
                },
                cmdline: t.cmdline(),
                family: if apt { "apt" } else { "dnf" },
                device_nodes: apt,
                relabel: matches!(family, Family::Dnf(_)),
            };
            export_layers(&tree, out, &config, t.base())?;
            prog.ok();
        }

        prog.step(super::po::t("turning the tree into a disk"), "💽");
        let out = t.work_dir.join(format!("{}-disk", t.label));
        std::fs::create_dir_all(&out)?;
        let view = layers::prepare_new(self.images, &tree, &mut self.ids)?;
        keep_root_mode(&view, &tree)?;
        let log = self.log("disk");
        self.sh(
            &[&view.dir],
            DISK_SH,
            &[
                &path(&view.merged()),
                &path(&out),
                size,
                &uuid,
                if firmware { "firmware" } else { "plain" },
                if apt { "1" } else { "0" },
            ],
            &log,
        )?;
        let raw = out.join("disk.raw");
        super::vmimage::run_tool(
            "qemu-img",
            &["convert", "-O", "qcow2", &path(&raw), &path(t.disk)],
        )?;
        let _ = std::fs::remove_dir_all(&out);
        prog.ok();

        if appliance {
            // virt-customize writes a random machine-id when the file is
            // empty or missing, before its first step: an image whose tree
            // left it empty would hand every VM cloned from it the same id
            // (measured on rocky:9, 2026-12-11). The tree's state goes back
            // last.
            tail.extend(machine_id_back(&tree));
            // Never the network: grub's packages are already in the tree, and
            // the relabel reads only the disk. An appliance with a network is
            // passt, which the GitHub runner's own build refuses (P3).
            let mut args = super::vmimage::customize_args(t.disk, &tail);
            args.push("--no-network".into());
            let argv: Vec<&str> = args.iter().map(String::as_str).collect();
            prog.step(
                &super::po::tf(
                    "{n} steps inside the guest",
                    &[("n", &(tail.len() + 1).to_string())],
                ),
                "🔧",
            );
            super::vmimage::run_tool("virt-customize", &argv)?;
            prog.ok();
        }
        // grub is on the disk now: what it wrote before the root partition
        // goes out as the boot area, and what it wrote in the root filesystem
        // as one more layer (ADR-0126 D2, decided 2026-12-18).
        if let (Some(out), true) = (t.layered, firmware) {
            prog.step(super::po::t("packing the boot area (--layered)"), "📦");
            self.export_boot(t, out)?;
            prog.ok();
        }
        if !measure {
            return Ok(None);
        }
        super::vmfile::measure_and_check(t.disk, t.vf.budget, t.file_kernel).map(Some)
    }

    /// The floor, from the distro's archive (`BOOTSTRAP`), cached.
    fn bootstrap(
        &mut self,
        t: &TreeStage<'_>,
        b: &Bootstrap,
        prog: &mut super::output::Progress,
    ) -> Result<(Family, String, Layers)> {
        let family = b.release.family;
        // The builder is pulled first: a pull draws its own lines, and they
        // must not run under a step's live line.
        let builder_img =
            super::util::resolve_or_pull_platform(self.images, b.release.container, None)?;
        let prep = bootstrap::builder_prep_script(family);
        let builder_chain = hash_link(
            &hash_link(&hash_link(&builder_img.id, layers::CACHE_FORMAT), FORMAT),
            &format!("BUILDER:{prep}"),
        );
        let script = bootstrap::bootstrap_tree_script(b, t.stage.slim.as_ref(), PLACEHOLDER_UUID);
        let chain = hash_link(&builder_chain, &format!("BOOTSTRAP:{script}"));
        let mut tree = Layers::default();
        let boot_label = format!("BOOTSTRAP {}", b.release.reference);
        if !self.stack_cached(&mut tree, &chain, &boot_label, prog) {
            // The builder is made only when the bootstrap has to run: a hit
            // needs neither its packages nor its layer.
            let mut builder = Layers::of_image(self.images, &builder_img)?;
            layers::add_owners(
                self.images,
                &builder_img,
                &mut builder,
                self.use_cache,
                &mut self.ids,
            );
            let prep_label = super::po::tf(
                "preparing the builder ({image})",
                &[("image", b.release.container)],
            );
            if !self.stack_cached(&mut builder, &builder_chain, &prep_label, prog) {
                prog.step(&prep_label, "📦");
                let log = self.log("builder");
                self.layer(&mut builder, Some(&builder_chain), |run, step| {
                    run.sh(
                        &[&step.dir],
                        &chroot_cmd(),
                        &[&path(&step.merged()), prep, PATH_IN_BUILDER],
                        &log,
                    )
                })?;
                prog.ok();
            }
            prog.step(&boot_label, "🌱");
            let log = self.log("bootstrap");
            self.layer(&mut tree, Some(&chain), |run, step| {
                let view = layers::prepare_new(run.images, &builder, &mut run.ids)?;
                let in_builder = format!(
                    "{CHROOT_SH}\nB=\"$1\"; T=\"$2\"\n\
                     mkdir -p \"$B/mnt/delonix-target\" && mount --bind \"$T\" \"$B/mnt/delonix-target\" || exit 90\n\
                     in_chroot \"$B\" \"$3\" \"$4\""
                );
                run.sh(
                    &[&view.dir, &step.dir],
                    &in_builder,
                    &[&path(&view.merged()), &path(&step.merged()), &script, PATH_IN_BUILDER],
                    &log,
                )
            })?;
            prog.ok();
        }

        Ok((family, chain, tree))
    }

    /// The base's layers, applied once into a cache entry keyed by their
    /// `diff_id`s: the tree the stage's lines run on. At export they are the
    /// base's own blobs, not this entry packed again.
    fn on_base(
        &mut self,
        base: &LayeredBase,
        prog: &mut super::output::Progress,
    ) -> Result<(Family, String, Layers)> {
        let chain = hash_link(
            &hash_link(&hash_link(layers::CACHE_FORMAT, FORMAT), "BASE"),
            &base.facts.diff_ids.join("\n"),
        );
        let mut tree = Layers::default();
        let label = super::po::tf(
            "FROM {name}: its {n} layers",
            &[("name", &base.name), ("n", &base.layers.len().to_string())],
        );
        if !self.stack_cached(&mut tree, &chain, &label, prog) {
            prog.step(&label, "🧱");
            let pairs: Vec<(PathBuf, String)> = base
                .layers
                .iter()
                .map(|l| (base.dir.join(layer_file(l)), l.diff_id.clone()))
                .collect();
            self.layer(&mut tree, Some(&chain), |_, step| {
                apply_layers(&step.upper(), &pairs)
            })?;
            prog.ok();
        }
        Ok((base.release.family, chain, tree))
    }

    /// The boot area and grub's layer of a layered `BOOT firmware` build, out
    /// of its finished disk into `out`, beside the layers.
    fn export_boot(&mut self, t: &TreeStage<'_>, out: &Path) -> Result<()> {
        let dir = t.work_dir.join(format!("{}-boot", t.label));
        std::fs::create_dir_all(&dir)?;
        let raw = dir.join("disk.raw");
        let done = (|| -> Result<()> {
            super::vmimage::run_tool(
                "qemu-img",
                &["convert", "-O", "raw", &path(t.disk), &path(&raw)],
            )?;
            let area =
                super::vmimage_bootarea::export(&raw, &out.join(super::vmimage_bootarea::FILE))?;
            let upper = dir.join("upper");
            let log = self.log("boot-files");
            self.sh(
                &[],
                BOOT_FILES_SH,
                &[
                    &path(&raw),
                    &path(&upper),
                    &super::vmimage_bootarea::END_SECTOR.to_string(),
                ],
                &log,
            )?;
            let _ = std::fs::remove_file(&raw);
            let tmp = out.join(".packing.tar.gz");
            let packed = layers::pack_upper(&upper, &tmp)?;
            std::fs::rename(
                &tmp,
                out.join(format!(
                    "{}.tar.gz",
                    packed.digest.trim_start_matches("sha256:")
                )),
            )?;
            append_boot(out, &packed, &area)
        })();
        layers::remove_dir(&dir);
        done
    }

    /// Stacks the cache entry of `key` when there is one, with its line of
    /// progress.
    fn stack_cached(
        &self,
        stack: &mut Layers,
        key: &str,
        label: &str,
        prog: &mut super::output::Progress,
    ) -> bool {
        if !self.stack_cached_quiet(stack, key) {
            return false;
        }
        prog.step(&super::po::tf("{step} (cached)", &[("step", label)]), "♻");
        prog.ok();
        true
    }

    /// [`Self::stack_cached`] without its line of progress.
    fn stack_cached_quiet(&self, stack: &mut Layers, key: &str) -> bool {
        match self.use_cache.then(|| layers::cached(key)).flatten() {
            Some(diff) => {
                stack.push(diff);
                true
            }
            None => false,
        }
    }

    /// Runs `f` on a new layer over `stack`, then stacks what it wrote: into
    /// the cache under `key`, or left in the step's directory without one.
    fn layer(
        &mut self,
        stack: &mut Layers,
        key: Option<&str>,
        f: impl FnOnce(&mut Self, &StepDir) -> Result<()>,
    ) -> Result<()> {
        let step = layers::prepare_new(self.images, stack, &mut self.ids)?;
        keep_root_mode(&step, stack)?;
        f(self, &step)?;
        // An upper whose mode has no write bit for its owner (`/` is 0555 on
        // the rpm family) cannot be moved into the cache: moving a directory
        // to another parent rewrites its `..`.
        let upper = step.upper();
        let mode = mode_of(&upper)?;
        set_mode(&upper, mode | 0o700)?;
        let dir = layers::seal(&step, key.filter(|_| self.use_cache));
        set_mode(&dir, mode)?;
        stack.push(dir);
        Ok(())
    }

    /// One operation of the recipe, on the step's tree.
    /// One operation on the step's tree. `offline`: commands run in a network
    /// namespace with nothing in it ([`CHROOT_SH`]).
    fn op(&mut self, step: &StepDir, op: &CustomizeOp, offline: bool, log: &Path) -> Result<()> {
        let tree = path(&step.merged());
        let net = if offline { "off" } else { "" };
        match op {
            CustomizeOp::RunCommand(cmd) => self.sh(
                &[&step.dir],
                &chroot_cmd(),
                &[&tree, cmd, super::vmimage::GUEST_RUN_PATH, net],
                log,
            ),
            CustomizeOp::CopyIn(src, dir) => {
                // `virt-customize --copy-in SRC:DIR` puts SRC inside DIR: a
                // file as DIR/<name>, a directory as DIR/<name>/…. The build's
                // own `COPY` does it confined to the tree, so a symbolic link
                // in the image can never send the copy outside it.
                let name = src
                    .file_name()
                    .ok_or_else(|| Error::Invalid(format!("COPY: bad source '{}'", src.display())))?
                    .to_string_lossy()
                    .into_owned();
                let parent = src.parent().unwrap_or(Path::new("/"));
                let into = dir.trim_end_matches('/');
                let dst = if src.is_dir() {
                    format!("{into}/{name}")
                } else {
                    format!("{into}/")
                };
                ovl(
                    &[&step.dir],
                    &["copy", &path(parent), &tree, &name, &dst, "/", "0", "", ""],
                )
            }
            CustomizeOp::Password { user, password } => self.sh(
                &[&step.dir],
                &chroot_cmd(),
                &[
                    &tree,
                    &chpasswd(user, password),
                    super::vmimage::GUEST_RUN_PATH,
                    net,
                ],
                log,
            ),
            CustomizeOp::RootPassword(password) => self.sh(
                &[&step.dir],
                &chroot_cmd(),
                &[
                    &tree,
                    &chpasswd("root", password),
                    super::vmimage::GUEST_RUN_PATH,
                    net,
                ],
                log,
            ),
        }
    }

    /// A script over the mounted trees, its output into `log`; a failure
    /// carries the end of that output.
    fn sh(&self, dirs: &[&Path], script: &str, args: &[&str], log: &Path) -> Result<()> {
        let log_s = path(log);
        let mut op: Vec<&str> = vec!["sh", script, &log_s];
        op.extend_from_slice(args);
        ovl(dirs, &op).map_err(|e| {
            let text = std::fs::read_to_string(log).unwrap_or_default();
            let lines: Vec<&str> = text.lines().collect();
            let tail = lines[lines.len().saturating_sub(30)..].join("\n");
            // The log is named either way: when the disk is full, the child
            // can write neither its error nor its output, and the log's
            // absence is then the clue.
            let whole = super::po::tf("full log: {path}", &[("path", &log_s)]);
            if tail.trim().is_empty() {
                Error::Invalid(format!("{e}\n{whole}"))
            } else {
                Error::Invalid(format!("{e}\n{tail}\n{whole}"))
            }
        })
    }

    fn log(&self, name: &str) -> PathBuf {
        self.logs.join(format!("{name}.log"))
    }
}

/// The device nodes [`DISK_SH`] writes into an apt image's `/dev` with
/// `debugfs` (`name:major:minor`): an unprivileged namespace cannot create
/// them in the tree. A layered image's config names them so its pull writes
/// the same ones.
pub(super) const DEVICE_NODES: &[&str] = &[
    "console:5:1",
    "full:1:7",
    "null:1:3",
    "ptmx:5:2",
    "random:1:8",
    "tty:5:0",
    "urandom:1:9",
    "zero:1:5",
];

/// What turns a layered image's tree into the disk this build made: the v2
/// config (ADR-0126 D1).
struct LayeredConfig<'a> {
    size: &'a str,
    fs_uuid: &'a str,
    root_mode: u32,
    /// `firmware` (grub, written by the pull), `direct` (the kernel and initrd
    /// travel as layers of their own) or `plain`.
    boot: &'a str,
    cmdline: Option<&'a str>,
    family: &'a str,
    device_nodes: bool,
    relabel: bool,
}

impl LayeredConfig<'_> {
    fn json(&self, diff_ids: &[String]) -> serde_json::Value {
        serde_json::json!({
            "architecture": "amd64",
            "os": "linux",
            "rootfs": { "type": "layers", "diff_ids": diff_ids },
            "delonix": {
                "format": "vmimage.v2",
                "filesystem": "ext4",
                "size": self.size,
                "fs_uuid": self.fs_uuid,
                "root_mode": format!("{:o}", self.root_mode & 0o7777),
                "boot": self.boot,
                "cmdline": self.cmdline,
                "family": self.family,
                "device_nodes": if self.device_nodes { DEVICE_NODES } else { &[] as &[&str] },
                "relabel": self.relabel,
            }
        })
    }
}

/// Writes the tree's layers into `out`, bottom first, as gzip'd OCI layers
/// named by digest, with [`super::vmimage::LAYERS_INDEX`] and
/// [`super::vmimage::LAYERS_CONFIG`] beside them.
///
/// A cache entry is packed once and kept in the entry
/// ([`layers::entry_layer`]); its blob is linked here, not copied. A layer
/// with no entry (the per-build finish, a step after a password) is packed
/// here, now, because its directory goes with the build.
///
/// On a base (`FROM <layered image>`), the bottom of the tree is the base's
/// layers applied into one entry: what goes out for it is the base's own
/// blobs, linked from its `.layers` directory with the digests the base was
/// published under, so the registry and every store hold them once.
fn export_layers(
    tree: &Layers,
    out: &Path,
    config: &LayeredConfig<'_>,
    base: Option<&LayeredBase>,
) -> Result<()> {
    export_layers_with(
        tree,
        out,
        config,
        base,
        layers::entry_layer,
        layers::pack_upper,
    )
}

type PackedLayer = delonix_oci::upper_layer::PackedLayer;

/// [`export_layers`], with how a cache entry and a bare upper are packed
/// handed in: rootless, both reexec into `__ovlrun`, which a test binary does
/// not answer.
fn export_layers_with(
    tree: &Layers,
    out: &Path,
    config: &LayeredConfig<'_>,
    base: Option<&LayeredBase>,
    entry_layer: impl Fn(&Path) -> Result<(PathBuf, PackedLayer)>,
    pack_upper: impl Fn(&Path, &Path) -> Result<PackedLayer>,
) -> Result<()> {
    std::fs::create_dir_all(out)?;
    let name = layer_file;
    let mut packed = Vec::new();
    if let Some(b) = base {
        for l in &b.layers {
            let dst = out.join(name(l));
            if !dst.exists() && std::fs::hard_link(b.dir.join(name(l)), &dst).is_err() {
                std::fs::copy(b.dir.join(name(l)), &dst)?;
            }
            packed.push(l.clone());
        }
    }
    for dir in tree.dirs().iter().rev().skip(usize::from(base.is_some())) {
        let p = if layers::is_entry_diff(dir) {
            let (blob, p) = entry_layer(dir)?;
            let dst = out.join(name(&p));
            if !dst.exists() && std::fs::hard_link(&blob, &dst).is_err() {
                std::fs::copy(&blob, &dst)?;
            }
            p
        } else {
            let tmp = out.join(".packing.tar.gz");
            let p = pack_upper(dir, &tmp)?;
            std::fs::rename(&tmp, out.join(name(&p)))?;
            p
        };
        packed.push(p);
    }
    let diff_ids: Vec<String> = packed.iter().map(|p| p.diff_id.clone()).collect();
    let cfg =
        serde_json::to_vec(&config.json(&diff_ids)).map_err(|e| Error::Invalid(e.to_string()))?;
    std::fs::write(out.join(super::vmimage::LAYERS_CONFIG), cfg)?;
    let index = serde_json::to_vec_pretty(&packed).map_err(|e| Error::Invalid(e.to_string()))?;
    std::fs::write(out.join(super::vmimage::LAYERS_INDEX), index)?;
    Ok(())
}

/// Applies a pulled image's layers over `tree`, bottom first, each checked
/// against its `diff_id` (ADR-0126 D2). The child runs as root of the build's
/// user namespace when rootless, where the owners the layers record are the
/// image's own users.
pub(super) fn apply_layers(tree: &Path, layers: &[(PathBuf, String)]) -> Result<()> {
    let tree = path(tree);
    let pairs: Vec<String> = layers
        .iter()
        .flat_map(|(f, d)| [path(f), d.clone()])
        .collect();
    let mut op: Vec<&str> = vec!["unpack", &tree];
    op.extend(pairs.iter().map(String::as_str));
    ovl(&[], &op)
}

/// What turns a pulled image's tree into its disk (ADR-0126 D2): the script
/// the build ends with ([`DISK_SH`]), on a tree its layers made instead of one
/// its steps made, and the appliance only for what needs a disk.
pub(super) struct PulledTree<'a> {
    pub(super) tree: &'a Path,
    /// Scratch for the raw disk and the script's log.
    pub(super) work: &'a Path,
    /// Where the qcow2 goes.
    pub(super) disk: &'a Path,
    pub(super) size: &'a str,
    pub(super) fs_uuid: &'a str,
    pub(super) root_mode: u32,
    /// `BOOT firmware`: the GPT with a BIOS boot partition and an ESP, and grub
    /// written by the appliance, as the build writes it.
    pub(super) firmware: bool,
    pub(super) cmdline: Option<&'a str>,
    /// The static device nodes of a Debian-family `/dev` ([`DEVICE_NODES`]).
    pub(super) device_nodes: bool,
    /// The rpm family's SELinux relabel.
    pub(super) relabel: bool,
    /// `BOOT firmware`'s boot area, written into the disk instead of running
    /// grub ([`super::vmimage_bootarea`]). Without one (an image published
    /// before it existed), the appliance writes grub as the build does.
    pub(super) boot_area: Option<&'a Path>,
}

pub(super) fn pulled_tree_to_disk(
    p: &PulledTree<'_>,
    prog: &mut super::output::Progress,
) -> Result<()> {
    prog.step(super::po::t("turning the tree into a disk"), "💽");
    let out = p.work.join("disk");
    std::fs::create_dir_all(&out)?;
    let log = p.work.join("disk.log");
    // The script writes the tree's own mode as the root directory's: the one
    // the image was built with. Put back after, so the tree can be removed.
    set_mode(p.tree, p.root_mode)?;
    let ran = ovl(
        &[],
        &[
            "sh",
            DISK_SH,
            &path(&log),
            &path(p.tree),
            &path(&out),
            p.size,
            p.fs_uuid,
            if p.firmware { "firmware" } else { "plain" },
            if p.device_nodes { "1" } else { "0" },
        ],
    );
    let _ = set_mode(p.tree, 0o755);
    ran.map_err(|e| {
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        let lines: Vec<&str> = text.lines().collect();
        let tail = lines[lines.len().saturating_sub(30)..].join("\n");
        Error::Invalid(format!("{e}\n{tail}"))
    })?;
    if let Some(area) = p.boot_area {
        super::vmimage_bootarea::write(area, &out.join("disk.raw"))?;
    }
    super::vmimage::run_tool(
        "qemu-img",
        &[
            "convert",
            "-O",
            "qcow2",
            &path(&out.join("disk.raw")),
            &path(p.disk),
        ],
    )?;
    let _ = std::fs::remove_dir_all(&out);
    prog.ok();
    let grub = p.firmware && p.boot_area.is_none();
    if !(grub || p.relabel) {
        return Ok(());
    }
    // As the build's appliance: grub, then `/etc/machine-id` back the way the
    // tree has it (virt-customize writes one first), and the relabel
    // [`super::vmimage::customize_args`] adds last. Never the network.
    let mut tail: Vec<CustomizeOp> = Vec::new();
    if grub {
        tail.push(super::vmfile_kernel::bootloader_op(p.cmdline));
    }
    let mut flat = Layers::default();
    flat.push(p.tree.to_path_buf());
    tail.extend(machine_id_back(&flat));
    let mut args = super::vmimage::customize_args(p.disk, &tail);
    args.push("--no-network".into());
    let argv: Vec<&str> = args.iter().map(String::as_str).collect();
    prog.step(
        &super::po::tf(
            "{n} steps inside the guest",
            &[("n", &(tail.len() + 1).to_string())],
        ),
        "🔧",
    );
    super::vmimage::run_tool("virt-customize", &argv)?;
    prog.ok();
    Ok(())
}

/// Puts grub's layer on top of the exported ones and names the boot area in
/// the v2 config ([`export_layers`] wrote both before the disk existed).
fn append_boot(
    out: &Path,
    packed: &PackedLayer,
    area: &super::vmimage_bootarea::BootArea,
) -> Result<()> {
    let inv = |e: serde_json::Error| Error::Invalid(e.to_string());
    let index_path = out.join(super::vmimage::LAYERS_INDEX);
    let config_path = out.join(super::vmimage::LAYERS_CONFIG);
    let mut index: Vec<PackedLayer> =
        serde_json::from_slice(&std::fs::read(&index_path)?).map_err(inv)?;
    let mut config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&config_path)?).map_err(inv)?;
    index.push(packed.clone());
    config["rootfs"]["diff_ids"]
        .as_array_mut()
        .ok_or_else(|| Error::Invalid("the v2 config has no rootfs.diff_ids".into()))?
        .push(serde_json::Value::String(packed.diff_id.clone()));
    config["delonix"]["boot_area"] = serde_json::to_value(area).map_err(inv)?;
    std::fs::write(&config_path, serde_json::to_vec(&config).map_err(inv)?)?;
    std::fs::write(&index_path, serde_json::to_vec_pretty(&index).map_err(inv)?)?;
    Ok(())
}

/// The `PATH` the builder's commands run with: the bootstrap script names its
/// tools by name, as it did in the cloud image.
const PATH_IN_BUILDER: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// [`CHROOT_SH`], called with the script's own arguments.
fn chroot_cmd() -> String {
    format!("{CHROOT_SH}\nin_chroot \"$1\" \"$2\" \"$3\" \"$4\"")
}

/// `chpasswd` for one account, as `virt-customize --password USER:password:P`.
fn chpasswd(user: &str, password: &str) -> String {
    format!(
        "printf '%s\\n' {} | chpasswd",
        super::remote::shell_quote(&format!("{user}:{password}"))
    )
}

fn is_secret(op: &CustomizeOp) -> bool {
    matches!(
        op,
        CustomizeOp::Password { .. } | CustomizeOp::RootPassword(_)
    )
}

/// The key text of a line: its commands as written, and for a copy where it
/// lands and the content of what it copies, never its host path (the same
/// file copied from another checkout is the same layer).
fn group_repr(ops: &[CustomizeOp]) -> Result<String> {
    let mut repr = String::new();
    for op in ops {
        match op {
            CustomizeOp::RunCommand(c) => {
                repr.push_str("RUN:");
                repr.push_str(c);
            }
            CustomizeOp::CopyIn(src, dir) => {
                let name = src
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let content = super::build::hash_path_content(src, &name, None)?;
                repr.push_str(&format!("COPY:{dir}:{name}:{content}"));
            }
            CustomizeOp::Password { .. } | CustomizeOp::RootPassword(_) => {
                unreachable!("a line with a password is never keyed")
            }
        }
        repr.push('\n');
    }
    Ok(repr)
}

/// Gives a new layer's upper the mode of the tree's root as the stack below
/// has it. overlayfs shows the root of the upper as the root of the tree, so a
/// fresh upper (`0755`) would hide the `0555` the rpm family's `filesystem`
/// package gave `/` in an earlier layer.
fn keep_root_mode(step: &StepDir, stack: &Layers) -> Result<()> {
    if let Some(top) = stack.top() {
        set_mode(&step.upper(), mode_of(top)?)?;
    }
    Ok(())
}

/// The step that puts `/etc/machine-id` back the way the tree left it, after
/// the appliance wrote one: emptied when it was empty, removed when it was
/// missing. Nothing when the tree holds an id (the recipe chose to keep one).
fn machine_id_back(tree: &Layers) -> Option<CustomizeOp> {
    let cmd = match tree_entry(tree, "etc/machine-id") {
        Some(m) if m.is_file() && m.len() == 0 => "truncate -s 0 /etc/machine-id",
        Some(_) => return None,
        None => "rm -f /etc/machine-id",
    };
    Some(CustomizeOp::RunCommand(cmd.into()))
}

/// What `rel` is in the tree `stack` makes, read from its directories
/// themselves, highest first: the first one that has it answers, and a
/// whiteout (a 0/0 character device) at it or at one of its parents means the
/// tree does not have it.
fn tree_entry(stack: &Layers, rel: &str) -> Option<std::fs::Metadata> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let parts: Vec<&str> = rel.split('/').collect();
    for dir in stack.dirs() {
        let mut at = dir.clone();
        for (i, part) in parts.iter().enumerate() {
            at.push(part);
            let Ok(m) = std::fs::symlink_metadata(&at) else {
                break;
            };
            if m.file_type().is_char_device() && m.rdev() == 0 {
                return None;
            }
            if i + 1 == parts.len() {
                return Some(m);
            }
        }
    }
    None
}

fn mode_of(p: &Path) -> Result<u32> {
    use std::os::unix::fs::PermissionsExt;
    Ok(std::fs::metadata(p)?.permissions().mode() & 0o7777)
}

fn set_mode(p: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

fn path(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// A tree operation in a child that mounts the overlays first (`__ovlrun`):
/// inside the build's user namespace rootless, and as this process's own
/// child as root, which needs no namespace to mount.
fn ovl(dirs: &[&Path], op: &[&str]) -> Result<()> {
    if runtime::is_rootless() {
        return layers::run_in(dirs, op);
    }
    let err = std::env::temp_dir().join(format!(
        "delonix-ovlrun-{}.err",
        delonix_node::generate_id()
    ));
    let exe = delonix_node::own_exe()?;
    let status = std::process::Command::new(exe)
        .arg("__ovlrun")
        .arg(&err)
        .arg(dirs.len().to_string())
        .args(dirs)
        .args(op)
        .status()?;
    let why = std::fs::read_to_string(&err).unwrap_or_default();
    let _ = std::fs::remove_file(&err);
    if status.success() {
        Ok(())
    } else if why.trim().is_empty() {
        Err(Error::Invalid(format!(
            "the tree's {} failed",
            op.first().copied().unwrap_or_default()
        )))
    } else {
        Err(Error::Invalid(why.trim().to_string()))
    }
}

/// The device nodes dracut puts in an initramfs, as a `newc` cpio archive
/// padded to 512 bytes: dracut's `mknod` is refused in a user namespace, and
/// these are written into the archive instead. It goes IN FRONT of the
/// initramfs, uncompressed at offset 0, which is the one place every kernel
/// reads an uncompressed archive from; the image's own archives follow it
/// unchanged, and a later one never removes what an earlier one created.
fn dracut_devnodes_cpio() -> Vec<u8> {
    // (name, mode, rdev major, rdev minor) — dracut's own `mknod -m`.
    const NODES: &[(&str, u32, u32, u32)] = &[
        ("dev", 0o040755, 0, 0),
        ("dev/console", 0o020600, 5, 1),
        ("dev/kmsg", 0o020644, 1, 11),
        ("dev/null", 0o020666, 1, 3),
        ("dev/random", 0o020666, 1, 8),
        ("dev/urandom", 0o020666, 1, 9),
    ];
    let mut out = Vec::new();
    let mut entry = |ino: u32, name: &str, mode: u32, major: u32, minor: u32, nlink: u32| {
        let namesize = name.len() as u32 + 1;
        out.extend_from_slice(
            format!(
                "070701{ino:08X}{mode:08X}{:08X}{:08X}{nlink:08X}{:08X}{:08X}{:08X}{:08X}{major:08X}{minor:08X}{namesize:08X}{:08X}",
                0, 0, 0, 0, 0, 0, 0
            )
            .as_bytes(),
        );
        out.extend_from_slice(name.as_bytes());
        out.push(0);
        while out.len() % 4 != 0 {
            out.push(0);
        }
    };
    for (i, (name, mode, major, minor)) in NODES.iter().enumerate() {
        let nlink = if mode & 0o170000 == 0o040000 { 2 } else { 1 };
        entry(i as u32 + 1, name, *mode, *major, *minor, nlink);
    }
    entry(0, "TRAILER!!!", 0, 0, 0, 1);
    while out.len() % 512 != 0 {
        out.push(0);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The build's `/run` has the `/run/lock` a booted system has, made right
    /// after the tmpfs that would hide it and before the command runs: the
    /// image's `/var/lock` points at it, and carbonio-message-dispatcher-ce,
    /// which ships `/var/lock/carbonio/…`, failed to unpack through the
    /// dangling link (2026-12-19).
    #[test]
    fn the_build_chroot_has_a_run_lock_like_a_booted_system() {
        let lines: Vec<&str> = CHROOT_SH.lines().map(str::trim).collect();
        let at = |needle: &str| {
            lines
                .iter()
                .position(|l| l.starts_with(needle))
                .unwrap_or_else(|| panic!("CHROOT_SH has no line starting {needle:?}"))
        };
        let run = at("mount -t tmpfs -o mode=0755,nosuid,nodev tmpfs \"$T/run\"");
        let lock = at("mkdir -m 1777 \"$T/run/lock\" || exit 90");
        let cmd = at("env -i PATH=\"$P\"");
        assert_eq!(
            lock,
            run + 1,
            "/run/lock is made right after /run is mounted"
        );
        assert!(lock < cmd, "/run/lock exists before the command runs");
    }

    /// A failed step's log outlives the build's work directory, which goes
    /// on every exit; on success the stage's logs and their empty parent go.
    #[test]
    fn a_failed_steps_log_outlives_the_work_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("delonix-vmfile-42");
        let logs = logs_dir(&work, "stage-1");
        assert_eq!(
            logs,
            tmp.path()
                .join("delonix-vmfile-42-logs")
                .join("stage-1-tree-logs")
        );
        assert!(
            !logs.starts_with(&work),
            "{} is inside {}",
            logs.display(),
            work.display()
        );
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(logs.join("step-6.log"), "dpkg: error").unwrap();
        std::fs::remove_dir_all(&work).unwrap();
        assert_eq!(
            std::fs::read_to_string(logs.join("step-6.log")).unwrap(),
            "dpkg: error"
        );
    }

    /// The config names the same device nodes the disk gets: a pull that
    /// wrote others would make a different disk from the same layers.
    #[test]
    fn the_config_names_the_device_nodes_disk_sh_writes() {
        let list = DISK_SH
            .lines()
            .find(|l| l.trim_start().starts_with("for n in console:"))
            .expect("DISK_SH lists its nodes");
        let written: Vec<&str> = list
            .split_once(" in ")
            .unwrap()
            .1
            .trim_end_matches("; do")
            .split_whitespace()
            .collect();
        assert_eq!(written, DEVICE_NODES);
    }

    /// The v2 config says how the layers become this disk (ADR-0126 D1).
    #[test]
    fn the_v2_config_carries_what_turns_the_tree_into_the_disk() {
        let c = LayeredConfig {
            size: "4G",
            fs_uuid: "11111111-2222-4333-8444-555555555555",
            root_mode: 0o40755,
            boot: "firmware",
            cmdline: Some("quiet"),
            family: "apt",
            device_nodes: true,
            relabel: false,
        };
        let j = c.json(&["sha256:a".into(), "sha256:b".into()]);
        assert_eq!(
            j["rootfs"]["diff_ids"],
            serde_json::json!(["sha256:a", "sha256:b"])
        );
        let d = &j["delonix"];
        assert_eq!(d["format"], "vmimage.v2");
        assert_eq!(d["filesystem"], "ext4");
        assert_eq!(d["size"], "4G");
        assert_eq!(d["fs_uuid"], "11111111-2222-4333-8444-555555555555");
        assert_eq!(
            d["root_mode"], "755",
            "the type bits are not part of the mode"
        );
        assert_eq!(d["boot"], "firmware");
        assert_eq!(d["cmdline"], "quiet");
        assert_eq!(
            d["device_nodes"].as_array().unwrap().len(),
            DEVICE_NODES.len()
        );
        let rpm = LayeredConfig {
            family: "dnf",
            device_nodes: false,
            relabel: true,
            cmdline: None,
            ..c
        }
        .json(&[]);
        assert_eq!(rpm["delonix"]["device_nodes"], serde_json::json!([]));
        assert_eq!(rpm["delonix"]["relabel"], true);
        assert!(rpm["delonix"]["cmdline"].is_null());
    }

    /// Bottom first, named by digest, a cache entry's blob linked rather than
    /// packed again, and the index and config beside them.
    #[test]
    fn exported_layers_go_bottom_first_named_by_digest() {
        let tmp = tempfile::tempdir().unwrap();
        // A committed cache entry (the base) and a step's own upper (the top).
        let entry = tmp.path().join("cache").join("abc");
        let base = entry.join("diff");
        std::fs::create_dir_all(base.join("etc")).unwrap();
        std::fs::write(base.join("etc/os-release"), b"ID=ubuntu").unwrap();
        std::fs::write(entry.join("committed"), b"").unwrap();
        let top = tmp.path().join("step").join("upper");
        std::fs::create_dir_all(top.join("etc")).unwrap();
        std::fs::write(top.join("etc/hostname"), b"localhost").unwrap();
        let mut tree = Layers::default();
        tree.push(base.clone());
        tree.push(top.clone());
        assert!(layers::is_entry_diff(&base) && !layers::is_entry_diff(&top));
        let out = tmp.path().join("out");
        let c = LayeredConfig {
            size: "4G",
            fs_uuid: "u",
            root_mode: 0o755,
            boot: "plain",
            cmdline: None,
            family: "apt",
            device_nodes: true,
            relabel: false,
        };
        let packs = std::cell::Cell::new(0);
        let pack = |u: &Path, o: &Path| -> Result<PackedLayer> {
            packs.set(packs.get() + 1);
            delonix_oci::upper_layer::pack_upper(u, o).map_err(Into::into)
        };
        let entry_layer = |d: &Path| -> Result<(PathBuf, PackedLayer)> {
            let blob = d.parent().unwrap().join("layer.tar.gz");
            let p = delonix_oci::upper_layer::pack_upper(d, &blob)?;
            Ok((blob, p))
        };
        export_layers_with(&tree, &out, &c, None, entry_layer, pack).unwrap();
        assert_eq!(packs.get(), 1, "only the step's own upper is packed here");
        let index: Vec<delonix_oci::upper_layer::PackedLayer> = serde_json::from_slice(
            &std::fs::read(out.join(super::super::vmimage::LAYERS_INDEX)).unwrap(),
        )
        .unwrap();
        assert_eq!(index.len(), 2);
        // Bottom first: the base's layer, then the step's.
        let names = |p: &PackedLayer| {
            let f = out.join(format!("{}.tar.gz", p.digest.trim_start_matches("sha256:")));
            let mut a = tar::Archive::new(flate2::read::GzDecoder::new(
                std::fs::File::open(f).unwrap(),
            ));
            a.entries()
                .unwrap()
                .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&index[0]), ["etc", "etc/os-release"]);
        assert_eq!(names(&index[1]), ["etc", "etc/hostname"]);
        for p in &index {
            let f = out.join(format!("{}.tar.gz", p.digest.trim_start_matches("sha256:")));
            assert_eq!(std::fs::metadata(&f).unwrap().len(), p.size);
        }
        assert!(
            entry.join("layer.tar.gz").exists(),
            "the entry keeps its packed layer"
        );
        let cfg: serde_json::Value = serde_json::from_slice(
            &std::fs::read(out.join(super::super::vmimage::LAYERS_CONFIG)).unwrap(),
        )
        .unwrap();
        assert_eq!(cfg["rootfs"]["diff_ids"][0], index[0].diff_id.as_str());
    }

    /// A base's `.layers` directory as a pull or a `--layered` build leaves
    /// it: one packed layer, its index and its v2 config, and the image's
    /// record beside the disk.
    fn base_in_store(dir: &Path, boot: &str, distro: Option<&str>) -> PathBuf {
        let upper = dir.join("upper");
        std::fs::create_dir_all(upper.join("etc")).unwrap();
        std::fs::write(upper.join("etc/os-release"), b"ID=ubuntu").unwrap();
        let layers = dir.join("base.layers");
        std::fs::create_dir_all(&layers).unwrap();
        let tmp = layers.join(".p.tar.gz");
        let p = delonix_oci::upper_layer::pack_upper(&upper, &tmp).unwrap();
        std::fs::rename(&tmp, layers.join(layer_file(&p))).unwrap();
        std::fs::write(
            layers.join(super::super::vmimage::LAYERS_INDEX),
            serde_json::to_vec(&[&p]).unwrap(),
        )
        .unwrap();
        let config = LayeredConfig {
            size: "10G",
            fs_uuid: "0f0e0d0c-0b0a-4900-8000-000000000001",
            root_mode: 0o755,
            boot,
            cmdline: Some("quiet"),
            family: "apt",
            device_nodes: true,
            relabel: false,
        }
        .json(std::slice::from_ref(&p.diff_id));
        std::fs::write(
            layers.join(super::super::vmimage::LAYERS_CONFIG),
            serde_json::to_vec(&config).unwrap(),
        )
        .unwrap();
        let qcow2 = dir.join("base.qcow2");
        std::fs::write(&qcow2, b"disk").unwrap();
        let mut meta = serde_json::json!({
            "name": "delonix-vm-base:ubuntu-24.04",
            "tag": "t",
            "digest": "d",
            "size": 4,
            "created_unix": 0,
        });
        if let Some(d) = distro {
            meta["distro"] = serde_json::json!(d);
        }
        std::fs::write(dir.join("base.json"), serde_json::to_vec(&meta).unwrap()).unwrap();
        qcow2
    }

    /// What a derived image takes from its base: the layers as published,
    /// the release its distro names, and its disk's facts. A single disk is
    /// no layered base; a base that boots directly, one of a release this
    /// engine does not know, and one whose layers are not whole are refused.
    #[test]
    fn a_layered_base_is_read_from_the_store_and_refused_when_unfit() {
        let tmp = tempfile::tempdir().unwrap();
        let qcow2 = base_in_store(tmp.path(), "firmware", Some("ubuntu/24.04"));
        let b = layered_base(&qcow2).unwrap().unwrap();
        assert_eq!(b.name, "delonix-vm-base:ubuntu-24.04");
        assert_eq!(b.release.reference, "ubuntu:24.04");
        assert_eq!(b.layers.len(), 1);
        assert!(b.facts.firmware && !b.facts.direct);
        assert_eq!(b.facts.size, "10G");
        assert_eq!(b.facts.cmdline.as_deref(), Some("quiet"));

        let single = tempfile::tempdir().unwrap();
        let disk = single.path().join("only.qcow2");
        std::fs::write(&disk, b"disk").unwrap();
        assert!(layered_base(&disk).unwrap().is_none(), "a single disk");

        let direct = tempfile::tempdir().unwrap();
        let e = layered_base(&base_in_store(
            direct.path(),
            "direct",
            Some("ubuntu/24.04"),
        ))
        .unwrap_err()
        .to_string();
        assert!(e.contains("boots directly"), "{e}");

        let unknown = tempfile::tempdir().unwrap();
        let e = layered_base(&base_in_store(
            unknown.path(),
            "firmware",
            Some("arch/rolling"),
        ))
        .unwrap_err()
        .to_string();
        assert!(e.contains("arch/rolling"), "{e}");

        // The golden recipe's record: `ubuntu`, and the release beside it.
        // Without the release it names none, and is refused.
        let golden = tempfile::tempdir().unwrap();
        let q = base_in_store(golden.path(), "firmware", Some("ubuntu"));
        let meta = q.with_extension("json");
        let mut m: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&meta).unwrap()).unwrap();
        let e = layered_base(&q).unwrap_err().to_string();
        assert!(e.contains("(ubuntu)"), "{e}");
        m["ubuntu_release"] = serde_json::json!("24.04");
        std::fs::write(&meta, serde_json::to_vec(&m).unwrap()).unwrap();
        let b = layered_base(&q).unwrap().unwrap();
        assert_eq!(b.release.reference, "ubuntu:24.04");

        let cut = tempfile::tempdir().unwrap();
        let q = base_in_store(cut.path(), "firmware", Some("ubuntu/24.04"));
        let blob = std::fs::read_dir(q.with_extension("layers"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.to_string_lossy().ends_with(".tar.gz"))
            .unwrap();
        std::fs::write(&blob, b"short").unwrap();
        let e = layered_base(&q).unwrap_err().to_string();
        assert!(e.contains("not whole"), "{e}");
    }

    /// On a base, the bottom of the tree goes out as the base's own blobs,
    /// under the digests it was published with, and is not packed again: the
    /// image publishes the base's layers and then its own.
    #[test]
    fn a_derived_image_exports_the_bases_layers_as_they_are_then_its_own() {
        let tmp = tempfile::tempdir().unwrap();
        let qcow2 = base_in_store(tmp.path(), "firmware", Some("ubuntu/24.04"));
        let base = layered_base(&qcow2).unwrap().unwrap();
        // The base applied into a cache entry, and a step of the derived
        // recipe on top.
        let entry = tmp.path().join("cache").join("base");
        let applied = entry.join("diff");
        std::fs::create_dir_all(applied.join("etc")).unwrap();
        std::fs::write(applied.join("etc/os-release"), b"ID=ubuntu").unwrap();
        std::fs::write(entry.join("committed"), b"").unwrap();
        let top = tmp.path().join("step").join("upper");
        std::fs::create_dir_all(top.join("srv")).unwrap();
        std::fs::write(top.join("srv/app"), b"glpi").unwrap();
        let mut tree = Layers::default();
        tree.push(applied);
        tree.push(top);
        let out = tmp.path().join("out");
        let c = LayeredConfig {
            size: "20G",
            fs_uuid: "u",
            root_mode: 0o755,
            boot: "firmware",
            cmdline: None,
            family: "apt",
            device_nodes: true,
            relabel: false,
        };
        let entry_layer = |_: &Path| -> Result<(PathBuf, PackedLayer)> {
            panic!("the base's entry is not packed again")
        };
        let pack = |u: &Path, o: &Path| -> Result<PackedLayer> {
            delonix_oci::upper_layer::pack_upper(u, o).map_err(Into::into)
        };
        export_layers_with(&tree, &out, &c, Some(&base), entry_layer, pack).unwrap();
        let index: Vec<PackedLayer> = serde_json::from_slice(
            &std::fs::read(out.join(super::super::vmimage::LAYERS_INDEX)).unwrap(),
        )
        .unwrap();
        assert_eq!(index.len(), 2);
        assert_eq!(index[0], base.layers[0], "the base's layer, as published");
        assert_eq!(
            std::fs::read(out.join(layer_file(&index[0]))).unwrap(),
            std::fs::read(base.dir.join(layer_file(&base.layers[0]))).unwrap()
        );
        assert_ne!(index[1].digest, index[0].digest);
        let cfg: serde_json::Value = serde_json::from_slice(
            &std::fs::read(out.join(super::super::vmimage::LAYERS_CONFIG)).unwrap(),
        )
        .unwrap();
        assert_eq!(
            cfg["rootfs"]["diff_ids"][0],
            base.facts.diff_ids[0].as_str()
        );
        assert_eq!(cfg["rootfs"]["diff_ids"][1], index[1].diff_id.as_str());
    }

    /// The machine-id goes back the way the tree left it: the highest layer
    /// answers, a whiteout hides a lower one, and an id the recipe kept stays.
    #[test]
    fn machine_id_goes_back_the_way_the_tree_left_it() {
        let low = tempfile::tempdir().unwrap();
        let high = tempfile::tempdir().unwrap();
        let write = |d: &Path, body: &str| {
            std::fs::create_dir_all(d.join("etc")).unwrap();
            std::fs::write(d.join("etc/machine-id"), body).unwrap();
        };
        let stack = |dirs: &[&Path]| {
            let mut l = Layers::default();
            for d in dirs.iter().rev() {
                l.push(d.to_path_buf());
            }
            l
        };
        let cmd = |l: &Layers| match machine_id_back(l) {
            Some(CustomizeOp::RunCommand(c)) => Some(c),
            _ => None,
        };

        // Missing everywhere: removed.
        assert_eq!(
            cmd(&stack(&[high.path(), low.path()])).as_deref(),
            Some("rm -f /etc/machine-id")
        );
        // An id low, emptied high: the high layer answers.
        write(low.path(), "a4a3fed4291c4aeebe979ec763cbfec1\n");
        write(high.path(), "");
        assert_eq!(
            cmd(&stack(&[high.path(), low.path()])).as_deref(),
            Some("truncate -s 0 /etc/machine-id")
        );
        // Only the id: the recipe kept it, nothing to do.
        assert_eq!(cmd(&stack(&[low.path()])), None);

        // A whiteout over the id (unprivileged since Linux 5.8): missing.
        std::fs::remove_file(high.path().join("etc/machine-id")).unwrap();
        let made = std::process::Command::new("mknod")
            .arg(high.path().join("etc/machine-id"))
            .args(["c", "0", "0"])
            .status()
            .is_ok_and(|s| s.success());
        if made {
            assert_eq!(
                cmd(&stack(&[high.path(), low.path()])).as_deref(),
                Some("rm -f /etc/machine-id")
            );
        }
    }

    /// The archive is what the kernel reads: `newc` magic, every node with its
    /// type and numbers, a trailer, and a length the next archive can start
    /// after without a gap the kernel would misread.
    #[test]
    fn devnodes_cpio_is_a_newc_archive_of_dracuts_nodes() {
        let a = dracut_devnodes_cpio();
        assert_eq!(a.len() % 512, 0);
        assert!(a.starts_with(b"070701"));
        let text = String::from_utf8_lossy(&a);
        for n in [
            "dev/console",
            "dev/kmsg",
            "dev/null",
            "dev/random",
            "dev/urandom",
            "TRAILER!!!",
        ] {
            assert!(text.contains(&format!("{n}\0")), "{n} missing");
        }
        // `dev/null`: a character device 1:3, mode 0666.
        let at = text.find("dev/null\0").unwrap();
        let header = &text[at - 110..at];
        assert_eq!(&header[14..22], "000021B6", "mode of /dev/null: {header}");
        assert_eq!(&header[78..86], "00000001", "rdevmajor: {header}");
        assert_eq!(&header[86..94], "00000003", "rdevminor: {header}");
    }

    /// The host's `cpio` reads it back as the same five nodes and the directory.
    #[test]
    fn devnodes_cpio_reads_back_with_cpio() {
        if std::process::Command::new("cpio")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        use std::io::Write;
        let mut child = std::process::Command::new("cpio")
            .args(["-t", "-v", "--quiet"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&dracut_devnodes_cpio())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        let listing = String::from_utf8_lossy(&out.stdout);
        assert!(
            listing
                .lines()
                .any(|l| l.starts_with("crw-rw-rw-") && l.ends_with("dev/null")),
            "{listing}"
        );
        assert!(
            listing
                .lines()
                .any(|l| l.starts_with("crw-------") && l.ends_with("dev/console")),
            "{listing}"
        );
        assert_eq!(listing.lines().count(), 6, "{listing}");
    }

    /// A line's key never holds a host path, and does hold what it copies.
    #[test]
    fn group_repr_keys_a_copy_by_content_not_by_host_path() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        for d in [a.path(), b.path()] {
            std::fs::write(d.join("smb.conf"), "[global]\n").unwrap();
        }
        let op = |d: &Path| vec![CustomizeOp::CopyIn(d.join("smb.conf"), "/etc/samba".into())];
        let ra = group_repr(&op(a.path())).unwrap();
        assert_eq!(ra, group_repr(&op(b.path())).unwrap());
        assert!(!ra.contains(&a.path().to_string_lossy().to_string()));
        std::fs::write(b.path().join("smb.conf"), "[global]\nchanged\n").unwrap();
        assert_ne!(ra, group_repr(&op(b.path())).unwrap());
    }

    /// The finish takes the build host's resolver configuration out of the
    /// tree: the copy systemd-resolved's postinst saves of the `resolv.conf`
    /// the bootstrapper brought in. The image's own `resolv.conf` stays.
    #[test]
    fn finish_sh_takes_the_build_hosts_resolver_out() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path();
        std::fs::create_dir_all(t.join("etc")).unwrap();
        std::fs::write(
            t.join("etc/fstab"),
            format!("UUID={PLACEHOLDER_UUID} / ext4 defaults 0 1\n"),
        )
        .unwrap();
        let bak = t.join("etc/.resolv.conf.systemd-resolved.bak");
        std::fs::write(&bak, "nameserver 10.0.0.53\nsearch build-host.example\n").unwrap();
        std::os::unix::fs::symlink(
            "../run/systemd/resolve/stub-resolv.conf",
            t.join("etc/resolv.conf"),
        )
        .unwrap();
        let uuid = "5f0c7a1e-0000-4000-8000-000000000002";
        let st = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(FINISH_SH)
            .arg("t")
            .args([path(t).as_str(), uuid, PLACEHOLDER_UUID, "0", ""])
            .status()
            .unwrap();
        assert!(st.success());
        assert!(
            !bak.exists() && bak.symlink_metadata().is_err(),
            "the build host's resolver is still in the tree"
        );
        assert_eq!(
            std::fs::read_link(t.join("etc/resolv.conf")).unwrap(),
            Path::new("../run/systemd/resolve/stub-resolv.conf")
        );
        let fstab = std::fs::read_to_string(t.join("etc/fstab")).unwrap();
        assert!(fstab.starts_with(&format!("UUID={uuid} ")), "{fstab}");
    }

    /// The tree becomes a GPT disk whose root partition is an ext4 with the
    /// UUID given, the tree's files, the root directory's mode and the static
    /// device nodes, read back with `debugfs`. Skipped on a host without
    /// e2fsprogs or sfdisk.
    #[test]
    fn disk_sh_makes_the_filesystem_with_the_root_mode_and_the_nodes() {
        let sbin = |b: &str| {
            ["/usr/sbin", "/sbin"]
                .iter()
                .any(|d| Path::new(d).join(b).exists())
        };
        if !["mkfs.ext4", "debugfs", "sfdisk"].iter().all(|b| sbin(b)) {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let tree = tmp.path().join("tree");
        std::fs::create_dir_all(tree.join("dev")).unwrap();
        std::fs::create_dir_all(tree.join("etc")).unwrap();
        std::fs::write(tree.join("etc/hostname"), "samba\n").unwrap();
        std::fs::set_permissions(&tree, std::fs::Permissions::from_mode(0o555)).unwrap();
        let out = tmp.path().join("out");
        std::fs::create_dir_all(&out).unwrap();
        let uuid = "5f0c7a1e-0000-4000-8000-000000000001";
        let st = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(DISK_SH)
            .arg("t")
            .args([path(&tree).as_str(), &path(&out), "64M", uuid, "plain", "1"])
            .status()
            .unwrap();
        std::fs::set_permissions(&tree, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(st.success());
        let raw = out.join("disk.raw");
        assert_eq!(std::fs::metadata(&raw).unwrap().len(), 64 << 20);
        // The root partition starts at sector 2048, as `part-disk` put it.
        let part = out.join("p.ext4");
        let dd = std::process::Command::new("dd")
            .args([
                &format!("if={}", raw.display()),
                &format!("of={}", part.display()),
                "bs=512",
                "skip=2048",
                "status=none",
            ])
            .status()
            .unwrap();
        assert!(dd.success());
        let dbg = |req: &str| {
            let o = std::process::Command::new("/usr/sbin/debugfs")
                .args(["-R", req, &path(&part)])
                .output()
                .unwrap();
            String::from_utf8_lossy(&o.stdout).into_owned()
        };
        let sb = std::process::Command::new("/usr/sbin/dumpe2fs")
            .args(["-h", &path(&part)])
            .output()
            .unwrap();
        let sb = String::from_utf8_lossy(&sb.stdout);
        assert!(sb.contains(uuid), "{sb}");
        assert!(dbg("stat <2>").contains("Mode:  0555"), "root mode");
        assert!(dbg("cat /etc/hostname").contains("samba"));
        let null = dbg("stat /dev/null");
        assert!(null.contains("character special"), "{null}");
        assert!(null.contains("Mode:  0666"), "{null}");
        assert!(null.contains("01:03"), "{null}");
        assert!(dbg("stat /dev/console").contains("05:01"));
        // Nothing named with a slash in the root directory.
        assert!(!dbg("ls /").contains("/dev/"), "{}", dbg("ls /"));
    }

    /// The placeholder is a well-formed UUID, so a recipe check on `/etc/fstab`
    /// in the cached layer reads like the real thing, and never the build's.
    #[test]
    fn placeholder_uuid_is_well_formed() {
        assert_eq!(PLACEHOLDER_UUID.len(), 36);
        assert_eq!(PLACEHOLDER_UUID.matches('-').count(), 4);
    }
}
