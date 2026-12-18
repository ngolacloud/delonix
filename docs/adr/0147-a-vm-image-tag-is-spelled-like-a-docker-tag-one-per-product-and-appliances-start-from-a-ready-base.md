# ADR-0147: A VM image tag is spelled like a Docker tag, one per product, and appliances start from a ready base

- **Status:** **Accepted** (2026-12-16, by the owner). The owner decided four things:
  - one tag per appliance;
  - in the base repository, only Ubuntu keeps two releases (24.04 and 26.04 LTS), and every other
    distro keeps one;
  - the extra tags are deleted;
  - an appliance is built from a VM image that is already published, and no other image is
    rebuilt for it.

  The spelling (D1) was defined at the owner's request, "following Docker's tag model".
  **T0–T2 done (2026-12-16):** T1 was #1545, and T2 pushed the 11 new manifests, deleted 33
  versions from the appliance repository and `debian-bookworm` and `rocky-9` from the base one.
  Measured after it: the appliance repository lists exactly the 11 tags of D4, the base one
  exactly 5, and each kept tag's blob still answers 200.
  **T3 done (2026-12-16):** glpi is a Vmfile `FROM ubuntu:24.04`, its database and logins are
  made on first boot, and `verify-glpi.sh` passed 74/0 on two VMs from one image, which ended
  with different database passwords. It is published as `glpi-11.0.9`
  (`sha256:bb67c49ddf68…`, 413.5 MiB against 0.73 GiB before), and the old digest is deleted.
  **T4 done for three of four (2026-12-17):** carbonio (#1561), monitoring (#1562) and wazuh
  (#1563) are Vmfiles `FROM ubuntu:24.04`, each verified and published over its tag with the
  old digest deleted: carbonio 58/0 (2.21 GiB), monitoring 40/0 on two VMs (1.29 GiB, and it no
  longer ships a password: databases and the login are made on first boot), wazuh 24/0
  (2.03 GiB). The rebuilds found that a Vmfile `COPY` kept the builder's uid 1000, so sudo
  ignored the copied sudoers file; the engine now copies as `0:0` (#1557) and glpi was rebuilt
  and republished with it (#1560, 78/0).
  **OpenStack done (2026-12-18), the owner's option (a):** kolla's `bootstrap-servers` and its
  ~20 GiB `pull` need systemd and dockerd running, which a Vmfile step (virt-customize) does not
  have, so the builder still boots a VM, now from the published `delonix-vm-base:ubuntu-24.04`
  (pulled on every build and recorded by digest in the image) instead of `scratch-base.sh`. The
  new `verify-openstack.sh` passed 27/0, after it found that the image shipped the build VM's
  name in `/etc/hostname` and its slirp address in `/etc/hosts` (fixed in the build). Published as
  `openstack-2026.1` (4.04 GiB, 38 container images), old digest deleted.
  T5 is still to do.
- **Date:** 2026-12-16
- **Deciders:** Walter Angolar (owner)
- **Number:** 0147, measured 2026-12-16 against every local and remote ref, every worktree and
  `~/workspaces/ngolacloud/.handoffs/`: the highest in use is 0146.
- **Amends:**
  - ADR-0144 A2. `--image glpi` resolves to the product's one tag.
  - ADR-0145 B1. A fix to a published appliance replaces its tag. It does not add a revision tag.
  - ADR-0138's build path. A software appliance starts `FROM` the published base and not from a
    floor of its own (D3).
- **Relates to:** ADR-0126 (pull and push by layer, accepted, nothing built), ADR-0113 (`FROM
  scratch` in cached layers), ADR-0017 (signatures by digest).

## Context

Measured 2026-12-16, by reading every manifest of `ghcr.io/ngolacloud/delonix-vm-appliances` and
`ghcr.io/ngolacloud/delonix-vm-base` anonymously.

### What the 32 appliance tags are

- **Every tag is one whole qcow2.** Each manifest has exactly one layer,
  `application/vnd.delonix.vmimage.v1.qcow2`.
- **Nothing is shared.**
  - The 32 tags add up to 51.5 GiB and hold 45.7 GiB of distinct blobs.
  - Zero blobs are shared between two products, and zero with the base repository.
  - Zero are shared between two revisions of one product. The five monitoring tags (`7.0`,
    `-r2` … `-r5`) are five whole disks, about 8 GiB together.
- **The count comes from three habits:**
  1. every rebuild published a new `-rN` tag (monitoring r1–r5, carbonio r1–r3, the four Proxmox
     products r1–r2);
  2. every new version was published next to the old one (proxmox-ve 9.1 and 9.2, carbonio 26.6.0
     and 26.9.0, wazuh 4.14.7 and 4.14.11);
  3. five pairs are one disk under two names. `opnsense-26.1` and `opnsense-26.1.2` have the same
     blob, and so do `X` and `X-r2` for each of the four Proxmox products. Their annotations differ
     only in that `opnsense-26.1` has no `default-memory`.
- **The published tags and the recipes disagree.**
  - `images/glpi/vm.yaml` builds `-r3`, which carries the GRC Manager plugin and Lei n.º 9/26. Only
    `glpi-11.0.9-r1` is published, so the published GLPI has neither.
  - The recipes spell `proxmox-ve-9.2-1`, `wazuh-4.14.11-1-r1` and `truenas-scale-25.10.5`, while
    the tags are `proxmox-ve-9.2`, `wazuh-4.14.11-r1` and `truenas-scale-25.10`.
  - freepbx has a recipe and no tag.

### The base repository

It has seven tags, each one whole qcow2 of 0.16–0.30 GiB: `ubuntu-24.04`, `ubuntu-26.04`,
`debian-bookworm`, `debian-trixie`, `rocky-9`, `rocky-10` and `fedora-44`.

The engine defaults still point at the two tags that go:
- `images/debian/vm.yaml` defaults to `bookworm`;
- `images/rocky/vm.yaml`, `vm image build --rocky-release` and `vm-image.yml`'s `rocky_release`
  default to `9`.

### What already exists for "reuse a ready image"

A Vmfile stage `FROM ubuntu:24.04` already uses the published base. `official_distro_base`
(`bins/delonix/src/cmd/vmimage.rs`) takes `delonix-vm-base:ubuntu-24.04` from the store, or
pulls it from the official repository. Only if neither works does it fall back to Ubuntu's own
cloud image. The build then edits that disk (ADR-0113: "stages `FROM <image>` that edit a cloud
image keep today's path"), and no floor is built.

Every software appliance builder instead calls `scripts/appliances/scratch-base.sh`, which builds
its own floor from an empty disk on every build.

### Two facts about the registry

- ghcr answers `GET /v2/_catalog` with 403, even with an anonymous token. Repositories cannot be
  listed anonymously, only the tags of a repository that is already known.
- The `gh` token on this machine has the scopes `gist`, `read:org`, `repo` and `workflow`. It has
  no `read:packages`, `write:packages` or `delete:packages`.

## Decision

### D1 — the spelling: Docker's `<product>:<version>`, one repository per family

- **What a person writes is a Docker reference:** `glpi:11.0.9`, `ubuntu:24.04`,
  `proxmox-ve:9.2`.
- **What the registry stores is `<product>-<version>`,** in one repository per family:
  `delonix-vm-base` for the distros and `delonix-vm-appliances` for the appliances. This is the
  mapping `official_tag_for` already makes (`FROM ubuntu:24.04` → `delonix-vm-base:ubuntu-24.04`),
  so the engine needs no new code for it.
- **One repository per family, not one per product.** A repository per product (`…/glpi:11.0.9`)
  would be closer to Docker Hub. But ghcr does not list repositories anonymously, and
  `delonix appliance ls` (ADR-0144 D4) has to list products without a login. One repository's tag
  list is that listing.
- **`<version>` is the product's own release:** `11.0.9`, `4.14.11`, `9.2`, `25.10.5`, `26.1.2`.
  It carries no packaging suffix (`9.2-1` becomes `9.2`) and no build number of ours. Docker's
  official images do the same: `postgres:17.2` is rebuilt in place, with no `-r2`.
- **A rebuild replaces the tag.** The digest is the immutable name of a build.
  - A VM records the digest it booted (ADR-0144 D2).
  - A signature covers a digest (ADR-0017).
  - `--image glpi@sha256:…` pins one build.
- **The build number lives in annotations, not in the tag:**
  `org.opencontainers.image.created`, `org.opencontainers.image.revision` (the git commit of the
  recipe) and `io.delonix.vmimage.build` (a counter, per product and version).
- **There is no `latest` tag.** With one tag per product, `--image glpi` without a version
  resolves to that tag. That is the role `latest` plays on Docker Hub, without a second name for
  the same digest.

### D2 — one tag per product, and two for Ubuntu

- **Appliances: one tag each.** A new version pushes the new tag, and the old one is deleted in
  the same change.
- **Base: Ubuntu keeps `ubuntu-24.04` and `ubuntu-26.04`, the two LTS releases. Every other distro
  keeps one:** `debian-trixie`, `rocky-10` and `fedora-44`.
- **The engine's defaults follow:** debian `trixie` and rocky `10`, in the recipes, in
  `vm image build` and in `vm-image.yml`.

### D3 — a software appliance starts from the published base

A software appliance's recipe is a Vmfile, `FROM ubuntu:24.04` (or `ubuntu:26.04`), followed by
its packages and its first-boot units (ADR-0138 A2). It does not call `scratch-base.sh`.
- The base is pulled once and is never rebuilt for an appliance.
- Two appliances on one release start from the same base disk.
- **freepbx is the one exception.** Its vendor installer supports only Debian, so it starts
  `FROM debian:trixie`, once its installer is measured there. Until then it stays unpublished, as
  it is today.

**What this gives, and what it does not.**
- It removes the floor build from every appliance build.
- It does not make the registry store the base once. As long as an image is pushed as one whole
  qcow2, the base is inside every appliance's blob. Sharing in the registry needs ADR-0126 (pull
  and push by layer), which is accepted and not built. Phase T5 builds it.
- This replaces ADR-0138's tree path for software appliances. That path built a floor of its own
  per appliance, which the owner chose not to do. PR #1474 (wazuh on the tree path, draft) follows
  the replaced path. It is closed or rewritten as a Vmfile `FROM ubuntu:24.04`.

**Vendor appliances are not rebuilt.** OPNsense, TrueNAS and the four Proxmox products are
installed by the vendor's installer. A fix to one is a new manifest over the same blob (ADR-0145
B1), pushed to the **same** tag.

### D4 — the cleanup

**Kept.** One per product. Each is pushed again under its D1 tag, as a new manifest over the same
blob with the D1 annotations added. A new manifest has a new digest, so deleting the old version
cannot take the kept tag with it: ghcr deletes versions (digests), not tags.

| product | kept from | new tag | to revise |
|---|---|---|---|
| carbonio | `carbonio-26.9.0-r1` | `carbonio-26.9.0` | rebuild `FROM ubuntu:24.04` (D3) |
| glpi | `glpi-11.0.9-r1` | `glpi-11.0.9` | **rebuild**: the published disk lacks the r3 recipe (GRC Manager, Lei n.º 9/26) |
| monitoring | `monitoring-7.0-r5` | `monitoring-7.0` | rebuild `FROM ubuntu:24.04` (D3) |
| openstack | `openstack-2026.1` | `openstack-2026.1` | rebuild `FROM ubuntu:24.04` (D3) |
| wazuh | `wazuh-4.14.11-r1` | `wazuh-4.14.11` | rebuild `FROM ubuntu:24.04` (D3) |
| opnsense | `opnsense-26.1.2` | `opnsense-26.1.2` | **annotations**: `firmware: bios` and `default-backend: libvirt` (ADR-0145 D1) |
| truenas-scale | `truenas-scale-25.10` | `truenas-scale-25.10.5` | annotations once measured (ADR-0145 C0) |
| proxmox-ve | `proxmox-ve-9.2-r2` | `proxmox-ve-9.2` | annotations once measured |
| proxmox-backup-server | `proxmox-backup-server-4.2-r2` | `proxmox-backup-server-4.2` | annotations once measured |
| proxmox-mail-gateway | `proxmox-mail-gateway-9.1-r2` | `proxmox-mail-gateway-9.1` | annotations once measured |
| proxmox-datacenter-manager | `proxmox-datacenter-manager-1.1-r2` | `proxmox-datacenter-manager-1.1` | annotations once measured |

"Revise" means a later change for that product. The cleanup itself changes only the tags and
annotations.

**Deleted.**
- In the appliance repository: every other version, which is the 21 extra tags and the 11 old
  digests of the kept products. The repository ends with 11 tags.
- In the base repository: `debian-bookworm` and `rocky-9`. It ends with 5 tags.

**Order.** Nothing is deleted before something else stops naming it.
1. **The repo:** the defaults of D2, the recipe tags of D1 (`images/*/vm.yaml`), and the six
   citations of deleted tags (`manual_entries.rs:1598`, `vmimage.rs:1734`, `:1770`, `:11623`,
   `scripts/appliances/README.md:133`, `:148`). One PR.
2. **Push** the 11 kept manifests under their new tags. Each is then pulled by digest, and its
   annotations are read back.
3. **Delete** the old versions in the appliance repository. Then list the tags, which must be
   exactly the 11.
4. **Delete** `debian-bookworm` and `rocky-9`. Then list the base tags, which must be exactly the 5.

## Phases

| Phase | What | Done when |
|---|---|---|
| T0 | a token with `read:packages`, `write:packages` and `delete:packages`, and the Reversa glob `images/**` | `gh api /orgs/ngolacloud/packages/container/delonix-vm-appliances/versions` answers 200 |
| T1 | step 1 of the order | `make gates` and CI are green, and no file outside `docs/releases` and `reports/` names a deleted tag |
| T2 | steps 2–4 | the appliance repository lists exactly the 11 tags of the table, and the base repository exactly 5 |
| T3 | glpi rebuilt `FROM ubuntu:24.04`, with its r3 content | `verify-glpi.sh` passes on the new `glpi-11.0.9`, and the old digest is deleted |
| T4 | wazuh, monitoring, carbonio and openstack, one PR each, as T3 | as T3 for each one |
| T5 | ADR-0126: push and pull by layer | an appliance push uploads only what is not in `delonix-vm-base:ubuntu-24.04`, measured in bytes sent |

## Consequences

- A person writes `glpi:11.0.9` or just `glpi`, the way they would write `postgres:17.2`. The
  repository holds one build per product, and the digest says which build a VM runs.
- A rebuild of an appliance no longer rebuilds an operating system.
- The registry still stores one whole disk per appliance until T5 is built. The owner asked for
  layer reuse, and T5 is the phase that delivers it.
- A digest someone pinned to a deleted tag stops resolving. No VM on this host is known to depend
  on one, but other hosts were not measured. This is the cost of deleting, and the owner chose
  it.
