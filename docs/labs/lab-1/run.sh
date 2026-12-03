#!/usr/bin/env bash
# Lab 1 · run — the journey the reader learns: run → ps → observe → logs → exec.
# shellcheck disable=SC2034  # LAB_ID is read by _lib/common.sh (an external file)
LAB_ID=lab-1
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../_lib/common.sh
. "${DIR}/../_lib/common.sh"
state_load
: "${NAME:?run prepare.sh first}" "${PORT:?}" "${IMAGE:?}"

log "1. a web service, in the background, published on localhost:${PORT}"
"${DELONIX}" container run -d --name "$NAME" -p "${PORT}:80" "$IMAGE"

log "2. confirm — STATUS says how long it has been up"
"${DELONIX}" container ps

# 3. The truth about "daemonless": there is NO central daemon started at boot.
#    A detached container has its own small supervisor (the `container run` that
#    `-d` left behind, like Podman's conmon), a child of YOUR user's init — not a
#    shared dockerd. User networks (`--net <network>`) add a network holder
#    (`netns pin`/`netns control`); the default `--net private` does not need one.
log "3. the one resident process this container has: its own supervisor (PPID = your user's init)"
# Filtered to THIS container: other delonix processes on the host (other users,
# other state roots) are not part of this lesson.
ps -o pid=,ppid=,args= -C delonix 2>/dev/null \
  | awk -v n="$NAME" '{for(i=3;i<NF;i++) if($i=="--name" && $(i+1)==n){print; next}}' \
  | tee "${LAB_STATE_DIR}/holders.txt" || true

log "4. talk to the service"
# `run -d` returns once the container is mounted, not once nginx listens: on a
# busy host the first request can arrive before the server is up. Wait for it
# (the same functional check verify.sh makes), then show the first lines.
assert_http "localhost:${PORT}" 200 60
curl -s "localhost:${PORT}" | head -3 | tee "${LAB_STATE_DIR}/body.txt"

log "5. step inside"
"${DELONIX}" container exec "$NAME" sh -c 'hostname; id -u'

log "6. what it wrote"
"${DELONIX}" container logs "$NAME" 2>&1 | tail -5 | tee "${LAB_STATE_DIR}/logs.txt"

ok "journey done — now run verify.sh"
