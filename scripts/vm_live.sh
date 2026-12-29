#!/usr/bin/env bash
# Drives the VM verbs against a guest that really boots. Exits 1 when one fails.
set -uo pipefail
BIN=$(realpath "$1"); export DELONIX_ROOT=${RUNNER_TEMP:-/tmp}/vml DELONIX_NET_RUNTIME_DIR=/tmp/vml
mkdir -p "$DELONIX_ROOT" "$DELONIX_NET_RUNTIME_DIR"; failed=0
# A file and not a function: `timeout` can only run a program.
mkdir -p "$DELONIX_ROOT/bin"; PATH="$DELONIX_ROOT/bin:$PATH"
printf '#!/bin/sh\nexec systemd-run --user --scope -q -p Delegate=yes "%s" "$@"\n' "$BIN" >"$DELONIX_ROOT/bin/dlx"
chmod +x "$DELONIX_ROOT/bin/dlx"
check() { # name want cmd...
  local n=$1 want=$2 out rc s=$SECONDS; shift 2
  out=$(timeout 420 "$@" 2>&1); rc=$?
  if [ "$rc" = "$want" ]; then echo "PASS rc=$rc $((SECONDS - s))s | $n"
  else echo "FAIL rc=$rc/$want $((SECONDS - s))s | $n"; tail -n 20 <<<"$out" | sed 's/^/    /'; failed=1; fi
}
check "providers on this host" 0 dlx provider ls
check "pull the base image" 0 dlx vm image pull ghcr.io/ngolacloud/delonix-vm-base:ubuntu-24.04 --name base
check "create, and the guest answers" 0 dlx vm create v1 --disk base --backend cloud-hypervisor --vcpus 2 --memory 2G --wait --boot-timeout 300
check "listed as running" 0 bash -c 'dlx vm ls | grep v1 | grep -q Running'
check "pause" 0 dlx vm pause v1
check "unpause" 0 dlx vm unpause v1
check "stop" 0 dlx vm stop v1
check "snapshot" 0 dlx vm snapshot create v1 s1
check "restore" 0 dlx vm snapshot restore v1 s1
disk="$DELONIX_ROOT/vms/v1.qcow2"
check "no snapshot goes inside the disk" 1 grep -q "Snapshot list" <(qemu-img info "$disk")
check "a snapshot left inside by an older engine" 0 qemu-img snapshot -c old1 "$disk"
check "start, and the guest answers" 0 dlx vm start v1 --wait
check "both snapshots are listed" 0 bash -c '[ "$(dlx vm snapshot ls v1 | grep -cxE "s1|old1")" = 2 ]'
check "stop again" 0 dlx vm stop v1
check "restore the old one" 0 dlx vm snapshot restore v1 old1
check "start from it, and the guest answers" 0 dlx vm start v1 --wait
check "a second VM under the same name is not made" 0 bash -c 'dlx vm create v1 --disk base --backend cloud-hypervisor --vcpus 2 --memory 2G; [ "$(dlx vm ls | grep -c "^v1 ")" = 1 ]'
check "rm" 0 dlx vm rm -f v1
check "rm of a missing VM" 4 dlx vm rm v1
check "no hypervisor process left" 1 pgrep -x cloud-hypervis
exit $failed
