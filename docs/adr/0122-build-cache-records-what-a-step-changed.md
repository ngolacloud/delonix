# ADR-0122: The build cache records what a step changed, not the whole rootfs

- **Status:** Accepted (2026-12-10, by the owner) — **phase 2 BUILT** (2026-12-10, by the owner's
  decision to build it): a rootless stage is a stack of read-only layers, every step that changes
  the tree runs on an overlay of that stack, and its upper is the cache entry; neither a stage's
  base nor a cache hit is copied. **Phase 1** (an entry as a tar of the step's difference, replayed
  onto a flat rootfs) was built first and is replaced by phase 2; its section stays as the record.
- **Date:** 2026-12-10
- **Deciders:** Walter Angolar
- **Relates to:** ADR-0113 (the VMfile rootfs is built in the same cached container layers, so it
  inherits this), ADR-0056 (the volatile overlay of ephemeral containers: the overlay mechanics
  phase 2 reuses), ADR-0037 (the incremental `lowerdir+` mount, which bounds the stack), #815 (the completion marker every entry keeps), PR #1331 (the build's CPU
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

### Phase 1 (built, then replaced by phase 2): an entry is the difference one step made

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

### Phase 2 (built): run the steps on an overlay of the differences

Phase 1 still copied two things: the stage's base rootfs, prepared as a full directory on every
build (`prepare_rootfs_flat`, 5 to 16 s for the rust base), and, on a hit, the step's own files
(the 395 MB of the dependency build were unpacked again). Docker pays neither, because a container
sees its layers through overlayfs and a hit only adds a lower layer. Phase 2 does the same, with
the overlay machinery the engine's rootless containers already run on
(`bins/delonix/src/cmd/build/layers.rs`):

