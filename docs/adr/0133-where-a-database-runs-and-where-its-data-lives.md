# ADR-0133: Where a database runs and where its data lives — placement is declared, and a placement that cannot meet the declared guarantee is refused

- **Status:** Accepted (2026-12-14, by the owner) — nothing built; **P1–P6 all answered** on
  2026-12-14. The owner delegated them to the engineering judgement recorded below, and accepted
  it; each stays his to overturn.
- **Date:** 2026-12-14
- **Deciders:** Walter Angolar
- **Extends:** ADR-0131 (`DatabaseServer`, `Database`, `DatabasePooler` — this ADR adds two
  fields to `DatabaseServer` and changes none of its twelve answered decisions).
- **Relates to:** ADR-0067 (storage pools and the administrator's allowlist), ADR-0081 (native
  Ceph: four surfaces of one cluster, reached through the storage `Run` port), ADR-0120 D4
  (what a `Replace` destroys that no manifest can rebuild), ADR-0088 (the update classes),
  ADR-0123 (the written Kinds and their translation to Kubernetes), ADR-0132 (the failover
  watchdog), `AGENTS.md` §«IaC nativo».

## Context

ADR-0131 gives a database a `backend` — `engine`, `kubernetes` or `external`. What it does not
give is the two things a DBA decides before anything else: **on what the service runs** and **on
what the bytes land**.

Measured on the tree, 2026-12-14, before proposing any field — because two thirds of this
request turn out to be already expressible, and the honest ADR is the one that says which third
is not:

| the request | what already exists | what is missing |
|---|---|---|
| run it in a container | `backend: engine` with the `Container` runtime; it is the default | nothing |
| run it on the Kubernetes cluster | `backend: kubernetes` (ADR-0131), the operator path | nothing — it is a `backend`, not a new field |
| **run it in a VM** | `kind: VirtualMachine` exists in the catalog (`kinds.rs`), with provider backends | **a database cannot ask for it**: `backend: engine` implies a container |
| data on a normal volume | `kind: Volume` on a `StoragePool` whose driver is `dir`, `btrfs`, `zfs` or `lvm-thin` | nothing |
| data on a network volume | real providers exist — `delonix-provider-ceph` (`rbd`, `cephfs`) and `delonix-provider-truenas` (the dataset, its quota, its share) | nothing in the mechanism |
| **the DBA declaring what the storage must deliver** | the pool's *driver name* | **the guarantee**: a document can name `pool: data` and learn nothing about what that pool can do |

So the gap is not «no VM support» and not «no network storage». It is that **a database cannot
say where it runs**, and that **nobody can say what the storage underneath it must deliver** —
the choice is expressed as a mechanism (a driver name) instead of as an intent.

That second gap is the one that bites. A pool called `data` may be a directory on the root disk
or a Ceph RBD image across a 10GbE fabric. `synchronous: quorum` on the first is a promise the
hardware cannot keep, and nothing in the engine today notices: the apply succeeds, and the
operator finds out under load.

## Decision

Two fields on `DatabaseServer`, and one refusal.

```yaml
spec:
  backend: engine
  placement:
    runtime: vm                     # container (default) | vm — `backend: kubernetes` is the third way
    node: kaeso-sys-01              # optional; otherwise the scheduler's business
  storage:
    pool: fast-rbd
    size: 200Gi
    wal: { pool: nvme, size: 50Gi }
    requires:                       # the intent, checked against the pool — not a wish
      durability: replicated        # local | replicated
      minIops: 3000
      maxCommitLatency: 2ms
```

### D-core: `runtime: vm` is a placement, not a second engine

A database on a VM is the same `DatabaseServer` document, with the same roles, parameters,
`access`, backups and watchdog. What changes is the thing the engine creates underneath: a
`kind: VirtualMachine` with its disks instead of a container with its volumes. Every other field
keeps its meaning, which is the whole reason this is a placement field and not a fourth
`backend`.

It earns its place for reasons that are a DBA's, not an architect's: a VM gives the database its
own kernel — its own page cache behaviour, its own I/O scheduler, its own `vm.dirty_ratio`,
`shared_buffers` sized against memory nothing else shares, and huge pages that no co-tenant can
fragment. Those are the knobs a tuned PostgreSQL actually depends on, and in a shared kernel they
belong to the host, not to the database.

The cost is equally plain and is written here rather than discovered: a VM boots in seconds
rather than milliseconds, cannot share the host page cache, and puts the storage one layer
further away. `runtime: container` therefore stays the default.

### D-core: the storage guarantee is checked, not believed

`storage.requires` is the field this ADR exists for. It is **not** a request to a scheduler and
**not** a QoS setting: it is a claim the apply verifies against the pool before creating
anything, and refuses when the pool cannot meet it.

- `durability: replicated` is satisfied by a pool whose driver replicates (Ceph RBD, a TrueNAS
  dataset with its own redundancy) and refused on `dir`, `btrfs`, `zfs` and `lvm-thin` on a
  single host — those are `local`, whatever the filesystem does underneath, because one host is
  one failure domain.
- `minIops` and `maxCommitLatency` are compared against the pool's **measured** figures, taken
  by the probe the storage port already defines (`StoragePoolDriver`: probe, allocate, release,
  usage), not against a number an administrator typed. A pool with no measurement is a pool that
  cannot satisfy a `requires`, and the refusal says so — rather than passing because nobody
  looked.

