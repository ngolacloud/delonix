# ADR-0113: A `FROM scratch` Vmfile builds its root filesystem in containers, one cached layer per step, and becomes a disk only at the end

- **Status:** **Accepted** (2026-12-11, by the owner) — P1 built and measured on 2026-12-13
  (see "P1 — result"); P2 built and proven the same day (see "P2 — result"); P3 closed the same
  day: the five `vm-image.yml` goldens build on the tree path, proven on this desktop and on the
  GitHub runner (see "P3 — first slice"), and the `images/` recipes that are `FROM scratch` build
  and boot on it. The appliances are not P3, by the owner's choice (see "P3 — closed").
  Proposed
  on 2026-12-04, and Spike S2 was measured on 2026-12-06 (see "Spike S2 — result"). On 2026-12-11
  the owner gave the GO, choosing this path so that VM images are published and pulled by layer
  (ADR-0126). The same day the owner answered the three open questions; the answers are in
  "Decided (2026-12-11)". The direction itself was chosen on 2026-12-04, when the owner was asked
  how to read "build stages with containers and layer reuse": *the root filesystem in OCI
  layers*, rather than a container stage beside the VM stages or a cache of qcow2 overlays.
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

## Spike S2 — result (2026-12-06)

Run on this host with a throwaway harness, not engine code. The harness takes the engine's own
scripts byte for byte (the `BOOTSTRAP` script and the in-guest ops of the final stage, dumped from
`vm image build`) and changes only where they run:
- `BOOTSTRAP` runs in a rootless builder container of the release, with the tree bind-mounted where
  the engine mounts the target disk;
- every other op runs in a chroot of the tree, inside `podman unshare`, as one cached snapshot per
  step;
- `mkfs.ext4 -d` runs inside the same user namespace, followed by one `virt-customize` pass for
  the rpm relabel.

The same recipes were built on today's path for comparison: `images/samba`, and
`BOOTSTRAP rocky:9` + `KERNEL kernel-core` + `INITRD` + `BOOT direct`.

**1. The same image.** The two disks were read file by file through libguestfs (`tar-out` with
numeric owners and xattrs; hard links resolved):

| | Rocky 9 | samba (Debian trixie) |
|---|---|---|
| entries in common | 19 454 | 12 348 |
| owner differs | 0 | 0 |
| mode differs | 1: `/` is `0555` today, `0755` from the tree | 0 |
| capability differs | 0 (the same 4 files: `arping`, `clockdiff`, `newuidmap`, `newgidmap`) | 0 (none in either) |
| SELinux label differs | 0 | — |
| content differs | 18, all per build: logs, `fstab` (UUID), rpm/dnf databases, `random-seed`, `cacerts`, and the initramfs | 9, all per build: logs, `fstab`, apt caches, and the initrd |
| only on one side | `/run/blkid` (left by the builder) | 14 static nodes in `/dev` only today; `/dev/null` a different type |

Every package file under `/usr` has the same bytes on both paths. The differences that are not per
build all come from one cause, `mknod` refused in a user namespace:
- the image's static `/dev` nodes (Debian; devtmpfs covers `/dev` at boot);
- the 5 device nodes dracut puts in the initramfs (`console`, `kmsg`, `null`, `random`,
  `urandom`);
- the root directory's mode, which `mkfs.ext4 -d` does not take from the tree.

Each has an unprivileged fix that S2 did **not** prove: write the nodes and the mode into the
filesystem image with `debugfs`, and append a cpio holding the nodes to the initramfs.

The tree's initramfs also lacks dracut's `virtfs` module. Today's build picked it up from the
builder VM's environment.

The harness found one more defect and fixed it. `virt-customize` writes a machine-id into an
empty `/etc/machine-id` when its session starts. Today's path empties the file again in the
identity reset. A separate relabel pass has to empty it after.

**2. It boots.** All eight combinations came up clean with the ADR-0110 checks, on a 6 GiB disk:
- two recipes × two paths × two backends (Cloud Hypervisor and libvirt);
- cloud-init `done`, `running` with 0 failed units;
- an address, and the root grown to about 5.9 GiB;
- a fresh machine-id in each VM;
- on Rocky, SELinux Enforcing with 0 AVC denials.

