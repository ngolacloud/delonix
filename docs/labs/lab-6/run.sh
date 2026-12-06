#!/usr/bin/env bash
# Lab 6 · run — builds a qcow2 image to your measure from a VMfile (the way a
# container image is built) and boots a VM from it: init → build → ls → create.
# The scaffold VMfile builds OFFLINE (the RUN steps do not touch the network);
# only the base `FROM ubuntu:24.04` is downloaded.
# shellcheck disable=SC2034  # LAB_ID is read by _lib/common.sh (an external file)
LAB_ID=lab-6
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../_lib/common.sh
. "${DIR}/../_lib/common.sh"
state_load
: "${NAME:?run prepare.sh first}" "${TAG:?}" "${BUILDDIR:?}"

log "1. the VMfile we are going to build (the image's recipe)"
sed -n '1,12p' "${VMFILE:?run prepare.sh first}"

log "2. build the qcow2 image (vm image build) — bakes the base with libguestfs"
# As in the lab's prose: step into the context and build. Without -f, the build
# finds the VMfile in the context; the base is downloaded, the RUN steps run offline.
( cd "$BUILDDIR" && "${DELONIX}" vm image build -t "$TAG" . )

log "3. the image landed in the local VM image store"
"${DELONIX}" vm image ls

log "4. boot a VM from YOUR image (it becomes a per-VM overlay)"
"${DELONIX}" vm create "$NAME" --disk "$TAG"

log "5. wait for Running with an IP (cloud-init/DHCP takes time)"
if IP="$(vm_wait_running_ip "$NAME" 120)"; then
  printf '    vm ls → %s Running %s\n' "$NAME" "$IP"
else
  warn "no Running+IP yet (verify retries and decides)"
fi

ok "journey done — now run verify.sh"
