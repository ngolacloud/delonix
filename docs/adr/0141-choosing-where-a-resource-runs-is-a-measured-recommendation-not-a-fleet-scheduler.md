# ADR-0141: Choosing where a resource runs is a measured recommendation, not a fleet scheduler — `kind: ComputePlacement` decides, and never creates across destinations

- **Status:** **Accepted** (2026-12-14, by the owner) — **F1 and F2 are built**: F1 registered the
  Kind with no evaluation (`a0f644b18`, #1479, with the addendum below correcting two cells of the
  row it measured wrong), and F2 built destinations and headroom, D3 and D6, with its gate met —
  see the first 2026-12-15 addendum; **F3 built latency, D4 and D5**, with both worked
  examples above as its tests — see the second 2026-12-15 addendum; and **F4a built the catalogue
  as data and made residency evaluable** — the hole F2 left and F3 named is closed, a country now
  comes from the operator's inventory or from the catalogue of D7, and the intersection of the
  project's policy and the request's is taken before any destination is read. **F4b built the read adapter**: only
  `GET` exists in it, nothing of the request crosses the wire because the comparison is local, an
  operator in a forbidden country is excluded without being asked, and nothing the release ships
  can be dialled at all — a test proves it by panicking if a call is made. **F4 is complete; F5 is
  out of scope by D1.** **D1 decided: (a), the Kind decides and never creates**, which is
  what keeps ADR-0114 D1 and both guardrails intact with no successor needed, and what removes
  the whole recovery protocol of the ask rather than leaving it unbuilt. F5 is **out of scope by
  that decision** and is kept below only as the record of what (b) would have cost. D2 to D10 are
  answered at the recommendation and confirmed by this Accept; each stays the owner's to
  overturn. **No open dependency remains**: D2 was decided on 2026-12-15 — the name
  `ComputePlacement` stays, see the last addendum — and the ADR-0115 dependency D5 carried was
  closed by that ADR's Accept the same week (#1477). «What the owner still has to decide» is
  empty, and says so.
- **Date:** 2026-12-14
- **Deciders:** Walter Angolar (owner)
- **Number:** 0141, measured 2026-12-14 against `origin/main` (`f26d2aaf7`), `origin/develop`
  (`1fdf9d304`), every local branch and every worktree. The highest taken is 0140
  (`origin/docs/adr-0140-camada-de-firewall`, open); `develop` carries up to 0139 and `main`
  shows far less, which is the usual trap. **Remeasure before opening the PR** — 0130 was taken
  twice this month in parallel branches.
- **Relates to:**
  - **ADR-0114 D1.** The decision this one stands or falls on. The fleet lives one layer above
    the engine; the engine got the *vocabulary* of topology (ADR-0115) and the ability to be a
    *client* of the contract it serves (ADR-0116), and nothing else. Gap #2 ("no topology-aware
    placement — the labels exist; nothing reads them") and gap #4 ("no proximity measurement")
    were named there and left outside on purpose.
  - **ADR-0137 D1.** The shape this ADR copies: a Kind that produces a decision and hands it to
    something else to apply, rather than becoming a second writer. A Pipeline never applies; a
    ComputePlacement never creates.
  - **ADR-0136.** The precedent in one sentence — *"the engine recommends the step it will not
    take"*. The owner asked for an automatic mechanism there, asked for an honest answer, and
    agreed with the refusal. This ADR asks the same question about a different axis.
  - **ADR-0133.** Already owns the word `placement` for a database, and owns a *different axis*:
    `placement.runtime` (container, VM) and `placement.node` decide where a `DatabaseServer` runs
    **within one node's reach**. This ADR is about which *destination* — cluster, region,
    provider — the resource goes to at all. D2 is about not letting those two words collide.
  - **ADR-0131.** `DatabaseServer`, `Database` and `DatabasePooler`, Accepted and **not built**.
    The `Database` target here references those Kinds; it does not define a database.
  - **ADR-0123 / ADR-0127.** `Pod` and `Volume` are the written Kinds and translate to
    Kubernetes. The `Pod` target references that translation rather than carrying its own.
  - **ADR-0115.** `topology.delonix.io/region` and `/zone`: the reserved, validated vocabulary a
    stated origin has to be expressed in. Still **Proposed**; D5 depends on it being accepted.
  - **ADR-0101 A6.** The node record — labels, taints, cordon that enforces, enriched capacity —
    and `GetCapacity` on `delonix.node.v1`.
  - **ADR-0120 D4.** A new Kind must declare what a `Replace` destroys for good. D9 answers it.
  - **ADR-0129.** The FinOps regulator and its budgets: where a price, a currency and a budget
    already live, so that this Kind does not grow a second cost model.
  - `AGENTS.md` guardrail #1 (daemonless) and guardrail #2 (no tenant, no fleet).

## Context

The ask (2026-12-14), translated from the owner's words: a declarative Kind that answers *"where
can I run this resource with enough capacity and the lowest latency from my own zone?"* for three
targets — a Pod, a VM and a database — plus an independent consultation of local African clouds.

Read against `origin/develop` @`1fdf9d304`, the answer splits in two, and the honest ADR is the
one that says which half is a build and which half is a boundary.

### What already exists, measured

| Piece | Where | What it already does |
|---|---|---|
| The Kind table | `crates/contexts/delonix-stack/src/domain/kinds.rs` | 35 Kinds, one row each, thirteen columns. Adding one without answering every column does not compile. |
| `kind: KubernetesCluster` | the `CLUSTER` row, `kinds.rs:1099` | A cluster keyed by name, state under `<root>/clusters/<name>`. `in_stack: false`, `presence: NotObservable`, with the reason written in the row: *"a remote procedure over SSH against hosts that already exist, not a resource of this node"*. |
| `kind: Environment` | the `ENVIRONMENT` row, `kinds.rs:1084` | Where an application is deployed: a cluster, a kubeconfig and a namespace. Already the named destination of a promotion. |
| Node placement metadata | ADR-0101 A6; `crates/foundation/delonix-model/src/node_meta.rs` | Labels, taints, a cordon that enforces, enriched capacity — on both writers over one record. |
| `GetCapacity` | `crates/interfaces/delonix-node-api/src/node.rs:396`, `service.rs:135` | Capacity served over `delonix.node.v1`, computed at call time, never from a second copy. |
| The region vocabulary | ADR-0115 (**Proposed**; code written, gates run) | `topology.delonix.io/region` and `/zone` as a reserved, validated vocabulary; a zone without its region is refused. |
| Kubernetes access | `bins/delonix/src/cmd/appdeploy.rs:678` and the `cmd/kube*.rs` group | `Command::new("kubectl")`. There is **no `kube-rs` and no `k8s-openapi`** in the workspace manifest — the engine talks to a cluster by subprocess, through a kubeconfig the operator already has. |
| The generic verbs | `bins/delonix/src/main.rs:487-625` | `apply`, `plan`, `diff`, `drift` all delegate to `cmd::stack::run`, which dispatches per Kind. A new Kind rides them with no new CLI group. |
| Price, currency, budget | ADR-0129 | The FinOps regulator already holds what a cost comparison would otherwise invent here. |

### What does not exist, measured

- **No client of another node.** The workspace *serves* `delonix.node.v1` and never *consumes*
  it; ADR-0114 measured this and it is still true. The only delonix↔delonix links are `ssh` and
  the WireGuard dataplane.
- **No proximity measurement of any kind.** Nothing in the tree measures or represents a round
  trip from a caller. The `latency` hits in `crates/contexts/delonix-compute` and
  `crates/providers/*` are unrelated (device and hypervisor settings), not a measurement surface.
- **No PostgreSQL client.** Neither `tokio-postgres` nor `sqlx` is in the workspace. The
  `SELECT 1` readiness probe the ask describes has nothing to run on today, and adding a driver
  is a supply-chain decision of its own (D8).
- **No fleet registry.** There is nowhere that holds "the destinations and their regions".

