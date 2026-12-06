#!/usr/bin/env bash
# Lab 2 · prepare — ensures the prerequisites and leaves the ground clean.
# shellcheck disable=SC2034  # LAB_ID is read by _lib/common.sh (an external file)
LAB_ID=lab-2
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../_lib/common.sh
. "${DIR}/../_lib/common.sh"

log "checking prerequisites"
need python3; need awk
delonix_ok

NAME="lab2-limited"
MEM="128M"
MEM_BYTES="134217728"   # 128 * 1024 * 1024
IMAGE="alpine"
state_set NAME      "$NAME"
state_set MEM       "$MEM"
state_set MEM_BYTES "$MEM_BYTES"
state_set IMAGE     "$IMAGE"

# Idempotence: if it was still running from a previous run, remove it to start over.
if container_exists "$NAME"; then
  warn "container '${NAME}' already existed — removing it to start clean"
  remove_or_die "leftover container ${NAME}" 300 "${DELONIX}" container rm -f "$NAME"
fi

log "ensuring the image ${IMAGE} is local"
"${DELONIX}" pull "$IMAGE" >/dev/null 2>&1 || "${DELONIX}" image pull "$IMAGE" >/dev/null 2>&1 || \
  warn "pull failed for now; 'run' tries again (it pulls if missing)"
ok "prepared — name=${NAME} limit=${MEM} (=${MEM_BYTES} bytes) image=${IMAGE}"
