# Ceph object storage (MicroCeph) — build a qcow2 image

This folder builds a **one-host Ceph cluster with RGW**, the S3 service, on Ubuntu 24.04. It is a Vmfile on top of the published base, and its first boot makes the cluster.

It exists for the node-side half of `kind: Bucket` with `backend: cephRgw`. That backend provisions S3 identities and buckets with `radosgw-admin` (ADR-0081), which needs a cluster to talk to; this image is that cluster, and it hands out the `/etc/ceph` a delonix node needs to drive it.

It still runs cloud-init, so `vm create --ssh-key/--hostname/--user-data` work — and `--user-data` is how the OSD layout and the monitor's address are stated (section 5).

```
images/ceph/
├── vm.yaml                  the recipe: the tag, the Vmfile, the network
├── Vmfile                   FROM ubuntu:24.04, the packages, the pins
├── ceph-first-boot          installs MicroCeph and makes the cluster, on the VM
├── ceph-first-boot.service  the oneshot unit that runs it
├── defaults                 the OSD layout and the monitor's address
├── 90-delonix               (sudoers drop-in: passwordless sudo for that user)
└── README.md                this file
```

The check that proves it serves lives in
[`scripts/appliances/verify-ceph.sh`](../../scripts/appliances/verify-ceph.sh),
with the other appliance checks. It reads the pinned versions out of the
`Vmfile` and `defaults`, so there is one copy of each.

## 1. What you need

- `qemu-system-x86_64` with **KVM**, `qemu-img`, `cloud-localds` or `xorriso`, `curl`
- ~6 GiB of RAM and 4 vCPUs for the build
- disk. `SIZE 60G` is the **virtual** disk; the built image measured
  **278.8 MiB** on 2026-12-17. What the running cluster then occupies on the
  host is the OSDs: `CEPH_OSD_LOOP_COUNT × CEPH_OSD_LOOP_SIZE_GB`, 3 × 8 GiB
  by default, so leave **~30 GiB free** for a default cluster. Lower both in
  `defaults` for a smaller one; the first boot refuses before bootstrap when
  `/var` cannot hold them, rather than filling the disk and failing halfway.
- network, for the Ubuntu archive during the build

The build measured **6m59s** on 2026-12-17: 27.9s preparing the disk, 5m59s for
the 23 steps inside the guest, 18.9s compacting.

The base is the published `delonix-vm-base:ubuntu-24.04`, pulled once and never
rebuilt for this image (ADR-0147 D3). No floor is built here.

## 2. Build it

From the repository root:

```bash
delonix vm image build -f images/ceph/vm.yaml
```

**Note.** The cluster is made on the **first boot of each VM**, not in this
image. A cluster's identity is its fsid, its monitor keyring and its
`client.admin` key; an image carrying them would hand every clone the same
cluster and the same administrative key.

### A VM from this image needs the snap store on its first boot

MicroCeph is a snap, and a Vmfile's `RUN` and `INSTALL` are executed by
`virt-customize` against the mounted filesystem, with **no systemd running**.
snapd cannot install a snap there: a strict snap needs a seeded snapd and a
mounted squashfs, and both need PID 1. So the image carries `snapd` and the
unconfined `ceph-common` tools, and `ceph-first-boot` installs MicroCeph —
**by revision**, so the channel's moving head cannot change what lands.

Carrying the 123.5 MiB snap inside the image would remove that dependency. It
is not done here: installing it offline needs the snap-revision assertion,
which the public store does not serve by digest (measured on 2026-12-16: HTTP
404). Without it the install would have to be `--dangerous`, which drops the
snap's identity and defeats the pin.

### The pins

| What | Value | Where it is read from |
|---|---|---|
| MicroCeph | revision **2136**, `squid/stable`, `19.2.3+snapc58b401554`, released 2026-10-30 | `api.snapcraft.io`, 2026-12-16 |
| Ceph | **19.2.3** | the release ADR-0081's live evidence covers (`reports/ceph-live/cluster-access.md`) |
| `ceph-common` | `19.2.3-0ubuntu0.24.04.3`, noble-updates | the Ubuntu archive, 2026-12-16 |

`tentacle/stable` (revision 1904, Ceph 20.2.1) is newer and is **not** what that
evidence covers.

