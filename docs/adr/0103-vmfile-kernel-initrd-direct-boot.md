# ADR-0103: The kernel is declared in the Vmfile, and an image can boot it directly (`KERNEL`, `INITRD`, `BOOT`)

- **Status:** Accepted (2026-11-27, by the owner). Spike S0 is **GO**. **P1, P2 and P3 built**
  (`KERNEL`/`INITRD`, `BOOT direct`, push/pull of the kernel and initrd), and **`KERNEL --file=`
  built** (a kernel from outside the image, booted with no initrd), and the **`vm.yaml` fields**
  (`slim`, `autostart`, `budget`, `kernel`, `initrd`, `boot`), and **`BOOT direct
  --purge-bootloader` built** (the recipe drops grub, shim and the boot partitions), and the
  **purge recorded in the image so `--firmware` is refused by name** (2026-12-15), and the
  **rpm path measured on a real Rocky 9 guest** (2026-12-16, which found and fixed a defect that
  made `--purge-bootloader` impossible on ANY rpm guest) — see the addenda. **This ADR is complete:
  nothing in it is waiting on code or on a decision.**
- **Date:** 2026-11-27
- **Deciders:** Walter Angolar
- **Relates to:** the first phase of small images (PR #1056: `SLIM`, `INSTALL`, `REMOVE`,
  `AUTOSTART`, `BUDGET`), ADR-0091 (the `cloud-v1` baseline puts `console=ttyS0` on the kernel
  cmdline through grub), ADR-0076 (VM image defaults), ADR-0018 (VM images stay amd64),
  ADR-0017 (signing VM images).

## Context

The first phase made an image what its recipe declares and measured it. The measurement points at
what no directive can touch yet: **how the image boots**. Measured on the Debian trixie cloud
image (`debian-13-genericcloud-amd64-20250814-2204`) after the samba recipe in `images/samba/`:

| What | Size | Why it is there |
|---|---|---|
| `linux-image-6.12.41+deb13-cloud-amd64` | 33.4 MiB installed | the kernel and its modules |
| `grub-common` + `grub-efi-amd64-signed` + `grub-efi-amd64-unsigned` | 35.8 MiB installed | the bootloader the firmware hands control to |
| `/boot/efi` (vfat) | 124 MiB partition | the EFI system partition the firmware reads |
| `initrd.img-6.12.41+deb13-cloud-amd64` | 17.3 MiB | `MODULES=most`: drivers for hardware a VM never has |

Today the boot path is always: firmware (`CLOUDHV.fd`, or `hypervisor-fw`) → grub inside the
disk → the kernel inside the disk. That costs the bootloader and the ESP in every image, it is a
documented failure mode of its own (`microvm-setup.md`: «CH VM "running" but never answers» when
only `hypervisor-fw` is installed), and a recipe cannot choose its kernel: the `Vmfile` has no
instruction for it, and `kernel_version` is only recorded when the final `FROM` is a local image.

The engine already supports the other path. `VmBootSpec` carries `kernel`, `initrd` and
`cmdline` (`delonix-compute/src/domain/vm_backend.rs`), and `vm create --kernel/--initrd/--cmdline`
and the `VirtualMachine` manifest accept them. What is missing is an **image** that brings its
own.

NixOS is the model here: the kernel is part of the declared system (`boot.kernelPackages`), the
initrd carries exactly the declared modules (`boot.initrd.availableKernelModules`), and the
kernel and initrd are built artefacts beside the root filesystem, not files a bootloader finds
inside it.

### Spike S0 — direct kernel boot in Cloud Hypervisor (GO)

Run on the development host (2026-11-27), with Cloud Hypervisor v53.0, no network and no engine:
the Debian `vmlinuz` (an 11 MiB **bzImage**) and its `initrd.img` were copied out of the built
samba image with `virt-copy-out`, and the disk was converted to raw:

```bash
cloud-hypervisor --kernel vmlinuz-6.12.41+deb13-cloud-amd64 \
  --initramfs initrd.img-6.12.41+deb13-cloud-amd64 \
  --cmdline "console=ttyS0 root=UUID=<rootfs uuid> rw" \
  --disk path=disk.raw,image_type=raw --cpus boot=1 --memory size=1024M \
  --serial file=serial.log --console off
```

- The kernel booted with no firmware. With the disk writable (second run) it mounted the root
  `r/w` at 0.91 s; AppArmor loaded its profiles and the guest reached `samba login:` on `ttyS0`.
