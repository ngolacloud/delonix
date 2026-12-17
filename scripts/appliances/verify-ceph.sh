#!/bin/bash
# Boot the Ceph image, let its first boot bootstrap the cluster, and prove what
# the README claims.
#
#   verify-ceph.sh [image.qcow2]
#
# The checks run inside the guest, from a cloud-init seed made here, and report
# over the serial console. Every check is a claim the README makes; a check that
# cannot fail is not one.
#
# The claim this script exists for is the last one: the exact path
# `kind: Bucket` with `backend: cephRgw` takes -- `radosgw-admin` creates an S3
# identity, and that identity creates a bucket and stores an object in it.
set -uo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
OUT=${OUT_DIR:-$(pwd)}
IMG=${1:-$(ls -1t "$OUT"/ceph*.qcow2 2>/dev/null | grep -v -- '-check' | head -1)}
[ -f "${IMG:-}" ] || { echo "!! no ceph image found (looked in $OUT)"; exit 1; }
# The pins are read out of the recipe, never repeated here: a second copy of a
# version is a second thing to forget.
RECIPE=$(cd "$HERE/../../images/ceph" && pwd)
CEPH_RELEASE=$(sed -n 's/.*"ceph_release": "\([^"]*\)".*/\1/p' "$RECIPE/Vmfile" | head -1)
MICROCEPH_REVISION=$(sed -n 's/.*"microceph_revision": \([0-9]*\).*/\1/p' "$RECIPE/Vmfile" | head -1)
OSD_LOOP_COUNT=$(sed -n 's/^CEPH_OSD_LOOP_COUNT=\([0-9]*\)$/\1/p' "$RECIPE/defaults" | head -1)
for v in CEPH_RELEASE MICROCEPH_REVISION OSD_LOOP_COUNT; do
  [ -n "${!v}" ] || { echo "!! could not read $v out of $RECIPE"; exit 1; }
done
echo "==> recipe pins: Ceph $CEPH_RELEASE, microceph revision $MICROCEPH_REVISION, $OSD_LOOP_COUNT OSD(s)"

OVL="$OUT/ceph-verify-check.qcow2"; SEED="$OUT/.ceph-verify-seed.iso"
LOG="$OUT/ceph-verify-serial.log"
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

# Read from the disk BEFORE boot: inside the guest the first boot has already
# run, so an in-guest check would pass against an image that shipped a cluster.
# Counted BOTH ways. The failures always were; the passes were not, so the
# summary said "20 ok" under thirty-three printed OK lines -- a reader counting
# them would not have been able to tell which number was lying.
PRE_FAILS=0; PRE_OKS=0
pre_ok()  { echo "CEPH-VERIFY OK   $1"; PRE_OKS=$((PRE_OKS+1)); }
pre_bad() { echo "CEPH-VERIFY FAIL $1"; PRE_FAILS=$((PRE_FAILS+1)); }
in_image() { printf 'exists %s\n' "$1" | guestfish --ro -a "$OVL" -i 2>/dev/null | grep -q true; }

if in_image /etc/delonix/ceph-image.json; then
  pre_ok "the image carries its own record (/etc/delonix/ceph-image.json)"
else
  pre_bad "the image has no /etc/delonix/ceph-image.json -- it was not built by this recipe"
fi
for f in /etc/ceph/ceph.conf /etc/ceph/ceph.client.admin.keyring \
         /var/snap/microceph/current/conf/ceph.conf /etc/delonix/ceph/initialised \
         /etc/delonix/ceph/cluster.json /root/ceph-node-bundle/ceph.client.admin.keyring; do
  if in_image "$f"; then
    pre_bad "the image already contains $f -- every clone would share this cluster"
  else
    pre_ok "the image does not carry $f"
  fi
done
# The first boot is what installs MicroCeph (a Vmfile's RUN has no systemd, so
# a snap cannot be installed at build time). The image must therefore carry
# snapd and the unconfined apt tools, and no snap of its own.
for f in /usr/bin/ceph /usr/bin/radosgw-admin /usr/local/sbin/ceph-first-boot \
         /etc/systemd/system/ceph-first-boot.service /etc/delonix/ceph/defaults; do
  if in_image "$f"; then pre_ok "the image carries $f"; else pre_bad "the image is missing $f"; fi
done
if in_image /snap/microceph/current; then
  pre_bad "the image carries a microceph snap -- the recipe says it is installed at first boot"
else
  pre_ok "the image carries no microceph snap, as the recipe says"
fi

