# ADR-0155: A volume is created in a namespace, and its data is never found by name alone

- **Status:** **Accepted** (2026-12-28, by the owner), the break of D5 included. Built 2026-12-28.
  Measured on a Debian 13 VM (kernel 6.12, arm64) with the real CLI and node API: `default` and two
  other namespaces with one volume name each, on btrfs, LVM-thin, ZFS, CephFS and Ceph RBD (Ceph 18.2,
  one monitor and one OSD); containers and a pod started through the node API, rootless on local
  volumes and as root on CephFS. In each, the data stayed apart, deleting one left the others, and a
  root volume named like another's object was refused. Not measured: more than one node.
- **Date:** 2026-12-28
- **Deciders:** Walter Angolar (owner)
- **Relates to:** ADR-0086 D7 (a name is unique within its namespace), ADR-0040 and ADR-0042 (the
  contract, operations, etags), ADR-0067 and ADR-0081 (storage pools, their ownership stamp),
  ADR-0098 (authorization), ADR-0107 (Proposed; this change is additive under it).

## Context

`CreateVolume` has a `namespace` and refuses every value but `default` with `UNIMPLEMENTED`. A program
that keeps one namespace per project cannot give a project a volume.

The refusal is one `if`. Removing it alone would be a data leak, for reasons read in the code at
`5d866860` (none reproduced yet):

| What is there | What it would do |
| --- | --- |
| The store already has one directory per namespace, `volumes/.ns/<namespace>/<name>`; only shares use it | The place exists. Get, list and delete already serve it |
| A pool names an object by the volume's name, and adopts one it finds if the stamp has the same owner. The owner is the uid and the state root | **`data` of a second namespace would open the data of the first** |
| `open_scoped` puts the namespace in a path without checking it | `..` would leave the store |
| A mount looks in the workload's namespace, then in the node's unscoped root. If both have the name it is refused; if neither has, the volume is created in the root | A volume in `default` could stop, or be mounted by, a workload of another namespace |
| `spec.volumes` of a VM looks only in the root | A VM of `team-a` would get the volume of `default` |
| `system snapshot create --volumes` packs only the root | The new volumes would be missing from the archive, with no word about it |

## Decision

**D1. `CreateVolume` creates in the namespace asked for.** `default` and an empty namespace stay the
unscoped root, so no existing volume moves. Any other namespace uses its own directory. This serves
local volumes and the pool volumes the RPC already provisions; a remote share and `share_of` stay
`UNIMPLEMENTED`. The contract does not change: the field exists.

**D2. The store checks the namespace, not its callers.** Same alphabet as a VM's namespace. A bad one
is `INVALID_ARGUMENT`, and `*` is not a namespace to create in. Reading a namespace that does not
exist does not create its directory.

**D3. In a pool, a volume is its namespace and its name.** `VolumeRequest` and the release carry the
namespace as a type of its own, so a driver that ignores it does not compile. For a namespace other
than `default`:

- the object is called `n-` and 32 hexadecimal digits of the SHA-256 of `<namespace>/<name>`. Joining
  the two names is not enough: both may contain `.`, `_` and `-`, so `a.b` + `c` and `a` + `b.c`
  would be one object. The length also stays inside every driver's limit;
- the stamp's volume is `<namespace>/<name>`, and an object is adopted or released only when it matches.
  A stamp without that field is a volume of the root, so a root volume that happens to have the same
  object name is refused, not opened.

Volumes of the root keep their object name and their stamp.

**D4. A workload's own namespace wins.** When the workload's namespace and the root both have the
name, the mount uses its own, where today it is refused. The refusal guarded a half-done migration of
shares; kept, it would let a name in `default` stop the workloads of every other namespace. In
`default`, where the root and an old share are both its own, it stays refused (DX-1208). A VM's
`spec.volumes` uses the same lookup.

**D5. Through the node API, a workload outside `default` mounts only its own namespace's volumes.** A
name that is not there is `NOT_FOUND` before the operation exists; it is neither taken from the root
nor created there. Without this a namespace would name volumes without bounding who mounts them. The
CLI keeps the fallback and the creation on demand: there the person typing owns the node.

This covers `CreateContainer` and `CreatePod`. It does not cover `ApplyStack`, whose manifests still
put their volumes in the root (see *Left open*), nor a path of the host given as a mount, which only
the node policy `workloadSecurity: baseline` refuses.

**D6. A node snapshot does not leave them out in silence.** With `--volumes`, a local volume of a
namespace is packed and restored like any other. The archive's format number goes up only when it
holds one, so an older engine refuses that archive with the reason, before restoring anything.

**D7. The CLI has the same verb.** `volume create --namespace` works without `--parent`, and
`volume snapshot` takes `--namespace`. A network driver refuses `--namespace`: its credentials file is
named after the volume alone. Volume events name `<namespace>/<name>` outside `default`.

## Consequences

- D5 breaks a node API client that mounts a volume of the root from another namespace. The contract is
  a draft, and the refusal says the rule. It goes in the changelog as a break.
- The operator of a pool sees `n-…` instead of a name. The stamp says which volume it is, and
  `volume ls -A` lists both.
- A namespace separates names and, through the node API, access. It does not separate the files on the
  node: one uid still reads them all.
- Quotas keep the strength they have: measured without root, enforced with it.

## How it will be proved

- Two namespaces, one name, one pool: two objects, and neither reads what the other wrote. The test has
  to fail with the namespace taken out of the stamp and out of the object's name, one at a time.
- An object of the root with the digest's name is refused, and nothing is written to it.
- Delete `data` in one namespace: the other's bytes are the same.
- `..`, `a/b`, `*` and a leading `-` are refused, with no directory left behind.
- Snapshot, destroy the data, restore: both volumes come back.
- Pools: every driver against its fake, and `dir` on a real disk. Ceph needs a cluster; without one the
  status of this ADR says so.

## Left open

- **`kind: Volume` with a namespace.** The manifest accepts one and creates the volume in the root.
  ADR-0086 D7 says it should not. Changing it moves data that exists, so it needs a migration of its
  own.
- **Two nodes and one Ceph cluster.** The owner in a stamp is the same on every node with the same uid
  and state root, so two nodes that create the same volume share one image. That is fencing, and needs
  its own decision before a VM starts from Ceph.
- **`backup create` of a container or a pod.** Its archive names volumes without a namespace, so it
  leaves these out. It says so and names the command that copies them.
- Growing a volume, its snapshots over the node API, and giving one to a VM as a disk.
- A limit on the sum of a namespace's volumes.

## Alternatives considered

- **The client puts the project in the volume's name.** Rejected: works today, but authorization by
  namespace (ADR-0098) would not cover volumes, and 63 characters do not hold two identifiers.
- **Move `default` into its own directory too.** Rejected here: cleaner, but it moves every volume on
  every node for no new capability.
- **Object name `<namespace>.<name>`.** Rejected: ambiguous, as D3 shows, and too long.
- **Only the stamp, with the plain name.** Rejected: the second namespace would be refused a name it
  has every right to use, and would learn that somebody else has it.
