#!/usr/bin/env bash
# Lab 1 · prepare — ensures the prerequisites and leaves the image local.
# shellcheck disable=SC2034  # LAB_ID is read by _lib/common.sh (an external file)
LAB_ID=lab-1
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../_lib/common.sh
. "${DIR}/../_lib/common.sh"

log "checking prerequisites"
need curl; need ss; need python3
delonix_ok

NAME="lab1-web"
PORT="$(free_port 18080)"
IMAGE="nginx:alpine"
state_set NAME  "$NAME"
state_set PORT  "$PORT"
state_set IMAGE "$IMAGE"

# If it was still running from a previous run, remove it so the lab is idempotent.
if container_exists "$NAME"; then
  warn "container '${NAME}' already existed — removing it to start clean"
  remove_or_die "leftover container ${NAME}" 300 "${DELONIX}" container rm -f "$NAME"
fi

log "ensuring the image ${IMAGE} is local"
"${DELONIX}" pull "$IMAGE" >/dev/null 2>&1 || "${DELONIX}" image pull "$IMAGE" >/dev/null 2>&1 || \
  warn "pull failed for now; 'run' tries again (it pulls if missing)"
ok "prepared — name=${NAME} port=${PORT} image=${IMAGE}"
