#!/usr/bin/env bash
# Lab 5 · cleanup — `vm destroy` of the VM (idempotent: verify already destroys
# it in step D, so here it normally no longer exists). Does not touch the local
# VM images (other labs reuse them).
# shellcheck disable=SC2034  # LAB_ID is read by _lib/common.sh (an external file)
LAB_ID=lab-5
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../_lib/common.sh
. "${DIR}/../_lib/common.sh"
state_load
NAME="${NAME:-lab5vm}"

if [ -n "$(vm_field "$NAME" status)" ] || "${DELONIX}" describe vm "$NAME" >/dev/null 2>&1; then
  log "destroying the VM ${NAME} (disk+snapshots+record)"
  remove_or_record "VM ${NAME}" 120 "${DELONIX}" vm destroy "$NAME" -f
else
  ok "VM ${NAME} no longer existed (verify destroys it in step D)"
fi

cleanup_finish
rm -rf "${LAB_STATE_DIR}"
ok "lab state cleaned"
