#!/bin/bash
# Boot the OpenStack host image and prove what the README claims it carries.
#
#   verify-openstack.sh [image.qcow2]
#
# The image is built by build-openstack.sh (`delonix vm image build -f
# images/openstack/vm.yaml`); give this script the qcow2 that build registered.
#
# This is NOT verify-boot.sh's claim. The image serves nothing: OpenStack is
# pulled, not deployed, and Keystone on :5000 is proved by the deploy role on a
# host with a real VIP. What this proves is the other half -- that a clone gets
# the pinned deployment tool, every pulled image, and none of the build
# machine's identity or secrets.
#
# The checks run inside the guest, from a cloud-init seed made here, and report
# over the serial console. A check that cannot fail is not one.
set -uo pipefail

OUT=${OUT_DIR:-$(pwd)}
IMG=${1:-$(ls -1t "$OUT"/openstack*.qcow2 2>/dev/null | grep -v -- '-check' | head -1)}
[ -f "${IMG:-}" ] || { echo "!! no openstack image found (looked in $OUT)"; exit 1; }

OVL="$OUT/openstack-verify-check.qcow2"; SEED="$OUT/.openstack-verify-seed.iso"
LOG="$OUT/openstack-verify-serial.log"
TMP=$(mktemp -d); rm -f "$OVL" "$SEED" "$LOG"
trap 'rm -rf "$TMP" "$OVL" "$SEED"' EXIT
qemu-img create -q -f qcow2 -b "$IMG" -F qcow2 "$OVL"

