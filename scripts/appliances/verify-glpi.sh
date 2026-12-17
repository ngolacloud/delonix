#!/bin/bash
# Boot the GLPI image and prove what its README will claim.
#
#   verify-glpi.sh [image.qcow2]
#
# The checks run inside the guest, from a cloud-init seed made here, and report
# over the serial console. Every check is a claim the README makes; a check that
# cannot fail is not one.
#
# The image is booted TWICE, from two overlays of the same disk (ADR-0138 M3):
#   * VM "a" is given its admin password through cloud-init `write_files`, at
#     /etc/delonix/admin-password, the way the appliance verb of ADR-0144 will give it
#     (ADR-0146 D1). It must log in with exactly that, and the file must be gone;
#   * VM "b" is given none. It must generate one and keep it in
#     /root/glpi-admin.txt (0600);
#   * the two must end with different database passwords: nothing about a VM's
#     secrets may come from the image.
set -uo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
OUT=${OUT_DIR:-$(pwd)}
IMG=${1:-$(ls -1t "$OUT"/glpi*.qcow2 2>/dev/null | grep -v -- '-check' | head -1)}
[ -f "${IMG:-}" ] || { echo "!! no glpi image found (looked in $OUT)"; exit 1; }
RECIPE="$HERE/../../images/glpi"
# The pinned versions, read from the URLs the Vmfile downloads (not from the image).
GLPI_VERSION=$(sed -n 's|.*glpi-project/glpi/releases/download/\([^/]*\)/glpi-.*|\1|p' "$RECIPE/Vmfile")
AGENT_VERSION=$(sed -n 's|.*glpi-agent/releases/download/\([^/]*\)/glpi-agent_.*|\1|p' "$RECIPE/Vmfile")
GRC_VERSION=$(sed -n 's|.*glpi-iso27001-management/releases/download/v\([^/]*\)/.*|\1|p' "$RECIPE/Vmfile")
[ -n "$GLPI_VERSION" ] && [ -n "$AGENT_VERSION" ] && [ -n "$GRC_VERSION" ] || { echo "!! could not read the pinned versions from images/glpi/Vmfile"; exit 1; }
# The Lei 9/26 catalogue's rows, counted from the repository's CSV (not from the image).
AO_ROWS=$(python3 -I -c 'import csv,sys; print(len(list(csv.reader(open(sys.argv[1], encoding="utf-8-sig"), delimiter=";"))) - 1)' "$RECIPE/grc-ao-lei-9-26.csv")
[ "${AO_ROWS:-0}" -gt 0 ] || { echo "!! could not count the rows of images/glpi/grc-ao-lei-9-26.csv"; exit 1; }
# VM a's admin password: made here, so the check knows what to expect.
GIVEN_PASS=$(openssl rand -hex 12)

OVL="$OUT/glpi-verify-check.qcow2"
TMP=$(mktemp -d)
trap 'rm -rf "$TMP" "$OUT"/glpi-verify-check*.qcow2 "$OUT"/.glpi-verify-seed-*.iso' EXIT
qemu-img create -q -f qcow2 -b "$IMG" -F qcow2 "$OVL"

