# ADR-0139: A NAS reaches a database as a block pool, and the appliance answers for its own redundancy

- **Status:** Proposed (2026-12-14) — nothing built. Opened because ADR-0133 promises a guarantee
  (`durability: replicated` «satisfied by … a TrueNAS dataset with its own redundancy») that no
  driver in this repo can deliver or classify: there is no NAS pool driver at all. Six decisions
  (N1–N6). **Q1–Q4 all answered** on 2026-12-14, delegated by the owner to the engineering
  judgement recorded below; each stays his to overturn. Answering them found three defects in this
  ADR as first written — a false sentence in N1, a fence in N4 that fenced nothing, and a `release`
  that could not tell detaching from destroying — and the third of them is now **N6**, the decision
  this ADR most needs.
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
- **The durability claim becomes testable — which is not the same as local.** An earlier draft of
  this ADR said «`fsync` stays on this side of the network»; that is false, and it is corrected
  here rather than quietly dropped. Over iSCSI the device *is* remote and `fsync` crosses the
  network just the same. What changes is that block semantics can be **tested**: whether the target
  honours a cache flush (`SYNCHRONIZE CACHE`, FUA) is a question with a measurable answer, and the
  probe ADR-0133 already requires is where it is answered. A file share's equivalent claim depends
  on a server's write-cache and locking behaviour the client cannot interrogate at all. The
  consequence is stated in N6: **a target that acknowledges a write before committing it does not
  hold a data directory**, whatever the appliance is called.
- It does not add a mounting mechanism. ADR-0009's «no second mounting mechanism» is about shares;
  a block device is attached, not mounted, and the filesystem on it is made by the pool driver the
  same way `lvm-thin` makes one.

Shares are not withdrawn. `kind: Volume` over `mount -t nfs` stays exactly as it is, for everything
that is not a database's data directory.

### N2 — A database's data directory on a share is refused by name, and the refusal is measured

`cephfs` is already an allowed driver, and a `dir` pool can sit on a mounted share. Neither is
caught by anything today. So at plan time, for `DatabaseServer.storage.pool` only:

- the driver `cephfs` is refused by name;
- the rule reads **both** storage fields, not one: `storage.pool` and `storage.wal.pool`, which
  ADR-0131 lets name a different pool (`wal: { pool: nvme, size: 50Gi }`, `0131:109`). A WAL on a
  share is worse than a data directory on a share, because the WAL is where durability lives;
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

### N4 — One writer per LUN, and the authority on who that is belongs to the target

A block LUN attached read-write from two hosts at once destroys the filesystem on it — quietly,
and at the worst moment, because each host's cache believes it owns the metadata. This is the
decision that keeps data from disappearing, so it is worth saying what an earlier draft of this
ADR got wrong.

That draft said «the allocation records the holder, and attaching the same volume anywhere else is
refused while that record stands». **That fences nothing.** This engine is daemonless, and each node's
state lives in that node's own filesystem, under its own state root: a record in node A's store
cannot refuse anything to node B, which never reads it. A design whose safety depends on two independent stores agreeing is a design that
loses a filesystem the first time they do not.

So the authority is the one place both nodes must pass through — the appliance:

- **the reservation lives at the target.** A SCSI-3 persistent reservation if the appliance honours
  one; otherwise the target's allowed-initiator list, mutated through the API the provider already
  speaks. Either way the refusal is enforced by the device, not by a document about the device.
- **The engine's holder record is a cache, never the authority.** It exists to give a fast, legible
  refusal with a name in it; when it disagrees with the target, the target is right and the record
  is rewritten from it.
- **Cannot fence means do not attach.** An apply that cannot reach the appliance to take the
  reservation refuses, and says which appliance it could not reach. There is no path in which
  unreachable becomes «attach anyway» — that path is how both hosts end up writing.
- The reservation is per volume, not per pool: one writer per LUN, not one node per NAS.
- **Failover fences at the target, not at the host.** ADR-0132's watchdog fences by the address it
  owns; block storage offers something strictly stronger, because the appliance can drop the old
  holder's session — so an old primary that is alive and merely unreachable still cannot write. The
  new primary attaches only after the appliance confirms the removal. A share cannot give this at
  all, and it is the second reason N1 chooses block.

**Not measured:** whether TrueNAS SCALE's target honours a persistent reservation usefully. Phase 1
measures it, and the allowed-initiator path is the fallback the design assumes until it does.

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

### N6 — `release` splits in two, and a data directory's volume is retained

Measured, and the reason this decision exists: the storage port's only exit is
`fn release(&self, pool, volume, owner)` (`pool.rs:179`), **nothing distinguishes detaching a LUN
from destroying what is on it**, and there is no retention concept anywhere in the storage
context — the one `retain` in it is a `Vec::retain` with no relation (`registry.rs:36`).

On the four local drivers that gap is invisible, because a `Replace` has already destroyed the
host's copy by the time anything is released. **On a NAS it is new, and it is the way data
disappears here:** the data survives the host by design, and an undifferentiated `release` throws
exactly that survival away — on a failed apply, a `prune`, or a `--replace` someone ran meaning
«rebuild the server», not «empty the appliance».

- `release` becomes **`detach`** (reversible, the normal exit) and **`destroy`** (not reversible).
- A volume that holds a database's data directory or WAL defaults to **retained**: `destroy` on it
  is refused by name, and the refusal says what to run to mean it.
