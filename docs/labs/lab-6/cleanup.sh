#!/usr/bin/env bash
# Lab 6 · cleanup — removes ONLY what the lab created: the VM (idempotent: verify
# already destroys it in step C), the image we built, the build context and the
# lab's key. Does not touch other labs' VM images.
# shellcheck disable=SC2034  # LAB_ID is read by _lib/common.sh (an external file)
LAB_ID=lab-6
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../_lib/common.sh
. "${DIR}/../_lib/common.sh"
state_load
NAME="${NAME:-lab6vm}"
TAG="${TAG:-my-base:1.0}"

if [ -n "$(vm_field "$NAME" status)" ] || "${DELONIX}" describe vm "$NAME" >/dev/null 2>&1; then
  log "destroying the VM ${NAME}"
  remove_or_record "VM ${NAME}" 120 "${DELONIX}" vm destroy "$NAME" -f
else
  ok "VM ${NAME} no longer existed (verify destroys it in step C)"
fi

if vm_image_exists "$TAG"; then
  log "removing the built image ${TAG}"
  remove_or_record "VM image ${TAG}" 60 "${DELONIX}" vm image rm "$TAG"
else
  ok "image ${TAG} no longer existed"
fi

cleanup_finish
rm -rf "${LAB_STATE_DIR}"
ok "lab state cleaned (build context and key included)"