**3. The times.** The host was shared, at load 10 to 40. Package downloads ran at 0.4 to 1.2 MB/s
on both paths, so cold numbers measure the mirrors more than the method.

| | today's path | tree path |
|---|---|---|
| Rocky 9, cold | 1010 s (bootstrap 730 s, steps 136 s) | bootstrap 921 s + `KERNEL` 473 s (network-bound) |
| Rocky 9, warm, no change | the cold cost again (no cache; not re-measured) | **105–113 s**: final copy 13–19 s, tree → disk 43–48 s, relabel pass 35–49 s |
| samba, cold | 459 s | not measured cleanly (the run was split by harness fixes) |
| samba, warm, no change | the cold cost again (no cache; not re-measured) | **18.7 s** (23 of 23 steps from cache) |
| samba, last `COPY` changed | the cold cost again (no cache; not re-measured) | **222 s**: 14 steps re-run, each paying a full snapshot on ext4 (1–18 s), plus 91 s of tree → disk |
| sibling recipe, same `BOOTSTRAP` line | — | the **bootstrap was skipped**; 536 s, of which `KERNEL` 168 s, `INITRD` 172 s and `INSTALL` 82 s |

**Against this ADR's criteria:**
- *Warm rebuild under a minute:* met for the apt family (18.7 s). **Not met for the rpm family**
  (105–113 s): the relabel pass needs an appliance boot, and making the disk costs about 45 s.
- *The shared-bootstrap build skips the bootstrap:* met.
- *NO-GO if (1) cannot be met rootless:* owners, modes, capabilities and labels are met rootless.
  The device nodes and the root mode are not, and their unprivileged fixes are known but unproven.

**What it did not measure:**
- a filesystem with reflink, where a snapshot is close to free (this host is ext4, so every
  cached step is a full copy of the tree);
- `--no-cache` and cache expiry;
- `FROM <oci-image> AS build` with `COPY --from`.

The decision stays with the owner. The status remains Proposed until then.

## P1 — result (2026-12-11 to 2026-12-13)

Engine code now, not a harness: `vm image build` sends every `FROM scratch` stage down the tree
path (`bins/delonix/src/cmd/vmfile_tree.rs`), and the in-guest path for those stages is gone.
- `BOOTSTRAP` runs in a chroot of the release's OCI image (the builder), which gets one prepared
  layer (`mmdebstrap`, or `systemd` for dnf). The tree is bind-mounted at the target.
- Every other line is one cached overlay layer, run in the build's user namespace: a chroot with
  its own pid namespace, a fresh `/dev`, `proc`, `sys`, and the host's `resolv.conf` for the run.
- The key chains the builder image, the prepared layer, the `BOOTSTRAP` script and each line. A
  `COPY` is keyed by its content, never by its host path. A password line is never cached, and
  nothing after it is.
- The three unprivileged fixes S2 left unproven are in:
  - `debugfs` writes the root directory's mode and the 8 static `/dev` nodes into the filesystem;
  - a cpio with dracut's 5 nodes is put in front of the rpm initramfs;
  - the appliance's last step puts `/etc/machine-id` back the way the tree left it. P1 met S2's
    finding again on Rocky: the two VMs booted with one id until this step landed.
- Every script runs under umask 022, the in-guest path's. The comparison below found the first
  build inheriting the caller's 0002: 9 files at 0664 and directories at 0775.
- The appliance (`virt-customize`) runs only for grub (`BOOT firmware`) and the SELinux relabel.
  A Debian or Ubuntu image with `BOOT direct` never boots it.

Measured on this host, shared with other sessions at load 20 to 70:

