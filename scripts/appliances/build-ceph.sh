#!/bin/bash
# Build the Ceph object-storage image: a one-host MicroCeph cluster with RGW, on
# top of an Ubuntu 24.04 base built from an empty disk (scratch-base.sh).
#
#   build-ceph.sh
#
# Same shape as build-wazuh.sh, and for the same reason. A Ceph cluster's
# identity is its fsid and its monitor keyring; `radosgw-admin` authenticates as
# `client.admin` from a keyring this cluster generates. A golden image that
# baked any of that would hand every clone the same cluster and the same admin
# key, so the packages go in here and `ceph-first-boot` (embedded below)
# bootstraps the cluster on the VM the first time it boots.
#
# Why MicroCeph and not cephadm: ADR-0081 built the whole Ceph provider —
# RBD, CephFS, RADOS and RGW — against a one-node MicroCeph, and
# reports/ceph-live/cluster-access.md records what was proven against it. The
# version pinned below is the one that evidence covers. cephadm would pull a
# ~1.3 GiB container image and run the cluster under podman inside the VM; the
# snap is one squashfs and the daemons are systemd units.
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
OUT=${OUT_DIR:-$(pwd)}
CACHE=${MEDIA_CACHE:-$HERE/.media}

# Pinned. Read off api.snapcraft.io on 2026-12-16, not remembered:
#   * squid/stable is microceph 19.2.3+snapc58b401554, revision 2136,
#     released 2026-10-30 — Ceph 19.2.3, which is the release ADR-0081's
#     evidence was gathered against.
#   * tentacle/stable (Ceph 20.2.1, rev 1904) is newer and is NOT what the
#     provider's live evidence covers; set MICROCEPH_CHANNEL/REVISION to use it.
#   * The install is BY REVISION, so the build is reproducible, and refreshes
#     are held: reports/ceph-live/cluster-access.md records an auto-refresh
#     tearing a cluster down mid-bootstrap.
MICROCEPH_CHANNEL=${MICROCEPH_CHANNEL:-squid/stable}
MICROCEPH_REVISION=${MICROCEPH_REVISION:-2136}
# What `ceph --version` must report inside the finished image. The build fails
# if the snap that installed does not match: a pin nobody checks is a comment.
CEPH_RELEASE=${CEPH_RELEASE:-19.2.3}
# Empty: take whatever noble-updates has, and fail the build if it is not
# CEPH_RELEASE. Set it to hold the apt tools back when the archive moves on
# (19.2.3-0ubuntu0.24.04.3 is what noble-updates carried on 2026-12-16).
CEPH_APT_VERSION=${CEPH_APT_VERSION:-}
# Bumped when the image changes without any pinned version changing.
IMAGE_REV=${IMAGE_REV:-1}

# The OSD layout of the DEPLOYED cluster, baked as the first boot's default.
# Loop files, not block devices: a one-host demonstration cluster has no spare
# disks. An operator who has them passes CEPH_OSD_DEVICES through cloud-init
# and these are ignored (see images/ceph/README.md).
OSD_LOOP_COUNT=${OSD_LOOP_COUNT:-3}
OSD_LOOP_SIZE_GB=${OSD_LOOP_SIZE_GB:-8}

BASE_DISTRO=ubuntu
UBUNTU_VER=24.04

# Room for the snap, three 8 GiB OSD files and the monitor's own store, with
# enough left that Ceph's `mon_data_avail_warn` never fires on a fresh cluster.
DISK_GB=${DISK_GB:-60}
MEM=${MEM:-6144}
SMP=${SMP:-4}
BUILD_TIMEOUT=${BUILD_TIMEOUT:-1800}

SLUG="ceph$CEPH_RELEASE-r$IMAGE_REV"
RAW="$OUT/$SLUG.raw.qcow2"
FINAL="$OUT/$SLUG.qcow2"
LOG="$OUT/$SLUG-build.log"
SEED="$HERE/.$SLUG-seed.iso"
BASE_IMG="scratch-ubuntu-$UBUNTU_VER.qcow2"

echo "############ Ceph $CEPH_RELEASE (microceph $MICROCEPH_CHANNEL rev $MICROCEPH_REVISION) on $BASE_DISTRO $UBUNTU_VER"

# --------------------------------------------------------------------------
#  The base image: built from an empty disk (ADR-0110), not downloaded
# --------------------------------------------------------------------------
"$HERE/scratch-base.sh" "ubuntu:$UBUNTU_VER" "$CACHE/$BASE_IMG"

# --------------------------------------------------------------------------
#  The seed
# --------------------------------------------------------------------------
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
FIRST_BOOT_B64=$(base64 -w0 "$HERE/ceph-first-boot")
sed -e "s|@MICROCEPH_CHANNEL@|$MICROCEPH_CHANNEL|g" \
    -e "s/@MICROCEPH_REVISION@/$MICROCEPH_REVISION/g" \
    -e "s/@CEPH_RELEASE@/$CEPH_RELEASE/g" \
    -e "s|@CEPH_APT_VERSION@|$CEPH_APT_VERSION|g" \
    -e "s/@OSD_LOOP_COUNT@/$OSD_LOOP_COUNT/g" \
    -e "s/@OSD_LOOP_SIZE_GB@/$OSD_LOOP_SIZE_GB/g" \
    -e "s|@FIRST_BOOT_B64@|$FIRST_BOOT_B64|g" \
    -e "s/@IMAGE_REV@/$IMAGE_REV/g" \
    "$HERE/ceph-build.yaml" > "$TMP/user-data"
cat > "$TMP/meta-data" <<META
instance-id: delonix-cephbuild-$CEPH_RELEASE-$$
local-hostname: ceph-build
META
cloud-localds "$SEED" "$TMP/user-data" "$TMP/meta-data"