- CH v53 accepts the distro's bzImage as is: no `extract-vmlinux`, no PVH ELF needed.
- Two findings for the implementation:
  - A raw disk needs `image_type=raw`. Without it, CH v53 refuses writes to sector 0 and the guest
    stalls.
  - The same boot exposed that `Vmfile` builds left a `machine-id` in the image (fixed in
    PR #1056: the final stage now resets identity).

## Decision

Three instructions, in the `Vmfile` grammar and fail-closed like the rest:

```dockerfile
KERNEL linux-image-cloud-amd64 --purge-others   # or: KERNEL --file=./vmlinux
INITRD --modules=virtio_pci,virtio_blk,virtio_net,ext4
BOOT direct --cmdline="console=ttyS0 quiet"     # or: BOOT firmware (today's behaviour)
```

1. **`KERNEL <package> [--purge-others]`** — a step. It installs the package through the same
   path as `INSTALL` (so it needs `--network`, and `SLIM` applies). With `--purge-others`, every
   other installed kernel image package is purged together with its modules (`linux-image-*` on
   apt; the other `kernel-core` versions on dnf). The kernel version is read from the files the
   package owns (`dpkg -L` / `rpm -ql`, the `vmlinuz-<version>` it installs), never from
   `uname -r`, which inside `virt-customize` is the appliance's kernel. It is recorded as
   `kernel_version` for every `Vmfile` build, not only the ones whose base was local.
   **`KERNEL --file=<path>`** brings a kernel built elsewhere (a microVM config with virtio built
   in, no modules). It is context-confined like `COPY`, and it implies `BOOT direct`.
   At most one `KERNEL` per stage.
2. **`INITRD --modules=<list>`** — a step after `KERNEL`. It regenerates the initrd for **that**
   kernel version, with that list only:
   - initramfs-tools: `MODULES=list` plus the list in `/etc/initramfs-tools/modules`, then
     `update-initramfs -c -k <version>`;
   - dracut: `dracut --force --no-hostonly --add-drivers "<list>" … <version>`.

   Never host-only: inside `virt-customize`, the host is the libguestfs appliance, and an initrd
   tailored to it would not boot the VM. Module names are validated (`[a-z0-9_-]`).
3. **`BOOT firmware|direct [--cmdline=<…>]`** — an image property.
   - `firmware` is today's path and the default.
   - With `direct`, after the final stage the build copies the kernel and the initrd out of
     `/boot` with `virt-copy-out` into the image store, beside the qcow2:
     `<name>.vmlinuz` and `<name>.initrd`, each with its sha256.
   - `VmImage` gains `boot: { kernel_sha256, initrd_sha256, cmdline }`.
   - The build adds `root=UUID=<uuid>` itself, read from the disk (`virt-filesystems --uuid`).
     It never guesses `/dev/vda1`: virtio-blk and virtio-scsi name the disk differently.
   - `vm create` uses the image's kernel, initrd and cmdline **only** when the caller gave neither
     `--kernel` nor `--firmware`. Same precedence rule as `default_vcpus`.
   - Every raw disk the engine hands CH carries `image_type=raw` (finding of S0).
   - The kernel package is held in the guest (`apt-mark hold` / dnf `versionlock`): with direct
     boot, a kernel upgraded inside the VM is never booted. Its modules would replace the running
     kernel's on the next `autoremove`, and the VM would lose drivers after a reboot. Changing the
     kernel means rebuilding the image, as in NixOS.

`BOOT direct` does **not** remove grub or the ESP by itself. The image keeps booting through
firmware too, until the recipe says otherwise (`BOOT direct --purge-bootloader`, see its
addendum). Removing what makes an image bootable is the recipe's explicit choice, not a side
effect.

**Distribution.** A `BOOT direct` image whose bootloader was removed cannot boot from its qcow2
alone, and `vm push` today ships only the qcow2. So `vm push` of an image with `boot:` is
**refused**, naming why, until the OCI artifact carries the kernel and initrd as two more layers
(`application/vnd.delonix.vmimage.v1.kernel`, `….initrd`). Publishing an image that does not boot
would be the silent failure this repo names as its worst. That is phase P3.

`vm.yaml` gets the same three fields (`kernel:`, `initrd:`, `boot:`) when it gets `slim:` and
`autostart:`: one follow-up for the whole front end, so the two never disagree on semantics.

### Phases

| Phase | What | Proof |
|---|---|---|
| S0 | Spike: CH boots a distro kernel and initrd directly | **done, GO** (above) |
| P1 | `KERNEL`, `INITRD`; `kernel_version` always recorded | recipe-level tests; a real build that swaps the kernel and shrinks the initrd, read back from the disk |
| P2 | `BOOT direct`: extraction, `VmImage.boot`, `vm create` defaults, `image_type=raw`, kernel hold | a real build plus `vm create` booting it on CH and on libvirt, reaching ssh |
| P3 | `vm push`/`pull` carry the kernel and initrd (refused until then) | a push/pull round trip that boots |

## Alternatives considered

- **Keep firmware boot and only let `KERNEL` swap the package.** It still pays grub and the ESP
  in every image and keeps the firmware failure mode. It is P1 of this ADR, not the whole of it.
- **A Unified Kernel Image (UKI) booted by firmware.** Kernel, initrd and cmdline become one
  signed EFI binary, which is the right answer for Secure Boot. But it still needs the firmware
  and the ESP, and `systemd-ukify` in every guest. It stays open as a later `BOOT uki` mode.
- **Extract the kernel at `vm create` time instead of build time.** It needs libguestfs on every
  create, makes create slower, and leaves the kernel unverified (no sha256 recorded at build).
- **Build the kernel from source in the build.** `KERNEL --file` covers bringing one. Compiling
  kernels is not the image builder's job.
- **Build the root filesystem from scratch** (`mmdebstrap --variant=minbase`, `dnf --installroot`,
  or an OCI image as the base). This is the next lever after this one. It is a separate decision,
  because it is a second way to make a disk.

## Consequences

- An image can drop the bootloader and the ESP. A `BOOT direct` image no longer depends on which
  firmware the host has installed.
- The initrd shrinks to the drivers a VM has. The measured default is 17.3 MiB with `MODULES=most`;
  the reduced size will be measured in P1, not promised here.
- The kernel is part of the image. Patching it is a rebuild, enforced by the hold, so kernel CVEs
  become an image-rebuild cadence. The inventory already tells you which images carry which
  kernel (`kernel_version`, `packages.tsv`).
- The image store gains two files per direct-boot image, and `VmImage` gains one optional field
  (`#[serde(default)]`, so older records still load).
- `vm push` refused direct-boot images until P3; it now carries their kernel and initrd (see the P3 addendum).
- libvirt also supports direct kernel boot, but it has not been measured with these artefacts.
  P2 measures it before claiming it.

## Addendum — what building P1 measured (2026-11-27)

Debian trixie, `images/samba`, built with the network and booted directly in Cloud Hypervisor v53:

- `KERNEL linux-image-cloud-amd64 --purge-others` followed the metapackage to the archive's
  current `linux-image-6.12.118+deb13-cloud-amd64`, purged the base's 6.12.41, and recorded
  `6.12.118+deb13-cloud-amd64`. `KERNEL linux-image-amd64 --purge-others` swapped in the generic
  kernel: 106.4 MiB installed, against 34.1 MiB for the cloud one. That measurement is the reason
  the example recipe declares the cloud kernel.
- `INITRD --modules=virtio_pci,virtio_blk,virtio_scsi,ext4`: **18.6 MiB → 10.7 MiB** for the
  same kernel (`MODULES=most` → `MODULES=list`). Six modules remain. The rest is
  initramfs-tools' userspace; udev's `hwdb.bin` alone is 12.4 MiB uncompressed. That is the next
  lever, not the module list.
- A/B boot test, with the same kernel and image, comparing the `list` and `most` initrds, two
  boots each: there is no difference attributable to the initrd. Both varied with the host's load.
- **A distro kernel cannot drop the initrd.** Debian's cloud kernel builds in `ext4` and
  `virtio_pci`, but `virtio_blk` is a module. Booted with no initrd, it waits for its root
  forever, with or without `rootwait`. So `BOOT direct` (P2) keeps an initrd for distro kernels,
  and only `KERNEL --file=` (a kernel with virtio built in) may go without one. P2 must not
  promise otherwise.
- Two bugs in the generated shell were caught by the real build: a `; ;` and a loop exiting 1.
  Both now have tests that execute or parse every generated command.



## Addendum — what building P2 measured (2026-11-27)

- `BOOT direct` on `images/samba`: the kernel (11.2 MiB) and initrd (10.7 MiB) were extracted
  beside the qcow2 with their sha256. The command line was recorded with the root filesystem's
  UUID, read through libguestfs' `inspect-os` + `vfs-uuid`.
- `vm create` from that image, with no `--kernel`, on both backends:
  - **libvirt** (`qemu:///system`, NAT): `<kernel>`, `<initrd>` and `<cmdline>` were in the
    domain;
  - **Cloud Hypervisor** (rootless): `--kernel`, `--initramfs` and `--cmdline` were on the
    process.

  In both, ssh logged in, `/proc/cmdline` was the image's own (not grub's), `smbd` and `ssh` were
  active, the kernel packages were held, and the machine-id was the VM's own.
