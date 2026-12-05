#!/bin/bash
# Build the Wazuh (SIEM / XDR) all-in-one image: manager + indexer + dashboard +
# filebeat on one host, on top of an Ubuntu 24.04 base built from an empty disk (scratch-base.sh).
#
#   build-wazuh.sh
#
# Same shape as build-monitoring.sh. What differs is what the image does NOT
# contain: no certificate, no password, no agent-enrolment secret. Wazuh's own
# installer generates a private CA and a set of passwords, and a golden image
# that baked them would hand every clone the same CA and the same admin login --
# for a security product that is the wrong default. The packages and the vendor's
# helper assets are installed here; `wazuh-first-boot` (embedded below) generates
# the secrets on the VM the first time it boots.
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
OUT=${OUT_DIR:-$(pwd)}
CACHE=${MEDIA_CACHE:-$HERE/.media}

# Pinned. Read off packages.wazuh.com on 2026-12-05, not remembered:
#   * 4.14.11 is the newest non-prerelease 4.x (4.14.12 is an rc, 5.0.0 an rc).
#     wazuh-manager, wazuh-indexer and wazuh-dashboard all publish 4.14.11-1.
#   * packages.wazuh.com/4.14/ serves the tools of the newest 4.14.x, and the
#     vendor republishes them in place: 4.14.11 (2026-11-25) changed the certs
#     and passwords tools, so the packages move with them.
#   * filebeat 7.10.2-2 is what the Wazuh repository ships for the indexer link.
#   * The helper assets below are the vendor's own, from packages.wazuh.com/4.14
#     (and the alerts template from the v4.14.11 tag); each is checked by sha256.
WAZUH_VERSION=${WAZUH_VERSION:-4.14.11-1}
FILEBEAT_VERSION=${FILEBEAT_VERSION:-7.10.2-2}
WAZUH_KEY_FPR=${WAZUH_KEY_FPR:-0DCFCA5547B19D2A6099506096B3EE5F29111145}
CERTS_TOOL_SHA256=${CERTS_TOOL_SHA256:-5c3135baaef34ca25a9f0fa631e65312871934533fd061442d50d9d70f23b759}
PASSWORDS_TOOL_SHA256=${PASSWORDS_TOOL_SHA256:-1f95c33a4d59e9a9b74c181bb2261cefe2eb62f5dc6a272c552fa771035149d5}
FILEBEAT_YML_SHA256=${FILEBEAT_YML_SHA256:-233c82cdbec2a159ac33a8e5faff4adf7517add92d4f927b33ff4fbd3fcbde37}
ALERTS_TEMPLATE_SHA256=${ALERTS_TEMPLATE_SHA256:-b2d182f49cc68957849e77fd2d79528fd2273ebaec1106c9661c9e320577a089}
FILEBEAT_MODULE_SHA256=${FILEBEAT_MODULE_SHA256:-7a8c67c47b22f89ab271b7e35f108f18b2215b7aa411cdd23c9994393070d38d}
# Bumped when the image changes without any pinned version changing.
IMAGE_REV=${IMAGE_REV:-1}

BASE_DISTRO=ubuntu
UBUNTU_SERIES=noble
UBUNTU_VER=24.04

# A single-host Zabbix+Grafana stack is far lighter than the OpenStack
# image's 20 GiB container pull: two packages, a schema import, no bulk data.
DISK_GB=${DISK_GB:-30}
MEM=${MEM:-6144}
SMP=${SMP:-4}
BUILD_TIMEOUT=${BUILD_TIMEOUT:-1800}

SLUG="wazuh$WAZUH_VERSION-r$IMAGE_REV"
RAW="$OUT/$SLUG.raw.qcow2"
FINAL="$OUT/$SLUG.qcow2"
LOG="$OUT/$SLUG-build.log"
SEED="$HERE/.$SLUG-seed.iso"
BASE_IMG="scratch-ubuntu-$UBUNTU_VER.qcow2"