### The gap, and what the gap really is

Two thirds of the ask is a *build*: reading capacity out of clusters the operator already
configured, scoring headroom honestly, measuring a round trip and ranking by it with the evidence
shown. None of that needs new authority.

The remaining third is a *boundary*. "Choose the destination and create the resource there" is a
scheduler over a set of destinations, and ADR-0114 named it twice — gap #2 *"no topology-aware
placement: the labels exist; nothing reads them"*, and gap #4 *"no proximity measurement"* — then
decided (a): those live one layer up. Guardrail #2 is `no tenant, no fleet`; guardrail #1 is
daemonless, and a registry of destinations with authority that outlives a CLI invocation is
exactly the shared state that guardrail forbids.

So this cannot be built as asked without either a decision to reopen ADR-0114 D1, or a design
that stays on the safe side of it. **This ADR proposes the second**, and D1 records both.

## The objection that has to be answered first

**Is a ComputePlacement a fleet scheduler?**

As the ask is written — the engine picks a destination among clusters, regions and clouds, then
creates the resource there, with a request-id, an idempotency key, an `UNKNOWN` state after an
ambiguous timeout and a rule never to re-send to another cluster — **yes**. That is a scheduler
with a control loop, and the recovery protocol in the ask is the honest admission of it: you only
need idempotency keys and `UNKNOWN` states when you are the authority for a remote creation.

What makes it *not* a fleet scheduler is subtraction of exactly three things:

1. **No registry.** Destinations are the ones the operator already configured — kubeconfig
   contexts marked trusted, and a declared inventory file. The Kind never discovers, never probes
   an unknown network, and never holds a destination list that outlives the invocation that read
   it.
2. **No creation.** The decision is produced, ranked, evidenced and recorded. The creation stays
   the existing per-Kind apply, run by the operator against the destination the decision names.
   This is ADR-0137 D1 applied to a different axis, and it deletes the entire recovery protocol
   above along with the authority that made it necessary.
3. **Nothing resident.** Every measurement happens inside the invocation that uses it, bounded,
   and is written down with its own expiry. There is no prober, no watcher, no timer.

With those three, what is left is a **read-only measurement and a ranking with its evidence** —
the same shape ADR-0136 already landed for a different question.

## Decision

### D1 — The Kind decides and never creates *(decided 2026-12-14: **(a)**)*

**(a) DECIDED — ComputePlacement is a decision, not an actuator.** `apply` of a
ComputePlacement evaluates the policy against the configured destinations and writes a *decision
record*: the ranking, every value that produced it, every exclusion with its reason, the evidence
behind each latency figure and the moment it expires. It creates nothing anywhere. The operator
then applies the target manifest at the destination the record names, with the commands that
already exist.

- It keeps ADR-0114 D1, guardrail #1 and guardrail #2 intact, with no successor needed.
- It is the shape this repository has twice chosen deliberately: ADR-0137 D1 and ADR-0136.
- The whole of §4 of the ask — request-id, idempotency key, serialised concurrent requests,
  `UNKNOWN` after an ambiguous timeout, "never re-send automatically to another cluster" —
  becomes unnecessary rather than unbuilt, because nothing is sent.
- Cost, stated plainly: the operator performs one more step, and the engine cannot promise that
  the destination still had the headroom when the apply ran. **D4 makes that gap explicit in the
  record** rather than hiding it behind a re-validation that is a race either way.

**(b) NOT TAKEN — ComputePlacement creates at the chosen destination.** The engine becomes the
authority for a remote creation and owes the full recovery protocol of the ask. Recorded in full
because the measurement under it corrected this ADR's own first draft, and because the day the
question returns it should return against what was actually weighed, not against a summary.

The cost of (b) is **not** what a first reading suggests, and the split matters enough to be
measured rather than asserted. "The engine writes to a system it does not own" is **already the
pattern**: `crates/providers/delonix-provider-proxmox/src/lib.rs` carries `create_vm`,
`create_vm_import`, `clone_template` and `create_firewall_ipset`, and the crate issues 15 `POST`,
6 `PUT` and 8 `DELETE` against a remote Proxmox API (ADR-0008); `delonix-provider-truenas`
provisions on a NAS (ADR-0009). A credential the operator configured, an endpoint outside the
manifest, a resource created elsewhere — none of that is new, and none of it is what ADR-0010 was
rejected for.

So (b) separates in two, with very different prices:

- **Writing at ONE named destination** — ordinary provider work, in the shape ADR-0008 and
  ADR-0009 already set. No successor ADR, no amended guardrail. What it does owe is the recovery
  protocol of the ask, because an idempotency ledger over a remote creation is state this engine
  does not keep today for anything.
- **CHOOSING the destination automatically** — this is the part ADR-0114 D1 decided lives one
  layer up, because it is gap #2 and gap #4 by name. It is also the part that reaches for a
  destination registry, which is guardrail #1.

- One command instead of two, and the operator cannot drift from the decision.
- Had (b) been taken, **the choosing half** would still have needed its own ADR superseding
  ADR-0114 D1. The writing half would not: a provider for a named cloud is an ADR of its own,
  about that provider's contract, not about this boundary — which is why ADR-0142 (the
  Clouds2Africa provider) is unaffected by this decision and proceeds on its own terms. Under
  (a) a provider is simply reached the way Proxmox already is, by an ordinary `vm apply` the
  operator runs at the destination this Kind recommended.

### D2 — The Kind is named `ComputePlacement`, and `placement` keeps its ADR-0133 meaning

ADR-0133 already gives a `DatabaseServer` a `placement:` block meaning *container or VM, and
which node*. This Kind is a different axis: *which destination at all*. Two things called
placement in one CLI is the defect `Environment` was named to avoid — `kinds.rs` says so in the
row: Kubernetes owns the word `Deployment`, so the Kind is not called that.

The name is kept because the collision is between a **Kind** and a **field of another Kind**,
which the engine already distinguishes everywhere, and because no better noun survived: `Choice`
and `Proposal` describe the output rather than the subject. What closes the collision is that
**`ComputePlacement` has no `placement.runtime` and no `placement.node`** — those stay ADR-0133's
and are refused here by name, not ignored. The reverse is also true: a `DatabaseServer` does not
grow a `continent` or a `strategy`.

### D3 — Destinations come from what the operator already configured

Three sources, all declared, none discovered:

- **Kubernetes:** contexts from kubeconfigs explicitly marked trusted, each with an explicit
  authorization per cluster **and** per namespace. Aliases of one cluster are collapsed by
  verified identity, never by name. Nothing is probed that was not named.
- **Engine destinations:** nodes this operator's CLI is already a client of (ADR-0116), carrying
  ADR-0115's `topology.delonix.io/region` and `/zone`.
- **External offers:** the catalogue of D7, which is advisory only and can never be a target of
  a write.

A destination the operator has not authorized is not excluded with a reason — it is *not a
destination*, and does not appear.

### D4 — A decision is evidence with an expiry, and it says so

Every figure in the record carries where it came from, when it was taken and when it stops being
usable. Three states, never collapsed: **measured** (a probe this invocation ran or a stored
sample still inside its window), **estimated** (derived, and from what), **unknown** (with the
reason). A record whose evidence has expired does not silently become stale advice: reading it
back reports the expiry, and `drift` reports it as expired rather than as drift.

This is also where D1(a)'s cost is paid honestly: the record states the moment its capacity
figures were true. It does not claim they are true now.

### D5 — Latency is measured, never inferred from geography

- The metric is a TCP connect time to an endpoint that is authorized and representative of the
  service, region and network path. Comparisons are only ever made between the same metric, the
  same origin and the same window.
- `p95` is the value at position `ceil(0.95 × N)` of the ascending series, counting from 1.
- A series needs `minSamples` **successes**, and is discarded above a 5 % failure ratio
  (configurable). Attempts, failures, sample count, the hour and the validity are all recorded.