- **Not needed after all:** the engine already gives every Cloud Hypervisor disk an explicit
  `image_type` (the boot disk is a qcow2 overlay), so the `image_type=raw` finding of S0 needed no
  change.
- **`KERNEL --file=` is not built.** P1 measured that a distro kernel cannot boot without an
  initrd, so a kernel from outside the image needs its own decision about where its initrd comes
  from. The parser refuses it and says so.
- **A trap in the proof, not in the code:** several sessions on one machine share `target/`.
  Mid-proof another session's build replaced `target/debug/delonix`, and three `vm create`s ran
  without this code. The proof was re-run with a pinned copy of the binary.

## Addendum — P3, push and pull (2026-11-27)

- A direct-boot image is pushed as **one manifest of three layers**: the qcow2 first
  (`application/vnd.delonix.vmimage.v1.qcow2`, what a single-layer puller reads), then
  `application/vnd.delonix.vmimage.v1.kernel` and `….initrd`. The boot is recorded in the
  annotations `io.delonix.vmimage.boot.{kernel-version,kernel-sha256,initrd-sha256,cmdline}`.
  `vm push` checks the local kernel and initrd against the sha256 the build recorded before
  sending them.
- `vm pull` reads the three layers from **one** manifest. Otherwise a tag that moved between two
  fetches could pair this qcow2 with another version's kernel. An artifact that declares only
  part of a boot, or whose kernel or initrd layer is missing or does not match the sha256 its
  annotations name, is refused, and nothing it pulled stays in the store. Kernel layers that no
  boot annotation explains are discarded.
