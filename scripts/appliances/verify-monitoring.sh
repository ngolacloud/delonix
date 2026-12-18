#!/bin/bash
# Boot the monitoring image and prove it does what it promises -- not merely
# that two ports answer, which is all verify-boot.sh can say.
#
#   verify-monitoring.sh [image.qcow2]
#
# The image is built from images/monitoring/Vmfile (`delonix vm image build -f
# images/monitoring/vm.yaml`); give this script the qcow2 that build registered.
#
# Prometheus, Alertmanager, Loki and the exporters listen on 127.0.0.1 inside
# the guest, so they cannot be probed from the host. Grafana reaches them over
# loopback, which makes Grafana the honest witness: a datasource that answers
# through it is a datasource an operator will actually be able to use.
#
# The image carries no database and no password; monitoring-first-boot makes
# them on each VM. So this boots it twice over:
#   * VM a gets an admin password through cloud-init (/etc/delonix/admin-password,
#     the way the appliance verb of ADR-0144 will give it), and every check of
#     the stack runs against it;
#   * VM b gets none. Its first boot generates one; the disk is read for it, and
#     VM b is booted a SECOND time, which proves the later boots start the stack
#     too, and that the generated logins work.
# The two VMs must end up with different database passwords.
#
# Every check is a claim the README makes. A check that cannot fail is not one.
set -uo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
OUT=${OUT_DIR:-$(pwd)}
IMG=${1:-$(ls -1t "$OUT"/monitoring-*.qcow2 2>/dev/null | grep -v -- '-check' | head -1)}
[ -f "${IMG:-}" ] || { echo "!! no monitoring image found (looked in $OUT)"; exit 1; }

