#!/usr/bin/env bash
# Preflight of the nightly lab runner (decision D1 of the maturity plan;
# docs/lab.md links it).
#
# The lab exists because a hosted runner blocks unprivileged user namespaces,
# so the chaos job there goes green by skipping everything. A lab that is
# missing one of these is the same lie one level up: the battery would SKIP
# the sections that need it and the night would read as covered. So this
# script names EVERY missing piece and exits non-zero if there is one; it
# never stops at the first.
#
# Usage: scripts/lab_preflight.sh          (exit 0 = the host can run it all)
set -u
missing=()
ok() { printf '  ok    %s\n' "$1"; }
no() { printf '  MISS  %s — %s\n' "$1" "$2"; missing+=("$1"); }

echo "lab preflight on $(hostname) ($(uname -r))"

# The engine itself.
if unshare -r -n true 2>/dev/null; then ok "unprivileged user namespaces"
else no "unprivileged user namespaces" "unshare -r -n true failed (sysctl kernel.unprivileged_userns_clone / AppArmor restriction)"; fi
for id in subuid subgid; do
  if grep -q "^$(id -un):" /etc/$id 2>/dev/null; then ok "/etc/$id range"
  else no "/etc/$id range" "no entry for $(id -un)"; fi
done

# Delegated cgroup controllers: the limits the battery asserts are REFUSED
# without them, and a refused check is a SKIP, not a pass.
#
# The question is about the cgroup THIS process is in, so that is what is read.
# Hardcoding user@<uid>.service asked a different one: when the job runs under
# a system service — as a self-hosted runner installed by `svc.sh install`
# does, in system.slice — that path belongs to a login session the job is not
# in, and it can be populated by a human logging in while the job itself has
# no delegation at all. Measured in lab run 44891851436 (2026-11-21): this
# answered `complete` and the battery then failed 14 checks with
# DX-6000/DX-6515, "no cgroup2 delegation". Same class as /sys/class/net
# reporting the netns of whoever mounted the sysfs, not the reader's.
uid=$(id -u)
cg=$(awk -F: '$1 == "0" { print $3 }' /proc/self/cgroup 2>/dev/null)
cgdir="/sys/fs/cgroup$cg"
# Never fall back to the root cgroup when the path cannot be read: its
# cgroup.controllers lists everything, always, which is the false green this
# check exists to stop (AGENTS.md, v0.42.2).
if [ -z "$cg" ] || [ ! -r "$cgdir/cgroup.controllers" ]; then
  for c in cpu cpuset io memory pids; do
    no "cgroup controller $c available" "cannot read this process's cgroup (/proc/self/cgroup gave '$cg'); cgroup v2 required"
  done