- Compatibility: an older client still pulls the qcow2, which keeps its bootloader (`BOOT direct`
  removes nothing), so the image boots through firmware there.
- Proof: a round trip through `delonix-oci`'s in-process registry, using the real push and pull
  code (`a_vm_artifact_with_kernel_and_initrd_round_trips_in_one_manifest`). It covers byte-for-byte
  kernel and initrd, a single-layer pull still getting the qcow2, and a missing layer answered
  `None`. Unit tests cover the annotation round trip and the refusals.
- **Real registry** (`registry:2` on `127.0.0.1:5055`, 2026-11-27): `vm image push` of the samba
  image wrote one manifest whose three layers are `…qcow2`, `…kernel` and `…initrd`. The kernel
  and initrd layer digests are the `boot.*-sha256` annotations. `vm image pull` into an empty
  state root brought back the qcow2, `samba_p2.vmlinuz` and `samba_p2.initrd` with those sha256,
  and `describe` showed `Boot: direct`. `vm create` from the **pulled** image on libvirt put that
  kernel in the domain, and inside the VM `/proc/cmdline` was the image's, with `smbd` and `ssh`
  active.

## Addendum — `KERNEL --file=`, a kernel with no initrd (2026-12-01)

Built and measured with Cloud Hypervisor's published microVM kernel
(`cloud-hypervisor/linux` `ch-release-v7.2.8-20261002`, `bzImage-x86_64`, `7.2.8+`, virtio and
ext4 built in, no modules) on a Debian trixie cloud image.

- **Spike first: `root=UUID=` cannot work without an initrd.** The same kernel and disk, booted
  directly in Cloud Hypervisor v53 with no initrd: `root=PARTUUID=<gpt guid>` mounted the root at
  0.21 s; `root=UUID=<fs uuid>` stopped at «Cannot open root device "UUID=…"». The kernel resolves
  a partition's GUID on its own, and a filesystem's UUID only through an initrd. So a `--file`
  image names its root `root=PARTUUID=`, read from the disk (`part-get-gpt-guid` of the
  partition `inspect-os` names). A root that is not a GPT partition (LVM, as on RHEL's images, or
  MBR) is refused at build time. The kernel's boot is never guessed.
- **What the line does.**
  - The file is confined to the build context like `COPY`, and recognised **before any disk
    work**: a bzImage (`HdrS`, a 64-bit entry point), or an x86-64 ELF `vmlinux` with the PVH
    entry note. Anything else is refused by name. The version comes from the kernel's own
    header.
  - It is never installed in the guest and needs no `--network`. It implies `BOOT direct`, and
    `BOOT firmware` or `INITRD` beside it are refused. It is final-stage only.
  - `--purge-others` purges every packaged kernel.
  - The store holds `<name>.vmlinuz` and no initrd. `ImageBoot.initrd_sha256` became optional
    (older records still load).
