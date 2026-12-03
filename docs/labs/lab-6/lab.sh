#!/usr/bin/env bash
# Lab 6 · orchestrator — prepare → run → verify → cleanup.
#
#   ./lab.sh            # full journey, with cleanup at the end
#   ./lab.sh --no-clean # leaves the built image in place for you to explore
#   DELONIX=/path/to/delonix ./lab.sh   # a specific binary (live validation)
#
# Note: the build bakes the base with libguestfs and downloads `FROM ubuntu:24.04` —
# expect minutes the first time.
set -euo pipefail
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CLEAN=1; [ "${1:-}" = "--no-clean" ] && CLEAN=0

bash "${DIR}/prepare.sh"
bash "${DIR}/run.sh"
bash "${DIR}/verify.sh"
if [ "$CLEAN" = 1 ]; then bash "${DIR}/cleanup.sh"; else
  printf '\n(--no-clean) note: verify destroys the VM in step C, but the built image\nstays in the store (`delonix vm image ls`). To boot another one:\n  delonix vm create outra --disk my-base:1.0\n'
fi
