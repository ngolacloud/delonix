# ADR-0110: A Vmfile can build its root filesystem from packages instead of editing a cloud image (`FROM scratch` + `BOOTSTRAP`)

- **Status:** Accepted (2026-12-01, by the owner), with the three open questions answered as
  recommended (see *Decided*). Spike S0 (Debian trixie) is **GO**. **P1 built** (`FROM scratch`
  + `BOOTSTRAP debian:trixie|ubuntu:24.04`) and **P3 built** (`vm.yaml` `bootstrap:`): see the
  addenda. `images/samba` is built from scratch (PR #1104). Spike S1 (Fedora 44) is **GO**,
  and **P2 is built** (`BOOTSTRAP fedora:44-1.7`), and for Rocky 9 and 10 (`BOOTSTRAP
  rocky:9|rocky:10`). Debian bookworm and Ubuntu 26.04 are built too (`BOOTSTRAP
  debian:bookworm|ubuntu:26.04`). A scratch image can carry a bootloader (`BOOT firmware`,
  decided by the owner on 2026-12-04): see the addendum. The golden recipe builds the official
  images from scratch (`--from-scratch`): see its addendum.
- **Date:** 2026-12-01
- **Deciders:** Walter Angolar (owner)
- **Relates to:**
  - ADR-0103, and its addenda. Direct boot is what makes a disk with no bootloader and no ESP
    possible. `--purge-bootloader` was the last step of editing a cloud image down.
  - The first phase of small images (PR #1056: `SLIM`, `INSTALL`, `REMOVE`, `AUTOSTART`,
    `BUDGET`).
  - The multi-stage Vmfile ("build fat, ship thin").
  - `images/samba/` (PR #1101), the recipe these numbers are compared against.

> **The decision, in one line:** a Vmfile stage may start from an empty disk: `FROM scratch`
> followed by `BOOTSTRAP debian:trixie`.
>
> - The engine installs a small, engine-owned **floor** of packages and files into that disk.
> - It does this from inside the distro's own cloud image, used as a throwaway **builder** that
>   never ships.
> - After that, every existing instruction runs on the new disk unchanged.
> - Such an image boots only directly (`BOOT direct`): there is never a bootloader to remove.

## Context

Every Vmfile image today starts from a distro cloud image, and every byte the recipe does not
want has to be taken out of it. The small-image work did that as far as it goes:

| Step | Root filesystem | qcow2 |
|---|---|---|
| samba recipe before PR #1101 | 549.9 MiB | 237.8 MiB |
| samba recipe after PR #1101 (`--purge-bootloader`, `REMOVE vim,cloud-image-utils,reportbug`) | 416.8 MiB | 183.4 MiB |

Each further megabyte is a negotiation with choices the distro's image builder made, and those
choices fight back:

- Debian marks `grub-efi-amd64-signed` Protected, so it took a dedicated flag to remove it.
- `cloud-image-utils` drags in `qemu-utils`, `genisoimage` and `file` without the recipe
  asking for them.
- A metapackage removed takes things with it, and the recipe has to know in advance what that
  will be.

The direction the owner set is "only what is needed, up to the kernel, in the spirit of NixOS,
for any distro". That is not reached by subtraction. It is reached by **declaring what goes in,
starting from nothing**, and by having the engine know, per distro, the floor a VM needs to boot
and to be reached.

Two facts make this cheap now:

- **Direct boot (ADR-0103) means the disk needs no bootloader, no ESP and no BIOS boot
  partition.** A from-scratch disk is one GPT partition holding ext4. Building a bootable
  firmware disk from scratch, with grub-install, shim and the ESP, would be most of the work,
  and it is not needed.
- **Everything downstream of the disk already exists.** Measured in the spike below, a disk
  built by hand went through `vm image build` (`FROM <that disk>`, `BOOT direct`) with no change
  to the engine:
  - the footprint was measured;
  - the kernel and initrd were extracted;
  - the qcow2 was sparsified and compressed;
  - `vm create` booted it.

## Spike S0 — measured (2026-12-01, Debian trixie, this development host)

**Builder.** The Debian 13 cloud image (`20250814-2204`, SHA512-verified) ran as a throwaway
overlay. `virt-customize --network` ran with passt `2026_07_28` first on `PATH`. The target was
an empty 2 GiB qcow2 attached as a second drive.

**Inside the builder:**
- `apt-get install mmdebstrap`, one GPT partition with ext4, and `mmdebstrap --mode=root
  --variant=apt` into it.
- `SLIM`'s rules were passed as `--dpkgopt` path-excludes: no docs except `copyright`, no man or
  info pages, locales `pt*` and `en*` only. mmdebstrap installs no Recommends by default.
- Included: `systemd-sysv`, `udev`, `systemd-resolved`, `netplan.io`, `openssh-server`, `sudo`,
  `cloud-init`, `e2fsprogs`, `cloud-guest-utils`, `linux-image-cloud-amd64`, `initramfs-tools`
  and `zstd`.
- The initrd was generated with `MODULES=list` and the four virtio/ext4 modules, the same rule
  as `INITRD`.
- Files the cloud image builder normally writes: `/etc/fstab` (root by UUID,
  `x-systemd.growfs`), an empty `/etc/machine-id`, `/etc/hostname` and `/etc/hosts`.

**Then, unchanged:** `vm image build` with `FROM <that disk>`, `RUN true` and `BOOT direct`, and
`vm create --disk-size 4` on Cloud Hypervisor.

| | cloud image + `SLIM` + `--purge-bootloader` (no `INSTALL`) | from scratch |
|---|---|---|
| root filesystem | 415.0 MiB | 291.5 MiB |
| packages | 303 | 196 |
| qcow2 | 175.4 MiB | 126.0 MiB |
| initrd | 10.3 MiB | 9.1 MiB |
| mmdebstrap time | — | 81–142 s, three runs (host load 14–18) |

**Result: GO.**
- The from-scratch image booted directly, and cloud-init reached `done`.
- The system was `running` with no failed unit, ssh accepted the injected key, and `sudo`
  worked.
- `growpart` and `resize2fs` grew the root to the 4 GiB disk.
- The VM used 189 MiB of RAM.

**What the 107 packages are.** The cloud image build carries 107 packages (133.8 MiB) that the
from-scratch one does not; the from-scratch package set is a strict subset of it. The largest
are `vim-runtime` (37.5 MiB), `qemu-utils` (12.2), `libmagic-mgc` (9.9), `groff-base`, `vim`,
`wget`, `bind9-libs`, `man-db`, `apparmor`, `nano`, `iptables`, `bash-completion`, `tcpdump`,
`screen`, `apt-listchanges`, `curl` and `less`.

**The from-scratch number is a lower bound.** It is not a finished floor, because some of what
it lacks is needed:
- `systemd-timesyncd`, the image's only time sync;
- `apparmor`;
- `libpam-systemd`, so that ssh sessions are registered with logind;
- an editor.

These are a few MiB, and the open questions below ask which of them the floor carries.

**What the spike found. These are findings, not choices:**

1. **The floor is not "the packages".** The first boot was `degraded`, and three of the four
   causes were not package bugs. They were what a cloud image builder adds around the packages:
   - `e2fsprogs` is no longer Priority `required` in trixie, so `resize2fs` was missing and
     cloud-init's `resizefs` failed.
   - `growpart` (`cloud-guest-utils`) was missing.
   - mmdebstrap writes no `/etc/hosts`, so `sudo` could not resolve the host.
   - The cloud image also ships a cloud-init setting that manages `/etc/hosts` for the hostname;
     without it `sudo` still warns. That one is still open.

   The floor is knowledge the engine must own and test per distro release, because a release can
   move it, as trixie moved `e2fsprogs`.
2. **The target disk cannot be found by name, order or shape inside the appliance.**
   - The appliance sees three disks. On the run that listed them they were the target
     (`/dev/sda`, 2 GiB), the builder (`/dev/sdb`, 3 GiB) and **the libguestfs appliance's own
     root disk** (`/dev/sdc`, 4 GiB). Nothing promises that order.
   - In the chroot `lsblk` reports no partition-table type for any of them, because there is no
     udev data. So the second run's rule, "the disk with no partition table", matched all three.
   - That rule picked the appliance's own disk, and the script bootstrapped into it. The build
     then found no operating system in the target. It was harmless only because the appliance
     disk is a throwaway; the same mistake against a real disk is the silent failure this repo
     names as its worst. The third run chose the disk by its exact size.
   - The target must be attached with a libguestfs drive **label** and addressed as
     `/dev/disk/guestfs/<label>`. `virt-customize` cannot set a label, so the bootstrap step is a
     `guestfish` call, as `drop_boot_partitions` already is.
3. **Nothing in the builder ships.** The builder's own disk was intact after every run. Only the
   target disk becomes the image.

## Decision

### The recipe

```dockerfile
FROM scratch
SIZE 2G
SLIM --docs=off --recommends=off --locales=pt,en
BOOTSTRAP debian:trixie
KERNEL linux-image-cloud-amd64
INITRD --modules=virtio_pci,virtio_blk,virtio_scsi,ext4
BOOT direct
INSTALL samba
COPY smb.conf /etc/samba/smb.conf
AUTOSTART --only smbd ssh systemd-timesyncd
BUDGET 512M
```

- `FROM scratch` gives the stage an empty disk of `SIZE`, which is required there. The stage's
  first step must be `BOOTSTRAP <distro>:<release> [--include=<pkg,…>]`. `BOOTSTRAP` anywhere
  else is refused.
- `FROM scratch` requires `BOOT direct`, or `KERNEL --file=`, which implies it. `BOOT firmware`
  is refused, naming why: a scratch disk never gets a bootloader. A kernel is required too,
  through `KERNEL <pkg>` or `KERNEL --file=`. The floor chooses none, so the kernel is a line of
  the recipe.
- `BOOTSTRAP` installs under the stage's `SLIM`, which is already a stage property: its rules
  become the bootstrapper's dpkg or dnf options. `--include` adds packages to the floor in the
  same transaction.
- After `BOOTSTRAP`, every instruction runs as today on the new disk: `KERNEL`, `INITRD`,
  `INSTALL`, `REMOVE`, `COPY`, `RUN`, `AUTOSTART`, the identity reset, the footprint, `BUDGET`
  and the boot extraction. Nothing downstream changes. That is what the spike showed.
- `BOOTSTRAP` needs `--network`, and is refused before any disk work without it, like
  `INSTALL`.

### Where it runs: the distro's cloud image as a throwaway builder

- The builder is the same image `FROM <distro>:<release>` resolves to today, so it is cached and
  SHA512-verified the same way. It runs as an overlay that is discarded.
- The target is a new qcow2, attached with the drive label `delonix-target`. The step is one
  `guestfish` session:
  - partition the target (GPT, one ext4 partition labelled `root`);
  - mount it under the builder's root;
  - run the bootstrapper, which is `mmdebstrap --mode=root` for Debian and Ubuntu and
    `dnf --installroot` for the rpm family;
  - write the floor's files;
  - run the floor check;
  - unmount.
- Packages are verified by the **builder's** archive keyring: the trust root is the cloud image
  the engine already verifies.
- No host tool is added: no mmdebstrap, debootstrap or dnf on the host. No new privilege
  boundary is added either: the work runs as root inside the libguestfs appliance, as every
  `virt-customize` step does today.

### The floor: engine-owned, per distro family, and checked

- **A constant in code per family.** It holds the package list and the files a cloud image
  builder would have written (`/etc/fstab`, `/etc/hosts`, an empty machine-id, the hostname, and
  the cloud-init settings the engine relies on). It is not a configuration file: it is what the
  engine promises a VM has, so it is tested like code.
- **A floor check ends `BOOTSTRAP`.** The binaries and files the engine depends on must be
  there, or the build fails and names what is missing. That covers `sshd`, `cloud-init`,
  `resize2fs`, `growpart`, `systemctl`, the fstab root line and `/etc/hosts`. The spike's
  degraded first boot is exactly what this check turns into a build error.
- **Proven per distro release by a real boot**, the way the spike was: cloud-init `done`, the
  system `running` with no failed unit, ssh with an injected key, the root grown. A release the
  floor has not been booted on is refused by name, not guessed.

### Phases

| Phase | What | Done when |
|---|---|---|
| S0 | Spike, Debian trixie | **Done (2026-12-01): GO**, numbers above |
| P1 | `FROM scratch` + `BOOTSTRAP debian:<release>` / `ubuntu:<release>`: the labelled target, the floor, the floor check, `BOOT direct` required | the samba recipe rebuilt from scratch, measured against PR #1101's 416.8 MiB / 183.4 MiB, booted on Cloud Hypervisor and libvirt with `smbd` answering; Ubuntu gets its own boot before it is accepted |
| S1 | Spike, rpm family (`dnf --installroot` in the Fedora/Rocky builder) | **Done (2026-12-01): GO** for Fedora 44, **GO (2026-12-03)** for Rocky 9 and **(2026-12-04)** for Rocky 10. See the addenda |
| P2 | rpm family | same bar as P1. **Built (2026-12-01)** for `fedora:44-1.7`, **(2026-12-03)** for `rocky:9` and **(2026-12-04)** for `rocky:10` |
| P3 | `vm.yaml` `bootstrap:` | parity by construction, as `cmd/vmspec_small.rs` does for the other fields |

**Pinning to an archive snapshot** is not decided here. The candidates are `snapshot.debian.org`
together with `SOURCE_DATE_EPOCH`, which would make a scratch image reproducible, and that is
the rest of the NixOS idea. It would get its own addendum once P1 exists.

## Alternatives considered

- **Keep subtracting from cloud images.**
  - The measured gap is 107 packages and 133.8 MiB that every recipe would have to remove itself,
    per distro and per release, against the image builder's choices (Protected packages,
    metapackages, `Recommends` already installed).
  - It also never reaches "only what is declared": whatever a recipe did not think to remove
    stays.
- **Bootstrap on the host** (`mmdebstrap --mode=unshare` or a rootless `dnf --installroot`).
  - It adds a host tool per distro family, and an Ubuntu host has no practical `dnf`.
  - It depends on subuid ranges and unprivileged user namespaces, which Ubuntu 24.04 restricts
    through AppArmor by default. That is a new privilege boundary, and needs its own GO/NO-GO
    spike.
  - It mixes host tool versions with the target's.
  - The builder VM avoids all of that for the price of one boot of a cached image.
- **Start from an OCI container image** (`debian:trixie` from a registry, unpacked into the
  disk).
  - The container image has no systemd, udev, kernel or cloud-init, so the builder is still
    needed to install them.
  - It carries its own excludes (`/etc/dpkg/dpkg.cfg.d/docker`), and on Ubuntu it brings the
    `unminimize` problem.
  - It saves the bootstrap's ~100-package base download, and nothing else.
  - Deferred, not rejected: a `FROM oci:` could come later on top of the same floor.
- **mkosi inside the builder.**
  - One tool covers many distros, and it already produces direct-boot artefacts and UKIs.
  - But it owns the whole pipeline: partitioning, the initrd, the bootloader, and its own
    configuration language. That overlaps with `KERNEL`, `INITRD`, `BOOT`, `SLIM` and `SIZE`,
    which the engine already owns and tests.
  - The engine needs only "packages into an empty root".
  - Reconsider if S1 shows the rpm bootstrap is costly to own.
- **Nix / NixOS.** Rejected. The goal is any distro, with the distro's own packages and security
  updates, not a second package universe.

## Consequences

**Gains:**
- **Smaller.** At the spike's floor the root filesystem is 30% smaller and the qcow2 28%
  smaller than the cloud image taken down as far as current tools go. Every package in the image
  is either the floor's or the recipe's.
- **No bootloader, ESP or BIOS boot partition, ever.** `--purge-bootloader` remains for images
  built `FROM` a cloud image.

**Costs:**
- **The floor is now the engine's job per distro release.** Cloud image builders used to do this
  work. A release can move it, as trixie moved `e2fsprogs`, so each release needs a real boot
  before it is accepted. This is the main ongoing cost of the decision.
- **A build bootstraps a base system.** That is 81–142 s of `mmdebstrap` on this host, on top of
  the builder's boot, and the builder image is downloaded once and then cached.
- **The image boots only directly.** There is no firmware path and no qcow2-only portability:
  the kernel and initrd travel beside it, as ADR-0103 P3 already arranges.
- **`cloud-init` stays in the floor** and brings Python, roughly 30 MiB. Replacing it, for
  example with systemd credentials for keys and hostname, is a separate decision.

## Decided (2026-12-01, by the owner)

The owner accepted the decision with the three recommendations below. They are recorded here as
they were asked.

1. **The floor** carries `systemd-timesyncd`, `libpam-systemd`, `apparmor` and `vim-tiny`, on top
   of the spike's set. `qemu-guest-agent` stays out until the engine uses it.
2. **The syntax** is `FROM scratch` + `BOOTSTRAP <distro>:<release>`.
3. **Ubuntu** goes into P1, behind its own boot test.

### The questions, as they were asked

1. **What is in the floor beyond the spike's set?** The recommendation is `systemd-timesyncd`
   and `libpam-systemd` (yes); `apparmor` (yes, because the engine's `AUTOSTART` already keeps
   it); an editor (`vim-tiny`, about 1.8 MiB) yes; `qemu-guest-agent` no until the engine uses
   it.
2. **Is the syntax `FROM scratch` + `BOOTSTRAP <distro>:<release>`, or
   `FROM debian:trixie --bootstrap`?** The recommendation is the first. It keeps `FROM <distro>`
   meaning "that cloud image", and makes "nothing is inherited" visible on the first line.
3. **Does Ubuntu go into P1 with Debian, or wait for its own phase?** It uses the same
   bootstrapper but a different keyring and archive layout. The recommendation is P1, behind its
   own boot test.

## Addendum — P1 built (2026-12-01)

**What was built:**
- `FROM scratch` and `BOOTSTRAP <distro>:<release> [--include=<pkg,…>]`, with the refusals of
  the decision:
  - only in the final stage;
  - `BOOTSTRAP` before every step;
  - `SIZE`, a `KERNEL` and `BOOT direct` required;
  - `--network` required, checked before any disk work;
  - only booted releases accepted: `debian:trixie` and `ubuntu:24.04`.
- The floor, with the owner's additions, and the floor check.
- `SLIM`'s dpkg rules as one shared list (`vmfile_slim::dpkg_rules`). A scratch image and a
  slimmed cloud image exclude the same paths.
- `VmImage.distro` recorded from the bootstrapped release.
- The editor grammars know the new instruction.

**One change from the decision: how the target is found.** The decision said a libguestfs drive
label inside a `guestfish` session. What was built is different:
- The host formats the target first, with an ext4 UUID generated for this build.
- The builder finds it with `blkid -t UUID=…` inside one `virt-customize` call.
- It refuses the target unless it is found exactly once and is empty.

It closes the same hole as the label: a fresh random UUID can only be this disk, and never the
builder or the appliance's own disk. It also keeps `virt-customize`, which already sets up the
builder's network and resolver. A `guestfish` session would have had to redo that by hand.

**Measured on this host, both builds with `--network`:**

| | cloud image, PR #1101 | `FROM scratch`, P1 |
|---|---|---|
| samba: root filesystem | 416.8 MiB | 381.2 MiB |
| samba: packages | 301 | 227 |
| samba: qcow2 | 183.4 MiB | 162.6 MiB |
| samba: initrd | 9.4 MiB | 9.5 MiB |

- **samba from scratch** (`images/samba`'s recipe with `FROM scratch`, `SIZE 4G` and
  `BOOTSTRAP debian:trixie`, and without `--purge-others`, `--purge-bootloader` or the
  `REMOVE --packages`, which have nothing left to remove): `BOOTSTRAP` took 3m25s, the
  recipe's 22 steps 1m07s.
  - Booted on Cloud Hypervisor and on libvirt: cloud-init `done`, `running` with no failed
    unit, `smbd` active and accepting on 445, `nmbd` masked, `testparm` showing `[dados]`.
  - The root was grown to the 4 GiB disk, `systemd-timesyncd` and `apparmor` were active, each
    VM had its own machine-id, and `sudo` gave no warning: `manage_etc_hosts` closed the
    spike's last open item.
- **The gain is smaller than the spike's.**
  - The floor now carries what the owner added: `apparmor`, `systemd-timesyncd`,
    `libpam-systemd` and `vim-tiny`.
  - Samba brings `libicu76` (36.5 MiB) either way.
  - The spike's −30% compared a bare floor with a bare cloud image. This is the same recipe
    against the same recipe, and that is the number to quote.
- **ubuntu:24.04 from scratch** (`KERNEL linux-image-virtual`, `INITRD` with the four modules,
  `BOOT direct`): root filesystem 292.1 MiB, 200 packages, qcow2 133.1 MiB, initrd 8.7 MiB.
  `BOOTSTRAP` took 5m03s.
  - Booted on Cloud Hypervisor and on libvirt: `Ubuntu 24.04.5 LTS`, kernel
    `6.8.0-151-generic`, cloud-init `done`, `running` with no failed unit, `sudo` silent.
  - The root was grown to 5 GiB, `systemd-timesyncd` and `apparmor` were active, and each VM
    had its own machine-id.
  - Userspace took 21–24 s against Debian's 12 s. That is observed, not explained.
- **The host trap, seen on the way.** `/tmp` was cleaned under the builds. That removed
  `XDG_RUNTIME_DIR`, then the `passt` that had to come first on `PATH`. The builder then had no
  network and waited ~300 s for it.
  - The build diagnosis covers `BOOTSTRAP` as it covers `INSTALL`. It keys on apt's own
    resolver failure (`vmimage.rs`, the `no_dns` arm), not on the instruction.
  - Proven with a deliberate run: `--network` with the packaged passt. After 5m16s the build
    failed with "BOOTSTRAP: cannot install mmdebstrap in the builder", followed by "the guest
    had no working network during the build", the `XDG_RUNTIME_DIR` fix and the current-passt
    fix.
  - A `BOOTSTRAP`-specific message was written, then dropped. It only repeated that diagnosis,
    with less in it.

**Not built in P1:**
- `vm.yaml` `bootstrap:` (P3): built, see the next addendum.
- The rpm family (S1/P2).
- Pinning to an archive snapshot.
- A cache of the bootstrapped base. Every build bootstraps again.

## Addendum — P3 built (2026-12-01)

**`vm.yaml` `bootstrap:`**, the Vmfile's `FROM scratch` + `BOOTSTRAP`.
- `distro` + `release` still name the release; `bootstrap:` changes how the image is made.
- It takes `true`, or `{include: [pkg, …]}`. `false` is the same as no field. Any other shape is
  refused, naming the two it takes.

**Parity by construction**, as `cmd/vmspec_small.rs` does for the ADR-0103 fields:
- The field is written as `BOOTSTRAP <distro>:<release> --include=…`, every value one word, and
  read by `vmfile_bootstrap::parse_bootstrap`.
- The compiled stage is checked by the Vmfile's own `vmfile::check_scratch`. A missing `size`,
  `kernel` or `boot: {mode: direct}`, or a release whose boot is not proven, is refused in the
  Vmfile's words.
- Two refusals belong to `vm.yaml` alone:
  - beside `from:` ("use one");
  - without `network: true` or `--network`.
- `build:`, `appliance:` and `profile: rootless|k8s` refuse the field by name.
- Tests: a `vm.yaml` and the Vmfile that says the same compile to the same base (`scratch`),
  the same `Bootstrap`, `SLIM`, `SIZE` and a direct boot. Each refusal is tested.

**Measured on this host.** A `vm.yaml` with only the fields below, no Vmfile anywhere:
- the fields: `distro: debian`, `release: trixie`, `bootstrap: {include: [samba]}`, `slim`,
  `kernel`, `initrd`, `boot: {mode: direct}`, `remove.services`, `autostart` and `budget`;
- the result: root filesystem 381.0 MiB, 227 packages, qcow2 163.1 MiB, initrd 9.5 MiB, and
  `VmImage.distro` `debian/trixie`.

That matches `images/samba` built from its Vmfile (381.2 MiB, 227 packages). The difference is
the recipe's `smb.conf`, group and fstab line, which this `vm.yaml` does not carry.

**Booted** on Cloud Hypervisor and on libvirt:
- cloud-init `done`, `running` with no failed unit, `sudo` silent;
- `smbd` active and accepting on 445, `nmbd` masked;
- the root grown to the 3 GiB disk;
- `systemd-timesyncd` and `apparmor` active;
- each VM with its own machine-id.

The times on this run say nothing about the code: the host's load average was 37, from other
work. `BOOTSTRAP` took 9m21s against 2m55s–3m25s before, and boot took 29–37 s.

**Still not built:**
- The rpm family (S1/P2): built, see the next addendum.
- Pinning to an archive snapshot.
- A cache of the bootstrapped base.

## Addendum — S1 GO, P2 built: Fedora 44 (2026-12-01)

**How it works.** `BOOTSTRAP fedora:44-1.7` uses the same path as P1: an empty disk found by a
per-build UUID, the release's cloud image as a throwaway builder, a floor, a floor check, and
`BOOT direct`. It differs in three places:
- **Bootstrapper:** `dnf --installroot --use-host-config --releasever=44`. The builder *is* the
  release, so its repositories and keys install the target. No source list is kept per release.
- **`SLIM`:** it becomes dnf's `tsflags=nodocs` and `install_weak_deps=False`, plus rpm's
  `%_install_langs`. rpm reads the macro from the builder, so it is written there, and copied
  into the image for later `INSTALL`s.
- **Services:** Fedora's presets leave `NetworkManager`, `systemd-resolved`,
  `systemd-timesyncd` and `sshd` off. The step enables them and points `/etc/resolv.conf` at
  resolved's stub. mmdebstrap's postinst scripts do that on Debian.
- The build's existing last step, the SELinux relabel with `setfiles`, labels the new root.
  Nothing new was needed for SELinux.

**What the spike found.** Four builds, three of them failing at boot. Each failure is now a line
of the floor, and two are lines of the floor check:
1. **No D-Bus.** On Fedora, systemd only recommends the system bus, so `SLIM
   --recommends=off` dropped it. `hostnamectl`, logind and every `systemctl` query failed or
   hung. `dbus-broker` and `dbus-common` joined the floor, and `dbus-broker` the check.
2. **systemd-networkd left the libvirt VM without an address.** cloud-init's networkd renderer
   writes `Name=<config id>` beside the MAC. delonix's libvirt seed names the interface `nic0`
   and matches it by MAC, so the rendered file matched no interface. Cloud Hypervisor's seed
   carries no network config, so the fallback used the real name and worked.
3. **netplan left both VMs without an address.** cloud-init wrote the YAML after netplan's
   systemd generator had run, and it does not run `netplan generate` itself ("postcmds
   disabled"). networkd started with nothing to do.
4. **NetworkManager** matches by MAC, and it is the renderer cloud-init is tested with on
   Fedora. It cost 6 MiB here (`NetworkManager-libnm` was mostly in already), and it joined the
   check.

Other findings:
- `systemd-timesyncd` has no package of its own on Fedora 44: it is inside `systemd-udev`.
- The golden recipe's default `--fedora-release 44-1.1` does not exist upstream (HTTP 404); the
  release is `44-1.7`. That is a separate, older bug. It was fixed afterwards on its own branch,
  together with the Ubuntu 26.04 and Rocky 9 pins, which had broken the same way.

**Measured** (floor + `KERNEL kernel-core` + `INITRD` with the four modules + `BOOT direct`):

| | Fedora 44 cloud image | `BOOTSTRAP fedora:44-1.7` |
|---|---|---|
| root filesystem | 971.3 MiB | 416.7 MiB |
| packages | 427 | 213 |
| qcow2 | — | 218.1 MiB |
| initrd | 47.0 MiB (the image's own) | 21.9 MiB (dracut, four modules) |

- Docs and man pages: 0 files. Locale directories: 15.
- The largest packages are `kernel-core` (102.4 MiB), `kernel-modules-core` (52.6 MiB) and
  `python3-libs` (44.2 MiB, for cloud-init). The kernel is most of what is left.

**Booted** on libvirt and on Cloud Hypervisor:
- `Fedora Linux 44`, kernel `7.3.6-200.fc44`;
- cloud-init `done`, `running` with no failed unit, `sudo` silent;
- SELinux **Enforcing** with 0 AVC denials;
- D-Bus, NetworkManager, resolved, timesyncd and sshd active, and DNS resolving;
- an address by DHCP on libvirt, and the root grown to the 3 GiB disk;
- each VM with its own machine-id.

The boot and build times say nothing about the code. The host's load average was 47–59, and
the slow units were the disk device appearing and cloud-init's Python, both starved of CPU.

**Not built:**
- Rocky Linux: built afterwards, see the next addendum.
- Other Fedora releases, each of which needs its own boot first.
- Pinning to an archive snapshot.
- A cache of the bootstrapped base.

## Addendum — Rocky 9 built (2026-12-03)

**How it works.** `BOOTSTRAP rocky:9` takes the P2 path. Each rpm release now carries its own
floor (`RpmFloor`): the packages, the floor check, the services the step enables, how dnf is
told to use the builder's repositories, and who writes `/etc/resolv.conf`. Rocky 9 differs from
Fedora in four places:
- **Bootstrapper:** `dnf --installroot --releasever=9`, with no flag. dnf 4 has no
  `--use-host-config`. It does not need one: for an install root with no configuration of its
  own, dnf 4 already takes the host's configuration, repositories, variables (`$rltype`) and
  GPG keys. The builder is the Rocky cloud image (the 9.6 pin), and `--releasever=9` installs
  the current point release (9.9 on the day).
- **Time:** EL9 has no `systemd-timesyncd`, so the floor has `chrony`, enabled with
  `NetworkManager` and `sshd`.
- **DNS:** no `systemd-resolved`. NetworkManager writes `/etc/resolv.conf`, as on Rocky's
  cloud image.
- **`hostname`:** see the finding below.

**What the spike found.** Two builds:
1. **The first boot had no `hostname` command.** EL9's cloud-init sets the name with `hostname`,
   not `hostnamectl` as on Fedora, and `hostname` is a package of its own. cloud-init's network
   stage failed in `update_hostname`, and the system came up `degraded`. `hostname` joined the
   floor and the EL9 floor check.
2. The second build booted clean on both backends.

**Measured** (floor + `KERNEL kernel-core` + `INITRD` with the four modules + `BOOT direct`):

| | Rocky 9 cloud image (9.6) | `BOOTSTRAP rocky:9` (9.9) |
|---|---|---|
| root filesystem | 937.7 MiB | 432.3 MiB |
| packages | 436 | 229 |
| qcow2 | 588.4 MiB | 197.3 MiB |
| initrd | 68.7 MiB (the image's own) | 21.7 MiB (dracut, four modules) |

- The cloud image was measured by the same build path (`FROM rocky:9` + `RUN true`), so its
  footprint is the image as delonix publishes it.
- Docs and man pages: 0 files. Locale directories: 15.
- The largest packages are `kernel-core` (68.8 MiB), `python3-libs` (31.5 MiB),
  `kernel-modules-core` (29.1 MiB) and `python3-babel` (26.9 MiB). The Python packages are
  there for cloud-init.

**Booted** on libvirt and on Cloud Hypervisor:
- `Rocky Linux 9.9 (Blue Onyx)`, kernel `5.14.0-741.29.1.el9_9`;
- cloud-init `done`, `running` with no failed unit, `sudo` silent, the hostname set;
- SELinux **Enforcing** with 0 AVC denials;
- D-Bus, NetworkManager, chronyd (synchronised) and sshd active, and DNS resolving;
- an address on both backends (by DHCP on libvirt), and the root grown to the 3 GiB disk;
- each VM with its own machine-id;
- `dnf install` works inside the image with Rocky's own repositories, which is what a later
  `INSTALL` needs.

**Not built:**
- Rocky 8, which needs its own boot first. Rocky 10: built afterwards, see the next addendum.
- Other Fedora releases.
- Pinning to an archive snapshot.
- A cache of the bootstrapped base.

## Addendum — Rocky 10 built (2026-12-04)

**How it works.** `BOOTSTRAP rocky:10` uses Rocky 9's floor unchanged. The floor is now called
the EL floor (`EL_FLOOR`), one floor for both releases. The only difference in the step is
`--releasever=10`. The builder is the Rocky 10.3 cloud image. Its pin (`10.3-20261112.0`) is
new: until now `FROM rocky:10` floated on `.latest.`. Like Rocky 9's, it is looked for in the
vault first and then in `pub/`.

**What the spike found.** One build, and it booted clean the first time on both backends:
- Rocky 10's cloud-init (24.4) also runs the `hostname` command, as well as `hostnamectl`, so
  `hostname` stays in the floor;
- dnf is still dnf 4 (4.20), so no flag is needed;
- Rocky 10 needs an x86-64-v3 CPU. The builder's appliance and both backends pass the host CPU
  through (libvirt's default is `host-passthrough`), so nothing was needed.

**Measured** (floor + `KERNEL kernel-core` + `INITRD` with the four modules + `BOOT direct`), on
the same point release:

| | Rocky 10.3 cloud image | `BOOTSTRAP rocky:10` |
|---|---|---|
| root filesystem | 803.2 MiB | 410.5 MiB |
| packages | 443 | 211 |
| qcow2 | 522.1 MiB | 193.0 MiB |
| initrd | 70.0 MiB (the image's own) | 24.7 MiB (dracut, four modules) |

- Docs and man pages: 0 files. Locale directories: 15.
- The largest packages are `kernel-core` (70.7 MiB), `python3-libs` (41.8 MiB, for cloud-init)
  and `kernel-modules-core` (28.0 MiB).

**Booted** on libvirt and on Cloud Hypervisor:
- `Rocky Linux 10.3 (Red Quartz)`, kernel `6.12.0-264.22.1.el10_3`;
- cloud-init `done`, `running` with no failed unit, `sudo` silent, the hostname set;
- SELinux **Enforcing** with 0 AVC denials;
- D-Bus, NetworkManager, chronyd (synchronised) and sshd active, and DNS resolving;
- an address on both backends (by DHCP on libvirt), and the root grown to the 3 GiB disk;
- each VM with its own machine-id;
- `dnf install` works inside the image.

**Not built:**
- Rocky 8, which needs its own boot first.
- Other Fedora releases.
- Pinning to an archive snapshot.
- A cache of the bootstrapped base.

## Addendum — Debian bookworm and Ubuntu 26.04 built (2026-12-04)

The owner decided on 2026-12-04 that every official image moves to `FROM scratch`. Today the
official bases include `debian-bookworm` and `ubuntu-26.04`, so both need a floor first.

**How it works.** Both use the apt path unchanged: `debian:bookworm` with bookworm's archive,
updates and security, and `ubuntu:26.04` with `resolute`'s. Each first boot failed. The two
fixes are in the apt floor itself, so they apply to all four apt releases:
1. **`systemd-networkd` is enabled.**
   - Up to Ubuntu 24.04 and Debian trixie, netplan's systemd generator enabled networkd at boot.
   - Ubuntu 26.04 replaces the generator with `netplan-configure.service`, which does not.
   - cloud-init still ran `netplan generate`, but nothing started networkd, so the NIC stayed
     down on both backends.
   - The step now runs `systemctl --root enable systemd-networkd.service`, as Ubuntu's cloud
     image has it.
2. **The locale is `C.UTF-8`.**
   - The step writes `LANG=C.UTF-8` to `/etc/default/locale` and `locale: C.UTF-8` to
     cloud-init's configuration. C.UTF-8 is built into glibc, so nothing has to be generated.
   - Without them, cloud-init's `locale` module failed and left the system `degraded`:
     - on bookworm, cloud-init 22.4 defaults to `en_US.UTF-8`, which is not generated;
     - on Ubuntu 26.04, it tried to install `locales` to set C.UTF-8.

Because both fixes change the floor of every apt release, all four were rebuilt and booted again:
trixie, Ubuntu 24.04, bookworm and Ubuntu 26.04. Each booted on libvirt and Cloud Hypervisor
with:
- cloud-init `done`, `running` with no failed unit, `sudo` silent;
- networkd, resolved, timesyncd, sshd and AppArmor active, and DNS resolving;
- an address on both backends, the root grown to the 3 GiB disk, its own machine-id, and
  `LANG=C.UTF-8`.

`systemd-timesyncd` was active everywhere. Only one of the eight boots had already synchronised
20 s after cloud-init finished, so the first sync time is not a property this spike measured.

**Measured** (floor + `KERNEL` + `INITRD` with the four modules + `BOOT direct`). The cloud
images were measured by the same build path (`FROM <distro>:<release>` + `RUN true`):

| | root filesystem | packages | qcow2 |
|---|---|---|---|
| Debian 12 cloud image | 677.5 MiB | 324 | 264.2 MiB |
| `BOOTSTRAP debian:bookworm` (`linux-image-cloud-amd64`) | 422.2 MiB | 217 | 144.9 MiB |
| Ubuntu 26.04 cloud image | 1.86 GiB | 679 | 796.0 MiB |
| `BOOTSTRAP ubuntu:26.04` (`linux-image-virtual`) | 469.4 MiB | 205 | 270.7 MiB |
| `BOOTSTRAP debian:trixie`, rebuilt | 299.0 MiB | 201 | 131.8 MiB |
| `BOOTSTRAP ubuntu:24.04`, rebuilt | 292.2 MiB | 200 | 133.6 MiB |

- **Ubuntu 26.04's kernel is most of its floor.**
  - `linux-image-virtual` now pulls the generic kernel, whose `linux-modules` package is
    160.0 MiB, against 37.9 MiB on 24.04.
  - Its initrd from `INITRD` is 11.9 MiB, against the cloud image's 66.2 MiB.
- **Bookworm carries Perl** (`libperl5.36` and `perl-modules-5.36`, about 46 MiB), which
  trixie's floor does not. That is bookworm's dependencies, not a floor line.

**Not built:**
- Rocky 8, which needs its own boot first.
- Other Fedora releases.
- Pinning to an archive snapshot.
- A cache of the bootstrapped base (ADR-0113 proposes it).
- A bootloader in a scratch image: built afterwards, see the next addendum.

## Addendum — a bootloader in a scratch image: `BOOT firmware` (2026-12-04)

**Why.** The owner decided on 2026-12-04 that every official image moves to `FROM scratch`, on
the same tags. The official images (`delonix-vm-base:*`, `delonix-vm-k8s`) boot through
firmware today:
- the Proxmox provider imports the qcow2 and boots it so, as measured with
  `delonix-vm-base:debian-bookworm`;
- OpenStack's import does the same;
- third-party `FROM <distro>` recipes expect a disk with a bootloader.

The owner was asked whether to give scratch images a bootloader, teach those providers direct
boot, or accept that they break. The owner chose a bootloader. This revisits one line of the
Decision above, "a disk built from scratch never gets a bootloader": `BOOT direct` still means
exactly that, and `BOOT firmware` is the new choice beside it.

**How it works.**
- `FROM scratch` accepts `BOOT firmware` as well as `BOOT direct`. A scratch stage with no
  `BOOT` is refused, naming both.
- With `BOOT firmware`, `bootstrap_disk` lays out GPT with a 1 MiB BIOS boot partition, a 64 MiB
  ESP (`PARTLABEL=esp`) and the root, still found by its per-build UUID.
- The final stage ends with one more step, after every other one:
  1. it mounts the ESP and writes it to `fstab` by `PARTLABEL` with `nofail`;
  2. it writes `/etc/default/grub` (serial and VGA consoles, no os-prober, no BLS on rpm);
  3. it installs grub for both targets: BIOS on the disk, and UEFI `--removable`;
  4. it generates `grub.cfg`, and drops the package lists it fetched.
- The image is recorded with no direct boot, as the official images are today.

**What the spike found.** It found three bugs in the new code, all fixed before the boots below:
1. guestfish read the root partition's end sector (`-34`, counted from the disk's end) as an
   option. `--` now ends its options.
2. The stage's package-cache cleanup runs before this step, so apt had no lists:
   `Unable to locate package grub-pc-bin`. The step now runs `apt-get update` first.
3. The lists and dnf metadata the step fetched stayed in the image. The first trixie build was
   529.5 MiB, against 339.8 MiB once the step cleans them.

**Booted** with no kernel given, so through each image's own bootloader. Each was booted by BIOS
on libvirt (SeaBIOS) and by UEFI on Cloud Hypervisor (`CLOUDHV.fd`): eight boots, all clean.
- cloud-init `done`, `running` with no failed unit, `sudo` silent, DNS resolving;
- an address, the root grown to the 3 GiB disk, the ESP mounted on `/boot/efi`, and a fresh
  machine-id;
- on Rocky and Fedora, SELinux **Enforcing** with 0 AVC denials.

**Measured**, against the same floor with `BOOT direct` (floor + `KERNEL` + `INITRD` with the four
modules):

| | root filesystem | packages | qcow2 | `/boot` |
|---|---|---|---|---|
| Debian trixie | 339.8 MiB (+40.8) | 215 (+14) | 151.8 MiB (+20.0) | 31 MiB |
| Ubuntu 24.04 | 328.5 MiB (+36.3) | 214 (+14) | 150.4 MiB (+16.8) | 41 MiB |
| Rocky 9 | 485.4 MiB (+53.1) | 240 (+11) | 224.9 MiB (+27.6) | 49 MiB |
| Fedora 44 | 485.1 MiB (+68.4) | 227 (+14) | 251.2 MiB (+33.1) | 53 MiB |

- The cost is grub's packages (`grub-common` alone is 12–17 MiB on apt; on rpm, `grub2-tools`,
  `grub2-common` and both module sets, with `file-libs`), plus the kernel and initrd that stay
  in `/boot` for grub to load.
- That is 36–68 MiB on top of a floor that is already 2–4× smaller than the cloud image.

**Not built:**
- The official images on this path (the golden recipe, `images/`), and their republication.
- Rocky 8, other Fedora releases, archive snapshots, and the bootstrapped-base cache (ADR-0113).

## Addendum — the golden recipe from scratch: `--from-scratch` (2026-12-04)

**Why.** The owner's decision of 2026-12-04 covers the official images. Those are not Vmfiles:
`delonix-vm-base:*` and `delonix-vm-k8s` come out of the built-in golden recipe (`vm image build`
with no file, `cmd_build`), which starts from the distro's cloud image.

**How it works.** `vm image build --from-scratch` builds its starting disk with the Vmfile builder
and then runs the golden recipe on it unchanged. `scratch_floor_vmfile` writes the floor's recipe:
- `FROM scratch`, `SIZE` the golden's disk (10 GiB);
- `SLIM --docs=off --recommends=off --locales=pt,en`;
- `BOOTSTRAP <distro>:<release>`;
- `KERNEL` the distro's VM kernel (`linux-image-virtual`, `linux-image-cloud-amd64`, `kernel-core`);
- `INITRD --modules=` virtio plus `sd_mod`, `ahci` and `nvme`. Proxmox's default `scsi0` is
  virtio-scsi, which needs `sd_mod`; the other two cover SATA and NVMe;
- `BOOT firmware`.

Two steps of the cloud-image path have nothing to fix on that disk, so they do not run:
- the `virt-resize` grow, because the floor already has the golden's size;
- the grub reinstall after it, because the partitions are already in order.

The floor needs network even under `--offline`; `--offline` keeps only the recipe off it. The
manifest names the floor (`DELONIX_BASE_IMAGE=scratch (BOOTSTRAP debian:trixie)`) instead of a
vendor checksum. `vm-image.yml` passes the flag unless its `from_scratch` input is unticked.

**What the spike found.**
1. **The k8s debloat** purged a fixed list of names taken from the Ubuntu cloud image. On a floor
   none of them is installed, and with `--offline` the guest has no package lists, so apt answered
   `Unable to locate package` and failed the build. The same list would have failed a Debian k8s
   golden too, which has no `landscape-common`. The purge now names only what `dpkg-query` reports
   installed.
2. **`delonix` did not start on Rocky 9.** It printed `version GLIBC_2.39 not found`. Rust's std
   links `pidfd_spawnp` and `pidfd_getpid` at the build host's glibc. `vm-image.yml` built the
   binaries on the ubuntu-24.04 runner (glibc 2.39), so the Rocky 9 (2.34) and Debian bookworm
   (2.36) bases would have carried an engine that does not run.
   - This was not caused by scratch. The fix is in the workflow: a job on ubuntu-22.04 builds the
     binaries, as `release.yml` does, and refuses any binary that needs more than `GLIBC_2.34`.
   - The release binary built that way (`GLIBC_2.34` at most) ran on the Rocky 9 golden: `delonix
     info` answered, rootless.

3. **The k8s recipe leaned on the cloud image.** Diffing the inventory of a k8s golden built from
   the cloud image against one built from scratch showed what the node calls on the host without
   the recipe ever naming it:
   - `iptables`: `delonix-node-preflight` calls it, and so do the reference CNI plugins
     (`portmap`, `bridge`);
   - `nftables`: the engine runs `nft`;
   - `open-iscsi`, `multipath-tools`, `xfsprogs`: a tenant's storage CSI needs them, the same
     reason the debloat keeps them;
   - `curl` and `gpg`: the online path's repository step runs them.

   They are now named (`K8S_NODE_PACKAGES`). They are roots of the verified archive download under
   `--offline`, and an install before the repository step online.

**Booted.** Each golden was booted four ways:
- `scripts/vm_boot_probe.sh`, the workflow's pre-push probe: SeaBIOS on virtio-scsi, then OVMF;
- a full boot by BIOS on libvirt and by UEFI on Cloud Hypervisor.

All were clean:
- cloud-init `done`, `running` with no failed unit, `sudo` silent, DNS resolving;
- the root grown to the 10 GiB disk, and the ESP on `/boot/efi`;
- the engine answering `delonix --version`;
- `br_netfilter` loaded with `bridge-nf-call-iptables=1`, and `ip_unprivileged_port_start=80`;
- `overlay`, `vxlan`, `ipip`, `ip_set`, `nf_conntrack`, `tun` and `veth` all present. On Rocky and
  Fedora they come from `kernel-core` alone;
- on Rocky and Fedora, SELinux Enforcing with 0 AVC denials;
- `qemu-guest-agent` active on libvirt. On Cloud Hypervisor it is inactive, because that backend
  gives the guest no agent channel.

**Measured.** The binary is the same for every row, and the recipe is `--no-k8s`. "Used" is the
root filesystem's use (`virt-df`); the qcow2 is zstd-compressed.

| | packages | used | qcow2 |
|---|---|---|---|
| Debian trixie, cloud image | 331 | 624.6 MiB | 274 MiB |
| Debian trixie, `--from-scratch` | 229 | 387.4 MiB | 172 MiB |
| Ubuntu 24.04, cloud image | 671 | 1592.7 MiB | 580 MiB |
| Ubuntu 24.04, `--from-scratch` | 228 | 375.8 MiB | 171 MiB |
| Rocky 9, `--from-scratch` | 255 | 535.9 MiB | 243 MiB |
| Fedora 44, `--from-scratch` | 243 | 534.8 MiB | 270 MiB |
| k8s 1.37 on Ubuntu 24.04 (`--offline`), cloud image | 538 | 1363.7 MiB | 624 MiB |
| k8s 1.37 on Ubuntu 24.04 (`--offline`), `--from-scratch` | 250 | 818.0 MiB | 425 MiB |

The k8s golden from scratch was booted the same four ways, clean. `kubeadm init --cri-socket
unix:///run/delonix-cri.sock` then initialized a control plane in 8 s, from the pre-seeded images
with no pull, and etcd, the API server, the controller manager and the scheduler ran on
`delonix://0.2.1`. The node stays `NotReady` until a CNI is applied, as on any kubeadm node. Built
online (`--from-scratch` without `--offline`), it also booted clean, with 252 packages.

**Not built:**
- the recipes in `images/` (the distro demos and the appliance builders);
- the publication, which is the owner's `workflow_dispatch`.