- **The NoCloud seed had to change for these VMs.** The first boot reached a login prompt in
  3.5 s, but cloud-init fell back to `DataSourceNone`: no SSH key, no user-data. The seed was ISO
  9660, and this kernel has `vfat` built in but no `isofs`. With no initrd and no modules, what
  is not built in does not exist. So a VM whose kernel is booted directly with no initrd now gets
  a **VFAT** seed (`seed.img`, label `cidata`, `cloud-localds --filesystem=vfat`); every other VM
  keeps the ISO seed, with the same `cloud-localds` command as before. VFAT is the filesystem a
  microVM kernel most often builds in, because it is the EFI system partition's. A `--file`
  kernel must still have VFAT, ext4 (or the root's filesystem), virtio-blk and virtio-net built
  in. The build cannot see a bzImage's config, so this stays a documented requirement, not a
  check.
- **Measured** (offline build, `KERNEL --file=bzImage --purge-others` plus
  `REMOVE --packages=initramfs-tools`):
  - Build: root filesystem 506.9 MiB, 304 packages, qcow2 196.3 MiB, no kernel package left. The
    build printed `kernel 7.2.8+ (KERNEL --file), no initrd`, and the image records
    `root=PARTUUID=… ro console=ttyS0`.
  - **Cloud Hypervisor:** `vm create` booted it with `uname -r` `7.2.8+`, no `/lib/modules`,
    cloud-init `done` from the VFAT seed, `is-system-running` `running` with no failed unit, and
    «Startup finished in 187ms (kernel) + 3.048s (userspace)».
  - **libvirt:** a domain with `<kernel>` and `<cmdline>`, no `<initrd>` and no loader, booted to
    `running` the same way.
  - **Registry** (`registry:2`): `vm image push` wrote one manifest of **two** layers (qcow2,
    kernel), with three boot annotations and no `initrd-sha256`. `vm image pull` into an empty
    root brought back the qcow2 and the kernel only. `vm create` of the pulled image on Cloud
    Hypervisor booted the same kernel to `running`.
- **Compatibility, by construction rather than measured.** A P3-era client refuses such an
  artifact, because it requires all four keys and calls three of them a partial boot. That
  refusal is fail-closed, not a wrong boot. A client before P3 pulls the qcow2 alone. With
  `--purge-others`, that disk has no kernel for grub, so it does not boot through firmware. The
  same holds for `vm create --firmware` of such an image. That is what the recipe declared (see
  *Decision*: removing what makes an image bootable is the recipe's choice).
- **Found on the way, not fixed here:** `REMOVE --packages=grub-…` fails on Debian trixie's cloud
  image. apt marks `grub-efi-amd64-signed` as essential there, and
  `apt-get purge -y` refuses it without `--allow-remove-essential`. Whether `REMOVE` should force
  that is a separate decision. (Answered by `BOOT direct --purge-bootloader`: `REMOVE` still
  forces nothing; see that addendum.)

## Addendum — the same fields in `vm.yaml` (2026-12-01)

The decision promised `vm.yaml` the same fields as one follow-up, "so the two never disagree on
semantics". They are `slim`, `autostart`, `budget`, `kernel` (`package` or `file`, and
`purge_others`), `initrd` (`modules`) and `boot` (`mode`, `cmdline`). The two cannot disagree,
because each YAML field is turned into the argument of its Vmfile instruction and read by that
instruction's parser (`cmd/vmspec_small.rs`). Every value must be one word, so a YAML value
cannot inject a second flag.

- **Test:** a `vm.yaml` and the Vmfile that says the same compile to equal `slim`, `autostart`,
  `budget`, `boot`, and `KERNEL`/`INITRD` steps.
- **Real build, offline:** a `vm.yaml` with `slim` (no docs, `pt`/`en`), `kernel.file` (Cloud
  Hypervisor's kernel) with `purge_others`, `autostart: {only: true, units: [ssh,
  systemd-timesyncd]}`, `budget: 600M` and `boot.cmdline: console=ttyS0 quiet`.
  - Result: root filesystem 410.6 MiB, against 506.9 MiB for the same image without `slim`.
    The qcow2 is 159.8 MiB, against 196.3 MiB.
  - On Cloud Hypervisor it booted `running`, with the image's command line, and only `ssh`,
    `systemd-timesyncd` and the engine's plumbing enabled.
  - Inside, `/usr/share/man` was empty and `/usr/share/locale` held only `en*` and `pt*`.
- `kernel.package` and `initrd` need the network and were not built again through `vm.yaml`.
  The parity test shows they produce the same steps as the Vmfile, which built them in P1.

## Addendum — `BOOT direct --purge-bootloader` (2026-12-01)

The decision left grub in a `BOOT direct` image until the recipe removed it, and the
`KERNEL --file=` addendum found that the recipe could not: `REMOVE --packages=grub-…` fails on
Debian trixie, where `grub-efi-amd64-signed` is Protected. `--purge-bootloader` is that removal,
stated on the line that makes it safe — only a direct boot can lose its bootloader, and
`BOOT firmware --purge-bootloader` is refused.

- **Inside the guest** (`vmfile_kernel::purge_bootloader_op`, in the final stage before the
  measurement):
  - The packages named `grub-*`, `grub2-*` and `shim-*` are purged, and only they. apt is asked
    first what it would take (`apt-get -s purge`) and rpm whether anything else needs them
    (`rpm -e --test`). Anything outside the bootloader is refused by name. That check is what
    makes `--allow-remove-essential` (and dnf's `protected_packages=`) safe here, and `REMOVE`
    keeps forcing nothing.
  - What only they needed follows (`autoremove`).
  - `/boot/grub` and `/boot/grub2` go, being written by `grub-install` and owned by no package.
  - The ESP's vfat line leaves `/etc/fstab`. A device that no longer exists in `fstab` would
    stop the boot in emergency mode.
- **On the host** (`vmfile::drop_boot_partitions`, after the boot is read from the disk): the
  ESP and the BIOS boot partition (by GPT type) are zeroed and deleted. libguestfs does not mount
  an ESP that `fstab` names by `PARTUUID=`, so the guest cannot empty it. GPT does not renumber,
  so the root keeps its partition GUID. A disk that is not GPT keeps its partitions, and the
  report says none were removed.
- **Measured** on trixie's cloud image (`20250814-2204`), offline. Both builds used the same
  recipe (`SLIM`, `INITRD`, `AUTOSTART --only ssh systemd-timesyncd`, `BOOT direct`), one with
  and one without the flag:

  | | `BOOT direct` | `+ --purge-bootloader` |
  |---|---|---|
  | root filesystem | 475.8 MiB | 415.0 MiB |
  | packages | 322 | 303 |
  | qcow2 | 208.0 MiB | 175.4 MiB |
  | partitions | 1, 14 (BIOS boot), 15 (ESP) | 1 |

  - apt's plan was exactly 11 packages, all grub or shim. Autoremove then took `mokutil`, the
    `libefi*` libraries, `dmsetup`, `libfreetype6` and `libpng16`.
  - The image booted on Cloud Hypervisor and on libvirt. cloud-init reached `done`, the system
    was `running` with no failed unit, nothing was mounted at `/boot/efi`, and there was no grub
    or shim package. growpart grew `vda1` with partitions 14 and 15 gone.
- **Consequence, as the decision put it:** such an image boots only directly. Three things
  have nothing to boot from it: `vm create --firmware`, a client before P3 pulling the qcow2
  alone, and the qcow2 copied anywhere without its kernel. A P3-era client pulls the kernel and
  initrd with it. Recording this in the image, so that `--firmware` is refused by name instead
  of reaching a firmware with no bootloader, **is built since 2026-12-15** — see the addendum
  below.
- **Not proven on a real rpm guest.** The dnf path (`rpm -e --test`, then `dnf remove` with
  `protected_packages=` cleared) is covered by the generated-shell tests only.
- `vm.yaml`: `boot: {mode: direct, purge_bootloader: true}`, written as the same flag and read
  by `parse_boot`.

## Addendum — the purge is recorded, and `--firmware` is refused by name (2026-12-15)

The `--purge-bootloader` addendum above wrote the consequence down and left it unenforced: an
image with no grub, no shim and no boot partitions still accepted `vm create --firmware`, and
what the caller got was a firmware handing control to nothing — the exact failure
`microvm-setup.md` already names («CH VM "running" but never answers»). A hang is the worst
shape a refusal can take, because nothing on screen says which of the two choices was wrong.

What was built:

- **`ImageBoot.bootloader_purged`**, written by both extraction paths from the recipe's own
  `BOOT direct --purge-bootloader` (`extract_boot` and the `KERNEL --file=` path), so the fact
  comes from the declaration rather than from a probe of the disk.
- **`io.delonix.vmimage.boot.bootloader-purged`**, so it travels with the pushed artifact and a
  `vm image pull` elsewhere knows it too. The key is OUTSIDE the all-or-none set of the other
  three boot annotations, because it QUALIFIES a direct boot rather than describing one — but an
  artifact that claims no bootloader and names no kernel is the same unbootable partial set, and
  is refused with the same message.
- **The refusal**, in `image_boot_defaults`, before every branch that returns the caller's
  choice untouched. It names the image, names `--purge-bootloader` as the cause, and names the
  kernel the image would boot if `--firmware` were dropped.

Two things deliberately NOT done:

- **No new DX code.** The refusal reuses `Error::Invalid` (DX-1000), like both of its siblings in
  the same function. A code of its own would be a dictionary entry for one call site.
- **No escape hatch.** There is no `--firmware --force`: an image whose bootloader was removed by
  its own recipe has nothing to boot through, and a flag that lets a person reach the hang anyway
  is a flag that only ever produces the hang.

Backward compatibility is the default: `#[serde(default)]` means every record written before this
field says `false`, which is what those images are — nobody purged them — and `false` is not
serialized, so no on-disk record grows a key. The test that matters is the pair: the same image
is asked twice with the flag as the only difference, because a refusal that fired on every
direct-boot image would still have passed a test of its own.