This is what turns «autonomy for the DBA» into something other than a longer form to fill in. The
DBA writes the guarantee the database needs; the administrator owns which pools exist and what
they can do (ADR-0067's allowlist is unchanged); and the engine is the thing that refuses to put
one on the other when the numbers do not meet.

### D-core: the combinations that are refused by name

Interoperability without forcing the operator means the engine knows which combinations cannot
work, instead of letting them be assembled and fail later. Refused at load, each with the field
that caused it:

| combination | why it is refused |
|---|---|
| `runtime: vm` + a pool whose driver is only reachable from the host | the VM cannot see the volume; a `dir` pool under the host's root is not a disk a guest can attach |
| `durability: local` + `highAvailability.replicas > 0` | replicas on one failure domain are a copy, not redundancy; the document asks for HA and the storage denies it |
| `durability: local` + `failover: automatic` (ADR-0132) | promoting inside one failure domain promotes into the failure |
| `synchronous: quorum` + `maxCommitLatency` the pool cannot meet | synchronous commit cannot be faster than the slowest device it waits for; the honest answer is a refusal at apply, not a slow database |
| `backend: kubernetes` + `placement.runtime` | the operator places its own pods; the field would be read by nobody, and a field read by nobody is a lie |

### D-core: the update classes

- **`replace`, and refused by `replace_loss`** — `placement.runtime`. Moving a database from a
  container to a VM is a dump, a restore and a cutover, not a field edit. ADR-0131 already makes
  `DatabaseServer`'s `replace_loss` `Always("a database server and every database on it")`, so
  this refusal is inherited rather than invented.
- **`live`** — `storage.requires`. Tightening it is a re-check, and a document whose pool no
  longer meets the guarantee is a drift finding with the numbers printed, not a silent pass.
  This is the one that makes a pool's degradation visible: a Ceph cluster that lost a replica
  stops meeting `durability: replicated`, and the next plan says so.
- **`replace`** — `placement.node`, which is a move.

A plan that refuses prints the measurement, because a refusal without a number is an argument:

```
DatabaseServer/shop-pg
  storage.requires.maxCommitLatency  2ms        REFUSED
    pool 'data' (driver dir, local): measured commit latency 11.4ms, durability local
    satisfied by: fast-rbd (replicated, 0.9ms), nvme-local (local, 0.3ms)
```

## Decisions answered

Answered 2026-12-14 on the owner's instruction, and written into the decision above. Five of the
six had a recommendation already; **P3**, **P4** and **P5** did not, and their reasoning is
spelled out because the choice was not obvious.

- **P1 — `runtime: vm` is specified here and built after ADR-0131's F4.** The shape must be
  fixed while nobody writes these documents; the VM path is the larger build and does not block
  the container one.
- **P2 — a `requires` that stops being met reports drift**, and refuses only the changes that
  depend on it. Refusing every apply on a degraded Ceph cluster would block the very change that
  repairs it, which is the opposite of resilience.
- **P3 — raw numbers in v1; a named class later, as a pure alias.** A class (`gold`, `silver`) is
  an indirection whose meaning drifts per host, and «gold» in one data centre is not «gold» in
  the next — yet the plan has to print numbers anyway, because a refusal without a number is an
  argument. So the numbers are the contract, and a class, when it comes, resolves to them at load
  and prints as them. Shortening the document is worth doing after there are enough pools to name,
  not before.
- **P4 — only the driver's own replication satisfies `durability: replicated`.** A `zfs` or
  `btrfs` pool on a host whose redundancy the administrator declares stays `local`, with the
  declaration recorded as an annotation and not as a guarantee. The reason is the whole point of
  this ADR: `requires` exists to replace a claim nobody checked with a measurement, so accepting
  an unverifiable claim inside it would reintroduce exactly what it removes. A host with RAID
  underneath is still one failure domain for anything that takes the host away.
- **P5 — a pool with no measurement refuses any `requires`**, and the administrator runs the
  probe explicitly (`delonix storage probe <pool>`). Probing at apply time writes to the pool and
  makes the duration of an apply depend on a device nobody chose to exercise at that moment; a
  database's apply is the worst place to discover that a probe takes forty seconds. The refusal
  names the command, so the path forward is in the error.
- **P6 — `placement` stays on `DatabaseServer` in this ADR.** The generalisation to every Kind
  that runs something is almost certainly right and is deliberately not decided here: it would be
  a field on the whole catalog, and it deserves to be a decision rather than a side effect of a
  database ADR.

## Phases

| phase | content | gate |
|---|---|---|
| P-F1 | this ADR accepted with P1–P6 answered | — |
| P-F2 | `storage.requires` against pools that already measure: the check, the refusal with its numbers, the drift finding | a `dir` pool refuses `durability: replicated` by name, and a Ceph pool satisfies it, both measured |
| P-F3 | the refused combinations above, at load | each row of that table has a test that names the field |
| P-F4 | `placement.runtime: vm`: the `VirtualMachine` and its disks, the generated Config and Secret unchanged | a consumer `Pod` reaches a database on a VM with the same document it used for a container |
| P-F5 | `placement.node` and its interaction with the watchdog's observers (ADR-0132) | a witness is not placed on the node it observes |

## Consequences

- A DBA declares intent and the engine refuses what cannot meet it. That is the difference
  between infrastructure as code and infrastructure as hope.
- The engine takes on an obligation it did not have: to know what its storage pools actually
  deliver, measured. Pools with no measurement become visibly second-class, which will be
  unwelcome and is correct.
- `runtime: vm` makes a database the first workload that moves between a container and a VM by a
  field. Because that move is refused as a `Replace`, the promise stays small: the field decides
  where a database is *created*, not where it travels.
- P6 is the real question behind this ADR. Placement is not a database concept, and the first
  Kind to get it will be the precedent for all of them.
