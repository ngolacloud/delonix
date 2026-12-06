# ADR-0113: A `FROM scratch` Vmfile builds its root filesystem in containers, one cached layer per step, and becomes a disk only at the end

- **Status:** **Proposed** (2026-12-04). Design only, awaiting the owner's GO. Spike S2 comes
  before any code. The owner already chose the direction when asked how to read "build stages
  with containers and layer reuse" (2026-12-04): *the root filesystem in OCI layers*, rather
  than a container stage beside the VM stages or a cache of qcow2 overlays. This ADR is that
  choice written down, with the questions it leaves open.
- **Date:** 2026-12-04
- **Deciders:** Walter Angolar (owner)
- **Relates to:**
  - ADR-0110, which this builds on. Its `FROM scratch` + `BOOTSTRAP` makes the root filesystem
    from packages. The empty disk and the builder VM were the means, not the point. Its
    open item "a cache of the bootstrapped base" is closed by this ADR.
  - ADR-0103: `KERNEL`, `INITRD` and `BOOT direct` are unchanged. They still run, but on the
    finished tree instead of inside the builder VM.
  - `bins/delonix/src/cmd/build.rs`: `delonix build`'s rootless layer cache, a rolling hash
    chain with one reflinked snapshot of the rootfs per step. This ADR reuses that mechanism. It
    does not write a second one.

## Context

A `FROM scratch` Vmfile builds today like this (ADR-0110):
1. An empty qcow2 is made.
2. The distro's cloud image boots as a throwaway builder (a libguestfs appliance).
3. The floor is bootstrapped into the empty disk.
4. Then every step runs inside that guest: `INSTALL`, `RUN`, `COPY`, `KERNEL`, `INITRD`,
   `AUTOSTART`, the identity reset and the SELinux relabel.

Measured on this host for `BOOTSTRAP rocky:9` + `KERNEL` + `INITRD` (2026-12-03), out of 708 s:
- the bootstrap took 5 min 26 s;
- the ten steps inside the guest took another 5 min 24 s.

**Nothing is reused between builds.** These rebuild from zero:
- the same recipe built twice;
- two recipes that share their first eight lines, such as `images/samba` and a sibling file
  server;
- an image changed in its last `COPY`.

The owner wants two things:
- every official image built this way (bases, the k8s golden image, the app recipes);
- builds of similar images to be fast.

With today's mechanism, the second goal cannot be met: each image pays the full ~12 minutes.

The engine already has what a fast path needs:
- a container runtime;
- `delonix build`, whose rootless cache keys each step by a rolling hash and clones a cached
  snapshot of the root filesystem on a hit.

A container build and a disk differ only at the end, in the step that turns a tree into
something bootable.

## Decision

**A `FROM scratch` stage builds its root filesystem as a directory tree, in a working container,
with one cached layer per step. The tree becomes an ext4 filesystem in a qcow2 only at the end.**

### The steps, and where each one runs

| Step | Where | Cached |
|---|---|---|
| `BOOTSTRAP` | a builder container of the release: `mmdebstrap --mode=unshare` for the apt family, `dnf --installroot` for the rpm family, writing into the stage's tree | yes, keyed by release, `--include`, `SLIM` and the floor's own version |
| `INSTALL`, `REMOVE`, `RUN`, `COPY`, `ENV`, `USER`, `AUTOSTART` | a working container whose root **is** the stage's tree, as `delonix build` runs a Dockerfile | yes: one link of the hash chain per step, `COPY` hashing the bytes it copies |
| `KERNEL`, `INITRD` | the same working container (the package manager and dracut or `update-initramfs` run in a chroot; neither needs the running kernel) | yes |
| the identity reset, the floor check, the footprint | on the tree | no; they are cheap and always run |
| tree → disk | `mkfs.ext4 -d <tree>` into a sized image with the per-build UUID, `qemu-img convert` to qcow2 | no |
| SELinux relabel (rpm family) | the one place a VM is still needed: a single appliance pass on the finished disk, `setfiles` as today | no |
| kernel and initrd extraction, compaction | as today | no |

Steps that did not change reuse their cached layer:
- a rebuild that changes only the last `COPY` re-runs that `COPY` and the cheap tail;
- two recipes with the same `BOOTSTRAP` line share the bootstrap. The hash chain makes that
  sharing exact: a layer is reused only after an identical prefix.

**Stages `FROM <image>` that edit a cloud image keep today's path.** This ADR changes only
`FROM scratch`. A stage `FROM ubuntu:24.04` still boots the builder and edits the disk, because
there the disk *is* the input.

