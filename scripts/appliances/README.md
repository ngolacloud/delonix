# Appliance VM images

Turns vendor installation media into bootable Delonix VM images: **OPNsense**,
**Proxmox** (VE / Backup Server / Mail Gateway / Datacenter Manager) and
**TrueNAS SCALE**. Plus one image that is deliberately not an appliance:
**OpenStack**, whose story is at the end.

Nothing here hand-builds a guest. Each product installs itself exactly as it
would on metal — the scripts only drive its own unattended path and capture the
result. That is why the output is a system the vendor would recognise, and why
a new upstream release usually needs no change here beyond a version argument.

## Why these are "appliances"

None of them run cloud-init. They install and configure themselves, through a
console or a web UI on first boot. `delonix vm image import --appliance` marks
that in the image's metadata, and `vm create` then:

- does **not** generate the NoCloud seed it builds for every cloud image, and
- **refuses** `--hostname` / `--ssh-key` / `--user-data` instead of accepting
  and silently dropping them.

## Building

Every script below can also be run through the same command as any other image:
`delonix vm image build -f images/<name>/vm.yaml` (see `images/<name>/README.md`). It runs the script
with an isolated `OUT_DIR`, registers the result for you and removes the scratch directory; the
scripts themselves stay here, unchanged.

Every script fetches its own media and **verifies it against the vendor's
published SHA-256** before using it. Pass nothing and you get the pinned version
below; pass a version to get another one; pass a path to use an ISO you already
have.

```bash
# OPNsense — no install step: the vendor publishes a pre-installed disk image
./build-opnsense.sh                  # 26.1.2

# Proxmox — the vendor's own automated installer, unattended
./build-proxmox.sh pve               # 9.2-1
./build-proxmox.sh pbs               # 4.2-1
./build-proxmox.sh pmg               # 9.1-1
./build-proxmox.sh pdm               # 1.1-1

# TrueNAS SCALE — the installer's own JSON-RPC API
./build-truenas.sh                   # 25.10.5

# OpenStack — NOT an appliance; see the section at the end
./build-openstack.sh                 # 2026.1 "Gazpacho" on Ubuntu 24.04

# Monitoring (Zabbix + Grafana, pre-wired) is a Vmfile now: images/monitoring/ (ADR-0147 D3)
./verify-monitoring.sh               # prove the logins, every datasource and the starter dashboard

# Another version, or media you already have
./build-proxmox.sh pve 9.1-1
./build-proxmox.sh pve /path/to/proxmox-ve_9.1-1.iso
./build-truenas.sh 25.04.2

# Prove they serve something, not merely that they boot
./verify-boot.sh

# TrueNAS: boot it with a data disk and create the pool the provider needs
./verify-truenas.sh
```

Needs `qemu-system-x86_64` with KVM, `qemu-img`, `xorriso`, `curl`, `python3`.
Each Proxmox build wants ~4 GiB of RAM and a few minutes; TrueNAS wants ~6 GiB.
Media lands in `.media/` (override with `MEDIA_CACHE`) and is re-used across
builds — the checksum is what makes that safe.

### Pinned versions

| Script | Product | Version | Output |
|---|---|---|---|
| `build-opnsense.sh` | OPNsense | 26.1.2 | `opnsense-26.1.2.qcow2` |
| `build-proxmox.sh pve` | Proxmox VE | 9.2-1 | `pve-9.2-1.qcow2` |
| `build-proxmox.sh pbs` | Proxmox Backup Server | 4.2-1 | `pbs-4.2-1.qcow2` |
| `build-proxmox.sh pmg` | Proxmox Mail Gateway | 9.1-1 | `pmg-9.1-1.qcow2` |
| `build-proxmox.sh pdm` | Proxmox Datacenter Manager | 1.1-1 | `pdm-1.1-1.qcow2` |
| `build-truenas.sh` | TrueNAS SCALE | 25.10.5 | `truenas-25.10.5.qcow2` |
| `build-openstack.sh` | OpenStack via kolla-ansible 22.1.0 | 2026.1 Gazpacho | `openstack-2026.1-ubuntu-24.04.qcow2` |
| [`images/monitoring/Vmfile`](../../images/monitoring/Vmfile) | Zabbix 7.0 LTS + Grafana + Prometheus/Loki + NetFlow stack, pre-wired | Zabbix 7.0.30-1, Grafana 13.2.2, Prometheus 3.13.1 (LTS), Loki 3.7.8, goflow2 2.2.6 | the tag `monitoring-7.0` |
| `build-freepbx.sh` | stock FreePBX 17 + Asterisk 22 (LTS) on Debian 12 | installer commit `b023b842`, Debian 12 built from scratch | `freepbx17-asterisk22-r1.qcow2` |

The version is in the output name on purpose: without it, building 9.2 quietly
overwrites the 9.1 image sitting in the same directory, and both tags are meant
to coexist in the store.

**A version the vendor does not publish stops the build**, and the error lists
the versions that do exist. There is no flag to skip verification — the moment
there is one, it ends up in a script somewhere.

### Where the media comes from

All four Proxmox products download from `enterprise.proxmox.com/iso/`, which is
what the vendor's own download pages link to — verified page by page, not
assumed:

| Product | Vendor page |
|---|---|
| Proxmox VE | <https://proxmox.com/en/downloads/proxmox-virtual-environment/iso> |
| Proxmox Backup Server | <https://proxmox.com/en/downloads/proxmox-backup-server> |
| Proxmox Mail Gateway | <https://proxmox.com/en/downloads/proxmox-mail-gateway> |
| Proxmox Datacenter Manager | <https://proxmox.com/en/downloads/proxmox-datacenter-manager> |
| OPNsense | the `MIRROR` in `build-opnsense.sh` (dotsrc by default) |
| TrueNAS SCALE | `download.sys.truenas.net/TrueNAS-SCALE-<train>/<version>/` |
| OpenStack | `ghcr.io/ngolacloud/delonix-vm-base` for the host OS; PyPI for kolla-ansible; quay.io for the service images |
| Monitoring | `ghcr.io/ngolacloud/delonix-vm-base` for the host OS; `repo.zabbix.com` for Zabbix; `apt.grafana.com` for Grafana; `grafana.com/api/plugins` for the Zabbix app |

`download.proxmox.com` is **not** where these ISOs live — it serves the apt
repositories, and none of the four pages links to it. An earlier note in the CI
workflow named it as the reason the ISOs could not be fetched here; the host was
right and the conclusion was wrong.

To check what is current before bumping a pinned version, open the page for that
product — or just ask the build for a version that does not exist, which prints
the list the vendor publishes.