## Addendum, 2026-12-16 — `--purge-bootloader` measured on a real rpm guest, and the defect it found

The 2026-12-01 addendum measured `BOOT direct --purge-bootloader` on Debian trixie and left the dnf
half with one kind of coverage only: that the generated shell parses. This is the measurement that
was missing — and it found that **the feature could not complete on any rpm guest at all.**

### The defect: the bootloader set was not closed on rpm

Two images were built from the same recipe on Rocky 9's cloud image, one with the flag and one
without:

```
FROM rocky:9
KERNEL kernel-core --purge-others
INITRD --modules=virtio_blk,virtio_net,virtio_pci,virtio_scsi
AUTOSTART --only sshd chronyd
BOOT direct[ --purge-bootloader]
```

The plain build succeeded. The purged build **failed**, with the guard refusing by name:

```
BOOT --purge-bootloader: other packages need the bootloader: error: Failed dependencies:
	grub2-tools-minimal is needed by (installed) os-prober-1.77-12.el9_5.x86_64
```

The guard was right by its own rule — something outside the set needed the bootloader. What was
wrong was the set. Measured inside the guest, against its own rpm database:

| question | answer |
|---|---|
| `rpm -q --whatrequires os-prober` | `grub2-tools` — **the only consumer is grub** |
| `rpm -qR os-prober` | includes `grub2-tools-minimal` — it needs grub |
| `rpm -q --qf "%{SUMMARY}"` | «Probes disks on the system for installed operating systems» |
| `rpm -e --test` with `os-prober` in the set | **exits 0** — nothing else needs any of them |

