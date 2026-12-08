#!/usr/bin/env bash
# =============================================================================
# Live proof — ADR-0121: a VM on an engine network may leave the MAC pin and
# use granted source prefixes, granted by the node policy, never the request.
#
# Boots TWO native Cloud Hypervisor microVMs on an ISOLATED state root (its own
# holder, its own `bridge dlxspoof` table, its own policy.json — nothing of the
# caller's root is touched) and proves, by the table's own counters:
#
#   D3  no policy: `--allow-mac-spoofing` / `--allow-source` are refused (77,
#       DX-7801), nothing is built, and the refusal is a `vm` event; with a
#       policy, a prefix outside the grant is still refused.
#   D1  the granted VM's tap is in `@ports` and NOT in `@macports`; the control
#       VM's tap is in both.
#   D2  the granted prefix is in `@srcpfx` for that tap only.
#   The three counter leaves — five raw frames with a nested guest's MAC, sent
#   from inside each guest:
#       control VM            → +5 on the MAC drop
#       granted, src in grant → +0 on the MAC drop, +0 on the source drop
#       granted, src outside  → +0 on the MAC drop, +5 on the source drop
#   A stop takes the tap out of the table; a start puts the grant back.
#   Step 5, the manifest: `nest` destroyed and re-created by `vm apply -f` with
#       `network: { allowMacSpoofing, allowedSources }` — refused without the
#       policy (77, nothing built), and with it the same sets as the flags.
#
# Usage:  ./vm-native-ch-nested-mac.sh [path-to-delonix]
# Env:    SEED_FROM  state root holding the base image (default: ~/.local/share/delonix)
#         DLX_IMAGE  base image (default: delonix-vm-base:ubuntu-24.04)
#         KEEP=1     keep the VMs and the work dir for inspection
# Needs:  /dev/kvm, cloud-hypervisor, nsenter, nft (the holder's), python3, ssh-keygen.
# Exit:   0 every check passed, 1 at least one FAILED, 2 preflight failed.
# =============================================================================
set -u
B="${1:-$(command -v delonix || echo "$HOME/.local/bin/delonix")}"
SEED_FROM="${SEED_FROM:-$HOME/.local/share/delonix}"
IMG="${DLX_IMAGE:-delonix-vm-base:ubuntu-24.04}"
WORK="$(mktemp -d /tmp/dlxnmac.XXXXXX)"
ROOT="$WORK/root"
KEY="$WORK/key"
GRANT=10.77.0.0/24
INSIDE=10.77.0.5
OUTSIDE=10.88.0.5
NESTED_MAC=02:42:ac:11:00:99
PASS=0; FAIL=0
log(){ echo "$*"; }
ok(){ log "PASS: $*"; PASS=$((PASS+1)); }
bad(){ log "FAIL: $*"; FAIL=$((FAIL+1)); }
die(){ log "ABORT: $*"; exit 2; }
dl(){ DELONIX_ROOT="$ROOT" "$B" "$@"; }
gx(){ local vm=$1; shift; timeout 60 env DELONIX_ROOT="$ROOT" "$B" vm ssh "$vm" --identity "$KEY" -- "$@" 2>/dev/null; }
wait_ssh(){ for _ in $(seq 1 60); do gx "$1" true >/dev/null 2>&1 && return 0; sleep 3; done; return 1; }
hx(){ nsenter -t "$(cat "$ROOT/ingress/holder.pid")" -U -n --preserve-credentials "$@"; }
in_set(){ hx nft list set bridge dlxspoof "$1" 2>/dev/null | grep -c -- "$2"; }
tap_of(){ python3 -c 'import sys
h=0x811c9dc5
for b in sys.argv[1].encode(): h=((h^b)*0x01000193)&0xffffffff
print("vt%08x"%h)' "$1"; }
cleanup(){
  [ "${KEEP:-0}" = "1" ] && { log "KEEP=1: work dir $WORK"; return; }
  dl vm destroy ctl -f >/dev/null 2>&1; dl vm destroy nest -f >/dev/null 2>&1
  dl net netns down >/dev/null 2>&1; rm -rf "$WORK"
}
trap cleanup EXIT

# The MAC drop and the IPv4 source drop of the `pre` chain, by their rule text.
counters(){ hx nft list chain bridge dlxspoof pre | python3 -c '
import sys,re
mac=ip=None
for l in sys.stdin:
    m=re.search(r"counter packets (\d+)",l)
    if not m: continue
    if "@macports" in l and "ether saddr" in l and "drop" in l: mac=int(m.group(1))
    elif "@ports" in l and "ether type ip " in l and l.strip().endswith("drop"): ip=int(m.group(1))
print(mac, ip)'; }

# One raw Ethernet/IPv4/UDP frame per send, from inside the guest: exactly N
# frames on the wire, so a counter delta is a count, not an estimate.
SENDER=$(base64 -w0 <<'PY'
import socket,struct,sys
iface,smac,sip,dip,n=sys.argv[1],sys.argv[2],sys.argv[3],sys.argv[4],int(sys.argv[5])
def csum(b):
    s=sum(struct.unpack("!%dH"%(len(b)//2),b)); s=(s>>16)+(s&0xffff); s+=s>>16; return (~s)&0xffff
mac=bytes(int(x,16) for x in smac.split(":"))
payload=b"adr0121"
udp=struct.pack("!HHHH",40000,9,8+len(payload),0)+payload
iph=struct.pack("!BBHHHBBH4s4s",0x45,0,20+len(udp),1,0,64,17,0,socket.inet_aton(sip),socket.inet_aton(dip))
iph=iph[:10]+struct.pack("!H",csum(iph))+iph[12:]
frame=b"\xff"*6+mac+b"\x08\x00"+iph+udp
s=socket.socket(socket.AF_PACKET,socket.SOCK_RAW); s.bind((iface,0))
for _ in range(n): s.send(frame)
PY
)
send(){ gx "$1" "echo $SENDER | base64 -d > /tmp/adr0121.py && sudo -n python3 /tmp/adr0121.py $2 $NESTED_MAC $3 $4 5"; }
leaf(){ # label vm src expect(mac|pass|ip)
  local vm=$2 m0 i0 m1 i1 dm di nic gw
  nic=$(gx "$vm" "ls /sys/class/net | grep -v lo | head -1")
  gw=$(gx "$vm" "ip route show default | awk '/via/{print \$3; exit}'")
  read -r m0 i0 < <(counters); send "$vm" "$nic" "$3" "$gw" >/dev/null; sleep 1; read -r m1 i1 < <(counters)
  dm=$((m1-m0)); di=$((i1-i0)); log "$1: MAC drop +$dm, source drop +$di (5 frames from $NESTED_MAC / $3)"
  case $4 in
    mac)  [ "$dm" -ge 5 ] && ok "$1: dropped by the MAC pin" || bad "$1: expected the MAC drop" ;;
    pass) [ "$dm" -eq 0 ] && [ "$di" -eq 0 ] && ok "$1: passed both rules" || bad "$1: expected to pass" ;;
    ip)   [ "$dm" -eq 0 ] && [ "$di" -ge 5 ] && ok "$1: passed the MAC rule, dropped by the source pin" || bad "$1: expected the source drop only" ;;
  esac
}

log "=== PREFLIGHT"
[ -x "$B" ] || die "delonix not found at '$B'"
[ -r /dev/kvm ] && [ -w /dev/kvm ] || die "/dev/kvm not rw"
for t in cloud-hypervisor nsenter python3 ssh-keygen; do command -v $t >/dev/null || die "$t not in PATH"; done
"$B" --version | sed -n 3p
f="${IMG/:/_}"
[ -f "$SEED_FROM/vm-images/$f.qcow2" ] || die "no local base image $f in $SEED_FROM/vm-images"
mkdir -p "$ROOT/vm-images" && cp "$SEED_FROM/vm-images/$f.json" "$SEED_FROM/vm-images/$f.qcow2" "$ROOT/vm-images/"
ssh-keygen -q -t ed25519 -N '' -f "$KEY"

log "=== D3: no policy grants nothing"
out=$(dl vm create nest --disk "$IMG" --backend cloud-hypervisor --allow-mac-spoofing --ssh-key "@$KEY.pub" 2>&1); rc=$?
[ $rc -eq 77 ] && grep -q 'DX-7801' <<<"$out" && ok "MAC opt-out without a policy: refused (77, DX-7801)" || bad "MAC opt-out without a policy: rc=$rc"
out=$(dl vm create nest --disk "$IMG" --backend cloud-hypervisor --allow-source "$GRANT" --ssh-key "@$KEY.pub" 2>&1); rc=$?
[ $rc -eq 77 ] && ok "a prefix without a policy: refused (77)" || bad "a prefix without a policy: rc=$rc"
n=$(dl vm ls -a -o json 2>/dev/null | python3 -c 'import sys,json;print(len(json.load(sys.stdin)))' 2>/dev/null)
[ "$n" = "0" ] && ok "nothing was built" || bad "a refused create left a VM (vm ls -a: ${n:-?})"
[ "$(grep -c '"kind":"vm","action":"source-override-refused"' "$ROOT/events.jsonl" 2>/dev/null)" -ge 2 ] \
  && ok "each refusal is a vm event" || bad "refusal events missing"
printf '{"allowSourceCheckOptOut": true, "allowedSourcePrefixes": ["%s"]}' "$GRANT" > "$ROOT/policy.json"
out=$(dl vm create nest --disk "$IMG" --backend cloud-hypervisor --allow-source "$OUTSIDE/32" --ssh-key "@$KEY.pub" 2>&1); rc=$?
[ $rc -eq 77 ] && ok "a prefix outside the grant: refused (77)" || bad "a prefix outside the grant: rc=$rc"

log "=== boot: ctl (nothing granted) and nest (both grants)"
dl vm create ctl --disk "$IMG" --backend cloud-hypervisor --ssh-key "@$KEY.pub" --wait --boot-timeout 240 >"$WORK/ctl.log" 2>&1 \
  || die "ctl did not boot: $(tail -1 "$WORK/ctl.log")"
dl vm create nest --disk "$IMG" --backend cloud-hypervisor --allow-mac-spoofing --allow-source "$GRANT" \
  --ssh-key "@$KEY.pub" --wait --boot-timeout 240 >"$WORK/nest.log" 2>&1 || die "nest did not boot: $(tail -1 "$WORK/nest.log")"
TC=$(tap_of ctl); TN=$(tap_of nest); log "taps: ctl=$TC nest=$TN"

log "=== D1/D2: the sets"
[ "$(in_set ports "$TN")" = 1 ] && ok "nest: in @ports (its source pins stay)" || bad "nest: not in @ports"
[ "$(in_set macports "$TN")" = 0 ] && ok "nest: NOT in @macports" || bad "nest: still in @macports"
[ "$(in_set macports "$TC")" = 1 ] && ok "ctl: in @macports, as before" || bad "ctl: not in @macports"
[ "$(in_set srcpfx "\"$TN\" . $GRANT")" = 1 ] && ok "nest: $GRANT in @srcpfx" || bad "nest: prefix not in @srcpfx"
[ "$(in_set srcpfx "\"$TC\"")" = 0 ] && ok "ctl: no prefixes" || bad "ctl: has prefixes"
dl describe vm nest 2>/dev/null | grep -qE 'Allowed sources: *'"$GRANT" && ok "describe shows the grant" || bad "describe: no grant line"

log "=== the counter leaves"
wait_ssh ctl || die "ctl: no ssh"; wait_ssh nest || die "nest: no ssh"
leaf "ctl, nested MAC" ctl "$INSIDE" mac
leaf "nest, nested MAC, source inside the grant" nest "$INSIDE" pass
leaf "nest, nested MAC, source outside the grant" nest "$OUTSIDE" ip

log "=== stop takes the tap out; start puts the grant back"
dl vm stop nest >/dev/null 2>&1
[ "$(in_set ports "$TN")" = 0 ] && ok "after stop: nest's tap left the table" || bad "after stop: nest's tap still pinned"
dl vm start nest >/dev/null 2>&1
[ "$(in_set ports "$TN")" = 1 ] && [ "$(in_set macports "$TN")" = 0 ] && ok "after start: back in @ports, still out of @macports" || bad "after start: MAC pin state wrong"
[ "$(in_set srcpfx "\"$TN\" . $GRANT")" = 1 ] && ok "after start: the prefix is back" || bad "after start: prefix missing"

log "=== step 5: the same grants from a kind: VirtualMachine manifest"
dl vm destroy nest -f >/dev/null 2>&1
cat > "$WORK/nest.yaml" <<YAML
apiVersion: compute.delonix.io/v1beta1
kind: VirtualMachine
metadata:
  name: nest
spec:
  disk: $IMG
  network:
    allowMacSpoofing: true
    allowedSources: [$GRANT]
  cloudInit:
    sshKeys: ["@$KEY.pub"]
  provider:
    type: cloud-hypervisor
YAML
mv "$ROOT/policy.json" "$WORK/policy.json"
out=$(dl vm apply -f "$WORK/nest.yaml" 2>&1); rc=$?
[ $rc -eq 77 ] && grep -q 'DX-7801' <<<"$out" && ok "manifest without a policy: refused (77, DX-7801)" || bad "manifest without a policy: rc=$rc"
n=$(dl vm ls -a -o json 2>/dev/null | python3 -c 'import sys,json;print(sum(1 for v in json.load(sys.stdin) if v.get("name")=="nest"))' 2>/dev/null)
[ "$n" = "0" ] && ok "manifest refusal: nothing was built" || bad "manifest refusal left a VM (${n:-?})"
mv "$WORK/policy.json" "$ROOT/policy.json"
dl vm apply -f "$WORK/nest.yaml" >"$WORK/nest-apply.log" 2>&1 || bad "manifest apply with the policy: $(tail -1 "$WORK/nest-apply.log")"
for _ in $(seq 1 40); do [ "$(in_set ports "$TN")" = 1 ] && break; sleep 3; done
[ "$(in_set ports "$TN")" = 1 ] && [ "$(in_set macports "$TN")" = 0 ] && ok "manifest: in @ports, NOT in @macports" || bad "manifest: MAC pin state wrong"
[ "$(in_set srcpfx "\"$TN\" . $GRANT")" = 1 ] && ok "manifest: $GRANT in @srcpfx" || bad "manifest: prefix not in @srcpfx"
dl describe vm nest 2>/dev/null | grep -qE 'Allowed sources: *'"$GRANT" && ok "manifest: describe shows the grant" || bad "manifest: describe has no grant line"
wait_ssh nest || die "nest (manifest): no ssh"
leaf "nest (manifest), nested MAC, source inside the grant" nest "$INSIDE" pass
leaf "nest (manifest), nested MAC, source outside the grant" nest "$OUTSIDE" ip

log "=== SUMMARY: PASS=$PASS FAIL=$FAIL"
[ "$FAIL" -eq 0 ]