TrueNAS download paths carry the release train's codename (`Goldeye` for
25.10.x), which is not derivable from the version number. Known trains are in
`build-truenas.sh`; for a newer one, pass `TRUENAS_TRAIN=<Name>` rather than let
the script guess a URL that would 404 halfway through a 3 GiB download.

Answer files live next to the scripts (`answer-<product>.toml`); see
`answer.toml.example`. The fields are the vendor's, validated by the installer
itself — an invalid one aborts the build rather than producing a surprising
guest.

## Registering and publishing

```bash
delonix vm image import opnsense-26.1.2.qcow2 -t opnsense:26.1.2 --appliance \
    --distro opnsense --release 26.1.2 --default-vcpus 2 --default-memory 3G

delonix vm image push opnsense:26.1.2 ghcr.io/ngolacloud/delonix-vm-appliances:opnsense-26.1.2
```

`push` stamps the metadata onto the OCI manifest as annotations and `pull`
reads them back, so a pulled appliance stays an appliance. Without that, the
image would land on the other side looking like a cloud image and get a seed
it cannot read.

The monitoring image registers WITHOUT `--appliance` — see "Monitoring" below
for why it still wants the NoCloud seed:

```bash
delonix vm image import monitoring-zabbix7.0-grafana13.2.2-r4.qcow2 -t monitoring:7.0 \
    --distro ubuntu --release 24.04 --default-vcpus 2 --default-memory 4G

delonix vm image push monitoring:7.0 ghcr.io/ngolacloud/delonix-vm-appliances:monitoring-7.0
```

### The run contract on a tag already published

Each recipe's `contract:` (ADR-0145 D2) rides on the manifest as
`io.delonix.appliance.*`. A build from the recipe writes it. For a tag already
published, `publish-contract.py` puts it on without uploading a blob again: a
new manifest over the same blobs, pushed to the same tag (ADR-0145 C3, B1 as
amended by ADR-0147). Under an OCI index, the keys go on the manifest the index
names, which is what `vm image pull` and `vm image ls-remote` read.

```bash
./publish-contract.py --plan plan.json        # dry run: the keys that change, the new digests
./publish-contract.py --apply plan.json       # push exactly those bytes; read each tag back
./publish-contract.py --delete-old plan.json  # delete each replaced digest, once its tag names the new one
```

The dry run reads anonymously. The other two use `GHCR_USER`/`GHCR_TOKEN`, or
the active `gh` account (`write:packages`, and `delete:packages` for the last
step). Only `io.delonix.appliance.*` keys change. Against a registry on
`127.0.0.1` it speaks plain HTTP with no token, which is how it is rehearsed
against `registry:2`.

## Credentials

Every image ships with a **known, public** password — they are in this
repository. Change them on first boot; do not expose one of these to an
untrusted network as-is.

