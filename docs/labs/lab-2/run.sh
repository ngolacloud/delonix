#!/usr/bin/env bash
# Lab 2 · run — ask whether the host enforces limits, set a ceiling, and
# locate the container in your user's cgroup v2.
# shellcheck disable=SC2034  # LAB_ID is read by _lib/common.sh (an external file)
LAB_ID=lab-2
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../_lib/common.sh
. "${DIR}/../_lib/common.sh"
state_load
: "${NAME:?run prepare.sh first}" "${MEM:?}" "${IMAGE:?}"

# 1. Ask BEFORE assuming. If this says INERT/PARTIAL for `memory`, the first
#    fix does not need root: re-run the lab inside a delegated scope —
#    `systemd-run --user --scope -p Delegate=yes -- bash lab.sh`.
#    Informational: it does not fail the lab; the real proof is in the cgroup (verify.sh).
log "1. ask BEFORE assuming: does this host enforce limits?"
"${DELONIX}" system setup 2>&1 | sed 's/^/    /' || true

log "2. a container with a memory ceiling (-m ${MEM})"
"${DELONIX}" container run -d --name "$NAME" -m "$MEM" "$IMAGE" sleep 300

log "3. where the container lives in YOUR user's cgroup v2"
PID="$(container_pid "$NAME")"
[ -n "$PID" ] || die "no PID — did the container start? see 'container ps -a'"
REL="$(cgroup_path_of_pid "$PID")"
[ -n "$REL" ] || die "no 0:: line in /proc/${PID}/cgroup — does this host have cgroup v2?"
state_set PID "$PID"
printf '    PID=%s\n    cgroup=%s\n' "$PID" "$REL"

log "4. the proof: read the REAL memory.max from the kernel, NOT the command's output"
cat "/sys/fs/cgroup${REL}/memory.max" | tee "${LAB_STATE_DIR}/memory.max.txt"

ok "journey done — now run verify.sh"
