# ADR-0143: What a mature GitOps engine owes an operator, and the order to build it in

- **Status:** **Proposed** — written 2026-12-16 at the owner's request, asked in
  Portuguese, for help charting the best path to a mature GitOps solution. D1, D2 and D5 are recommendations with the work
  sized; **D3, D4 and D6 are the owner's to decide** and are written as questions, not as
  decisions already taken. **D7 was asked and decided the same day** — «follow the market pattern» —
  and is the only decision here that is the owner's own; the status stays *Proposed* because the
  other three questions are still open.
- **Number:** 0143, measured 2026-12-16 against every local and remote ref (minus `refs/pull/*`)
  and every worktree: the highest in use is 0142, and 0143, 0144 and 0145 appear nowhere.
- **Supersedes:** nothing. **Depends on:** ADR-0021 (the pull reconciler), ADR-0019 (revision
  history), ADR-0086 (the Kind catalog), ADR-0137 (`kind: Pipeline`).

## Context

The engine is not starting from zero here, and the advice is different because of it. Measured on
`develop` `81afd1218`:

| What exists | Where | What it gives an operator |
|---|---|---|
| `kind: GitOpsSource` | ADR-0021 | A repository, a ref and a path resolved to a commit, with the commit's **SSH signature verified** against a `trustedKeysRef`. |
| `safety` | ADR-0021 | `allow`, `prune`, `maximumDeletes`, `protectedResources` — a ceiling on what a merge can cause. |
| Passes on a timer | ADR-0021 | A `systemd` timer fires a pass that applies once and **exits**. Nothing resident. |
| `gitops status` | `cmd/gitops.rs` | Per source: the commit it looked at, the commit it applied, and why. |
| `stack plan` / `describe` | `cmd/stack.rs` | The declared set against the recorded set, with a `PRESENT` and a `STATUS` column. |
| `stack wait` | `cmd/stack.rs` | Blocks until every declared resource is present and, **where it has one, healthy**. |
| `stack history` / `rollback --to N` | ADR-0019 | Replay a recorded revision, with `--dry-run` and `--replace`. |
| `kind: Pipeline` | ADR-0137 | CI inside the engine that **never applies**: it proposes to a `GitOpsSource`. |

Two of those are ahead of what the common tools give, and the ADR starts by saying so because the
rest of it must not trade them away:

- **One writer per stack.** `DX-1601` refuses a hand-run apply over a stack the passes own. Whoever
  merges is the one who authorises.
- **No resident process.** A pass runs and exits. ADR-0021 refuses a reconciler that holds a socket
  or a loop open, and ADR-0137 D3 refuses a receiver for the same reason.

**This ADR does not propose changing either.** Argo CD reconciles continuously from a resident
controller; that is a different choice, not a more mature one, and chasing the resemblance would
cost the property that makes this engine's story coherent.

## The claim

What is missing is not reconciliation. It is **the answer to the three questions an operator asks
at three in the morning**: what is applied, has it drifted, and why did it fail. The engine answers
the first well, answers the second only against its own record, and answers the third only where
someone has already gone and looked.

## D1 — Drift must be measured against the node, not only against the record (recommended)

`plan`, `drift` and `describe` all build from the same source, and the comment in `cmd/stack.rs`
says what that source is, in the repo's own words: «`actual_of` **only reads the stores**». The
`PRESENT` and `STATUS` columns of `describe` come from the container store's list, not from a probe
of the running system.

The consequence is one sentence long: **a change made by hand is invisible.** An `nft` rule added on
the box, a container edited outside the engine, a file changed under a mount — the record still says
what the engine wrote, so `plan` reports no change and `gitops status` reports a clean pass. The
engine is not wrong about what it did. It is silent about what is.

This is the single largest gap, because it is the one an operator hits while something is already
on fire. It is also what the industry means by the distinction the tools make between **`Synced`**
(the record matches the desired state) and **`Healthy`/`Degraded`** (the thing is actually working).
The engine has a real `Synced`, and `stack wait` shows there is already a health notion to build on
— it blocks on «present and, where it has one, healthy». What is missing is that the same notion is
not reachable as a **report**, only as a wait.