The build **fails** if the archive's `ceph-common` is not 19.2.3: the node's
tools and the cluster must be the same release, and `19.2.6` was already in
`noble-proposed` on that date. The failure says what to do.

## 3. Check the result

```bash
delonix vm image ls
delonix vm image describe ceph-19.2.3
```

## 4. Prove it serves something

Booting is not serving, and a cluster that is `HEALTH_OK` is still not an S3
service. The check boots a clone, waits for the bootstrap, and then walks the
exact path the backend takes — `radosgw-admin` creates an S3 identity, and that
identity creates a bucket, stores an object and reads it back:

```bash
./scripts/appliances/verify-ceph.sh
```

It ran against this image on 2026-12-17 and reported **33 ok, 0 failed**: 13
read off the disk before boot and 20 inside the booted guest, ending in the
four that are the point —

```
CEPH-VERIFY OK   radosgw-admin authenticates from /etc/ceph (the provider's own call)
CEPH-VERIFY OK   radosgw-admin creates an S3 identity with a key pair
CEPH-VERIFY OK   that identity creates a bucket, stores an object and reads it back
CEPH-VERIFY OK   radosgw-admin sees the bucket the S3 client made
CEPH-VERIFY OK   the bucket's owner is the identity radosgw-admin created
```

The run took 313s of guest time, from power-on to the guest powering itself off.

### The engine's own stage

Everything above measures the **image**. Handing the check a binary adds a stage
that measures **delonix**, driving this cluster through one `kind: Bucket`
document:

```bash
DELONIX_BIN=./target/debug/delonix ./scripts/appliances/verify-ceph.sh
```

It runs *inside* the guest on purpose. `backend: cephRgw` shells out to
`radosgw-admin` on the node it runs on, so that node has to be a Ceph node; the
guest already is one, and it is the disposable host. Copying `/etc/ceph` out to
a workstation instead would make a laptop a Ceph admin node.

Applying the document is only half of it. What it then reads back comes from the
**gateway**, not from the engine's own record — a record only proves the engine
agrees with itself. The generated Secret is checked twice over: that it carries
both keys (asked of the redacted form, so nothing secret is produced for that
question), and that its values are rejected as `<redacted>` without `--reveal`.
The values themselves are then used, never printed: they go from a pipe into the
probe's environment, and the serial console only ever sees the verdict. A key in
a serial log is a key in a file.

Without `DELONIX_BIN` the stage prints `CEPH-VERIFY SKIP` and the rest runs, so
CI, which has no binary at that point, still checks the image.

It ran on 2026-12-17 and reported **43 ok, 0 failed** — the 33 above plus these
ten, which are the engine's:

```
CEPH-VERIFY OK   the engine accepts the Bucket document under --strict
CEPH-VERIFY OK   stack apply of backend: cephRgw succeeds
CEPH-VERIFY OK   the engine provisioned the S3 identity the manifest named
CEPH-VERIFY OK   the engine created the bucket the manifest named, over S3
CEPH-VERIFY OK   that bucket's owner is the uid the manifest named
CEPH-VERIFY OK   the quota the manifest declared is on the gateway
CEPH-VERIFY OK   the engine wrote the generated Secret, with both keys
CEPH-VERIFY OK   that Secret's values are not the ones it prints without --reveal
CEPH-VERIFY OK   the keys in that Secret store and read an object in that bucket
CEPH-VERIFY OK   a second apply is idempotent
```

The document was one `kind: Bucket`, `backend: cephRgw`, uid `odoo`, bucket
`odoo-filestore`, with a `10G`/`100000` quota.

The first run of this stage reported three failures against an engine that was
doing its job: the checks assumed `secret inspect -o json` returned an object
(it returns a list) and hardcoded the redaction marker as `<redacted>` (it is
six bullets). Both are now read rather than assumed — the entry is found by
name, and redaction is proven by showing the redacted values are **not** the
revealed ones, which cannot go stale when the marker changes.

What it does **not** prove is printed at the end of its own output: durability
(the OSDs are loop files on one host), multi-node clustering, RBD and CephFS
(ADR-0081 covers those), and a delonix node driving this cluster from outside
the VM, which needs the bundle of §6 copied to that node.

## 5. Boot a VM from it

```bash
delonix vm create ceph1 --disk ceph-19.2.3 --wait
```

