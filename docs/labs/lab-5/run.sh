#!/usr/bin/env bash
# Lab 5 · run — a real microVM, with the same CLI as containers:
# create → Running+IP → system checkpoint (memory+disk, with the VM RUNNING) →
# restore. The teardown is `vm destroy` (not `delete vms`).
# shellcheck disable=SC2034  # LAB_ID is read by _lib/common.sh (an external file)
LAB_ID=lab-5
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../_lib/common.sh
. "${DIR}/../_lib/common.sh"
state_load
: "${NAME:?run prepare.sh first}" "${SNAP:?}" "${IMG:?}"

log "1. create the VM from a local image (it becomes a per-VM overlay), on libvirt"
# Pinned to libvirt on purpose: step 3 takes a checkpoint WHILE the VM runs, and
# only libvirt captures memory + disk live. Cloud Hypervisor — which auto-detection
# prefers when it can boot the image — refuses a snapshot of a running VM and
# takes offline snapshots only (stop the VM first).
"${DELONIX}" vm create "$NAME" --disk "$IMG" --backend libvirt

log "2. wait for Running with an IP (cloud-init/DHCP takes time)"
if IP="$(vm_wait_running_ip "$NAME" 90)"; then
  printf '    vm ls → %s Running %s\n' "$NAME" "$IP"
else
  warn "no Running+IP yet (verify retries and decides)"
fi

log "3. SYSTEM checkpoint with the VM running — captures memory AND disk"
# With the VM running, the snapshot is memory+disk (a live checkpoint). Stopped,
# it would be disk-only — contrary to what the lab's old note said, it does NOT fail.
"${DELONIX}" vm snapshot create "$NAME" "$SNAP"
"${DELONIX}" vm snapshot ls "$NAME"

log "4. go back to the checkpoint (restore)"
"${DELONIX}" vm snapshot restore "$NAME" "$SNAP"

ok "journey done — now run verify.sh"
