# ADR-0132: A failover watchdog is a supervisor per server, not a daemon — and it fences by the address it owns

- **Status:** Proposed (2026-12-14) — written for the owner to decide; nothing built.
- **Date:** 2026-12-14
- **Deciders:** Walter Angolar
- **Relates to:** ADR-0021 (the pull reconciler — opt-in and daemonless; of a resident `watch`
  mode it says «it needs the evidence the guardrail asks for, which nobody has yet», and this
  ADR is that evidence),
  ADR-0131 D3 (`failover: automatic` is to work on `backend: engine`), ADR-0010 (a remote
  management API — **rejected**; this ADR must not become it), ADR-0019 (stack revision history),
  ADR-0124 (telemetry from a source to a destination), `AGENTS.md` §2 «Daemonless».

## Context

ADR-0131 decided (**D3**) that `failover: automatic` is to work on `backend: engine`, not only
where a Kubernetes operator holds a watchdog. It deliberately did not grant itself the watchdog:
`AGENTS.md` §2 requires «an ADR with the evidence of what the alternative did not solve», and
ADR-0021, declining a resident `watch` mode, wrote that «it needs the evidence the guardrail
asks for, which nobody has yet». This is that evidence.

### What the alternative did not solve, measured

The alternative is the one ADR-0021 took: a `systemd` timer firing a short-lived pass.

| measured | where | consequence for failover |
|---|---|---|
| the pass interval is **15s at the fastest**, and **60s by default** | `parse_interval` refuses anything under 15s; `default_interval()` returns `60s` (`bins/delonix/src/cmd/gitops.rs`) | the floor on noticing a dead primary is the floor on the interval; a failover budget is single-digit seconds |
| a second trigger whose predecessor is still alive **skips** | the pass is one `Type=oneshot` timer per source; `AGENTS.md` records it as «A second trigger with the previous pass alive SKIPS» | detection latency is not even bounded by the interval: a slow pass pushes the next one out |
| `Restart=always` on `Type=oneshot` is **refused by systemd** | `bins/delonix/src/cmd/boot.rs` records the refusal verbatim from `systemd-analyze verify`, systemd 255 | a timer pass cannot be turned into a supervisor by adding a restart policy |

So the gap is not «nobody has written the code». A timer cannot hold a sub-second liveness view,
and lengthening or shortening it trades against every other thing the pass does.

### What «daemonless» actually forbids

