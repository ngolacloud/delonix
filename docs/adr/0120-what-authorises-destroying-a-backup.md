# ADR-0120 — What authorises destroying a backup: `--replace all` stops covering a `kind: Snapshot` re-point

**Status:** Accepted (2026-12-06, by the owner) — **D2 and D3 are BUILT**; **D1 is the decision to
change nothing**, and nothing was changed. `--replace all` no longer authorises a Snapshot
re-point, and the plan now names the artifact it deletes and says a snapshot is not re-creatable.
Exercised by 8 leaves of `bins/delonix/tests/snapshot_repoint.rs` against the real binary, among
them a control proving `--replace all` still authorises a cold `Volume` change — the exception is
for a Snapshot re-point and nothing else. Open question 1 is **answered by measurement, not by the
recommendation it carried**: see «What the implementation measured».
Open question 2 is **answered by measurement on 2026-12-06** — see «Answering open question 2» —
and the answer carries a **D4 that is PROPOSED, not accepted**: it would widen D2's exception to
`kind: Volume` and `kind: SystemContainer`, which **reverses a control test this ADR shipped**.
Nothing about D1–D3 changes, and no code was written for D4.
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

## Answering open question 2 (measured 2026-12-06, `origin/develop` after #1234)

The question was «is there another Kind whose `Replace` destroys something that cannot be
re-created from the manifest?». The lens that answers it is **what the teardown arm of a `Replace`
executes**, read per Kind off `destroy_one`'s match (`bins/delonix/src/cmd/stack.rs`), not the
count of `validate*` functions — 112 in the tree, 87 outside tests, and only 3 that receive the
stored state at all, which is true and does not locate a defect.

7. **`kind: Volume` has the same shape, and it is PROVED.** `hot_fields(Volume)` is exactly
   `["quota", "alertPct", "labels"]` (`crates/contexts/delonix-stack/src/app/reconcile.rs`), so
   every other edit is a `Replace`, and `volume::remove_for_replace` deletes the directory. Run
   against the real binary on a volume created for it: **58 bytes before, nothing after, `rc=0`**,
   from a one-word `mountOptions` edit plus `--replace all`. The plan that preceded it named the
   field and never the bytes — measurement 6's defect, for a second Kind.
8. **`kind: SystemContainer` has it too, read but not run.** Its teardown «destroys the container
   **and its volume** on the provider» (`bins/delonix/src/cmd/system_container.rs`), and its cold
   fields are `image`, `entrypoint`, `env` and `network` — `hot_fields` gives it only `memory`,
   `swap` and `cores`. So a routine `env` edit destroys a volume. NOT measured live: it needs a
   Proxmox provider.
9. **`kind: ObjectStorage` does NOT have it, against this ADR's own guess.** Question 2 named it as
   the first candidate. Measured: `RECONCILED_OBJECT_STORAGE_FIELDS` and `hot_fields(ObjectStorage)`
   are the **same eight fields**, so no field change can ever plan a `Replace`, and the Kind has no
   arm in `destroy_one` at all. The candidate was wrong, and naming it without measuring is what
   made it look plausible.
10. **`kind: VirtualMachine` is the worst case, not the current case.** Its teardown takes the
    overlay disk, «everything the guest wrote». But the VM is the one Kind with `Facts` read off
    the machine (ADR-0012, ADR-0068): `reboot` fields converge by a stop and a start with the disk
    kept, and `live_growth` grows vCPUs and memory in place. So the schema's seven `replace` fields
    are an upper bound on what actually recreates, and which of them truly do was **not** measured
    — it needs a running VM.
11. **The rest do not.** `StoragePool` «never touches the pool: it is the administrator's».
    `Container` loses its writable layer, and its data lives in the volumes it mounts, which are
    untouched. `Network`, `NetworkRoute`, `Service`, `IPPool`, `IPAddress`, `HTTPRoute`, `Ingress`,
    `Pod`, `NetworkAccessRule`, `NetworkGateway`, `NetworkZone` and `GitOpsSource` rebuild from the
    document. For these twelve the premise D4 questions is simply true.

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

### D4 — PROPOSED, not accepted: the naming rule follows the loss, not the backup

**This reverses something this ADR shipped, and that is why it is not written as a
recommendation.** `bins/delonix/tests/snapshot_repoint.rs::replace_all_still_authorises_every_other_kind`
is a deliberate control, and its own comment says «a blanket `--replace all` that stopped working
would be a far bigger change than the ADR decided, and this is the test that would catch it». Its
fixture is a cold `Volume` change. It did its job: it caught this.

The case for widening is D2's own argument, unchanged. D2 did not rest on a Snapshot being a
backup; it rested on **naming**: «under `--replace all` the mistake and the legitimate act ARE
indistinguishable, because neither names the backup». Measurement 7 shows that sentence is true
word for word with «the volume» in place of «the backup». If the rule is about naming, it follows
the loss.

The case against is the one the control test makes: `--replace all` exists because a
thirty-resource stack is tedious to authorise item by item, and a Volume `Replace` is reached by
editing a field *of that volume* — the operator is closer to it than to a Snapshot they never
mentioned. Measurement 10 also argues for patience: the Kind with the largest disk, the VM, is the
one least measured.

What D4 would be, if accepted:

- `--replace all` stops authorising a `Replace` whose teardown destroys bytes no manifest can
  rebuild. Today that is `Volume` and `SystemContainer`, by measurements 7 and 8.
- **The rule closes over a column, not a Kind list.** `KindFacts`
  (`crates/contexts/delonix-stack/src/domain/kinds.rs`) gains one field, so a Kind added later
  cannot compile without answering the question. A `matches!(c.kind, …)` in `blocked_changes` was
  rejected: that is a list a new Kind is not obliged to update, and it is exactly how `kind: Node`
  became create-only by accident (ADR-0115 §3's defect class).
- The control test is **inverted, not deleted**, and its comment carries the reason, so the next
  reader sees that the narrowing was a decision and not an oversight.
- `kind: VirtualMachine` stays OUT until measurement 10 is run on a real VM. Naming it on the
  strength of the schema would repeat measurement 9's mistake.

Cost, stated plainly: an operator's `--replace all` script that recreates a volume starts failing.
That is a second intended break on top of D2's, in the same release.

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
2. ~~**Is there another Kind with the same shape?** Not measured, deliberately.~~ **Measured
   2026-12-06** — see «Answering open question 2». The answer is yes for two Kinds, and **no** for
   the `ObjectStorage` this question named as the first candidate. It carries D4 below.
3. **D4: does the naming rule follow the loss, or stop at the backup?** The owner's call. D4 is
   written as PROPOSED because answering question 2 reversed the premise D1 and the control test
   rested on, and that deserves to be read before it is built.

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