- The origin is resolved from an explicitly chosen host or an already-configured authenticated
  probe in the named zone, expressed in ADR-0115's vocabulary. **The location of the CLI is not
  an origin** unless it is on the relevant network and says so.
- Expired, insufficient or wrong-path evidence **prevents selection by latency**. It does not
  degrade to a guess. Distance is never a proxy for latency, and a regional approximation is
  labelled as one and ranked separately.

### D6 — Headroom is what is left for *this* resource, and one destination must hold all of it

Availability here means *present headroom for this resource*, not an SLA and not a history.

- For Kubernetes: from each node's `allocatable`, subtract the effective requests of the Pods
  already assigned and still active, plus the configured operational margin; account for init
  containers, sidecars and overhead per the supported version, without double counting. Only
  `Ready` and schedulable nodes count, and taints, tolerations, required affinity, Pod capacity,
  volumes and special resources are all checked. Any mandatory constraint that cannot be
  evaluated reliably is marked **indeterminate** and removes that destination from automatic
  choice rather than being assumed satisfiable.
- **One node must hold the whole Pod**, and the namespace's residual quota applies as well.
  Fragmented capacity is never summed to justify a choice. The node itself is the Kubernetes
  scheduler's to pick; this Kind picks the destination.
- Scoring: per eligible node, the smallest residual fraction across the requested resources after
  subtracting the new resource; per destination, its best node's score, tie-broken by the number
  of eligible nodes and then by a stable identifier.
- Instantaneous usage telemetry is complementary and never the basis. Missing visibility is
  reported as a gap, not filled in.

### D7 — The African-cloud catalogue is data, advisory, and never a write target

A configurable catalogue — operator country, the region's physical location, services, official
endpoints, authentication *by reference*, provenance and validity — living as data under
`bins/delonix/data/`, not as a Kind. It distinguishes an African operator from a multinational
with a region in Africa, and shows local operators first.

- Only the minimum technical parameters are ever sent. **Never** a manifest, a private image,
  application data or a secret.
- No write operation against any provider, under any flag.
- A catalogue entry never confers the authorization of D3. Eligible destinations and external
  recommendations are printed as two separate things, and the first is never inferred from the
  second.
- A catalogue failure never changes the local result: the local decision is printed first, the
  suggestions after, and their absence is stated.
- Evidence is graded exactly as the ask grades it: explicit, recent, sufficient availability →
  recommended with its validity and no promise of a reservation; a catalogue, a price, an account
  quota or a listed instance type → *capacity unconfirmed*, outside the verified recommendations;
  expired or unreachable → *unknown*, with the reason; insufficient or a forbidden country →
  excluded, with the reason.
- Residency is the **intersection** of the project's policy and the request's, applied before any
  consultation, and to replicas and backups as well as to the primary. It is never relaxed
  because no alternative was found.
- The best **technically verified** offer and the best **authorized executable** destination are
  shown as two separate answers, and an advisory offer is never promoted to executable because it
  won on the numbers. No operator is ever favoured by name.

**An entry is not a contract, measured 2026-12-14.** Clouds2Africa was taken as the worked case,
because it is the one a reader will reach for first:

| Checked | Result |
|---|---|
| `docscloud.angolacables.co.ao:443` | refuses the connection — `Failed to connect ... after 1745 ms` |
| `clouds2africa.com` | serves **HTTP 200** with a valid DigiCert/RapidSSL `*.clouds2africa.com` certificate, but the server does **not** send the intermediate, so the chain does not verify in a strict client |
| its landing page | a client-rendered application whose HTML carries the title and nothing else: zero occurrences of `token`, `OpenStack`, `Keystone`, `SDK`, `Terraform`, `docs` or `developer`, and no link to any documentation |

So no public API contract is discoverable today, and the second row matters on its own: a
provider required to use validated TLS cannot validate that chain as it is currently served.
Where the contract cannot be read, the catalogue entry carries `PROVIDER_API_UNVERIFIED` and
names what is missing. A simulation is never presented as a working integration, and an operator
that was never reached is never listed as if it had been.

### D8 — The three targets reference the Kinds that already exist

`target.kind` is a discriminated Rust enum over `Pod`, `VirtualMachine` and the ADR-0131 database
Kinds, read through the existing manifest readers, with local file references resolved relative
to the manifest. Exactly one target per request; incompatible fields are refused by name, never
ignored.

- **`Pod`** references ADR-0123's written Kind and its Kubernetes translation. A new `v1/Pod` with
  a stable name is accepted; fields of an object that already ran, `nodeName`, and dependencies
  that cannot be validated are refused. Nothing — no Secret, no volume, no credential — is ever
  copied between clusters. If requests for CPU or memory are still absent after the destination's
  defaults are applied, explicit values are required rather than guessed.
- **`VirtualMachine`** references the existing Kind by `manifestRef`.
- **`Database`** references ADR-0131's `DatabaseServer`/`Database`, and inherits ADR-0133's
  `placement`/`storage` blocks untouched. This Kind contributes *which destination*; ADR-0133
  contributes *what it runs on and what the bytes land on*. A VM on its own never satisfies a
  request for high availability, and an offer that cannot evidence a demanded guarantee is
  excluded rather than discounted. `managed` and `selfHosted` are never swapped implicitly.
- Credentials are taken by reference and never printed. **No PostgreSQL driver is added**:
  D1(a) creates nothing, so there is nothing to run `SELECT 1` against, and the readiness probe
  of the ask belongs to whoever performs the create — ADR-0131's `Database` Kinds when they are
  built, not this one. Settled by the Accept, not deferred.

### D9 — `replace_loss` is `Always("the measured evidence behind a past decision")`

Required by ADR-0120 D4. A decision record can be recomputed; the *measurements that produced it*
cannot — a round trip taken last Tuesday from an origin that no longer exists is gone. Under
D1(a) the Kind owns no remote resource, so the loss is the evidence and only the evidence; the
target manifests are the operator's files and are not this Kind's to lose.

This is now settled by the Accept: under (a) the Kind owns no remote resource, so the text stays
the evidence and nothing else.

### D10 — The surface rides the generic verbs; there is no `delonix compute` group

Decided by the owner, 2026-12-14. The ask's `delonix compute plan|suggest|apply|status|clusters`
maps onto what exists:

| In the ask | Here |
|---|---|
| `compute plan -f x.yaml` | `delonix plan -f x.yaml` |
| `compute apply -f x.yaml` | `delonix apply -f x.yaml` |
| `compute status <id>` | `delonix describe computeplacement <name>` |
| `compute clusters` | `delonix get kubernetesclusters` |
| `compute suggest` | **output of `plan`**, not a verb: the ranking, the exclusions and the external suggestions are what a plan prints, in a table and in versioned JSON |
| `--suggest-africa` | a field of the document (D7), not a flag — the policy belongs with the policy |

This is what keeps the change inside the paths the owner has opened: the `kind: Pipeline` commit
(`3627a04f7`, 2026-12-14) is the measured precedent — 20 files, all of them inside
`.reversa/reversa-config.json`'s `allowedPaths`, and `main.rs` not among them. A new top-level
group would need `bins/delonix/src/main.rs`, `docs/cli-stability.md` and four ratchet baselines,
none of which is open.

## The shape

```yaml
apiVersion: compute.delonix.io/v1alpha1
kind: ComputePlacement
metadata:
  name: erp-db
spec:
  target:
    kind: Database                 # DatabaseServer/Database of ADR-0131, by reference
    manifestRef: ./db.yaml
  destinations:
    kubeconfigContexts: [prod-ao, prod-na]   # trusted and authorized, per D3
  policy:
    residency:
      continent: AF
      allowedCountries: [AO, NA, ZA]         # intersected with the project's policy
    strategy: LowestLatency                  # | MatchBaseline | MostHeadroom | Balanced
    requireBestOffer: true                   # the winner is never silently substituted
    latency:
      origin: { zoneRef: luanda-app }        # ADR-0115 vocabulary, not the CLI's location
      metric: tcpConnectP95
      maxMs: 25
      windowSeconds: 300
      minSamples: 30
      maxAgeSeconds: 60
      maxFailureRatio: 0.05
  suggest:
    externalOffers: true                     # D7; advisory, never a write target
```

