# ADR-0145: An appliance image carries its own run contract in its manifest

- **Status:** **Accepted** (2026-12-16, by the owner, with every recommendation; B1 as amended
  by ADR-0147). C0 is measured (2026-12-19, below). C1 is built (2026-12-19): the `firmware`
  key, and the refusal by name. C2 is built (2026-12-19): the keys in the recipe's `contract:`,
  push, pull and `describe`. C3's tooling is built (2026-12-19): the measured contract in each of
  the 11 recipes, `scripts/appliances/publish-contract.py`, and `vm image ls-remote` reading an
  index tag. C3 is done (2026-12-19): the 11 tags of `ghcr.io/ngolacloud/delonix-vm-appliances`
  carry their contract under the same tag, and the 15 digests they replaced are deleted. C4 is
  not built.
- **Date:** 2026-12-16
- **Deciders:** Walter Angolar (owner)
- **Number:** 0145, measured 2026-12-16 against every local and remote ref, every worktree, the
  open PRs and `~/workspaces/ngolacloud/.handoffs/delonix/`: the highest in use is 0143.
- **Relates to:**
  - ADR-0144 (`delonix appliance`). That verb reads this contract. It holds no table of products.
  - ADR-0146 (an appliance's login). The `login` key below is the channel that ADR uses.
  - ADR-0126 (design only, nothing built). Whatever form the layers take, the annotations ride on
    the manifest, so the verb reads them without fetching a blob.
  - ADR-0138. Its first-boot units are what `ready` waits for.
  - ADR-0130. `ports` lists what `vm create --publish` can publish.

## Context

`vm image push` already writes what the qcow2 cannot carry as manifest annotations, and
`vm image pull` reads them back (`annotations_of` / `apply_pulled_annotations` in
`bins/delonix/src/cmd/vmimage.rs`). The keys are `io.delonix.vmimage.{distro, release,
k8s-version, kernel-version, default-vcpus, default-memory, default-backend, cloud-init, boot.*}`.

The published appliance manifests were read anonymously from
`ghcr.io/ngolacloud/delonix-vm-appliances` on 2026-12-16:

| tag | annotations present |
|---|---|
| `opnsense-26.1.2` | distro, release, default-vcpus `2`, default-memory `2G`, cloud-init `false` |
| `truenas-scale-25.10` | distro, release, default-vcpus `4`, default-memory `8G`, cloud-init `false` |
| `glpi-11.0.9-r1` | distro, release, kernel-version, default-vcpus `2`, default-memory `4G`, cloud-init `true` |
| `wazuh-4.14.11-r1` | distro, release, kernel-version, default-vcpus `4`, default-memory `8G`, cloud-init `true` |

The repository holds 32 tags: proxmox-ve, -backup-server, -mail-gateway and -datacenter-manager,
opnsense, truenas-scale, wazuh, glpi, monitoring, carbonio and openstack.

Four things a person needs before an appliance is usable are in none of them:

1. **How it boots.** The OPNsense image is MBR with a single `a5 FreeBSD` partition and no EFI
   partition (measured 2026-12-08). Cloud Hypervisor boots only through UEFI. The manifest carries
   no `default-backend`, so `vm create` auto-detects Cloud Hypervisor. The VM then shows `Running`
   in `vm ls` while the firmware loops on `BdsDxe: No bootable option or device was found`.
   **This is a defect today, without any new verb:** the default path is the one path that does
   not work. On libvirt (SeaBIOS) the same disk boots the first time.
2. **What it serves.** The web port of glpi, the agent and API ports of wazuh, the GUI of
   OPNsense. Today these are only in each `images/<name>/README.md`.
3. **When it is ready.** `vm create --wait` returns when the guest answers on its address
   (`wait_for_boot` in `bins/delonix/src/cmd/vm.rs`). For an appliance that is the beginning of
   its first boot. `wazuh-first-boot` then makes a CA, the certificates and the logins, and
   retries the vendor's password tool up to three times (`scripts/appliances/wazuh-first-boot`).
4. **How the login is set.** `delonix-freepbx-first-boot` reads
   `/etc/delonix/freepbx-admin-password` when it exists, and otherwise generates one and writes it
   to `/root/freepbx-admin.txt` (0600). The other appliances each do something different (see
   ADR-0146).

Both of OPNsense's measured blockers sit in the image. Its LAN is fixed at `192.168.1.1/24`,
which neither Cloud Hypervisor's `ingress` network nor libvirt's `default` (`192.168.122.0/24`)
routes (measured 2026-12-08: it took an alias set by hand on the serial console).

## Decision

**An appliance image says, in its own manifest, how to run it. The engine has no table of
products.** A new appliance, or a new release of one, needs a push and no `delonix` release.

### D1 — `firmware` joins the image keys, and `vm create` obeys it

`io.delonix.vmimage.firmware: bios | uefi`. It belongs to every VM image, not only to
appliances.

- `vm create` and `kind: VirtualMachine` choose a backend that can boot it, unless the user named
  one.
- If the user named a backend that cannot boot it (`bios` on Cloud Hypervisor), the command is
  refused by name before anything is created. It does not create a VM that loops in its firmware.
- An image without the key keeps today's behaviour. Absent means unknown, as with `cloud-init`.

This fixes the OPNsense defect for `vm create` as well as for ADR-0144.

### D2 — the `io.delonix.appliance.*` keys

A manifest with `io.delonix.appliance.product` is an appliance. The other keys are optional, and
an absent key is a claim the image does not make.

| key | example | meaning |
|---|---|---|
| `product` | `glpi` | The short name `delonix appliance --image` takes. Lower case, `[a-z0-9-]+`. |
| `version` | `11.0.9` | The product's own version. `-rN` stays in the tag only. |
| `title` | `GLPI — asset inventory and ITSM` | One line for `appliance ls`. |
| `ports` | `web=443/tcp,agents=1514/tcp,enrol=1515/tcp,api=55000/tcp` | Named guest ports. The first is the one shown as the URL. |
| `ready` | `https:web:/` · `http:web:/login` · `tcp:api` | What "ready" means: a request to a named port that gets an answer below 500, or a TCP connect. |
| `ready-timeout` | `900s` | How long a first boot is allowed. Measured per image, never guessed. |
| `login` | `user=admin;password=file:/etc/delonix/admin-password` | How the admin login is set. The grammar and policy are ADR-0146's. |
| `management` | `dhcp` · `static:192.168.1.1/24` | Where the management interface gets its address. `static` means the appliance cannot be reached on a network the engine creates (see B3). |
| `min-disk` | `40G` | The disk the appliance needs to finish its first boot, if more than the image's own size. |

`vm image push` writes them from the recipe. `images/<name>/vm.yaml` gains an `appliance.run:`
block with the same fields. *(Built in C2 as a `contract:` block: `appliance:` already names the
builder and `run:` holds the build's commands. Its keys are spelled `ready_timeout` and `min_disk`,
like every other `vm.yaml` key.)* `vm image pull` stores them in the image record, so `vm image
describe` shows them and the verb works offline on an image already pulled.

### D3 — a key is written only after it is measured

A `ready-timeout`, a `ports` list or a `management: dhcp` is added to a recipe only together with
the run that measured it on both backends. The run goes in the PR body. `verify-<name>.sh` gains a
check that reads the annotations of the image it verified and fails if a declared port does not
answer. A contract that cannot fail is not a contract.

## Decided (2026-12-16)

The owner accepted every recommendation below:
- **B2:** only the official repository is listed by `appliance ls`.
- **B3:** OPNsense is rebuilt with LAN by DHCP, and is marked `management: static:…` until then.

**B1 is amended by ADR-0147.** Each product has one tag (Docker's model), so a fix is a new
manifest over the same blobs, pushed to the **same** tag. It is not a new `-rN` tag. The previous
digest is deleted. A VM keeps the digest it booted.

## Open questions for the owner (answered above)

### B1. How the published images get the keys

- **Recommended:** a new manifest over the same blobs. The tool reads the current manifest, adds
  the keys, and pushes a new revision tag (`glpi-11.0.9-r2`). Nothing is uploaded again: an OCI
  registry accepts a manifest whose blobs that repository already holds. The old tags stay
  untouched, so a digest someone pinned keeps working.
  - Cost: each appliance's keys are measured once (D3) before its new tag.
- Alternatives:
  - **Rebuild and push each appliance.** The cost is hours of builder time per image, and for
    OPNsense, Proxmox and TrueNAS the vendor installer runs again.
  - **Overwrite the existing tags.** No new tag, but a tag that meant one digest now means
    another. The repository has never done this.

### B2. Who may declare an appliance

- **Recommended:** only manifests from the official repository
  (`ghcr.io/ngolacloud/delonix-vm-appliances`) are listed by `appliance ls`. `--image` also takes a
  full reference to any repository, and that path says it is reading a contract from a repository
  this project does not publish.
- Alternative: any repository the user has logged into, listed together. A third party's
  `ready` would then decide what the engine reports as "ready".

### B3. An appliance whose management address is fixed in the image

OPNsense ships its LAN at `192.168.1.1/24`, and no network the engine creates routes it.

- **Recommended:** rebuild OPNsense with LAN by DHCP (`opnsense-26.1.2-r2`) and annotate it
  `management: dhcp`. Until then its manifest says `management: static:192.168.1.1/24`, the verb
  boots it and stops short of "ready", and it prints the console steps from the README.
- Alternative: the verb creates a network `192.168.1.0/24` for it. That network then exists only
  because the image is wrong, and two OPNsense VMs would claim the same address.

## Phases

| Phase | What | Done when |
|---|---|---|
| C0 | measure, per published appliance: the firmware it boots, the backends it boots on, the guest ports that answer, the time from `running` to `ready`, and where the management address comes from | a table in this ADR, one row per product, each cell measured or marked *not measured* — **done 2026-12-19**, see "Measured 2026-12-19 (C0)" |
| C1 | D1: `firmware` in `annotations_of` / `apply_pulled_annotations`, the backend choice, and the refusal by name | `vm create` of a pulled `opnsense-26.1.2` re-annotated `firmware: bios` lands on libvirt, and `--backend cloud-hypervisor` is refused before a disk is created — **done 2026-12-19**: `backend_for_image_firmware` in `cmd/vm.rs`; the run is in the PR |
| C2 | D2: the keys in `vm.yaml`, push, pull, `vm image describe` | a round trip through a local registry keeps every key; an image with no `appliance.*` key reads as not an appliance — **done 2026-12-19**: `cmd/appliance_contract.rs`; the round trip through a local `registry:2` is in the PR |
| C3 | B1: a new revision tag for each appliance measured in C0 | `vm image ls-remote` of the official repository shows each product's newest tag with its contract, and the old tags have their old digests — **done 2026-12-19** (the owner's choices: same tag, the old digest deleted; no `ready-timeout` until P4 and no `login` until P5): the 11 tags republished, `ls-remote` shows each one's product and version, a pull into an empty root `describe`s the contract (glpi, an index; opnsense, a manifest), and the 11 old digests plus the 4 old children of the indexes are deleted |
| C4 | D3: `verify-<name>.sh` reads the contract | a deliberately wrong `ports` makes the verify fail |

## Measured 2026-12-19 (C0)

**Method.**
- Each of the 11 tags of `ghcr.io/ngolacloud/delonix-vm-appliances` was pulled with the
  `develop` engine (`bd5a67828`, release build) into a store of its own.
- *Firmware:* read from the first MiB of the pulled disk. An MBR with boot code means BIOS; a
  GPT with a BIOS boot partition and an ESP means both firmwares.
- *Backends:* each image was created twice, with `vm create --disk <image> --backend
  cloud-hypervisor` and `--backend libvirt`, each with its ports published on `127.0.0.1`.
  One VM ran at a time, on the image's own vCPU and memory, except where noted.
- *Running → ready:* the seconds from `vm create` returning to the first answer below 500 on the
  UI port through `--publish`, polled every 5 s.
- *Ports that answer:* probed through `--publish` by protocol (HTTP, HTTPS, a banner, a TLS
  handshake). A bare TCP connect is not evidence; see finding 3.
- *Listening in the guest:* `ss -ltn` over `vm ssh`, on the images with cloud-init. The list
  includes ports bound to loopback.
- *Signature:* the repository's tag list, which has no `.sig` tag.

| product (tag) | firmware (disk) | cloud-hypervisor | libvirt | ports that answer through `--publish` | listening in the guest | running → ready | management address | signed |
|---|---|---|---|---|---|---|---|---|
| opnsense (`opnsense-26.1.2`) | bios: MBR, one `0xa5` partition, no ESP | **does not boot**: `BdsDxe: No bootable option or device was found`, and `vm create` exits 0 with the VM `Running` | boots to `login:` (console screenshot) | none: 443, 80 and 22 refused | not measured: no cloud-init, and no route to the guest | never (600 s on each backend) | **static** `192.168.1.1/24`: no DHCP lease on libvirt's `default` network | no |
| glpi (`glpi-11.0.9`) | bios + uefi: GPT, BIOS boot + ESP | boots | boots | 80 (HTTP 200), 22 (SSH) | 22, 53, 80, 3306, 62354 | 63–343 s over 4 runs | dhcp | no |
| monitoring (`monitoring-7.0`) | bios + uefi | boots | boots | 80 (HTTP 200, Zabbix), 3000 (Grafana, `/api/health`), 22 (SSH) | exposed: 22, 80, 1514, 3000, 10050, 10051; loopback: 53, 3100, 5432, 8081, 9090, 9093, 9096, 9100, 9115, 12345 | Zabbix 26–82 s over 3 runs; Grafana 15 s after Zabbix (one run) | dhcp | no |
| wazuh (`wazuh-4.14.11`) | bios + uefi | boots | boots | 443 (HTTPS 302), 55000 (HTTPS 401), 1515 (TLS), 22 (SSH); 1514 accepts and sends nothing | 22, 53, 443, 1514, 1515, 9200, 9300, 55000 | 133–840 s over 4 runs | dhcp | no |
| proxmox-ve (`proxmox-ve-9.2`) | bios + uefi | boots | boots | 8006 (HTTPS 200; HTTP is redirected), 22 (SSH) | not measured: no cloud-init | 31–48 s | dhcp | no |
| proxmox-backup-server (`proxmox-backup-server-4.2`) | bios + uefi | boots | boots | 8007 (HTTPS 200), 22 (SSH) | not measured: no cloud-init | 45–123 s | dhcp | no |
| proxmox-mail-gateway (`proxmox-mail-gateway-9.1`) | bios + uefi | boots | boots | 8006 (HTTPS 200), 25 (ESMTP banner), 22 (SSH) | not measured: no cloud-init | 52–61 s | dhcp | no |
| proxmox-datacenter-manager (`proxmox-datacenter-manager-1.1`) | bios + uefi | boots | boots | 8443 (HTTPS 200), 22 (SSH) | not measured: no cloud-init | 15–20 s | dhcp | no |
| truenas-scale (`truenas-scale-25.10.5`) | bios + uefi | boots | boots | 80 (HTTP 302), 443 (HTTPS); 22 does not answer | not measured: no cloud-init | 100–106 s | dhcp | no |
| carbonio (`carbonio-26.9.0`), with `--memory 8G` | bios + uefi | boots | boots | 22 (SSH); 443 and 6071 do not answer | 22, 53, 5432 | not applicable: no UI until `carbonio-finish-install --fqdn` runs (by hand, README) | dhcp | no |
| openstack (`openstack-2026.1`), with `--memory 8G` | bios + uefi | boots | boots | 22 (SSH); 80 does not answer | 22, 53 | not applicable: a host image, and Kolla is not deployed (README) | dhcp | no |

- *Management address, "dhcp":* on libvirt, the engine read a lease on `default`
  (`192.168.122.0/24`). On Cloud Hypervisor the address in `vm ls` is computed from the MAC
  (finding 2); there, the UI answering through the forwarder is what proves the guest took it.
- *Why carbonio and openstack ran at 8G and not 16G:* other work on the host left about 17 GiB
  free. Both reached SSH, and neither has a UI at that point at any memory size.

**Findings.**
1. **D1's defect is confirmed, and the published manifest only half-hides it.** The OPNsense
   manifest already carries `firmware: bios` and `default-backend: libvirt`, written by the
   ADR-0147 T2 re-annotation, so a plain `vm create` lands on libvirt. With an explicit
   `--backend cloud-hypervisor`, the engine still creates a VM that loops in its firmware, and
   exits 0. C1 still has its refusal to build. No other published tag carries `firmware`.
   *Built 2026-12-19 (C1):* `vm create` and `stack apply` now refuse `cloud-hypervisor` for a
   `bios` image by name, whether named by flag, manifest, `DELONIX_VM_BACKEND` or the standing
   default, and an image with `bios` and no backend named lands on libvirt. `uefi` changes
   nothing: libvirt boots SeaBIOS unless given `--firmware`, so a UEFI-only disk would need that
   flag there, and no published image is UEFI-only, so that case is not measured.
2. On Cloud Hypervisor, the IP that `vm ls` shows is computed from the MAC, not observed. It is
   there whether or not the guest booted, as it was for the OPNsense that never booted.
3. **A TCP connect through `--publish` proves nothing on Cloud Hypervisor.** The forwarder
   accepts on the host side whether or not the guest listens: 443, 80 and 22 "connected" on an
   OPNsense still in its firmware. A `ready: tcp:<port>` (D2) checked from the host would pass
   at once. The `ready` of P4 must speak the protocol, or check from inside the guest.
4. **Time to ready varies by a factor of 5 or 6 on this host.**
   - glpi took 63–343 s and wazuh 133–840 s over 4 runs each. One of the runs swapped the
     backend order, to separate a cold page cache from the backend.
   - The order did not explain it: the same image was faster and slower on each backend. The
     host was shared with other work.
   - A `ready-timeout` written from one run would be wrong. It needs the worst case measured,
     with a margin, on the machine class it promises.
5. **One answer is not "ready" for wazuh.** In one run, 443 answered (302) at 217 s, and
   seconds later it was not listening: the first boot was still restarting the dashboard. P4
   needs a rule for stability, such as several answers in a row or the first-boot unit having
   exited.
6. **monitoring has two UIs.** Grafana (3000) answered 15 s after Zabbix (80), in the one run that timed both. A `ready`
   on the first port says nothing about the second.
7. **The four layered appliances lost their catalogue keys.** The tags published on 2026-12-19
   carry only `io.delonix.vmimage.*`. The T4 manifests they replaced also had
   `io.delonix.appliance.product`, `appliance.version` and `vmimage.build`. Nothing reads them
   yet. The owner decided on 2026-12-19 that they come back in C2/C3, written by the engine
   from `vm.yaml`, and not by hand.
8. None of the 11 tags is signed.

## Consequences

- `vm create` of OPNsense from a pulled image stops being the one default that does not boot. This
  is true from C1, and does not depend on ADR-0144.
- Adding a product to the catalogue is a recipe change and a push. The engine's code does not name
  glpi, wazuh or any other product.
- The contract is only as good as the run that measured it. D3 makes the run part of the change,
  and C4 makes a wrong contract fail CI.
- An appliance from another repository can declare anything. B2 decides whether the engine lists
  it next to its own.
