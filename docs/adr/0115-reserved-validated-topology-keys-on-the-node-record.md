# ADR-0115: `topology.delonix.io/region` and `/zone` are a reserved, validated vocabulary on the node record — and a zone without its region is refused

- **Status:** **Accepted** (2026-12-14, by the owner) — and it was a decision, not a build: the
  code was already in the tree and is **re-verified at the Accept**, not taken on the word of a
  status line written nine days earlier (see «What the Accept verified»). Open question 2 is
  answered by it, because ADR-0141 arrived as the first consumer; open question 1 stays open on
  purpose.
- **Date:** 2026-12-05
- **Deciders:** Walter Angolar (owner)
- **Relates to:** ADR-0101 (A6 — the node record, its labels and the two writers that share it;
  this is additive to it and changes none of its decisions). ADR-0114 D2 (which authorizes this as
  safe under either boundary). ADR-0090 (state versioning — the `generation` stamp a relabel bumps).
  ADR-0043 (the `DX-` dictionary this adds one number to). ADR-0042 D2 (RFC 9457 problem documents
  on the REST encoding, which is how the new refusal reaches a remote client). ADR-0011 (the
  engine's existing DNS-label validation, whose shape this reuses rather than inventing a second).
- **Supersedes nothing.**

## Context

ADR-0101 gave the node a placement surface: `metadata.labels`, taints, cordon, capacity — written
by two surfaces (the declarative `kind: Node` apply and the `node/v1` `SetNode*` RPCs) over one
record in one place, so that neither can drift from the other.

Labels, though, are a free `BTreeMap<String, String>` and **nothing validates them**:

- `delonix-model::node_meta` owns the *shape* and does no validation at all: `NodeMetadata.labels`
  is the bare map (`crates/foundation/delonix-model/src/node_meta.rs:79-89`), and the crate's own
  test writes `zone = lis1` as an example (`:237`).
- The CLI's `validate` checks taints only — a key and a closed effect set — and never looks at a
  label (`bins/delonix/src/cmd/node.rs:93-110`).
- On the node API the asymmetry is in the same file: `set_node_taints` validates **every** taint
  before any write, by name, with a message that lists the legal effects
  (`crates/interfaces/delonix-node-api/src/service.rs:191-218`), while `set_node_labels` is a
  two-line full replace with no validation of anything
  (`crates/interfaces/delonix-node-api/src/service.rs:176-187`).

So today two nodes in the same datacentre can be labelled `region=luanda` and `region=Luanda`, or
`regiao=luanda`, or `region=` (empty), and every one of those is accepted and stamped as a desired
change. Any consumer that asks "which region is this node in" has to invent the parsing, and two
consumers will invent two.

**And the two writers already drift, which ADR-0101 said they could not.** Found while reading for
this ADR, not by a report: `set_node_labels` assigns the whole map —

```rust
r.metadata.labels = req.labels.into_iter().collect();
```

— so an RPC relabel **deletes the reconciler's own `delonix.io/*` bookkeeping labels**. The
declarative writer is careful about exactly this: `merged` filters the manifest's labels through
`node_meta::user_labels`, then puts the reserved keys back (`bins/delonix/src/cmd/node.rs:114-128`),
and its test is named `merge_replaces_user_labels_but_keeps_reconciler_bookkeeping` (`:298`). One
writer preserves the bookkeeping, the other wipes it. The consequence is not cosmetic: the
bookkeeping is what tells a later `stack apply` that the record is managed, and
`node_meta::user_labels` is what keeps an ownership stamp from looking like a relabel to the version
counter.

A free-string region is cheap to fix now and expensive later: every record written before the
vocabulary exists is a record to migrate.

## Decision

### 1. Two reserved keys, under a prefix of their own

```
topology.delonix.io/region   — required to speak about placement at all
topology.delonix.io/zone     — a subdivision of that region; optional
```

They are **ordinary labels**, in the same map, visible to `user_labels` and counted by the version
stamp like any other. Reserving them means only this: when present, their value must be valid, and
nothing else may sit under the `topology.delonix.io/` prefix.

- **The k8s-aligned spelling is deliberate.** `topology.kubernetes.io/region` and `/zone` are the
  keys every Kubernetes scheduler, CSI driver and topology-spread constraint already reads. A
  consumer that maps the two vocabularies does a prefix swap and nothing else. The engine does not
  *use* the k8s domain, because these are the engine's records, not Kubernetes'.
- **`delonix.io/` was not reused**, even though it is already reserved: that prefix is the
  reconciler's own bookkeeping, filtered out of the user-facing surface by `user_labels`. A region
  is operator data that a control plane must *see*, so it belongs on the visible side of that
  filter. A separate prefix also makes "an unknown key under the topology prefix" a refusal rather
  than a silent accept.

### 2. One validator, in the foundation crate, used by both writers

`delonix_model::node_meta::validate_topology(&labels)`. Pure, no I/O, one place:

- **Form.** A value is 1–63 characters of lowercase letters, digits and `-`, starting and ending
  with a letter or digit. This is the DNS-label rule the engine already applies to names
  (ADR-0011), reused on purpose — a region name ends up in a DNS zone, a VIP's hostname or a
  cluster name often enough that accepting something DNS cannot carry is a trap.
- **Empty is a refusal, not an absence.** `region: ""` is a key that claims to say something and
  says nothing; absent is absent.
- **A zone requires its region.** `zone` without `region` is refused by name. A zone is a
  subdivision; a subdivision of nothing cannot be compared, scheduled on, or spread across, and a
  consumer reading it would have to guess which region it subdivides.
- **An unknown key under `topology.delonix.io/` is refused**, listing the two that exist. A
  misspelling that is silently accepted is the defect this whole ADR is about, one level up.

### 3. Both writers call it before writing, and the node API stops wiping bookkeeping

- `kind: Node` apply: validate in the same place taints are validated, so a manifest is refused
  whole and nothing is written (the existing `validate` contract).
- `SetNodeLabels`: validate the request before the write, in the same shape `SetNodeTaints`
  already uses, so the two RPCs refuse alike.
- `SetNodeLabels` also stops replacing the reserved bookkeeping: it filters the request through
  `user_labels` and restores the record's own `delonix.io/*` keys, which is what the declarative
  writer has always done. **This is a bug fix riding along, and it is named here rather than
  smuggled in**: the two writers were drifting on something ADR-0101 promised they could not.

### 4. One new dictionary number

`DX-1001 node.invalid_topology_label` (class 1, invalid argument; domain `Engine`, where the node
record's other numbers live — `DX-5003` is the cordoned-node conflict). Every refusal above exits
with it, so a remote caller gets one RFC 9457 `type` for the whole class and the CLI exits 1.

### 5. What this does NOT do

Said out loud, because the gap between "the node carries a region" and "requests go to the nearest
region" is most of the work:

- Nothing *reads* the keys for placement. There is no scheduler here, and ADR-0114 D1 has not been
  decided.
- Nothing discovers a region. An operator declares it; the engine does not infer it from an IP, a
  hostname or a route.
- No node validates another node's region, because no node knows another exists (ADR-0114 §2).
- The keys are not required. A single-region install declares nothing and behaves exactly as today.

## Consequences

- **A consumer can finally ask the question.** `GetNodeInfo` already returns the user labels, so
  "which region is this node in" becomes one read with one spelling, for every consumer.
- **Existing records keep working.** The keys are optional and validation runs on the *write* path,
  so a record written before this exists is read back unchanged. A record that already carries a
  free `region` label keeps it: `region` is not under the reserved prefix and is not touched. The
  cost of that choice is that `region` and `topology.delonix.io/region` can coexist for a while;
  the alternative — rejecting or rewriting other people's labels — is worse, and migration is a
  consumer's call.
- **One drift closed, with a test that names it.** The node API no longer wipes reconciler
  bookkeeping, and both writers now refuse the same labels for the same reasons.
- **An invalid label is now a refusal where it used to be an accept.** That is a behaviour change on
  a live write path, which is why it is a decision and not a cleanup. A caller sending
  `region=Luanda` today succeeds and tomorrow gets `DX-1001` with the reason. The refusal happens
  before any write, so nothing is half-applied.
- **The prefix is now closed.** A future topology dimension (a rack, a failure domain) is an
  additive change to the validator's known set, and until then a typo under that prefix cannot sit
  in a record pretending to mean something.

## Open questions

1. **Does a third dimension arrive (rack / failure domain)?** Not added speculatively; the closed
   set is what makes adding one safe.
2. ~~**Should `region` without a zone be enough for topology spread?**~~ **Answered by the Accept
   (2026-12-14)** — see below. It was recorded so the first consumer would not invent an answer
   silently, and the first consumer has arrived.

## What the Accept verified (2026-12-14)

The status line claimed the work was already done. That claim is nine days old, so it was
measured again rather than believed — this repository has an `adr_status_gate.py` precisely
because a status line that is not re-read starts lying in both directions.

| Claim | Measured against `develop` `b7eaa4707` |
|---|---|
| One validator, in the foundation crate | `validate_topology`, `node_meta.rs:199`, with `validate_topology_change` at `:356` |
| **Both** writers call it | the declarative one at `bins/delonix/src/cmd/node.rs:210` and the `node/v1` RPC at `crates/interfaces/delonix-node-api/src/service.rs:235` — **the same function**, which was the point |
| The node API stops wiping bookkeeping | `set_node_labels` no longer assigns the whole map; it goes through `write_node_record`, and `replace_user_labels_swaps_user_data_and_keeps_bookkeeping` passes |
| One dictionary number | DX-1001 `node.invalid_topology_label`, `codes.rs:448`, with the refusal naming *which* of the three faults it found |
| The behaviour is tested | `cargo test -p delonix-model --lib node_meta`: **31 passed, 0 failed**, covering a free label, a region alone, a zone with its region, a zone without one, and `Luanda` refused for its capital letter. Plus `bins/delonix/tests/node_topology_gravity.rs` |

So the Accept adds no code and removes no promise.

### Open question 2, answered: `region` alone is enough

**Yes — and the reason is that nothing infers anything from the hierarchy.**

ADR-0141 is the first consumer, Accepted the same day with its D1 at (a). Its D5 says latency is
**measured and never deduced from geography**, and that distance is never a proxy for a round
trip. A region and a zone are therefore *identifiers of an origin*, not a distance metric: they
say which stated vantage point a measurement was taken from, so that two figures are only ever
compared when they came from the same one.

That makes a zone a convenience and not a requirement. A node that declares only its region names
a valid origin, and a measurement taken from it is comparable with any other measurement from the
same region. What a missing zone costs is precision in *naming* the origin, never correctness of
the comparison — because the comparison rests on the measurement, and the label is only its
address.

The rule this fixes for every later consumer: **a consumer may group by these keys and must never
compute with them.** Deriving "closer" from two region strings is exactly the inference D5 of
ADR-0141 forbids, and the first consumer to do it would be reintroducing gap #4 of ADR-0114 under
a different name.

Open question 1 — a third dimension such as rack or failure domain — stays open, and deliberately:
the closed set is what makes adding one safe later, and nothing has asked for it.