`MatchBaseline` adds `baselineRef` and `toleranceMs`; `Balanced` needs `toleranceMs` and no
baseline; `MostHeadroom` needs no `latency` block and refuses one that declares a limit it will
not use.

### Ranking, and the worked example

Any declared limit is applied **before** ordering, never as a tie-break.

- **`LowestLatency`** minimises p95 within `maxMs`.
- **`MatchBaseline`** requires `p95 ≤ min(maxMs, baseline p95 + toleranceMs)` and accepts faster
  destinations. The baseline must itself be valid and measured under the same conditions. Within
  the limit, the larger evidenced margin wins, then the lower p95.
- **`MostHeadroom`** takes the margin of D6 as the first criterion.
- **`Balanced`** forms a group of everything within `maxMs` whose p95 is at most *the lowest
  eligible p95 plus `toleranceMs`*, and inside that group takes the largest comparable residual
  margin, then the lower p95, then the stable identifier. It is the strategy for "as fast as the
  fastest, within a few milliseconds, and then give me room to grow".
- Where an offer has no comparable margin, that tie-break is dropped **for the whole group**, not
  silently for that one row. Every ordering ends on a stable identifier.

`requireBestOffer: true` blocks any substitution of the winning offer: if the destination that
won cannot be used — not authorized, not eligible for execution, evidence expired between the
ranking and the use — the answer is a refusal naming which, never the runner-up. Without it, the
runner-up is offered explicitly as a substitution and labelled as one.

The baseline example, with a baseline of 18 ms and a tolerance of 3 ms: A measures 12 ms, B
measures 20 ms with the larger margin, C measures 22 ms. `LowestLatency` chooses **A**.
`MatchBaseline` admits A and B and chooses **B**. C is outside the 21 ms that second policy
permits.

The `Balanced` example, with a tolerance of 3 ms: A at 12 ms with a 20 % margin, X at 14 ms with
45 %, C at 16 ms with 70 %. The lowest eligible p95 is 12, so the group is everything at or below
15 ms: A and X are in it and **C is out of the group despite having the largest margin** — which
is the whole point of the strategy, and the case a reviewer should check. Inside the group the
larger margin wins, so `Balanced` chooses **X**, while `LowestLatency` still chooses A. Drop A to
10 ms and the group becomes everything at or below 13 ms, which is A alone: `Balanced` then
chooses **A**, and nothing is created at X.

Every table and every JSON document shows the values, the group boundary and each exclusion.

## The row in the Kind table

| Column | Value | Why |
|---|---|---|
| `kind` | `"ComputePlacement"` | D2. |
| `plural` | `"computeplacements"` | — |
| `short` | `&["cpl"]` | `cp` collides with nothing today but reads as a copy; `placement` is the field name of ADR-0133 and must not become a shortname here. |
| `api_version` | `compute.delonix.io/v1alpha1` | `v1alpha1` because D1 is undecided and the shape will move. The column exists per Kind precisely so a domain prefix can be adopted one Kind at a time. |
| `domain` | `Domain::Composition` | It composes a decision over other Kinds; it is not a resource of its own. The same answer `Environment` and `KubernetesCluster` give. |
| `form` | `Form::Primary` | Its own apply, survives the load. |
| `in_stack` | `false` | Like `KubernetesCluster` and `Environment`: not a resource of this node, and an apply order over a decision means nothing. |
| `stack_group` | `""` | Follows from `in_stack: false`; `stack_group_absent_reason` must carry the sentence, so that a Kind silently missing from a Stack does not read as an oversight. |
| `converges` | `true` | Changing the policy re-evaluates and rewrites the decision; it is not "ensure present". |
| `teardown` | `true` | Removes the record. What it destroys is D9. |
| `namespaced` | `Namespaced::Never` | The destination carries the namespace, as a field of the request. A namespace on the decision itself would mean a second, disagreeing answer. |
| `presence` | `Presence::Registry` | A record under `<root>/placements/<name>`, read back by `get` and `describe`. |
| `replace_loss` | `Always("the measured evidence behind a past decision")` | D9, under D1(a). ADR-0120's scope paragraph needs a dated addendum naming this Kind — an Accepted ADR is not rewritten, and `every_kind_with_a_teardown_has_answered_what_it_destroys` requires the name to be there. |

A Kind missing from the `hot_fields` table (`crates/contexts/delonix-stack/src/app/reconcile.rs:347`)
becomes create-only **in silence** — the defect `kind: Node` had and the parity test could not
see. The row above is not complete until `hot_fields` has its entry.

## What this does not do

- **It does not place.** Under D1(a) nothing is created, moved or reserved anywhere. No cluster
  creation, no worker added, no migration of an existing resource or its data, no reservation, no
  purchase, no autoscaling, and no execution on a suggested cloud.
- **It does not promise constant latency.** A TCP connect is not a SQL query time, and the record
  says so in those words.
- **It does not survive its own evidence.** A decision is true as of the moment it states.
- **It does not see a human's hand.** Like `plan` everywhere else in this engine, it compares
  against what was declared and configured; a change made with `kubectl` is invisible to it.
- **It does not become a fleet registry.** D3 is the whole defence, and it is a design constraint
  rather than a promise: the destination list is read per invocation and never stored as
  authority.
- **It does not add a database driver, a Kubernetes client library, or any workspace dependency.**
  D8.

## Phases, each with its gate

| Phase | What lands | Gate |
|---|---|---|
| **F0** | This ADR, with D1 answered. **Closed 2026-12-14.** | The README row and `adr_status_gate.py` agree; no code. |
| **F1** | The Kind with no evaluation: the row in the facts table, the `hot_fields` entry, the schema, the validator, the three example manifests under `examples/`, `get computeplacements`, `describe`, the ADR-0120 addendum. | A ComputePlacement applies, is read back, and decides nothing. The parity test sees it as more than create-only, and `every_kind_with_a_teardown_has_answered_what_it_destroys` passes with the D9 text. |
| **F2** | Destinations and headroom (D3, D6): trusted contexts, per-cluster and per-namespace authorization, alias collapsing by verified identity, parallel reads with bounded timeouts, the per-node residual-fraction score, every exclusion with its reason, in a table and in versioned JSON. | The ask's A/B/C example: A excluded for fragmentation, B chosen at 50 % against C's 25 %. Insufficient RBAC, an expired inventory, a changed quota and an indeterminate constraint each exclude with a named reason and never with a guess. |
| **F3** | Latency (D4, D5): the probe, the p95 at `ceil(0.95 × N)`, the failure ratio, the window and the expiry, the three strategies, the origin resolved from ADR-0115's vocabulary. | The 12/20/22 ms scenario under both strategies. An unavailable origin, an expired baseline, insufficient samples, a tie, and the lowest latency sitting in a forbidden country each refuse selection-by-latency rather than degrading to an estimate. |
| **F4a** | The catalogue as **data** (D7): the file, its provenance and validity, the operator-supplied inventory fallback, and residency evaluated from them — the intersection of the project's policy and the request's, taken before any destination is read. | A destination in a forbidden country is excluded with the country and the file it was read from, and still carries its measurement; a country that is not established is indeterminate, never eligible; an empty intersection refuses the request. A catalogue failure leaves the local decision unchanged, and where no offer is verifiable, it is stated. |
| **F4b** | One read adapter against a documented regional-capacity API, the evidence grading of D7 over what it returns, and the written procedure for adding an operator. | Captured calls show zero writes and zero private data — structurally: the fetch trait has no verb but `GET`, and the comparison against the ask is local, so no figure of the request leaves the machine. Suggestions appear with no eligible destination present, because the renderer does not read the local outcome. |
| ~~**F5**~~ | **Out of scope: D1 was decided (a).** Kept as the record of what (b) would have required, not as work. The actuation and the whole recovery protocol of the ask — the intent, the request id, the hash and the idempotency key persisted atomically before the first write; reconciliation in the same tenant and region after an ambiguous answer, never a blind retry and never another cloud; partial resources reported and volumes with data preserved. The **automatic choosing** half needs its own ADR superseding ADR-0114 D1 first; the **writing** half does not, and a provider for a named cloud is its own ADR about that provider's contract. | Does not start before D1. A concurrent double apply, a restart and a timeout after acceptance each leave one logical instance or `UNKNOWN` until reconciliation — never two. |

