# ADR-0120 — What authorises destroying a backup: `--replace all` stops covering a `kind: Snapshot` re-point

**Status:** Accepted (2026-12-06, by the owner) — **D2 and D3 are BUILT**; **D1 is the decision to
change nothing**, and nothing was changed. `--replace all` no longer authorises a Snapshot
re-point, and the plan now names the artifact it deletes and says a snapshot is not re-creatable.
Exercised by 8 leaves of `bins/delonix/tests/snapshot_repoint.rs` against the real binary, among
them a control proving `--replace all` still authorises a cold `Volume` change — the exception is
for a Snapshot re-point and nothing else. Open question 1 is **answered by measurement, not by the
recommendation it carried**: see «What the implementation measured».
**Relates to:** ADR-0012 (data loss and downtime are authorised explicitly), ADR-0117 (a refusal
with deliberately **no** override flag — the closest precedent, and the one this ADR declines to
copy in D1), the reconciler's action model (`Replace` is refused unless asked for by name), and
PR #1199, which made a Snapshot re-point a `Replace` instead of a silent `Update`.

## Context

Until `ea628f95` (PR #1199), changing a `kind: Snapshot`'s target was planned as `1 to update`,
exited 0, and **deleted the only backup of the old target**. Measured on a clean tree at the time:
123 B of artifact before, nothing after. The fix made the three target fields cold, so the change
is now a `Replace` and `stack apply` refuses it unless the operator passes
`--replace Snapshot/<name>`.

That closed the silent path. It left a question the owner asked to settle: **is `--replace` the
right authorisation for destroying a backup, or should a re-point be refused outright, the way
ADR-0117 refuses a region change with no override at all?**

## Measurements (read in the tree, `origin/develop` `477d05db`)

1. **The destruction is by design, and documented as such.** `cmd::snapshot::apply_one`
   (`bins/delonix/src/cmd/snapshot.rs`) compares the stored record with the spec and, when
   `targetKind`, `targetName` or `snapshotName` differ, calls `backend_remove(prev)` *before*
   taking the new one — «otherwise the previous snapshot would be orphaned under a name nothing
   tracks». That reasoning is sound: the alternative is an artifact no record points to.
2. **The declarative path is the only path.** `snapshot::apply` is called from exactly one place
   (`cmd::stack`), and `converge_doc` only from the plan's own apply loop, over changes the plan
   authorised. With `hot_fields(Snapshot)` now empty
   (`crates/contexts/delonix-stack/src/app/reconcile.rs`), no field change can be an `Update`, so
   there is no second door. `bins/delonix/tests/snapshot_repoint.rs` locks this with 4 tests
   against the real binary.
3. **A snapshot's name is a handle, not an internal detail.** `vm snapshot restore` and
   `volume snapshot restore` (`scripts/cli_baseline.tsv`) restore BY NAME. So an operator — or a
   script — can be holding the name of the artifact a re-point destroys.
4. **The engine already accepts `--replace` as sufficient authorisation for destroying data.** A
   `kind: Volume` says it outright: «recreating a volume means the data goes, which is why
   everything else is a `Replace` that `apply` refuses by default»
   (`bins/delonix/src/cmd/volume.rs`). Refusing a Snapshot re-point outright would make it the one
   Kind where naming it in `--replace` is not enough.
5. **`--replace all` skips the refusal entirely.** `cmd::stack` computes
   `allow_all = replace.iter().any(|r| r == "all")` and the refusal arm is
   `Action::Replace if !allow_all`. So an operator moving a thirty-resource stack with
   `--replace all` destroys the backup **without the Snapshot ever being named** — not in the
   flag, and not in any line they had to read.
6. **What the operator is told is wrong for this Kind.** The refusal reads
   `Snapshot/db: does not converge live: targetName — pass `--replace Snapshot/db` (or `--replace
   all`) to destroy and recreate it`. «Recreate» is precisely what does not happen: what is
   created is a snapshot of a DIFFERENT target. The old state is not re-takeable — a VM's disk
   from last Tuesday does not come back — and nothing in that sentence says so.

## Decision

### D1 — A target change stays a `Replace`, and `--replace Snapshot/<name>` still authorises it

**Recommended: keep it.** ADR-0117's no-override refusal is the right precedent for a *label* that
would lie about where bytes are, because there the mistake and the legitimate act are
indistinguishable: both are a one-word edit, and the legitimate one has a safe route (drain, then
relabel). A Snapshot re-point is different in one way that matters: the flag **names the thing that
is destroyed**. `--replace Snapshot/db` is a sentence about `Snapshot/db`, and `Snapshot/db`'s
artifact is what goes. Making this the one Kind where naming it is not enough would also break the
rule a `Volume` states plainly (measurement 4), for a weaker reason.

### D2 — `--replace all` no longer covers a Snapshot re-point

**Recommended: change it.** This is where measurement 5 and ADR-0117's reasoning meet: under
`--replace all` the mistake and the legitimate act ARE indistinguishable, because neither names the
backup. The proposal: `all` keeps its meaning for every other Kind, and a `Snapshot` whose target
or snapshot name changes must be named explicitly — `--replace Snapshot/db`. The operator who means
it types nine more characters; the operator who did not mean it keeps the backup.

### D3 — The plan says what is destroyed, not which field moved

**Recommended: change it.** `does not converge live: targetName` describes the diff; it does not
say that the existing snapshot of the old target is deleted and cannot be re-taken. The proposal is
a Kind-specific reason on the Snapshot `Replace`, in the same place PR #1191 attached the ADR-0117
refusal — so `stack plan`, `stack diff` and the `-o json` payload all carry it — naming the target
whose artifact goes.

## Alternatives considered

- **Refuse outright, no escape (ADR-0117's shape).** Rejected in D1 for the reason above, and for a
  second one: the escape would become `delete` then `apply`, which destroys the same artifact in
  two acts instead of one. The loss is identical; only the ceremony differs.
- **Keep the artifact and orphan it.** Rejected: measurement 1's reasoning stands — an artifact no
  record points to is worse than no artifact, because `snapshot ls` cannot show it and nothing
  prunes it.
- **Rename the old artifact instead of deleting it.** Not rejected on the merits; it is a larger
  change (a naming scheme, a retention rule, and a prune story) and belongs in its own ADR if the
  owner wants a re-point to be non-destructive at all.
- **Prompt for confirmation.** Rejected: the engine is scriptable by design and `stack apply` runs
  in CI; a prompt that CI must answer is a prompt that gets `yes` piped into it.

## Consequences

- One Kind gets an exception to `--replace all`. That is a special case, and special cases cost
  reading — this one is paid for by measurement 5: `all` is the only way to destroy a backup
  without naming it.
- An operator's existing `--replace all` script that re-points a Snapshot starts failing, with a
  message naming the Snapshot. That is the intended break, and it goes in the release notes.
- D3 makes the reason Kind-specific, which the plan already supports (ADR-0117's refusal arrived
  the same way).

## Open questions for the owner

1. ~~**D2's scope.** Does `--replace all` keep covering a Snapshot change that is NOT a
   re-point?~~ **Answered while building it, and the answer made the question moot** — see «What
   the implementation measured».
2. **Is there another Kind with the same shape?** Not measured, deliberately: a Kind whose
   `Replace` destroys something that cannot be re-created from the manifest. `ObjectStorage`'s
   `bucket`/`backend` is the first candidate and it has not been measured; it needs its own reading
   before it is named here.

## If accepted — the slice

| What | Where |
|---|---|
| D2: `allow_all` stops matching a Snapshot re-point; a test proves `--replace all` is refused and `--replace Snapshot/<n>` passes | `bins/delonix/src/cmd/stack.rs`, `bins/delonix/tests/snapshot_repoint.rs` |
| D3: the Kind-specific reason, in the plan and in `-o json` | `bins/delonix/src/cmd/stack.rs` |
| The new refusal's code, message and `pt.po` entry | `crates/foundation/delonix-model/src/codes.rs`, `bins/delonix/data/pt.po` |

## What the implementation measured

**A Snapshot has no comparable field that is not a target field.**
`RECONCILED_SNAPSHOT_FIELDS` is exactly `["targetKind", "targetName", "snapshotName"]` — `labels`
is NOT compared for this Kind. So open question 1's case does not exist today: every Snapshot
`Replace` IS a re-point, and asking whether `--replace all` should still cover a non-re-point
change is asking about a change the planner cannot produce.

That is a reason to implement the rule the way D2 describes rather than the shortcut it invites.
The gate is the `reason` — set only when the stored record's target actually differs — and not
`kind == Snapshot`. If `labels` becomes a compared field tomorrow, changing it stays a `Replace`
that `--replace all` authorises, with no further work and no second decision.

**The plan keeps naming the field, and gains the consequence.** The first attempt had the reason
REPLACE the «does not converge live: targetName» sentence, and an existing test caught it: «the
plan must name the field that forces it». It was right to. The field answers *why is this a
replace* and the reason answers *what do I lose*; an operator editing the manifest to avoid the
recreation needs the first as much as the second. They are composed, not substituted.

### Gates

The existing `bins/delonix/tests/snapshot_repoint.rs` grows two tests: `--replace all` alone is
refused and the artifact survives; `--replace Snapshot/<name>` still works. Both assert on the line
that NAMES the Snapshot, not on a substring of the output.
