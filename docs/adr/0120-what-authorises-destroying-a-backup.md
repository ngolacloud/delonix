# ADR-0120 — What authorises destroying a backup: `--replace all` stops covering a `kind: Snapshot` re-point

**Status:** Accepted (2026-12-06, by the owner) — **D2, D3 and D4 are BUILT**; **D1 is the decision
to change nothing**, and nothing was changed. `--replace all` no longer authorises a Snapshot
re-point, and the plan now names the artifact it deletes and says a snapshot is not re-creatable.
Exercised by 9 leaves of `bins/delonix/tests/snapshot_repoint.rs` against the real binary. The
control that proved `--replace all` still authorises a cold `Volume` change is **gone, by
decision**: D4 inverted it, and a new narrow control on a `kind: Network` took over its job of
keeping the exception from swallowing the flag. Open question 1 is **answered by measurement, not by the
recommendation it carried**: see «What the implementation measured».
Open question 2 is **answered by measurement on 2026-12-06** — see «Answering open question 2» —
and question 3, which that answer raised, is **answered by the owner the same day: D4 is accepted
and built**. It widens D2's exception to `kind: Volume`, `kind: SystemContainer` and three fields of
`kind: VirtualMachine`, and it **reverses a control test this ADR shipped hours earlier** — inverted
with its reasoning rewritten, not deleted. Nothing about D1–D3 changes.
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
8. **`kind: SystemContainer` has it too, and the loss is now PROVED.** Its teardown «destroys the
   container **and its volume** on the provider» (`bins/delonix/src/cmd/system_container.rs`), and
   its cold fields are `image`, `entrypoint`, `env` and `network` — `hot_fields` gives it only
   `memory`, `swap` and `cores`. So a routine `env` edit destroys a volume.

   This measurement said «NOT measured live: it needs a Proxmox provider». It has one since
   2026-12-07: a PVE 9.2.2 appliance running as a VM of this engine, with the `proxmox` provider
   pointed at it. A `kind: SystemContainer` was applied (`running on proxmox:pve:100`), a marker
   file written into its rootfs (`local-lvm:vm-100-disk-0`), and a cold `entrypoint` edit planned
   the replace. The marker is replanted before each run, because a replace takes it with it — 27
   bytes for the first, 11 for the other two. Three runs, against two binaries:

   | run | result |
   |---|---|
   | `--replace all`, binary WITHOUT this ADR's D4 (`dc951792`) | destroyed and recreated; marker **gone** |
   | `--replace all`, binary WITH it (`0d34a21b`) | `✗ … --replace all does not authorise destroying a container's volume`, `DX-1000`, `nothing was changed`; marker **intact** |
   | `--replace SystemContainer/sc-proof` | `destroyed (proxmox:pve:100)` and recreated, `rc=0`; marker **gone** |

   So D4's refusal and the loss it guards are both live facts for this Kind, not read ones. The
   first run is the trap worth naming: a `--replace all` that does NOT refuse can simply be a
   binary older than the rule, and the installed one was 25 commits behind. The commit in
   `delonix --version` line 3 settles it before anybody calls it a defect.

   One condition of the measurement, unrelated to this ADR: the container came up with
   `network: not ready — DHCP failed`, which the engine reported as a warning instead of claiming
   success. Cause measured, and it is this node's own ingress anti-spoof: the rule
   `iifname @macports iifname . ether saddr != @macs counter drop` (table `bridge dlxspoof`) pins
   one MAC per port, the nested container's MAC is a second one on the VM's tap, and the DHCP
   exception sits BELOW that drop. Three `udhcpc` discovers moved the drop counter by exactly
   three. Nothing a manifest can ask for today lifts it.
9. **`kind: ObjectStorage` does NOT have it, against this ADR's own guess.** Question 2 named it as
   the first candidate. Measured: `RECONCILED_OBJECT_STORAGE_FIELDS` and `hot_fields(ObjectStorage)`
   are the **same eight fields**, so no field change can ever plan a `Replace`, and the Kind has no
   arm in `destroy_one` at all. The candidate was wrong, and naming it without measuring is what
   made it look plausible.
