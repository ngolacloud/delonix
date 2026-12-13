# ADR-0125: An image's owners are a layer every container shares, not a pass each new container repeats

- **Status:** Accepted (2026-12-11, by the owner). **BUILT** (2026-12-11): the layer is built
  once per image (mounted `volatile`) and stacked by every rootless container of the `delonix`
  binary. All eight validation steps were measured live and pass. Step 7 passed only after the
  id map entered the layer's key (2026-12-11). Step 5's second half passed once a prune fix
  reached `develop`; step 8's time was taken on a calm host, and step 3's setuid and haproxy
  checks were run (all 2026-12-13; see Implementation).
- **Date:** 2026-12-11
- **Deciders:** Walter Angolar
- **Relates to:**
  - ADR-0062: the owners index and its per-container pass. This ADR reopens the cost that ADR named and set aside.
  - ADR-0122 phase 2: the build already stacks an image's owners as a layer of their own, `layers::add_owners`.
  - ADR-0056: the overlay a rootless container runs on.

## Context

Rootless, every layer is extracted with every entry owned by the user who runs the engine
(ADR-0062 M5). The ownership the image recorded is kept in an **owners index**: one sidecar per
layer, merged per image and written beside each container as `overlay-owners`. The container's
init applies that index once, after `pivot_root` (`apply_image_owners`), with one `lchown` per
entry. A marker, `overlay-owners.applied`, stops a later start from doing it again. Since P2 of
ADR-0062 the index applies to root containers as well. Their entrypoints commonly drop to the
image's user (`gosu`, `su-exec`).

The container's root filesystem is an overlay of the image's layers. A `lchown` on an entry that
lives in a lower layer copies the entry up into the container's write layer. For a file, that is
a copy of its data. ADR-0062 named this cost and accepted it: "for an image that ships a large
tree owned by its user (`COPY --chown`) it is that tree, once per container".

### What it costs, measured

All measurements: one host, Ubuntu with kernel 7.0.0-44, rootless with subuid, engine
`a61eacbce`, image `rabbitmq:4.0-management-alpine` (77 MiB). The image declares no `USER`; its
entrypoint drops to `rabbitmq` (uid 100). The image's owners index is 136 083 bytes.

**M1 — a saturated disk (2026-12-11, about 11:30).**
- Conditions: another session's `cargo test` was writing about 100 MB/s. `/proc/pressure/io` read
  `full avg60=66`.
- In gdg-lab, `compose up` recreated the containers and gave up after 434 s:
  `'gdg-lab-rabbitmq' never became healthy after 6 attempt(s)`.
- The rabbitmq container created at 11:33:14 had still not started its entrypoint at 11:36:39:
  - its PID 1 was still the engine's init (`delonix netns run`);
  - one thread was in state D on `jbd2_log_wait_commit`, in syscall 94 (`lchown`);
  - `strace` on it showed one `lchown(…/opt/rabbitmq/plugins/…, 100, 101)` after another;
  - `delonix logs` was empty, so the entrypoint had written nothing.
- It became healthy on its own at 11:40:57. A second `compose up` then finished in 34 s.

**M2 — a calm disk (2026-12-11, 11:52; `full avg10` about 1 %, load about 1.5).** Three runs of
each:

| | `run -d` returns | RabbitMQ reports `Server startup complete` |
|---|---|---|
| rabbitmq, new container | 1265, 1347, 2331 ms (and 2235, 2512 ms in a second series) | 7.6, 7.7, 8.7 s |
| the same container, stopped and started again (the pass is skipped) | 94, 80, 85 ms | 6.2, 7.6, 6.7 s |
| `redis:7.4-alpine`, new container (owners index of 67 bytes) | 96, 89 ms | — |

- After the pass, the new container's write layer held 1554 files, 40–41 MB, every time.
- About 2 s of a new rabbitmq container's start is the pass. The figure comes from comparing the
  runs above, not from a trace: `strace -f` of `delonix run` returned 1 through the user
  namespace re-exec.

**M3 — the cheaper way out is refused.**
- With overlayfs's `metacopy=on`, a chown copies only the metadata, not the data.
- An unprivileged overlay mount refuses it on this kernel:
  `unshare -rm` followed by `mount -t overlay … metacopy=on` returns `EINVAL`
  ("wrong fs type, bad option").

### What follows from it

- The cost is paid per container, not per image. Every `run`, and every container that
  `compose up` recreates because its definition changed, pays it again.