else
  case "$cg" in
    */user@"$uid".service/*) fixhint="Delegate=cpu cpuset io memory pids on user@.service, then restart user@$uid (a daemon-reload alone is a false green)" ;;
    /system.slice/*) fixhint="this job runs under a system service ($cg): put Delegate=cpu cpuset io memory pids on that unit and restart it — svc.sh install gives the runner a system unit, so linger alone does not produce a user session" ;;
    *) fixhint="run under a delegated scope (systemd-run --user --scope -p Delegate=yes), or give the unit of $cg a Delegate=" ;;
  esac
  have=$(cat "$cgdir/cgroup.controllers" 2>/dev/null || true)
  for c in cpu cpuset io memory pids; do
    if grep -qw "$c" <<<"$have"; then ok "cgroup controller $c available"
    else no "cgroup controller $c available" "missing from $cgdir/cgroup.controllers ($fixhint)"; fi
  done
  # Available is not the same as ours to hand down. In a login session the
  # controllers are listed and cgroup.subtree_control belongs to root, so the
  # engine cannot enable them on a leaf — and that ownership is what separates
  # a delegated scope from a session (measured in AGENTS.md, v0.42.2).
  if [ -w "$cgdir/cgroup.subtree_control" ]; then ok "cgroup.subtree_control is ours to write"
  else no "cgroup.subtree_control is ours to write" "$cgdir/cgroup.subtree_control is not writable by uid $uid ($fixhint)"; fi
fi

# Namespace isolation is inert without br_netfilter, and refused since D5.
if [ -d /sys/module/br_netfilter ]; then ok "br_netfilter loaded"
else no "br_netfilter loaded" "modprobe br_netfilter (persist in /etc/modules-load.d)"; fi
if [ "$(cat /proc/sys/net/bridge/bridge-nf-call-iptables 2>/dev/null)" = 1 ]; then ok "bridge-nf-call-iptables=1"
else no "bridge-nf-call-iptables=1" "sysctl -w net.bridge.bridge-nf-call-iptables=1"; fi

# VMs: both local backends, with the firmware that actually boots the images.
if [ -r /dev/kvm ] && [ -w /dev/kvm ]; then ok "/dev/kvm read-write"
else no "/dev/kvm read-write" "add the runner user to the kvm group"; fi
for t in virsh qemu-img qemu-system-x86_64 cloud-hypervisor cloud-localds virt-customize; do
  if command -v "$t" >/dev/null 2>&1; then ok "$t"
  else no "$t" "not on PATH"; fi
done
# `virt-customize` ON PATH is not `virt-customize` that WORKS. supermin builds
# the appliance by copying the RUNNING kernel, so a /boot/vmlinuz-$(uname -r)
# this uid cannot read fails every guest build — and libguestfs reports only
# "supermin exited with error status 1", never the file. Checking the binary
# alone answered `ok` on a host where `vm image build` could not run at all
# (measured 2026-12-04, kernel 7.0.0-44-generic at mode 0600): the same lie one
# level up that this script exists to refuse.
if command -v virt-customize >/dev/null 2>&1; then
  vmlinuz="/boot/vmlinuz-$(uname -r)"
  if [ ! -e "$vmlinuz" ]; then
    # No file to read is not the same failure as one that is unreadable, and a
    # distro that puts the kernel elsewhere is not misconfigured.
    ok "running kernel readable by libguestfs (no $vmlinuz on this distro)"
  elif [ -r "$vmlinuz" ]; then
    ok "running kernel readable by libguestfs ($vmlinuz)"
  else
    no "running kernel readable by libguestfs" \
       "$vmlinuz is $(stat -c %A "$vmlinuz" 2>/dev/null) and this uid cannot read it; supermin copies the running kernel, so every guest build fails with only 'supermin exited with error status 1'. Fix: sudo chmod 0644 /boot/vmlinuz-*  (Debian/Ubuntu keep it across upgrades with: sudo dpkg-statoverride --update --add root root 0644 $vmlinuz)"
  fi
fi
# The EDK2 paths of `DEFAULT_CH_FIRMWARES` (delonix-provider-cloud-hypervisor):
# the rust-hypervisor-fw boots none of this project's images, so it does not
# count here.
fw=""
for f in /usr/local/share/delonix/CLOUDHV.fd /usr/share/delonix/CLOUDHV.fd; do
  [ -r "$f" ] && fw="$f" && break
done
if [ -n "$fw" ]; then ok "EDK2 CLOUDHV.fd ($fw)"
else no "EDK2 CLOUDHV.fd" "install.sh downloads it to /usr/local/share/delonix"; fi
if virsh -c qemu:///system list >/dev/null 2>&1; then ok "qemu:///system reachable"
else no "qemu:///system reachable" "add the runner user to the libvirt group"; fi

# Rootless network and the build.
for t in slirp4netns nft ip conntrack newuidmap protoc wg; do
  if command -v "$t" >/dev/null 2>&1; then ok "$t"
  else no "$t" "not on PATH"; fi
done

# Room for images, VMs and the target dir.
free_g=$(df -BG --output=avail "${HOME}" | tail -1 | tr -dc 0-9)
if [ "${free_g:-0}" -ge 80 ]; then ok "free disk ${free_g}G (>= 80G)"
else no "free disk" "${free_g:-?}G free under $HOME, need 80G"; fi

echo
if [ ${#missing[@]} -gt 0 ]; then
  echo "lab preflight: ${#missing[@]} missing — the nightly run would skip what needs them"
  exit 1
fi
echo "lab preflight: complete"
