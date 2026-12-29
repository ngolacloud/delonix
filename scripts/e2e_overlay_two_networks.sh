#!/usr/bin/env bash
# Two rootless nodes in Docker containers, two encrypted overlay networks over one
# tunnel (ADR-0154, first step). Needs only Docker and a Linux `delonix`:
#
#   scripts/e2e_overlay_two_networks.sh target/debug/delonix
#
# Each node is its own container with its own slirp, holder and WireGuard key. It
# creates and removes only the containers `dlx-overlay-a` and `dlx-overlay-b`.
# Every negative check is about a packet or a line that must be ABSENT, so each has
# a positive one beside it: a node that is simply broken fails here.
set -uo pipefail
BIN=$(realpath "${1:?usage: $0 <linux delonix binary>}")
A=dlx-overlay-a; B=dlx-overlay-b
TMP=$(mktemp)
trap 'rm -f "$TMP"; docker rm -fv $A $B >/dev/null 2>&1' EXIT
node(){ docker run -d --privileged --name "$1" -v /home/dlx -v "$BIN:/usr/local/bin/delonix:ro" ubuntu:24.04 bash -c '
  export DEBIAN_FRONTEND=noninteractive
  apt-get update -qq && apt-get install -y -qq --no-install-recommends iproute2 nftables \
    wireguard-tools slirp4netns uidmap iputils-ping ca-certificates conntrack procps
  useradd dlx; chown dlx: /home/dlx; mount --make-rshared /; touch /ready; exec sleep infinity' >/dev/null; }
node $A && node $B || exit 1
for _ in $(seq 90); do docker exec $A test -e /ready && docker exec $B test -e /ready && break; sleep 2; done
P=0; F=0
ok(){ P=$((P+1)); echo "  ok   $1"; }; bad(){ F=$((F+1)); echo "  FAIL $1"; }
yes(){ local w="$1"; shift; if "$@" >"$TMP" 2>&1; then ok "$w"; else bad "$w"; tail -4 "$TMP"; fi; }
no(){ local w="$1"; shift; if "$@" >"$TMP" 2>&1; then bad "$w (passed)"; else ok "$w"; fi; }
on(){ local n="$1"; shift; docker exec -u dlx -e DELONIX_ALLOW_UNENFORCED_LIMITS=1 -e HOME=/home/dlx -w /home/dlx "$n" "$@"; }
d(){ local n="$1"; shift; on "$n" delonix "$@"; }
inh(){ local n="$1"; shift; on "$n" sh -c 'nsenter -t $(cat ~/.local/share/delonix/ingress/holder.pid) -U -m -n --preserve-credentials "$@"' x "$@"; }
lacks(){ local w="$1" pat="$2" o; shift 2; if ! o=$("$@" 2>&1); then bad "$w (could not look: $o)"; elif grep -q "$pat" <<<"$o"; then bad "$w"; else ok "$w"; fi; }
png(){ d "$1" container exec "$2" ping -c3 -W2 "$3"; }
IA=$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' $A)
IB=$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' $B)
d $A network node init >/dev/null; d $B network node init >/dev/null
KA=$(d $A network node key | tr -d '\r\n'); KB=$(d $B network node key | tr -d '\r\n')
echo "nodes $IA ${KA:0:6}  $IB ${KB:0:6}"
mk(){ local n="$1"; shift; d "$n" network create "$@" --driver overlay; }
echo "== blue: both nodes name each other; red: only B names A"
yes "A blue" mk $A blue --vni 100 --subnet 10.201.0.0/16 --wg-ip 10.99.0.1 --peer "$IB=$KB=10.99.0.2"
yes "B blue" mk $B blue --vni 100 --subnet 10.201.0.0/16 --wg-ip 10.99.0.2 --peer "$IA=$KA=10.99.0.1"
yes "A red (second network, no peer)" mk $A red --vni 200 --subnet 10.202.0.0/16 --wg-ip 10.99.0.1
yes "B red (second network)" mk $B red --vni 200 --subnet 10.202.0.0/16 --wg-ip 10.99.0.2 --peer "$IA=$KA=10.99.0.1"
echo "== refusals"
no "same subnet" mk $A x1 --vni 300 --subnet 10.201.0.0/16
no "same VNI" mk $A x2 --vni 100 --subnet 10.203.0.0/16
no "peer without a key, rootless" mk $A x3 --vni 301 --subnet 10.203.0.0/16 --peer "$IB"; tail -2 "$TMP"
lacks "the refused left no record" x on $A ls /home/dlx/.local/share/delonix/networks
echo "== workloads"
d $A network create plain >/dev/null; yes "keeper" d $A container run -d --net plain --name keeper busybox:1.36 sleep 86400
for n in "$A blue ab 10.201.0.11" "$B blue bb 10.201.0.12" "$A red ar 10.202.0.11" "$B red br 10.202.0.12"; do set -- $n
  yes "$3" d $1 container run -d --net $2 --ip $4 --name $3 busybox:1.36 sleep 86400; done
inh $A wg show wgo0 | sed 's/^/    /'; inh $A ip -br link show type wireguard
echo "== traffic"
yes "blue A->B" png $A ab 10.201.0.12
yes "blue B->A" png $B bb 10.201.0.11
c0(){ inh $A nft list chain ip dlxing dlxinput 2>/dev/null || inh $A nft list chain inet dlxing dlxinput; }
no "red B->A: A does not name B" png $B br 10.202.0.11
c0 | grep 4789
echo "== A names B in red (manifest converge)"
man(){ printf 'apiVersion: networking.delonix.io/v1alpha1\nkind: Network\nmetadata: {name: red}\nspec:\n  driver: overlay\n  vni: 200\n  subnet: 10.202.0.0/16\n  wgIp: 10.99.0.1\n  peers: [%s]\n' "$1" | docker exec -i -u dlx $A sh -c 'cat > /home/dlx/red.yaml'; d $A stack apply -f /home/dlx/red.yaml; }
yes "apply with the peer" man "\"$IB=$KB=10.99.0.2\""
yes "red B->A" png $B br 10.202.0.11
yes "red A->B" png $A ar 10.202.0.12
echo "== A drops B from red"
yes "apply without the peer" man ""
no "red B->A" png $B br 10.202.0.11
yes "blue A->B still up" png $A ab 10.201.0.12
echo "== an interface of an older version is replaced, and so is an old control plane"
inh $A ip link add wgo000064 type wireguard; yes "reload" d $A network reload blue
lacks "the old interface is gone" wgo000064 inh $A ip -br link
yes "blue A->B after reload" png $A ab 10.201.0.12
old=$(on $A pgrep -f 'netns control'); on $A kill $old; yes "a new control plane" d $A net netns up
lacks "the old control plane is gone" "^$old$" on $A pgrep -f 'netns control'
yes "blue A->B after the control plane" png $A ab 10.201.0.12
echo "== the node's network infra is gone, as after a reboot (#1701)"
d $A container stop -t 0 keeper ab ar >/dev/null; yes "A infra down" d $A net netns down
yes "a workload of blue starts" d $A container start ab
yes "blue A->B, with no network reload" png $A ab 10.201.0.12
yes "blue B->A" png $B bb 10.201.0.11
for c in keeper ar; do yes "$c starts" d $A container start $c; done
echo "== B as an older version leaves it: one interface per network"
on $B cat /home/dlx/.local/share/delonix/wg/node.key | docker exec -i -u dlx $B sh -c 'umask 077; cat > /tmp/k'
yes "B rebuilt the old way" inh $B sh -c "ip link del wgo0; ip link add wgo000064 type wireguard; wg set wgo000064 private-key /tmp/k listen-port 51820 peer $KA endpoint $IA:51820 allowed-ips 10.99.0.1/32 persistent-keepalive 25; ip addr add 10.99.0.2/24 dev wgo000064; ip link set wgo000064 up"
yes "blue A->B, new to old" png $A ab 10.201.0.12
yes "blue B->A, old to new" png $B bb 10.201.0.11
echo "== removal"
d $A container rm -f ab >/dev/null; yes "A network rm blue" d $A network rm blue
lacks "B left the tunnel with the last network naming it" "$KB" inh $A wg show wgo0
d $A container rm -f ar >/dev/null; yes "A network rm red" d $A network rm red
lacks "no encrypted network, no tunnel" wgo inh $A ip -br link
echo "passed $P failed $F"
[ "$F" -eq 0 ]