**Recommendation.** A per-Kind `observed()` beside the existing `actual()`, that probes the live
system, and a `stack status` that prints the three states side by side: desired, recorded, observed.
Not a new reconciler and not a new daemon — a read, run when someone asks, like every other verb
here.

**What makes this hard, and must be decided before it is built:** a probe can be slow, can need
privileges the reporting user does not have, and can fail for reasons that are not drift. A probe
that times out must report «unknown», never «drifted» — reporting drift that is not there would
teach operators to ignore the column, which is worse than not having it.

## D2 — `rollback` must say what it cannot undo (recommended)

`stack rollback --to N` replays a recorded revision. That is the right shape, and ADR-0019 already
carries `--dry-run` and `--replace`.

What it does not carry is the honest part: **a rollback is not symmetric.** Replaying the revision
before a `PersistentVolume` was deleted does not bring the data back. Replaying the revision before
a secret was rotated does not un-rotate what already read it. `git revert` has the same limit and
the GitOps tools inherit it, usually without saying so.

**Recommendation.** The Kind table gains a column for what a rollback can and cannot restore, and
`rollback --dry-run` prints the irreversible part **first**, by name, before the plan. Where the
engine cannot restore, it refuses rather than performing a partial rollback that looks complete.

The Kind table is the right place for the same reason it is the right place for everything else:
`domain/kinds.rs` does not compile when a Kind is added without answering every column, so this
cannot be half-filled.

## D3 — How much live state may a status read cost? **(the owner's call)**

D1 needs a budget and it is not mine to set. The options are genuinely different products:

- **(a) Cheap and always on.** The probe is bounded — a stat, a store read, a namespace check — and
  `stack status` is fast enough to run in a loop. Catches structural drift, misses semantic drift.
- **(b) Thorough and opt-in.** `stack status --probe` shells out to `nft`, the runtime and the
  provider. Catches the hand-edited rule. Costs seconds and needs privileges.
- **(c) Both, with the cheap one default.**

**My recommendation is (c)**, because the cheap probe is the one that runs in a pipeline and the
thorough one is the one that runs when something is wrong — but the cost of (b) lands on whoever
operates this, and that is the owner's judgement, not mine.

## D4 — Does promotion become a Kind? **(the owner's call)**

`kind: Environment` exists and holds where an application is deployed — a cluster, a kubeconfig, a
namespace. What does not exist is the **path** between environments as something the engine knows:
dev → staging → production, with the proof that what runs in production is the same digest that
passed in staging.

Today that path lives in whoever wrote the pipeline. The mature version makes it an object, so that
«was this promoted or did someone apply it directly?» has an answer that is not archaeology.

**The question is whether that is a new Kind or a block on `kind: Pipeline`.** A new Kind is the
seventh thing `domain/kinds.rs` exists to keep honest, and the catalog was just reassessed in
ADR-0086 and ADR-0069; adding to it is not free. A block on the Pipeline keeps the catalog still
and makes promotion something only a Pipeline can express.

I lean to **the block**, for the catalog's sake, but this is a shape decision about what the product
is, and it belongs to the owner.

## D5 — F5 of ADR-0137 before any of this (recommended)

`ObserveSpec` is parsed and stored and **still carries `#[allow(dead_code)]` on `develop`**, which
is the repo's own marker for «no phase reads this yet». So F5 is unbuilt.

ADR-0137 D1 already states the consequence and it is worth repeating here rather than paraphrasing,
because it decides the order: «If the pipeline never applies, then without `observe:` it has no way
to know whether what it proposed came to exist. The phase that was *the one that pays for the Kind*
becomes the one without which the Kind does not work.»

**A pipeline that proposes and cannot tell whether it landed is not a GitOps pipeline.** F5 comes
before D1 of this ADR, before promotion, and before anything in the self-healing family.

## D6 — Self-healing: the escalation before the agent **(the owner's call, and narrower than it looks)**

The owner raised a «Self-Healing CI/CD Pipeline» diagram on 2026-12-16: CI fails → an AI agent reads
logs, codebase, dependencies and past fixes → it fixes the code and opens or updates a PR → CI
re-runs → limited retries, then escalate to a developer.

