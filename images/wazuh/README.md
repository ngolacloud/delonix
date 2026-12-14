# Wazuh (SIEM/XDR) — build a qcow2 image

This folder builds Wazuh 4.14.11, the SIEM/XDR platform: manager, indexer,
dashboard and filebeat on one Ubuntu 24.04 VM. It is **a cloud image with
software installed**: it still runs cloud-init, so
`vm create --ssh-key/--hostname/--user-data` work, and its first boot finishes
the setup.

```
images/wazuh/
├── vm.yaml                   the recipe's entry point: tag, network, which Vmfile
├── Vmfile                    the image, one cached layer per line (ADR-0138)
├── wazuh-first-boot          makes this VM's CA, certificates and passwords
├── wazuh-first-boot.service  runs it once, on the first boot
├── 90-delonix                → /etc/sudoers.d (passwordless sudo)
├── 99-wazuh-indexer.conf     vm.max_map_count for the indexer
└── README.md                 this file
```

## 1. What you need

- the `delonix` engine and its image store (`vm image ls`)
- network during the build: `BOOTSTRAP` reaches the Ubuntu archive, and the
  packages come from `packages.wazuh.com`
- about 10 GiB free in the image store while it builds (the disk ceiling is
  30 GiB, the finished image is about 2 GiB compressed)
- KVM for the short last pass that installs grub

The build does not boot Wazuh: the packages are installed into the image's tree,
not inside a running VM. The 4 vCPUs and 8 GiB are needed to **run** the image.

## 2. Build it

From the repository root:

```bash
delonix vm image build -f images/wazuh/vm.yaml
```

Each line of the `Vmfile` is a cached layer. The first build takes about ten
minutes; a rebuild runs only the lines from the first one that changed, then
makes the disk again (about five minutes when only the last line changed,
measured on 2026-12-14).

The versions are pinned in the `Vmfile`: the package line, the sha256 of every
vendor helper asset, and the image record. A version bump changes those and
`tag:` in `vm.yaml` together.

**Note.** The image carries no certificate, password or agent-enrolment
secret. The first boot generates them, so every deployed VM has its own.

## 3. Check the result

```bash
delonix vm image ls
delonix vm image describe wazuh-4.14.11-1-r2
```

## 4. Prove it serves something

Booting is not serving. The repository ships a check for this image, which
boots it, waits for the first boot and proves the stack (23 checks):

```bash
./scripts/appliances/verify-wazuh.sh --backend cloud-hypervisor wazuh-4.14.11-1-r2
./scripts/appliances/verify-wazuh.sh --backend libvirt wazuh-4.14.11-1-r2
```

Without `--backend` it boots a qcow2 file in QEMU directly.

## 5. Boot a VM from it

```bash
delonix vm create demo --disk wazuh-4.14.11-1-r2 --wait
```

The VM takes the image's recorded vCPU and memory unless you pass `--vcpus` or
`--memory`. First-boot steps, credentials and product notes are in
[`scripts/appliances/README.md`](../../scripts/appliances/README.md) (the
section on Wazuh).

## 6. Publish it

```bash
delonix vm image push wazuh-4.14.11-1-r2 ghcr.io/ngolacloud/delonix-vm-appliances:<tag>
```

## Troubleshooting

- **The build stops at the indexer's package** — a `Vmfile` that dropped the
  `install -d -m 0750 /etc/wazuh-indexer` line before the packages. In a chroot
  `systemctl is-active` answers 0, so the indexer's preinst writes a flag into a
  directory that does not exist yet.
- **`sha256sum: WARNING: 1 computed checksum did NOT match`** — the vendor
  republished a helper asset in place under `packages.wazuh.com/4.14/`. Read the
  new file before pinning its new sha256.
- **The first boot did not finish** — `/var/log/delonix-wazuh-first-boot.log`
  on the VM; `verify-wazuh.sh` prints its last lines when it fails.