export LIBGUESTFS_BACKEND=${LIBGUESTFS_BACKEND:-direct}
if [ -z "${SUPERMIN_KERNEL:-}" ] && [ ! -r "/boot/vmlinuz-$(uname -r)" ]; then
  for k in $(ls -1r /boot/vmlinuz-* 2>/dev/null); do
    kv=${k#/boot/vmlinuz-}
    if [ -r "$k" ] && [ -d "/lib/modules/$kv" ]; then export SUPERMIN_KERNEL=$k SUPERMIN_MODULES=/lib/modules/$kv; break; fi
  done
fi

# Read from the disk BEFORE boot: inside the guest cloud-init has already
# replaced the hostname, so an in-guest check would pass against an image that
# still carried the build VM's name.
PRE_FAILS=0
pre() { if [ "$2" = yes ]; then echo "GLPI-VERIFY OK   $1"; else echo "GLPI-VERIFY FAIL $1"; PRE_FAILS=$((PRE_FAILS+1)); fi; }
# The image must carry no database and no password: both are made on each VM.
IN_IMG=$(printf 'is-dir /var/lib/mysql/glpi\nis-file /var/www/glpi/config/config_db.php\nis-file /usr/local/sbin/glpi-first-boot\n' \
  | guestfish --ro -a "$OVL" -i 2>/dev/null | tr '\n' ' ')
pre "the image holds no GLPI database (/var/lib/mysql/glpi)" "$([ "$(echo $IN_IMG | cut -d' ' -f1)" = false ] && echo yes)"
pre "the image holds no config_db.php (no database password)" "$([ "$(echo $IN_IMG | cut -d' ' -f2)" = false ] && echo yes)"
pre "the image carries glpi-first-boot" "$([ "$(echo $IN_IMG | cut -d' ' -f3)" = true ] && echo yes)"
rm -f "$OVL"

cat > "$TMP/user-data" <<'EOF'
#cloud-config
runcmd:
  - |
    say() { echo "$1" > /dev/console; }
    ok()  { say "GLPI-VERIFY OK   $1"; }
    bad() { say "GLPI-VERIFY FAIL $1"; }
    chk() { if eval "$2" >/dev/null 2>&1; then ok "$1"; else bad "$1"; fi; }
    Q() { mysql -N glpi -e "$1"; }
    G=/var/www/glpi

    for i in $(seq 1 180); do
      st=$(systemctl show -p ActiveState --value glpi-first-boot)
      [ "$st" = active ] || [ "$st" = failed ] && break; sleep 5
    done
    chk "glpi-first-boot finished" "systemctl is-active --quiet glpi-first-boot && [ -f /etc/delonix/glpi/initialised ]"
    T=$(systemctl show -p ExecMainExitTimestampMonotonic --value glpi-first-boot); say "GLPI-VERIFY INFO first boot ended $((${T:-0}/1000000))s after the kernel started"
    for u in mariadb nginx php8.3-fpm cron; do chk "$u is active" "systemctl is-active --quiet $u"; done
    for i in $(seq 1 30); do curl -s -o /dev/null -m 3 http://127.0.0.1/ && break; sleep 2; done

    chk "GLPI schema version is @GLPI_VERSION@" "[ \"\$(Q \"SELECT value FROM glpi_configs WHERE name='version' AND context='core'\")\" = @GLPI_VERSION@ ]"
    chk "the login page answers and says GLPI" "curl -s -m 30 -L http://127.0.0.1/ | grep -qi glpi"
    # the document root is public/: the config directory must NOT be servable
    chk "config/config_db.php is not served over HTTP" "[ \"\$(curl -s -o /dev/null -w '%{http_code}' -m 20 http://127.0.0.1/config/config_db.php)\" != 200 ]"
    chk "the database listens on loopback only" "! ss -ltnH | awk '{print \$4}' | grep ':3306\$' | grep -v '^127.0.0.1:'"
    chk "GLPI's own requirements check passes" "sudo -u www-data php $G/bin/console system:check_requirements --no-interaction"

    # credentials
    HASH=$(Q "SELECT password FROM glpi_users WHERE name='glpi'")
    pv() { php -r 'exit(password_verify($argv[1], $argv[2]) ? 0 : 1);' "$1" "$HASH"; }
    if [ "@VM@" = a ]; then
      chk "the admin password given at creation logs in" "pv '@GIVEN_PASS@'"
      chk "the given password file is gone after use" "[ ! -e /etc/delonix/admin-password ]"
      chk "no generated password file exists when one was given" "[ ! -e /root/glpi-admin.txt ]"
    else
      GEN=$(sed -n 's/^password: //p' /root/glpi-admin.txt 2>/dev/null)
      chk "a generated admin password is kept in /root/glpi-admin.txt, 0600" "[ \"\$(stat -c %a /root/glpi-admin.txt)\" = 600 ] && [ \${#GEN} -ge 12 ]"
      chk "the generated admin password logs in" "pv \"\$GEN\""
    fi
    chk "the old shared login glpi/delonix-admin is refused" "! pv delonix-admin"
    chk "the vendor default glpi/glpi is refused" "! pv glpi"
    say "GLPI-VERIFY DBPW $(grep -o "dbpassword = '[^']*'" /var/www/glpi/config/config_db.php | sha256sum | cut -c1-16)"
    chk "the sample accounts tech/normal/post-only are inactive" "[ \"\$(Q \"SELECT COUNT(*) FROM glpi_users WHERE name IN ('tech','normal','post-only') AND is_active=1\")\" = 0 ]"

    # the agent
    chk "glpi-agent is @AGENT_VERSION@ and on hold" "dpkg-query -W -f='\${Version}' glpi-agent | grep -Eq '^([0-9]+:)?@AGENT_VERSION@' && apt-mark showhold | grep -qx glpi-agent"
    chk "the agent's status page listens on loopback only" "! ss -ltnH | awk '{print \$4}' | grep ':62354\$' | grep -v '^127.0.0.1:'"
    chk "GLPI's cron is installed" "[ -f /etc/cron.d/glpi ]"
    chk "native inventory is enabled in GLPI" "[ \"\$(Q \"SELECT value FROM glpi_configs WHERE context='inventory' AND name='enabled_inventory'\")\" = 1 ]"
    chk "sudoers drop-in gives delonix passwordless sudo" "grep -q 'delonix ALL=(ALL) NOPASSWD:ALL' /etc/sudoers.d/90-delonix"
    chk "sudoers drop-in is root's and 0440 (sudo ignores it otherwise)" "[ \"\$(stat -c %u:%g:%a /etc/sudoers.d/90-delonix)\" = 0:0:440 ]"
    chk "/etc/cron.d/glpi is root's (cron skips it otherwise)" "[ \"\$(stat -c %u:%g /etc/cron.d/glpi)\" = 0:0 ]"

    # the GRC Manager plugin: the pinned release, installed and active, its
    # pages served, and its public (session-less) pages off until enabled
    chk "GRC Manager's files are @GRC_VERSION@" "grep -q \"'PLUGIN_GRCMANAGER_VERSION', '@GRC_VERSION@'\" $G/plugins/grcmanager/setup.php"
    chk "GRC Manager is active in GLPI at @GRC_VERSION@" "[ \"\$(Q \"SELECT CONCAT(state,' ',version) FROM glpi_plugins WHERE directory='grcmanager'\")\" = '1 @GRC_VERSION@' ]"
    chk "GRC Manager's risk register asks for a login, not an error" "[ \"\$(curl -s -o /dev/null -w '%{http_code}' -m 30 http://127.0.0.1/plugins/grcmanager/front/risk.php)\" = 302 ]"
    GRC_CFG="SELECT value FROM glpi_configs WHERE context='plugin:grcmanager' AND name="
    chk "GRC Manager has NIS2 on" "! Q \"\${GRC_CFG}'frameworks_disabled'\" | grep -q '\"nis2\"'"
    chk "GRC Manager has NIS2 Portugal (DL 125/2025) on" "Q \"\${GRC_CFG}'frameworks_known'\" | grep -q '\"dl125_pt\"' && ! Q \"\${GRC_CFG}'frameworks_disabled'\" | grep -q '\"dl125_pt\"'"
    AO_ID=$(Q "SELECT id FROM glpi_plugin_grcmanager_customframeworks WHERE name LIKE 'Angola%Lei n.º 9/26%'")
    chk "GRC Manager has the Angola Lei n.º 9/26 framework (id ${AO_ID:-none})" "[ -n \"$AO_ID\" ]"
    chk "the Lei 9/26 framework has its @AO_ROWS@ requirements, none removed" "[ \"\$(Q \"SELECT COUNT(*) FROM glpi_plugin_grcmanager_customrequirements WHERE plugin_grcmanager_customframeworks_id='$AO_ID' AND is_removed=0\")\" = @AO_ROWS@ ]"
    chk "the Lei 9/26 framework is on" "Q \"\${GRC_CFG}'frameworks_known'\" | grep -q '\"custom_$AO_ID\"' && ! Q \"\${GRC_CFG}'frameworks_disabled'\" | grep -q '\"custom_$AO_ID\"'"
    chk "a Lei 9/26 requirement keeps the law's text (art. 64.º, 180 days)" "Q \"SELECT description FROM glpi_plugin_grcmanager_customrequirements WHERE plugin_grcmanager_customframeworks_id='$AO_ID' AND code='64'\" | grep -q 'no prazo de 180 dias'"
    chk "GRC Manager keeps the other optional frameworks off (DORA as the sample)" "Q \"\${GRC_CFG}'frameworks_disabled'\" | grep -q '\"dora\"'"
    for pg in trustcenter.public.php supplierportal.php supplierreport.public.php whistleblowing.php mcp.php; do
      chk "GRC Manager's public page $pg is off (404)" "[ \"\$(curl -s -o /dev/null -w '%{http_code}' -m 30 http://127.0.0.1/plugins/grcmanager/front/$pg)\" = 404 ]"
    done

    # the point of shipping the agent: the machine shows up in its own GLPI
    systemctl restart glpi-agent >/dev/null 2>&1; glpi-agent --force >/dev/null 2>&1 &
    N=0
    for i in $(seq 1 48); do N=$(Q "SELECT COUNT(*) FROM glpi_computers" 2>/dev/null || echo 0); [ "${N:-0}" -ge 1 ] && break; sleep 5; done
    chk "the agent inventoried this machine into GLPI ($N computer)" "[ ${N:-0} -ge 1 ]"

    say "GLPI-VERIFY DONE"
    poweroff