Measured against `kind: Pipeline`: the centre column exists. `source` is the commit, `steps[]` with
`run` and `scan` are Build/Test/Scan, `propose: { to, as }` **is** the diagram's «Review & Merge —
Policy-Based Approval», and `observe` closes over «Deploy to Production». A grep of `pipeline.rs`
for `retry|retries|escalat|agent|heal|triage|notify|alert` returns **zero**, so the right-hand
column is entirely absent.

Those four missing pieces are not equal:

1. **Limited retries.** Cheap, and it contradicts nothing: a count is not new authority.
2. **Escalation to a human.** This is F6 — `forge: { kind, statusRef, checkName }` — already
   designed and **gated on the egress spike of ADR-0137 objection 4**, because it is the first
   credential in this engine that can write to a forge.
3. **The triage agent.**
4. **«Past Fixes»** as context. The engine has logs and the codebase; it has no memory of past
   fixes.

**The order in the diagram is not the order of value.** A gate that says clearly «it failed here,
this is the log» is worth more than an agent that tries and does not say. Escalation first.

**And the hard part, stated plainly:** item 3 collides with ADR-0137 **D1** — «Whoever merges remains
the one who authorises». An agent that writes code and opens or updates a PR is a second writer
holding a credential that can write to the forge, which is the surface D1 says does not get created.

It fits inside the guardrail in exactly one shape: **the agent proposes to a `GitOpsSource` like
everything else and never merges.** Worth noticing that the diagram agrees — its agent's patch goes
back through `Re-run CI` and then to `Review & Merge`, so it does not merge either. Where the two
differ is the `Open / Update PR` arrow, which needs the forge credential F6 is still waiting on.

**The question for the owner is therefore not «self-healing yes or no». It is: does the forge
credential of F6 get authorised, and under what scope?** Everything else in this family is
downstream of that one answer.

## D7 — A release is named by its digest, and the record attests it (decided 2026-12-16, by the owner)

**Decided: follow the market pattern.** A manifest carries a **pinned OCI reference**
(`registry/app@sha256:…`) and nothing else. The release record ADR-0137 D4 writes is an
**attestation**, not an indirection: it says that this digest was built by a pipeline, scanned,
admitted, and from which commit — it does not stand in for the digest.

### What the mature tools actually do, measured

The question was which syntax a manifest should use to name a release. The answer found by reading
the tools is that **none of them has one**:

* **Flux** writes `image: repo:tag` with a marker comment (`# {"$imagepolicy": "ns:name"}`) and its
  automation controller **commits the resolved value back to git**. The digest reaches
  `.status.latestRef.digest` only when `.spec.digestReflectionPolicy` is set — its default is
  `Never`. The automation's git credential needs **write** access.
* **Kargo** is the closest thing to what this engine already built. A `Freight` is "a set of
  references to one or more versioned artifacts", and its name is **derived from its contents**: the
  Warehouse "will compute a canonical representation of the artifacts referenced by that resource
  and use that, in turn, to compute a SHA-1 hash. This becomes the value of the `metadata.name`
  field" — "a unique 'fingerprint' of the collection of artifacts". A promotion then **writes those
  references into git** and Argo CD syncs.
* **Argo CD** reads the plain pinned digest that is already in the repository.

In every case the indirection lives in the **promotion layer**, and the manifest holds a reference
that fully determines the artefact.

### Why this changes what ADR-0137 D4 said

D4 reads: "the manifest in the repository names a release and the node's release record resolves it
to a digest", and names its own cost — "**the git tree no longer fully determines what is
applied**". That cost is exactly the one the market **refuses to pay**: Flux and Kargo accept the
commit loop, with all its noise, specifically so the tree keeps determining the artefact.

So `as: release` stops meaning *resolution*. It means the run records the release and the
**promotion writes the pinned digest**. Three consequences, all of them simplifications:

1. **No new manifest syntax**, and therefore no migration. The engine already understands a pinned
   digest and D8 already requires one in `mode: attached`.
