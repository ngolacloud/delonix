# ADR-0134: The apply is parallel within a Kind and ordered between Kinds — with a budget, and self-healing by repetition

- **Status:** Accepted (2026-12-14, by the owner) — **O-F2 built** (2026-12-15: the
  `parallel_within_kind` column, false on every row, and the gate
  `parallel_without_idempotency` in `domain/kinds.rs`); **O-F3 half built** (2026-12-15: the barrier
  NAMES what it did not reach — see the addendum; the row-completes half is measured as not done);
  O-F4–O-F5 not built; **O1–O6 all answered** on
  2026-12-14. The owner delegated them to the engineering judgement recorded below, and accepted
  it; each stays his to overturn.
- **Date:** 2026-12-14
- **Corrected twice, and the second correction was the wrong one:** on 2026-12-14 the row below
  was replaced by a claim that **there is no `stack.rs` in this tree**. There is: it is
  `bins/delonix/src/cmd/stack.rs`, 8109 lines, and `:2581`, `:3656` and `:3728` are exactly the
  `PathLock::acquire(&revision::apply_lock_path(…))` of `apply`, `prune` and `destroy`. The
  original citation was right. The search that contradicted it covered only `crates/`, and this
  binary lives under `bins/`. The `#[allow(dead_code)]` on `PathLock`'s field is about the field
  never being *read* — the lock works by holding the guard — not about the lock being unused.
  The row is restored, with the full path this time, and the O-F0 phase that correction invented
  is withdrawn: there is nothing to wire.
- **Deciders:** Walter Angolar
- **Relates to:** ADR-0088 A5 (the per-stack apply lock, which already exists), ADR-0021 (a pull
  pass is short-lived, never a resident process — self-healing by repetition), ADR-0132 (the
  failover watchdog: the one supervised exception), ADR-0086 (the Kind catalog: the row order
  IS the apply order), ADR-0129 (the FinOps regulator and its budgets), ADR-0019 (stack revision
  history), ADR-0131/0133 (the database Kinds, the first workload with a throughput contract).

## Context

The request behind this ADR is that the engine deliver high load without falling over, without
losing data, and recover from failures by itself. Before proposing anything, each of those three
was measured against the tree, 2026-12-14 — and two of the three turn out to be **already
solved**, which changes what this ADR should contain.

### What already exists (and this ADR does not re-invent)

| concern | what is already there, measured |
|---|---|
| two applies racing the stores | **a per-stack apply lock**: `revision::apply_lock_path`, acquired by `apply` (`bins/delonix/src/cmd/stack.rs:2581`), `prune` (`:3656`) and `destroy` (`:3728`) through `PathLock::acquire`. Its own comment states the purpose: «so two of them cannot race the per-resource stores and lose an update» (ADR-0088 A5) |
| a record torn by two writers | **per-record read-modify-write under an exclusive `flock`** (R3h): «re-reads the record ALREADY under the lock, applies `f`, writes — one critical section between processes» (`delonix-engine`) |
| per-resource shared files | `flock` around the IP pool, the hosts file, the firewall, the node record, the event log and backups |
| recovery after a failure | the timer re-applies: a short-lived pass that converges again, with nothing resident between fires (ADR-0021) |
| a crashed workload | the engine writes real restart policies into its units — measured across `bins/delonix/src/cmd/`: `always` ×8, `on-failure` ×4, `unless-stopped` ×1, `no` ×3 |

So «without losing data under concurrency» is not an open problem: it is two locks and an
invariant, and they are already enforced.

### What does not exist

**Parallelism. Any.** Measured: the apply builds desired and actual state with
`for kind in stack_kinds() { for doc in of_kind(docs, kind) { … } }` (`stack.rs:438` and `:534`)
— a sequential walk, Kind by Kind, document by document. A search for `rayon`, `par_iter`,
`JoinSet` or `tokio::spawn` across `crates/contexts/delonix-stack/` and `bins/delonix/src/cmd/stack.rs`
returns **nothing**; the only `thread::spawn` calls in the binary are in `output.rs`, `capture.rs`
and `scaffold.rs` — progress rendering and capture, never the apply.

Two consequences follow, and neither is a bug:

- a stack of 200 documents converges in the sum of 200 round-trips, even where 180 of them could
  not possibly affect each other;
- the per-stack lock means two *different* stacks already run at the same time — so the host
  today has concurrency without any budget. Ten stacks on one timer fire is ten unthrottled
  applies, and nothing in the engine knows that.

