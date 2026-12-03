#!/usr/bin/env bash
# Lab 6 · verify — FUNCTIONAL assertion: the image we built exists in the
# store (read from `vm image ls -o json`), a VM boots Running with an IPv4 FROM
# IT, and the teardown with `vm destroy` leaves no orphans. Fails loudly,
# telling «the image did not build» apart from «the VM did not boot» and from «orphan».
# shellcheck disable=SC2034  # LAB_ID is read by _lib/common.sh (an external file)
LAB_ID=lab-6
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../_lib/common.sh
. "${DIR}/../_lib/common.sh"
state_load
: "${NAME:?run prepare.sh first}" "${TAG:?}"

log "A · the image '${TAG}' is in the store (vm image ls -o json)"
vm_image_exists "$TAG" \
  || die "the image '${TAG}' does not appear in 'vm image ls' — 'vm image build' did not produce the disk (run run.sh and read the build output)."
ok "image '${TAG}' built and registered in the VM image store"

log "B · a VM boots Running with an IPv4 from YOUR image"
STATUS="$(vm_field "$NAME" status)"
[ -n "$STATUS" ] || die "the VM '${NAME}' does not exist in 'vm ls' — 'create --disk ${TAG}' did not define it."
if IP="$(vm_wait_running_ip "$NAME" 120)"; then
  ok "vm ls → ${NAME} Running ${IP} (booted from the image you built)"
else
  STATUS="$(vm_field "$NAME" status)"; IP="$(vm_field "$NAME" ip)"
  [ "$STATUS" = "Running" ] \
    && die "the VM '${NAME}' is Running but NEVER got an IPv4 within 120s (last IP: '${IP:-empty}') — network/cloud-init, not the image." \
    || die "the VM '${NAME}' never became Running within 120s (last status: '${STATUS:-empty}') — the built image does not boot."
fi

log "C · real teardown: 'vm destroy' removes everything and leaves NO orphans"
OUT="$("${DELONIX}" vm destroy "$NAME" -f 2>&1)" || die "vm destroy '${NAME}' failed: ${OUT}"
printf '%s\n' "$OUT" | grep -qiE 'destroyed|freed|artifact' && ok "vm destroy: $(printf '%s' "$OUT" | grep -iE 'destroyed|freed' | head -1)"
if "${DELONIX}" describe vm "$NAME" >/dev/null 2>&1 || [ -n "$(vm_field "$NAME" status)" ]; then
  die "ORPHAN: the VM '${NAME}' still resolves after 'vm destroy' — a record/disk was left behind."
fi
ok "no orphans: 'describe vm ${NAME}' no longer resolves and it left 'vm ls'"
# The built image SURVIVES the VM's destroy (the overlay is per-VM) — it is
# cleanup that removes it. Prove it here: destroying the VM does not delete your image.
vm_image_exists "$TAG" \
  || die "the image '${TAG}' disappeared with 'vm destroy' — the per-VM overlay should not have taken the base."
ok "the image '${TAG}' is still in the store after the destroy (the overlay was per-VM)"

ok "ALL Lab 6 assertions passed"