| | cold | warm, no change | boots (Cloud Hypervisor / libvirt) |
|---|---|---|---|
| `images/samba` (Debian, `BOOT direct`) | bootstrap 22 m, `KERNEL` 8 m, `INSTALL` 2.5 m (network-bound) | **123 s**: every line from the cache, tree → disk 61 s | 85 s / 206 s: cloud-init `done`, `running`, 0 failed, smbd active, `smb.conf` 0:0, `/dev/null` a character device |
| `images/rocky/vm.yaml` (`BOOT firmware`, rpm) | 2399 s: builder 3 m, bootstrap 6 m, `KERNEL` 4.7 m, appliance 22 m | **148 s**: every line from the cache, tree → disk 23 s, appliance 1 m 49 s | 40 s UEFI / 26 s BIOS: as above, SELinux Enforcing, one machine-id per VM |
| `images/debian/vm.yaml` (bookworm, `BOOT firmware`) | 282 s | — | 43 s UEFI / 19 s BIOS |
| `images/ubuntu/vm.yaml` (26.04, `BOOT firmware`) | 614 s | — | 16 s UEFI / 17 s BIOS |
| `images/fedora/vm.yaml` (44, `BOOT firmware`, rpm) | 2705 s | — | 38 s UEFI / 28 s BIOS, SELinux Enforcing |

Every booted VM passed the ADR-0110 checks: cloud-init `done`, `running` with 0 failed units, an
address, the root grown, its own machine-id, and `/dev/null` a character device. Every image left
the build with `/etc/machine-id` empty.

The same phase took 1 to 8 minutes from one run to the next with nothing changed. `mkfs.ext4 -d`
spent minutes waiting on the disk (state `D`, 2 % CPU) while other sessions wrote. On an idle
host (2026-12-13) the whole samba build, cold, took 131 s, tree → disk 9.7 s. These numbers
measure the host as much as the path.

