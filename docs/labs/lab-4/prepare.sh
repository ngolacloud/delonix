#!/usr/bin/env bash
# Lab 4 · prepare — ensures the prerequisites, the base image and clean ground.
# shellcheck disable=SC2034  # LAB_ID is read by _lib/common.sh (an external file)
LAB_ID=lab-4
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../_lib/common.sh
. "${DIR}/../_lib/common.sh"

log "checking prerequisites"
need python3
delonix_ok

IMG_BASE="alpine:latest"       # base of the Delonixfile
TAG="my-app:1.0"            # the image we build
NAME="a1"                      # the container we run
# The lab creates Delonixfile/hello.txt in a directory of its OWN (the lab state),
# never in the repo's CWD — otherwise it would dirty the working tree.
BUILD_DIR="${LAB_STATE_DIR}/lab-build"
HEALTH_INTERVAL="2"
WAIT_TIMEOUT="60"
state_set IMG_BASE        "$IMG_BASE"
state_set TAG             "$TAG"
state_set NAME            "$NAME"
state_set BUILD_DIR       "$BUILD_DIR"
state_set HEALTH_INTERVAL "$HEALTH_INTERVAL"
state_set WAIT_TIMEOUT    "$WAIT_TIMEOUT"

# Idempotence: delete leftovers from a previous run to start clean.
if container_exists "$NAME"; then
  warn "container '${NAME}' already existed — removing it"
  remove_or_die "leftover container ${NAME}" 300 "${DELONIX}" container rm -f "$NAME"
fi
if image_exists "$TAG"; then
  warn "image '${TAG}' already existed — removing it to build again"
  remove_or_die "leftover image ${TAG}" 60 "${DELONIX}" image remove "$TAG"
fi
rm -rf "$BUILD_DIR"

log "ensuring the base image (${IMG_BASE}) is local"
"${DELONIX}" pull "$IMG_BASE" >/dev/null 2>&1 || "${DELONIX}" image pull "$IMG_BASE" >/dev/null 2>&1 || \
  warn "pull of ${IMG_BASE} failed for now; the build tries again (it pulls if missing)"

ok "prepared — base=${IMG_BASE} tag=${TAG} container=${NAME} build-dir=${BUILD_DIR}"
