# GLPI (asset inventory and ITSM) — build a qcow2 image

This folder builds GLPI 11 with the GLPI Agent, the GRC Manager plugin (risk and
compliance), MariaDB and nginx/php-fpm. It is **a cloud image with software
installed**: it still runs cloud-init, so `vm create --ssh-key/--hostname/--user-data`
work.

```
images/glpi/
├── vm.yaml                        the recipe's front end: the tag, and that the build needs network
├── Vmfile                         the recipe: FROM ubuntu:24.04, then GLPI's packages and files
├── glpi-first-boot                what runs once on each VM: database, admin login, GRC Manager, Lei n.º 9/26
├── glpi-first-boot.service        its systemd unit (oneshot, once per VM)
├── nginx-after-first-boot.conf    nginx waits for the first boot, and stays down if it failed
├── nginx-glpi.conf · glpi-cron · glpi-agent.cfg · 90-delonix
├── grc-ao-lei-9-26.csv            Angola's Lei n.º 9/26 as a GRC Manager custom framework
└── README.md                      this file
```

## How it is built (ADR-0147 D3)

The Vmfile starts `FROM ubuntu:24.04`, which is the published
`delonix-vm-base:ubuntu-24.04`: taken from your image store, or pulled once from
`ghcr.io/ngolacloud/delonix-vm-base`. No floor is built for this image. The build
adds GLPI's packages and its release assets, each checked against a pinned
sha256, and the files of this folder.

The image carries **no database and no password**. `glpi-first-boot` makes them
on each VM, the first time it boots (ADR-0138 A2):
- the database, its user and its password, and GLPI's encryption key;
- the admin login `glpi`, with the password written to `/etc/delonix/admin-password`
  through cloud-init (today with `vm create --user-data`; the appliance verb of
  ADR-0144 will do it for you, ADR-0146), which is then deleted, or else one generated on the VM and kept in `/root/glpi-admin.txt` (0600);
- GRC Manager installed and activated, Lei n.º 9/26 imported, and NIS2,
  DL 125/2025 and Lei n.º 9/26 switched on.

So two VMs from this image never share a login, a database password or an
encryption key. nginx starts only after the first boot has succeeded, so GLPI's
web installer is never reachable.

## 1. What you need

- `delonix` with network for the build (the packages and the release assets)
- room for the base (172 MiB) and the image (414 MiB) in your image store, plus the
  build's own scratch space (not measured)
- `qemu-system-x86_64` with **KVM** and `cloud-localds`, to run the verifier

## 2. Build it

From the repository root:

```bash
delonix vm image build -f images/glpi/vm.yaml
```

Measured on 2026-12-16: 11 min 14 s with the base already in the store, of which
10 min 28 s are the 37 steps inside the guest (mostly the packages). The result is
413.5 MiB, against 0.73 GiB for the image the old builder made. The rebuild of
2026-12-17 (root-owned copied files, below) took 26 min 15 s on a host already
running two other image builds; the root filesystem is 1.38 GiB, 407 packages.

## 3. Check the result

```bash
delonix vm image ls
delonix vm image describe glpi-11.0.9
```

## 4. Prove it serves something

Booting is not serving. The repository ships a check for this image. It boots it
twice and proves each VM made its own secrets:

```bash
./scripts/appliances/verify-glpi.sh "$(delonix vm image describe glpi-11.0.9 | awk '/^Path:/{print $2}')"
```

## 5. Boot a VM from it

```bash
delonix vm create demo --disk glpi-11.0.9 --wait
```

The VM takes the image's recorded vCPU and memory unless you pass `--vcpus` or
`--memory`. Its first boot ends 40 to 70 s after the kernel starts (measured on two VMs,
QEMU/KVM, 2 vCPU), and GLPI answers from then on. Product notes
are in [`scripts/appliances/README.md`](../../scripts/appliances/README.md).

## 6. Publish it

```bash
delonix vm image push glpi-11.0.9 ghcr.io/ngolacloud/delonix-vm-appliances:glpi-11.0.9
```

The tag is the product's version, with no build number (ADR-0147 D1). A rebuild
replaces the tag, and the digest names the build.

## Troubleshooting

- **The web page does not answer** — the first boot may still be running, or it
  failed: `systemctl status glpi-first-boot` and `/var/log/glpi-first-boot.log`.
  A failed first boot runs again from the start at the next boot.
- **`No space left on device`** — see the disk figure in section 1.
