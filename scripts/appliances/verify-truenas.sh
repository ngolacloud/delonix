#!/bin/bash
# Boot the TrueNAS image, give it a data disk, and prove the chain the
# `delonix-provider-truenas` crate depends on: a pool called `tank`.
#
#   verify-truenas.sh [image.qcow2]
#   DELONIX_LIVE_TEST=1 verify-truenas.sh      # also run the provider's live test
#
# Why this script exists at all: `build-truenas.sh` installs the OS and stops
# there, so the image it publishes has NO data pool -- correctly, because a
# pool lives on a data disk and the image is one disk, the boot disk. Until
# this script, nothing in the repo created one, and
# `crates/providers/delonix-provider-truenas/tests/live.rs` asks for a pool
# named `tank`: it could be listed as `ignored`, never as `passed`.
#
# A note on diagnostics, measured on 2026-12-18: this appliance writes NOTHING
# to the serial port (the install leaves the console on tty0), so `-serial` is
# captured here and will be empty. A failure is diagnosed from the API, not
# from a boot log that was never going to have one.
set -uo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
OUT=${OUT_DIR:-$(pwd)}
POOL=${POOL_NAME:-tank}
DATA_GB=${DATA_GB:-8}
MEM=${MEM:-6144}
PASSWORD=${PASSWORD:-delonix-admin}
# Serials, not device names: `pool.create` refuses disks that report the same
# serial, and two plain `-drive if=virtio` disks both report none. See
# truenas_pool.py for the NAS's own error. Distinct serials keep that guard
# armed instead of overriding it, and they are what the helper selects on, so
# the data disk is chosen by what we stamped on it and never by enumeration
# order.
BOOT_SERIAL=${BOOT_SERIAL:-DLX-BOOT-0001}
DATA_SERIAL=${DATA_SERIAL:-DLX-DATA-0001}

IMG=${1:-}
if [ -z "$IMG" ]; then
  IMG=$(ls -1t "$OUT"/truenas*.qcow2 2>/dev/null | grep -v -- '-check' | head -1)
  # An imported image no longer sits in $OUT: the engine keeps it in its store.
  [ -n "$IMG" ] || IMG=$(ls -1t "${XDG_DATA_HOME:-$HOME/.local/share}"/delonix/vm-images/truenas*.qcow2 2>/dev/null | head -1)
fi
[ -f "${IMG:-}" ] || {
  echo "!! no TrueNAS image found (looked in $OUT and the engine's vm-images store)"
  echo "   build one: scripts/appliances/build-truenas.sh"
  exit 1
}
echo "==> image: $IMG"

OKS=0; FAILS=0
ok()  { echo "TRUENAS-VERIFY OK   $1"; OKS=$((OKS+1)); }
bad() { echo "TRUENAS-VERIFY FAIL $1"; FAILS=$((FAILS+1)); }

# A host port something else already owns is the one way this check reports a
# false OK: every probe below would be answered by that owner and the pool
# would be recorded as created inside a guest that never booted. QEMU does not
# fail on a busy `hostfwd` -- it warns and carries on with no forward. Nobody
# pinned this number, so moving it is the right answer.
PORT=$("$HERE/free-port.sh" 19443) || { echo "!! no free host port near 19443"; exit 1; }
OVL="$OUT/truenas-verify-check.qcow2"
DATA="$OUT/truenas-verify-data.qcow2"
LOG="$OUT/truenas-verify-serial.log"
PIDFILE="$OUT/truenas-verify.pid"
rm -f "$OVL" "$DATA" "$LOG" "$PIDFILE"
cleanup() {
  [ -f "$PIDFILE" ] && kill "$(cat "$PIDFILE")" 2>/dev/null
  rm -f "$OVL" "$DATA" "$PIDFILE"
}
trap cleanup EXIT
# An overlay, so the verification never writes into the image we publish; and
# a fresh data disk every run, so "the pool was created" is never yesterday's
# pool being found again.
qemu-img create -q -f qcow2 -b "$IMG" -F qcow2 "$OVL"
qemu-img create -q -f qcow2 "$DATA" "${DATA_GB}G"

if [ -w /dev/kvm ]; then ACCEL=(-enable-kvm -cpu host); else
  echo "==> /dev/kvm not available: falling back to TCG (slow)"; ACCEL=(-cpu max); fi

echo "==> booting with a ${DATA_GB}G data disk (API forwarded to 127.0.0.1:$PORT)"
qemu-system-x86_64 "${ACCEL[@]}" -m "$MEM" -smp 2 \
  -drive if=none,id=d0,file="$OVL",format=qcow2 \
  -device virtio-blk-pci,drive=d0,serial="$BOOT_SERIAL" \
  -drive if=none,id=d1,file="$DATA",format=qcow2 \
  -device virtio-blk-pci,drive=d1,serial="$DATA_SERIAL" \
  -netdev "user,id=n0,hostfwd=tcp::$PORT-:443" -device virtio-net-pci,netdev=n0 \
  -display none -serial "file:$LOG" -pidfile "$PIDFILE" \
  2> >(tee "$OUT/truenas-verify-qemu.err" >&2) &
for _ in 1 2 3 4 5; do
  sleep 1
  if grep -q 'Could not set up host forwarding rule' "$OUT/truenas-verify-qemu.err" 2>/dev/null; then
    echo "!! QEMU could not forward 127.0.0.1:$PORT into the guest"; exit 1
  fi
done