- It grows with what the image gives to non-root owners. On a busy disk it grows with the disk's
  queue: here it went from 2 s to minutes. It happens before the entrypoint, so the logs are
  empty while it lasts, and a health gate on top of it times out (M1).
- Docker and Podman do not pay it, because they extract each layer with its tar ownership.

## Decision

**D1 — an image's owners become one more read-only layer, built once.**
- The layer holds exactly the entries the merged owners index names, with their real owners and
  modes. It is built the way the build already builds it (`layers::add_owners`, ADR-0122
  phase 2): an overlay of the image's layers, mounted in the engine's mapped user namespace,
  where `lchown` takes container ids. Its upper becomes the layer.
- It is built on the first use of the image, and it is the same layer for every container of
  that image.
- It is keyed by a hash of the lower stack it was built on together with the merged index, not
  by the image id. The index alone is not enough: the same index over other layers copies other
  files. Two images with the same layers and owners share it.

**D2 — a container stacks it, and the per-container pass stops.**
- The owners layer goes on top of the image's layers in the container's `overlay-lowers`.
- A marker beside it, `overlay-owners.layered`, tells the init to do no `lchown` on the root
  filesystem.
- `overlay-owners` is still written and still read: ADR-0062 D3 needs it to give an empty named
  volume to whoever the image gives its mount point to. Pre-writing `overlay-owners.applied`
  instead, as first proposed, would have emptied the index for that rule.

**D3 — the layer belongs to the image store, not to the build cache.**
- It lives beside the extracted layers, under the image store's root, so `system prune`'s
  seven-day expiry of build-cache entries never removes a layer a container stands on.
- It is removed when a lower it was built on goes. Those lowers are recorded inside it, and
  `system prune` keeps a lower that an image, a mount or a container's `overlay-lowers` names, so
  the layer stays as long as the image does. A container already standing on it pins the same
  lowers, so `image rm --force` with a container still there leaves it in place.
- It is removed through the mapped user namespace, the way build-cache entries are, because its
  files belong to sub-ids. `system df` counts it as a lower bound, as it already does for those.
- The build stops keeping its own copy as a cache entry and stacks this same layer.

**D4 — the pass stays as the fallback, unchanged.** If the layer cannot be built, the container
gets the pass, as today. Building one needs the `delonix` binary's mapped user namespace (a
re-exec of itself). So the fallback covers three cases:

- a failed build of the layer;
- a host with a single-id map, where no second owner exists;
- a container created by a process that is not that binary (`delonix-cri`, `delonix-node-api`).

Root mode is not changed; it was not measured here.

## Why the objection in ADR-0062 does not apply to this layer

ADR-0062 set aside "writing the real owners to disk in the layer store". Every reader of the
store would then have to cope with files it does not own: the flat export that `build` copies
from, the flat→overlay migration, the scanner, `system df`, and every removal.

This proposal leaves the image's layers as they are. It adds one derived layer that none of
those readers reads:

- the export, the scanner and the migration read the image's layers;
- `image save`, `push` and `commit` pack the image's layers or a container's view;
- what remains, `system df` and removal, already handles sub-id-owned trees for the build cache
  since ADR-0122 phase 2.

## Alternatives considered

- **Keep the pass.** It costs about 2 s per new container on a calm disk and minutes on a busy one (M1, M2).
- **`metacopy=on`.** This would copy only metadata. An unprivileged mount refuses it (M3).
- **Real owners in the image's own layers** (ADR-0062's set-aside alternative). This removes
  the cost too, but every reader of the store changes. D1 gets the same result for containers
  and touches none of those readers.
