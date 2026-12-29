# ADR-0158: A volume grows in place, and a snapshot restores into a new one

- **Status:** **Proposed** (2026-12-28). Nothing is built.
- **Date:** 2026-12-28
- **Deciders:** Walter Angolar (owner)
- **Relates to:** ADR-0067 D2 (it sketched `resize`, `snapshot` and `clone_from` on the pool port; none
  was built), ADR-0155 (a volume is its namespace and its name), ADR-0081 (Ceph), ADR-0120 (what
  authorises destroying a backup), ADR-0106 (plan digests, the other half of the same request).

## Context

`VolumeService` creates, reads, lists and deletes. A client cannot grow a volume or take a snapshot of
one. The CLI has `volume snapshot`, which is not enough to expose as it is.

| What is there | How it is known | Why it matters here |
| --- | --- | --- |
| A bigger `size` for a volume already in a pool changes the record and not the object: every driver returns the object it finds without looking at its size | Read in the five drivers | The engine says 20 GiB and the disk has 10. It is a defect today, in `kind: Volume` and in `volume create --pool` |
| A snapshot is a `tar.gz` of the files, in the volume's directory on the node | Read, `mapped.rs` | For a pool volume it leaves the pool and fills the node's disk. For an RBD volume there are no files to pack |
| That `tar.gz` is made while workloads write, and the CLI calls it crash-consistent | Read | It is not: two files are copied at two different moments |
| Restoring clears the volume and unpacks over it | Read | A mistake destroys the data that was good |
| `volume rm` deletes a volume's snapshots with it, without a word | Read | What was meant to undo a mistake goes with it |

## Decision

**D1. `ExpandVolume` only grows.** It takes the new size. A smaller one is `INVALID_ARGUMENT`; the same
one succeeds and does nothing. A volume with no size is refused with `FAILED_PRECONDITION`, because
giving it one is a limit and not growth. It works with the volume in use, and it obeys the
administrator's `maxVolumeBytes` and the pool's overcommit like a new volume. `etag` is honoured.

**D2. The object grows first and the record last.** The driver reads the object's own size, never the
record's, so asking again finishes what was interrupted and repairs a volume whose record is already
ahead. `kind: Volume` and the CLI go through the same function. A smaller `size` in a manifest is
refused instead of written down.

| Backend | How it grows | Its filesystem |
| --- | --- | --- |
| Local, `dir` | The recorded limit | Nothing to do |
| btrfs | The qgroup limit, where the engine sets one | Nothing to do |
| ZFS | `refquota` | Nothing to do |
| LVM-thin | `lvextend` | The engine grows the ext4 it made, mounted |
| CephFS | `subvolume resize --no_shrink` | Nothing to do |
| Ceph RBD | `rbd resize` | The user's, inside the disk |

**D3. A snapshot is the pool's own.** In a pool it is made by the backend, at one instant, with the
workloads running, and lives in the pool. It equals a power cut at that moment: a good filesystem or
database recovers, and memory is not in it. The response says so.

**D4. Where the backend cannot do that, a volume in use is refused.** A local or `dir` volume is copied
file by file. Over the node API, that is `FAILED_PRECONDITION` while a running workload has it mounted,
and names the workload. A client that ignored a warning would find out on the day it restores. The CLI
keeps allowing it and stops calling it crash-consistent.

**D5. A restore creates a new volume and never writes over one.** `RestoreVolumeSnapshot` takes a name
that must not exist, in the same namespace and pool. The result depends on nothing: deleting the source
or the snapshot leaves it whole. So an RBD clone is flattened, CephFS makes its full copy, and ZFS
copies the files, since a ZFS clone would hold its snapshot forever. The operation ends when the copy
does. The CLI's restore over the volume stays, for the person who owns the node.

**D6. A snapshot belongs to one volume and is found by its stamp.** Its name is unique in the volume. A
snapshot made by other tools is not listed and never deleted. On LVM, where a snapshot is a volume of
its own, its object name is a digest of namespace, volume and snapshot, as ADR-0155 D3 does.

**D7. A volume with snapshots is not deleted by accident.** `DeleteVolume` answers `CONFLICT` and names
them; `force` deletes them too. `volume rm` does the same with `--force`. This is a break of the CLI.

**D8. The space a snapshot takes is said or absent, never zero.** ZFS and RBD can tell. btrfs without
quotas, LVM-thin and CephFS cannot, and the field is not sent.

## Contract

Additive: `ExpandVolume`, `CreateVolumeSnapshot`, `ListVolumeSnapshots`, `RestoreVolumeSnapshot` and
`DeleteVolumeSnapshot`, each mutation returning an `Operation` with `request_id`. `VolumeSnapshot` has
its name, its time, the volume's size at that moment, whether it was taken at one instant, and
`optional used_bytes`.

The privileged helper gains the same operations. It takes names, never a device or a path, and checks
them itself. An older helper refuses an operation it does not know. This surface needs a security review
before it merges.

## Consequences

- Restoring costs the volume's space and the time of a full copy. A thin clone would be instant, and
  would tie three objects together.
- A local volume that is always in use has no snapshots over the API. Stop the workload, or put it in a
  pool.
- A pool with many snapshots fills without any volume growing. The existing limit still refuses new
  volumes at 95%, and it will refuse new snapshots too.
- The port gains five methods with no default, so a driver that forgets one does not compile.

## How it will be proved

- On real btrfs, LVM-thin, ZFS, CephFS and RBD, with a container writing: grow, and the space is there
  inside the container; snapshot, write, restore beside, and the new volume has the old bytes while the
  source keeps the new ones.
- Delete the source and the snapshot; the restored volume reads the same.
- Kill the engine between the object and the record of a growth; asking again ends right.
- A snapshot made by hand in the pool is not listed and survives everything.
- Two namespaces with the same volume and snapshot names: neither touches the other's.

## Left open

- **Several disks of one VM at the same instant.** It needs VM disks in Ceph, which waits for its own
  ADR. Nothing here prevents it.
- `kind: Snapshot` in a namespace, together with `kind: Volume` (ADR-0155).
- A maximum number of snapshots per volume, and an expiry. A client can count them.
- Copying a snapshot to another node or outside.

## Alternatives considered

- **Serve the CLI's `tar.gz` as it is.** Rejected: it leaves the pool, cannot do a block volume, and is
  not one instant.
- **Restore over the volume, with a confirmation field.** Rejected: beside is always safe, and swapping
  the volume of a workload can be undone.
- **Pause the workloads during the copy of a local volume.** Rejected as something nobody asked for: the
  pause lasts as long as the copy. It can come later, asked for by name.
- **Allow shrinking where the backend can.** Rejected: it loses data, and only some could.
