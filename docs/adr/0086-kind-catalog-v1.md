# ADR-0086: The Kind catalog v1 — six domain groups, one version per group, and a conversion path

- **Status:** Accepted (2026-11-03, by the owner's catalog brief) — decided here; built in
  campaign phases 3–11. Supersedes the catalog of ADR-0069 D7 and the names/groups of ADR-0020. **Addendum 2026-12-06:** D4's coverage question is answered — the `Container` sunset's field list is EIGHT, not ten, and `detect` and `credentials` get no manifest spelling at all, with the rule the exclusion comes from (a manifest field is an idempotent desired state; a diagnostic action and a read are neither, and a path on the node is refused with its declarative replacement named).
- **Date:** 2026-11-03
- **Deciders:** Walter Angolar
- **Relates to / supersedes:** ADR-0069 (D7 catalog, and Pending #2 VM-name scoping — both
  superseded), ADR-0020 (CLI surfaces and Kind names/groups — groups re-laid-out), ADR-0005
  (a renamed Kind keeps answering to its old name), ADR-0007 (generated schema), ADR-0045
  (Stack groups from the Kind table), ADR-0070/0071 (provider block), ADR-0058
  (SystemContainer). Implemented over the node contract of ADR-0087.

## Context

Measured at `develop == main == 64a5953a` (re-measurement in
`docs/discovery/70_ENGINE_CATALOG_V1_REMEASUREMENT.md`): the catalog is **27 Kinds in one
table** (`crates/contexts/delonix-stack/src/kinds.rs`), all at `v1alpha1`, across **nine**
`apiVersion` groups (`core`, `compute`, `networking`, `gateway`, `storage`, `artifact`,
`infrastructure`, plus `security` and `gitops` the earlier briefs missed). There is no
`v1` anywhere despite the name "v1". There is **no version-conversion machinery and no
`delonix manifest convert`**; deprecation is modelled in `enum Form` (`Sunset`/`Sugar`/
`Compat` and silent `KIND_ALIASES`), which handles *renames and lowerings within one version*,
not *conversion across versions*.

The engine is becoming the data plane of a cloud: many nodes, many clients' workloads on the
same hardware, a local agent per node speaking the node contract. Nothing about that consumer
appears in the catalog (AGENTS.md "Identity and boundary"). Every Kind below is a generic
capability in the engine's own vocabulary; tenancy lives in `namespace` + labels + the
capability model (ADR-0003/0087), never in a Kind.

## Decisions

**D1. Six domain groups, suffix `.delonix.io`.** `compute`, `networking`, `storage`, `core`,
`policy`, `cluster`. The nine current groups collapse into these: `security` → `policy`
(RuntimePolicy), `gitops` → `core` (GitOpsSource), `artifact` → `core` (Image; `App` folds
into `Application`), `gateway` → `networking` (Gateway, HTTPRoute), `infrastructure` →
`cluster` (KubernetesCluster). A Kind's group is still a column of the one Kind table — moving
a Kind is a one-row change, as ADR-0020 intended.

**D2. One version per group, shared by all Kinds of the group. Three levels, with written
criteria.**
- `v1alpha1` — may change without notice.
- `v1beta1` — changes only with automatic conversion and one release of warning.
- `v1` — grows only compatibly; requires two consecutive releases with no incompatible change
  **and** each Kind of the group proven live.
The catalog is born at **`v1beta1`**. "v1" is the destination, not the starting label; the
gate (`version_gate.py` extended) refuses promoting a group to `v1` whose Kinds are not all
live-proven over two releases.

**D3. Twenty-four Kinds.** `compute`: Application, Job, VirtualMachine. `networking`: Network,
NetworkRoute, Router, IPPool, IPAddress, NetworkPolicy, Service, Gateway, HTTPRoute.
`storage`: StoragePool, Volume, Bucket, Snapshot. `core`: Secret, Config, Image, Stack,
GitOpsSource, Node. `policy`: RuntimePolicy. `cluster`: KubernetesCluster. Fourteen exist
today, four are partial (Application, Gateway, Bucket, and the Gateway name collision of D4),
six are new (Job, Router, IPAddress, Snapshot, Config, Node).

**D4. `Application` is the only Kind written for container services; `Gateway` is resolved.**
A `Pod` stays **only** as the instance an `Application` creates — it shows in `delonix get
pods` and is not written in manifests; `Container` sunsets into `Application` with
`replicas: 1` (announced, not rewritten — it gains a per-instance shared netns, a change the
owner accepts in this major). The CRI keeps its own pods, unchanged. The **name collision**
on `Gateway` is resolved: the networking `Gateway` is the entry point (Gateway-API shaped,
`listeners[]`, addresses from an `IPPool`, TLS); the former tunnel `Gateway` (ex-`Tunnel`,
cloudflare/pinggy/ngrok) becomes a **tunnel `class`** of that same Kind. One Kind, two classes
(`native` and the tunnel providers), no second `Gateway`.

**D5. Every old version keeps loading, converted, with one release of warning.** `delonix.io/v1`
and the groups `artifact`, `gateway`, `gitops`, `security`, `infrastructure` load, convert and
warn. `delonix manifest convert` rewrites files and **explains each change of behaviour**;
conversion round-trips without losing fields (a gate asserts `convert | convert⁻¹` is the
identity on the field set). The old Kinds leave in the next major. This is the conversion
machinery D2 requires and the measurement found absent — it is the central new mechanism of
this ADR, distinct from the within-version `Form`/`KIND_ALIASES` that stay for renames.

**D6. Provider extensions are their own group and version.** A provider-specific Kind uses the
provider name as group with its own version; the first is `proxmox.delonix.io/SystemContainer`
(the current compute `SystemContainer` moves there). This keeps the six domain groups free of
provider specifics, consistent with ADR-0070/0071.

**D7. Scope, and name uniqueness within a namespace (supersedes ADR-0069 Pending #2).**
Node-scoped (no namespace): `Node`, `StoragePool`, `IPPool`, `Router`, `RuntimePolicy`. Every
other Kind is namespaced, and **the name is unique within the namespace** — including
`VirtualMachine` and `Application` instances. This reverses ADR-0069 Pending #2, which made a
VM name unique on the *node* (a conflict across namespaces) because the on-disk key
(`vms/<name>.json`) and the pod netns (`pod-<name>`) were not namespaced. The cloud data-plane
requirement is that two namespaces may each own a `web`; the store key and netns identity
therefore become namespace-qualified (`<namespace>/<name>`), the same scoping `manifest::
scoped_plan_name` already applies to Container/Service/Volume. ADR-0069's reasoning held for a
single-tenant node; it does not hold for the data plane this catalog serves.

## Consequences

- A manifest written against an old group loads with a warning and `manifest convert` upgrades
  it; after one release the old group is refused (D1 of ADR-0069 still applies: a manifest the
  engine does not understand is refused, not half-applied).
- Scoping VM/Pod names by namespace is a **state-layout change** (`vms/<name>.json` →
  `vms/<namespace>/<name>.json`, pod netns qualified). It is incompatible with persisted state
  and therefore gated by the state-version mechanism of ADR-0090 (D3 of the campaign): N reads
  N-1's node-unique layout and migrates it, and the migration is tested in CI. Without that,
  this decision would strand running VMs — it must land together with state versioning.
- `Application`, `Job`, `Router`, `IPAddress`, `Snapshot`, `Config`, `Node` are new executors;
  the others move group and (Application/Gateway/Bucket) absorb a current Kind's behaviour.
- The schema is still generated (ADR-0007); the generator emits the six groups at `v1beta1`
  and the `x-delonix-update` per-field class of ADR-0088.
- Rollback: the old groups still load for a release, so a bad conversion is recoverable by
  pinning `DELONIX_MANIFEST_LENIENT=1` and reverting the convert.

## Addendum 2026-12-06 — the `Container` sunset closes with eight fields, and two of them get no spelling at all

D4 announced that `kind: Container` sunsets into `Application` with `replicas: 1`. What it did
not say is what becomes of the fields of the `Container` spec that the successor has **no
spelling for**, and that silence was doing real damage: the engine told a writer to migrate,
and migrating lost network features the message did not mention. Measured on 2026-12-06:
**23 fields** of `Container` had no destination in the `Pod`/`Application` form.

### The owner's decision (2026-12-06): two of the 23 get no spelling, ever

Written out here rather than left as an omission. An absence reads as an oversight, and the
next review reopens a field that was already decided — which is the whole failure mode this
ADR's own index row exists to prevent.

- **`detect`** — seccomp in **record** mode. It is a diagnostic tool, run once to discover
  which syscalls a container actually uses so that a profile can be written from the result.
  It is not a state anybody wants a node to be in and hold.
- **`credentials`** — ADR-0048's service credentials: a field the engine **reads and
  displays**. A manifest describes what is wanted, not what the engine shows.

Neither gets `kind: Pod`, `kind: Application` or any other declarative spelling. Giving them
one would create fields nobody would ever write and that `reconcile` could never converge:
there is no second apply of `detect` that leaves the node closer to a declared state, and
there is nothing to converge `credentials` **towards** — the engine is the one producing the
value.

### The rule the two exclusions come from

**A manifest field must be an idempotent desired state, resolvable from the declared state
alone.** Three shapes fail that test, and the catalog now treats all three by name instead of
approximating them:

1. **A diagnostic ACTION**, run once to learn something — `detect`. Excluded from the catalog.
2. **A READ the engine performs and shows** — `credentials`. Excluded from the catalog.
3. **A PATH ON THE NODE, read at apply time.** This one is different: it is a desired state,
   but one resolved from whatever happens to be on the node rather than from the declared
   state, so the same document means different things on two nodes and **no Kind declares
   that dependency**. It therefore has a declarative replacement, and is **refused in the
   loader with the replacement named** rather than dropped from the catalog:
   - `envFile` → `envFrom` with a `kind: Secret` or a `kind: Config`;
   - `securityContext.seccompProfile.type: Localhost` → `RuntimeDefault` (the engine's own
     filter) or `Unconfined`; Kubernetes resolves it under the kubelet's seccomp directory,
     which this engine has no equivalent of, so there is nothing to map it onto.

   Shape 3 is also what decided `kind: Environment` in the same week: a `kubeconfigFile:` in
   a manifest is exactly this, and worse — a credential for a control plane — so the four
   path-shaped spellings are refused there by name and the kubeconfig arrives through
   `kubeconfigSecretRef`. The imperative half (`app deploy --kubeconfig <path>`) stays,
   because a flag is typed on the machine it names and is committed nowhere. **A manifest
   never names a path on the node; the CLI may.**

### Where the other 21 fields went

| fields | landed in |
|---:|---|
| 4 | #1203 — the isolation group reaches `Application`, in Kubernetes' spelling |
| 2 | #1205 — AppArmor and SELinux, and a partial security context stops being composed |
| 1 | #1208 — a Pod's labels reach its containers, so a `Service` can select an `Application` again |
| 6 | #1209 — a Kubernetes GPU request stops disappearing, and the cgroup2 knobs get a destination |
| 4 | #1216 — the netns network: `networkAlias`, `knows`, `netBps`, `netBurst` |
| 4 | #1217 — per container: `securityOpt`, `ulimit`, `logDriver`, `envFile` |
| 2 | excluded by this addendum |

Of the 21 handled, **20 gained a destination and one is refused** (`envFile`, by shape 3
above). Two of the twenty are worth recording because they were defects and not gaps:

- A `networkAlias` enters the DNS index with `or_insert`, so on an `Application` with
  `replicas > 1` it would silently pin to **one** replica. It is refused there, and the
  refusal points at `kind: Service`, which rotates several `A` records and waits for
  readiness (ADR-0032) — which the alias pass does not.
- `allowPrivilegeEscalation` was reported as «not honoured by this engine», which was
  **false**: the engine applies `no_new_privs.unwrap_or(true)`, so `false` — the PSS
  *restricted* line — was already the behaviour, and the warning made a secure manifest read
  as insecure, while `true` was ignored and left the container stricter than it asked for.
  The mapping between the two forms is **inverted**.

### What this closes

The coverage question of D4 is answered: the sunset's field list is 8 (`envFile`,
`securityOpt`, `ulimit`, `logDriver`, `networkAlias`, `knows`, `netBps`, `netBurst`), not 10,
and the two that are gone are gone **on the record**. Adding a field to the successor from
here on decides the LEVEL first — netns (pod) or process (container) — prefers the Kubernetes
spelling when it genuinely maps, and refuses by name when it does not. Never approximates.
