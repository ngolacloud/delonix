# ADR-0134: The apply is parallel within a Kind and ordered between Kinds — with a budget, and self-healing by repetition

- **Status:** Accepted (2026-12-14, by the owner) — nothing built; **O1–O6 all answered** on
  2026-12-14. The owner delegated them to the engineering judgement recorded below, and accepted
  it; each stays his to overturn.
- **Date:** 2026-12-14
- **Corrected:** 2026-12-14, after acceptance — the row below about two applies racing the stores
  cited `apply` at `stack.rs:2581`, `prune` at `:3656` and `destroy` at `:3728`. **There is no
  `stack.rs` in this tree, and those line numbers belong to no file.** The citation was wrong and
  so was what it concluded: the per-stack apply lock is written but acquired by nothing, and
  `PathLock` itself is `pub struct PathLock(#[allow(dead_code)] FileLock)`, acquired only at
  `store.rs:943`, `:954` and `:967` — all after the `#[cfg(test)]` at `:914`. The per-record lock
  is real and wired; the per-stack one is not. A phase (O-F0) now comes first to wire it.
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
| two applies racing the stores | **nothing, today** — see the correction note. A per-stack apply lock is *written* (`revision::apply_lock_path`, `crates/contexts/delonix-stack/src/app/revision.rs:111`) and acquired by nothing: one occurrence in the whole workspace, its own definition. What *is* wired is a **per-record** lock, the private `FileLock` of `crates/adapters/delonix-state/src/store.rs`, acquired by `ContainerStore::update` (`:512`), `remove_unless` (`:656`), `claim_name` (`:429`) and `JsonStore::update` (`:781`). Its comment names the hazard: «two readers read the same state, both modify, both write — one of the changes disappears silently» |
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
| O-F0 | **wire the per-stack apply lock that already exists**: `apply`, `prune` and `destroy` acquire `revision::apply_lock_path`, and the `#[allow(dead_code)]` on `PathLock` goes away | two applies on one stack, started together, are serialised — measured, and the second one's own writes survive |
| O-F1 | this ADR accepted with O1–O6 answered | — |
| O-F2 | the `parallel_within_kind` fact, default false, and the gate pairing it with idempotency | a Kind declared parallel without idempotency fails the gate by name |
| O-F3 | the barrier and the row-completes-then-stops rule, still sequential inside the row | a failing document leaves its row attempted and the next Kind untouched, with the unattempted named |
| O-F4 | parallel execution inside a row, bounded by the host budget, for the Kinds of O4 | the same documents applied twice produce the same state, measured, with the width above 1 |
| O-F5 | output in document order under parallel execution | the plan of a fixed stack is byte-identical across runs at width 1 and width 8 |

O-F0 comes first because the rest of this ADR assumed it was already done. Parallel work
inside a row touches different records, which the per-record lock does cover; two applies
on one stack is the case nothing covers today.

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