The first boot takes a few minutes: it installs MicroCeph from the snap store,
bootstraps the cluster, adds the OSDs, enables RGW and waits for the cluster to
be usable. **It needs the network** (see section 2). Watch it with
`delonix vm console ceph1`; it ends in a `DELONIX-CEPH-FIRSTBOOT-OK` summary
naming the fsid, the monitor and the S3 endpoint.

### Give it a stable address

**The monitor owns the address it was bootstrapped on for the life of the
cluster.** A new DHCP lease does not move it, and clients would keep asking the
old address. Give the VM a reservation or a static address. The image anchors
the bootstrap address on the loopback as a `/32` at every boot, which keeps the
monitor able to *bind* — that is the `errno 99` failure recorded in
`reports/ceph-live/cluster-access.md`; it does not make a changed address
reachable from outside.

### The OSD layout

By default the cluster's OSDs are **three 8 GiB loop files** on the VM's root
filesystem. That is a demonstration cluster: no replica survives a disk this VM
does not have. Give it real devices with cloud-init:

```yaml
#cloud-config
write_files:
  - path: /etc/delonix/ceph/defaults
    content: |
      CEPH_OSD_DEVICES="/dev/vdb /dev/vdc /dev/vdd"
      CEPH_MON_IP="10.0.0.20"
      CEPH_RGW_PORT=80
```

`CEPH_OSD_DEVICES` are **wiped** when they are added. When it is set, no loop
file is created.

## 6. Wire a delonix node to it

The first boot leaves `/root/ceph-node-bundle/` on the VM: `ceph.conf`, the
`client.admin` keyring (mode 600) and a README with these steps. On the node
that will run the Bucket:

```bash
sudo apt-get install -y ceph-common
sudo install -d -m 0755 /etc/ceph
sudo install -m 0644 ceph.conf                 /etc/ceph/ceph.conf
sudo install -m 0600 ceph.client.admin.keyring /etc/ceph/ceph.client.admin.keyring
radosgw-admin user list        # proves the node can drive this cluster
```

Then the Bucket itself — the backend makes the S3 identity, so no credential is
written here:

```yaml
apiVersion: storage.delonix.io/v1beta1
kind: Bucket
metadata:
  name: odoo-filestore
spec:
  backend: cephRgw
  bucket: odoo-filestore
```

That keyring is full administrative access to every pool, every CephFS and
every S3 identity in the cluster. Move it as a secret, and do not leave it in a
manifest.

## 7. Another release

The pin lives in two places that have to agree, both in the `Vmfile`: the
`--revision` the first boot installs and the `ceph_release` the record names.
Moving to Tentacle means changing both, and re-measuring that the archive's
`ceph-common` is that release.

## 8. Publish it

```bash
delonix vm image push ceph-19.2.3 ghcr.io/ngolacloud/delonix-vm-appliances:<tag>
```

## Troubleshooting

- **`ceph-common is 19.2.6, the pinned MicroCeph carries 19.2.3`** — the Ubuntu
  archive moved past the snap. Either move the snap pin (section 7), or install
  `ceph-common=<the apt version of 19.2.3>` in the `Vmfile`.
- **`could not install microceph revision 2136`** — the VM's first boot could
  not reach the snap store (section 2), or that revision was withdrawn. Check
  the VM's network first; `snap info microceph` names the revisions that exist.
- **`DELONIX-CEPH-FIRSTBOOT-FAIL only N GiB free on /var`** — the VM's disk is
  too small for the OSD files. Grow it, or lower
  `CEPH_OSD_LOOP_COUNT`/`CEPH_OSD_LOOP_SIZE_GB` in `defaults`.
- **`no IPv4 address to put the monitor on`** — the VM has no default route
  yet. Set `CEPH_MON_IP` (section 5).
- **`revision 2136 carries Ceph X, the image was built for 19.2.3`** — the snap
  store served a different release under that revision. Do not bootstrap a
  cluster the node's tools do not match; re-measure and move both pins.
- **the first boot never finishes** — `delonix vm console <name>` shows it, and
  the whole log is `/var/log/delonix-ceph-first-boot.log` inside the VM. The
  unit is `ceph-first-boot.service`; it is guarded by
  `/etc/delonix/ceph/initialised` and will not run twice.
- **`No space left on device` during the build** — see the disk figure in
  section 1; the scratch directory is created next to your image store
  (`$DELONIX_ROOT`), not in `/tmp`.