cat > "$TMP/user-data" <<'EOF'
#cloud-config
# The S3 probe is a FILE, not a heredoc inside runcmd: a heredoc body sits at
# column 0, and a line less indented than the block scalar ends the block --
# cloud-init would refuse the whole seed.
write_files:
  - path: /root/s3probe.py
    permissions: "0700"
    content: |
      # Proves the second half of `backend: cephRgw`: the identity
      # `radosgw-admin` just created is a working S3 account. boto3 is
      # installed by the check, not shipped in the image.
      import os, sys, boto3
      c = boto3.client("s3", endpoint_url=os.environ["S3"],
                       aws_access_key_id=os.environ["AK"],
                       aws_secret_access_key=os.environ["SK"],
                       region_name="us-east-1")
      c.create_bucket(Bucket="delonix-verify")
      c.put_object(Bucket="delonix-verify", Key="probe.txt", Body=b"delonix-ceph-probe")
      got = c.get_object(Bucket="delonix-verify", Key="probe.txt")["Body"].read()
      names = [b["Name"] for b in c.list_buckets()["Buckets"]]
      if got != b"delonix-ceph-probe":
          sys.exit("the object came back as %r" % got)
      if "delonix-verify" not in names:
          sys.exit("list_buckets does not show the bucket: %r" % names)
      print("ok")
runcmd:
  - |
    say() { echo "$1" > /dev/console; }
    ok()  { say "CEPH-VERIFY OK   $1"; }
    bad() { say "CEPH-VERIFY FAIL $1"; }
    chk() { if eval "$2" >/dev/null 2>&1; then ok "$1"; else bad "$1"; fi; }

    chk "the image record says the cluster is bootstrapped at first boot" "grep -q cluster-bootstrapped-at-first-boot /etc/delonix/ceph-image.json"
    chk "the image record names the published base it was built on" "grep -q 'delonix-vm-base:ubuntu-24.04' /etc/delonix/ceph-image.json"
    chk "the first boot installed microceph at revision @MICROCEPH_REVISION@" "[ \"\$(snap list microceph | awk 'NR==2{print \$3}')\" = @MICROCEPH_REVISION@ ]"
    # `snap refresh --time` prints a `hold:` line when one is set, and `snap
    # info` repeats it; neither wording is a stable interface, so both are
    # accepted rather than fail an image that IS held.
    chk "snap refreshes are held, so none can tear the cluster down" "snap refresh --time | grep -qi hold || snap info microceph | grep -qi 'held\|hold'"
    chk "the node's own tools are Ceph @CEPH_RELEASE@" "[ \"\$(ceph --version | awk '{print \$3}')\" = @CEPH_RELEASE@ ]"

    # the first boot runs by itself; bootstrapping a cluster takes minutes
    for i in $(seq 1 400); do [ -f /etc/delonix/ceph/initialised ] && break; sleep 5; done
    chk "first boot completed" "[ -f /etc/delonix/ceph/initialised ]"
    if [ ! -f /etc/delonix/ceph/initialised ]; then
      tail -25 /var/log/delonix-ceph-first-boot.log 2>/dev/null | while read l; do say "first-boot: $l"; done
      say "CEPH-VERIFY DONE"; poweroff
    fi

    MON=$(python3 -c 'import json;print(json.load(open("/etc/delonix/ceph/cluster.json"))["mon_ip"])')
    S3=$(python3 -c 'import json;print(json.load(open("/etc/delonix/ceph/cluster.json"))["s3_endpoint"])')

    chk "the monitor's address is anchored on lo, so it can always bind" "ip addr show dev lo | grep -q \"$MON/32\""
    chk "ceph-mon-address.service is enabled for later boots" "systemctl is-enabled --quiet ceph-mon-address.service"
    chk "the cluster is reachable and healthy enough to serve" "ceph health | grep -Eq 'HEALTH_(OK|WARN)'"
    chk "@OSD_LOOP_COUNT@ OSD(s) are up and in" "[ \"\$(ceph osd stat --format json | python3 -c 'import json,sys;d=json.load(sys.stdin);print(d[\"num_up_osds\"],d[\"num_in_osds\"])')\" = '@OSD_LOOP_COUNT@ @OSD_LOOP_COUNT@' ]"
    chk "the recorded fsid is this cluster's" "[ \"\$(ceph fsid)\" = \"\$(python3 -c 'import json;print(json.load(open(\"/etc/delonix/ceph/cluster.json\"))[\"fsid\"])')\" ]"

    # /etc/ceph is what the UNCONFINED apt tools read -- the provider calls those
    chk "/etc/ceph/ceph.conf was laid down for the unconfined tools" "[ -s /etc/ceph/ceph.conf ]"
    chk "the admin keyring is mode 600" "[ \"\$(stat -c %a /etc/ceph/ceph.client.admin.keyring)\" = 600 ]"
    chk "the node bundle is there, mode 600 on the key" "[ -s /root/ceph-node-bundle/ceph.conf ] && [ \"\$(stat -c %a /root/ceph-node-bundle/ceph.client.admin.keyring)\" = 600 ]"

    # ---- the path `backend: cephRgw` actually takes ----
    chk "radosgw-admin authenticates from /etc/ceph (the provider's own call)" "radosgw-admin user list"
    AK=""; SK=""
    if radosgw-admin user create --uid=delonix-verify --display-name='delonix verify' > /tmp/u.json 2>/dev/null; then
      AK=$(python3 -c 'import json;print(json.load(open("/tmp/u.json"))["keys"][0]["access_key"])' 2>/dev/null)
      SK=$(python3 -c 'import json;print(json.load(open("/tmp/u.json"))["keys"][0]["secret_key"])' 2>/dev/null)
    fi
    chk "radosgw-admin creates an S3 identity with a key pair" "[ -n '$AK' ] && [ -n '$SK' ]"

    # boto3 is installed BY THIS CHECK and is not part of the image: the image
    # has no S3 client, because the engine is the client.
    apt-get update -qq >/dev/null 2>&1; apt-get install -y -qq python3-boto3 >/dev/null 2>&1
    PUTGET=fail
    if [ -n "$AK" ]; then
      PUTGET=$(AK="$AK" SK="$SK" S3="$S3" python3 /root/s3probe.py 2>/dev/null || echo fail)
    fi
    chk "that identity creates a bucket, stores an object and reads it back" "[ '$PUTGET' = ok ]"
    chk "radosgw-admin sees the bucket the S3 client made" "radosgw-admin bucket stats --bucket=delonix-verify | grep -q delonix-verify"
    chk "the bucket's owner is the identity radosgw-admin created" "[ \"\$(radosgw-admin bucket stats --bucket=delonix-verify | python3 -c 'import json,sys;print(json.load(sys.stdin)[\"owner\"])')\" = delonix-verify ]"

    chk "sudoers drop-in gives delonix passwordless sudo" "grep -q 'delonix ALL=(ALL) NOPASSWD:ALL' /etc/sudoers.d/90-delonix"

    say "CEPH-VERIFY DONE"
    poweroff