**Idempotency is per Kind and uneven**, which is written down rather than hidden: `Network` and
`Container` check existence by name before creating, `Volume` and `Vm` are idempotent in their
crate's own API, `Image` with `spec.pull` is idempotent — and `Image` with `spec.build`
«rebuilds and replaces the tag on each `apply`» (`AGENTS.md`). A parallel apply makes that
unevenness matter more, because work that repeats is work multiplied.

## Decision

### D-core: parallel within a Kind, ordered between Kinds

The Kind table's row order **is** the apply order, and that order is a dependency order: a
`Secret` exists before the workload whose `envFrom` reads it. So the ordering between rows is
not a performance choice to be relaxed — it is the correctness property every gate reads.

Within one row it is the opposite. Two `Volume` documents, two `Network` documents, two
`Database` documents are independent by construction. **The apply therefore runs the documents of
one Kind concurrently and the Kinds strictly in order**, a barrier between rows.

This is the only parallelism that is safe without a dependency graph, and it is where the work
actually is: a real stack is wide, not deep — many documents of few Kinds.

A row whose documents are *not* independent must say so. `Kind` gains one fact,
`parallel_within_kind: bool`, in the same table every other fact lives in, defaulting to **false**
— so a Kind is sequential until someone proves it is not, and a Kind added later does not become
parallel by accident. That is the same safe-by-default reasoning as `UpdateClass::Replace` for an
unlisted field.

### D-core: a budget, not a thread pool

Unbounded concurrency is how an engine falls over under load, and the measurement above shows
the host is already exposed to it between stacks.

- **One budget per host, not per apply.** The parallel width is bounded by a worker budget the
  host owns, so ten simultaneous stacks share it instead of multiplying by it.
- **The budget is a FinOps concern, not a constant.** ADR-0129 already gives this engine a
  regulator with budgets; the apply's width belongs there rather than in a `const`, because the
  right width on a 4-core node under a database's I/O is not the right width on a 64-core host.
- **Refuse, do not queue silently.** When the budget is exhausted, the apply waits at the barrier
  and says it is waiting — the same honesty as the GitOps pass that skips and says so, rather
  than a queue nobody can see.

### D-core: failing one document does not abandon the row

Today a sequential apply stops at the first failure, and everything after it is simply not
attempted. Under parallelism the question becomes explicit, so the ADR answers it: **the row
completes, then the apply stops at the barrier.** Every document of that Kind gets its attempt,
the failures are reported together, and no later Kind is started — because a later row may depend
on the one that failed.

The alternative, cancelling the row on first error, buys seconds and costs determinism: which
documents got applied would depend on scheduling, and two identical applies would leave different
states. This engine's whole contract is that the same documents produce the same result.

### D-core: self-healing is repetition, not supervision

«Recovers from failures by itself» has exactly one mechanism in this engine, and this ADR does
not add a second: **a short-lived pass that runs again** (ADR-0021). A failed resource is not
retried in-process with a backoff loop; it is left failed, reported, and converged by the next
pass. ADR-0132's watchdog is the single supervised exception, and it is narrow by construction —
one server, one action.

The reason is not conservatism. An in-process retry loop is a resident process with extra steps:
it holds the apply lock while it waits, so a stuck retry blocks every other change to that stack,
including the change that would fix it. Converging by repetition keeps each pass short and
leaves the lock free between them.

What this ADR does add is that a pass must say **what it did not reach**: a resource left
unattempted because the row before it failed is reported as unattempted, not as healthy. Silence
about unattempted work is how «it converged» becomes untrue.

### D-core: parallelism needs idempotency, and idempotency needs a gate

Work that repeats is multiplied by parallelism, so the `Image`/`spec.build` case stops being a
footnote. The rule: **a Kind may only be `parallel_within_kind: true` if its apply is idempotent**,
and a gate asserts the pair — the same shape as the existing table gates, failing with the Kind's
name rather than leaving the contradiction in prose.

`Image` with `spec.build` therefore stays sequential until it has a build cache (ADR-0122 is the
groundwork), which is the honest ordering: make the work repeatable, then make it parallel.

## Decisions answered

Answered 2026-12-14 on the owner's instruction, and written into the decision above. **O3** and
**O5** had no recommendation; their reasoning is spelled out.

- **O1 — the width comes from the regulator (ADR-0129), with a conservative floor.** A constant
  cannot be right on both a 4-core node carrying a database's I/O and a 64-core host, and this
  engine already runs beside workloads that own their cores. The floor exists so that a regulator
  that is unconfigured, or wrong, still leaves the apply working — degraded to sequential, never
  stopped.
- **O2 — one budget per host.** Per stack is simpler and reintroduces precisely the unbounded case
  this ADR measured: the apply lock is per stack, so ten stacks already run together, and a
  per-stack budget would multiply by ten instead of dividing among them.
