#!/usr/bin/env bash
# Lab 4 · cleanup — removes ONLY what the lab created: the container, the built
# image and the build directory. Does NOT remove the base (alpine): other labs reuse it.
# shellcheck disable=SC2034  # LAB_ID is read by _lib/common.sh (an external file)
LAB_ID=lab-4
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../_lib/common.sh
. "${DIR}/../_lib/common.sh"
state_load
NAME="${NAME:-a1}"
TAG="${TAG:-my-app:1.0}"

log "removing the container ${NAME}"
remove_or_record "container ${NAME}" 300 "${DELONIX}" container rm -f "$NAME"

log "removing the built image ${TAG}"
remove_or_record "image ${TAG}" 60 "${DELONIX}" image remove "$TAG"

# The build directory (Delonixfile/hello.txt/decoy Dockerfile) lives in the lab
# state, never in the repo — it goes away with the rest of the state.
cleanup_finish
rm -rf "${LAB_STATE_DIR}"
ok "lab state (incl. build directory) cleaned"