Read exactly, `AGENTS.md` §2 says: «no resident process **by default**. What needs to persist
belongs to systemd (unit, timer, socket activation) **or to a per-workload process with a clear
owner (a container's supervisor, the network holder)**. A new daemon requires an ADR with the
evidence of what the alternative did not solve.»

The second clause is not a loophole invented here; it describes processes this engine already
runs and owns:

- **the network holder** — resident, one per node, and it does more than hold namespaces: DNS
  runs inside that process (`AGENTS.md`: «DNS runs in the holder process — an old binary only
  picks this up on a holder respawn»);
- **a container's supervisor** — resident, one per workload, lifetime equal to the workload's;
- **an `etcd` member** — the engine itself writes a `Type=notify` unit for a managed external
  cluster (`build_etcd_unit`, `bins/delonix/src/cmd/etcd.rs`).

«Daemonless» therefore means *no global control-plane process that the engine needs in order to
be the engine*. The engine with no databases declared must stay byte-for-byte the engine of
today, exactly as ADR-0021 promised for GitOps.

## Decision

A failover watchdog is **a supervisor per `DatabaseServer`**, in the second category above, and
never a service of the engine.

- One unit per server, `delonix-dbwatch-<namespace>.<name>`, `Type=notify`, created when a
  `DatabaseServer` declares `failover: automatic` and removed when it stops declaring it. A host
  with no such server runs no such process.
- Its scope is one sentence: **observe one server's primary, and promote one standby.** It does
  not reconcile, does not read manifests, does not accept input from the network. Anything else
  it might usefully do belongs to the ordinary pass, which keeps running unchanged.
- It is not ADR-0010 returning. It listens on nothing and accepts no commands; it is an observer
  with exactly one action, and that action is local to the server it owns.

### D-core: it fences by the address, not by the process

Fencing is the part that loses data rather than availability, and it is the reason this ADR
exists rather than a PR. The failure is a primary that is **unreachable, not dead**: promote a
standby while the old primary still accepts writes and the two diverge, which no backup
reconciles afterwards.

A watchdog cannot fence a process it cannot reach — if it could reach it, it would not be
promoting. What it *can* always reach is the address, and the engine owns the address: the
`<server>-rw` Service of ADR-0131 and the `pg_hba` rules behind it are this engine's own
objects.

So fencing is: **remove the old primary from `<server>-rw` first, promote second.** In order,
and with the order enforced rather than documented:

1. the `-rw` endpoint stops naming the old primary, so every consumer reading the generated
   Config loses its write path within one connection timeout;
2. the standby is promoted (`pg_ctl promote`), and the new primary takes the `-rw` endpoint;
3. the old primary, when it comes back, finds itself with no write path, is marked
   `needs-rewind` in the registry, and is **never** readmitted automatically — `pg_rewind` or a
   fresh basebackup is a person's decision, and the plan says so.

A watchdog that promoted first and fenced second would be a watchdog that caused the split brain
it exists to prevent.

### D-core: quorum, and what a single watchdog may not do

One watchdog deciding a primary is dead is a watchdog that splits the brain the first time its
own network blinks. Two mechanisms, and the ADR takes both:

- **The observers are odd and distributed.** The watchdog runs on every node holding a member of
  that server, and a promotion requires a majority of them to have lost the primary. A single
  node that loses its own uplink is the minority and does nothing, which is the case that
  matters: the node most likely to be wrong about the primary is the node that cannot see it.
- **PostgreSQL itself is the second gate.** Under `synchronous: quorum` a standby that was not
  in the synchronous set cannot be promoted, because it may be missing committed transactions.
  The watchdog's candidate list is the synchronous set, measured at promotion time, not a
  configured preference.

Where there is no majority — a two-node server, which is what most people will write first — the
watchdog **refuses to promote and says so**, loudly, in an event and in `delonix get`. It does
not guess. This is **W2** for the owner: refusing is a promise that `failover: automatic` on two
nodes does nothing, and someone will be surprised.

### D-core: it is not a second writer of the record

`scripts/node_record_one_writer_gate.py` exists because whoever knows where the node record
lives does not also decide how it is encoded. A resident process that wrote the registry
directly would be a second writer of exactly the thing that gate protects.

The watchdog therefore **writes no record**. It performs the promotion and emits an event; the
next ordinary pass observes the new topology and records it, which is the same path a manual
`delonix database promote` already takes. The cost is a window where the registry still names
the old primary and the event does not — and that window is honest, because it is the window in
which a human should be looking.

### D-core: what it looks like in the document

Nothing new in `DatabaseServer` beyond what ADR-0131 already specifies, which is the point:

```yaml
  highAvailability:
    replicas: 2
    synchronous: quorum
    minSyncReplicas: 1
    failover: automatic          # ADR-0131 D3; refused until this ADR is built
    maxLagBytes: 16Mi
```

`delonix plan` gains one line when the field turns on, because turning it on creates a process:

```
DatabaseServer/shop-pg
  highAvailability.failover  manual → automatic   live
    + supervisor delonix-dbwatch-shop.shop-pg on 3 node(s) (majority: 2)
```

And on a server that cannot reach a majority:

```
DatabaseServer/pair-pg
  highAvailability.failover  manual → automatic   REFUSED
    2 observer(s) cannot form a majority; see ADR-0132 W2
```

## Open decisions — the owner's

- **W1 — is the watchdog in the product at all, or only in `delonix-paas`?** `AGENTS.md` already
  says continuous reconciliation with resident controllers «is the work of an orchestrator (the
  private equivalent, `delonix-orchestrator`, stays only in `delonix-paas`)». A failover
  watchdog is narrower than that, but it is the first resident process the open engine would
  own. Recommended: in the product, because a database that cannot fail over is not a managed
  database, and the boundary that keeps it honest is the one above — one server, one action.
- **W2 — a server with no majority** (two nodes): refuse `failover: automatic`, or allow it with
  a named risk? Recommended: refuse. Two-node automatic failover is how clusters lose data, and
  a refusal that names the reason is better than a feature that works until it matters.
- **W3 — a third, witness-only observer**, so that two data nodes plus a witness form a
  majority. It is the cheap answer to W2 and it is a new concept in this engine.
- **W4 — the failover budget.** How long an unreachable primary is tolerated before promotion:
  a fixed default, or a field? A field invites someone to set 2s on a busy network.
- **W5 — what the watchdog may do when it is the one that is unhealthy** (its own node is
  degraded, its clock jumped): stop and emit, or keep observing? Recommended: stop, because a
  watchdog that is unsure is the most dangerous participant.
- **W6 — telemetry.** ADR-0124 gives origin → destination; the watchdog's liveness view is the
  first thing anybody will ask to graph. In this ADR, or after?

## Phases

| phase | content | gate |
|---|---|---|
| W-F1 | this ADR accepted with W1–W6 answered | — |
| W-F2 | the unit: created and removed with `failover: automatic`, `Type=notify`, nothing running on a host with no such server | a host with no `DatabaseServer` has no `delonix-dbwatch-*` unit, proved by `systemctl list-units` |
| W-F3 | observation and the majority rule, with no promotion yet: the event, the `get` column, the plan lines above | an observer that loses its own uplink reports the minority and does not act |
| W-F4 | fencing: the `-rw` endpoint leaves the old primary before anything else happens | a promotion with the old primary still running, measured, where the old primary accepts no writes afterwards |
| W-F5 | promotion from the synchronous set, `needs-rewind` on the old primary | a measured failover with zero lost transactions under `synchronous: quorum`, and a refusal to readmit the old primary |

W-F4 before W-F5 is not a preference. A promotion built before its fence is a promotion that
cannot be tested safely, and the test for W-F5 is written in terms of W-F4 holding.

## Consequences

- The open engine gains its first resident process. Its blast radius is bounded by the two rules
  above — one per server, one action — and by the unit disappearing with the field.
- A database that fails over is the difference between «we can run your Postgres» and «we can be
  responsible for your Postgres». ADR-0131 is what a DBA reads; this is what a DBA trusts.
- The refusal in W2 means `failover: automatic` does nothing useful on the smallest cluster
  anyone will try first. That is a product decision, not an implementation detail, and it is why
  W2 and W3 are the owner's.
- `AGENTS.md` §2 needs a sentence pointing at this ADR, the way it already points at ADR-0021
  for the timer. Changing a guardrail's text is the owner's, not a side effect of this document.
