#!/usr/bin/env bash
# Builds the starting disk of an appliance from an EMPTY disk (ADR-0110), in
# place of the distro's cloud image the builders used to download.
#
#   scripts/appliances/scratch-base.sh ubuntu:24.04 /path/to/base.qcow2
#
# What the disk holds: the engine's floor (`BOOTSTRAP`: systemd, ssh, sudo,
# cloud-init, growpart, the network stack), the distro's VM kernel, an initrd
# that reaches a virtio, SATA or NVMe root, and grub for BIOS and UEFI
# (`BOOT firmware`) — so the builder boots it with QEMU exactly as it booted the
# cloud image, and cloud-init runs the build seed from the second drive.
#
# What it leaves out on purpose: docs and the locales other than pt and en
# (`SLIM`). Recommends stay ON for what the build installs later: the vendors'
# installers are written and tested against apt's default, and a missing
# recommended package is a failure inside a two-hour build, not a saving.
#
# The provenance moves with it: a cloud image was checked against the vendor's
# published checksum; this disk is assembled from the distro archive's signed
# indexes, and `/usr/share/delonix/packages.tsv` lists every package in it.
#
# Env: DELONIX  the binary (default: `delonix` on PATH)
#      DELONIX_ROOT  where the intermediate image is built (removed afterwards)
set -euo pipefail

ref=${1:?usage: $0 <distro:release> <out.qcow2>}
out=${2:?usage: $0 <distro:release> <out.qcow2>}
case "$ref" in
  ubuntu:*) kernel=linux-image-virtual ;;
  debian:*) kernel=linux-image-cloud-amd64 ;;
  rocky:* | fedora:*) kernel=kernel-core ;;
  *) echo "scratch-base: no VM kernel known for '$ref'" >&2; exit 2 ;;
esac
DELONIX=${DELONIX:-delonix}
root=${DELONIX_ROOT:-${XDG_DATA_HOME:-$HOME/.local/share}/delonix}

ctx=$(mktemp -d)
tag="appliance-base-$$:1"
cleanup() { rm -rf "$ctx"; "$DELONIX" vm image rm "$tag" >/dev/null 2>&1 || true; }
trap cleanup EXIT

cat > "$ctx/Vmfile" <<VMFILE
FROM scratch
SIZE 4G
SLIM --docs=off --locales=pt,en
BOOTSTRAP $ref
KERNEL $kernel
INITRD --modules=virtio_pci,virtio_blk,virtio_scsi,sd_mod,ahci,nvme,ext4
BOOT firmware
VMFILE

echo "==> the base, from scratch: BOOTSTRAP $ref (needs network)"
"$DELONIX" vm image build --network --no-compress -f "$ctx/Vmfile" -t "$tag" "$ctx"
mkdir -p "$(dirname "$out")"
cp --reflink=auto "$root/vm-images/${tag//:/_}.qcow2" "$out"
echo "==> base ready: $out"