- `DatabaseServer.replace_loss` is already `Always("a database server and every database on it")`
  (`0131:373`), so a `Replace` is already refused without an explicit `--replace`. N6 is about what
  `--replace` then does: it rebuilds the server, and it does **not** destroy a retained volume.
  The blast radius of a Replace stops at the host, which is where the engine's authority stops.
- A target that acknowledges a write before committing it (N1, measured by the probe) does not hold
  a data directory. The refusal names the measurement.

**The `iscsi` driver does not ship before this.** A driver whose `release` destroys is a driver
that has to be right every time to be safe, and nothing in this repo is right every time.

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
- **The engine stops being able to destroy everything it allocated.** N6 means a retained volume
  outlives the stack that asked for it, so an appliance accumulates volumes whose owner is gone.
  That is the correct trade — an orphan costs disk, a deletion costs the data — but it needs
  `delonix storage ls` to show which volumes have no live owner, or the NAS fills up silently.
- What this ADR does **not** make safer is loss by command. Redundancy replicates a `DROP TABLE` at
  the speed of light, and a reservation does not care what the one writer writes. The protection
  against that is ADR-0131's `backup` + `pitr` + `verify`
  (`verify: { schedule, method: pg_verifybackup+amcheck }`) — which this ADR deliberately leans on
  rather than duplicating.

## Phases

**Where this sits in the build order, which is the owner's to rule on.** Nothing in ADR-0131,
0132, 0133 or 0136 is built; all four say «nothing built». The recommendation on record is that
this ADR is **not** the next thing built: first the three Kinds on a *local* pool, where
durability is already measurable and a Replace's blast radius ends at the host; then ADR-0131's
`backup` + `pitr` + `verify` running, with a restore actually proved on a machine that is then
thrown away; and only then the NAS as a second storage option. A NAS pool with no proved restore
is a system where data disappears at the first network partition; a local pool with a proved
restore is a system where it does not. A backup that has been restored is worth more than
redundancy that has never been tested.

1. **Measure the appliance**, against the real TrueNAS SCALE 25.10.5 this repo builds, recording
   the shapes the way `delonix-provider-truenas` records its four findings. Nothing else starts
   until this is in the tree. What has to be measured, and is **not** measured today:
   - the pool topology query that N3 rests on;
   - whether the target honours a **persistent reservation** usefully (N4), and what it does when
     a reserving initiator disappears without releasing;
   - whether the target honours a **cache flush** — `SYNCHRONIZE CACHE` and FUA — because N1's
     whole claim is that this question has an answer, and N6 refuses a data directory when the
     answer is no;
   - zvol, extent and target creation, attach, detach, and the removal of another host's session.
2. **`iscsi` in the allowlist** — the driver, its required keys, the refusal of a *declared*
   durability, and the parse tests, with the phase marker the other drivers carry.
3. **`detach` and `destroy` in the storage port (N6), before any NAS driver exists.** It changes
   the four local drivers too, and it is far easier to get right while the only callers are local
   and a mistake costs a host's copy rather than the appliance's.
4. **The driver** — probe / allocate / detach / destroy / usage, with the reservation of N4 taken
   at the target and the engine's record written from it.
5. **N2's refusal**, first printed in `plan` as a warning for one release, then enforced.
6. **The fencing path of N4**, which lands with or after ADR-0132's watchdog and never before it.

## Decisions answered

All four questions were answered on 2026-12-14, delegated by the owner to the engineering
judgement recorded here; each stays his to overturn. Answering them surfaced **three defects in
this ADR as first written** — the false `fsync` sentence in N1, a holder record in N4 that fenced
nothing, and a `release` that could not tell detaching from destroying. The first two are
corrected in place above, with what the draft said quoted so the round trip is legible; the third
became **N6**, which is now the decision this ADR most needs.

- **Q1 — iSCSI, now.** It is what the appliance in `images/truenas` serves, what libvirt already
  enumerates (`0067-storage-pools.md:58`), and what the provider already speaks with its API major
  pinned. NVMe-oF is the better protocol, is not in the measured path, and — the deciding reason —
  its reservation model is a different one, so adopting it now would mean deciding N4's fencing
  twice before having done it once. The driver is named for the transport, so `nvme-of` can exist
  later without renaming this one.
- **Q2 — the node's vault (`spec.safety.secrets`, ADR-0127), and CHAP is not the boundary.** The
  secret goes where secrets go, because the allowlist's own protection is file ownership. But the
  answer carries a correction to the question: CHAP authenticates the initiator, not the data path,
  and without IPsec it crosses the wire in the clear. The boundary is a dedicated storage network
  plus the target's allowed-initiator list — and since N4 makes that same list the *fence*, it is a
  correctness mechanism as much as a security one, and is to be treated with that weight.
- **Q3 — only `DatabaseServer`, and it must read two fields, not one.** It is the only one of the
  three Kinds that owns a data directory. But ADR-0131 lets the WAL name its own pool
  (`wal: { pool: nvme, size: 50Gi }`, `0131:109`), and a WAL on a share is worse than a data
  directory on a share, because the WAL is where durability lives. N2 now reads `storage.pool` and
  `storage.wal.pool`.
- **Q4 — out of v1, and a second portal is refused by name.** Accepting two portals and attaching
  through one is a claim about availability that the engine does not keep. The reason is now
  stronger than when the question was written: two paths are two sessions, so N4's fence has to
  drop both, and multipath therefore belongs after the fence is proved — not before.