`os-prober` is grub's machinery in both directions: it exists to fill grub's menu with the other
systems on the disk, and it has no purpose once grub is gone. It is now in `BOOTLOADER_PKGS`, and
the guard keeps doing exactly what it did before — anything outside the set is still refused by
name. The negative half of the new test is what says the set did not merely get wider: `grubby`
(RHEL's kernel-entry editor, which is NOT grub), `kernel-core`, `dracut`, `efibootmgr` and `mokutil`
all stay out, held there by the `(-|$)` boundary.

### The measurement, on Rocky 9

Both builds offline-equivalent, same recipe, same kernel (`5.14.0-741.34.1.el9_9.x86_64`, initrd
21.3 MiB):

| | `BOOT direct` | `+ --purge-bootloader` |
|---|---|---|
| root filesystem | 544.2 MiB | **506.8 MiB** |
| packages | 255 | **244** |
| qcow2 | 241 MiB (254 017 536 B) | **230 MiB (241 631 232 B)** |
| partitions | 1 (BIOS boot, 1.0M), 2 (ESP, 64M), 3 (root, 9.9G) | **3 only** |

Eleven packages left — the same count as on trixie, by coincidence and not by construction: there
the eleven were grub and shim with autoremove taking `mokutil`, `libefi*`, `dmsetup`, `libfreetype6`
and `libpng16`; here they are the seven `grub2-*`/`os-prober` names plus what dnf's
`clean_requirements_on_remove` took with them. The build reported
`boot partitions removed: /dev/sda1 (BIOS boot), /dev/sda2 (ESP)`, and `virt-filesystems` confirms
the disk now carries one partition.

### It boots, on both backends — and four recipes were wrong before one was right

The purged image was booted on Cloud Hypervisor and on libvirt. `vm create --wait` returned **0 on
both**: the engine's own readiness probe answered, on an image that carries no bootloader at all.
The serial log shows the whole path — `Mounted /sysroot` (no emergency mode), `Reached target
Multi-User System`, `Started OpenSSH server daemon`, and cloud-init finishing against
`DataSourceNoCloud [seed=/dev/vdb]`.

Inside the image, measured without booting it (`virt-ls`, `virt-cat`, `virt-filesystems`, and `rpm`
through `virt-customize`):

| assertion | measured |
|---|---|
| bootloader packages (`grub\|grub2\|shim\|os-prober`) | **0** of 244 |
| `/boot/grub`, `/boot/grub2` | **absent** — `/boot` holds the kernel, its initramfs and `symvers` |
| `/etc/fstab` | **one line**, the root by UUID — no vfat line for `/boot/efi` |
| partitions | **one**, `/dev/sda3` |

Two honest footnotes rather than a rounder claim:

- **`/boot/efi/EFI` survives on the root filesystem.** The guest step only does
  `rmdir /boot/efi 2>/dev/null`, which cannot remove a non-empty directory, and on Rocky it is not
  empty. It is harmless — `fstab` no longer names it and the ESP partition is gone, so nothing
  mounts it — but «the ESP's mount point goes» is true on trixie and not here.
- **The boot was NOT verified over SSH.** `vm create --wait` answered and the serial log reached
  `multi-user`, which is what the claim above rests on; an `ssh` from the host timed out on port 22
  on the rootless Cloud Hypervisor network and was refused on libvirt, both without the guest being
  implicated. That is a limitation of this measurement, not a finding about the image.

**Four recipes were wrong before one was right, and all four were the recipe, never the flag.** The
order matters for whoever repeats this:

1. `INITRD --modules=virtio_blk,virtio_net,virtio_pci,virtio_scsi` — no filesystem driver at all.
   The guest reached `Failed to mount /sysroot` and dropped into emergency mode. (`fsck` «finishing
   OK» before it proves nothing: `fsck.xfs` is a script that exits 0 without reading anything.)
2. `+ xfs`, chosen from the distro's convention. Still emergency mode: **this base is `ext4`**, which
   `virt-filesystems -a <qcow2> --long` answers in two seconds and a convention does not.
3. `AUTOSTART --only sshd chronyd` disabled `dbus.socket` in both images — `/etc/systemd/system/
   sockets.target.wants` was left empty, and `dbus.socket` is **not** vendor-enabled under
   `/usr/lib/…/sockets.target.wants`. It was not the cause of this failure, but a `--only` list that
   does not name dbus leaves NetworkManager without a bus on an rpm guest.
4. `+ ext4` — boots.

The control that kept step 1 from being written up as a defect of `--purge-bootloader` was building
the image **without** the flag and booting it the same way: it failed identically. A measurement of
a flag needs the same image without it, or the flag gets blamed for the recipe.

### And the engine now refuses the recipe that cost those two builds

Steps 1 and 2 above were accepted by the build: a clean qcow2, a reported footprint, an exit 0 — and
an image that stops at `Failed to mount /sysroot`. Both generators take an **exact** list
(`MODULES=list` for initramfs-tools, `--drivers` for dracut), so whatever is not named is not
there; nothing told the author that the one driver the boot cannot do without was missing.

`INITRD` now checks inside the guest, before building the initrd, and **refuses by name**:

```
INITRD: the root filesystem is ext4 and --modules= does not name it, and this kernel carries it
as a module rather than built in — the image would build and then boot into emergency mode with
'Failed to mount /sysroot'. Add ext4 to --modules=.
```

It is not a heuristic. It fires only when the filesystem is neither in the list **nor** built into
this kernel (`modules.builtin`), which is exactly the condition under which the mount cannot work —
so a kernel that carries the filesystem needs no mention of it, and a build that produced a working
image can never start failing. Where `findmnt` is absent the check is skipped rather than guessed:
it asserts a necessary condition, never a sufficient one, so failing open is the correct direction.

Proved as a pair, because a gate that only ever says «no» proves nothing: the same recipe without
`ext4` is refused (rc 1, the message above) and with `ext4` builds (rc 0, 255 packages, initrd
21.8 MiB), on the same base, minutes apart.