# --------------------------------------------------------------------------
#  Build
# --------------------------------------------------------------------------
rm -f "$RAW" "$LOG"
cp --reflink=auto "$CACHE/$BASE_IMG" "$RAW"
qemu-img resize "$RAW" "${DISK_GB}G" >/dev/null

if [ -w /dev/kvm ]; then
  ACCEL=(-enable-kvm -cpu host)
else
  echo "==> /dev/kvm not available: falling back to TCG (slow)"
  ACCEL=(-cpu max)
fi

echo "==> building (headless, serial log: $LOG)"
timeout "$BUILD_TIMEOUT" qemu-system-x86_64 \
  "${ACCEL[@]}" -m "$MEM" -smp "$SMP" \
  -drive file="$RAW",if=virtio,format=qcow2,cache=unsafe \
  -drive file="$SEED",if=virtio,format=raw,readonly=on \
  -netdev user,id=n0 -device virtio-net-pci,netdev=n0 \
  -display none -serial "file:$LOG" -no-reboot || true

if grep -aq "DELONIX-CEPH-BUILD-OK" "$LOG"; then
  echo "==> guest reported success"
elif grep -aq "DELONIX-CEPH-BUILD-FAIL" "$LOG"; then
  echo "!! the build script failed inside the guest. Its own last lines:"
  sed -n '/DELONIX-CEPH-BUILD-FAIL/,$p' "$LOG" | tr -d '\r' | head -60
  exit 1
else
  echo "!! no marker on the console -- the guest never finished (timeout, panic," >&2
  echo "   or cloud-init never ran). Last lines of $LOG:" >&2
  tail -40 "$LOG" | tr -d '\r' >&2
  exit 1
fi

# --------------------------------------------------------------------------
#  Read back what is actually inside
# --------------------------------------------------------------------------
export LIBGUESTFS_BACKEND=${LIBGUESTFS_BACKEND:-direct}
# Ubuntu installs /boot/vmlinuz-* as 0600, and supermin (which every libguestfs
# tool below needs) copies the host kernel into its appliance -- so as a normal
# user it dies with "Permission denied". Chmod-ing /boot would lower a host
# boundary, which is not this script's call; use the newest kernel that IS
# readable instead. Only when the caller has not chosen one.
if [ -z "${SUPERMIN_KERNEL:-}" ] && [ ! -r "/boot/vmlinuz-$(uname -r)" ]; then
  for k in $(ls -1r /boot/vmlinuz-* 2>/dev/null); do
    v=${k#/boot/vmlinuz-}
    if [ -r "$k" ] && [ -d "/lib/modules/$v" ]; then
      export SUPERMIN_KERNEL=$k SUPERMIN_MODULES=/lib/modules/$v
      echo "==> libguestfs: running kernel not readable, using $v"
      break
    fi
  done
fi
echo "==> what the image carries:"
if ! virt-cat -a "$RAW" /etc/delonix/ceph-image.json; then
  echo "!! /etc/delonix/ceph-image.json is not in the image -- the build" >&2
  echo "   marked success without leaving its own record. Refusing to publish." >&2
  exit 1
fi
# A cluster identity in a golden image is the defect this whole script is shaped
# around; refuse to publish one rather than leave it to verify-ceph.sh.
# A POSITIVE test: `virt-cat` succeeding is the file existing. Listing the
# parent directory instead would pass whenever that directory is absent or is a
# symlink virt-ls will not follow -- a check that cannot fail is not one.
for f in /var/snap/microceph/current/conf/ceph.conf \
         /var/snap/microceph/current/conf/ceph.client.admin.keyring \
         /etc/ceph/ceph.conf /etc/ceph/ceph.client.admin.keyring; do
  if virt-cat -a "$RAW" "$f" >/dev/null 2>&1; then
    echo "!! the image carries $f -- every clone would share this cluster's identity." >&2
    exit 1
  fi
done
echo "==> no cluster identity in the image: none of ceph.conf or the admin keyring"
echo "    can be read out of it, under /etc/ceph or under the snap's own tree"

# --------------------------------------------------------------------------
#  Finish
# --------------------------------------------------------------------------
echo "==> sparsifying"
virt-sparsify --in-place "$RAW"
echo "==> compressing"
rm -f "$FINAL"
qemu-img convert -O qcow2 -c -o compression_type=zstd "$RAW" "$FINAL"
rm -f "$RAW" "$SEED"
ls -lh "$FINAL"
qemu-img info "$FINAL" | grep -E "virtual size|disk size|compression"

echo
echo "Register it with:"
echo "  delonix vm image import $FINAL -t ceph:$CEPH_RELEASE-r$IMAGE_REV \\"
echo "      --distro ubuntu --release $UBUNTU_VER \\"
echo "      --default-vcpus 4 --default-memory 8G"
echo
echo "Publish it with:"
echo "  delonix vm image push ceph:$CEPH_RELEASE-r$IMAGE_REV \\"
echo "      ghcr.io/ngolacloud/delonix-vm-appliances:ceph-$CEPH_RELEASE-r$IMAGE_REV"
echo
echo "PROVEN by this script: microceph installed at the pinned revision, the Ceph"
echo "  release inside the image is $CEPH_RELEASE, the guest's own script ran to the"
echo "  end, /etc/delonix/ceph-image.json was read back out of the finished disk, and"
echo "  the disk carries NO ceph.conf and NO admin keyring."
echo "NOT PROVEN by this script: that the cluster comes up and serves S3 -- that is"
echo "  verify-ceph.sh's job, against a booted clone, because the cluster is"
echo "  bootstrapped at first boot."