export LIBGUESTFS_BACKEND=${LIBGUESTFS_BACKEND:-direct}
if [ -z "${SUPERMIN_KERNEL:-}" ] && [ ! -r "/boot/vmlinuz-$(uname -r)" ]; then
  for k in $(ls -1r /boot/vmlinuz-* 2>/dev/null); do
    kv=${k#/boot/vmlinuz-}
    if [ -r "$k" ] && [ -d "/lib/modules/$kv" ]; then export SUPERMIN_KERNEL=$k SUPERMIN_MODULES=/lib/modules/$kv; break; fi
  done
fi

# Read from the disk BEFORE boot: inside the guest cloud-init has already made
# a machine-id and host keys, so an in-guest check would pass against an image
# that shipped the build VM's.
PRE_FAILS=0 PRE_OKS=0
pre_ok()  { echo "OPENSTACK-VERIFY OK   $1"; PRE_OKS=$((PRE_OKS+1)); }
pre_bad() { echo "OPENSTACK-VERIFY FAIL $1"; PRE_FAILS=$((PRE_FAILS+1)); }
gf() { guestfish --ro -a "$OVL" -i 2>/dev/null; }

IMG_HOST=$(printf 'cat /etc/hostname\n' | gf | tr -d '[:space:]')
if [ "$IMG_HOST" != openstack-build ]; then
  pre_ok "the image's /etc/hostname is not the build VM's (${IMG_HOST:-empty})"
else
  pre_bad "the image's /etc/hostname is the build VM's ($IMG_HOST)"
fi
if printf 'cat /etc/hosts\n' | gf | grep -Eq '[[:space:]]openstack-build$'; then
  pre_bad "the image's /etc/hosts maps the build VM's name ($(printf 'cat /etc/hosts\n' | gf | grep openstack-build))"
else
  pre_ok "the image's /etc/hosts does not name the build VM"
fi
MID=$(printf 'cat /etc/machine-id\n' | gf | tr -d '[:space:]')
[ -z "$MID" ] && pre_ok "the image's /etc/machine-id is empty" || pre_bad "the image ships a machine-id ($MID)"
for f in /etc/ssh/ssh_host_ed25519_key /etc/ssh/ssh_host_rsa_key /etc/kolla/globals.yml; do
  if printf 'exists %s\n' "$f" | gf | grep -q true; then
    pre_bad "the image already contains $f"
  else
    pre_ok "the image does not carry $f"
  fi
done
PW=$(printf 'checksum sha256 /etc/kolla/passwords.yml\n' | gf)
EX=$(printf 'checksum sha256 /etc/kolla/passwords.yml.example\n' | gf)
if [ -n "$PW" ] && [ "$PW" = "$EX" ]; then
  pre_ok "passwords.yml is the pristine example: no build secrets in the image"
else
  pre_bad "passwords.yml differs from the example (${PW:-unreadable}) -- every cloud would share it"
fi
REC=$(printf 'cat /etc/delonix/openstack-image.json\n' | gf)
RELEASE=$(echo "$REC" | sed -n 's/.*"openstack_release": *"\([^"]*\)".*/\1/p')
KOLLA=$(echo "$REC" | sed -n 's/.*"kolla_ansible": *"\([^"]*\)".*/\1/p')
NIMG=$(echo "$REC" | sed -n 's/.*"images": *\([0-9]*\).*/\1/p')
BASE=$(echo "$REC" | sed -n 's/.*"base_digest": *"\(sha256:[0-9a-f]\{64\}\)".*/\1/p')
[ -n "$RELEASE" ] && [ -n "$KOLLA" ] && [ "${NIMG:-0}" -ge 20 ] \
  && pre_ok "the image record: OpenStack $RELEASE, kolla-ansible $KOLLA, $NIMG images" \
  || pre_bad "the image record is incomplete: '$REC'"
[ -n "$BASE" ] && pre_ok "the image record names its base by digest ($BASE)" \
  || pre_bad "the image record does not name its base by digest"

cat > "$TMP/user-data" <<'EOF'
#cloud-config
runcmd:
  - |
    say() { echo "$1" > /dev/console; }
    ok()  { say "OPENSTACK-VERIFY OK   $1"; }
    bad() { say "OPENSTACK-VERIFY FAIL $1"; }
    chk() { if eval "$2" >/dev/null 2>&1; then ok "$1"; else bad "$1"; fi; }
    export PATH=/opt/kolla-venv/bin:$PATH

    # this VM's own identity, made on its own first boot
    chk "the hostname is this VM's (openstack-verify)" "[ \"\$(hostname)\" = openstack-verify ]"
    chk "a fresh machine-id was made" "[ -s /etc/machine-id ]"
    chk "fresh ssh host keys were made" "[ -s /etc/ssh/ssh_host_ed25519_key ]"
    chk "the root filesystem grew to the disk (over 50 GiB)" "[ \$(df -BG --output=size / | tail -1 | tr -dc 0-9) -gt 50 ]"
    chk "two NICs, the shape kolla expects" "[ \$(ls /sys/class/net | grep -vc '^lo\$\\|^docker') -ge 2 ]"
    chk "the first NIC has an address" "ip -4 -o addr show | grep -v ' lo ' | grep -q inet"

    # the deployment tool, pinned and runnable
    chk "kolla-ansible is @KOLLA@ in the venv" "[ \"\$(pip show kolla-ansible | awk '/^Version:/{print \$2}')\" = @KOLLA@ ]"
    chk "the venv sees python3-dbus (kolla's systemd modules need it)" "python3 -c 'import dbus'"
    chk "the venv's docker-py speaks to the daemon" "python3 -c 'import docker; docker.from_env().version()'"
    chk "the all-in-one inventory is in place" "[ -s /etc/kolla/all-in-one ]"
    chk "the build's globals.yml is set aside, not active" "[ -s /etc/kolla/globals.yml.build ] && [ ! -e /etc/kolla/globals.yml ]"
    chk "passwords.yml is mode 600" "[ \"\$(stat -c %a /etc/kolla/passwords.yml)\" = 600 ]"
    chk "kolla-genpwd fills a copy, as the deploy does on the target" "cp /etc/kolla/passwords.yml /tmp/p.yml && kolla-genpwd -p /tmp/p.yml && grep -Eq '^keystone_admin_password: .{8,}' /tmp/p.yml"

    # the images: the reason this image exists
    chk "docker is active" "systemctl is-active --quiet docker"
    N=$(docker images -q | sort -u | wc -l)
    chk "docker holds the @NIMG@ images the record names ($N)" "[ $N -eq @NIMG@ ]"
    chk "every image is tagged for OpenStack @RELEASE@" "[ \$(docker images --format '{{.Tag}}' | grep -vc '^@RELEASE@') -eq 0 ]"
    chk "keystone, nova, neutron and horizon are among them" "for s in keystone nova-api neutron-server horizon; do docker images --format '{{.Repository}}' | grep -q \"/\$s\$\" || exit 1; done"
    chk "nothing is deployed: no containers running" "[ \$(docker ps -q | wc -l) -eq 0 ]"

    say "OPENSTACK-VERIFY DONE"
    poweroff
EOF
sed -i -e "s|@KOLLA@|$KOLLA|g" -e "s|@NIMG@|${NIMG:-0}|g" -e "s|@RELEASE@|$RELEASE|g" "$TMP/user-data"
printf 'instance-id: openstack-verify-%s\nlocal-hostname: openstack-verify\n' "$$" > "$TMP/meta-data"
cloud-localds "$SEED" "$TMP/user-data" "$TMP/meta-data"

if [ -w /dev/kvm ]; then ACCEL=(-enable-kvm -cpu host); else ACCEL=(-cpu max); fi
echo "==> booting $IMG"
timeout 1800 qemu-system-x86_64 "${ACCEL[@]}" -m "${MEM:-4096}" -smp 4 \
  -drive file="$OVL",if=virtio,format=qcow2 -drive file="$SEED",if=virtio,format=raw,readonly=on \
  -netdev user,id=n0 -device virtio-net-pci,netdev=n0 \
  -netdev user,id=n1 -device virtio-net-pci,netdev=n1 \
  -display none -serial "file:$LOG" -no-reboot || true

grep -a "OPENSTACK-VERIFY" "$LOG" | tr -d '\r' | sed 's/^.*\(OPENSTACK-VERIFY\)/\1/'
grep -aq "OPENSTACK-VERIFY DONE" "$LOG" || { echo "!! the guest never finished its checks (last lines of $LOG):"; tail -15 "$LOG" | tr -d '\r'; exit 1; }
FAILS=$(( $(grep -ac "OPENSTACK-VERIFY FAIL" "$LOG") + PRE_FAILS ))
OKS=$(( $(grep -ac "OPENSTACK-VERIFY OK" "$LOG") + PRE_OKS ))
echo "==== openstack verification: $OKS ok, $FAILS failed ($IMG)"
echo
echo "NOT PROVEN by this script: that OpenStack deploys from it. That needs a host"
echo "  with a real VIP and real interfaces -- openstack_aio in delonix-deploy."
[ "$FAILS" -eq 0 ]
