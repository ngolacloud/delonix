# ADR-0126: A VM image is pulled and pushed by root-filesystem layer, and the disk is assembled where it lands

- **Status:** Accepted (2026-12-11, by the owner). **D-P1 built (2026-12-18):** `vm image build
  --layered` exports a `FROM scratch` last stage's layers and the v2 config, and
  `vm image push --layered` sends only what the registry lacks. Measured against a local
  registry, a second push of one image sent no blob, and a second image on the same base sent its
  own 4 layers (7.6 MiB of 333.6 MiB). **D-P2 built (2026-12-18):** `vm image pull` reads both
  formats, fetches only the layers the store lacks, and assembles the disk with the build's own
  script. Measured against a local registry: a second image on the same base fetched its own
  3 layers (36.7 MB of 339.3 MB), and pulling the digest an image already has fetches nothing.
  Debian `BOOT direct`, Debian `BOOT firmware` and Rocky 9 pulled disks booted on cloud-hypervisor
  and libvirt with ADR-0110's checks; Rocky came up SELinux Enforcing with 0 AVC. **Boot area
  built (2026-12-18, the owner's decision of that day):** a `BOOT firmware` image carries the
  bytes grub writes outside the root filesystem as a blob of its own (D1), so its pull needs no
  libguestfs. A Debian trixie firmware image was pulled with a `virt-customize` that fails if
  called, and it was never called. Its disk booted through EFI on cloud-hypervisor and through
  BIOS on libvirt. A Rocky 9 firmware image ran the appliance for the relabel only, and booted
  both ways, SELinux Enforcing with 0 AVC. **D4 decided (2026-12-18, by the owner):** a
  layered tag is published under an OCI index, which 0.2.1 is refused (measured against
  `registry:2`). `vm image pull` reads indexes and `vm image push --layered` publishes one
  (both built). **Sharing decided (2026-12-18, by the owner):** the appliances start from the
  published base and share its layers (D1). D-P3 (a) and (b) are built: a `--layered` build on a
  layered base publishes the base's blobs under the base's digests, then its own, and a push
  to another repository mounts them from the base's. Measured with the GLPI: 290 MB of its
  662 MB are the base's, neither sent nor fetched again. D-P3 (c) is built: the golden recipe
  takes `--layered` with `--from-scratch`, and `vm-image.yml` builds and pushes the bases
  layered. D-P3 (d) is done (2026-12-19): the four software appliances are published layered
  on the Ubuntu 24.04 base, each carrying the base's 28 layers under the base's digests.
  **Measured 2026-12-15:** its prerequisite IS built: ADR-0113 P1 is on `develop` (`638c6b5d3`, #1404), and so
  are P2 (`93f7746c8`, #1410) and P3 (`cfc1b6f23`, #1421, closed by #1424). «which is not built
  either» was true when written and is not true now.
- **Date:** 2026-12-11
- **Deciders:** Walter Angolar (owner)
- **Relates to:**
  - ADR-0113: the root filesystem of a `FROM scratch` Vmfile is built as cached container layers.
    That ADR covers building. This one covers what is published and what is downloaded.
  - ADR-0122 phase 2: a build step's cache entry is the overlay upper of that step, which is a
    difference. That is the shape of an OCI layer.
  - ADR-0017: VM image signatures. A signature covers the manifest digest, which covers every
    layer, so signing is unchanged.
  - ADR-0110: the official base images are built `FROM scratch` + `BOOTSTRAP`.

## Context

A published VM image is **one qcow2 blob**, `application/vnd.delonix.vmimage.v1.qcow2`, plus the
kernel and the initrd when `BOOT direct` is used.

Every tag is a complete disk, and no two tags share a byte in the registry:
- `delonix-vm-base:ubuntu-24.04` is 172 MiB;
- the k8s golden `delonix-vm-k8s:1.37` is 424 MiB, and it repeats the whole Ubuntu base inside it.

What already works:
- an interrupted pull resumes by `Range`;
- a blob already on disk with the same digest is not downloaded again.

What does not work: an update, or a second image on the same base, downloads the whole disk
again. Container images do not have this problem, because they are pulled layer by layer and
the layers are shared.

**What the owner asked for (2026-12-11):**
- `vm pull` and `vm push` reuse an image's base layers, and transfer only the layers that are
  missing, as container images already do;
- progress is shown per layer, in the same style as container pulls.

**Which direction:** the owner was offered a qcow2 backing chain (base plus overlay disks) or
the root filesystem in OCI layers, and chose OCI layers. The same layers that ADR-0113 builds
are the ones that get published.

The per-layer progress for today's single-qcow2 format is a separate defect, fixed on its own.
It does not wait for this ADR.

## Decision

### D1 — The published form is an OCI image of the root filesystem

A VM image is published as an OCI image manifest:
- **Layers:** the root filesystem's layers. These are ordinary OCI layer tars
  (`application/vnd.oci.image.layer.v1.tar+gzip`, with whiteouts), as produced by the build cache
  of ADR-0113 and ADR-0122.
- **Kernel and initrd:** layers of their own, with the media types used today.
- **Boot area (`BOOT firmware`):** a blob of its own,
  `application/vnd.delonix.vmimage.v2.bootarea.raw+gzip`. It holds the bytes grub writes outside
  the root filesystem: the MBR's boot code (bytes 0–439, not the partition table) and sectors
  2048–135167, which are the BIOS boot partition and the ESP of the layout the disk script makes.
  The config names it (`delonix.boot_area`: digest, size and that layout), and the pull refuses
  another layout. grub's files inside the root filesystem (`/boot/grub` or `/boot/grub2`,
  `/etc/default/grub`, `/etc/fstab`, the `/boot/efi` mount point) are one more layer on top.
  This is the owner's decision of 2026-12-18. Without it, grub is written by the appliance on
  every pull, and a Debian or Ubuntu image would need libguestfs, against D2.
- **Config:** a Delonix VM config blob, `application/vnd.delonix.vmimage.v2.config+json`. It
  carries what turns the tree into a bootable disk:
  - boot mode;
  - filesystem type and the disk's default size;
  - the root directory's mode;
  - the device nodes that cannot be created without privilege (ADR-0113 Spike S2);
  - the package family, which decides whether an SELinux relabel is needed.

Two images built from the same layers have the same layer digests, so the registry and the
client store each shared layer once.

**Sharing across images requires building on top of a published base.** The official images
are built with `--no-cache` (D5). A base re-bootstrapped in a separate job therefore produces
new digests. Derived official images must start from the published base so that they share its
layers. This covers the k8s golden image, the appliances and the recipes in `images/`.

**Decided by the owner (2026-12-18): the appliances start from the published base and share its
layers.** A `--layered` build whose last stage is `FROM <a layered image>` runs on that image's
own layers, in the tree path, instead of on a copy of its disk:
- The base's layers are applied once into the bottom cache entry, keyed by their `diff_id`s.
  The recipe's lines are layers on top, as on a `FROM scratch` stage.
- The image publishes the base's blobs as they are, under the base's digests, then its own. A
  registry that holds the base answers them by `HEAD`, and a store that has the base links them.
- What the disk needs comes from the base's config: boot mode, cmdline, the size when the
  stage sets no `SIZE`, and the family (from the release its distro names). The files the base
  wrote with its filesystem's UUID get the new disk's. grub is written again on the new disk and
  exported with it.
- It is refused when the base has no layers in the store (a single disk), boots directly, or
  names a release this engine does not bootstrap.
- `FROM <distro>:<release>` pulls the official base through the same dispatch as `vm image
  pull`, so a base published under an index (D4) is assembled with its layers kept.
- Pushed to a repository of its own on the registry its base came from, the image asks for each
  of the base's blobs as a cross-repository mount (`?mount=<digest>&from=<base repository>`)
  before sending it. A registry keeps a blob once whatever repository names it, but without the
  mount a push to a new repository sends every byte again.

**Measured 2026-12-18** (`registry:2`, the GLPI recipe of `images/glpi` built `--layered` on an
Ubuntu 24.04 `BOOT firmware` base built `--layered`):

| | Layers | Bytes |
|---|---|---|
| the base | 9 | 289,945,129 |
| the GLPI | 29 | 662,218,348 |
| of which its own | 20 | 372,273,219 |

- The GLPI's first 9 digests are the base's. Its build applied them in 46 s and ran every recipe
  step in the tree path, then 2 steps inside the guest.
- Pushed without the mount, the registry's storage grew only by the GLPI's own bytes, but its
  31 blobs all went over the network: the 9 of the base were sent again.
- With the mount, the 9 base blobs were linked (`201`, no byte sent) and only the GLPI's 22 went
  up: its 20 layers, its config and its boot area.
- Pulled into a store that already held the base, the GLPI fetched those 22 and none of the
  base's 9.

**Measured 2026-12-18, D-P3 (c)** (the `vm-image.yml` steps run here against `registry:2`, the
Ubuntu 24.04 base, `--no-k8s --from-scratch --layered`):
- The build exported 28 layers, 411,115,165 bytes. The qcow2, compressed with zstd, is 166 MB.
  A first pull of the base alone downloads more, and the gain comes with every appliance on it.
- The boot probe reached the kernel under SeaBIOS and OVMF. The push printed the index digest,
  `image sign` signed it, and `image verify` on the tag named that digest. A key that signed
  nothing was refused with DX-1414.
- `vm image pull --verify` assembled the disk in a clean store, with `distro` recorded (a base
  for a `--layered` build). The pulled disk passed the boot probe under both firmwares.
- The first build did not boot: grub stopped, with the base's `grub.cfg`, which names the
  base's filesystem UUID. The recipe says no `BOOT`, so grub was never written on the new
  disk. It is now written whenever the base boots through firmware. The rebuilt GLPI, pulled
  onto the base, passed `scripts/appliances/verify-glpi.sh` with 78 ok and 0 failed.

**Measured 2026-12-19, D-P3 (d)** (`vm image build --layered --network -f images/<product>/Vmfile`
on the published `delonix-vm-base:ubuntu-24.04`, each image passing its
`scripts/appliances/verify-<product>.sh` before `vm image push --layered` to
`ghcr.io/ngolacloud/delonix-vm-appliances`; the manifests read back from ghcr):

| tag | index digest | manifest entries | of them the base's | bytes of its own | verify |
|---|---|---|---|---|---|
| `glpi-11.0.9` | `sha256:9bb50e8ba0bb…` | 49 | 28, 420,089,065 B | 372,362,459 | 78 ok, 0 failed |
| `carbonio-26.9.0` | `sha256:5c4684c08dc1…` | 47 | 28, 420,089,065 B | 4,115,852,318 | 58 ok, 0 failed |
| `monitoring-7.0` | `sha256:46790fb241e1…` | 42 | 28, 420,089,065 B | 1,148,817,019 | 40 ok, 0 failed |
| `wazuh-4.14.11` | `sha256:298e61b29826…` | 46 | 28, 420,089,065 B | 3,788,176,880 | 24 ok, 0 failed |

- The base's manifest has 29 entries: its 28 tree layers and its boot area. Every appliance
  carries the 28 as they are, and a boot area of its own.
- Every tag serves `application/vnd.oci.image.index.v1+json`.
- The four appliances are not signed. As in ADR-0147 T4, only the bases are signed, in CI.
- OpenStack is not on this path. `images/openstack/build-openstack.sh` is not a Vmfile, so it is
  still published as one disk.
- Three defects stood in the way, all fixed on `develop`:
  - `FROM ubuntu:24.04` did not take the base's `distro`. The golden records
    `distro: "ubuntu"` and `ubuntu_release: "24.04"`, the bootstrap table spells it
    `ubuntu/24.04`, and `--layered` refused the published base (#1613).
  - The tree build's chroot had an empty `/run`, with no `/run/lock`. The image's `/var/lock`
    points at it, and `carbonio-message-dispatcher-ce`, which ships `/var/lock/carbonio/…`,
    failed to unpack (#1617).
  - A failed step's log was kept inside the build's work directory, which goes on every exit.
    The error named a file that was gone. It is now kept beside that directory (#1617).
- The time to pack the layers was taken with a debug binary and is not recorded here. `perf`
  showed the unoptimised build (`miniz_oxide` deflate, `Range` iteration not inlined). A
  release build must measure it.

### D2 — Pull downloads the missing layers and assembles the disk locally

1. **Download:** pull reads the manifest and downloads only the layers the local store does not
   have, using the same per-layer progress renderer as container pulls.
2. **Assemble:** the disk is built locally:
   - the layers are applied into a tree;
   - the tree becomes an ext4 filesystem with `mkfs.ext4 -d`, inside a qcow2 of the size from
     the config;
   - the root mode and the device nodes are then written into the filesystem image without
     privilege, with `debugfs`. This was the fix named by Spike S2.
3. **SELinux relabel (rpm family):** the relabel runs **during the pull**, as one libguestfs
   pass. This is the owner's decision. The VM boots ready, with no first-boot relabel and no
   reboot.
   - If the image needs a relabel and the host has no libguestfs, the pull is refused with
     rc 69 **before anything is downloaded**. This is the same rule #1375 gave `vm image build`.
   - Debian and Ubuntu images do not need libguestfs to be pulled. A `BOOT firmware` image
     carries grub in its boot area (D1), which the pull writes over the disk it made. The
     appliance writes grub only for a firmware image published without a boot area.
4. **Result:** the assembled qcow2 is stored under the image's local name, as today. It is
   keyed by the manifest digest, so pulling the same digest again assembles nothing.

### D3 — Push uploads only the layers the registry lacks

Push sends the manifest's layers. A layer the registry already has (checked with `HEAD`, or by a
cross-repository mount within the same registry) is not uploaded. Progress uses the same
per-layer renderer.

### D4 — Transition: pull reads both formats, CI publishes only the layered one

- **Pull** chooses the format from the manifest:
  - a v2 VM config means layered;
  - a `vmimage.v1.qcow2` layer means single disk, handled as today.
- **Images already published** stay pullable.
- **CI** publishes only the layered format, under the same tags. This is the owner's decision.
  Nothing is published twice.
- **Binaries older than this change** cannot pull the new tags. What they do when they meet a
  v2 manifest must be measured before the first layered publish. If it is not a clear refusal,
  the minimum version that can pull goes in the CHANGELOG and in the error the new format gives.
  - **Measured 2026-12-18 against a local `registry:2`:** `delonix` 0.2.1 does not refuse a
    layered manifest. It stores the first layer as the qcow2 and returns rc 0. The same manifest
    published under an OCI index is refused: rc 4, and nothing is stored. The registry does the
    refusing (404, «accept header does not support OCI indexes»), because 0.2.1 asks only for a
    manifest. Its message, «no such image», misleads, since the image exists. ghcr's
    negotiation is not measured.
  - **Decided by the owner (2026-12-18): a layered tag is published under an OCI index, and the
    pull reads indexes.** The pull asks for a manifest or an index. Through an index it takes
    the `linux/<arch>` manifest entry, or the only entry when that entry names no platform, and
    checks it against the digest and size the index gives. It refuses an index with no entry for
    this host instead of picking another. The digest the pull records and verifies is the
    index's: that is what the tag names, and what cosign signs, as for a container image pulled
    through an index.
  - **The push:** `vm image push --layered` sends the manifest by its digest, then puts an index
    with that one entry under the tag. The entry's platform is the one the config names. The
    digest it prints is the index's. A destination pinned by digest gets the manifest alone.

### D5 — The build rules from ADR-0113's open questions, decided

These are the owner's answers of 2026-12-11. They also apply to the layers this ADR publishes.
- **A cached package step expires by Docker's rule:** a `BOOTSTRAP` or `INSTALL` stays cached
  until `--no-cache` or `--pull`. The official images in CI always build with `--no-cache`.
- **Rootless only:** the layer cache runs rootless, as in `delonix build`. A root build uses the
  tree path without the cache.
- **The rpm relabel runs in a final appliance pass when building.** When pulling, it runs as in
  D2.

## Phases

ADR-0113's P1–P3 come first. This ADR adds:

| Phase | What | Done when |
|---|---|---|
| D-P1 | The layered format: export a built tree's layers and the v2 config; push with per-layer skip | A Vmfile `FROM scratch` image pushed to a local registry has one layer per cached step, and a second push uploads nothing |
| D-P2 | Pull: missing layers only, local assembly, `debugfs` fixes, rpm relabel, rc 69 without libguestfs, both formats | The same image pulled on a clean root boots with ADR-0110's checks (cloud-init done, 0 failed units, address, root grown, fresh machine-id, SELinux Enforcing with 0 AVC on rpm) on both backends; pulling a second image on the same base downloads only its own layers (measured in bytes) |
| D-P3 | CI publishes the official images in the layered format, derived images built `FROM` the published base. In slices: (a) `FROM <distro>` pulls a layered official base; (b) `--layered` on `FROM <layered image>` (both built, 2026-12-18); (c) `vm-image.yml` publishes the bases layered (built 2026-12-18); (d) the appliances are published layered on them (done 2026-12-19: glpi, carbonio, monitoring, wazuh; OpenStack stays one disk) | `vm-image.yml` publishes layered tags; `delonix-vm-k8s` and the appliances share the `delonix-vm-base` layers in the registry (same digests) |

## Alternatives considered

- **A qcow2 backing chain, with the base disk and one overlay disk per derived image.**
  - Advantage: smaller change, since both hypervisors read backing chains.
  - Drawbacks: a layer is a disk image rather than a set of files, and long chains are slow and
    fragile to move. ADR-0113 had already rejected it for the build.
  - Offered to the owner and not chosen.
- **Keep one qcow2 per tag and fix only the progress display.** This was offered as a first step,
  and that fix proceeds on its own. On its own it does not reuse anything.

## Consequences

- **Updating an image, or adding a second image on the same base, costs only the new layers.**
  Today it costs the whole disk.
- **A pull now does work after the download:** applying the layers and running `mkfs.ext4 -d`.
  Spike S2 measured 43–48 s to make the disk for Rocky 9. On rpm images there is also a
  libguestfs relabel pass (35–49 s measured). The pull replaces copying a ready disk with this
  work, so pulling an image that is already cached by digest stays instant.
- **New host requirements:** `e2fsprogs` (`mkfs.ext4`, `debugfs`) is needed to pull, and
  libguestfs is needed only to pull rpm images. The preflight refuses with rc 69 when either is
  missing, before anything is downloaded.
- **Older binaries cannot pull the new tags** (D4).
- **The first layered publish of each base re-downloads it fully on every client.** After that,
  only changed layers are downloaded. A `--no-cache` republish of a base changes its digests
  (D1), exactly as a rebuilt container base image does.