- **O3 — `parallel_within_kind` is a per-Kind fact, not an engine-wide switch.** The Kind table is
  this repo's single source of truth and every other fact about a Kind lives in it, derived into
  the lists rather than repeated. A switch plus an exclusion list is a second place to be wrong,
  and the gate that pairs parallelism with idempotency needs a per-Kind answer regardless — so the
  switch would not even remove the column, only hide it. The cost is one more row to answer, which
  is the cost this repo already pays for every invariant it keeps.
- **O4 — `Volume`, `Network`, `Secret` and `Config` start parallel**, and nothing else in the
  first slice: wide, independent, and provably idempotent. Every other Kind stays `false` until it
  earns otherwise.
- **O5 — `plan` does not become parallel in the first slice.** It is the tempting one, because it
  only reads and the win is free of apply semantics. It is also where a flaky gate would come
  from: the plan output is compared byte-for-byte by gates in this repo, and a parallel read
  against a live host is the first thing to make that comparison intermittent. The order is
  therefore: make the apply parallel and deterministic (O-F4, O-F5), prove the output is identical
  at any width, and only then consider the read side — with the measurement from O-F4 to say
  whether it is even worth it.
- **O6 — output in document order**, buffered per document rather than streamed as work finishes.
  This repo has decided that elegant output is a product feature, and a plan a person reads twice
  must read the same twice.

## Phases

| phase | content | gate |
|---|---|---|
| O-F1 | this ADR accepted with O1–O6 answered | — |
| O-F2 | the `parallel_within_kind` fact, default false, and the gate pairing it with idempotency | a Kind declared parallel without idempotency fails the gate by name |
| O-F3 | the barrier and the row-completes-then-stops rule, still sequential inside the row | a failing document leaves its row attempted and the next Kind untouched, with the unattempted named |
| O-F4 | parallel execution inside a row, bounded by the host budget, for the Kinds of O4 | the same documents applied twice produce the same state, measured, with the width above 1 |
| O-F5 | output in document order under parallel execution | the plan of a fixed stack is byte-identical across runs at width 1 and width 8 |

O-F3 before O-F4 is the point of the sequence: the failure semantics must be decided and tested
while the apply is still sequential, because a semantic bug found at width 8 is a semantic bug
that cannot be reproduced.

## Consequences

- The engine gains throughput where throughput actually is — wide stacks — without touching the
  ordering property its gates depend on.
- `parallel_within_kind` is a new column in a table that every Kind must answer, which is the
  cost this repo has already chosen to pay for every other invariant.
- The host gains a budget it does not have today, and the between-stack concurrency that already
  exists becomes bounded for the first time. That is a behaviour change for anyone running many
  stacks on one timer, and it is the point.
- Byte-identical output at any width (O-F5) is a stronger promise than it looks, and it is the
  one most likely to be quietly broken by a later change. It is written as a gate for that reason.
- This ADR deliberately adds **no** retry, no backoff and no supervisor. Self-healing stays
  repetition, and the only exception in the engine remains ADR-0132's watchdog.


## Addendum, 2026-12-15 — the barrier names what it did not reach (O-F3, first half)

O-F3 is two promises in one row, and only one of them could be kept without touching the apply of
every Kind. Both are stated here with what was measured, so the next person does not have to
re-measure to find out which is which.

### Built: a stopped apply says what it did not reach

`run_layers_inner` applied the layers with `?` on each: the first failure returned, and every Kind
after it was simply not attempted and **not mentioned**. That is the silence this ADR named as the
way «it converged» becomes untrue. It now reports, by name, every Kind after the failed one that had
documents — with those documents, in document order — as unattempted:

```
warn: not reached, because the layer above stopped the apply — unattempted, not healthy: Container (1): web
```

Three decisions inside that line, each with the test that holds it:

- **An empty Kind is not named.** A stack declaring two Kinds would otherwise report thirty rows of
  zeros, and the two that matter would be buried. This is the same silence `output::Layers::run`
  already keeps: it prints no line at all for a layer with nothing in it. The test asserts the
  absence, not just the presence — a «list everything after the failure» implementation fails it.
- **An `Ingress` is named under the `HTTPRoute` layer.** It folds there at load, it is counted there
  by `Layers::run`, and the apply never runs a layer called `Ingress` — reporting it under its own
  Kind would name a layer that does not exist in `apply_order_for`'s output. The test pins both:
  the order contains `HTTPRoute` and does not contain `Ingress`.
- **The journal gets one event per Kind, not per document** (`stack`/`apply-unattempted`), because
  the count is what a later reader needs and `stack revision` already holds the documents.

The failure itself passes through unchanged: nothing about which resources get applied moved in this
slice, which is why it could be built at all without a live battery.

