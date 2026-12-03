# shellcheck shell=bash
# Sourced by `release-validate.sh`: the wait for the bench to go quiet BEFORE
# each suite, not only at the start (#1037).
#
# The suites run back to back, and the last sections of `e2e` boot real libvirt
# and Cloud Hypervisor guests: `chaos` started into that tail and refused on its
# own `--max-load` (v0.2.0 at 906131c6, 2026-11-23: load 6.95 against 4.0, zero
# guests alive, the load decaying), a NO-GO that said nothing about the engine.
#
# wait_for_quiet <suite> <max_load> <ceiling_secs>
#   returns 0 as soon as load(1m) is at or below <max_load>, saying on STDERR
#   once that it waits and then every 30 s — seen live even when the caller
#   captures stdout — so a quiet wait is not read as a hang; returns 1 after
#   <ceiling_secs> with the reason on STDOUT. `DELONIX_LOADAVG` points the
#   read at another file (the tests), `/proc/loadavg` otherwise.
wait_for_quiet() {
  local suite="$1" max="$2" ceiling="$3" file="${DELONIX_LOADAVG:-/proc/loadavg}"
  local start=$SECONDS said=-30 load
  while :; do
    load=$(awk '{print $1}' "$file")
    awk "BEGIN{exit !($load <= $max)}" && return 0
    if (( SECONDS - start >= ceiling )); then
      echo "load(1m) $load still above $max after ${ceiling}s — $suite not run on a contended bench"
      return 1
    fi
    if (( SECONDS - said >= 30 )); then
      echo "== $suite: waiting for the bench to go quiet (load(1m) $load > $max, up to ${ceiling}s) ==" >&2
      said=$SECONDS
    fi
    sleep "${DELONIX_LOADWAIT_STEP:-5}"
  done
}
