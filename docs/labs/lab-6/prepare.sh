#!/usr/bin/env bash
# Lab 6 · prepare — ensures the binary, libguestfs, a lab SSH key and a clean
# build context with a scaffold VMfile (which BUILDS AS WRITTEN).
# shellcheck disable=SC2034  # LAB_ID is read by _lib/common.sh (an external file)
LAB_ID=lab-6
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../_lib/common.sh
. "${DIR}/../_lib/common.sh"

log "checking prerequisites"
need python3
# The build bakes the image with libguestfs (virt-customize). Without it the lab
# does not run — and it is better to fail here, loudly, than halfway through a
# build that takes minutes.
command -v virt-customize >/dev/null 2>&1 \
  || die "libguestfs (virt-customize) is missing from PATH. Install it: sudo apt install libguestfs-tools"
delonix_ok
# libguestfs builds its appliance from the HOST's running kernel. Debian/Ubuntu
# ship /boot/vmlinuz-* readable by root only, and every kernel update brings a
# new one back at 0600 — then the build dies later with an opaque
# "supermin exited with error status 1". Say it here, with the remedy.
KIMG="/boot/vmlinuz-$(uname -r)"
if [ -e "$KIMG" ] && [ ! -r "$KIMG" ]; then
  die "${KIMG} is not readable by your user, and libguestfs needs it to build the image.
  Fix (lowers a host security boundary: any local user can then read the kernel image):
    sudo chmod 0644 ${KIMG}
  or run install.sh with --with-image-build, which does the same and says how to revert it.
  A kernel update installs the next image at 0600 again."
fi

NAME="lab6vm"
TAG="my-base:1.0"
BUILDDIR="${LAB_STATE_DIR}/build"
KEY="${LAB_STATE_DIR}/id_ed25519"
state_set NAME "$NAME"
state_set TAG  "$TAG"
state_set BUILDDIR "$BUILDDIR"
state_set KEY  "$KEY"

# A key for the lab ONLY, so the harness does not depend on the reader having
# one — and so the image we build is self-contained and reproducible.
if [ ! -f "${KEY}.pub" ]; then
  log "generating a lab ed25519 SSH key (${KEY})"
  ssh-keygen -t ed25519 -N '' -C "delonix-lab-6" -f "$KEY" >/dev/null
fi

# Idempotence: undo leftovers from a previous run (VM + image + context).
if [ -n "$(vm_field "$NAME" status)" ] || "${DELONIX}" describe vm "$NAME" >/dev/null 2>&1; then
  warn "VM '${NAME}' already existed — destroying it"
  remove_or_die "leftover VM ${NAME}" 120 "${DELONIX}" vm destroy "$NAME" -f
fi
if vm_image_exists "$TAG"; then
  warn "image '${TAG}' already existed — removing it"
  remove_or_die "leftover VM image ${TAG}" 60 "${DELONIX}" vm image rm "$TAG"
fi
rm -rf "$BUILDDIR"; mkdir -p "$BUILDDIR"

log "generating the VMfile scaffold (vm image init) in ${BUILDDIR}"
"${DELONIX}" vm image init my-base -d "$BUILDDIR" >/dev/null

# The scaffold points SSHKEY at ~/.ssh/id_ed25519.pub. We swap in the lab's key
# so the build does NOT depend on the reader's environment — the rest of the
# VMfile stays exactly as it is (it still "builds as written"). Fails loudly if
# the line does not exist (the scaffold changed shape).
# The scaffold is named `Vmfile`; older binaries wrote `VMfile` (still accepted).
VMFILE=""
for f in Vmfile VMfile; do [ -f "${BUILDDIR}/${f}" ] && { VMFILE="${BUILDDIR}/${f}"; break; }; done
[ -n "$VMFILE" ] || die "'vm image init' wrote neither Vmfile nor VMfile in ${BUILDDIR} — update this lab."
state_set VMFILE "$VMFILE"
grep -q '^SSHKEY ' "$VMFILE" \
  || die "the Vmfile scaffold has no 'SSHKEY ' line — the format of 'vm image init' changed; update this lab."
sed -i -E "s|^SSHKEY .*|SSHKEY my-base ${KEY}.pub|" "$VMFILE"

ok "prepared — context=${BUILDDIR} image=${TAG} vm=${NAME}"