### Not built, and why: the row does not yet complete

«The row completes, then the apply stops at the barrier» needs every document of a Kind to get its
attempt even when a sibling fails. Measured: `apply_layer` is a 32-arm dispatch, and each arm calls
one `X::apply(docs)` that filters the documents by Kind and loops with `?` — so the row stops at the
first failure inside 32 different functions, not in one place.

The tempting shortcut is to keep those functions untouched and call each one with a single-document
slice, which would make the row complete generically. **It is wrong**, and that is a measurement and
not a taste: several of those applies do cross-document work (`httproute::apply` aggregates the
hosts of every route into one proxy configuration), so applying them one document at a time would
change what the engine produces. Making the row complete is therefore per-Kind work with a per-Kind
answer to «what does this apply do across its documents», and it belongs in daylight, next to the
idempotency column O-F2 already added.

Until then the apply stops at the first failing document of a row — the behaviour it has always had
— and says what it did not reach, which is the part of the promise that was costing honesty.

## Addendum, 2026-12-16 — the 28 applies measured, and the shortcut was wrong for a narrower reason

The first half of O-F3 left the second half with one prescription: making the row complete «is
per-Kind work with a per-Kind answer to *what does this apply do across its documents*», and it
«belongs in daylight». This is that measurement, read function by function on `develop c3c15a52d`,
so the next person does not spend an evening on `apply_layer`'s 28 arms to find out.

### The count

**One** apply genuinely acts across its documents. `httproute::apply` parses every route
(`parse_and_validate(docs)`), resolves them together, collects their names, and merges the whole
set into **one** proxy configuration (`merge_with_existing(…, &names, cfg)`), for the holder and
for the host. Applied one document at a time it would produce a different configuration, which is
exactly the claim the first-half addendum made — measured and confirmed.

**Three** read the sibling documents to decide a per-document action, and act per document:

| Kind | what it reads the others for |
|---|---|
| `Container` | `firewall::policy_targets(docs)` — which containers a policy document governs, so they are created closed (ADR-0069 D6) |
| `Pod` | the same, plus `dependency_order(&pods)` and `wait_pod_condition(docs, …)` for `dependsOn` (ADR-0127) |
| `SystemContainer` | `firewall::guest_policy_targets(docs, "systemcontainer")`, the same hold |

**Twenty-four** are purely per-document: the body is `for doc in of_kind(docs, K) { apply_one(doc)? }`
or that loop written out. Several hoist a read outside the loop — `vm::apply` takes
`delonix_vm::list(&base)` once, `service::apply` the container store, `compute_placement::apply` the
`include_str!`'d catalogue — but every one of those is **live state or a build-time constant, not a
sibling document**, so a per-document call would merely repeat the read and get the same answer.

### The correction, which is the useful part

The first-half addendum called the shortcut — «keep those functions untouched and call each one
with a single-document slice» — wrong, and it is. But the reason is narrower than «several of those
applies do cross-document work», and the narrower reason is what makes the row completable:

**A single-document slice changes two things at once.** It changes which documents are *acted on*,
which is what the barrier wants, and it also changes which documents *inform* the action, which is
what breaks `Container`, `Pod` and `SystemContainer` — their `policy_targets(docs)` would see one
document and stop holding the workloads a policy governs. That is not cross-document *work*; it is
a cross-document *read*, and the two need separating.

**The engine already separates them**, in a function that exists for another reason entirely.
`pod::apply_only(docs, only)` takes the WHOLE manifest and a list of which pods to act on, and its
own doc comment states the property: «the WHOLE manifest still decides which pods a policy governs,
so an instance replaced on its own is created closed exactly when the full apply would have created
it closed.» It was built for ADR-0123 D2's rolling replace. It is also, unchanged, the shape that
makes a row complete.

So O-F3's second half is **not** 28 per-Kind answers. It is:

1. the `apply_only(docs, only)` shape for the three that read their siblings and the twenty-four
   that do not — twenty-seven Kinds, one mechanical change each, with `pod` already done;
2. **one** real per-Kind answer, for `httproute`, where completing the row means deciding what a
   partially-valid route set should produce — and that is a decision about the proxy's contract,
   not a refactor.

That is a materially smaller piece of work than the first-half addendum estimated, and the estimate
was honest: it was made before the 28 were read, which is why reading them was worth doing.

### What this does not do

No code changed in this slice. The apply still stops at the first failing document of a row, and
still says what it did not reach. The `parallel_within_kind` column stays `false` on every row.
Naming the shape is what O-F4 needs before it can be built; building it is the next slice, and the
`httproute` decision in (2) is the owner's, not an implementer's.
