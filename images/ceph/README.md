# Ceph object storage (MicroCeph) — build a qcow2 image

This folder builds a **one-host Ceph cluster with RGW**, the S3 service, installed on Ubuntu. It is a cloud image with the software installed, and its first boot bootstraps the cluster.

It exists for the node-side half of `kind: Bucket` with `backend: cephRgw`. That backend provisions S3 identities and buckets with `radosgw-admin` (ADR-0081), which needs a cluster to talk to; this image is that cluster, and it hands out the `/etc/ceph` a delonix node needs to drive it.

It is **a cloud image with software installed**: it still runs cloud-init, so `vm create --ssh-key/--hostname/--user-data` work — and `--user-data` is how the OSD layout and the monitor's address are stated (section 5).

```
images/ceph/
├── vm.yaml     the recipe: which builder, its arguments, what to record in the image
└── README.md   this file
```

The builder scripts stay in `scripts/appliances/`. `vm.yaml` selects the script
by **name**; it never contains a path, so a `vm.yaml` cannot make your host run
a file of its choosing.

## 1. What you need

- `qemu-system-x86_64` with **KVM**, `qemu-img`, `cloud-localds` or `xorriso`, `curl`
- ~6 GiB of RAM and 4 vCPUs for the build
- 60 GiB disk ceiling — the deployed cluster's OSDs are files on this disk

Build from a **checkout of this repository**: the builder is looked up as
`scripts/appliances/build-<name>.sh` in the folder of `vm.yaml` or any folder
above it. The base is assembled from an empty disk (`scratch-base.sh`,
ADR-0110), not downloaded as a cloud image.

## 2. Build it

From the repository root:

```bash
delonix vm image build -f images/ceph/vm.yaml
```

Expect under half an hour (the build allows 30 minutes).

**Note.** The cluster is bootstrapped on the **first boot of each VM**, not in
this image. A cluster's identity is its fsid, its monitor keyring and its
`client.admin` key; an image carrying them would hand every clone the same
cluster and the same administrative key. The build refuses to publish a disk
that contains a `ceph.conf` or an admin keyring.

Another release (MicroCeph is installed **by revision**, so a pin is a pin):

```bash
MICROCEPH_CHANNEL=tentacle/stable MICROCEPH_REVISION=1904 CEPH_RELEASE=20.2.1 \
  delonix vm image build -f images/ceph/vm.yaml
```

The pinned default is MicroCeph revision 2136 — Ceph **19.2.3**, which is the
release the Ceph provider's live evidence was gathered against
(`reports/ceph-live/cluster-access.md`). The build **fails** if the Ubuntu
archive's `ceph-common` is not that same release: the node's tools and the
cluster must match, and `CEPH_APT_VERSION` holds the tools back when the
archive moves on.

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

## 5. Boot a VM from it

```bash
delonix vm create ceph1 --disk ceph-19.2.3 --wait
```

The first boot takes a few minutes: it bootstraps the cluster, adds the OSDs,
enables RGW and waits for the cluster to be usable. Watch it with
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

## 7. Publish it

```bash
delonix vm image push ceph-19.2.3 ghcr.io/ngolacloud/delonix-vm-appliances:<tag>
```

## Troubleshooting

- **`no builder 'ceph'`** — you are not inside a checkout of the
  repository, or `scripts/appliances/build-ceph.sh` is missing.
- **`builder … failed`** — the builder's own output is printed above that line;
  the scratch directory is already removed.
- **`ceph-common is 19.2.6, the snap carries 19.2.3`** — the Ubuntu archive
  moved. Either move the snap pin, or set `CEPH_APT_VERSION` to the apt version
  of 19.2.3.
- **`DELONIX-CEPH-FIRSTBOOT-FAIL only N GiB free on /var`** — the VM's disk is
  too small for the OSD files. Grow it, or lower
  `CEPH_OSD_LOOP_COUNT`/`CEPH_OSD_LOOP_SIZE_GB`.
- **`no IPv4 address to put the monitor on`** — the VM has no default route
  yet. Set `CEPH_MON_IP` (section 5).
- **`No space left on device`** — see the disk figure in section 1; the scratch
  directory is created next to your image store (`$DELONIX_ROOT`), not in `/tmp`.