echo "############ Wazuh $WAZUH_VERSION on $BASE_DISTRO $UBUNTU_VER"

# --------------------------------------------------------------------------
#  The base image: built from an empty disk (ADR-0110), not downloaded
# --------------------------------------------------------------------------
# The distro's cloud image brought ~670 packages nobody here asked for. The
# base is now the engine's floor plus a kernel and grub (scratch-base.sh), and
# what the seed below installs on top is all the rest. Rebuilt every time: a
# cached floor would be an archive snapshot of whatever day it was made.
"$HERE/scratch-base.sh" "ubuntu:$UBUNTU_VER" "$CACHE/$BASE_IMG"

# --------------------------------------------------------------------------
#  The seed
# --------------------------------------------------------------------------
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
FIRST_BOOT_B64=$(base64 -w0 "$HERE/wazuh-first-boot")
sed -e "s/@WAZUH_VERSION@/$WAZUH_VERSION/g" \
    -e "s/@FILEBEAT_VERSION@/$FILEBEAT_VERSION/g" \
    -e "s/@WAZUH_KEY_FPR@/$WAZUH_KEY_FPR/g" \
    -e "s/@CERTS_TOOL_SHA256@/$CERTS_TOOL_SHA256/g" \
    -e "s/@PASSWORDS_TOOL_SHA256@/$PASSWORDS_TOOL_SHA256/g" \
    -e "s/@FILEBEAT_YML_SHA256@/$FILEBEAT_YML_SHA256/g" \
    -e "s/@ALERTS_TEMPLATE_SHA256@/$ALERTS_TEMPLATE_SHA256/g" \
    -e "s/@FILEBEAT_MODULE_SHA256@/$FILEBEAT_MODULE_SHA256/g" \
    -e "s|@FIRST_BOOT_B64@|$FIRST_BOOT_B64|g" \
    -e "s/@IMAGE_REV@/$IMAGE_REV/g" \
    "$HERE/wazuh-build.yaml" > "$TMP/user-data"
cat > "$TMP/meta-data" <<META
instance-id: delonix-wazuhbuild-$WAZUH_VERSION-$$
local-hostname: wazuh-build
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

if grep -aq "DELONIX-WAZUH-BUILD-OK" "$LOG"; then
  echo "==> guest reported success"
elif grep -aq "DELONIX-WAZUH-BUILD-FAIL" "$LOG"; then
  echo "!! the build script failed inside the guest. Its own last lines:"
  sed -n '/DELONIX-WAZUH-BUILD-FAIL/,$p' "$LOG" | tr -d '\r' | head -60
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
if ! virt-cat -a "$RAW" /etc/delonix/wazuh-image.json; then
  echo "!! /etc/delonix/wazuh-image.json is not in the image -- the build" >&2
  echo "   marked success without leaving its own record. Refusing to publish." >&2
  exit 1
fi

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
echo "  delonix vm image import $FINAL -t wazuh:${WAZUH_VERSION%-*}-r$IMAGE_REV \\"
echo "      --distro ubuntu --release $UBUNTU_VER \\"
echo "      --default-vcpus 4 --default-memory 8G"
echo
echo "Publish it with:"
echo "  delonix vm image push wazuh:${WAZUH_VERSION%-*}-r$IMAGE_REV \\"
echo "      ghcr.io/ngolacloud/delonix-vm-appliances:wazuh-${WAZUH_VERSION%-*}-r$IMAGE_REV"
echo
echo "PROVEN by this script: the versions are pinned, the vendor's signing key matched"
echo "  its documented fingerprint, every downloaded asset matched its pinned sha256,"
echo "  the guest's own script ran to the end, and /etc/delonix/wazuh-image.json was"
echo "  read back out of the finished disk."
echo "NOT PROVEN by this script: that the stack comes up -- that is verify-wazuh.sh's job,"
echo "  against a booted clone, because the certificates are generated at first boot."
