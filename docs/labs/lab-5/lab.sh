#!/usr/bin/env bash
# Lab 5 · orchestrator — prepare → run → verify → cleanup.
#
#   ./lab.sh            # full journey, with cleanup at the end
#   ./lab.sh --no-clean # leaves the VM up for you to explore (vm console / vm ssh)
#   DELONIX=/path/to/delonix ./lab.sh   # a specific binary (live validation)
set -euo pipefail
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CLEAN=1; [ "${1:-}" = "--no-clean" ] && CLEAN=0

bash "${DIR}/prepare.sh"
bash "${DIR}/run.sh"
bash "${DIR}/verify.sh"
if [ "$CLEAN" = 1 ]; then bash "${DIR}/cleanup.sh"; else
  printf '\n(--no-clean) note: verify destroys the VM in step D. To explore, run\nprepare.sh + run.sh and stop before verify.\n'
fi
