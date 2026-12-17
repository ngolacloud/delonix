# Carbonio CE (mail) — build a qcow2 image

This folder builds Carbonio Community Edition 26.9.0, the mail and collaboration
server, on Ubuntu 24.04, stopped just before its bootstrap. It is **a cloud
image with software installed**: it still runs cloud-init, so
`vm create --ssh-key/--hostname/--user-data` work.

```
images/carbonio/
├── vm.yaml                    the recipe's front end: the tag, and that the build needs network
├── Vmfile                     the recipe: FROM ubuntu:24.04, then Carbonio's packages and files
├── carbonio-pins.txt          the 37 packages, each at its pinned version
├── carbonio-finish-install    run on the VM: takes it to a working mail server, with no prompt
├── carbonio-prepare-db        the PostgreSQL role, with a password made on the VM
├── carbonio-image-record      writes /etc/delonix/carbonio-image.json at build (then removed)
├── 90-delonix                 sudoers: no password for the `delonix` user
└── README.md                  this file
```

## How it is built (ADR-0147 D3)

The Vmfile starts `FROM ubuntu:24.04`, which is the published
`delonix-vm-base:ubuntu-24.04`: taken from your image store, or pulled once from
`ghcr.io/ngolacloud/delonix-vm-base`. No floor is built for this image. The build
checks the vendor's signing key against its documented fingerprint, installs
PostgreSQL 16 from the Ubuntu archive and the 37 Carbonio packages pinned and on
hold, and builds the two Perl modules amavisd needs.

The image is **pre-bootstrap** and carries **no password**: the machine's FQDN,
its address, the mail domain and the admin password are facts of the target.
`carbonio-finish-install`, run on the VM, does the rest; product notes are in
[`scripts/appliances/README.md`](../../scripts/appliances/README.md).

## 1. What you need

- `delonix` with network for the build (the vendor's repository and the Ubuntu archive)
- room for the base (172 MiB) and the image (2.2 GiB) in your image store, plus the
  build's own scratch space (not measured)
- `qemu-system-x86_64` with **KVM** and `cloud-localds`, to run the verifier
- 16 GiB of memory for a VM that runs Carbonio (the vendor's figure)

## 2. Build it

From the repository root:

```bash
delonix vm image build -f images/carbonio/vm.yaml
```

Measured twice with the base already in the store: 50 min 31 s on 2026-12-16
(47 min 50 s of them the 29 steps inside the guest, mostly the 37 packages fetched
from the vendor's repository) and 26 min 30 s on 2026-12-17 (23 min 3 s inside the
guest); the vendor's repository sets the pace. The root filesystem holds 5.22 GiB in 538
packages; the image is 2.21 GiB, against 2.24 GiB for the one the old builder
made. The largest packages are carbonio-docs-core (1.44 GiB), carbonio-clamav
(961 MiB) and carbonio-mariadb (654 MiB).

## 3. Check the result

```bash
delonix vm image ls
delonix vm image describe carbonio-26.9.0
```

## 4. Prove it serves something

The image is pre-bootstrap, so there is no web UI to probe yet. The verifier
proves what a build can prove: the pinned packages, PostgreSQL on loopback only,
the helpers, and that the build's identity did not travel:

```bash
./scripts/appliances/verify-carbonio.sh "$(delonix vm image describe carbonio-26.9.0 | awk '/^Path:/{print $2}')"
```

## 5. Boot a VM from it

```bash
delonix vm create mail --disk carbonio-26.9.0 --wait
delonix vm ssh mail -- sudo carbonio-finish-install --fqdn mail.example.com
```

The VM takes the image's recorded 4 vCPU and 16 GiB unless you pass `--vcpus` or
`--memory`. `carbonio-finish-install` takes about 8 minutes; the passwords you do
not give are generated and saved 0600 under `/root`, and the admin account is
`zextras@<domain>`.

## 6. Publish it

```bash
delonix vm image push carbonio-26.9.0 ghcr.io/ngolacloud/delonix-vm-appliances:carbonio-26.9.0
```

The tag is the product's version, with no build number (ADR-0147 D1). A rebuild
replaces the tag, and the digest names the build.

## Troubleshooting

- **`carbonio-finish-install` stops** — it prints the step it was on; it is safe
  to run again, and `--force` runs it from the start.
- **`No space left on device`** — see the disk figure in section 1.
