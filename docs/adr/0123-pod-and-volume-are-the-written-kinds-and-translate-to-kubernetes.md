# ADR-0123: `Pod` and `Volume` are the Kinds a person writes, and each one translates to Kubernetes

- **Status:** Accepted (2026-12-10, by the owner) — the direction, the field tables and the five
  recommendations of «Open questions» were accepted together. **Slices 1 to 6 are built**
  (status corrected 2026-12-21): 1 (#1344), 2 (#1352, #1361), 3 (#1372, #1377, #1383), 4 (#1366),
  5 (#1389) and 6 (#1392). The slices below stay as the order the work was done in.
- **Date:** 2026-12-10
- **Deciders:** Walter Angolar
- **Supersedes, if accepted:** ADR-0086 **D4** («`Application` is the only Kind written for
  container services; a `Pod` stays only as the instance an `Application` creates»), and the
  written half of ADR-0035 (`kind: App`). ADR-0086 D1–D3 and D5–D7 are not reopened: the six
  groups, one version per group and the conversion machinery of D5 are what this ADR uses.
- **Relates to:** ADR-0001 (`kind: Workload`), ADR-0067 (storage pools and the administrator's
  allowlist), ADR-0086 addendum 2026-12-06 (the `Container` sunset, 23 fields), ADR-0101 (node
  labels and taints), `kind: Environment` (#1233).

## Context

The owner's direction, 2026-12-10, in his words: deprecate `kind: App` and `kind: Application`,
keep only the `Pod`, which represents an application in a container; improve the `Pod` spec so a
delonix `Pod` translates naturally into a Kubernetes `Deployment`; review the volume Kinds so that
`Volume` is the only one, with a spec per backend, easy to convert into a Kubernetes
`StorageClass` — «so that delonix is a semantic IaC tool, not a pile of disconnected Kinds that do
not convert to Kubernetes».

Measured on `origin/develop` at `20067538` (2026-12-10):

**Five Kinds describe a container workload, and three of them only lower into another.**

| Kind | What it is today | Files with a `kind: <Kind>` line (`examples/`, templates, `docs/`, `tests/`) |
|---|---|---|
| `Pod` | the executor: N containers in one shared netns (`cmd/pod.rs`, 2045 lines) | 13 |
| `Application` | `replicas` + a `PodSpec`; lowers at load into N `Pod`s (`cmd/application.rs`) | 4 |
| `App` | a Cloud Native Buildpacks build into the local image store (ADR-0035) — not a workload at all | 3 |
| `Workload` | sugar that lowers into `Container`, `Pod` or `VirtualMachine` (ADR-0001) | 12 |
| `Container` | a single container; sunsetting into `Application` under ADR-0086 D4 | 7 |
| `Job` | lowers into a `Pod` with `restartPolicy: OnFailure` (ADR-0086 D3) | 9 |

`ApplicationSpec` is `replicas` plus a `PodSpec` (`APPLICATION_SPEC_FIELDS` is that list by hand,
kept in step by a test). Everything an `Application` says, a `Pod` with a `replicas` field says.
The extra Kind contributes one integer and a second name for the same thing.

**The `PodSpec` (`crates/contexts/delonix-compute/src/domain/pod.rs`) has 20 fields.** Ten have a
Kubernetes `PodSpec` counterpart with the same spelling (`containers` — whose fields the ADR-0086
addendum closed —, `volumes`, `restartPolicy`, `hostname`, `hostAliases`, `shareProcessNamespace`,
`hostPID`, `hostIPC`, `hostUsers`, `securityContext`). **Ten have none:**
`network`, `expose`, `detach`, `secretFiles`, `configFiles`, `cgroupParent`, `networkAlias`,
`knows`, `netBps`, `netBurst`. And it lacks what a `Deployment` needs: `replicas`, `strategy`,
`initContainers`, `terminationGracePeriodSeconds`, and the scheduling fields (`nodeSelector`,
`tolerations`) that ADR-0101 already gives the node.

**The `Pod`'s default `restartPolicy` is `no`** (`default_restart()`), while a Kubernetes
`Deployment` accepts only `Always` in its pod template. A translator that copied the field would
produce a manifest the apiserver rejects; one that silently rewrote it would change behaviour.

**The volume side is closer than the workload side.** `kind: ShareVolume` and `kind: Storage`
already collapsed into `Volume` (the B5 CLI collapse): a `Volume` today is one of `share:`,
`nfs:`, `cifs:`, `webdav:`, `pool:`, or a local `driver`/`device`. The block's NAME is the type, by
design (`VolumeSpec` doc: «so a type cannot contradict its own declaration»). What remains outside
is `kind: StoragePool` (ADR-0067) — the use of a pool the administrator declared in
`/etc/delonix/storage-pools.yaml` — and `Bucket` and `Snapshot`, which are not volumes.
`VolumeSpec` has no `accessModes` and no `reclaimPolicy`, the two fields every `PersistentVolumeClaim`
and `StorageClass` carries.

**No path translates a manifest into Kubernetes.** `cluster kube generate` writes a `kind: Pod`
from a container that is already RUNNING; `kube play` reads the other direction (a Kubernetes
`Deployment`'s `spec.template.spec`, `cmd/kube.rs`). A delonix file cannot become Kubernetes YAML
without first running it.

## Decision

### D1 — `Pod` is the one Kind written for a container service

`Application`, `App`, `Workload` and `Container` stop being Kinds a person writes. Each loads,
converts and warns for one release under ADR-0086 D5, and `delonix manifest convert` rewrites the
file:

| Old | Becomes | Conversion |
|---|---|---|
| `Application` (`replicas: N`, `pod: {…}`) | `Pod` with `replicas: N` and the same spec | mechanical, lossless |
| `Container` | `Pod` with `replicas: 1` and one container | the ADR-0086 addendum's 23-field map, re-targeted from `Application` to `Pod` |
| `Workload` (`container:`/`pod:`) | `Pod` | mechanical |
| `Workload` (`vm:`) | `VirtualMachine` | mechanical |
| `App` (CNB build) | `kind: Image` with `build.buildpack: {builder, runImage}` | the build moves to the Kind that already owns «how an image is made»; the image is then referenced by a `Pod` |

`Job` **stays**: it translates to `batch/v1 Job` one for one, and run-to-completion is a different
contract from a service, not a second name for the same one. `VirtualMachine` stays and has no
Kubernetes translation in this ADR (KubeVirt is a later question, not this one).

The executor does not change: an `Application` already lowered into `Pod` instances, so removing
it removes a lowering step, not an apply path.

### D2 — A `Pod` carries the shape of a `Deployment`

New `PodSpec` fields, each with its Kubernetes spelling:

| Field | Meaning on this engine | Kubernetes |
|---|---|---|
| `replicas` (default `1`) | N instances, as `Application` did | `Deployment.spec.replicas` |
| `strategy` (`Recreate` \| `RollingUpdate{maxSurge,maxUnavailable}`, default `RollingUpdate`) | how a changed spec replaces running instances | `Deployment.spec.strategy` |
| `initContainers` | containers run to completion, in order, before `containers` start | `PodSpec.initContainers` |
| `terminationGracePeriodSeconds` | the stop timeout before `SIGKILL` | same |
| `nodeSelector`, `tolerations` | placement against the labels and taints of ADR-0101 | same |

**`restartPolicy` defaults to `Always` for a `Pod`.** A `Pod` is now a service; a run-to-completion
workload is a `Job`. A `Pod` that sets `Never` or `OnFailure` keeps loading on this engine and is
**refused by the translator by name**, pointing at `kind: Job`. This is a behaviour change for
every `Pod` written without `restartPolicy` today, and it is listed as open question 1.

The translation of a `Pod` is always an `apps/v1 Deployment` (even with `replicas: 1`): selector
`app.kubernetes.io/name: <metadata.name>`, the `Pod`'s labels copied into the template, and
the `PodSpec` fields that have a Kubernetes counterpart copied by name.

### D3 — Every field that Kubernetes lacks has a written destination, and none is dropped in silence

| delonix field | Destination in the translation |
|---|---|
| `expose: <port>` | a `Service` (ClusterIP, that port) and an `Ingress` whose host comes from the `kind: Environment` deployed into |
| `networkAlias: [a, b]` | one `Service` per alias, each selecting this Pod's label (Kubernetes has one name per Service) |
| `knows: [...]` | a `NetworkPolicy` with `policyTypes: [Egress]` allowing exactly those peers (and DNS) |
| `network: <n>` | the label `delonix.io/network: <n>` on the pod template, and, when the `kind: Network` is isolated, a `NetworkPolicy` admitting only pods with the same label |
| `secretFiles: true` / `configFiles: true` | a `projected` volume of the Secrets (Configs) the container names in `envFrom`, mounted read-only at `/run/secrets` (`/run/config`) — the engine writes one file per KEY, flat, in that directory, and a projected volume is that layout |
| `netBps` | the annotations `kubernetes.io/ingress-bandwidth` and `kubernetes.io/egress-bandwidth` (the CNI bandwidth plugin) |
| `netBurst` | **dropped with a warning that names it** — the bandwidth plugin has no burst |
| `cgroupParent` | **dropped with a warning that names it** — the closest Kubernetes notion (`ResourceQuota`/`LimitRange`) belongs to a namespace, not to a workload, and the translator does not invent namespace policy |
| `detach` | **leaves the spec.** It is how the CLI waits, not desired state; it stays a flag of the imperative verbs. The rule is ADR-0086's 2026-12-06 addendum: «a manifest field must be an idempotent desired state, resolvable from the declared state alone» |

The table lives in code as one constant, and a test fails when a `PodSpec` field has no row — the
same parity shape as `APPLICATION_SPEC_FIELDS`, so a field added later cannot reach the translator
without a decision.

### D4 — `Volume` is the one storage Kind written; the block name stays the type

The owner asked for «a spec per type». The engine already has it, and better than a `type:`
field: the block's name IS the type, so `type: nfs` beside a `cifs:` block cannot exist. That rule
stays. Two fields are added, with their Kubernetes spelling:

| Field | Default | Kubernetes |
|---|---|---|
| `accessModes` | `ReadWriteOnce`; `ReadWriteMany` for `nfs:`, `cifs:`, `share:` | `PersistentVolumeClaim.spec.accessModes` |
| `reclaimPolicy` | `Retain` — this engine never deletes data the operator did not name (ADR-0120) | `StorageClass.reclaimPolicy` / `PersistentVolume.spec.persistentVolumeReclaimPolicy` |

The translation of a `Volume` is a `PersistentVolumeClaim`, plus a `StorageClass` per distinct
backing:

| Backing | `StorageClass` (or `PersistentVolume`) produced |
|---|---|
| local `driver` (no block) | the cluster's default class, named by the `kind: Environment` |
| `pool: <p>` | the claim's `storageClassName: <p>`, and a warning that a StorageClass with that name must exist in the cluster. The pool's driver lives in the node's allowlist, which D6 does not read (the same file gives the same YAML on every machine). The class to create, by driver: `lvm` → TopoLVM, `zfs` → OpenEBS ZFS-LocalPV, `dir` → local-path; `btrfs` has no maintained CSI driver |
| `nfs:` | a `StorageClass` for `nfs.csi.k8s.io` with the server and share as parameters |
| `cifs:` | a `StorageClass` for `smb.csi.k8s.io`; the credentials become a `Secret` reference, never inline |
| `webdav:` | **refused by name** — no maintained CSI driver |
| `share: {from: v}` | no class: the claim of `v`, mounted with `subPath: <this volume's name>` in each consumer |
| `quota` / `size` | `resources.requests.storage` |
| `provision:` | **dropped with a warning** — NAS provisioning is the engine's job before the mount, and a cluster gets an existing export |

### D5 — `StoragePool` stops being a Kind a person writes

A pool is already declared by the administrator, outside any manifest (ADR-0067 D3: driver and
backing come from `/etc/delonix/storage-pools.yaml`, «and from there only»). The Kind adds the
opt-in «this node uses the pool» plus `overcommit` and `alertPct`. Both are the administrator's
policy, not the application's: they move into the allowlist entry, and a `Volume` with `pool: <p>`
is the use. In the translation a pool is a `StorageClass` (D4). The allowlist's privilege rule is
unchanged: a manifest still cannot create a pool or name its backing.

`Bucket` (S3 is not a volume; the Kubernetes counterpart is COSI's `BucketClaim`, not a PVC) and
`Snapshot` (`snapshot.storage.k8s.io/v1 VolumeSnapshot` when the target is a `Volume`; no
translation when it is a VM) **stay**.

### D6 — The translation is one verb over a file, never over running state

`delonix manifest convert --to k8s -f stack.yaml [-e <environment>]` writes Kubernetes YAML for
every document it can translate (`Pod`, `Job`, `Volume`, `Secret`, `Config`, `HTTPRoute`) and, per
D3/D4, a warning or a refusal that names each field it could not. Nothing runs, nothing is
contacted. `cluster kube generate` keeps its job (from what is running); `app deploy` (and the
Helm chart the templates ship) can later consume this output instead of a hand-written chart.

The reverse direction is `kube play`, which exists. A gate asserts the field set survives
`convert --to k8s` → `kube play`'s parse for every example in `examples/compute/` and
`examples/storage/`, which is ADR-0086 D5's round-trip rule applied to the new target.

## Alternatives considered

- **Keep `Application` and make IT translate to a `Deployment`.** The decision ADR-0086 D4 took.
  The owner reverses it: the word a developer brings from Kubernetes and Compose for «my app's
  containers» is `Pod`/service, and two Kinds that differ by one integer is exactly the «pile of
  disconnected Kinds» the direction names.
- **Call it `Deployment`.** Rejected for the reason `kind: Environment` was not called
  `Deployment` (#1233, D1): `kube play` already accepts a Kubernetes `Deployment` as-is, and a
  second meaning of the same word under a different `apiVersion` is a trap.
- **A `type:` field on `Volume`.** Rejected: the block name already is the type, and a separate
  field reintroduces the contradiction the current shape makes impossible.
- **Fold `StoragePool` into `Volume`.** Rejected: it would let a manifest declare a pool's backing,
  which ADR-0067 D3 forbids on purpose. D5 removes the Kind and keeps the guard.

## Consequences

- The written container catalog goes from six Kinds (`Pod`, `Application`, `App`, `Workload`,
  `Container`, `Job`) to two (`Pod`, `Job`); the written storage catalog from four (`Volume`,
  `StoragePool`, `Bucket`, `Snapshot`) to three (`Volume`, `Bucket`, `Snapshot`).
- Every example and test manifest that writes a deprecated Kind is rewritten by `manifest convert`
  in the same PR that starts its warning, so `examples/` never teaches a deprecated Kind.
- `docs/kinds.html`, `docs/commands/stack.html` and `docs/gen.py` name `Application` today and
  regenerate.
- The `restartPolicy` default changes for `Pod` (D2). Nothing has been released since v0.2.1 on
  either line (the v0.3.0 cut is deferred), so the change lands before any user depends on the new
  Kinds — but `Pod` itself shipped in v0.2.1.
- The templates of `delonix init -t` (and the `app new` proposed with this ADR's conversation)
  can ship a `stack.yaml` whose `Pod` is what `manifest convert --to k8s` turns into the chart,
  instead of a hand-written chart kept in step with `compose.yaml`.

## Open questions for the owner — answered (2026-12-10)

The owner accepted all five recommendations as written. Each answer is now part of the decision
it names.

1. **`restartPolicy` default `no` → `Always` for `Pod`** (D2). **Accepted:** yes, with the warning
   on every `Pod` that does not set it, for one release.
2. **`StoragePool` leaves the catalog** (D5), `overcommit`/`alertPct` move to the allowlist.
   **Accepted:** yes.
3. **`webdav:` and `btrfs` pools are refused by the translator** (D4) rather than mapped to an
   unmaintained driver. **Accepted:** yes.
4. **`detach` leaves the `PodSpec`** (D3). **Accepted:** yes.
5. **`VirtualMachine` → KubeVirt** is out of this ADR. **Accepted:** a separate ADR when a
   consumer asks.

## Corrections measured while writing slice 1 (2026-12-10)

Two rows above were changed after the owner's acceptance, before this document merged, because the
code measured something the first text got wrong. Neither changes a decision; both change how one
is carried out.

1. **`secretFiles`/`configFiles` (D3).** The first text said one `secret` volume per Secret at
   `/run/secrets/<name>`. The engine writes every key of every named Secret as its own file, flat,
   in `/run/secrets` (`delonix-linux`, `write_secret_files`); a per-Secret directory would move
   every file the application reads. The translation is a `projected` volume mounted there.
2. **`pool:` (D4, and open question 3).** The first text had the translator choose the provisioner
   from the pool's driver. That driver is in `/etc/delonix/storage-pools.yaml` on the node, and
   reading it would make the YAML depend on the machine that ran the command, against D6. The
   claim names the class and a warning says it must exist; the driver table stays, as the
   operator's guide. Open question 3's `btrfs` half therefore cannot be a refusal: a file does not
   say which driver a pool has. The `webdav:` half is unchanged.

## The slices

1. The D3/D4 tables as code constants with their parity tests; `manifest convert --to k8s` for
   today's `Pod`, `Job` and `Volume` fields (no spec change yet).
2. `PodSpec` gains `replicas`, `strategy`, `initContainers`, `terminationGracePeriodSeconds`,
   `nodeSelector`, `tolerations`; `Application` loads as a `Pod` with a warning; examples rewritten.
3. `Container`, `Workload` and `App` warnings and conversions; `kind: Image` gains
   `build.buildpack`.
4. `Volume` gains `accessModes`, `reclaimPolicy`; the storage translation of D4.
5. `StoragePool` into the allowlist (D5).
6. The round-trip gate of D6 over `examples/`.