**`FROM <oci-image> AS build` comes almost free.** A stage whose `FROM` is a container image
(`docker.io/library/golang:1.23`) is an ordinary `delonix build` stage. `COPY --from=build` into a
scratch stage is then a copy between two trees, with no `virt-copy-out` and no VM. This answers
the "build stage with containers" half of the request: compile in a container, ship the
binary in a VM image.

### Rootless, and what ownership and labels need

The cache is rootless only, as in `delonix build`. The tree is written inside a user namespace,
so files that are root-owned in the image are owned by a subordinate uid on the host. The
tree → disk step therefore runs `mkfs.ext4 -d` **inside the same user namespace**, where those
files are root again, and the filesystem records root. Spike S2 has to prove this byte for
byte against today's path.

`security.selinux` cannot be set from an unprivileged namespace. That is why the relabel stays a
final appliance pass, as it is today. File capabilities (`security.capability`) are namespaced
and survive. S2 checks that too (`getcap` on `ping`, `newuidmap`).

## Spike S2 — what it must show before any code lands

Built on this host, against today's path, on the samba recipe and on `BOOTSTRAP rocky:9` + kernel:
1. **The same image:**
   - the same package list (`dpkg -l` / `rpm -qa`);
   - the same owners, modes and capabilities on every file (`find -printf '%u %g %m %p'`, `getcap -r`);
   - SELinux Enforcing with 0 AVC denials on Rocky.
2. **It boots** on Cloud Hypervisor and libvirt, with the ADR-0110 checks: cloud-init `done`,
   `running` with no failed unit, an address, the root grown, a fresh machine-id.
3. **The times:**
   - a cold build;
   - a warm rebuild with no change;
   - a rebuild after changing the last `COPY`;
   - a second recipe that shares the `BOOTSTRAP` line.

   GO if the warm rebuild is under a minute and the shared-bootstrap build skips the bootstrap.
   NO-GO, and this ADR is withdrawn, if (1) cannot be met rootless.

## Phases

| Phase | What | Done when |
|---|---|---|
| S2 | Spike, as above | GO or NO-GO written into this ADR with the numbers |
| P1 | `FROM scratch` stages on the tree path, with the cache and `--no-cache` | every `FROM scratch` recipe in the repo builds through it, (1) and (2) hold, and the old in-guest path is removed for `FROM scratch` |
| P2 | `FROM <oci-image> AS <name>` + `COPY --from` into a scratch stage | a recipe compiles in a container and ships the binary in a booted VM |
| P3 | the official images (ADR-0110's follow-up: bases, k8s golden, `images/`) built on it | `vm-image.yml` publishes them from the tree path |

## Alternatives considered

- **A cache of qcow2 overlays, one per step, keyed the same way.** It keeps the in-guest
  execution, so a cache miss still boots the builder. Each step needs a qcow2 backing chain, and
  long chains are slow to read and fragile to move. It was the second option in the question,
  and the owner did not choose it.
- **A container stage only (`FROM golang AS build`, `COPY --from`), with no cache.** Compiling
  gets faster, but rebuilding an image does not. That was the third option.
- **Keep everything in the guest and cache only the bootstrapped floor as a base image.** This
  is ADR-0110's open item. It saves the bootstrap, about 45 % of the build, and nothing after
  it. P1 subsumes it.

## Consequences

- A warm rebuild should take as long as the steps that changed, plus making the disk.
  S2 measures it.
- The builder VM is no longer needed for `FROM scratch`, except for the rpm relabel pass. Hosts
  without KVM can then build Debian and Ubuntu scratch images, which they cannot today.
- The cache costs disk space. As in `delonix build`, it is a full reflinked snapshot per cached
  step, so on a filesystem without reflink each step costs a full copy of the tree. Clearing it
  is `delonix prune`'s job, which already covers the build cache.
- **Package archives move.** A cached `BOOTSTRAP` or `INSTALL` keeps the packages of the day it
  ran until `--no-cache`. That is Docker's `apt-get update` problem, and the answer to it is
  open below.

## Open questions for the owner

1. **How a cached package step expires.**
   - **Recommended:** Docker's rule. It stays cached until `--no-cache` or `--pull`. The
     official images in CI always build with `--no-cache`.
   - Alternatives:
     - a maximum age per layer, such as 7 days;
     - keying on the archive's `Release` / `repomd.xml` date, which is exact but needs the network
       just to check the cache.
2. **Root mode.**
   - **Recommended:** rootless only, as in `delonix build`. A root build runs the tree path
     without the cache.
3. **Where the rpm relabel runs.**
   - **Recommended:** a final appliance pass, as today.
   - Alternative: `/.autorelabel` at first boot. It is cheaper to build, but every VM's first
     boot pays a relabel and a reboot.