1. **A stage is a stack** of read-only directories, highest first: the base image's extracted
   layers (shared with every container of that image), the image's non-root owners as a layer of
   their own (ADR-0062; cached by the image's identity), then one directory per step that changed
   the tree. `FROM <stage>` starts from the same stack, and nothing is cloned.
2. **A step that runs** gets `<root>/containers/<id>/` laid out as an overlay of the stack with an
   empty `upper/`, mounted `volatile`. A `RUN` runs in a work container of its own, whose init
   mounts the overlay as any rootless container's does; a `COPY`, the owners and the packaging run
   in a child that unshares a mount namespace and mounts it there (`__ovlrun`), root over the
   build's user namespace (`reexec_userns`, which also serves a single-uid host).
3. **When the step ends** the overlay goes away and its `upper/`, which holds exactly what the step
   wrote, removals included as overlayfs's own whiteouts and opaque directories, is renamed into
   the cache as `build-cache/<hash>/diff` and put on top of the stack. Without the cache it stays
   in the step's directory until the build ends.
4. **A hit** puts the entry's `diff/` on top of the stack. Nothing is read or written.
5. **The packaging** tars the whole stack, seen through one more overlay, into the image's one
   squashed layer, as before.

**Format and migration.** The chain starts with `CACHE:overlay-v1`, so the phase-1 entries
(`layer.tar` + `whiteouts`) can never match, and they expire through `system prune` like the
whole-rootfs ones before them. An entry is `build-cache/<hash>/{diff/,committed}`, published by a
rename after the marker is written (#815); one without the marker is removed on sight.

**Root mode is unchanged**: one overlay per stage, mounted on the host, written in place, never
cached.

#### The spike, measured before the code (this host, kernel 7.0, 2026-12-10)

- **Stacking.** An overlay whose lower is the upper of an earlier one honours that upper's
  whiteouts (character devices `0:0`) and opaque directories, and a third mount on top writes only
  its own changes. In a user namespace the kernel reads and writes `user.overlay.*` without the
  `userxattr` option. Depth is bounded by `lowerdir+` (ADR-0037) at 500; a stage deeper than that
  is refused with the count.
- **Sync on unmount.** Unmounting an overlay after 2.6 GB of writes took 12.9 s; with `volatile`,
  0.01 s. The steps' overlays are `volatile`, which is no weaker than phase 1, whose tar was never
  synced either: a power loss can leave an entry whose files did not reach the disk.
- **A container per `RUN`.** `run --rm debian true` took 0.15 to 0.32 s. Phase 2 starts one work
  container per `RUN` that runs (its upper has to stop changing to become a layer); phase 1 started
  one per stage.
- **Who can write through the overlay.** The invoking user reaches a mount held by a child through
  `/proc/<pid>/root`; a sibling user namespace gets `EACCES`. That is why a `COPY` runs in the
  child that mounts the overlay rather than through it from outside.

## Built — measured

### Phase 2

The `rust` template's `Dockerfile.prod` in a fresh project, built cold, then again with nothing
changed, then after a one-line edit of `src/main.rs`; the phase-1 and phase-2 release binaries one
after the other on the same host (2026-12-10, both with the CPU ceiling of #1331 lifted).

| | phase 1 | phase 2 |
|---|---|---|
| cold build | 74.1 s (load 4.1) | 84.8 s (load 13.8) |
| rebuild, every step a hit | 4.7 s | 1.2 s |
| rebuild after a one-line edit | 25.8 s | 24.8 s |
| cache written by the three builds | 435 MiB | 445 MiB |

The cold and edit rows are the compiler's, and the difference between their columns is within
the host's load (4.1 for phase 1, 13.8 for phase 2). To see the cache alone, a
synthetic Dockerfile: `FROM rust:1.90-slim-bookworm`, a `RUN` that copies 567 MB, a one-file
`COPY`, a small `RUN`, and a `FROM scratch` stage that takes one file of it, so the packaging is
small. Two rounds per binary, alternating, load 8 to 29 from other sessions:

| | phase 1 | phase 2 |
|---|---|---|
| hit on the 567 MB layer | 0.5 to 22.2 s (the layer replayed) | 0.0 s |
| rebuild, every step a hit (6 runs each) | 12.6 to 68.4 s | 0.4 to 1.8 s |
| cold build, `--no-cache` (3 runs each) | 6.0, 10.1, 11.1 s | 7.7, 8.8, 18.1 s |

What phase 2 costs: each `RUN` that runs pays the start and stop of a work container of its own.
Ten `RUN true` on `debian:bookworm-slim`, `--no-cache --network none`, then a `FROM scratch`
stage:

| | phase 1 | phase 2 |
|---|---|---|
| load 14 to 15 | 1.3 s: the first `RUN` 0.4 s, the other nine 0.0 s | 2.9 s: every `RUN` 0.2 to 0.3 s |
| load 35 to 57 (other sessions' compilers) | 41.0 s, the first `RUN` 10.5 s | 82.3 s, every `RUN` 2.6 to 13.0 s |

At ordinary load that is the price of `run --rm` (0.4 to 0.7 s measured at load 16), paid per
`RUN` instead of per stage; on a saturated host a container's start degrades with everything
else, and a Dockerfile of many small `RUN`s feels it. A hit costs nothing, and the base rootfs is
no longer prepared (phase 1's 5 to 16 s per stage on the rust base).

### Phase 1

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

- The cache stops growing by a full rootfs per step: an entry is the upper its step left.
- A hit, `FROM <stage>` and a stage's base cost no copy at all; the packaging still reads the
  whole stack once to write the image's squashed layer. Emitting one OCI layer per step instead is
  now possible (each step's directory is a layer) and left for a later decision.
- Every `RUN` that runs starts a work container of its own, 0.2 to 0.3 s at ordinary load and
  seconds on a saturated host; root mode keeps one per stage. Sharing one container across the
  `RUN`s of a stage would need the overlay's upper to change under a live mount, which overlayfs
  does not do.
- A rootless build needs what a rootless container already needs: an unprivileged overlay mount in
  a user namespace (the engine's kernel floor, ADR-0037). The phase-1 index, tar and replay
  (`layerdiff`, `__bcindex`, `__bcsnap`, `__bcapply`) are gone with the flat tree.
- The overlays are `volatile`: a power loss during a build can leave an entry whose files did not
  reach the disk, as phase 1's could. `system prune --build-cache` removes them all.
