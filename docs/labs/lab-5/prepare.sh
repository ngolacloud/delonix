#!/usr/bin/env bash
# Lab 5 · prepare — ensures the binary, a local VM image and clean ground.
# shellcheck disable=SC2034  # LAB_ID is read by _lib/common.sh (an external file)
LAB_ID=lab-5
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../_lib/common.sh
. "${DIR}/../_lib/common.sh"

log "checking prerequisites"
need python3
delonix_ok

NAME="lab5vm"
SNAP="clean"
# Pick a LOCAL VM image that runs cloud-init (an appliance has no cloud-init and
# no `delonix` account). `vm image ls -o json` is the stable source (ADR-0005),
# never the table. Preference: the small base image, then the Kubernetes one,
# then any other cloud-init image. Pinning it keeps the run reproducible and
# downloads nothing.
IMG="$("${DELONIX}" vm image ls -o json 2>/dev/null | python3 -c '
import sys, json
try: imgs = [i for i in json.load(sys.stdin) or [] if i.get("cloud_init") is not False]
except Exception: imgs = []
rank = lambda i: (0 if i["name"].startswith("delonix-vm-base:") else
                  1 if i["name"].startswith("delonix-vm-k8s:") else 2, i["name"])
print(sorted(imgs, key=rank)[0]["name"] if imgs else "")
')"
[ -n "$IMG" ] || die "there is no local cloud-init VM image. Pull one first, e.g.: ${DELONIX} vm image pull ghcr.io/angolardevops/delonix-vm-base:ubuntu-24.04"
state_set NAME "$NAME"
state_set SNAP "$SNAP"
state_set IMG  "$IMG"

# Idempotence: destroy leftovers from a previous run (disk+snapshots+record).
if [ -n "$(vm_field "$NAME" status)" ] || "${DELONIX}" describe vm "$NAME" >/dev/null 2>&1; then
  warn "VM '${NAME}' already existed — destroying it (vm destroy takes disk+snapshots+record)"
  remove_or_die "leftover VM ${NAME}" 120 "${DELONIX}" vm destroy "$NAME" -f
fi

ok "prepared — vm=${NAME} image=${IMG} snapshot=${SNAP}"