10. **`kind: VirtualMachine` has the same shape for three of its seven fields, and the loss is
    PROVED.** Two corrections to what this measurement first said.

    *First: the classification needed no running VM, and was already locked.* `vm::facts_of_vm` is
    **pure** — `reboot_fields_of` and `hotplugs` (`bins/delonix/src/cmd/vm.rs`) are functions of the
    backend STRING and contact no machine, as that module's own doc says: «Pure, so the cost model
    is a table a test can read». Two tests already read it, `proxmox` included
    (`which_fields_reboot_is_the_backends_answer`, `a_stopped_vm_plans_an_update_for_a_reboot_field`).
    So the schema's seven `replace` fields collapse to this, by backend:

    | field | cloud-hypervisor | libvirt | proxmox |
    |---|---|---|---|
    | `vcpus`, `memory` | grows live to the ceiling, else reboot | same | same |
    | `vcpusMax`, `memoryMax` | reboot, disk kept | reboot | reboot |
    | `network` | reboot | **Replace** | **Replace** |
    | `disk`, `backend` | **Replace** | **Replace** | **Replace** |

    Only **three** of the seven ever reach a `Replace` on libvirt or Proxmox, and **two** on Cloud
    Hypervisor, which rebuilds its NIC from the record at boot. A `Facts` of `None` — an unreadable
    VM store — makes every field cold, so the table is the good case.

    *Second: the data loss is now measured, on the real binary.* A libvirt VM was created through
    the declarative path, left to boot until the guest had written **2.29 MiB** into its overlay,
    and then given a one-field cold edit (`disk`, from `ubuntu-24.04` to `ubuntu-26.04`) plus
    `--replace all`:

    ```
    BEFORE  inode=23778227  size=19,398,656
    AFTER   inode=23778028  size=196,768      rc=0
    ```

    A **different inode**: not the same file. Everything the guest wrote is gone, with `rc=0`, and
    the plan said only `does not converge live: disk` — measurement 6's defect again, for a third
    Kind.

    *The Proxmox backend is read, not run.* The chain is complete and ends in a literal:
    `vm::remove_for_replace` → `delonix_vm::remove_force` → the provider's `destroy` →
    `DELETE /nodes/{node}/qemu/{vmid}?purge=1&destroy-unreferenced-disks=1`
    (`crates/providers/delonix-provider-proxmox/src/lib.rs`), guarded by `on_owned_vm` so it only
    touches a VM this engine owns. The disks go with the VM. A live run on a PVE 9.2 appliance was
    attempted and **did not happen**: the 1.56 GiB image was still downloading at ~200 KiB/s with
    two resumes. So for Proxmox this is the code's word, not a measurement.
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

### D4 — ACCEPTED and BUILT: the naming rule follows the loss, not the backup

**This reverses something this ADR shipped, and that is why it was put to the owner instead of
recommended.** `bins/delonix/tests/snapshot_repoint.rs::replace_all_still_authorises_every_other_kind`
is a deliberate control, and its own comment says «a blanket `--replace all` that stopped working
would be a far bigger change than the ADR decided, and this is the test that would catch it». Its
fixture is a cold `Volume` change. It did its job: it caught this. It now asserts the opposite,
under the name `replace_all_does_not_authorise_destroying_a_volumes_data`, and its comment opens by
saying it used to assert the reverse and was right to.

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

What D4 is, as built:

- `--replace all` stops authorising a `Replace` whose teardown destroys bytes no manifest can
  rebuild. That is `Volume` (measurement 7), `SystemContainer` (8) and `VirtualMachine` (10) —
  three of the twenty-seven Kinds that converge, and for the VM only the three fields that reach a
  `Replace` at all. `Snapshot` is the fourth entry in the column and keeps D2's narrower rule: it
  loses a backup **only when the plan's reason says so**, which is what `WhenPlanned` spells.
- **Measured on the table, not asserted.** Of the 34 rows, **18 tear down**; of those, **14 rebuild
  from their document** and keep working under `--replace all`. `StoragePool` was the obvious
  fourth suspect and is **not** one, read in the code rather than guessed:
  `storage_pool::remove_for_replace` refuses while the pool still holds a volume and then deletes
  only its own record — «the pool itself is never deleted». The remaining 16 Kinds have no teardown
  at all, and the test refuses a row that declares a loss it has no teardown to lose it in.
