# ADR-0117: A node's declared region is true for as long as it holds data — topology is measured against gravity, not promised

- **Status:** **Accepted** (2026-12-16, by the owner) — the rule and its three enforcement
  points have been implemented since 2026-12-05 (the `node/v1` service, the declarative `apply`,
  and the planner — §6); the behaviour change is named in full below because it turns an
  accepted write into a refusal.
- **Date:** 2026-12-05
- **Deciders:** Walter Angolar (owner)
- **Relates to:** ADR-0114 (**D1 = (a)**, decided 2026-12-05: the fleet lives one layer above, so a
  consumer that places work by `topology.delonix.io/region` is no longer hypothetical). ADR-0115
  (reserved and validated the vocabulary — *shape only*, which is the gap this closes). ADR-0101
  (the node record and its two writers). ADR-0081/ADR-0044 (the volume store and where a local
  volume's bytes live). ADR-0049 (guardrail #2 — why the word "tenant" does not appear in the
  rule, only in the reason for it).

## Context

ADR-0114's D1 was decided in favour of (a): the fleet lives above the engine. The owner's
instruction came with a constraint — *a working production system, and no loss of tenant data*.

That constraint lands in a specific place. Under (a), something above the engine reads
`topology.delonix.io/region` off a node and **places work by it**: a replica here and not there, a
VIP in this region, a k8s control plane in that one. The label stops being documentation and
becomes an input to a decision about where bytes go.

### What a region label actually claims

A local volume's bytes live at `<state_root>/volumes/<name>/_data`, on **that node's disk**
(`crates/adapters/delonix-volume/src/lib.rs`). They do not move. They are not replicated by this
engine, and nothing in the engine knows how to move them to another host.

So `topology.delonix.io/region: luanda` on a node holding local volumes is a claim with physical
content: *the bytes in those volumes are in Luanda*.

### The gap ADR-0115 left, measured

ADR-0115 reserved the prefix and validated the values, and it did that well — an empty region, an
uppercase one, a zone without its region are all refused before any write. But
`validate_topology` takes **one** map: the requested one. It never sees what is already stored.

Read against the code as merged (`crates/foundation/delonix-model/src/node_meta.rs`), both writers
therefore accept this sequence without a word:

```
# day 1
metadata.labels["topology.delonix.io/region"] = "luanda"
# ... volumes are created, a database writes to one of them ...
# day 40, a typo fix that is not a typo fix
metadata.labels["topology.delonix.io/region"] = "benguela"
```

Shape: valid. Generation: bumped, so every watcher is told this is a desired change. Bytes: still
in Luanda. A scheduler above now believes it has a replica in Benguela, and the next failover of
Luanda takes the service down with the data it thought it had elsewhere — or, worse, promotes
Benguela and serves an empty volume.

Nothing was deleted, so no backup catches it. **This is the shape "loss of tenant data" takes in an
engine that has no tenants**: not a `rm`, a lie about position that something above acts on.

The same applies to *removing* an already-declared region: a node that silently stops saying where
it is does not misplace data, but it does disappear from a placement decision that may be holding
the only copy.

## Decision

### 1. An already-declared `region`/`zone` changes only while the node holds no local data

`validate_topology_change(stored, requested, holds_local_data)` refuses a transition of
`topology.delonix.io/region` or `/zone` — to a different value, or to absent — when the node holds
local volume data. A **first** declaration is always allowed: that is the node saying where it has
always been, not moving.

The refusal names the key, both values, and the remedy. New code: **`DX-5004
node.topology_change_refused`**, class **Conflict** and not InvalidArgument — the write is well
formed, and it is the node's own state that refuses it. A caller can tell "you asked wrong" from
"you may not ask this yet", and only the second is worth retrying once the data has moved.

### 2. "Holds local data" is measured, and "local" excludes a network share

The condition is not a count of volumes: a volume whose driver mounts a network share
(`VolumeStore::is_network_share`) keeps its bytes somewhere else, so it exerts no gravity on this
node and does not block a relabel. What blocks is a volume whose bytes are on this disk.

Measured by each writer through the port it already holds, and judged by one function in the
foundation crate — the same split ADR-0115 used, for the same reason: a rule implemented twice
diverges, and ADR-0101 already promised these two writers cannot.

### 3. There is no override flag, and that is the decision

The obvious objection is the node that is **physically carried** to another region with its disks.
Its data really did move; the relabel is really true; and this rule refuses it.

An override was written and rejected, in all three shapes it could take:

- **A CLI flag.** The only local write path for this record is the declarative `apply` (there is no
  `delonix node apply` of its own), so a flag would mean a new CLI leaf and a new surface, to serve
  the rarest case.
- **A manifest field** (`spec.topologyMoved: true`). A guard you can leave switched on in the file
  you apply every day is not a guard. It would be true on day 1 and still true on day 400.
- **An annotation the engine consumes and clears.** Self-mutating input, and the engine writing
  back into the operator's desired state is precisely what the reconcile model refuses.

What all three share is worse than their machinery: **an override is a place where a mistake and a
legitimate act are indistinguishable**, before or after the fact. Nothing downstream can tell a
relocated rack from a fat-fingered label.

So the rule forces the sequence instead of trusting an assertion:

```
cordon → drain the data off → relocate the hardware → relabel (now allowed, the node is empty)
```

That is the sequence a fleet performs for a planned relocation **anyway** — and the one it must
perform if the move is to be safe at all, because carrying a disk between datacentres is not how a
production region gains a replica. The rule costs the rare case one step it should already be
taking, and buys the common case an invariant.

### 4. What the layer above gets, stated as the invariant it may rely on

> **A node's declared region and zone are true for as long as that node holds local data.**