| Product | Account | Password | Web UI (`<ip>` is the VM's address) |
|---|---|---|---|
| OPNsense | `root` | `opnsense` (vendor default) | `https://192.168.1.1/` — **LAN only**, see below |
| Proxmox VE | `root` | `delonix-admin` | `https://<ip>:8006/` |
| Proxmox Backup Server | `root` | `delonix-admin` | `https://<ip>:8007/` |
| Proxmox Mail Gateway | `root` | `delonix-admin` | `https://<ip>:8006/` |
| Proxmox Datacenter Manager | `root` | `delonix-admin` | `https://<ip>:8443/` |
| TrueNAS SCALE | `truenas_admin` | `delonix-admin` | `http://<ip>/` — API at `https://<ip>/api/v2.0` |
| Monitoring — Zabbix | `Admin` | **given at creation or generated on first boot**, the same for both: `/etc/delonix/admin-password` through cloud-init, otherwise in `/root/monitoring-admin.txt` (0600) | `http://<ip>/` |
| Monitoring — Grafana | `admin` | the same password as Zabbix's `Admin` | `http://<ip>:3000/` |
| GLPI | `glpi` | **given at creation or generated on first boot**: `/etc/delonix/admin-password` through cloud-init, otherwise in `/root/glpi-admin.txt` (0600) | `http://<ip>/` (the vendor's `tech`, `normal` and `post-only` sample accounts are switched off) |
| Wazuh | `admin` (indexer/dashboard), `wazuh` (API) | **generated on first boot** — in `/root/wazuh-passwords.txt` | `https://<ip>/` |
| Ceph (MicroCeph) | `client.admin`, a **keyring**, not a password | **generated on first boot** — in `/root/ceph-node-bundle/` (0600) | no web UI; S3 at `http://<ip>:80`, monitor at `<ip>:3300` |
| FreePBX 17 | `admin` | **given at creation or generated on first boot** — in `/root/freepbx-admin.txt` (0600); the AMI secret is regenerated too | `http://<ip>/admin/` |

The monitoring image ships no password at all. Neither the vendors' own
defaults (Zabbix's `Admin`/`zabbix`, Grafana's `admin`/`admin`) nor the shared
`delonix-admin` that earlier builds set: `monitoring-first-boot` makes the
database passwords and the login on each VM, so two VMs of the same image share
no secret. `verify-monitoring.sh` proves on two VMs that `delonix-admin`,
`zabbix` and `admin` are refused.

Every account above also works on the console. The ports are not a guess: they
are the `CASES` table of `verify-boot.sh`, which is the port each image was
proved to answer on before it was published.

**The host port is checked before a guest boots** (`free-port.sh`). QEMU's
`hostfwd=tcp::P-:G` does **not** fail when `P` is already taken: it prints
`Could not set up host forwarding rule` and carries on with no forward, so
everything after it reaches whoever already owns `P`. That cost two different
lies, both measured on 2026-12-17 on a machine where `device-sentinel` held
18080:

- `build-truenas.sh` booted anyway and spent its whole 900s installer timeout
  before failing with `InvalidStatus(404)` — the 404 was the *other* service
  answering. The cause was knowable at second zero. It now refuses a busy
  `PORT` up front and names who holds it, and it also watches QEMU's own stderr
  for the forwarding warning, which QEMU does not exit on. The number is
  **refused, never moved**: an operator who pinned `PORT` may have a firewall
  rule on it.
- `verify-boot.sh` decides an appliance serves by curling its host port, so a
  busy port owned by anything that answers is a **false OK** — a pass with no
  guest. Its port is derived, not pinned, so there it is moved to the first
  free one, and an image whose port cannot be found is a `SKIP`, not a check.

**OPNsense does not answer on the WAN, by design.** Its web UI listens on the
LAN interface (`vtnet0`, `192.168.1.1/24`) while the WAN takes DHCP, so a probe
from the WAN side is refused — that is a firewall behaving correctly, not a
broken image. It is also why `verify-boot.sh` leaves it out.

**TrueNAS was proved on :80, but `kind: Volume` provisioning talks to :443.**
The appliance's factory certificate is not verifiable from anywhere else, so
that path needs `insecureTLS: true` — or a certificate you install yourself.
See `examples/storage/volume.yaml` (the provision scenario).

The Proxmox and TrueNAS passwords are set by the answer file / RPC call, so
changing them for your own builds is an edit to `answer-*.toml` or the
`PASSWORD` environment variable of `build-truenas.sh`.

## Notes worth keeping

- **The OPNsense `vga`/`serial`/`dvd` images are NOT installed systems.** They
  boot live off the installation media. Only `nano` is pre-installed. This cost
  a build to discover.
- **OPNsense's own docs say 2 GiB is not enough.** `docs.opnsense.org/manual/virtuals.html`
  states "Minimum required RAM is 3 GB" in *General tips*, and repeats it under
  *Common Issues*: "This issue is most likely caused by a low memory setting.
  Make sure your virtual OPNsense installation has a minimum of 3 GB of RAM."
  The registered default was `2G` (below that) until 2026-09-24; it is `3G` now,
  in `images/opnsense/vm.yaml`, this file, `build-opnsense.sh`'s printed command
  and the publish workflow. Not re-validated live with the new value — the
  vendor's own troubleshooting note was reason enough to stop shipping a default
  it explicitly warns against. **Already-published images on ghcr.io still carry
  the old `2G` metadata** until the next `vm-appliances.yml` run for `opnsense`.
- **The Proxmox ISO cannot be edited in place.** `xorriso -boot_image any
  replay` dies on its hybrid GPT, and `keep` yields an image SeaBIOS will not
  boot past `Booting from DVD/CD...`. `mkiso.sh` extracts the tree and authors
  the ISO again from the source's own `-report_el_torito as_mkisofs` recipe —
  which is also why one script is correct for all four products: they differ in
  volume id AND in partition geometry (`-partition_hd_cyl` is 110 for VE, 91
  for PBS).
- **A TCP probe does not prove a server is up.** QEMU's `hostfwd` accepts the
  connection whether or not anything listens in the guest, so waiting for the
  port to open returns immediately. The TrueNAS client retries the real
  WebSocket handshake instead.
- **`modprobe: ERROR:` in a Proxmox install log is not a failure.** It is the
  kernel shrugging at absent hardware. Only `ERROR: Installation failed`,
  `Auto-installation failed` and `unable to continue` are the installer's own.

## OpenStack — the one that is not an appliance

`build-openstack.sh` sits in this directory because it is the same discipline —
pinned upstream version, vendor checksum, a guest that reports its own verdict,
a read-back before publishing — but it breaks the rule the other four keep, and
the break is the interesting part.

The other four install themselves from vendor media and configure themselves
through a web UI. **OpenStack has no such media.** It is not one program: it is
a dozen services that only become a cloud once something deploys them against
a specific host, with that host's addresses. The upstream way to do that is
[kolla-ansible](https://docs.openstack.org/kolla-ansible/), which runs the
services as containers.

So the image is split at the seam where machine-independence actually ends:

| Inside the image (this script) | Outside it (`delonix-deploy`) |
|---|---|
| Ubuntu 24.04: the published `delonix-vm-base:ubuntu-24.04`, pulled on every build | the VM, its two NICs, its LVM volume group |
| kolla-ansible pinned to one published release (PyPI) | `kolla_internal_vip_address` |
| `bootstrap-servers` already run (docker, host prep) | `network_interface` / `neutron_external_interface` |
| ~20 GiB of service container images, pre-pulled | `kolla-genpwd`, on the target |
| `/etc/delonix/openstack-image.json` | `deploy`, `prechecks`, `post-deploy` |

Three consequences worth knowing before reading the script:

- **It is imported WITHOUT `--appliance`.** It is a cloud image and it wants the
  NoCloud seed `vm create` generates; that seed is how the target's hostname and
  SSH key get in. Marking it an appliance makes `vm create` refuse `--ssh-key`
  and hand over a VM nobody can log into.
- **`verify-boot.sh` deliberately has no `openstack` case.** That script's whole
  claim is that an image *serves* a port. A freshly built image here serves
  nothing — OpenStack is pulled, not deployed. Adding a case for it would mean
  either a probe that always fails or a probe weakened until it passes, and the
  second is worse. Keystone on `:5000` is proved by the deploy role, on a host
  that has a VIP. What this script proves instead, and does prove, is read back
  out of the finished disk with `virt-cat` before it will publish.
  **`verify-openstack.sh`** proves the rest on a booted clone: the disk carries
  none of the build VM's identity (hostname, `/etc/hosts` line, machine-id,
  host keys, `globals.yml`, generated passwords); the clone makes its own; and
  kolla-ansible, the venv's dbus and docker-py, and every pulled image are there
  and tagged for the release, with nothing deployed.
- **kolla-ansible comes from PyPI, not from `stable/<release>`.** Upstream's
  quickstart installs `git+https://opendev.org/openstack/kolla-ansible@stable/…`,
  and two measured things argue against it here. A `git clone` that STALLS never
  returns, so a retry wrapper never gets its turn — this build hung 31 silent
  minutes on exactly that, console quiet and disk not growing. And the branch
  head is a dev snapshot (`22.1.1.dev5` on the day), whose content changes
  daily; that is not a pin, in a script whose whole point is that two builds a
  month apart make the same image. The published wheel carries the data files
  the build needs — checked, not assumed: `etc_examples/kolla/globals.yml`,
  `ansible/inventory/all-in-one` and `ansible/site.yml` are all in it. Every
  network step is additionally wrapped in `timeout`, because the general lesson
  is that **a stalled connection is not a failure**, and nothing that only
  handles failure will save you from one.
- **The build's `globals.yml` is moved aside, not kept.** It ships as
  `/etc/kolla/globals.yml.build` with an unroutable VIP and the build VM's
  interface names. Leaving a plausible one in place is exactly how Proxmox VE
  once published an appliance that announced the QEMU slirp address as its own.
  A generated `passwords.yml` is destroyed for the same class of reason: baked
  secrets would be shared by every cloud ever deployed from the image.

Budget: the pull is ~20 GiB, and this workspace measures 3.3 MB/s to the
mirrors. Over an hour, on a link that never gets faster by being asked twice —
which is the entire argument for paying it once, here, instead of once per
deployment.

## Monitoring — Zabbix + Grafana, pre-wired, also not an appliance

[`images/monitoring/Vmfile`](../../images/monitoring/Vmfile) → `verify-monitoring.sh`
(ADR-0147 D3). There is no vendor installer here, just the published
`delonix-vm-base:ubuntu-24.04` with pinned packages installed and wired to each
other. It keeps cloud-init, for the same reason OpenStack does — it wants the
NoCloud seed `vm create` builds, because that seed is how the target's hostname
and SSH key get in.

**"Pre-wired" is a small, precise claim, and it stops exactly where a golden
image's authority should stop:**

- The Zabbix frontend never shows its setup wizard — `zabbix.conf.php` is
  written by `monitoring-first-boot`, before nginx starts, so a VM answers
  ready-to-use on `:80`.
- Grafana already has Zabbix configured as a data source
  (`/etc/grafana/provisioning/datasources/zabbix.yaml`) the moment it boots,
  reachable on `:3000`.
- **What it does NOT decide is which remote network to monitor.** That is a
  per-deployment choice — SNMP/agent hosts added inside Zabbix, reachability
  through whatever the VM is attached to (a delonix `--net`, a
  `kind: NetworkRoute` between two networks, a VPN reached through
  `kind: Gateway`/a WireGuard overlay). None of that is new mechanism: it is
  the SDN and IaC primitives this repo already has, aimed at a VM that
  happens to run Zabbix. A "tenant picks a network and it just works"
  self-service flow is a real, separate thing to build — on top of this VM,
  in a platform that has a concept of tenant to hang it off. This engine does
  not (see `AGENTS.md`, "Identidade e fronteira do motor"), so it is not a
  `kind:` this repository can own; baking one guess of "the network" into
  every clone would also be wrong for every clone but one.

**The database passwords are made on each VM, not at build time, and never
printed** — `monitoring-first-boot` creates the `zabbix` and `grafana_ro` roles
and the database, imports the schema, and writes the passwords only into the
two files that read them (`zabbix_server.conf` and `zabbix.conf.php`, both
0640). Earlier builds made one database password per build, shared by every
clone of that build; `verify-monitoring.sh` now proves on two VMs of the same
image that their database passwords differ. The human login, the same for
Zabbix's `Admin` and Grafana's `admin`, is the one in the credentials table
above.

**Both Zabbix and Grafana packages are `apt-mark hold` at the end of the
build.** An unattended `apt upgrade` moving the server past the schema
already imported into Postgres — or Grafana past the plugin API the pinned
`alexanderzobnin-zabbix-app` build was compiled against — is exactly the
kind of drift a golden image exists to prevent; the same reasoning the golden
Kubernetes image already applies to `kubeadm`/`kubelet`/`kubectl`.

### What the monitoring image carries (revision 5: r4 plus a tenant VPN, `monitoring-vpn`)

Revision 1 was Zabbix + Grafana. Revision 2 added the layer an operator needs to
watch a whole estate — servers, network equipment and workstations — with the
data sources already provisioned and a starter dashboard already loaded.

| Component | Version | Listens on | Reachable from outside |
|---|---|---|---|
| Zabbix server + frontend (PostgreSQL) | 7.0.30-1 | `:80`, trapper `:10051` | yes |
| Grafana | 13.2.2 | `:3000` | yes |
| Alloy (syslog receiver + journal reader) | 1.19.2-1 | `:1514` tcp+udp | yes |
| goflow2 (NetFlow v5/v9, IPFIX, sFlow collector) | 2.2.6 | `:2055` udp, `:6343` udp | yes |
| Prometheus | 3.13.1 (LTS line) | `127.0.0.1:9090` | no — through Grafana |
| Alertmanager | 0.34.1 | `127.0.0.1:9093` | no |
| blackbox_exporter | 0.28.0 | `127.0.0.1:9115` | no |
| node_exporter | 1.12.1 | `127.0.0.1:9100` | no |
| Loki | 3.7.8 | `127.0.0.1:3100` | no |
| WireGuard hub (`monitoring-vpn`) | wireguard-tools, `wg0` `10.99.0.1/24` | `:51820` udp | yes, once a host is added |

#### Monitoring a tenant's external hosts over a VPN

One appliance is one tenant, so there is one WireGuard VPN and one `/24`
(`10.99.0.0/24`, hub at `.1`). Nothing about it is in the image: keys, peer list
and the agent PSK are generated on the VM the first time they are needed.

```bash
sudo monitoring-vpn add web-01 --endpoint vpn.example.com   # prints the client kit
sudo monitoring-vpn ls                                      # hosts + last handshake
sudo monitoring-vpn rm web-01
```

The kit holds the host's `wg0.conf` and the Zabbix agent lines (PSK included).
The host then appears in Zabbix by auto-registration — group `VPN hosts`,
template `Linux by Zabbix agent active`, interface = its VPN address — with no
console step. The tunnel reaches only the hub address: it does not route the
host's other traffic and does not join hosts to each other. `--endpoint` is the
address the *outside* uses to reach this VM; without it the VM's own address is
used and the command says so.

Proven on a running appliance: a host in a separate network namespace, given only
the printed kit, completed the handshake, was created in Zabbix by itself with the
template linked, and returned `agent.ping = 1`. Not proven: a real host on the
public internet through NAT, agent packages other than Ubuntu's `zabbix-agent2`,
and the `.qcow2` rebuilt as revision 5 (the helper was run on revision 4 with
`wireguard-tools` installed by hand).

Everything not in the "yes" rows is loopback-only on purpose: Grafana reaches it,
so the extra services add no external surface. It wants **4 GiB** (2 was enough
for revision 1); metrics are kept 30 days or 6 GB, logs 30 days. Loki's
anonymous usage reporting is switched off.

**Data sources, all provisioned, all proved by `verify-monitoring.sh`:**
Zabbix (API **and** a direct PostgreSQL connection), Zabbix PostgreSQL,
Prometheus (default), Loki, Alertmanager. The PostgreSQL role Grafana uses,
`grafana_ro`, is granted `SELECT` on the tables dashboards need — and **not** on
`users` or `config`, so anyone allowed to query that data source cannot read
Zabbix's password hashes. That is a check, not a claim: the verifier tries the
read and requires `permission denied`.

**Watching something is dropping a file, not editing a config.** Prometheus
re-reads `/etc/prometheus/targets/` without a restart:

```yaml
# /etc/prometheus/targets/icmp-office.yml  -- ping
- targets: ['10.10.0.1', '10.10.0.2']
  labels: {site: office}
# http-*.yml  -> http_2xx probes      tcp-*.yml -> tcp_connect probes
# node-*.yml  -> a node_exporter to scrape (host:9100)
```

The image ships with real self-probes (ICMP, HTTP, TCP against itself) so a
fresh boot shows data instead of an empty dashboard. **Logs** arrive by pointing
`rsyslog`, a switch or a firewall at `<this-vm>:1514` (RFC 5424, TCP or UDP);
they land in Loki labelled `job=syslog` plus `host`, `app` and `severity` taken
from the message header. The VM's own journal is read as `job=journal`. Which
hosts to watch, and how they reach this VM (a `--net`, a `kind: NetworkRoute`, a
tunnel), stays the operator's decision — see the section above.

**Alertmanager is deliberately inert.** It receives alerts (a target down for two
minutes, a failed probe, a disk predicted to fill within 24 h) and Grafana shows
them, but it ships no receiver: a guessed webhook or e-mail address would either
notify a stranger or drop pages silently. Add your own receiver in
`/etc/alertmanager/alertmanager.yml`.

**What `verify-monitoring.sh` measured that a green boot would not have:** the
Alloy journal source overwrote the `job` label the README promised (a query
written from this document matched nothing), and the first version of its own
Loki check grepped for the word `values`, which is in the schema of an empty
answer too — a check that could not fail. Both are fixed; the syslog check now
sends a real message over each transport and requires it back with its labels.
On the image rebuilt as a `Vmfile` (2026-12-17) it found three more: a duplicated
heredoc terminator that stopped the first boot; every copied file still owned by
the builder's uid 1000, so sudo ignored the `delonix` sudoers file; and, in the
verifier itself, a VM booted with no NoCloud seed at all, which never gets a
network address (every `vm create` gives one). It then gave 40 OK and 0 failed
across both VMs and VM b's second boot.

**NetFlow, IPFIX and sFlow (revision 3).** Point a router, switch or firewall's
flow export at `<this-vm>:2055` (NetFlow v5/v9 **and** IPFIX) or `:6343` (sFlow).
Records land in Loki as `job=netflow`; the dashboard ranks the top sources by
bytes over five minutes. Two things worth knowing before you trust the numbers:

- **IPFIX goes to 2055, not to its registered port 4739.** goflow2 panics at
  start-up with two `netflow://` listeners (measured — each registers the same
  HTTP handler), and one listener already decodes all three versions. Most
  exporters let you choose the port.
- **`goflow2_flow_traffic_bytes_total` is not traffic.** It counts the size of the
  *export packets* (216 bytes for three v5 datagrams). It is the collector's
  telemetry and feeds the "active exporters" panel; the volume of traffic is the
  `bytes` field of each record, which is what the top-talkers panel sums.

Only the exporter and the protocol become Loki labels — addresses stay inside the
JSON and are read with `| json`, because a label per address would create a
stream per host. That is also the honest limit of this design: **Loki is not a
flow database.** It comfortably serves dozens of exporters; at thousands of flows
per second the right tool is a columnar store such as Akvorado (AGPL, ClickHouse),
which belongs in an image of its own. What was proved with real packets is NetFlow
v5 only; v9, IPFIX and sFlow are decoded by the same collector upstream but were
not exercised here.

## Carbonio CE — the mail image, and why it is not Zimbra

[`images/carbonio/Vmfile`](../../images/carbonio/Vmfile) → `verify-carbonio.sh` (ADR-0147 D3). It
builds, on the published `delonix-vm-base:ubuntu-24.04`, the open-source mail and collaboration server that
Zextras maintains as the successor of Zimbra OSE. It replaces the Zimbra image
that was asked for, for three facts found while researching it: Zimbra OSE has no
official binary for Ubuntu 24.04 (the only one is a third party's, behind a
registration form, and beta on that release); the OSE line is described by Zextras
as ended in 2023; and its binary EULA governs redistribution, which could not be
confirmed as allowing a public registry. Carbonio CE is AGPL, has an official
signed repository for Ubuntu 24.04, and its packages can be pinned.

**It is deliberately PRE-bootstrap.** `carbonio-bootstrap` asks for the machine's
FQDN, address, mail domain and admin password — none of which exist at build time.
What is baked in is everything machine-independent: the 37 packages the vendor's
manual-installation guide names, each **pinned to the exact version the repository
served and held** so an unattended upgrade cannot move one past the schema its
database bootstrap expects; PostgreSQL 16; and the repository, whose signing key
is checked against the fingerprint the vendor documents rather than trusted
because a keyserver returned it.

**Two deliberate departures from the vendor's guide, both about PostgreSQL:**

- The guide sets `listen_addresses='*'` and a `host all all 0.0.0.0/0 md5` line
  for a **superuser** role. That is needed only when Carbonio is split across
  servers; a single-server install talks to `127.0.0.1`, so here PostgreSQL stays
  on loopback and `verify-carbonio.sh` fails if the world-open line appears.
- The guide has you type a database password. `carbonio-prepare-db` generates one
  per installation, keeps it in `/root/.carbonio-db-password` (mode 0600), and is
  safe to run twice. It is never in the image.

**To finish the installation on the target, one command:**

```bash
sudo carbonio-finish-install --fqdn mail.example.com      # [--ip A.B.C.D] [--admin-password P]
```

It sets the identity, prepares the database, runs `carbonio-bootstrap`
unattended from a config file, sets up service-discover, creates the sidecar
tokens, initialises the four service schemas, enables the video server, restarts
the proxy on its final configuration, and **logs in as the admin over HTTPS before
it says it is done**. Passwords you do not give are generated and saved 0600 under
`/root` (`.carbonio-admin-password`, `.carbonio-cluster-password`); the admin
account is `zextras@<domain>`. It takes about 8 minutes and is safe to run twice
(the second run reports it is already finished; `--force` overrides).

The order is not the vendor guide's order, and the difference is the reason the
helper exists. Each of these was hit on a real VM before it was written down:

- `carbonio-bootstrap` starts every service and **blocks waiting for
  service-discover**, which cannot start until `service-discover setup` has run —
  but that command **refuses until bootstrap has written the LDAP configuration**.
  So the two run side by side: bootstrap in the background, the setup as soon as
  LDAP is listening.
- The five `carbonio-*-db-bootstrap` commands must run **after** the first
  `pending-setups` pass. Before it there is no Consul token, and they print
  "empty string is not a valid password, clearing password" and carry on — an
  empty database password, with exit status 0.
- The video server must be running before its pending-setup, which prints
  `Error! No key exists` and then succeeds; that line is informational, not a
  failure.
- The proxy that started before the pending setups is up but **not listening on
  443**; it needs a restart on the final configuration.

The steps by hand, for reading or for a split install (the address is an example):

```bash
hostnamectl set-hostname mail.example.com
echo -e "127.0.0.1 localhost\n172.16.0.10 mail.example.com mail" > /etc/hosts
carbonio-prepare-db
carbonio-bootstrap &                                  # blocks on services until:
service-discover setup --first-instance --password P 172.16.0.10   # needs a tty
SETUP_CONSUL_TOKEN=$(service-discover bootstrap-token --password P) pending-setups -a
for s in files tasks preview ws-collaboration message-dispatcher; do
  PGPASSWORD=$(cat /root/.carbonio-db-password) carbonio-$s-db-bootstrap carbonio_adm 127.0.0.1
done
systemctl enable --now carbonio-videoserver.service   # then set nat_1_1_mapping in /etc/janus/janus.jcfg
SETUP_CONSUL_TOKEN=... pending-setups -a              # second pass
systemctl restart carbonio-nginx
```

The vendor asks for **4 cores, 16 GiB of RAM and 50 GB of disk** as a minimum, and
DNS records (A and MX) for the mail domain. Ports to open: 25, 80, 110, 143, 443,
465, 587, 993, 995, 6071, 5222, and UDP 20000-40000 for the video server. About 22
Carbonio services start at boot on the unbootstrapped image, which is normal for
the vendor's own install and is why a 4 GiB test VM cannot carry them.

**What `verify-carbonio.sh` proves, and what it cannot.** It boots the image and
checks, from inside the guest: all 37 packages at their pinned versions and held;
PostgreSQL on loopback only; the helper creating a working role with a 0600
password file and changing nothing on a second run; and — read from the disk
*before* boot, because cloud-init renames the guest by then — that the image does
not carry the build VM's hostname. That last check exists because the first
version of it could not fail: it passed against an image that still said
`carbonio-build`. On the image rebuilt as a `Vmfile` (2026-12-16) it gave 58 OK
and 0 failed. **It does not prove that `carbonio-bootstrap` completes, that
mail flows, or that the web client and admin panel work.** Those need a real
deployment with an FQDN and 16 GiB, and the verifier prints that instead of a
bare "passed".

## GLPI 11 + GLPI Agent + GRC Manager — asset inventory, ITSM and risk/compliance, also not an appliance

[`images/glpi/Vmfile`](../../images/glpi/Vmfile) → `verify-glpi.sh` (ADR-0147 D3). The
Vmfile starts `FROM ubuntu:24.04`, the published `delonix-vm-base:ubuntu-24.04`,
and adds GLPI's packages and files; no floor is built for it. Everything that
needs the database runs on each VM's first boot, in `glpi-first-boot`
(ADR-0138 A2): the database and its password, GLPI's schema and its encryption
key, the admin login, the GRC Manager plugin and the Lei n.º 9/26 import.

| Component | Version | Listens on |
|---|---|---|
| GLPI (release tarball, sha256 checked against GitHub's digest) | 11.0.9 | `:80` (nginx, document root `public/`) |
| GLPI Agent (`.deb`, sha256 checked, on hold) | 1.19 | status page on `127.0.0.1:62354` only |
| GRC Manager plugin (release ZIP, sha256 checked against GitHub's digest; installed and active) | 2.110.0 | inside GLPI, menu *GRC & Conformité*; NIS2 Portugal (DL 125/2025) and Angola's Lei n.º 9/26 on; its public pages answer 404 until enabled |
| MariaDB, PHP-FPM 8.3, cron | Ubuntu 24.04 | MariaDB on loopback only |

GLPI's scheduled tasks run from `/etc/cron.d/glpi`. The agent is pointed at the
local GLPI and native inventory is switched on, so a fresh VM appears in
*Assets → Computers* by itself. To inventory other machines, install the agent
there with `server = http://<this-vm>/front/inventory.php`.

**GRC Manager** ([parime/glpi-iso27001-management](https://github.com/parime/glpi-iso27001-management),
GPL-3.0) adds a risk register with a probability × impact matrix linked to GLPI's
assets, the ISO/IEC 27001:2022 Statement of Applicability, audits and corrective
actions, and the regulatory registers (NIS2, GDPR and others). It is installed
by the `glpi` user, so that account has the plugin's rights. What the image
switches on, and what it leaves to the operator:
- **NIS2 and its Portuguese implementation (DL 125/2025, CNCS Regulation
  756/2026) are on**, next to the frameworks a fresh install has on (ISO/IEC
  27001 among them). The other optional frameworks (DORA, ISO 27701, PCI DSS
  and the rest) stay off, as on a fresh install; the *Frameworks* tab of the
  plugin's configuration changes any of them;
- **Angola's Lei n.º 9/26 (Lei da Cibersegurança) is on**, as a custom framework
  named *Angola – Lei n.º 9/26*. There is no NIS2 in Angola and the plugin has no
  Angolan framework, so the image brings its own:
  [`grc-ao-lei-9-26.csv`](../../images/glpi/grc-ao-lei-9-26.csv), one requirement per
  obligation, grouped by the kind of entity the law names (critical
  infrastructure, essential, digital, data centre, cloud, cybersecurity and
  electronic communications providers), with the article as the code. Each
  description is the law's own text, cut out of the published text by
  article, number and alínea, not retyped; the short titles and the Annex A
  mapping are ours and indicative. Requirements that do not apply to an
  organisation's kind are marked *not applicable* in the register. Only the
  text in the Diário da República is authentic. The first boot validates the
  CSV with the plugin's own reader (an unknown Annex A code or a duplicate code
  fails it, and nginx then stays down) and imports it as the plugin's import
  screen does;
- each entity's NIS2 category (essential, important, or public entity of group
  A or B) is **not** set: it is the operator's legal classification. The
  entity's DL 125/2025 register is created when its category is saved; the
  plugin's own guide is `plugins/grcmanager/docs/tutorial/en/0720-nis2-portugal.md`;
- the session-less public pages (trust center, supplier portal and report,
  whistleblowing, MCP endpoint) answer 404 until an administrator enables them.

Third-party content: the plugin ships the titles of the CIS Critical Security
Controls v8 under CC BY-NC-ND 4.0, which its README says is not covered by its
GPL and may not be reused for commercial purposes. It also ships only the
references and short titles of ISO/IEC 27001 Annex A, not the standard's text.

What each VM gets of its own. The database password, GLPI's encryption key
(`config/glpicrypt.key`) and the admin password are made on the VM's **first
boot**, so no two VMs from one image share them. The admin password is the one
the VM's creator wrote to `/etc/delonix/admin-password` (cloud-init
`write_files`, today through `vm create --user-data`; the appliance verb of
ADR-0144 will do it for you, ADR-0146), which is then deleted,
or else one generated on the VM and kept in `/root/glpi-admin.txt` (0600). The
installer's other three sample accounts are inactive. nginx starts only after
the first boot has succeeded, so GLPI's web installer is never reachable.

`verify-glpi.sh` reads the disk before booting it (no database, no
`config_db.php`), then boots it twice, as VM *a* with a password given through
cloud-init and as VM *b* with none, and proves on each: the first boot finished;
the schema is 11.0.9; the login page answers; `config/config_db.php` is **not**
served; the database is loopback-only; GLPI's own `system:check_requirements`
passes; *a* logs in with the given password and the file is gone, *b* with the
one in `/root/glpi-admin.txt` (0600); `glpi/delonix-admin` and `glpi/glpi` are
refused; the two VMs' database passwords differ; the agent is 1.19 and held; GRC Manager's files
and its row in GLPI are 2.110.0 and active, its risk register redirects to the
login (302), NIS2 and DL 125/2025 are on while DORA stays off, the Lei n.º 9/26
framework is there with every row of the CSV and is on, and its five public
pages answer 404; and — the point of shipping the agent — the machine inventoried
itself into its own GLPI (1 computer).
It also caught two defects in the first build that a green run would have hidden:
the inventory switch was set under the wrong name (`enable_inventory`; the real
one is `enabled_inventory`), which made GLPI answer the agent with 403, and the
image still carried the build VM's hostname.
The image published on 2026-12-16 had a third, which it did not check: every file
the `Vmfile` copied belonged to the builder's uid 1000, so sudo ignored the
`delonix` user's sudoers file (`is owned by uid 1000, should be 0`) and the
`/etc/cron.d/glpi` file was not root's. It now checks that both are root's; the
rebuild of 2026-12-17 gave 78 OK and 0 failed.

**Not proven:** the web UI in a browser, LDAP or mail-collector integrations, a
second machine reporting to this GLPI, and upgrades from a database created by
another GLPI version.

## Wazuh 4.14.11 — SIEM/XDR, also not an appliance

[`images/wazuh/Vmfile`](../../images/wazuh/Vmfile) → `verify-wazuh.sh` (ADR-0147 D3), on the
published `delonix-vm-base:ubuntu-24.04`. Manager, indexer, dashboard and filebeat
on a single VM, all at 4.14.11-1 (filebeat 7.10.2-2), pinned and on *hold*. The
repository's signing key must match the documented fingerprint, and each of the
vendor's auxiliary artefacts is verified by sha256.

**This image carries no secret, and that is the difference that matters.** The
Wazuh installer creates a private CA and default logins; an image that brought
them along would give every clone the same CA and the same admin password — in a
security product, the worst possible default. `wazuh-first-boot` (a `oneshot`
unit) generates, on the VM itself, at first boot: the CA and the certificates,
the `authd` TLS pair, the passwords (the vendor's tool; they land in
`/root/wazuh-passwords.txt`, mode 600) and the agent-enrolment password
(`/root/wazuh-agent-enrolment-password`). It takes a few minutes.

| Port | Service | Exposure |
|---|---|---|
| 443 | dashboard | network |
| 1514 | agent events | network |
| 1515 | agent enrolment (with a password) | network |
| 55000 | manager API | network |
| 9200 | indexer | **loopback only** |

Requirements: 4 vCPU and 8 GiB (the indexer's *heap* is pinned to 2 GiB).

`verify-wazuh.sh` (24 checks) proves, against the disk BEFORE boot, that the
image carries no certificates, passwords or `authd.pass`; and, after first boot,
that the four services are active, that the indexer listens only on loopback,
that `admin/admin` and `wazuh/wazuh` are refused and the generated passwords
accepted, that enrolling an agent with the wrong password is refused, and — the
point of a SIEM — that a failed-authentication event becomes an alert in the
indexer. It caught three defects in the first version: the password tool only
accepts `-au/-ap` together with `-A` (otherwise it prints the help and the first
boot fails), the manager does not start without the `authd` TLS pair, and a
loopback check that did not recognise `[::ffff:127.0.0.1]`.
On the image rebuilt as a `Vmfile` (2026-12-17) it also checks that the
`delonix` sudoers file is root's (the copied files had kept the builder's uid
1000), and gave 24 OK and 0 failed.

**Not proven:** a real agent enrolling and reporting, the browser interface, the
vulnerability feeds (they need the internet) and cluster mode. The certificates
are issued for `127.0.0.1`: for agents on other machines to verify the dashboard
or the manager by name, they must be regenerated with the real address.

## Ceph 19.2.3 (MicroCeph) — object storage for `backend: cephRgw`

`images/ceph/Vmfile` → `verify-ceph.sh`. A one-host Ceph cluster with RGW, the
S3 service, on the published `delonix-vm-base:ubuntu-24.04` (ADR-0147 D3). It is
not a builder in this directory: only its check lives here.

**Why this image exists, and why it is not optional.** `kind: Bucket` with
`backend: cephRgw` provisions S3 identities and buckets through
`radosgw-admin` (ADR-0081). That tool needs a cluster. Without one, the
backend's whole path is unreachable, and the only Bucket a node could serve was
`backend: external` — someone else's S3. This is the cluster, and it hands out
the `/etc/ceph` the node needs to drive it.

**Why MicroCeph and not cephadm.** ADR-0081 built the entire Ceph provider —
RBD, CephFS, RADOS and RGW — against a one-node MicroCeph, and
`reports/ceph-live/cluster-access.md` records what was proven against it. The
pinned revision is the release that evidence covers. cephadm would pull a
~1.3 GiB container image and run the cluster under podman inside the VM; the
snap is one squashfs and the daemons are systemd units.

**The snap is installed on the VM, not in the image, and that is measured, not
preferred.** A Vmfile's `RUN` and `INSTALL` are executed by `virt-customize`
against the mounted filesystem, with no systemd running; a strict snap needs a
seeded snapd and a mounted squashfs, and both need PID 1. So the image carries
`snapd` and the unconfined `ceph-common` tools, and `ceph-first-boot` installs
MicroCeph **by revision**. The cost is stated rather than hidden: **a VM from
this image needs the snap store on its first boot.** Carrying the 123.5 MiB snap
offline would need the snap-revision assertion, which the public store does not
serve by digest (HTTP 404, measured 2026-12-16); without it the install would be
`--dangerous`, which drops the snap's identity and defeats the pin.

**This image carries no cluster, and that is the difference that matters.** A
cluster's identity is its fsid, its monitor keyring and its `client.admin` key.
An image that brought them along would give every clone the same cluster and the
same administrative key. `ceph-first-boot` (a `oneshot` unit) makes the cluster
on the VM itself, adds the OSDs, enables RGW, waits for the cluster to be
usable, and leaves `/root/ceph-node-bundle/` (`ceph.conf` plus the admin
keyring, mode 600) for the node that will drive it.

| Port | Service | Exposure |
|---|---|---|
| 80 | RGW — the S3 endpoint | network |
| 3300 | monitor (msgr2) | network |
| 6789 | monitor (msgr1) | network |

Requirements: 4 vCPU, 8 GiB and a 60 GiB disk — by default the OSDs are three
8 GiB **loop files** on the VM's root filesystem.

### The four things that broke the cluster this was proven against

`reports/ceph-live/cluster-access.md` lists four failures that had to be
re-applied by hand after every host reboot. Each is handled in the recipe rather
than left to the operator:

| Measured failure | What the recipe does |
|---|---|
| the monitor could not bind when the host's address churned (`errno 99`) | the bootstrap address is pinned and re-anchored on `lo` as a `/32` at every boot, by `ceph-mon-address.service` |
| the monitor died before reading centralized config, on a filesystem ~94% full | free space is **checked before** bootstrap, and the first boot refuses with the two numbers rather than bootstrap into it |
| a snap auto-refresh tore the cluster down mid-bootstrap | installed by revision, and refreshes are held **before the cluster exists** |
| services were down after a reboot | `ceph health` and the S3 endpoint are both **waited on**, not assumed |

Anchoring the address keeps the monitor able to *bind*; it does not make a
changed address reachable. A storage appliance wants a reservation or a static
address, and the first boot's summary says so.

### What `verify-ceph.sh` proves

It reads the pins out of `images/ceph/Vmfile` and `images/ceph/defaults`, so no
version is written twice.

Against the disk BEFORE boot: that the image carries no `ceph.conf`, no admin
keyring (in either `/etc/ceph` or the snap's tree), no `cluster.json` and no node
bundle; that it DOES carry its own record, the unconfined tools, the first-boot
script, its unit and the defaults; and that it carries no microceph snap, which
is what the recipe says.

After first boot: that the first boot installed the pinned revision, that
refreshes are held, the Ceph release of the unconfined apt tools, the monitor
anchored on `lo` with its unit enabled, the cluster healthy with its OSDs up and
in, the recorded fsid matching the cluster's, and `/etc/ceph` laid down with the
keyring at mode 600.

Then the claim the script exists for — the exact path the backend takes:
`radosgw-admin` authenticates from `/etc/ceph` and creates an S3 identity, that
identity creates a bucket, stores an object and reads the same bytes back, and
`radosgw-admin` sees the bucket with that identity as its owner. `boto3` is
installed **by the check**: the image ships no S3 client, because the engine is
the client.

**Not proven:** durability — the OSDs are loop files on one host, so no replica
survives a disk this cluster does not have. Nor multi-node clustering, nor
RBD/CephFS (ADR-0081 covers those), nor a delonix node driving the cluster from
outside the VM, which needs the bundle copied onto that node.

## TrueNAS SCALE — the data pool `kind: Volume` needs

`build-truenas.sh` installs the OS and stops there, which is right: a ZFS data
pool lives on a data disk, and the image is one disk, the boot disk. So a fresh
appliance has **no pool at all** — and `crates/providers/delonix-provider-truenas`
writes datasets under one. Until 2026-12-18 nothing in this repo created it, so
that crate's live test (`tests/live.rs`, which asks for a pool named `tank`)
could only ever be listed as `ignored`.

```bash
# boot the image with a data disk, create `tank`, prove it
./verify-truenas.sh                        # finds the image in $PWD or the engine's store
DELONIX_LIVE_TEST=1 ./verify-truenas.sh    # and run the provider's live test against it

# or against an appliance already running somewhere
TRUENAS_PASSWORD=... ./truenas_pool.py https://10.0.0.5 tank DLX-DATA-0001
```

### Measured on TrueNAS SCALE 25.10.5, 2026-12-18

- **`/api/v2.0` is alive in 25.10**, and answers `401` before credentials. That
  matters beyond the pool: the provider crate speaks that same REST API, so had
  it been removed in this release the live test would fail with or without a
  pool. It was not.
- **`/disk/get_unused` is gone** (HTTP 404). `/disk` is not, so candidate disks
  are filtered client-side.
- **The API comes up ~90–210s after power-on** — four runs on this host, the
  spread tracking how busy it was. The web UI answers on :80 at around ~100s, so
  a check that waits for :80 and then calls the API is racing.
- **Creating the pool takes ~15s** on one 8 GiB virtio disk, reported as a
  middleware job, and yields `tank` `ONLINE`, healthy, 8 053 063 680 bytes,
  mounted at `/mnt/tank`.
- **`pool.create` refuses disks with duplicate serials**, and two plain
  `-drive if=virtio` disks both report none:

  ```text
  [EINVAL] pool_create.topology: Disks have duplicate serial numbers: None (vda, vdb)
  ```

  There is an `allow_duplicate_serials` override. **We do not use it**: that
  guard is how the NAS stops you striping across one physical disk it saw
  twice. `verify-truenas.sh` stamps real serials instead
  (`-device virtio-blk-pci,serial=DLX-DATA-0001`), measured to satisfy the guard
  with it still armed, and `truenas_pool.py` then selects the data disk **by
  serial** — never by device name, which depends on enumeration order.
- **The boot disk is excluded by the NAS's own answer** (`/boot/get_disks`),
  not by assuming it is called `vda`. `verify-truenas.sh` proves that refusal
  fires rather than trusting it.
- **This appliance writes nothing to the serial port** — the install leaves the
  console on tty0 — so `truenas-verify-serial.log` is empty by design and a
  failure is diagnosed from the API. `verify-boot.sh` prints "Last serial" on
  failure, which for this product will always be blank.

### What the run proves

`DELONIX_LIVE_TEST=1 ./verify-truenas.sh` on 2026-12-18: **11 ok, 0 failed**.
In order — the appliance serves its API; the API authenticates and names its
version; the published image carries no data pool; the NAS sees both disks with
the serials we stamped; the helper refuses the boot disk, and that refusal
creates nothing; the helper creates `tank`; `tank` is ONLINE and healthy, and
mounted at `/mnt/tank`; a second run finds it instead of building another; and
`delonix-provider-truenas`'s live test passes against it — the first time that
test has had a target to run against, having only ever been listed as `ignored`.

### What is still not proven

The pool is one disk, so it has **no redundancy**: it is a test target, not a
shape to put data on. Nothing here exercises replacing a failed disk, scrub,
snapshots or replication. And `kind: Volume` end to end — a Pod mounting an NFS
share this provider created — is still only exercised by the provider's own
live test, not by the engine driving a manifest.