export LIBGUESTFS_BACKEND=${LIBGUESTFS_BACKEND:-direct}
if [ -z "${SUPERMIN_KERNEL:-}" ] && [ ! -r "/boot/vmlinuz-$(uname -r)" ]; then
  for k in $(ls -1r /boot/vmlinuz-* 2>/dev/null); do
    kv=${k#/boot/vmlinuz-}
    if [ -r "$k" ] && [ -d "/lib/modules/$kv" ]; then export SUPERMIN_KERNEL=$k SUPERMIN_MODULES=/lib/modules/$kv; break; fi
  done
fi
gf_cat()    { printf 'cat %s\n' "$2" | guestfish --ro -a "$1" -i 2>/dev/null; }
gf_exists() { printf 'exists %s\n' "$2" | guestfish --ro -a "$1" -i 2>/dev/null | grep -q true; }

rc=0
ok()   { echo "OK   $1"; }
bad()  { echo "FAIL $1"; rc=1; }
check() { if eval "$2" >/dev/null 2>&1; then ok "$1"; else bad "$1"; fi; }
# A Prometheus fact appears at the next scrape (every 15 s), not at a fixed delay:
# ask again for up to 90 s. A target that is never scraped still fails.
check_until() { local i; for i in $(seq 1 18); do eval "$2" >/dev/null 2>&1 && { ok "$1"; return; }; sleep 5; done; bad "$1"; }

# --- what the image must NOT carry, read from the disk before any boot --------
for f in /etc/zabbix/web/zabbix.conf.php /var/lib/grafana/grafana.db /etc/delonix/monitoring/initialised /root/monitoring-admin.txt; do
  if gf_exists "$IMG" "$f"; then bad "the image does not carry $f"; else ok "the image does not carry $f"; fi
done
check "the image's zabbix_server.conf has no DBPassword" \
  "! gf_cat '$IMG' /etc/zabbix/zabbix_server.conf | grep -q '^DBPassword='"
check "the image's grafana.ini sets no admin_password" \
  "! gf_cat '$IMG' /etc/grafana/grafana.ini | grep -q '^admin_password'"
check "monitoring-first-boot is in the image" "gf_exists '$IMG' /usr/local/sbin/monitoring-first-boot"
check "sudoers drop-in gives delonix passwordless sudo" \
  "gf_cat '$IMG' /etc/sudoers.d/90-delonix | grep -q 'delonix ALL=(ALL) NOPASSWD:ALL'"
check "sudoers drop-in is root's and 0440 (sudo ignores it otherwise)" \
  "printf 'stat /etc/sudoers.d/90-delonix\\n' | guestfish --ro -a '$IMG' -i 2>/dev/null | tr -d ' ' | grep -Fx -e uid:0 -e gid:0 -e mode:33056 | wc -l | grep -qx 3"

ZP=${ZP:-18081}; GP=${GP:-13000}; SP=${SP:-11514}; FP=${FP:-12055}
PIDF="$OUT/monitoring-verify.pid"
OVL_A="$OUT/monitoring-verify-a.qcow2"; OVL_B="$OUT/monitoring-verify-b.qcow2"
SEED="$OUT/.monitoring-verify-seed.iso"; SEED_B="$OUT/.monitoring-verify-seed-b.iso"; TMP=$(mktemp -d)
rm -f "$OVL_A" "$OVL_B" "$PIDF" "$SEED" "$SEED_B"
qemu-img create -q -f qcow2 -b "$IMG" -F qcow2 "$OVL_A"
qemu-img create -q -f qcow2 -b "$IMG" -F qcow2 "$OVL_B"
stop_vm() { kill "$(cat "$PIDF" 2>/dev/null)" 2>/dev/null; for i in $(seq 1 30); do kill -0 "$(cat "$PIDF" 2>/dev/null)" 2>/dev/null || break; sleep 1; done; rm -f "$PIDF"; }
trap 'stop_vm; rm -rf "$TMP"; rm -f "$OVL_A" "$OVL_B" "$SEED" "$SEED_B"' EXIT
if [ -w /dev/kvm ]; then ACCEL=(-enable-kvm -cpu host); else ACCEL=(-cpu max); fi
boot_vm() { # boot_vm OVERLAY NAME [SEED]
  local seed=()
  [ -n "${3:-}" ] && seed=(-drive file="$3",if=virtio,format=raw,readonly=on)
  qemu-system-x86_64 "${ACCEL[@]}" -m 4096 -smp 2 \
    -drive file="$1",if=virtio,format=qcow2 "${seed[@]}" \
    -netdev "user,id=n0,hostfwd=tcp::$ZP-:80,hostfwd=tcp::$GP-:3000,hostfwd=udp::$SP-:1514,hostfwd=tcp::$SP-:1514,hostfwd=udp::$FP-:2055" -device virtio-net-pci,netdev=n0 \
    -display none -serial "file:$OUT/monitoring-verify-$2-serial.log" -pidfile "$PIDF" -daemonize
  echo "==> VM $2: waiting for Grafana"
  for i in $(seq 1 120); do
    curl -sf -m 3 "http://127.0.0.1:$GP/api/health" >/dev/null && return 0
    sleep 5
  done
  echo "!! VM $2: Grafana never answered"; return 1
}
Z="http://127.0.0.1:$ZP/api_jsonrpc.php"; H='Content-Type: application/json-rpc'
zbx_login() { curl -s -m 20 "$Z" -H "$H" -d "{\"jsonrpc\":\"2.0\",\"method\":\"user.login\",\"params\":{\"username\":\"Admin\",\"password\":\"$1\"},\"id\":1}"; }
graf_code() { curl -s -o /dev/null -m 20 -w '%{http_code}' -u "admin:$1" "http://127.0.0.1:$GP/api/datasources"; }

# --- VM a: an admin password given at creation ---------------------------------
PASS="verify-$(openssl rand -hex 8)"
printf '#cloud-config\nwrite_files:\n  - path: /etc/delonix/admin-password\n    permissions: "0600"\n    content: "%s"\n' "$PASS" > "$TMP/user-data"
printf 'instance-id: monitoring-verify-a-%s\nlocal-hostname: monitoring-verify-a\n' "$$" > "$TMP/meta-data"
cloud-localds "$SEED" "$TMP/user-data" "$TMP/meta-data"
boot_vm "$OVL_A" a "$SEED" || { stop_vm; tail -30 "$OUT/monitoring-verify-a-serial.log" | tr -d '\r'; exit 1; }

G="curl -s -m 60 -u admin:$PASS http://127.0.0.1:$GP"
J() { python3 -c "import sys,json; d=json.load(sys.stdin); $1"; }

# Give the first scrapes a moment: an empty result 10 s after boot is not a fault.
sleep 45

# --- credentials -------------------------------------------------------
check "VM a: Zabbix accepts Admin with the password given at creation" "zbx_login '$PASS' | grep -q '\"result\"'"
check "VM a: Grafana accepts admin with the password given at creation" "[ \"\$(graf_code '$PASS')\" = 200 ]"
check "VM a: Zabbix refuses the old shared password delonix-admin" "zbx_login delonix-admin | grep -q 'Incorrect'"
check "VM a: Zabbix refuses the vendor default zabbix" "zbx_login zabbix | grep -q 'Incorrect'"
check "VM a: Grafana refuses the vendor default admin/admin" "[ \"\$(graf_code admin)\" = 401 ]"
check "VM a: Grafana refuses the old shared password delonix-admin" "[ \"\$(graf_code delonix-admin)\" = 401 ]"

# --- every provisioned datasource is healthy ---------------------------
# alertmanager is checked below through its own API: Grafana implements no
# health endpoint for that datasource type (measured: HTTP 500), so a health
# check here would fail on a perfectly working datasource.
for uid in zabbix zabbix-postgres prometheus loki; do
  check "datasource '$uid' health" \
    "$G/api/datasources/uid/$uid/health | grep -qE '\"status\": *\"(OK|success)\"|\"status\":\"OK\"'"
done

# --- and each one returns DATA, not just a green light -----------------
q() { # q <uid> <type> <json-target-fragment>
  $G/api/ds/query -H 'Content-Type: application/json' \
    -d "{\"queries\":[{\"refId\":\"A\",\"datasource\":{\"uid\":\"$1\",\"type\":\"$2\"},$3}],\"from\":\"now-15m\",\"to\":\"now\"}"
}
check "PostgreSQL: Zabbix hosts are readable through grafana_ro" \
  "q zabbix-postgres grafana-postgresql-datasource '\"format\":\"table\",\"rawQuery\":true,\"rawSql\":\"SELECT count(*) AS n FROM hosts WHERE status=0\"' | J 'sys.exit(0 if d[\"results\"][\"A\"][\"frames\"][0][\"data\"][\"values\"][0][0]>=1 else 1)'"
check "PostgreSQL: grafana_ro CANNOT read Zabbix users (password hashes)" \
  "q zabbix-postgres grafana-postgresql-datasource '\"format\":\"table\",\"rawQuery\":true,\"rawSql\":\"SELECT passwd FROM users\"' | grep -qi 'permission denied'"
check "Prometheus: node_exporter is scraped" \
  "q prometheus prometheus '\"expr\":\"up{job=\\\"node\\\"}\",\"instant\":true' | J 'sys.exit(0 if d[\"results\"][\"A\"][\"frames\"][0][\"data\"][\"values\"][1][0]==1 else 1)'"
check "Prometheus: blackbox probes the self targets (probe_success == 1)" \
  "q prometheus prometheus '\"expr\":\"min(probe_success)\",\"instant\":true' | J 'sys.exit(0 if d[\"results\"][\"A\"][\"frames\"][0][\"data\"][\"values\"][1][0]==1 else 1)'"
# Loki: a label VALUE that exists proves ingestion under that label. The earlier
# form of this check grepped the /api/ds/query reply for the word "values",
# which is in the schema of an EMPTY answer too -- a check that cannot fail.
LK="$G/api/datasources/proxy/uid/loki/loki/api/v1"
check "Loki: the host journal is ingested under job=journal" \
  "$LK/label/job/values | grep -q '\"journal\"'"
# Real syslog, as a switch or a workstation would send it (RFC 5424), over BOTH
# transports -- the promise is a receiver on :1514, not a config file.
python3 - "$SP" <<'PY' 2>/dev/null
import socket,sys
p=int(sys.argv[1])
socket.socket(socket.AF_INET,socket.SOCK_DGRAM).sendto(b'<134>1 2026-09-20T01:00:00Z verify-udp-host verify 1 ID1 - hello-from-udp',('127.0.0.1',p))
t=socket.create_connection(('127.0.0.1',p),timeout=5); t.sendall(b'<131>1 2026-09-20T01:00:01Z verify-tcp-host verify 2 ID2 - hello-from-tcp\n'); t.close()
PY
sleep 20
NOW=$(date +%s); START=$(( (NOW-3600) * 1000000000 ))
for h in verify-udp-host verify-tcp-host; do
  check "Loki: syslog from $h arrives with host/app/severity labels" \
    "$G/api/datasources/proxy/uid/loki/loki/api/v1/query_range -G --data-urlencode 'query={job=\"syslog\",host=\"$h\",app=\"verify\"}' --data-urlencode start=$START --data-urlencode limit=1 | J 'sys.exit(0 if d[\"data\"][\"result\"] and \"severity\" in d[\"data\"][\"result\"][0][\"stream\"] else 1)'"
done
check "Alertmanager datasource answers" \
  "$G/api/alertmanager/alertmanager/api/v2/status | grep -q 'versionInfo'"

# --- NetFlow: a real NetFlow v5 datagram, as a router would export it -------
python3 - "$FP" <<'PY' 2>/dev/null
import socket,struct,sys,time
ip=lambda s: socket.inet_aton(s)
for i,(src,b) in enumerate((("10.77.0.5",900000),("10.77.0.6",100000))):
    hdr=struct.pack('!HHIIIIBBH',5,1,123456,int(time.time()),0,i+1,0,0,0)
    rec=ip(src)+ip('93.184.216.34')+ip('0.0.0.0')+struct.pack('!HHIIIIHHBBBBHHBBH',1,2,42,b,1000,2000,51000,443,0,0x18,6,0,0,0,24,0,0)
    socket.socket(socket.AF_INET,socket.SOCK_DGRAM).sendto(hdr+rec,('127.0.0.1',int(sys.argv[1])))
PY
sleep 25
check "NetFlow: the record reaches Loki with its exporter label" \
  "$LK/label/exporter/values | grep -q '10.0.2'"
check_until "NetFlow: goflow2 is up (Prometheus scrape of the collector)" \
  "q prometheus prometheus '\"expr\":\"up{job=\\\"goflow2\\\"}\",\"instant\":true' | J 'sys.exit(0 if d[\"results\"][\"A\"][\"frames\"][0][\"data\"][\"values\"][1][0]==1 else 1)'"
check_until "NetFlow: the collector's own metrics reach Prometheus (an exporter is seen)" \
  "q prometheus prometheus '\"expr\":\"sum(goflow2_flow_traffic_packets_total)\",\"instant\":true' | J 'sys.exit(0 if d[\"results\"][\"A\"][\"frames\"][0][\"data\"][\"values\"][1][0]>=2 else 1)'"
# The panel's own query: 10.77.0.5 sent 900000 bytes and 10.77.0.6 sent 100000,
# so the answer must be those two, in that order -- a number, not "some rows".
NOW=$(date +%s)
check "NetFlow: top talkers ranks 10.77.0.5 (900000 B) above 10.77.0.6 (100000 B)" \
  "$LK/query -G --data-urlencode 'query=topk(10, sum by (src_addr) (sum_over_time({job=\"netflow\"} | json | unwrap bytes [15m])))' --data-urlencode time=$NOW | J 'r={x[\"metric\"][\"src_addr\"]:float(x[\"value\"][1]) for x in d[\"data\"][\"result\"]}; sys.exit(0 if r.get(\"10.77.0.5\")==900000 and r.get(\"10.77.0.6\")==100000 else 1)'"

# --- the starter dashboard is really there -----------------------------
check "starter dashboard 'delonix-overview' is provisioned" \
  "$G/api/dashboards/uid/delonix-overview | J 'sys.exit(0 if len(d[\"dashboard\"][\"panels\"])>=8 else 1)'"
check "Zabbix app plugin is enabled" \
  "$G/api/plugins/alexanderzobnin-zabbix-app/settings | J 'sys.exit(0 if d.get(\"enabled\") else 1)'"

stop_vm
check "VM a: the given password file is gone after use" "! gf_exists '$OVL_A' /etc/delonix/admin-password"
check "VM a: no generated password file exists when one was given" "! gf_exists '$OVL_A' /root/monitoring-admin.txt"
DBA=$(gf_cat "$OVL_A" /etc/zabbix/zabbix_server.conf | sed -n 's/^DBPassword=//p')

# --- VM b: no password given; the first boot generates one -----------------------
# It still gets a NoCloud seed, as every `vm create` does: without one, cloud-init
# finds no datasource, writes no network config, and the VM never gets an address
# (measured: VM b's first run stopped at "Grafana never answered").
printf '#cloud-config\n{}\n' > "$TMP/user-data-b"
printf 'instance-id: monitoring-verify-b-%s\nlocal-hostname: monitoring-verify-b\n' "$$" > "$TMP/meta-data-b"
cloud-localds "$SEED_B" "$TMP/user-data-b" "$TMP/meta-data-b"
boot_vm "$OVL_B" b "$SEED_B" || { stop_vm; tail -30 "$OUT/monitoring-verify-b-serial.log" | tr -d '\r'; exit 1; }
stop_vm
GEN=$(gf_cat "$OVL_B" /root/monitoring-admin.txt | sed -n 's/^password (both, generated on first boot): //p')
check "VM b: a generated admin password is kept in /root/monitoring-admin.txt" "[ \${#GEN} -ge 12 ]"
DBB=$(gf_cat "$OVL_B" /etc/zabbix/zabbix_server.conf | sed -n 's/^DBPassword=//p')
check "VM a and VM b have their own database passwords" "[ -n '$DBA' ] && [ -n '$DBB' ] && [ '$DBA' != '$DBB' ]"
echo "MONITORING-VERIFY DBPW a=$(printf %s "$DBA" | sha256sum | cut -c1-16) b=$(printf %s "$DBB" | sha256sum | cut -c1-16)"
# The second boot: the first-boot unit is skipped by its condition, and that
# must not hold Zabbix, nginx and Grafana back.
boot_vm "$OVL_B" b2 "$SEED_B" || { stop_vm; tail -30 "$OUT/monitoring-verify-b2-serial.log" | tr -d '\r'; exit 1; }
sleep 20
check "VM b, second boot: Zabbix accepts Admin with the generated password" "zbx_login '$GEN' | grep -q '\"result\"'"
check "VM b, second boot: Grafana accepts admin with the generated password" "[ \"\$(graf_code '$GEN')\" = 200 ]"
check "VM b, second boot: the Zabbix data source is healthy" \
  "curl -s -m 60 -u 'admin:$GEN' http://127.0.0.1:$GP/api/datasources/uid/zabbix/health | grep -qE '\"status\": *\"(OK|success)\"|\"status\":\"OK\"'"
stop_vm

echo "==== monitoring verification rc=$rc ($IMG)"
exit $rc