A scheduler under ADR-0114 (a) may place by the label without a liveness check on the bytes. That
is the whole point of deciding this here rather than there: the guarantee belongs to whoever owns
the disk, and asking every consumer to re-derive it is how two consumers end up with two answers.

### 6. On the declarative path the refusal is about ONE resource, not the whole plan

A refusal returned from `node::desired` travelled out through `stack::desired_of`, which
propagates with `?` across all 28 stack Kinds. One blocked node therefore answered `stack plan`
and `stack diff` with a single error and **no plan at all**. Measured, on a manifest holding the
node and one unrelated `kind: Config`: before, one error line and zero plan lines; the Config that
was about to be created was invisible. The operator who most needs to read the plan — the one
moving a region with data on the disk — was the only one who could not.

So the judgement is attached to the resource it is about. `stack::build_plan` marks the node
`Action::Conflict` with the refusal as its reason, and the rest of the plan is produced normally.
This is not new machinery: `build_plan` already does exactly this for a VM the provider holds and
the local registry does not — a refusal discoverable only by reading real state, named on the one
resource it concerns.

The apply stays closed, by three things and not one:

1. a `Conflict` in the plan makes `stack apply` refuse with **nothing changed** — and no flag
   authorises a `Conflict`, which is D3 (no override) expressed in machinery that already existed;
2. the error is the rule's own, so the refusal keeps `DX-5004` and its remedy instead of the
   planner's generic "belongs to another stack"; it is re-measured at the apply, because a volume
   can be created between a `plan` and the `apply` that follows it;
3. `node::apply_one` still refuses on its own, for any path that does not go through a plan.

Why the apply must refuse before the first write and not at the node's own turn: `Node` is **27th
of 28** in apply order. A refusal that fired only where the record is written would land after up
to 26 other Kinds' resources had already been created — volumes, VMs, containers, pods — behind a
plan that had shown a clean `Update` on the node.

**Found while implementing this, and fixed in the same change.** `kind: Node` appeared in the
planner's `hot_fields` table not at all, so every field fell to the `Replace` default and **every**
declarative update of a node was refused as a destroy-and-recreate of the machine — including
`spec.schedulable`, this Kind's reason for existing and the FIRST step of the remedy this ADR
prints. The remedy was not executable. The published schema said so too: `x-delonix-update` read
`replace` on all four Node spec fields. A node record is merged and written whole, in place, so all
five of its compared fields converge live.

Three lists have to agree for a Kind — what the planner COMPARES, what it calls live, and what the
record's `version_fields` emits — and for `Node` they disagreed in both directions at once:
`labels` was emitted and diffed but absent from the compared table (`RECONCILED_NODE_FIELDS` was
an alias of the *schema's* spec-field list), and nothing at all was live.

One direction was already guarded: `hot_fields_are_a_subset_of_the_compared` refuses a live field
that nobody compares, and it is what caught the `labels` half of this while it was being written.
The reverse — a compared field that is not live — was guarded nowhere, and that is the direction
that makes a Kind create-only. `every_field_of_the_node_record_converges_live` closes it for
`Node`, asserting against `NodeRecord::version_fields` rather than a list copied by hand.

### 5. What this does not do

- **No replication, no data movement.** The engine still cannot move a volume between hosts. This
  ADR makes the engine refuse to *claim* a move it did not perform; it does not perform one.
- **No drain.** `unschedulable_reason = "drain"` exists in the record (ADR-0101); draining the
  *data* is the operator's or the layer above's, and `backup` is the tool.
- **No scheduler, no router.** D1 = (a) put those above the engine, and this ADR does not move them
  back.
- **No tenancy.** Guardrail #2 is intact: the rule is about volumes and position, and the word
  "tenant" appears in this ADR only where it explains the owner's reason.

## Consequences

- **A write that succeeded yesterday is refused today**, on both surfaces. An operator or a
  controller that relabels a region on a node holding local volumes now gets `DX-5004` with the
  stored value, the requested one, and the sequence that makes it legal. This is a behaviour
  change, deliberately, and it is why this is an ADR and not a cleanup.
- **An empty node is unaffected.** Fresh nodes, nodes whose volumes are all network shares, and
  first-time declarations behave exactly as before — which is the common case during enrollment.
- **The RPC surface refuses with `FAILED_PRECONDITION`**, not `INVALID_ARGUMENT`: the request is
  well formed, the node's state is what refuses it. A remote caller can therefore tell "you asked
  wrong" from "you may not ask this yet".
- **The refusal can be wrong in one direction only.** If the measurement cannot be taken, the rule
  treats the node as holding data and refuses. A relabel that is blocked is recoverable in one
  step; a relabel that should have been blocked is not recoverable at all.

## Open questions

1. **Should a region change also be refused while a workload is merely RUNNING on the node, data or
   no data?** A stateless container has no gravity, so today it does not block. If a consumer above
   turns out to care about position for reasons other than bytes, this is where it would be added.
2. **Does the layer above need an event for this refusal?** `WatchEvents` carries the generation,
   and a refused write never bumps it, so a watcher sees nothing at all. That is correct but quiet.
3. ~~**Zone-only moves within a region**~~ — **closed, and the strictness stays.** The question was
   whether a zone is rack-level inside one failure domain, in which case refusing a zone-only move
   would be stricter than it needs to be. The owner settled the vocabulary on 2026-12-05: **a
   «site» is a zone**. A zone is therefore a failure domain of its own and the unit a site recovery
   restores — so a zone-only relabel on a populated node misleads a *recovery*, not merely a
   scheduler, which is the more expensive of the two mistakes. No bench needed to loosen what
   should not be loosened.
