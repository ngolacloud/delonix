# ADR-0122: The build cache records what a step changed, not the whole rootfs

- **Status:** Accepted (2026-12-10, by the owner) — **phase 1 BUILT**: every cache entry is the
  difference one `RUN`/`COPY` made. **Phase 2 PROPOSED**: run the steps on an overlay of those
  differences, so that neither a stage's base nor a cache hit is copied at all.
- **Date:** 2026-12-10
- **Deciders:** Walter Angolar
- **Relates to:** ADR-0113 (the VMfile rootfs is built in the same cached container layers, so it
  inherits this), ADR-0056 (the volatile overlay of ephemeral containers: the overlay mechanics
  phase 2 would reuse), #815 (the completion marker every entry keeps), PR #1331 (the build's CPU
  ceiling, which exposed this as the next cost).

## Context

A rootless `delonix build` runs each stage in a **flat** rootfs: a plain directory the work
container runs in, which `COPY` writes into from the host side. The layer cache sat on top of that
with the simplest possible format: after every `RUN` and `COPY`, a complete copy of the rootfs into
`build-cache/<hash>/rootfs`, and on a hit, a complete copy back into a fresh container directory.
Both copies are `cp -a --reflink=auto`, which on a filesystem with reflinks (btrfs, XFS) costs
almost nothing. On ext4, the filesystem most hosts have, it is a real copy every time.

Measured on the `rust` template (`Dockerfile.prod`, base `rust:1.90-slim-bookworm`, 2026-12-10,
after #1331 lifted the one-CPU ceiling):

| step | copied by the old cache | actually changed |
|---|---|---|
| `RUN cargo build` of the dependencies | 1.24 GB | 395 MB (9 606 files added) |
| `COPY . /src` | 1.24 GB | 0.3 MB |
| `RUN cargo build` of the crate | 1.26 GB | 26 MB |

A `COPY` of one file took 15 s, hit or miss, because a hit cloned the whole rootfs as well. The
cache on the development host had grown to 29 GB. A rebuild where every step hit still took 48 s,
where Docker and Podman take one or two: their layers are differences stacked by overlayfs, and a
hit costs nothing.

## Decision

### Phase 1 (built): an entry is the difference one step made

`crates/adapters/delonix-oci/src/layerdiff.rs`:

1. **Before a step runs for real**, the stage's rootfs is indexed: one `lstat` per entry, path →
   inode, type, mode, owner, size, mtime, ctime. 16 800 entries of the rust base take about 0.5 s.
2. **After it succeeds**, a second index is compared with the first. A path that is gone, or whose
   inode or type changed, is a **whiteout** (only the top of a removed subtree is listed). A path
   that is new, or whose index line differs, goes into **`layer.tar`**, parents first, with owners,
   modes, times, hard links and the extended attributes an image needs (`security.capability`,
   POSIX ACLs, `user.*`). The ctime is the field that cannot be faked: every write, `chmod`,
   `chown`, new hard link or rename moves it, and no syscall sets it back. The new index becomes
   the next step's "before", so a run of misses indexes once.
3. **A hit** stops the work container and replays the entry onto the stage's rootfs: remove each
   whiteout without ever following a symbolic link, then unpack the tar. Nothing that did not
   change is read or written. The next `RUN` starts a new work container over the same directory.

The walks and the unpack run in the mapped user namespace (`__bcindex`, `__bcsnap`,
`__bcapply`), for the reason `__buildtar` does: a `RUN` leaves files of subordinate ids with modes
the invoking user cannot read.

**Format and migration.** The entry is `build-cache/<hash>/{layer.tar,whiteouts,committed}`, and
the hash chain of every stage starts with the link `CACHE:diff-v1`. The old `rootfs/` entries can
therefore never be matched: no build reads an entry of the other format, and the old ones expire
through `system prune` after seven days unused (or at once with `--build-cache`).

**What is not cached.** A step that leaves a new character or block device (a user namespace may
not create one, so the layer could not be applied) or a new FIFO (the `tar` crate unpacks one as a
regular file). The step is not saved and runs again on the next build; the build itself is not
affected. Sockets are skipped, as image layers do.

**A hit that fails halfway** leaves the rootfs in neither state, so the build stops with an error
that says to run it again, and the entry is removed so that the next build runs the step.

### Phase 2 (proposed): run the steps on an overlay of the differences

Phase 1 still copies two things: the stage's base rootfs, prepared as a full directory on every
build (`prepare_rootfs_flat`, 5 to 16 s for the rust base), and, on a hit, the step's own files
(the 395 MB of the dependency build are unpacked again). Docker pays neither, because a container
sees its layers through overlayfs and a hit only adds a lower layer.

The proposal: keep each entry's difference **unpacked** next to its tar, and run each step on an
overlay whose lower layers are the image's layers and the differences so far, with an empty upper
directory that becomes the step's own difference. A hit then costs one more lower directory; the
packaging can emit one OCI layer per step instead of one squashed layer. It needs, before code:

- a spike that rootless overlayfs (kernel ≥ 5.11, as ADR-0056 already relies on) accepts the
  stacking depth of a long Delonixfile, and the fallback for kernels where it does not;
- `COPY` writing into the upper directory and resolving paths through the merged view (today it
  writes into the flat directory);
- the whiteout encoding of an overlay upper (`0/0` character devices, which a user namespace
  cannot create but overlayfs creates for us) translated to and from the `whiteouts` list.

It stays proposed until the owner decides it, with the spike's measurements.

## Built — measured

The `rust` template's `Dockerfile.prod`, built three times in a row in a fresh project: cold, then
again with nothing changed, then after a one-line edit of `src/main.rs`. Release binaries, run one
after the other on the same host (2026-12-10, load average 3 to 19 from other sessions).

| | before: installed binary, whole-rootfs cache | after: this cache |
|---|---|---|
| cold build | 266 s | 93 s |
| rebuild, every step a hit | 142 s | 75 s |
| rebuild after a one-line edit | 231 s | 59 s |
| cache written by the three builds | 12 286 MiB (11 entries) | 435 MiB (7 entries) |

Read with three cautions:

- **The "before" binary predates #1331** (it still prints the `○` plan and builds the old
  three-`RUN` template), so its cold and edit rows also pay the one-CPU ceiling. The fair row is the
  all-hit rebuild, where nothing compiles. Measured before #1331 landed, on a quiet host, the
  whole-rootfs cache rebuilt with every step a hit in 48 s.
