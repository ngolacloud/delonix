# Samba — a minimal file server image

This folder builds a Samba file server as a qcow2 with `delonix vm image build`. It is the
example recipe for the directives that keep an image small. The disk starts empty (`FROM scratch`
+ `BOOTSTRAP`, see
[Building from scratch](../../docs/dev/delonixfile-and-vmfile.md#building-from-scratch-from-scratch--bootstrap)).
`SLIM`, `INSTALL`, `REMOVE`, `AUTOSTART --only` and `BUDGET` then decide the rest (see
[Declaring a small image](../../docs/dev/delonixfile-and-vmfile.md#declaring-a-small-image)).

```
images/samba/
├── Vmfile      the recipe, in the Dockerfile-shaped format
├── smb.conf    standalone server: SMB3 only, encryption required, no NetBIOS, no printers
└── README.md   this file
```

Family: Debian (`apt`). Built from scratch with `BOOTSTRAP debian:trixie`. The `debian:trixie`
cloud image is only the throwaway builder; nothing of it ships.

## 1. What you need

| Requirement | Why | Check |
|---|---|---|
| `delonix` | the builder | `delonix version` |
| `virt-customize`, `qemu-img` | edit and convert the disk offline | `command -v virt-customize qemu-img` |
| network inside the builder and the guest | `BOOTSTRAP` and `INSTALL samba` reach the Debian archive | see *Troubleshooting* |
| ~3 GiB free in `$TMPDIR` and in the image store | the builder's image, its overlay, and the new disk | `df -h /tmp ~` |

## 2. Build it

From the repository root:

```bash
delonix vm image build --network -f images/samba/Vmfile -t samba:trixie images/samba
```

The last argument is the **build context**: `COPY smb.conf` reads from it. `--network` is
required because of `BOOTSTRAP` and `INSTALL`. Without it the build is refused before any disk
work.

The build prints what it measured and what `AUTOSTART --only` turned off:

```text
footprint: root filesystem … MiB, … packages — largest: …
AUTOSTART --only disabled …: apt-daily.timer, man-db.timer, …
```

Over `BUDGET 1G` the build fails and names the 15 largest packages: that list is where to look
for the next `REMOVE`.

## 3. Run it

The shares live on a **data disk** whose filesystem is labelled `sambadata`, mounted at
`/srv/samba` (`nofail`: without one the VM still boots and the share is empty). Users and
passwords are **not** in the image; give them per instance through user-data:

```yaml
#cloud-config
runcmd:
  - useradd -M -s /usr/sbin/nologin -G smbusers ana
  - printf '%s\n%s\n' "$SMB_PASSWORD" "$SMB_PASSWORD" | smbpasswd -s -a ana
```

Clients connect to `\\<vm-ip>\dados` (SMB3, encrypted). There is no network browsing:
NetBIOS (`nmbd`) is masked.

## 4. What the recipe decides

| Line | Effect |
|---|---|
| `FROM scratch` + `SIZE 4G` | an empty 4 GiB disk with one ext4 partition, not a cloud image |
| `SLIM --docs=off --recommends=off --locales=pt,en` | dpkg never unpacks docs, man pages or other languages' catalogs, and apt installs no Recommends, from the floor on |
| `BOOTSTRAP debian:trixie` | the engine's floor (systemd, udev, ssh, sudo, cloud-init, netplan, resolved, timesyncd, growpart, initramfs-tools, apparmor, vim-tiny) installed by `mmdebstrap` under those rules, inside the `debian:trixie` cloud image used as a throwaway builder |
| `KERNEL linux-image-cloud-amd64` | Debian's virtio-only cloud kernel, the newest in the archive (the floor has none) |
| `INITRD --modules=virtio_pci,virtio_blk,virtio_scsi,ext4` | an initrd with just the drivers to reach the root disk |
| `BOOT direct` | the kernel and initrd travel beside the qcow2 and `vm create` boots them with no firmware; `vm push`/`vm pull` carry them as two more layers of the artifact. The disk never had grub, shim, an ESP or a BIOS boot partition, so the image boots **only** directly |
| `INSTALL samba` | through the `SLIM` rules |
| `REMOVE --services=nmbd,samba-ad-dc` | NetBIOS and the AD DC masked: this server is neither |
| `AUTOSTART --only smbd ssh systemd-timesyncd fstrim.timer` | everything else that was enabled is disabled; network, cloud-init, D-Bus, consoles and AppArmor are kept by the engine |
| `BUDGET 1G` | the root filesystem may not grow past 1 GiB |

## 5. What has and has not been run

On the development host (2026-11-27), against the real `debian:trixie` cloud image
(`debian-13-genericcloud-amd64-20250814-2204`), with an isolated `DELONIX_ROOT`:

- **this recipe, end to end** (`--network`, passt built from `passt.top` at `15980a90`, first on
  `PATH`) — rc=0, 1m28s inside the guest:

  ```text
  footprint: root filesystem 552.9 MiB, 338 packages — largest: vim-runtime 37.5 MiB,
    libicu76:amd64 36.5 MiB, linux-image-6.12.41+deb13-cloud-amd64 33.4 MiB, samba-libs:amd64 25.3 MiB, …
  AUTOSTART --only disabled 11: e2scrub_reap.service, grub-common.service, systemd-pstore.service,
    unattended-upgrades.service, uuidd.socket, apt-daily-upgrade.timer, apt-daily.timer,
    apt-listchanges.timer, dpkg-db-backup.timer, e2scrub_all.timer, man-db.timer
  ```

  Read back from the qcow2 (244 MiB, zstd): enabled are `smbd`, `ssh` (with
  `sshd-keygen` in `ssh.service.wants/`), `systemd-timesyncd`, `fstrim.timer`, `apparmor` and the
  network; `nmbd` and `samba-ad-dc` are masked; `smb.conf`, the `sambadata` fstab line, the
  tmpfiles rule and the `smbusers` group are in place; `/usr/share/man` is empty, `/usr/share/doc`
  holds only `copyright` files, and the apt indexes are gone.
- **an offline probe** with every directive except `INSTALL`, and the same probe with
  `BUDGET 100M`, which failed and named the 15 largest packages.

- **two clones of it, booted** directly in Cloud Hypervisor v53 (the image's own kernel and
  initrd, no firmware, no network card, each with its own NoCloud seed made by `cloud-localds`):
  cloud-init finished in ~4 s, `ssh` and `smbd` started, `/srv/samba` was skipped cleanly with
  no data disk (`nofail`), and the two disks came back with **different** machine-ids and SSH
  host keys. (The first boot of an earlier build showed every clone would have shared one
  machine-id; the final stage now resets it — see *Declaring a small image*.)

- **with `KERNEL` and `INITRD`** (ADR-0103 P1): the archive's cloud kernel `6.12.118` replaced the
  base's `6.12.41`, which was purged; the build printed
  `kernel 6.12.118+deb13-cloud-amd64, initrd 10.7 MiB` (18.6 MiB for the same kernel with the
  default `MODULES=most`) and recorded the kernel in the image's metadata. Booted directly in
  Cloud Hypervisor with that initrd and a NoCloud seed: `ssh` and `smbd` started, cloud-init
  finished. A/B against the default initrd (same kernel and image, two boots each): no
  difference in boot time — both varied with the host's load.

- **with `BOOT direct`** (ADR-0103 P2): the build extracted `samba_p2.vmlinuz` (11.2 MiB) and
  `samba_p2.initrd` (10.7 MiB) beside the qcow2 and recorded
  `root=UUID=8cef17d9-… ro console=ttyS0`. `delonix vm create` from it, with no `--kernel`,
  on **libvirt** (`qemu:///system`, NAT) and on **Cloud Hypervisor** (rootless): the domain/process
  booted the image's kernel directly, `ssh` logged in as `delonix`, `/proc/cmdline` was the
  image's (not grub's), `smbd` and `ssh` were active, the kernel was held, and each VM had its
  own machine-id. `vm push` of the image was refused, naming why.

- **with `--purge-bootloader` and `REMOVE --packages=vim,cloud-image-utils,reportbug`**
  (2026-12-01): the recipe before (A) and after (B), built back to back with the same binary,
  passt `2026_07_28` first on `PATH`:

  | | A | B |
  |---|---|---|
  | root filesystem | 549.9 MiB | 416.8 MiB |
  | packages | 338 | 301 |
  | qcow2 | 237.8 MiB | 183.4 MiB |
  | initrd | 10.7 MiB | 9.4 MiB |
  | partitions | 1, 14 (BIOS boot), 15 (ESP) | 1 |

  B booted on Cloud Hypervisor: cloud-init `done`, `running` with no failed unit, `smbd` active
  and accepting on port 445, `testparm` showing `[global]` (standalone) and `[dados]`, and
  `vda1` grown to the 4 GiB disk by cloud-init's growpart, with `cloud-initramfs-growroot`
  gone.

- **from scratch** (ADR-0110 P1, 2026-12-01): the recipe as it is in this folder, built with the
  PR #1103 binary and passt `2026_07_28` first on `PATH`. Compared with B above:

  | | B (cloud image taken down) | C (`FROM scratch`) |
  |---|---|---|
  | root filesystem | 416.8 MiB | 381.2 MiB |
  | packages | 301 | 227 |
  | qcow2 | 183.4 MiB | 162.6 MiB |
  | initrd | 9.4 MiB | 9.5 MiB |
  | build | — | 258 s (`BOOTSTRAP` 2m55s) |

  ```text
  footprint: root filesystem 381.2 MiB, 227 packages — largest: libicu76:amd64 36.5 MiB,
    linux-image-6.12.118+deb13-cloud-amd64 34.1 MiB, samba-libs:amd64 25.3 MiB, coreutils 18.0 MiB, …
  AUTOSTART --only disabled 6: e2scrub_reap.service, systemd-pstore.service,
    apt-daily-upgrade.timer, apt-daily.timer, dpkg-db-backup.timer, e2scrub_all.timer
  ```

  C was booted on Cloud Hypervisor and on libvirt:
  - cloud-init was `done`, and the system was `running` with no failed unit;
  - `sudo` gave no warning;
  - `smbd` was active and accepting on 445, `nmbd` was masked, and `testparm` showed `[global]`
    (standalone) and `[dados]`;
  - `/` had grown to the 4 GiB disk;
  - `systemd-timesyncd` and `apparmor` were active;
  - `unattended-upgrades`, `vim` and `grub-common` were not installed;
  - each VM had its own machine-id;
  - boot took 7.7 s on Cloud Hypervisor and 10.3 s on libvirt.

  **A client over the network**, from the host to the libvirt VM:
  - A user `ana` was added as *Run it* shows.
  - An SMB3 client (Python `smbprotocol`) opened an encrypted session to `\\<vm-ip>\dados`.
  - It wrote `ola.txt` and read it back.
  - A wrong password was refused with `LogonFailure`.

**Not removable:** `libicu76` (36.5 MiB, almost all of it `libicudata.so`) is a hard dependency
of `samba-libs`. Purging it takes `samba` with it. Only a Samba built without ICU would drop it.
`unattended-upgrades`, the candidate named before the image was built from scratch, is no
longer installed: the floor does not carry it.

## Troubleshooting

`--network` builds depend on libguestfs's passt; the host traps and their remedies are in
[Building microVMs § troubleshooting](../../docs/dev/microvm-setup.md#6-troubleshooting).
Two more seen on the same host:

- **`supermin exited with error status 1`** with a kernel newer than the running one installed:
  that kernel's `/boot/vmlinuz-*` is still `0600`. Point supermin at the running kernel instead
  of changing permissions:
  `SUPERMIN_KERNEL=/boot/vmlinuz-$(uname -r) SUPERMIN_MODULES=/lib/modules/$(uname -r)`.
- **`BOOTSTRAP` or `INSTALL` fails on `Temporary failure resolving`** after a ~300 s pause: the
  packaged passt never leased. Build a current one and put it first on `PATH` for the build only:
  `git clone --depth 1 https://passt.top/passt && make -C passt passt`, then
  `PATH=$PWD/passt:$PATH delonix vm image build --network …`.
- **`socket path too long`**: `XDG_RUNTIME_DIR` (where libguestfs puts its socket) must be a
  short path — `/tmp/delonix-run`, as the passt remedy says, not a deep scratch directory.