URL="https://127.0.0.1:$PORT"
export TRUENAS_PASSWORD=$PASSWORD
api() { curl -sk --max-time 20 -u "truenas_admin:$PASSWORD" "$URL/api/v2.0$1"; }

# 1. The middleware answers. Also the gate on everything below, so a dead
#    guest fails here and not as six confusing failures.
waited=0
while [ "$waited" -lt "${API_DEADLINE:-600}" ]; do
  code=$(curl -sk -o /dev/null -w '%{http_code}' --max-time 5 "$URL/api/v2.0/system/info" 2>/dev/null)
  [ "$code" != "000" ] && break
  kill -0 "$(cat "$PIDFILE" 2>/dev/null || echo 0)" 2>/dev/null || { echo "!! the guest died after ${waited}s"; break; }
  sleep 10; waited=$((waited+10))
done
if [ "${code:-000}" = "000" ]; then
  bad "the API never answered on $URL after ${waited}s"
  echo "==== truenas verification: $OKS ok, $FAILS failed"
  exit 1
fi
ok "the appliance serves its API after ~${waited}s (HTTP $code before credentials)"

ver=$(api /system/info | sed -n 's/.*"version": *"\([^"]*\)".*/\1/p')
[ -n "$ver" ] && ok "the API authenticates and reports TrueNAS $ver" \
              || bad "the API did not answer /system/info with credentials"

# 2. The PUBLISHED image must carry no data pool: if it did, every clone of it
#    would come up believing it owns the same one.
pools=$(api /pool)
case "$pools" in
  "[]") ok "the published image carries no data pool" ;;
  *)    bad "the image already has a pool: $(echo "$pools" | head -c 120)" ;;
esac

# 3. The disks arrive with the serials we stamped, which is what makes the
#    NAS's duplicate-serial guard pass and the data disk selectable by name.
serials=$(api /disk | python3 -I -c '
import sys, json
want = sys.argv[1:]
disks = json.load(sys.stdin)
for w in want:
    print(sum(1 for d in disks if (d.get("serial") or "") == w), end=" ")' "$BOOT_SERIAL" "$DATA_SERIAL")
read -r got_boot got_data <<< "$serials"
[ "$got_boot" = 1 ] && [ "$got_data" = 1 ] \
  && ok "the NAS sees both disks with distinct serials ($BOOT_SERIAL, $DATA_SERIAL)" \
  || bad "serials not as stamped (boot=$got_boot data=$got_data occurrences in /disk)"

# 4. The guard fires. A refusal nobody has seen refuse is not a guard: pointing
#    the helper at the BOOT disk must stop, and stop before any job is created.
if out=$("$HERE/truenas_pool.py" "$URL" "${POOL}-must-not-exist" "$BOOT_SERIAL" 2>&1); then
  bad "the helper accepted the BOOT disk -- it would have wiped the appliance"
else
  case "$out" in
    *"is the BOOT disk"*) ok "the helper refuses the boot disk, by the NAS's own answer" ;;
    *) bad "the helper refused the boot disk for the wrong reason: $(echo "$out" | tail -1)" ;;
  esac
fi
case "$(api /pool)" in "[]") ok "that refusal created nothing" ;;
  *) bad "the refused run left a pool behind" ;; esac

# 5. The pool itself.
if "$HERE/truenas_pool.py" "$URL" "$POOL" "$DATA_SERIAL"; then
  ok "the helper created the pool $POOL"
else
  bad "the helper could not create the pool $POOL"
fi
status=$(api /pool | python3 -I -c '
import sys, json
p = [x for x in json.load(sys.stdin) if x["name"] == sys.argv[1]]
print("%s healthy=%s" % (p[0]["status"], p[0]["healthy"]) if p else "ABSENT")' "$POOL")
case "$status" in
  "ONLINE healthy=True") ok "$POOL is ONLINE and healthy" ;;
  *) bad "$POOL is $status" ;;
esac
case "$(api "/pool/dataset/id/$POOL")" in
  *"\"mountpoint\": \"/mnt/$POOL\""*) ok "$POOL is mounted at /mnt/$POOL, where the provider writes datasets" ;;
  *) bad "$POOL is not mounted at /mnt/$POOL" ;;
esac

# 6. Idempotent: the second run must find it, not build a second one.
if "$HERE/truenas_pool.py" "$URL" "$POOL" "$DATA_SERIAL" | grep -q "already exists"; then
  ok "a second run finds the pool instead of creating one"
else
  bad "a second run did not report the pool as existing"
fi

# 7. The payoff, and the only stage that measures DELONIX rather than the
#    appliance: the provider's own live test, which has never had a target to
#    run against. Opt-in, because it compiles a crate.
if [ "${DELONIX_LIVE_TEST:-0}" = 1 ]; then
  echo "==> running the provider's live test against this appliance"
  if DELONIX_TRUENAS_TEST_URL="$URL" \
     DELONIX_TRUENAS_TEST_USER=truenas_admin \
     DELONIX_TRUENAS_TEST_PASS="$PASSWORD" \
     DELONIX_TRUENAS_TEST_POOL="$POOL" \
     cargo test --manifest-path "$HERE/../../Cargo.toml" \
       -p delonix-provider-truenas --test live -- --ignored --nocapture; then
    ok "delonix-provider-truenas's live test passes against this appliance"
  else
    bad "delonix-provider-truenas's live test failed against this appliance"
  fi
else
  echo "==> skipping the provider's live test (DELONIX_LIVE_TEST=1 to run it)"
fi

echo "==== truenas verification: $OKS ok, $FAILS failed"
[ "$FAILS" = 0 ] || exit 1
