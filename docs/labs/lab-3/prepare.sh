#!/usr/bin/env bash
# Lab 3 · prepare — ensures the prerequisites, the images and clean ground.
# shellcheck disable=SC2034  # LAB_ID is read by _lib/common.sh (an external file)
LAB_ID=lab-3
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../_lib/common.sh
. "${DIR}/../_lib/common.sh"

log "checking prerequisites"
need python3; need awk; need ss
delonix_ok

NET="shop"
NAME_DB="db"
NAME_APP="app"
IMG_DB="postgres:16-alpine"   # opens 5432 (slow to warm up — see assert_reach)
IMG_APP="nginx:alpine"        # serves HTTP and ships busybox nc
IMG_THIRD="alpine"            # the "third party" with no identity, with busybox nc
DB_PORT="5432"
HOST_PORT="$(free_port 18080)"   # the app's published port (avoids colliding with 8080)
DEP_FILE="${LAB_STATE_DIR}/dep.yaml"
state_set NET       "$NET"
state_set NAME_DB   "$NAME_DB"
state_set NAME_APP  "$NAME_APP"
state_set IMG_DB    "$IMG_DB"
state_set IMG_APP   "$IMG_APP"
state_set IMG_THIRD "$IMG_THIRD"
state_set DB_PORT   "$DB_PORT"
state_set HOST_PORT "$HOST_PORT"
state_set DEP_FILE  "$DEP_FILE"

# Idempotence: delete leftovers from a previous run to start clean.
for c in "$NAME_DB" "$NAME_APP"; do
  if container_exists "$c"; then
    warn "container '${c}' already existed — removing it (takes the associated policy with it)"
    remove_or_die "leftover container ${c}" 300 "${DELONIX}" container rm -f "$c"
  fi
done
if "${DELONIX}" network ls 2>/dev/null | awk '{print $1}' | grep -qx "$NET"; then
  warn "network '${NET}' already existed — removing it to start clean"
  remove_or_die "leftover network ${NET}" 60 "${DELONIX}" network rm "$NET"
fi
rm -f "$DEP_FILE"

log "ensuring the images are local"
for img in "$IMG_DB" "$IMG_APP" "$IMG_THIRD"; do
  "${DELONIX}" pull "$img" >/dev/null 2>&1 || "${DELONIX}" image pull "$img" >/dev/null 2>&1 || \
    warn "pull of ${img} failed for now; 'run' tries again (it pulls if missing)"
done
ok "prepared — network=${NET} db=${NAME_DB}(${IMG_DB}) app=${NAME_APP}(${IMG_APP}) published=${HOST_PORT}:80"
