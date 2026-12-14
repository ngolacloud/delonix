# ADR-0139: A NAS reaches a database as a block pool, and the appliance answers for its own redundancy

- **Status:** Proposed (2026-12-14) — nothing built. Opened because ADR-0133 promises a guarantee
  (`durability: replicated` «satisfied by … a TrueNAS dataset with its own redundancy») that no
  driver in this repo can deliver or classify: there is no NAS pool driver at all. Five decisions
  (N1–N5) and four questions for the owner.
- **Date:** 2026-12-14
- **Number:** 0139, measured as the first free number across every ref — the branches, `main`,
  `develop` and the pull-request heads — **and** across the parked drafts in
  `~/workspaces/ngolacloud/.handoffs/delonix/`, because 0137 is taken by an unpushed `kind: Pipeline`
  draft that no ref shows. A number measured only in git was wrong three times this month.
- **Deciders:** Walter Angolar
- **Relates to:** ADR-0067 (the storage-pool allowlist), ADR-0009 (provisioning on a NAS),
  ADR-0131 (the three database Kinds), ADR-0132 (the failover watchdog, which fences by address),
  ADR-0133 (`placement` and `storage.requires`), ADR-0081 (Ceph).

## Context

What exists today, measured in this tree:

- **The allowlist knows six drivers and none of them is a NAS.**
  `crates/contexts/delonix-storage/src/app/allowlist.rs:44` lists `dir` (P0), `btrfs` (P2), `zfs`
  (P3), `lvm-thin` (P4), `ceph-rbd` (P5) and `cephfs` (P5). The required keys are at `:308` —
  `dir|btrfs → path`, `zfs → dataset`, everything else `vg` + `thinPool`. There is no `nfs`
  driver, no `iscsi` driver, and no TrueNAS driver. The parse error itself says so:
  «dir, btrfs, zfs, lvm-thin» (`:560`).
- **A NAS can only reach the engine as a file share, and only outside pools.**
  `crates/adapters/delonix-volume/src/lib.rs:685` mounts `nfs` → `mount -t nfs server:/export`,
  and `:116` treats `nfs|cifs|smb|webdav|dav` as the network family. ADR-0067 makes `pool:`
  mutually exclusive with `nfs:`/`cifs:`/`webdav:` (`docs/adr/0067-storage-pools.md:153`): a share
  is a `kind: Volume`, never a pool. So the only way a NAS reaches a *pool* today is for someone
  to mount it by hand and declare a `dir` pool over the mount point — which ADR-0133 classifies
  `local`, so `durability: replicated` is refused on it.
- **The TrueNAS provider creates, and does not mount.**
  `crates/providers/delonix-provider-truenas` (1055 lines) creates the dataset, its quota, its
  share and its permissions against a real TrueNAS SCALE 25.10.5 appliance, with the API major
  pinned and asynchronous jobs polled to a terminal state. Its own header states the boundary:
  «**This crate only CREATES what lives on the NAS.** Mounting it is unchanged … `storage::build_mount`
  → `ensure_mounted` → `mount -t nfs`. There is deliberately no second mounting mechanism (ADR-0009).»
- **ADR-0133 already promised what nothing implements.** Its `:88` says `durability: replicated`
  is «satisfied by a pool whose driver replicates (Ceph RBD, a TrueNAS dataset with its own
  redundancy)», while its **P4** (`:156`) says a redundancy «the administrator declares» stays
  `local`, «with the declaration recorded as an annotation and not as a guarantee», because
  «accepting an unverifiable claim inside it would reintroduce exactly what it removes». Both
  sentences are right about different things, and no code has had to choose between them yet
  because the driver they disagree about does not exist. **Writing that driver is what forces the
  choice**, and this ADR makes it rather than letting the first implementation decide by accident.

So a `DatabaseServer` whose data is meant to live on the NAS has, today, no honest path: the share
path refuses on durability, and the block path has no driver.

## Decision

### N1 — A NAS reaches a database as **block**, through a new `iscsi` pool driver

