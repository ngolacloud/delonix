#!/usr/bin/env bash
# Lab 5 · verify — FUNCTIONAL assertion of the microVM lifecycle. Proves, by
# reading `vm ls -o json`, that the VM boots Running with an IPv4, that the
# snapshot taken with the VM running exists and the restore keeps it up, and
# that `vm destroy` leaves no orphans. Fails loudly, telling each mode apart.
# shellcheck disable=SC2034  # LAB_ID is read by _lib/common.sh (an external file)
LAB_ID=lab-5
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../_lib/common.sh
. "${DIR}/../_lib/common.sh"
state_load
: "${NAME:?run prepare.sh first}" "${SNAP:?}"

log "A · the VM is Running with an IPv4 (read from vm ls -o json, with retries)"
STATUS="$(vm_field "$NAME" status)"
[ -n "$STATUS" ] || die "the VM '${NAME}' does not exist in 'vm ls' — 'create' did not define it (run run.sh and read the output)."
if IP="$(vm_wait_running_ip "$NAME" 90)"; then
  ok "vm ls → ${NAME} Running ${IP}"
else
  STATUS="$(vm_field "$NAME" status)"; IP="$(vm_field "$NAME" ip)"
  [ "$STATUS" = "Running" ] \
    && die "the VM '${NAME}' is Running but NEVER got an IPv4 within 90s (last IP: '${IP:-empty}') — network/cloud-init, not the lifecycle." \
    || die "the VM '${NAME}' never became Running within 90s (last status: '${STATUS:-empty}') — the boot failed."
fi

log "B · the checkpoint exists: 'snapshot ls' shows '${SNAP}'"
SNAPS="$("${DELONIX}" vm snapshot ls "$NAME" 2>/dev/null)"
printf '%s\n' "$SNAPS" | grep -qw "$SNAP" \
  || die "the snapshot '${SNAP}' does not appear in 'vm snapshot ls ${NAME}' — the checkpoint with the VM running failed. Output: ${SNAPS:-empty}"
ok "snapshot '${SNAP}' present (taken with the VM running → memory+disk)"

log "C · the restore kept the VM up (Running with an IP)"
if IP2="$(vm_wait_running_ip "$NAME" 60)"; then
  ok "after restore: ${NAME} Running ${IP2}"
else
  die "after the restore the VM '${NAME}' did not come back to Running+IP within 60s (status: '$(vm_field "$NAME" status)') — the restore did not reconstitute the state."
fi

log "D · real teardown: 'vm destroy' removes everything and leaves NO orphans"
# This is where the old text was wrong: the verb is `vm destroy`, not `delete vms`.
OUT="$("${DELONIX}" vm destroy "$NAME" -f 2>&1)" || die "vm destroy '${NAME}' failed: ${OUT}"
printf '%s\n' "$OUT" | grep -qiE 'destroyed|freed|artifact' && ok "vm destroy: $(printf '%s' "$OUT" | grep -iE 'destroyed|freed' | head -1)"
# Orphan = the record still resolving after the destroy.
if "${DELONIX}" describe vm "$NAME" >/dev/null 2>&1 || [ -n "$(vm_field "$NAME" status)" ]; then
  die "ORPHAN: the VM '${NAME}' still resolves after 'vm destroy' — a record/disk was left behind."
fi
ok "no orphans: 'describe vm ${NAME}' no longer resolves (DX-4501) and it left 'vm ls'"

ok "ALL Lab 5 assertions passed"