- **A hit right after a heavy build is slower than a hit on a settled host.** In the run above the
  dependency layer (395 MB) took 47 s to replay and the packaging 16 s; on later all-hit rebuilds
  of the same project the replay took 4.8 s, the packaging 0.7 to 0.8 s, and the whole rebuild
  about 10 s. The packaging was split with timing marks (the rootfs tar takes 0.1 to 0.35 s) and
  the slow case did not come back. It is consistent with the writes of the build just before still
  being flushed, but that was not proved.
- **7 entries, not 8.** The last build's `COPY --from` produced the same bytes as the first, so it
  was a hit, not a lost save. Every save of the three builds succeeded.

Tests: `crates/adapters/delonix-oci/src/layerdiff.rs` replays a changed tree onto an untouched twin
and compares the two (contents, modes, owners' set-uid bit, hard links, symbolic links, a file
replaced by a directory, a removed subtree), checks that a one-file step yields a one-file layer,
that a whiteout never follows a symbolic link out of the root, that a new FIFO makes the step
uncacheable, and that a `user.*` attribute travels with its file.

## Consequences

- The cache stops growing by a full rootfs per step: an entry is the size of what its step did.
- A step's result now depends on the index being right. A change the index cannot see (same inode,
  size, mode, owner, mtime and ctime) is not possible from user space, but a filesystem that does
  not keep ctime would break it; the cache is rootless-only and runs on the user's local
  filesystem, where it is kept.
- `FROM <stage>` still clones the earlier stage's rootfs with `cp -a --reflink=auto`. Phase 2
  removes that clone too.