The pool's backing store on the appliance is a zvol (ADR-0067 already treats a `Block` in a pool
as raw: `0067-storage-pools.pt-AO.md:284`), exported as an iSCSI extent and attached to the host
as a block device. From the host's side it is then the same kind of object the other four local
drivers hand out, which is the whole reason to prefer it:

- The existing port is enough. `StoragePoolDriver` (`crates/contexts/delonix-storage/src/app/pool.rs:162`)
  is probe / allocate / release / usage. A block LUN answers all four with the same meaning as an
  LV or a zvol; a file share answers `usage` and fakes the rest.
- **`fsync` stays on this side of the network.** A database's durability is a claim about what
  happens when `fsync` returns. On a block device the engine can measure that claim with the probe
  ADR-0133 already requires, and P5 of that ADR already says an unmeasured pool refuses any
  `requires`. On a file share the same claim depends on a server's write-cache and locking
  behaviour that the client cannot interrogate — the engine would be passing on a promise it cannot
  check, which is the one thing ADR-0133 exists to stop.
- It does not add a mounting mechanism. ADR-0009's «no second mounting mechanism» is about shares;
  a block device is attached, not mounted, and the filesystem on it is made by the pool driver the
  same way `lvm-thin` makes one.

Shares are not withdrawn. `kind: Volume` over `mount -t nfs` stays exactly as it is, for everything
that is not a database's data directory.

### N2 — A database's data directory on a share is refused by name, and the refusal is measured

`cephfs` is already an allowed driver, and a `dir` pool can sit on a mounted share. Neither is
caught by anything today. So at plan time, for `DatabaseServer.storage.pool` only:

