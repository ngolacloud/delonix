#!/usr/bin/env bash
# Lab 1 · cleanup — removes ONLY what the lab created.
# shellcheck disable=SC2034  # LAB_ID is read by _lib/common.sh (an external file)
LAB_ID=lab-1
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../_lib/common.sh
. "${DIR}/../_lib/common.sh"
state_load
NAME="${NAME:-lab1-web}"

log "removing the container ${NAME}"
remove_or_record "container ${NAME}" 300 "${DELONIX}" container rm -f "$NAME"

# We do not remove the nginx:alpine image: other labs may be using it.
cleanup_finish
rm -rf "${LAB_STATE_DIR}"
ok "lab state cleaned"
