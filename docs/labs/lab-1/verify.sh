#!/usr/bin/env bash
# Lab 1 · verify — ASSERTIONS of a FUNCTIONAL outcome. Exits !=0 if any fails.
# shellcheck disable=SC2034  # LAB_ID is read by _lib/common.sh (an external file)
LAB_ID=lab-1
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../_lib/common.sh
. "${DIR}/../_lib/common.sh"
state_load
: "${NAME:?run prepare.sh first}" "${PORT:?}"

log "A · the container is Up"
STATUS="$(container_field "$NAME" status)"
case "$STATUS" in *Up*) ok "STATUS: ${STATUS}" ;; *) die "container '${NAME}' is not Up (STATUS: ${STATUS:-empty})" ;; esac

log "B · the service answers HTTP 200 (a functional outcome, not an exit code)"
assert_http "localhost:${PORT}" 200 20

log "C · nginx wrote to the logs"
LOGS="$("${DELONIX}" container logs "$NAME" 2>&1 || true)"
if [ -n "$LOGS" ]; then ok "logs not empty ($(printf '%s' "$LOGS" | wc -l) lines)"; else die "logs empty"; fi

log "D · daemonless, strictly: THIS container has its own supervisor, a child of your user's init"
# Only the supervisor of THIS container counts (the `container run … --name <NAME>`
# that `-d` left running), not any `delonix` process on the host: another engine
# instance, another user or another state root would make this pass and prove nothing.
SUP="$(ps -o pid=,ppid=,args= -C delonix 2>/dev/null \
  | awk -v n="$NAME" '{for(i=3;i<NF;i++) if($i=="--name" && $(i+1)==n){print; next}}' || true)"
[ -n "$SUP" ] || die "no supervisor found for container '${NAME}' (no 'delonix … --name ${NAME}' process)"
PARENT="$(ps -o comm= -p "$(printf '%s\n' "$SUP" | awk 'NR==1{print $2}')" 2>/dev/null || true)"
case "$PARENT" in
  dockerd|containerd|podman|conmon) die "the supervisor of '${NAME}' is a child of '${PARENT}' — that would be a central daemon" ;;
esac
ok "supervisor of ${NAME} found (parent: ${PARENT:-?}), NOT a shared central daemon:"
printf '%s\n' "$SUP" | sed 's/^/    /'

ok "ALL Lab 1 assertions passed"