**(1) The same image.** Samba and Rocky 9 were built again on 2026-12-12/13 with the in-guest
path (the installed binary) and compared file by file with the tree path's, as in S2
(`guestfish tar-out` with numeric owners, xattrs and labels; hard links take their target's):

| | Rocky 9 | samba (Debian trixie) |
|---|---|---|
| entries in common | 20 899 | 12 361 |
| type, mode, link, device numbers | 0 differ | 0 differ |
| capability | 0 differ (the same 4 files) | 0 differ (none in either) |
| SELinux label | 0 differ | — |
| owner differs | 2: `/etc/motd`, `/etc/cloud/cloud.cfg.d/user-data.cfg` (1000 → 0) | 1: `/etc/samba/smb.conf` (1000 → 0) |
| content differs, outside per-build files | `/tmp/builder.log` (virt-customize's own log, on both paths) | `/etc/.resolv.conf.systemd-resolved.bak` |
| only on one side | the in-guest path's stray `/dev/null`, an 18-byte regular file | 101 entries of `/var/cache/apparmor` only on the tree path; `/tmp/builder.log` only on the in-guest path |

S2's root-mode difference is gone. The differences that remain are listed with their causes:
- The owner changes are `COPY`'s. Today's path left a copied file at the builder's uid; the tree
  path writes it as root.
- `.resolv.conf.systemd-resolved.bak` is the resolver of the place the image was built in, saved
  by systemd-resolved's install script. It held the builder VM's resolver before; it holds the
  host's systemd-resolved stub now. Neither is the VM's.
- The AppArmor cache is compiled at install time when the kernel has AppArmor. A VM compiles it
  again on boot if its kernel's features differ.

Every recipe the repo has with `FROM scratch` builds through the tree path, (1) and (2) hold, and
the in-guest path for `FROM scratch` is gone: P1 is done.

## P2 — result (2026-12-13)

A VMfile stage written `FROM --container <image> AS <name>` is built by `delonix build`'s own stage
builder (`build::with_container_stage`): the same work container, network, cache and progress.
When the stage ends, each path a later stage names in `COPY --from=<name>` is copied out of its
tree onto the host, and the container is removed. In a `FROM scratch` stage that copy is then one
more cached layer, keyed by its bytes, with no `virt-copy-out` and no VM.

Proven with a recipe kept outside the repo:
- a Go HTTP server compiled in `golang:1.23-alpine` (`WORKDIR`, `COPY . .`, `ENV CGO_ENABLED=0`,
  `RUN go build`);
- copied into a `FROM scratch` Debian trixie image as a systemd service.

| | cold | warm, no change |
|---|---|---|
| build | 220 s: `go build` 15.7 s, `BOOTSTRAP` 1 m 32 s, `KERNEL` 39 s, `COPY --from` 0.2 s, tree → disk 13 s | **48 s**: the container stage and every line of the VM stage from the cache |

It booted on Cloud Hypervisor (17 s) and libvirt (22 s). Each VM passed the ADR-0110 checks; the
service was `active`, the binary root-owned, and `GET /` on port 8080 answered
`hello from a binary compiled in a container (go1.23.12)`.

One thing it showed that is not P2's: the binary was mode 0775. A `delonix build` `RUN` runs
under the invoking session's umask (0002 on this desktop), where Docker's runs under 0022. That is
a defect of `delonix build` itself, measured on its own (`RUN touch /f` gives 0664), and left to
its own change.

## P3 — first slice: the `vm-image.yml` goldens (2026-12-13)

Until P3 a `--from-scratch` golden was half on the tree path. The floor (`BOOTSTRAP`, `KERNEL`,
`INITRD`, `BOOT firmware`) was built by P1, and then the golden recipe ran on the finished disk
in `virt-customize`, with passt as the appliance's network. That is why the workflow built passt
from source: the runner's own refuses libguestfs.

Now the recipe is handed to the same builder as more lines of the floor's last stage
(`vmfile::build_parsed_with`):
- `golden_groups` makes each recipe operation one cached layer of the tree, keyed like a Vmfile
  line;
- they run in a chroot, after the floor's lines and after grub's packages;
- the disk is made once, at the end;
- no `virt-customize` runs the recipe;
- the appliance that remains runs without a network. It writes grub to the disk and, on rpm,
  relabels SELinux.

What changed to get there:
- **`BOOT firmware` split in two.** grub's packages are a tree layer
  (`vmfile_kernel::bootloader_packages_op`, cached like any other line). Only `grub-install` and
  `grub-mkconfig` stay in the appliance, which now always gets `--no-network`. This applies to
  every `FROM scratch` Vmfile, not only the goldens. On rpm, the copy of the kernel into `/boot`
  moved into the same tree layer: the recipe records the kernel version from `/boot`, and with
  the copy in the appliance rocky:9 recorded an empty `/etc/delonix-kernel-version`.
- **grub's packages before the recipe.** The recipe writes the image's package inventory, and
  grub belongs in it. With grub's packages after the recipe, Debian listed 215 packages of 229.
- **`--offline` holds on the tree.** The recipe's commands run in a network namespace with nothing
  in it (`CHROOT_SH`, 4th argument `off`). A cache entry made with the network is never reused by
  an offline build.
- **The offline k8s recipe still reads a disk.** It fetches the guest agent's closure from the
  archive with the floor's codename and installed packages, so it builds the floor on its own
  first. The build with the recipe then stacks the floor's layers from the cache.
- **One line of progress on a terminal.** The k8s golden has 77 operations. On a live terminal
  they are one line, renamed as it goes, as `delonix build` shows a stage:
  `golden recipe (19 steps, 19 from the cache)`. Off a terminal (a CI log), each operation keeps
  its own line.
- **`chmod 0755` instead of `chmod +x`** for the binaries the golden installs. The copy keeps the
  source's mode, and a binary built under a 0002 umask came out 0775.
- **`vm-image.yml`:**
  - passt is only built for a `--no-k8s` build from the cloud image;
  - a step prepares the runner for the tree: a subordinate id range, `uidmap`, `fdisk`, and
    `kernel.apparmor_restrict_unprivileged_userns=0`;
  - a `publish` input (default true) can turn the push off, to build and probe only.

### The five goldens, built and booted (on this desktop)

Each was built with `vm image build --from-scratch` by the branch's binary, booted by BIOS on
libvirt and by UEFI on Cloud Hypervisor, and compared file by file with the image published
under the same tag (the P1 comparator, `guestfish tar-out` with owners, xattrs and labels).

| golden | build | boot BIOS / UEFI | packages (published → new) | file by file |
|---|---|---|---|---|
| `delonix-vm-base:debian-trixie` | 118 s (floor cached); **78 s warm** | 26 s / 20 s | 229 → 229, same versions | 0 type, mode, link, device, capability, label differences |
| `delonix-vm-base:ubuntu-24.04` | 249 s (`BOOTSTRAP` 1 m 12 s) | 24 s / 20 s | 229 → 229, 3 newer versions | as above |
| `delonix-vm-base:rocky-9` | 236 s (floor cached) | 22 s / 42 s, SELinux Enforcing | 255 → 255, 19 newer versions | as above; the 19 newer versions (the kernel, openssl, glibc…) account for every content, link and path difference |
| `delonix-vm-base:fedora-44` | 988 s cold (builder 2 m 23 s, `BOOTSTRAP` 4 m 39 s, `KERNEL` 3 m 49 s) | 27 s / 45 s, SELinux Enforcing | 243 → 243, 15 newer versions | as above, and one label: `/etc/resolv.conf` is now `net_conf_t`, the policy's own, where the published one had `etc_t` |
| `delonix-vm-k8s:1.37` (`--offline`) | 505 s, the floor probe included | 36 s / 33 s | 250 → 251 | `kubeadm init --cri-socket=unix:///run/delonix-cri.sock` rc 0 in 24 s, node registered with `delonix://0.2.1` |

A rootless `delonix run --rm alpine echo` inside the VM:
- printed `rootless-ok` on the Debian, Ubuntu and Fedora bases;
- on Rocky 9 could not start, because the desktop's binary asks for `GLIBC_2.39`. `vm-image.yml`
  builds it on ubuntu-22.04 for exactly that reason;
- on the k8s golden has no `slirp4netns`, like the published one: that image runs containers
  through `delonix-cri`, as root.

The differences that are not the archive's:
- **Owners.** On the published images, everything `virt-customize --copy-in` put in belongs to
  uid 1001, the GitHub runner's account: the binaries, the `delonix-cri` unit and the k8s
  golden's pre-seeded image store. On the tree they are root's, as P1 found for `COPY`.
- **The k8s golden's extra package.** `lsb-release` is part of the apt floor since ADR-0110's
  finding 9 (cloud-init's apt module reads the codename from it). The published k8s golden
  predates that, and the published base already has it.
- **Modes.** On the k8s golden, the files copied from this desktop (the pre-seeded blobs, the
  `delonix-cri` unit) are 0664/0775, because the copy keeps the source's mode and this desktop's
  umask is 0002. The published images and a runner build have 0644/0755. The old path kept modes
  the same way.

Found and left to their own change: both paths ship `/tmp/builder.log` (`virt-customize`'s own log
inside the guest) and `/etc/.resolv.conf.systemd-resolved.bak`. The second is the build host's
resolver configuration, saved by systemd-resolved's postinst: on the published Debian base it is
the Azure runner's search domain. Both were taken out later the same day: the tree's finish
removes the `.bak`, and the last command inside the guest removes the log after the relabel. The
images already published keep them until they are built again.

### On the GitHub runner (2026-12-13)

`vm-image.yml` ran from the branch's head (`7733a9b74`) with `publish` off, once per golden. The
tree's prerequisites step gave the runner a subordinate range, overlayfs ran in the user
namespace, and every golden was built by the tree path and booted by the workflow's own probe.
The login and push steps were skipped.

| golden | run | the build step | boot probe BIOS / UEFI | packages |
|---|---|---|---|---|
| `delonix-vm-base:debian-trixie` | 49168072755 | 70 s | kernel at ~4 s / ~4 s | 229 |
| `delonix-vm-base:ubuntu-24.04` | 49168081826 | 109 s | ~4 s / ~4 s | 229 |
| `delonix-vm-base:rocky-9` | 49168090688 | 159 s | ~4 s / ~4 s | 255 |
| `delonix-vm-base:fedora-44` | 49168099503 | 103 s | ~6 s / ~4 s | 243 |
| `delonix-vm-k8s:1.37` (`--offline`) | 49167631216 | 160 s | ~4 s / ~4 s | 251 |

The package counts are the ones the desktop build gave. The runner is faster than this desktop
because its network is: Fedora's cold build took 988 s here and 103 s there. No step ran
`virt-customize` on the recipe; the word appears in the log only in the comments of the tools
step. Publishing is the same workflow with `publish` on, and needs no change.

## P3 — closed: the `images/` recipes, and what P3 does not cover (2026-12-13)

On 2026-12-13 the owner chose to close P3 here. It does not take on the appliances, for the
reasons below.

**The `images/` recipes that are this ADR's.** The four distro recipes (`images/{debian,ubuntu,
rocky,fedora}/vm.yaml`) and `images/samba/Vmfile` are `FROM scratch`, and P1 already put them on
the tree path. Three of them were built again by the develop binary after P3's first slice
(`cfc1b6f23`), with this desktop's tree cache, and booted on both backends:

| recipe | build | steps from the cache | boot Cloud Hypervisor (UEFI) / libvirt (BIOS) |
|---|---|---|---|
| `images/debian/vm.yaml -t trixie` | 127 s | 1 of 25 (`BOOTSTRAP`) | 20 s / 27 s |
| `images/ubuntu/vm.yaml -t 24.04` | 128 s | 1 of 25 (`BOOTSTRAP`) | 29 s / 35 s |
| `images/rocky/vm.yaml -t 9` | 193 s | 24 of 25 | 150 s / 104 s, SELinux Enforcing |

Every boot ended with cloud-init `done`, the system `running`, no failed unit, and its own
machine-id. Rocky's boots are slower than P1's 40 s / 26 s because the desktop was at load 47
from other builds; the build itself did not change.

`images/samba/Vmfile` and `images/fedora/vm.yaml` were not built again: the disk had 10 GiB left.
Both are proven on the tree path by P1 (see "P1 — result"). `samba` boots `BOOT direct`, so P3's
split of `BOOT firmware` does not reach it. Fedora's floor with `BOOT firmware` and the split is
the `delonix-vm-base:fedora-44` golden, built and booted on the runner above.

**The vendor appliances (`vm-appliances.yml`): OPNsense, Proxmox (pve, pbs, pmg, pdm), TrueNAS.**
Each image is the vendor's own artifact:
- OPNsense publishes a pre-installed disk (the `nano` variant, FreeBSD), and the build is a
  verified download and a `qemu-img convert`;
- Proxmox's builder runs the vendor's automated installer from its ISO, with an answer file,
  against an empty disk in QEMU;
- TrueNAS's builder boots the vendor's ISO and drives its installer (`truenas_install.py`).

The tree path assembles a Linux tree from a distro's archive. Putting these images in layers
would mean replacing the vendor's artifact or installer with our own assembly, which makes a
different product. They stay as they are.

**The six software appliances: glpi, wazuh, monitoring, carbonio, freepbx, openstack.** Their
base is `scripts/appliances/scratch-base.sh`, a `FROM scratch` Vmfile, so it has been built by
the tree path since P1. What they install runs in the booted VM from a cloud-init seed, because
the steps need running services:
- GLPI starts MariaDB (`systemctl enable --now mariadb`) and imports its schema with `mysql`;
- Carbonio starts and restarts PostgreSQL;
- OpenStack runs `kolla-ansible bootstrap-servers` and pulls its images through Docker.

A chroot has no init to run them. No workflow builds these appliances: `vm image build -f
images/<name>/vm.yaml` runs the builder on a host that has the RAM and disk.
Moving their install onto the tree (packages as layers, the steps that need services on first
boot or in the guest) would change how each appliance behaves. That is a decision of its own,
not this ADR's.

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

## Decided (2026-12-11)

The owner's answers to the three questions below:
1. **Expiry:** Docker's rule. A cached package step stays cached until `--no-cache` or `--pull`.
   The official images in CI always build with `--no-cache`.
2. **Root mode:** rootless only. A root build runs the tree path without the cache.
3. **Relabel:** a final appliance pass when building. When a layered image is pulled, the relabel
   runs during the pull (ADR-0126 D2).

The GO also adds a fourth requirement, decided in ADR-0126: the layers built here are the layers
published, and a pull downloads only those the client lacks.

## Decided (2026-12-13), for P2

The owner's answers when P2 started:
1. **How a recipe names a container stage:** `FROM --container <image> AS <name>`. A plain
   `FROM ubuntu:24.04` already means a VM disk, so the flag says it, as `--platform` does in a
   Dockerfile. The alternatives were an `oci://` prefix on the reference, and inferring it from a
   stage only read by `COPY --from`, which would give `ubuntu:24.04` two meanings.
2. **What a container stage takes:** `RUN`, `COPY`, `ENV`, `USER`, and a new `WORKDIR` that exists
   only there. The alternative was no `WORKDIR`, with `RUN cd <dir> && …`.

## Open questions for the owner (answered above)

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