2. **D4 guard 2 — "the pass refuses an unpinned release reference. There is no `latest`" — becomes
   structural.** There is no release reference to be unpinned. A check that cannot have a subject is
   better than a check that passes.
3. **The record keeps its whole value.** What was worth having was never the indirection; it was the
   provenance. A bare digest cannot answer "from which commit"; `delonix pipeline releases` can.

### The attestation, which is what replaces the resolution

At apply, a digest that has **no** release record is accepted and **recorded as unattested**; under
policy, refused. That is the useful half of guard 2 and it is additive: it adds an answer to "was
this built here, and by what", without adding a way to write a manifest.

### Kept out, with the reason

This decision does **not** adopt Kargo's manual approval. The docs are explicit that it "makes it
immediately available to that `Stage` _regardless_ of whether any required soak time has elapsed",
and that "verification (and the entire Pipeline for that matter) can be bypassed by manually
approving". An approval that can bypass a scan and an admission is a new authorisation path, and
this engine does not grow one without the owner deciding its scope.

Two things the official Kargo documentation does **not** state, and which are therefore not claimed
here: the **pinned form** of a Freight's artefacts (whether images are pinned by digest at all), and
any **rollback procedure** — "re-promote an older Freight" appears in third-party write-ups, not in
the pages read.

### What protects production, in the order it actually works

Rollback is the last line, not the first, and D2 of this ADR already says why: **a rollback reverts
a digest, it does not revert data.** No tool measured here solves that. The mitigation is to abort
before full exposure, which means:

1. **A verification gate before production.** Kargo blocks Freight "which have not passed
   verification in a `Stage` … from continuing further downstream". ADR-0137 **F5 is this**, and it
   is built.
2. **A soak time.** Kargo's `requiredSoakTime` is "the minimum duration (following a successful
   promotion), for which the requested `Freight` must have continuously occupied ('soaked in') in an
   upstream `Stage`", and it blocks automated *and* manual promotion. **Not built here** — the
   cheapest remaining guard.
3. **Progressive delivery with automatic abort**, as Argo Rollouts and Flagger do on failing metric
   analysis. **Not built, and an ADR of its own.**
4. **Re-applying the previous digest**, which `stack rollback --to N` already does.

## The order

F5 (ADR-0137, **built**) → D7 → D1 → D2 → D4 → D6, with D3 answered before D1 is built and the F6
credential answered before anything in D6.

That order is not the order of difficulty. It is the order in which each piece stops an operator
from being lied to: first the pipeline learns whether it landed, then the engine stops being silent
about the live system, then rollback stops over-promising, then promotion becomes checkable, and
only then does the engine try to fix things by itself.

## Guardrails this must not break

1. **No resident process.** Every verb proposed here is a read or a one-shot run.
2. **One writer per stack.** Nothing here adds a second writer; D6 is the one that would, and it is
   written as a question for that reason.
3. **No silent divergence.** A probe that cannot answer reports «unknown», never a guess — the same
   rule that made `stack validate` refuse rather than round off (ADR-0069, addendum 2026-12-16).
4. **The tree determines the artefact.** D7 restores this one, which `as: release` had been about to
   spend: a manifest's reference is pinned, and nothing on the node decides which image it meant.

## What was NOT measured

Whether a live probe is affordable on the owner's hardware, and how long each Kind's probe takes.
D3 cannot be answered honestly without that, and this ADR does not pretend otherwise.

## Addendum — D2 built (2026-12-17)

`stack rollback` now says what it cannot put back, by name, before the plan, and refuses rather
than returning 0 on a rollback that looks complete and is not.

### The column D2 asked for already exists

D2 asks that "the Kind table gains a column for what a rollback can and cannot restore". Measured
against `domain/kinds.rs`: that column is `replace_loss` (ADR-0120 D4). `ReplaceLoss::Rebuilt` is
defined there as "a recreate rebuilds the resource from its document", which is **precisely** the
rollback question — a replay is a recreate from a recorded document — and the other two variants
each name something a document cannot carry. Adding a second column would have been a seventh list
with nothing forcing it to agree with the first, which is the arrangement that module exists to
have removed; its own header says so, about `Desired.ownable`.