EOF
sed -i -e "s|@GLPI_VERSION@|$GLPI_VERSION|g" -e "s|@AGENT_VERSION@|$AGENT_VERSION|g" -e "s|@GRC_VERSION@|$GRC_VERSION|g" -e "s|@AO_ROWS@|$AO_ROWS|g" "$TMP/user-data"
if [ -w /dev/kvm ]; then ACCEL=(-enable-kvm -cpu host); else ACCEL=(-cpu max); fi

# boot <vm>: one overlay, one seed, one serial log. VM a gets the password file.
boot() {
  local vm=$1 ovl="$OUT/glpi-verify-check-$1.qcow2" seed="$OUT/.glpi-verify-seed-$1.iso"
  local log="$OUT/glpi-verify-serial-$1.log" ud="$TMP/user-data-$1"
  rm -f "$ovl" "$seed" "$log"
  qemu-img create -q -f qcow2 -b "$IMG" -F qcow2 "$ovl"
  {
    echo "#cloud-config"
    if [ "$vm" = a ]; then
      printf 'write_files:\n  - path: /etc/delonix/admin-password\n    permissions: "0600"\n    content: "%s"\n' "$GIVEN_PASS"
    fi
    sed -e '1d' -e "s|@VM@|$vm|g" -e "s|@GIVEN_PASS@|$GIVEN_PASS|g" "$TMP/user-data"
  } > "$ud"
  printf 'instance-id: glpi-verify-%s-%s\nlocal-hostname: glpi-verify-%s\n' "$vm" "$$" "$vm" > "$TMP/meta-data"
  cloud-localds "$seed" "$ud" "$TMP/meta-data"
  echo "==> booting $IMG as VM $vm"
  timeout 1500 qemu-system-x86_64 "${ACCEL[@]}" -m "${MEM:-4096}" -smp 2 \
    -drive file="$ovl",if=virtio,format=qcow2 -drive file="$seed",if=virtio,format=raw,readonly=on \
    -netdev user,id=n0 -device virtio-net-pci,netdev=n0 \
    -display none -serial "file:$log" -no-reboot || true
  grep -a "GLPI-VERIFY" "$log" | tr -d '\r' | sed "s/^.*GLPI-VERIFY /GLPI-VERIFY [$vm] /"
  grep -aq "GLPI-VERIFY DONE" "$log" || { echo "!! VM $vm never finished its checks (last lines of $log):"; tail -15 "$log" | tr -d '\r'; return 1; }
}