- the driver `cephfs` is refused by name;
- a `dir` or `btrfs` pool is refused when the filesystem type under its `path` is a network
  filesystem — read from the kernel (`statfs`'s `f_type`, cross-checked against the mount table),
  not from the pool's declaration, so a share mounted after the pool was written is still caught.

The refusal names the pool, the driver, the measured filesystem type, and what satisfies the field
instead. A refusal with the measurement in it is an argument; a refusal without one is a rule
nobody can audit.

This is narrow on purpose: it binds the **data directory of a database**, not volumes in general,
and not a backup target, a WAL archive or a dump directory — a share is the right place for those.

### N3 — The appliance answers for its own redundancy, over its API, and that answer is a measurement

This is the resolution of ADR-0133's internal tension, and it keeps P4 intact rather than carving
an exception out of it. P4 refuses «a number an administrator typed». It does not refuse a fact the
storage itself reports. So:

- the `iscsi` driver's **probe asks the appliance** for the topology of the pool that holds the
  zvol, and classifies `local` or `replicated` from the answer — a mirror or a raidz is
  `replicated`, a single-disk or striped pool is `local`, whatever the appliance is called;
- an appliance the engine **cannot ask** — any target that is not a pinned, supported appliance
  model — yields a pool with no durability measurement, and `durability: replicated` is refused on
  it, exactly as P5 already refuses any `requires` on a pool nobody probed;
- the allowlist entry **may not** declare the durability. If the field appears, the parse is
  refused with the reason, the same way `vg` on a `dir` pool is refused today
  (`allowlist.rs:471`). The point is not to make the administrator honest; it is that a field
  whose value the engine can obtain from the device is a field nobody should be able to type.

Two things this explicitly does **not** claim. A second failure domain is not by itself
redundancy: a single-disk NAS survives the host's death and not its own disk's, which is why the
topology, and not the NAS's separateness, is what decides. And **the topology query itself is not
yet measured** — the provider pins the API major and polls jobs because every shape in it was
exercised against a real 25.10.5 appliance, and the first phase below holds this driver to the
same bar before anything ships.

### N4 — One writer per LUN, refused at allocation and fenced at failover

A block LUN attached read-write from two hosts at once destroys the filesystem on it — quietly,
and at the worst moment, because each host's cache believes it owns the metadata. So:

- the allocation records the holder, and attaching the same volume anywhere else is refused while
  that record stands — a refusal by name, not a lock timeout;
- the record is per volume, not per pool: the point is one writer per LUN, not one node per NAS;
- **failover fences by the target, not by the host.** ADR-0132's watchdog fences by the address it
  owns; block storage offers something strictly stronger — the appliance can be told to drop the
  old holder's session, so the old primary cannot write even if it is alive and merely unreachable.
  The new primary attaches only after that removal is confirmed by the appliance. This is the
  property a share cannot give at all, and it is the second reason N1 chooses block.

### N5 — The connection details live in the allowlist, and the secret does not live in either

ADR-0067 D3's boundary is unchanged and is quoted here because this driver is the first one whose
details are an address on somebody else's network: «A manifest only ever carries a pool NAME; the
driver, the path, the volume group or the dataset come from here, and here only. That is the
boundary: a document someone else wrote cannot point the engine at a device or a directory.»

So the manifest carries `pool: nas-fast` and nothing else, and
`/etc/delonix/storage-pools.yaml` — owner-writable only, re-read on every use — carries the
portal, the target, the parent dataset and the name under which the CHAP credential is found. The
credential itself is not in that file and never in a manifest; **where it is, is Q2 below**, since
this repo already has more than one answer and picking one by hand in a driver would make a third.

## Consequences

- A database can finally be asked to put its data on the NAS and get a straight answer: either a
  measured `replicated` pool, or a refusal that names the topology the appliance reported.
- ADR-0133's `:88` becomes true instead of aspirational, and its P4 is strengthened rather than
  excepted: the rule is now «measured, from the device or from the appliance», and «declared» is
  still worth nothing.
- The engine acquires its first dependency on a remote appliance inside the apply path. A probe
  that hangs on an unreachable portal is an apply that hangs, which is why probing stays explicit
  (`delonix storage probe <pool>`, ADR-0133 P5) and is not done at apply time.
- `cephfs` loses a use it never worked for, and some existing `dir`-over-NFS arrangement somebody
  built by hand will start refusing at plan. That refusal is the point, and it should land in a
  phase of its own so it can be read in a plan before it is enforced.

## Phases

1. **Measure the appliance.** Against the real TrueNAS SCALE 25.10.5 this repo builds: the
   topology query, zvol creation, extent and target creation, attach, detach, and the removal of
   another host's session. Record the shapes, as `delonix-provider-truenas` records its four
   findings. Nothing else starts until this is in the tree.
2. **`iscsi` in the allowlist** — the driver, its required keys, the refusal of a declared
   durability, and the parse tests, with the phase marker the other drivers carry.
3. **The driver** — probe / allocate / release / usage, with the holder record of N4.
4. **N2's refusal**, first printed in `plan` as a warning for one release, then enforced.
5. **The fencing path of N4**, which lands with or after ADR-0132's watchdog and not before it.

## Open questions for the owner

- **Q1 — Is iSCSI the block transport, or should this wait for NVMe-oF?** iSCSI is what the
  appliance in `images/truenas` serves and what libvirt already enumerates
  (`0067-storage-pools.md:58`). NVMe-oF is the better protocol and is not in the measured path.
  The recommendation is iSCSI now, with the driver named for the transport so a second one can
  exist without renaming this one.
- **Q2 — Where does the CHAP secret live?** The candidates already in this repo are the node's
  vault (`spec.safety.secrets`, ADR-0127) and a file next to `storage-pools.yaml` carrying the same
  ownership check. The recommendation is the vault, because the allowlist's own protection is file
  ownership and a secret deserves the mechanism that was built for secrets — and because
  ADR-0127's own open question about where an application takes its environment should not be
  answered twice, once here and once there.
- **Q3 — Does N2's refusal apply to `Database` and `DatabasePooler`, or only to `DatabaseServer`?**
  The recommendation is only `DatabaseServer`, since it is the only one of the three that owns a
  data directory.
- **Q4 — Multipath?** Two portals to the same LUN is how a NAS stops being a single network path,
  and it is also a second place for the one-writer rule to go wrong. The recommendation is to
  leave it out of v1 and to refuse a second portal by name, rather than to accept one and attach
  through only the first.