So this slice adds no column. It adds the **reader**, which did not exist: the only reference to
`replace_loss` outside the table was `blocked_changes`, and `rollback` never asked.

`WhenPlanned` counts for a rollback even though it does not count for a `Replace`, and the
difference is not an oversight. There it gates a `Replace`, and the plan's own `reason` says whether
*this* change discards anything. Here the action is a `Create`: nothing existed to discard, and the
document still cannot bring the contents back. A `Snapshot` recreated from a manifest is a snapshot
of **today** under the old name, which is worse than empty — it looks like the backup it is not.

### What the old sentence was

```
{n} resource(s) will be RECREATED, and a recreated resource is EMPTY —
the record holds the manifest, never the data that was in it.
```

Counted from the plan, printed after it, and **wrong about thirty-one of the thirty-six Kinds**: a
recreated `Container` is rebuilt from its document, which is what `ReplaceLoss::Rebuilt` *means*.
It named none of the five it was right about. A disclaimer that applies to everything tells an
operator nothing about anything, and this one arrived after a thirty-line plan of things that will
work.

It is replaced by one line per resource, printed **before the header and before the plan**:

```
warning Volume/dados comes back WITHOUT the data in a volume — the record
        holds the manifest, never the contents
```

### The refusal, and why `--accept-partial` has no `all`

A rollback that exits 0 is read as "we are back". For a resource that came back empty that reading
is false, so the rollback is refused until each one is named:

```
  ✗ Volume/dados: pass `--accept-partial Volume/dados` to roll back without the data in a volume
error[DX-1000] stack rollback refused: 1 resource(s) cannot be restored, only recreated
              (nothing was changed)
```

`--accept-partial all` is **refused**, and that follows ADR-0120 D2 rather than departing from it:
`all` authorises what a document rebuilds and nothing more, because where bytes nobody can rebuild
go with it "the mistake and the legitimate act are indistinguishable, since NEITHER names the
resource". Every entry in this list is in that second class *by construction* — that is what put it
in the list — so there is no `all` to accept, and `--accept-partial all` is treated as a resource
the plan does not contain.

A `Replace` is deliberately left out: `--replace` already names it, with a sentence about the same
bytes. Asking for two flags about one act is how an operator learns to pass both without reading
either.

### A dry run is never refused

Refusing one would make the operator authorise destroying data in order to **see** what the rollback
would do, which is the opposite of what `--dry-run` is for — and D2 asks for the irreversible part
"before the plan", not instead of it. The dry run prints the loss first, then the plan it was asked
for, then the same `--accept-partial` sentence; the real run stops before the plan. The sentence is
written once (`accept_hint`) so the two cannot drift into two descriptions of one decision.

### Measured

`clippy` 0/0. `cmd::stack` 99 passed (95 before, 4 added), `po_coverage_ratchet` ok after one
rewritten pair and two new ones.

Live, on this host, against an isolated `DELONIX_ROOT`: a stack whose revision 3 declares
`Volume/dados` and `Network/lan`, with a file written into the volume and the volume then deleted.

| run | result |
|---|---|
| `rollback --to 3 --dry-run` | loss line, then the plan (`+ Volume/dados`), then the hint — rc=0 |
| `rollback --to 3` | loss line, `✗`, `DX-1000` — rc=1, nothing changed |
| `rollback --to 3 --accept-partial all` | the same refusal — rc=1 |
| `rollback --to 3 --accept-partial Volume/dados` | applied, rc=0, and `_data/` is **empty** |
| a stack of one `Network`, same deletion | no extra line at all, not gated |

With `DELONIX_L18N=pt_AO` all three sentences come from the catalogue, and so does `replace_loss`'s
own text inside them — the reason the loss is a parameter and not part of the message.

### What this does NOT cover, measured

`--prune`. A rollback with `--prune` DELETES what revision N does not declare, and a `Volume`
created after N is live data this gate never sees — `unrestorable` walks `Create`, because the
question D2 poses is about restoring. The existing warning counts those resources and says to pass
`--prune`; it does not say that one of them is a disk. That is the same defect one step to the left,
and it is not fixed here.