Each new CLI leaf needs its four records in the documentation gates, and `docs/testing/folhas.tsv`
and the architecture report are re-derived in the same commit, as the Pipeline commit did.

## The acceptance criterion

Given a target manifest, a residency policy, an origin and a set of destinations the operator has
authorized, a single `delonix plan -f` prints: a ranked list of eligible destinations with the
measured value behind each position, every excluded destination with the reason it was excluded,
the evidence state of every figure (measured, estimated, unknown) with the moment it expires, and
— separately labelled — any external offer that is merely advisory. If a mandatory requirement
cannot be evidenced, the output refuses to choose and says which requirement, and **nothing is
created anywhere, under any flag**.

## What the owner still has to decide

**Nothing here is open.** D1 was decided (a) on 2026-12-14, and **D2 was decided on
2026-12-15: the name `ComputePlacement` stays** — see the addendum at the foot of this
document. The one dependency this section used to carry read:

1. ~~Whether D2 keeps the name `ComputePlacement` next to ADR-0133's `placement:` field.~~
   Decided 2026-12-15 by the owner: it keeps it.

**The ADR-0115 dependency is closed.** It was accepted the same day (PR #1477) after its claim of
being already built was re-measured rather than believed: one validator called by *both* writers,
DX-1001 naming which fault it found, and 31 `node_meta` tests passing. So D5's origin vocabulary
is the validated one, and the promise that two nodes cannot be spelled `luanda` and `Luanda` is
kept rather than pending.

That Accept also answered ADR-0115's own open question 2, which had been left for whoever became
its first consumer — and this ADR is that consumer. **A region without a zone is a complete
origin**, because D5 infers nothing from the hierarchy: a region and a zone address a vantage
point, they do not measure a distance. The rule it fixes binds this Kind too — **group by those
keys, never compute with them.** Deriving "closer" from two region strings is the inference D5
forbids, and it would reintroduce gap #4 of ADR-0114 under another name.

**F1 is not blocked by the write policy, and this is worth stating plainly because the opposite
is easy to assume.** D10 exists so that it is not: the `kind: Pipeline` F0+F1 commit that landed
on `develop` (`27f264be2`, #1463) touched **26 files, not one of them `main.rs`**, and every one
of the 26 falls inside the `allowedPaths` of `.reversa/reversa-config.json` as they already
stand. A Kind that rides the generic verbs enters through `kinds.rs`, `verbs.rs`, `manifest.rs`,
`schema.rs`, `cmd/mod.rs` and a module of its own under `cmd/` — all open. `main.rs` would be
needed only for a `delonix compute` group, which is the thing D10 declined.

One act outside this document does stand in F1's way, and it is the owner's alone: the
work-in-progress ceiling already holds three worktrees, so `gitflow start` refuses a fourth.

## What the Accept decided and confirmed (2026-12-14)

**D1 is (a): the Kind decides and never creates.** That is the whole decision, and three things
follow from it that a reader should not have to re-derive:

- **ADR-0114 D1 is untouched**, and so are guardrails #1 and #2. No successor ADR is owed by this
  work, and none is being written.
- **§4 of the ask is not unbuilt — it is unnecessary.** The request id, the idempotency key, the
  serialised concurrent requests, the `UNKNOWN` after an ambiguous timeout and the rule never to
  re-send to another cluster all existed to make a remote creation safe. Nothing is sent, so
  none of them has anything to protect. F5 records what they would have cost; it is not work.
- **ADR-0142 is unaffected.** Writing at one named destination was never the part this boundary
  governed, and under (a) a cloud provider is reached exactly as Proxmox already is: by an
  ordinary `vm apply` the operator runs, at the destination this Kind recommended and evidenced.

What the Accept confirms beyond D1 is D2 to D10 as written, with their two live dependencies
named above. The honest cost of (a), stated once more so it is not discovered later: **the
engine cannot promise that the destination still had the headroom when the operator's apply
ran.** D4 is what keeps that from being hidden — a decision states the moment its figures were
true, and expiry is reported as expiry rather than as drift.

**F1 may start**, with D9 fixing what the facts row's `replace_loss` states:
`Always("the measured evidence behind a past decision")`, and not the target manifests, which
are the operator's files and never this Kind's to lose.

## Addendum (2026-12-14): F1 measured two cells of the row wrong

Two facts this ADR asserts about the Kind's **registration** — not about any decision — were
measured wrong when F1 built it. Corrected here as an addendum rather than as an edit above,
because the ADR is accepted and an accepted decision is not rewritten. D1 to D10 are untouched.

**`in_stack` is `true`, not `false`, and the row alone is not enough.** The table above said
`false`, by analogy with `kind: Environment` and `kind: KubernetesCluster`, which are statements
about somewhere else. The analogy does not survive F1's own acceptance criterion, which is that *a
ComputePlacement applies*: a Kind with `in_stack: false` is ignored by `apply` with a warning, so
the one verb this phase promises would never reach it. `in_stack: true` on its own is not enough
either — the apply order is derived from `cmd::stack::LAYERS`, and a Kind absent from that slice is
never a step.

That second half was measured against `kind: Pipeline`, which is in exactly that state on develop
(`in_stack: true`, `stack_group: "pipelines"`, an arm in `apply_layer` whose own comment claims
«This match and LAYERS are the same list», and **no row in LAYERS**). Against the unmodified
binary: `plan` promised `Summary: 2 to create`; `apply` printed **zero bytes**, exited 0 and wrote
no `pipelines/` directory; and the stack revision it stored recorded
`{"ok": true, "summary": {"create": 2}}`. A Kind can therefore be registered, planned and
*reported as applied* while nothing is applied at all. F1 consequently registers `ComputePlacement`
in three places — the facts row, the `LAYERS` row and the `apply_layer` arm — plus `stamp_all` and
`destroy_one`, which the engine's own fail-closed checks demanded in turn. Its `LAYERS` row is
**appended**, never inserted: a row moved inside that list changes the order live manifests are
applied in, and a row at the end cannot.

**`api_version` is `compute.delonix.io/v1beta1`, not `v1alpha1`.** The reason given above —
`v1alpha1` because the shape will move — is not available in this catalog. ADR-0086 D5 made
`v1alpha1` the name of the *pre-catalog* spelling, and `convert_api_version` rewrites
`compute.delonix.io/v1alpha1` to `compute.delonix.io/v1beta1` for every Kind in the nine original
domain groups. A Kind born at `v1alpha1` in `compute` is therefore indistinguishable from a legacy
file: measured, the example manifest loaded with a deprecation warning and then failed as an
unknown apiVersion. An alpha-level Kind would need a group of its own, which ADR-0086 D6 reserves
for providers. `stack_group` is `"computePlacements"`, in the camelCase the other groups use.

The example manifest promised by F1 lives at `examples/compute/computeplacement.yaml`, and the
`kind: Stack` example gained a `computePlacements:` group, which is what
`every_stack_group_loads` and `the_stack_example_names_every_group` require of any Kind that
claims one.

## Addendum (2026-12-15): what F2 built, and the two things it reports instead of evaluating

F2 is built: destinations and headroom, D3 and D6. Its gate is met by
`the_worked_example_excludes_a_for_fragmentation_and_chooses_b_over_c` — A excluded with the
fragmentation sentence, B chosen at 50 % against C's 25 % — and each of the four refusals the gate
names (insufficient RBAC, an expired inventory, a changed quota, an indeterminate constraint)
refuses with a reason of its own rather than with a guess. The arithmetic is a pure module,
`cmd/compute_placement_eval.rs`, so that a reviewer can check it against the worked example above
without a cluster; the reads are `kubectl` calls from `cmd/compute_placement.rs`, which is how
`cluster.rs` and `appdeploy.rs` already talk to a cluster, and they run in a thread scope with
`--request-timeout` as the bound F2 promises.

Two decisions of detail were taken while building it, and both are the ADR's own rules applied
rather than new policy:

- **`requests` fall back to `limits`.** Kubernetes defaults a container's requests to its limits,
  and every `resources:` block in `examples/compute/pod.yaml` declares `limits` and no `requests`.
  Reading `requests` alone would therefore have placed every example Pod as if it asked for
  nothing — and a request for nothing is eligible everywhere and wins every ranking, which is the
  false positive D6 is written against.
- **The operational margin comes off `allocatable`, not off the remainder.** Taken off what is
  left, the reserve would shrink as the node fills, which is the opposite of what an operational
  margin is for. Measured: a 4000m node whose Pods already request 1000m scores 50 % for a 1000m
  request with no margin and 25 % with a 25 % margin.

**Two things F2 reports instead of evaluating**, because the alternative in both cases is the
estimate D6's last bullet forbids:

1. **An engine destination** (`destinations.nodes`, D3's second source) is read through the node
   contract of ADR-0116, which this phase does not read. It appears in the table as
   *indeterminate* with that sentence, and is not dropped: dropping would make `nodes: [a, b]`
   read as a request that named nothing. Under `requireBestOffer: true` it therefore withholds the
   choice, which is the conservative half of D1(a) and not a defect.
2. **A `Database` target** sizes itself through ADR-0133's `placement:` block, which D2 keeps out
   of this Kind on purpose. Reading it here would be this Kind answering the other axis, so the ask
   is reported as indeterminate and names why.

**The three latency strategies choose nothing in F2, and say so.** D5 holds that expired,
insufficient or off-path evidence *prevents selection by latency* and never degrades to a guess;
in F2 there is no latency evidence at all, so `LowestLatency`, `MatchBaseline` and `Balanced`
report the destinations that hold the request on headroom alone and name F3 as the phase that owes
the figure. `MostHeadroom` is the one strategy F2 answers in full, because D6 is the whole of its
ordering.

**Three defects found while building it, two of them in F1 and all three with a test:**

- `describe` printed «Decision: taken 14 seconds ago **ago**», because `output::fmt_age` already
  ends in «ago». Measured against the real binary on the stub cluster, not reasoned about.
- `headroom` was not among the compared fields, so a request whose operational margin changed from
  0 % to 25 % read as converged — the defect the comment above `RECONCILED_COMPUTE_PLACEMENT_FIELDS`
  warns about in its own words, «a field nothing honours yet must not read as converged». It is now
  compared *and* hot: a changed margin re-evaluates, it does not invalidate the resource the
  evidence is about, which is what keeps `targetKind` and `targetRef` a `Replace`.
- `auth can-i` answers «no» on **stdout** and exits non-zero, so the refusal used to arrive as the
  error string «`kubectl …` failed: no message» — and a substring test for «no» inside it also
  matched `no such host`. An unreachable cluster would have been reported as a cluster that
  refused: an exclusion with a reason, where the honest answer is indeterminate. Read from stdout,
  the two cannot be confused.

**One thing the quota check reports rather than approximates.** A `limits.*` quota bars admission
too and is compared against the target's *limits*; this phase carries one figure per resource,
because the ask falls back from `requests` to `limits` and keeps a single number. Comparing a
request against a limits quota would be right only while the two are equal, so a namespace that
carries one is **indeterminate** and says so, instead of reading as a namespace with no quota.

## Addendum (2026-12-15): F3 measured the round trip, and closed a hole F2 left

F3 is built: latency, D4 and D5. Both worked examples above are its tests, in their own numbers.
The **baseline example** — a baseline of 18 ms and a tolerance of 3, with A at 12, B at 20 and the
larger margin, C at 22 — gives A under `LowestLatency` and B under `MatchBaseline`, with C outside
the 21 ms that policy permits. The **`Balanced` example** — A at 12 ms with a 20 % margin, X at 14
with 45 %, C at 16 with 70 % — gives X, with C out of the 15 ms group *despite having the largest
margin*, and gives A once A drops to 10 ms and the group becomes A alone. `p95` is at
`ceil(0.95 × N)` counting from 1, which for N = 20 is the 19th sample: proven by a test, because
the off-by-one has three plausible spellings and the wrong one reports the slowest attempt as the
95th percentile.

**The hole F2 left, and F3 closes.** F2 shipped with `policy.residency` **validated and never
evaluated**: `validate` checked that `AO` was two upper-case letters and nothing then compared it
to anything, so a destination in a forbidden country was reported as eligible. That is the same
defect the `headroom` field had — a declared constraint that nothing honours must not read as
satisfied. It is now **indeterminate**, as D6 requires, and the row names F4 as the phase that
brings the data: measured on `develop` `4c18d9edc`, the engine records **no country at all**,
ADR-0115 reserves `region` and `zone` and deliberately nothing else, and D5 forbids deriving one
from the other. The consequence is deliberate and visible in the example manifest: a request that
declares residency gets no decision until F4, instead of a decision taken under a rule nobody
applied.

**Three readings this phase had to take, each the ADR's own rule applied:**

- **`baselineRef` is probed by this same pass, and is not one of the destinations.** D5 requires
  the baseline to be measured «under the same conditions», which is checkable only for a series
  this invocation took, from one origin, with one metric and one window. It cannot be a
  destination: in the worked example the baseline is 18 ms while the destinations measure 12, 20
  and 22, so a reading that required it to be among them could not express the example it exists
  for.
- **The origin must resolve to this host.** D5 says the location of the CLI is not an origin
  unless it is on the relevant network and says so, and this phase has no authenticated probe
  elsewhere to ask. So `hostRef` must name this host, and `zoneRef`/`regionRef` must match what
  **this node declares** under `topology.delonix.io/zone` and `/region`, read from the node record.
  Anything else probes nothing, and every row carries that reason rather than «no series».
- **The endpoint is the context's API server.** It is the one endpoint this phase can be sure is
  authorized — the operator named the context, which is what D3 means by authorization — and it
  sits on the region and path the destination is reached by. It is **not the service**, and the
  record says which endpoint it is rather than implying otherwise. A per-destination service
  endpoint would need a field this ADR's shape does not define.

**Two measurement decisions, both about not lying with a number.** A timeout counts as a
**failure**, never as a very slow sample: counted as a sample it would put the policy's own
patience into the 95th percentile and make it look like the network's. And the probe **stops once
the failure budget is spent**, because the series can no longer pass D5's ratio whatever the
remaining attempts do — thirty attempts at a fifteen-second timeout against an unreachable
endpoint is seven and a half minutes to learn what the fourth attempt already proved. `attempts`
records what was made, not what was planned.

**A tie does not read as a choice.** When the two fastest measure the same p95, the round trip
selected neither, and the record says so — «2 destination(s) tied at p95 12.0 ms, so the round
trip selected none of them and the larger margin did». The ordering still ends on a stable
identifier, so two runs over one set of facts cannot disagree; what changes is that the record no
longer claims latency decided something it did not. The test that proves it was **written
expecting the wrong destination** and corrected by the run: `a` sorts first by name, `b` has the
larger margin, and `b` is the answer.

`evidenceVersion` is **2**. That is what the field is for: a version-1 document has no `latency`
key at all, and without the version it would be indistinguishable from a version-2 one whose
probes all failed.

**A fourth figure that was declared and honoured by nothing.** `clippy` reported
`LatencyPolicy::window_seconds` as never read, which is the same defect `headroom` and
`policy.residency` had in F2. D5 makes the window part of what two figures must share to be
comparable at all, so F3 now records how long each series took to collect and **discards one
spread wider than the window**: a series collected over an hour is several measurements averaged,
not one measurement of a path. The boundary is `>` and not `>=`, and a test pins both sides of it.

## Addendum, 2026-12-15 — F4a: the catalogue is data, and residency is now evaluated

**The hole F2 left and F3 named is closed.** Three phases of this ADR reported `policy.residency`
as something they could not evaluate, each more precisely than the last, and the reason never
changed: the engine had no **country** for a destination. ADR-0115 reserves `region` and `zone`
and deliberately nothing else, and D5 forbids deriving one key from another — so there was
nothing to compare `allowedCountries` against. F4a does not invent one. It **looks one up**, from
exactly two places, and where neither answers the destination stays `indeterminate` with the
label that was read and the file to put the answer in:

1. `<root>/compute-sites.json`, the operator's own inventory — the fallback the F4 row names.
   It wins, because it is a declaration by whoever runs the cluster, while the catalogue is a
   measurement taken from outside.
2. the shipped catalogue of D7, which carries each operator's regions and their physical
   location.

Three ways a country is **not** established, and none of them defaults: no node carries a region
label; the nodes disagree about the region, so the destination straddles two and neither is
picked; or the region is in neither file. The label read is `topology.delonix.io/region` first and
`topology.kubernetes.io/region` second — on a delonix-built cluster the first is the one the
engine wrote, and a cluster the operator did not build with delonix carries only the second.

**The intersection, and the rule that it is never relaxed.** D7 makes residency «the intersection
of the project's policy and the request's, applied before any consultation». The project's half
is `<root>/compute-residency.json`. The intersection is taken **before a single destination is
read**: an intersection that admits nothing is not «no destination had room», and reading
clusters in order to then say so would be asking a question whose answer cannot change the
verdict. An empty intersection — two continents that differ, or two country lists that share
nothing — **refuses the request**, naming both halves. It does not quietly become «no residency
policy, then», which is what a helpful implementation does with an empty set.

A file that exists and cannot be parsed is an **error**, not an absent policy: the rule
`policy.rs` already states for `policy.json`, for the same reason. A residency policy that became
«no policy» over a trailing comma would place a workload in a country the operator forbade, and
the operator would read `eligible` and believe it. The shipped catalogue is the one exception,
and deliberately — D7 says a catalogue failure never changes the local result, so it is `None` and
the regions it could have mapped resolve to *unknown*, which is indeterminate with a reason and
never eligible on silence.

**`continent: AF` is decided by a list of 54, and the honest half is what it says about the
rest.** The catalogue carries the 54 African states with an ISO 3166-1 alpha-2 code, so a country
the list does not carry is **excluded** under `continent: AF` and says so. For any other
continent the shipped data maps nothing, so the policy is reported as **unevaluable** rather than
satisfied: whether `PT` is in `EU` is not a fact this build carries, and a continent is never
inferred from a country code. That is the same refusal F3 makes for an unmeasurable round trip,
applied to a fact instead of a figure.

**The third time, exactly the same defect.** `policy.residency` was not in
`RECONCILED_COMPUTE_PLACEMENT_FIELDS` either, so a request whose residency changed from `[AO]` to
`[ZA]` read as **converged**: the workload stayed where the old policy put it and `plan` reported
nothing to do. It is now a compared and hot field, as `headroom` became in F2 and
`window_seconds` in F3. The project's half is deliberately **not** in it — that field compares
the document against what was applied from that document, and a changed project policy is a
changed decision, which is why the decision carries the effective intersection and `describe`
prints it.

**The advisory answer exists, and is honestly empty.** `clippy` reported `Operator::name`,
`country` and `multinational` as never read — the fourth instance of the class, and the same
choice as in F3: honour the fields rather than allow the warning. `suggest.externalOffers` now
prints a second answer, after the local decision and under its own heading, which is D7's order
and is load-bearing: an advisory offer is never promoted to executable and never appears as a row
of the table of authorized destinations. F4a makes **no network call at all**, and that is not a
shortcut — every entry the release ships carries `PROVIDER_API_UNVERIFIED`, because ADR-0142
measured the worked case and found no public API contract discoverable. So the answer is D7's last
rule — «where no offer is verifiable, it is stated» — with the operators listed, local ones
first, and what is missing for each, in its own words. Past `validUntil` every entry is reported
as *unknown, with the reason* and not as «no offer»; a validity that does not parse is treated as
expired, because the one failure that must never be silent is a stale entry read as current. The
read adapter against a documented regional-capacity API is **F4b**, and a simulation standing in
for it would be the one thing D7 forbids outright.

**And a fifth, found by reading the fix rather than by a tool.** `label_used` — which
remembers *which* region label carried the value — was assigned and never read: on a cluster that
carries both the delonix and the upstream label, «`ao-lda-1` is unmapped» sends the reader to look
at the wrong one. `clippy` does not flag it, because `get_or_insert` counts as a use. It now names
the label in the sentence, which is what it was written for.

`evidenceVersion` is **3**: 2 added `latency`, and 3 adds `residency` — the effective policy as it
was applied, with each half's provenance — and a per-destination `country` with the file it was
read from. The table gains a `COUNTRY` column, printing the code or the word `unknown`, with the
reasons grouped once below it for the same reason F3 groups the P95 ones: with no labelled node
the sentence is identical in every row, and repeating it is what made the first F3 table
unreadable.

**What F4a does not do, stated rather than filled in.** D7 applies residency «to replicas and
backups as well as to the primary». Replicas of the target land on the destinations this document
names, so the same verdict governs them by construction. A **backup destination elsewhere** — a
bucket in another country, say — is not expressible in this document at all, so there is nothing
here to intersect it with: it is reported as a gap, as the rule above the D7 bullets requires,
and not as satisfied.

## Addendum, 2026-12-15 — F4b: the read adapter, and the rung that stays empty

**One design decision makes this phase's gate provable instead of promised.** The gate is
«captured calls show zero writes and zero private data», which is a property of the protocol and
not of care taken while writing it, so it is built in:

- **Only `GET` exists.** The `Fetch` trait has no other method. There is no code path in the
  adapter that can issue a `POST`, `PUT`, `PATCH` or `DELETE`, under any flag — D7's «no write
  operation against any provider, under any flag» is enforced by the **absence of the verb**, not
  by a branch that declines to use it. A reviewer checks one file, whole.
- **Nothing of the request is sent.** The adapter reads the operator's *published* instance types
  and compares them **locally** against the ask. Asking «do you have 500m of CPU and 512Mi» would
  have been shorter, and the figures of a customer's workload would leave the machine. They do
  not. What crosses the wire is one URL path, and the capture asserts that the manifest, the
  image, the namespace, the context names and the figures appear in no call.
- **Redirects are not followed.** A redirect is where a read turns into a request to somewhere
  the catalogue never named; this tree already shipped that defect once, in the proxmox client.

**What it reads, and why that grade and no higher.** The documented, unauthenticated half of an
OpenStack-compatible compute API: the version document and `flavors/detail`. Those are *listed
instance types*, which D7 grades **capacity unconfirmed** — a flavour that fits the ask proves the
operator **sells** a shape that would hold it, and proves nothing about whether one is free. The
suggestion is the **smallest** type that holds the **whole** request, for the reason D6 requires
it of a node: a request is not satisfied by two instances that each hold half of it, and capacity
spread across several is never summed. A resource the operator does not publish — a GPU against a
list of vcpus and ram — is not a resource it has, so the type does not hold the request; the
branch that ignores what it does not understand would recommend a CPU-only shape for a GPU
workload.

**The rung that was dead, and what made it live.** `clippy` reported `Grade::Recommended` as never
constructed — the **sixth** instance of this ADR's recurring defect, and the same choice as every
time before it: honour the thing rather than allow the warning. D7's `recommended` needs
«explicit, recent, sufficient availability», and **no documented public endpoint serves that
unauthenticated** — an account quota is a ceiling and a price list is a price list, and D7 grades
both as unconfirmed. The one input that can be all of those things is an operator's own **dated
availability declaration**, which is now a field of a catalogue entry with its `declaredOn`,
`validUntil`, capacity and **source**. It reaches `recommended` only when it is all four things at
once, and each one missing drops it a rung by name:

| missing | grade | why it is not the rung below |
|---|---|---|
| recent (past `validUntil`, or a validity that is not a date) | **unknown**, with both dates | an expired figure must not read as «no offer», and must not read as if it still held |
| explicit (no `source`) | **unknown** | a figure with no provenance is not explicit; it is a number |
| sufficient | **excluded**, naming the figure | the operator answered, and the answer was no — that is not an unknown |
| silent about a resource the request needs | **unknown**, naming the resource | a resource not declared is not a resource available, and it is not a zero either |

A declaration is checked **before** the network read, because it is a declaration and not a
measurement of ours — and because a figure the operator published makes the flavour list
redundant. It is still not a reservation and still not an authorization, and the printed answer
says so in as many words.

**Nothing the release ships can be dialled, and a test holds that shut.** Every shipped operator
has no endpoint and no declaration, so `consult_all` over the shipped catalogue reaches the
network zero times — proved by a fetcher that *panics if it is called*. That assertion is what
stops a future entry from quietly acquiring a URL nobody verified.

**Residency still comes first.** D7 puts it «before any consultation», so an operator in a
forbidden country — or one whose country was never determined, which is never read as an allowed
one — is excluded **without being asked**, and the same panicking fetcher proves no call was made.

**The suggestions appear with no eligible destination present**, which is the gate's other half.
`render` does not read the local outcome at all, which is how that is guaranteed rather than
remembered: a suggestion withheld because nothing local was eligible would be hidden in the one
case the reader most needs it.

**Captured on the wire, 2026-12-15.** A local server that records every request — and that
answers `405` to any method but `GET`, so a write would show rather than fail quietly — was put
behind a catalogue entry of its own, and the apply run against it:

```
pedidos capturados: 2
   GET /v2.1/              | corpo: ''
   GET /v2.1/flavors/detail | corpo: ''
métodos: ['GET']
fugas do pedido: nenhuma
cabeçalhos: ['accept', 'host']
```

Two reads, no body, and none of `erp`, `nginx`, `apps`, `prod-ao`, `500`, `512`, `cpu`, `memory`,
`ao-lda-1`, `Pod` or `AO` anywhere in the method, path or body. Two headers, neither of which
names this machine or its operator.

**The live run found a defect of this phase's own, and it is the kind that reads as a
measurement.** The first run reported «no published instance type holds the whole request (3
read)» for a request of 500m of CPU and 512Mi against three perfectly adequate flavours. The cause
was `pods: 1` in the ask: `pods` is the engine's own count of a node's pod slots, which Kubernetes
publishes in `allocatable` and which **no operator sells**, so comparing it against a flavour list
is a category error. It is now named as *not compared*, with the reason, in the printed answer —
and the extended-resource case is deliberately NOT folded into it: `nvidia.com/gpu` is a resource
an operator can sell and does not publish here, so a type that cannot show it does not hold the
request. The two must not collapse, and a test pins both.

**The catalogue is configurable, which D7's own wording asked for and F4a did not deliver.** «A
configurable catalogue», says the decision; F4a compiled one in and read nothing else. An
operator's own `<root>/africa-cloud-catalogue.json` now wins over the shipped entries, a file that
exists and does not parse is an **error** rather than a silent fall back to entries the operator
did not choose, and the printed provenance names **which** file answered — a reader who cannot
tell the shipped entries from their own cannot check either.

### The procedure for adding an operator

Required by the F4b row, and written here because `docs/` is not a path this work may add to.
Every step is a thing to **measure**, not to assert:

1. **Reach the endpoint from outside the operator's network** and record what happened, verbatim,
   with the date — a connection refused, a TLS chain that does not verify, an HTTP status. The two
   entries that ship today are exactly this, and nothing more.
2. **Find the API contract in the operator's own documentation.** A landing page is not a
   contract. If none is discoverable, the entry carries `PROVIDER_API_UNVERIFIED` with what is
   missing, `endpoints: []`, and stops here — it will never be dialled.
3. **Confirm the contract is readable unauthenticated** for the version document and
   `flavors/detail`. If it is not, the entry stops at step 2: F4b holds no credential, because
   authentication is by reference (D7) and there is nothing here to authenticate with.
4. **Record the regions**, each with its country and the values a cluster's region label takes
   (`clusterRegions`). This is what F4a resolves a country by, so an unmeasured guess here places
   a workload in a country the policy was never shown.
5. **Set `country` only from something measured** — the two shipped entries derive it from the
   ccTLD of the endpoint that was checked, and say so in `countrySource`. An operator whose
   country was not determined carries `null`, and a residency policy then excludes it rather than
   assuming it local.
6. **Distinguish an African operator from a multinational with a region in Africa** in
   `multinational`. The order of the printed answer is the only place that distinction is visible
   to a reader who does not read the JSON.
7. **Set `validUntil`** and treat the file as expiring. Past it, every entry is reported unknown
   and **nothing is dialled**: reading an endpoint recorded under figures nobody has rechecked
   would treat the expiry as a formality.
8. **Add an availability declaration only if the operator supplied one**, with its own date and
   source. Never one derived from a price list, a quota or a flavour — those are the rung below,
   and promoting them is the one thing D7 forbids outright.
9. **No operator is ever favoured by name.** The order is local-first and then by id; there is no
   other ranking, and there is no field that could carry one.

## Addendum, 2026-12-15 — D2 decided: the name `ComputePlacement` stays

The owner decided it, and this is the record. Nothing in the Kind, the schema or the code
changes: D2's answer was already `ComputePlacement`, and what was open was whether that
answer survived contact with ADR-0133. It does.

**Why the question existed.** ADR-0133 already owns the word `placement`, as a FIELD on a
`DatabaseServer`: `placement.runtime` (container or VM) and `placement.node`. Two
decisions wearing the same word invite a reader to think one is the other.

**Why one word is enough for both.** They answer different questions, at different scopes,
and the grammar keeps them apart:

| | ADR-0133 `placement:` | ADR-0141 `kind: ComputePlacement` |
|---|---|---|
| what it is | a field inside another Kind | a Kind of its own |
| what it chooses | runtime and node | the destination: cluster, region, provider |
| scope | within ONE node's reach | which destination the resource goes to at all |
| what it does with the answer | the `DatabaseServer` is placed | nothing — it decides and hands over (D1) |

A reader meeting `placement:` is already inside a `DatabaseServer`; a reader meeting
`kind: ComputePlacement` is reading a document whose whole subject is the choice. The
collision D2 was written to avoid would need the two to compete for the same slot, and
they never appear in the same position.

**What this closes.** «What the owner still has to decide» above now holds nothing. With
ADR-0115 accepted the same day (#1477), which D5 depended on, this ADR has **no open
dependency of any kind**: F1 through F4b are built, F4 is complete, and F5 is out of scope
by D1 rather than unbuilt.

**Measured, not recalled (2026-12-15).** The modules are on `develop`:
`compute_placement.rs` (2332 lines), `compute_placement_eval.rs` (2247),
`compute_placement_catalogue.rs` (1238), `compute_placement_offers.rs` (1077) and
`bins/delonix/data/africa-cloud-catalogue.json`. Two of them are **not on `main`** —
closed here means closed on `develop`; promotion is its own act. No pull request and no
remote branch mentions `compute`, `placement` or `0141`, so nothing is in flight that this
addendum could contradict.