- **idmapped mounts.** These would show shifted ownership without writing anything. Creating one
  needs privilege over the filesystem the layers live on (the host's ext4), which a rootless
  engine does not have. This is from the kernel's rules for `mount_setattr`; it was not measured
  here.
- **Apply the pass in the background, after the entrypoint starts.** The entrypoint would race
  the ownership it depends on (a `gosu` drop into a directory still owned by root).

## Consequences

- A new container of an image with owners starts as fast as one of an image without them. The
  pass's cost moves to the first use of the image, once, and becomes a layer of the same size
  (41 MB for rabbitmq).
- Disk: today every container of the image holds its own copy of the owned tree. After the
  change, one copy serves them all. With two containers of the same image, it is already less.
- `compose up` no longer has a hidden, I/O-bound phase between creating a container and its
  first log line.
- A container's write layer stops holding the owned tree. Validation step 5 of ADR-0062 ("the
  write layer is not a copy of the image") gets a stricter bound.

## Validation required before merge of an implementation

Each step is a check that fails with the change reverted:

1. `run -d` of `rabbitmq:4.0-management-alpine` on a calm disk returns within 300 ms of the same
   run of `redis:7.4-alpine`, from the second container of the image on.
2. A new container's write layer holds none of the index's entries (it was 1554 files, 41 MB).
3. Inside the container, every entry of the index has the owner and the mode the image gave it,
   setuid and setgid bits included. The ADR-0062 checks still pass: `/var/lib/haproxy` writable
   by uid 99, `/etc/passwd` refused.
4. An empty named volume is still given to the image's owner of its mount point (ADR-0062 D3).
5. `image rm --force` with a container still on the image leaves the container startable, and
   the layer goes when that container goes.
6. `system prune --build-cache` and `--all` never remove an owners layer a container stands on.
7. A host with a single-id map runs the container as today, through the fallback.
8. The build's stages stack the same layer, and an all-hit rebuild is still within ADR-0122's
   numbers.

## Implementation

**Built on 2026-12-11.** Code:

- `delonix_oci::owners_layer`:
  - `obtain` builds or reuses `<root>/owners-layers/<key>/diff`;
  - `orphans` and `remove` serve `system prune`.
- `ImageStore::prepare_overlay` stacks the layer on top of `overlay-lowers` and writes
  `overlay-owners.layered`.
- The `delonix` binary registers the builder at start-up (`mapped::owners_layer_op`, an
  `__ovlrun … chown` child).
- The init's `pending_owner_work` skips the root-filesystem pass when the marker is there and
  keeps the index for the volumes.
- `system prune` counts the layer with the unpacked layers.
- `system df` has a row, `image owners`.
- The build's `layers::add_owners` stacks the same layer.

**One change from the decision as written: the layer's overlay is mounted `volatile`.**
- The first build was not, and it took 7.9 minutes for rabbitmq's 1554 files on a busy disk
  (load ~91, PSI io `full` ~35 %).
- overlayfs syncs every file it copies up unless the mount is `volatile`, and each `lchown` here
  is a copy-up. The same sync is what the per-container pass pays (M1).
- The build cache's layers are mounted the same way (ADR-0122), and an extracted image layer is
  not synced either. A build cut short is never committed, so it is never stacked.

### Measured live (one host, rootless, debug build of this branch, image `rabbitmq:4.0-management-alpine`)

**Correctness.** In a container created by the new binary:
- all **1816** entries of the index are present with the index's owner (0 wrong, 0 missing);
- none of the other 2261 entries of the root filesystem is anything but `0:0`;
- the sticky bit stays (`1777` on `/var/lib/rabbitmq`, `/etc/rabbitmq`), and `/etc/shadow` stays
  `0:42 640`.

The write layer of a new container holds 3 files, 20 KB. This is validation step 2.

**Empty named volume (ADR-0062 D3).** With `--user 100 -v <new volume>:/var/lib/rabbitmq`, the
volume is `100:101` and writable by uid 100. This is validation step 4.

**`system df` and `system prune --dry-run`.**
- `df` shows the layer once: `image owners ≥ 38.9 MiB`.
- The dry run does not mark it while the image exists.
- The orphan rule is a unit test: a layer goes when a lower it was built on is no longer kept.
  Unfinished builds are spared for an hour.

**Time, on a saturated disk.** The disk was never calm while this was built. Conditions:
load 64–100, PSI io `full` 18–65 % from other sessions' builds. Time until the entrypoint ran
(its first log line):

| container | entrypoint after | write layer |
|---|---|---|
| old binary, per-container pass | 925 s | grew with the pass |
| new binary, first container (builds the layer, `volatile`) | 67 s | 3 files, 20 KB |
| new binary, second container (reuses it) | 7.2 s | 3 files, 20 KB |

Two more old-binary containers had still not reached their entrypoint after 30 minutes. They
were cut off when the session that ran them ended, so they say nothing more than "longer".

### Measured with the merged release binary (`f47f10654`, installed, 2026-12-11)

Same host, rootless, the installed release build of `develop` after #1390. Each run is
`run -d <image> sh -c 'echo up; exec sleep 900'`. Two times are taken per run: when `run -d`
returns, and when `logs` first shows `up`. Runs alternate between rabbitmq and redis, so both
images see the same disk.

Every rabbitmq container stacked the same owners layer, built earlier in the day (the key
depends only on the image's layers and its index). Each one carried `overlay-owners.layered`
and wrote 3 files. redis built its own layer, with a 67-byte index, on its first run.

**Calm disk** (PSI io `full` avg10 1.2–1.4 %), 5 runs of each:

| image | `run -d` returns (median, range) | entrypoint (median) |
|---|---|---|
| `rabbitmq:4.0-management-alpine` | 180 ms (167–198) | 209 ms |
| `redis:7.4-alpine` | 151 ms (131–172) | 177 ms |

**This is validation step 1.**
- Within each pair, rabbitmq's `run -d` took 11–67 ms longer than redis's. The step allows 300 ms.
- With the change reverted, the gap fails the step. The per-container pass ran 1.3–2.5 s
  against redis's ~90 ms (M2), and that pass had not even finished when `run -d` returned.

**Saturated disk** (PSI io `full` avg10 61–75 %), 6 alternating runs of each:

| image | `run -d` returns (median, range) | entrypoint (median) |
|---|---|---|
| `rabbitmq:4.0-management-alpine` | 0.58 s (0.17–2.6) | 0.59 s |
| `redis:7.4-alpine` | 0.25 s (0.14–0.49) | 0.26 s |

The 925 s of the per-container pass is gone. What is left moves with the disk and hits redis
too; the slowest runs of both images came in the same minute. rabbitmq stays slower than
redis, and that gap was not traced (the image mounts 10 layers, redis 6).

### Steps 5 to 8, in a VM (2026-12-11)

These steps include real prunes, so they ran in a throwaway VM: `delonix-vm-base:ubuntu-26.04`,
with the same kernel as the host. They ran with the merged release binary (`f47f10654`) and
`redis:7.4-alpine`. The host was not used.

**Why not the host's store under another root.** `system prune` with another `DELONIX_ROOT`
still reaches one thing beyond that root. Its cgroup sweep removes the empty `dlx-<id>` and
`delonix-<id>` leaves whose id is not in that root's registry, so it also removes another
root's leftover empty leaves. A running container's leaf is not empty, so it is never
removed.

*Corrected on 2026-12-13.* This paragraph also said that the ref reaper's `teardown_locked()`
unlinks the default root's ingress sockets. That was read from the code, never measured, and
it is wrong. `delonix-sdn`'s `root_suffix()` gives every root other than the default its own
socket directory, `/tmp/delonix-net-<uid>-<hash>/`, and the pidfiles and refs are under
`<root>/ingress/`. Checked live with `strace` on `net netns status`: an alternative root
connects to `/tmp/delonix-net-1000-3f1fa149/control.sock`, the default root to
`/tmp/delonix-net-1000/control.sock`.

Two VM settings differ from a stock image:
- `kernel.apparmor_restrict_unprivileged_userns=0`, as on the host. With 1, no rootless
  container starts at all.
- One user without a subordinate range, `solo`, for step 7.

| step | result with `f47f10654` |
|---|---|
| 5 | **Half.** After `image rm --force`, both containers restart, and `/data` is `999:1000`. The layer did not go after the last container and a `system prune`. The cause is a separate defect (below). With it worked around, the same prune removed the layer. |
| 6 | **Passes.** `--build-cache` and `--all`, with one container running on the layer: the layer stays and the container restarts. |
| 7 | **Failed** (below). |
| 8 | **The layer passes, the time is open.** Both stages of a two-stage build stack one owners layer, the same key a later `run` of the image stacks. Every step of an all-hit rebuild took 0.0 s. The whole rebuild took 3.6 to 12.0 s, almost all of it "Packaging the image", with the host at load 62 to 84. ADR-0122's figure was taken at load 4 to 15, so this does not compare. |

**Step 7 failed: the key did not hold the id map.**
- On a single-id map, the layer was built anyway, with every file root, instead of falling back
  (D4).
- Under user `solo`, a container then reused that layer after the user got helpers and a range:
  `/data` was `0:0` and redis could not write to it.
- The other way round, user `ubuntu` had built the layer with a range. With the helpers removed,
  its containers stacked that layer under a single id: `/data` was `65534` and the container's
  root could not write to it.
- Control: with the single-id layer out of the way, the same container got `999:1000` and redis
  wrote.

Fixed by putting the map in the key, format `v2`:
- The binary registers `delonix_linux::userns_map_identity` beside the builder.
- A single-id map returns `None`: no layer, and the init's pass (D4).
- A `v1` layer is never stacked again, and goes with its image's layers.

Re-checked in the same VM with this branch's debug build, as `solo` and as `ubuntu`, in three
phases:

| phase | layer stacked | `/data` | who writes it |
|---|---|---|---|
| helpers and a range | a `v2` layer per user (`01070e1f`, `111e1747`), without `work/` | `999:1000` | root and redis |
| helpers removed (single id) | none, and no build attempted | `0:0` | root, as the init's pass gives it |
| helpers back | the same `v2` layer again | `999:1000` | root and redis |

Neither user stacked the `v1` layers left on disk. In the second phase redis cannot write: a
single-id map cannot give it uid 999, with this layer or without it.

**Two more defects found on the way.**
- A committed layer kept the kernel's `work/` scratch: closed directories at more than one depth,
  `work/work/incompat` among them. A plain `rm -r` of the layer stopped half-way. The seal now
  opens every directory below `work/` first, and falls back to the mapped removal.
- The defect behind step 5's second half predates this ADR. `system prune` read `overlay-lowers`
  inside every entry of `containers/`, including the registry's `.json` and `.lock` files. The
  ENOTDIR this returns made it keep every unpacked layer, on every store. It exists on `main`
  too, so it was fixed from `main` (#1397) and carried into `develop` (#1400).

**Step 5's second half, re-run (2026-12-13).** In the same VM, with a debug build of `develop`
at `e2312e210`, which holds both fixes, in a fresh root. `containers/` held the registry's
`.lock` files throughout, the case that used to stop the sweep.

| moment | owners layer | unpacked layers |
|---|---|---|
| two `redis:7.4-alpine` containers running, `/data` `999:1000` in both | 1 | present |
| `image rm --force`, the first container removed, `system prune --all` | **stays**, and the remaining container's redis writes | the ones it stands on stay |
| the last container removed, `system prune --all` | **0** | **0**: 8 swept, 39.1 MiB freed |

Step 5 passes: the layer outlives its image while a container stands on it, and goes with the
last one.

**Step 8's time, re-run (2026-12-13).** The same script and VM as the first run, with the host
at load 3.8 to 4.0 instead of 62 to 84. The binary is a release build of `develop` at
`a3e5c8e46`, run in a fresh root. The Dockerfile has two stages on `redis:7.4-alpine`, and the
second takes a file from the first with `COPY --from`.

| | first run (host load 62–84) | re-run (host load ~4) | ADR-0122 |
|---|---|---|---|
| rebuild, every step a hit (6 runs) | 3.6 to 12.0 s | **0.24 to 0.49 s** | 0.4 to 1.8 s |
| "Packaging the image" | 3.4 to 11.8 s | 0.1 to 0.3 s | |
| each step | 0.0 s | 0.0 s | |

- The cold build took 1.3 s, and it built the layer.
- Both stages stacked that one layer, and saw `/data` and `/home/redis` as `999:1000`.
- The rebuilds added no layer, and a later `run` of the image stacked the same one.

Step 8 passes. The first run's seconds came from the host's load, not from the layer.

**Step 3's setuid and haproxy checks (2026-12-13).** The same VM and release binary as step 8's
re-run, in a fresh root.

For each index entry, the owner and mode in the image's topmost layer holding it were compared
with the same entry seen from inside the container:

| image | index entries | equal | different |
|---|---|---|---|
| `haproxy:3.4-alpine` | 3 | 3 | 0 |
| `debian:bookworm-slim` | 10 | 10 | 0 |
| an image built with non-root owners and special bits | 15 | 15 | 0 |

The special bits that reach the container intact:
- `4755 1234:1234`, setuid with a non-root owner;
- `6750 1234:2345`, setuid and setgid together;
- `2755 0:2345` on a file and `2775 1234:2345` on a directory, setgid;
- `1777 1234:1234`, the sticky bit;
- `debian:bookworm-slim`'s own: `2755 0:42` on `chage`, `expiry` and `unix_chkpwd`, and `2775`
  on `/var/mail` and `/var/local`.

The ADR-0062 checks, on `haproxy:3.4-alpine`, whose `USER` is `haproxy`:
- the container runs as `uid=99(haproxy)`;
- as uid 99 it writes to `/var/lib/haproxy`;
- as uid 99 it is refused on `/etc/passwd`, and when it replaces `/usr/local/sbin/haproxy`.

No container's write layer held an index entry. There were only the runtime files
(`hostname`, `hosts`, `resolv.conf`), plus `ldconfig`'s cache on the Debian image.

Step 3 passes.