EOF
sed -i -e "s|@CEPH_RELEASE@|$CEPH_RELEASE|g" \
       -e "s|@MICROCEPH_REVISION@|$MICROCEPH_REVISION|g" \
       -e "s|@OSD_LOOP_COUNT@|$OSD_LOOP_COUNT|g" "$TMP/user-data"
printf 'instance-id: ceph-verify-%s\nlocal-hostname: ceph-verify\n' "$$" > "$TMP/meta-data"
cloud-localds "$SEED" "$TMP/user-data" "$TMP/meta-data"

if [ -w /dev/kvm ]; then ACCEL=(-enable-kvm -cpu host); else ACCEL=(-cpu max); fi
echo "==> booting $IMG"
timeout 3600 qemu-system-x86_64 "${ACCEL[@]}" -m "${MEM:-8192}" -smp 4 \
  -drive file="$OVL",if=virtio,format=qcow2 -drive file="$SEED",if=virtio,format=raw,readonly=on \
  -netdev user,id=n0 -device virtio-net-pci,netdev=n0 \
  -display none -serial "file:$LOG" -no-reboot || true

grep -a "CEPH-VERIFY\|first-boot:" "$LOG" | tr -d '\r' | sed 's/^.*\(CEPH-VERIFY\|first-boot:\)/\1/'
grep -aq "CEPH-VERIFY DONE" "$LOG" || { echo "!! the guest never finished its checks (last lines of $LOG):"; tail -15 "$LOG" | tr -d '\r'; exit 1; }
FAILS=$(( $(grep -ac "CEPH-VERIFY FAIL" "$LOG") + PRE_FAILS ))
OKS=$(( $(grep -ac "CEPH-VERIFY OK" "$LOG") + PRE_OKS ))
echo "==== ceph verification: $OKS ok ($PRE_OKS of them on the disk, before boot), $FAILS failed ($IMG)"
echo
echo "NOT PROVEN by this script: durability -- the OSDs here are loop files on one"
echo "  host, so no replica survives a disk this cluster does not have. Nor multi-node"
echo "  clustering, RBD/CephFS (ADR-0081 covers those), nor a delonix node driving this"
echo "  cluster from OUTSIDE the VM, which needs the bundle copied to that node."
[ "$FAILS" -eq 0 ]
