#!/usr/bin/env bash
# Lab 2 · verify — FUNCTIONAL assertion on the REAL cgroup. Exits !=0 if the
# limit did not take hold (incl. memory.max=max), instead of passing silently.
# shellcheck disable=SC2034  # LAB_ID is read by _lib/common.sh (an external file)
LAB_ID=lab-2
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../_lib/common.sh
. "${DIR}/../_lib/common.sh"
state_load
: "${NAME:?run prepare.sh first}" "${MEM_BYTES:?}"

log "A · the container is Up"
STATUS="$(container_field "$NAME" status)"
case "$STATUS" in *Up*) ok "STATUS: ${STATUS}" ;; *) die "container '${NAME}' is not Up (STATUS: ${STATUS:-empty})" ;; esac

log "B · the REAL memory.max of the cgroup is ${MEM_BYTES} (128 MiB) — the kernel's truth"
# Re-derive the PID NOW (do not trust the state): the proof must read the live cgroup.
PID="$(container_pid "$NAME")"
[ -n "$PID" ] || die "no PID for '${NAME}' — did the container start?"
assert_cgroup "$PID" memory.max "$MEM_BYTES" "memory ceiling"

ok "ALL Lab 2 assertions passed"