- **The rule closes over a column, not a Kind list.** `KindFacts`
  (`crates/contexts/delonix-stack/src/domain/kinds.rs`) gains one field, so a Kind added later
  cannot compile without answering the question. A `matches!(c.kind, …)` in `blocked_changes` was
  rejected: that is a list a new Kind is not obliged to update, and it is exactly how `kind: Node`
  became create-only by accident (ADR-0115 §3's defect class).
- The control test is **inverted, not deleted**, and its comment carries the reason, so the next
  reader sees that the narrowing was a decision and not an oversight. A **new** narrow control
  takes over its old job — `replace_all_still_authorises_a_kind_that_rebuilds_from_its_document`,
  on a `kind: Network` — because the half of D2's argument that still holds is that `--replace all`
  must keep meaning what it meant wherever nothing is lost. Both fixtures assert that they still
  plan a `Replace` before they assert anything about the flag: a fixture that stopped planning one
  would make the real check vacuous and pass.
- `kind: VirtualMachine` is now **IN for three fields**, by measurement 10: `disk` and `backend`
  on every backend, and `network` on libvirt and Proxmox. The loss is proved on libvirt and read
  in the code for Proxmox. It is in on the strength of what the teardown does, not of the schema —
  measurement 9's mistake was reading the schema, and the correction is that the schema's seven
  fields are an upper bound, of which only three bite.
- The refusal's object is **translated**, and building D4 found that D2's was not. The sentence is
  «… does not authorise destroying {what}», with `{what}` coming from the new column through
  `po::t`; D2's own message («does not authorise destroying a backup», #1229) shipped with **no
  `pt.po` entry at all**, so a Portuguese operator read it in English. Five entries were added, and
  a test now iterates the column and refuses a declared loss with no translation
  (`cmd::stack::tests::every_declared_loss_is_translated`). No existing gate could have caught it:
  `lang_ratchet` counts Portuguese left in the SOURCE, not English left out of the catalog.
- What stays OUT is the **Proxmox live confirmation**, which changes nothing about D4's scope: the
  `DELETE …?purge=1&destroy-unreferenced-disks=1` is not ambiguous. It is named here so the gap is
  on the record. The `SystemContainer` loss is **no longer** one of those gaps: measurement 8
  closes it live, including D4's own refusal.

Cost, stated plainly: an operator's `--replace all` script that recreates a volume starts failing.
That is a second intended break on top of D2's, in the same release.

## Addendum (2026-12-14): `kind: Pipeline` joins the set

D4's scope paragraph above names `kind: Volume`, `kind: SystemContainer` and three fields of
`kind: VirtualMachine`, beside the `kind: Snapshot` of the title. **A fifth Kind now belongs to
that set: `kind: Pipeline`** (ADR-0137 D7).

Written as an addendum and not as an edit of the paragraph: this ADR is accepted, and an accepted
decision is not rewritten. Nothing about D1-D4 changes — the set they govern simply has one more
member, and `every_kind_with_a_teardown_has_answered_what_it_destroys` is the test that refuses to
let it grow in silence.

What a `Replace` of a Pipeline destroys is **its run history**:
`<root>/pipelines/<ns>.<name>/runs/<run-id>.json`, append-only, which nothing rebuilds from the
document. Hence `ReplaceLoss::Always("the run history")`, and a refusal that reads «does not
authorise destroying the run history».

What it does **not** destroy, deliberately, is the step cache. An ADR-0122 entry is
content-addressed and shared by whatever builds the same step, so it is not this Kind's to lose:
the run after a `Replace` is as fast as the one before it. Unlike measurements 7-10 above, this
member is declared BEFORE the loss can happen rather than after it was measured — ADR-0137 F1
stores the Kind and runs nothing, so there is no history to destroy yet, and the row is written now
so that F2 cannot introduce one without the refusal already standing.

## Addendum (2026-12-14): `kind: ComputePlacement` joins the set

A **sixth** Kind belongs to the set D4's scope paragraph governs: `kind: ComputePlacement`
(ADR-0141 D9). Written as a second addendum for the same reason as the first — an accepted decision
is not rewritten, and the set it governs simply has one more member.

What a `Replace` of a ComputePlacement destroys is **the measured evidence behind a past
decision**: the latency samples, the p95 computed over a window that has closed, and the headroom
readings taken at a moment that has passed. Everything else in the record comes straight back out
of the document — the destinations, the residency policy, the strategy, the latency budget — which
is exactly why those are not in the text. Hence
`ReplaceLoss::Always("the measured evidence behind a past decision")`.

The loss has a shape the five members above do not. A volume emptied by a `Replace` is gone and
visibly gone. Measurements are not: a decision taken against evidence that is no longer there still
LOOKS answered, because the record carries a destination and a ranking. ADR-0141 D4 answers that
with expiry on the evidence itself, and this row answers the other half — destroying it is an act
that has to be authorised rather than a side effect of re-applying a manifest.

Like `Pipeline`, this member is declared **before** the loss can happen rather than after it was
measured: ADR-0141 F1 stores the Kind and evaluates nothing, so `decided_unix` is `None` and there
are no samples to destroy yet. The row is written now so that F3 — the phase that first takes a
measurement — cannot introduce one without the refusal already standing.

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
3. ~~**D4: does the naming rule follow the loss, or stop at the backup?**~~ **Answered by the
   owner on 2026-12-06: it follows the loss**, closed over a declared per-Kind property rather than
   a Kind list in `blocked_changes`. Built the same day. The owner was asked before any code was
   written, precisely because answering question 2 had reversed the premise D1 and the control test
   rested on.

## If accepted — the slice

| What | Where |
|---|---|
| D2: `allow_all` stops matching a Snapshot re-point; a test proves `--replace all` is refused and `--replace Snapshot/<n>` passes | `bins/delonix/src/cmd/stack.rs`, `bins/delonix/tests/snapshot_repoint.rs` |
| D3: the Kind-specific reason, in the plan and in `-o json` | `bins/delonix/src/cmd/stack.rs` |
| The new refusal's code, message and `pt.po` entry | `crates/foundation/delonix-model/src/codes.rs`, `bins/delonix/data/pt.po` |
| D4: the `ReplaceLoss` column, answered by all 34 Kind rows, and its reader | `crates/contexts/delonix-stack/src/domain/kinds.rs` |
| D4: `blocked_changes` reads the column instead of testing `kind == Snapshot` | `bins/delonix/src/cmd/stack.rs` |
| D4: the control inverted, a new narrow control, and the refusals per Kind | `bins/delonix/tests/snapshot_repoint.rs` |
| D4: the refusal's object translated, plus the entry D2 never had | `bins/delonix/data/pt.po` |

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
