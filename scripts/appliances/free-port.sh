#!/bin/bash
# Host ports for QEMU's `hostfwd`, answered before a guest is booted.
#
#   free-port.sh --check <port>   # 0 if free, 1 (with the owner) if taken
#   free-port.sh <from> [span]    # print the first free port from <from>
#
# Why this exists. QEMU's `hostfwd=tcp::P-:G` does NOT fail the process when P
# is already taken: it prints
#
#   Could not set up host forwarding rule 'tcp::P-:G'
#
# on stderr and keeps running, with no forward. Everything after that talks to
# whoever already owns P. Measured on 2026-12-17: `device-sentinel` held 18080,
# `build-truenas.sh` booted anyway, and the installer client spent its full 900s
# timeout before failing with `InvalidStatus(404)` -- the 404 was the OTHER
# service answering. The cause was knowable at second zero.
#
# The sibling failure is worse. `verify-boot.sh` decides an appliance serves by
# curling its host port, so a port owned by something else that answers makes a
# FALSE OK: the check passes without the guest ever having booted.
#
# A free port is a HOST fact, knowable before boot. That is all this answers --
# it deliberately says nothing about whether the guest is up, which only the
# real protocol handshake can show (see the note in `build-truenas.sh`).
set -uo pipefail

owner_of() {
  # The process holding the LISTEN socket, when this host's tooling can say.
  if command -v ss >/dev/null 2>&1; then
    ss -ltnHp "sport = :$1" 2>/dev/null | sed -n 's/.*users:((\("[^"]*"\),pid=\([0-9]*\).*/\1 pid \2/p' | head -1
  fi
}

taken() {
  # Two independent answers, because neither alone is enough: `ss` needs to be
  # installed, and a connect test cannot see a socket bound to another address
  # on this host that QEMU's bind would still collide with.
  if command -v ss >/dev/null 2>&1; then
    ss -ltnH "sport = :$1" 2>/dev/null | grep -q . && return 0
  fi
  (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null && { exec 3<&- 3>&-; return 0; }
  return 1
}

case "${1:-}" in
  --check)
    port=${2:?usage: free-port.sh --check <port>}
    if taken "$port"; then
      who=$(owner_of "$port")
      echo "!! host port $port is already in use${who:+ by $who}" >&2
      echo "   QEMU would print 'Could not set up host forwarding rule' and carry on" >&2
      echo "   WITHOUT a forward, so everything after it would reach that owner." >&2
      exit 1
    fi
    ;;
  "" | -h | --help)
    sed -n '2,8p' "$0" | sed 's/^# \{0,1\}//'
    exit 0
    ;;
  *)
    from=$1; span=${2:-50}
    for i in $(seq 0 "$((span - 1))"); do
      p=$((from + i))
      taken "$p" || { echo "$p"; exit 0; }
    done
    echo "!! no free host port in $from..$((from + span - 1))" >&2
    exit 1
    ;;
esac
