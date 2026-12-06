#!/usr/bin/env bash
# Lab 3 · cleanup — removes ONLY what the lab created. The Dependency's
# NetworkPolicy lives in the 'db' firewall and goes away with it (verified
# live), so there is no orphan policy to clean up separately.
# shellcheck disable=SC2034  # LAB_ID is read by _lib/common.sh (an external file)
LAB_ID=lab-3
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../_lib/common.sh
. "${DIR}/../_lib/common.sh"
state_load
NET="${NET:-shop}"
NAME_DB="${NAME_DB:-db}"
NAME_APP="${NAME_APP:-app}"

log "removing the containers ${NAME_DB} and ${NAME_APP} (takes the associated policy with them)"
remove_or_record "container ${NAME_DB}" 300 "${DELONIX}" container rm -f "$NAME_DB"
remove_or_record "container ${NAME_APP}" 300 "${DELONIX}" container rm -f "$NAME_APP"

log "removing the network ${NET}"
remove_or_record "network ${NET}" 60 "${DELONIX}" network rm "$NET"

# We do not remove the images (alpine/nginx/postgres): other labs reuse them.
cleanup_finish
rm -rf "${LAB_STATE_DIR}"
ok "lab state (incl. dep.yaml) cleaned"
