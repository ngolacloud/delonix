# Wazuh (SIEM / XDR) — build a qcow2 image

This folder builds Wazuh 4.14.11 all in one, with the manager, the indexer, the
dashboard and filebeat on one VM. It is **a cloud image with software
installed**: it still runs cloud-init, so `vm create --ssh-key/--hostname/--user-data`
work.

```
images/wazuh/
├── vm.yaml                    the recipe's front end: the tag, and that the build needs network
├── Vmfile                     the recipe: FROM ubuntu:24.04, then Wazuh's packages and files
├── wazuh-first-boot           what runs once on each VM: CA, certificates, passwords, enrolment secret
├── wazuh-first-boot.service   its systemd unit (oneshot, once per VM)
├── 99-wazuh-indexer.conf      the vm.max_map_count the indexer needs
├── 90-delonix                 sudoers: no password for the `delonix` user
└── README.md                  this file
```

## How it is built (ADR-0147 D3)

The Vmfile starts `FROM ubuntu:24.04`, which is the published
`delonix-vm-base:ubuntu-24.04`: taken from your image store, or pulled once from
`ghcr.io/ngolacloud/delonix-vm-base`. No floor is built for this image. The build
checks the vendor's signing key against its documented fingerprint, installs the
four packages pinned and on hold, and checks each of the vendor's helper assets
against a pinned sha256.

The image carries **no certificate and no password**. Wazuh's installer makes a
private CA and default logins, and an image that carried them would give every
clone the same ones. `wazuh-first-boot` makes them on each VM, the first time it
boots (ADR-0138 A2):
- the CA and the certificates of the indexer, filebeat and the dashboard;
- the manager's `authd` TLS pair and the agent-enrolment password, kept in
  `/root/wazuh-agent-enrolment-password` (0600);
- the passwords of the indexer users (the dashboard login is `admin`) and of the
  two API users, kept in `/root/wazuh-passwords.txt` (0600).

None of the four services is enabled in the image: the first boot enables each
one once its secrets exist.

## 1. What you need

- `delonix` with network for the build (the vendor's repository and assets)
- room for the base (172 MiB) and the image (2.03 GiB) in your image store, plus the
  build's own scratch space (not measured)
- `qemu-system-x86_64` with **KVM**, `cloud-localds` and 8 GiB of free memory, to
  run the verifier

## 2. Build it

From the repository root:

```bash
delonix vm image build -f images/wazuh/vm.yaml
```

Measured on 2026-12-17: 34 min 41 s, of which about 4 min pulling the base (it
was not in that store yet) and 26 min 6 s the 26 steps inside the guest — mostly
the 1.7 GB of Wazuh packages. The vendor's repository is the slow part: an
earlier attempt fetched the same packages at 446 kB/s and spent 65 min on them.
The result is 2.03 GiB, against 2.05 GiB for the image the old builder made; the
root filesystem is 3.93 GiB, 253 packages.

## 3. Check the result

```bash
delonix vm image ls
delonix vm image describe wazuh-4.14.11
```

## 4. Prove it serves something

Booting is not serving. The repository ships a check for this image:

```bash
./scripts/appliances/verify-wazuh.sh "$(delonix vm image describe wazuh-4.14.11 | awk '/^Path:/{print $2}')"
```

## 5. Boot a VM from it

```bash
delonix vm create demo --disk wazuh-4.14.11 --wait
delonix vm ssh demo -- sudo cat /root/wazuh-passwords.txt
```

The VM takes the image's recorded 4 vCPU and 8 GiB unless you pass `--vcpus` or
`--memory`; the indexer's heap is pinned to 2 GiB. Its first boot makes the CA, the
certificates and the passwords, then starts the stack: about 3.5 minutes (it ended
before 220 s after the kernel started, measured on 2026-12-17). The dashboard is
at `https://<vm-ip>/`, with the user `admin` and the password from
`/root/wazuh-passwords.txt`. Ports and product notes are in
[`scripts/appliances/README.md`](../../scripts/appliances/README.md).

## 6. Publish it

```bash
delonix vm image push wazuh-4.14.11 ghcr.io/ngolacloud/delonix-vm-appliances:wazuh-4.14.11
```

The tag is the product's version, with no build number (ADR-0147 D1). A rebuild
replaces the tag, and the digest names the build.

## Troubleshooting

- **The dashboard does not answer** — the first boot may still be running, or it
  failed: `systemctl status wazuh-first-boot` and
  `/var/log/delonix-wazuh-first-boot.log`. Every step checks what is already
  done, so a failed first boot carries on from where it stopped at the next boot.
- **`No space left on device`** — see the disk figure in section 1.