FAILS=$PRE_FAILS; OKS=0
for vm in a b; do
  boot "$vm" || FAILS=$((FAILS+1))
  L="$OUT/glpi-verify-serial-$vm.log"
  FAILS=$(( FAILS + $(grep -ac "GLPI-VERIFY FAIL" "$L") )); OKS=$(( OKS + $(grep -ac "GLPI-VERIFY OK" "$L") ))
done
A=$(grep -a "GLPI-VERIFY DBPW" "$OUT/glpi-verify-serial-a.log" | tr -d '\r' | awk '{print $NF}')
B=$(grep -a "GLPI-VERIFY DBPW" "$OUT/glpi-verify-serial-b.log" | tr -d '\r' | awk '{print $NF}')
if [ -n "$A" ] && [ -n "$B" ] && [ "$A" != "$B" ]; then
  echo "GLPI-VERIFY OK   the two VMs have different database passwords ($A vs $B)"; OKS=$((OKS+1))
else
  echo "GLPI-VERIFY FAIL the two VMs' database passwords are not proven different (${A:-none} vs ${B:-none})"; FAILS=$((FAILS+1))
fi
echo "==== glpi verification: $OKS ok, $FAILS failed ($IMG)"
echo
echo "NOT PROVEN by this script: the web UI in a browser, LDAP/mail-collector"
echo "  integrations, or a second machine reporting to this GLPI."
[ "$FAILS" -eq 0 ]
