# ADR-0136: A database grows by a declared step, and the engine recommends the step it will not take

- **Status:** Accepted (2026-12-14, by the owner) — nothing built. The owner asked for automatic shard
  generation driven by request rate and automatic scaling driven by the simultaneous-connection
  limit, asked for an honest answer, and **agreed with the refusal** of the first on 2026-12-14.
  What this ADR grants is the second, pointed at the resource that can actually absorb it.
  **Q1–Q3 all answered** on 2026-12-14, delegated by the owner to the engineering judgement
  recorded below; each stays his to overturn. Answering Q1 surfaced a defect in D2 as first
  written, which **D4** now closes.
- **Date:** 2026-12-14
- **Number:** 0136, measured as the first free number across every ref — the branches, `main`,
  `develop` and the pull-request heads — because 0135 is taken by an open PR and 0130 was taken
  twice this month in parallel branches.
- **Deciders:** Walter Angolar
- **Extends:** ADR-0131 (`DatabaseServer`, `Database`, `DatabasePooler` — this ADR adds a
  `scaling` block to the pooler and changes none of its twelve answered decisions), ADR-0133
  (where a database runs and where its data lives).
- **Relates to:** ADR-0115 §3 (a field left out of the update-class table falls to `Replace`),
  ADR-0120 D4 (what a `Replace` destroys that no manifest can rebuild), ADR-0021 (a pull pass is
  short-lived, never a resident process), ADR-0132 (the failover watchdog: the one supervised
  exception, and the shape anything resident must take), ADR-0124 (telemetry from a source to a
  destination), ADR-0129 (the FinOps regulator and its budgets), ADR-0134 (the apply is parallel
  within a Kind, under one host-wide budget), `AGENTS.md` §2 «Daemonless».

## Context

The request was for two mechanisms: generate shards automatically from a request count, and
scale automatically from the simultaneous-connection limit. They sound like one idea. They are
not: one of them moves data and the other moves processes, and that difference decides
everything.

Three things were already true before this ADR, and they are what makes the answer short:

- **Sharding is already declared.** ADR-0131's `mode: sharded` carries `distributionKey:
  customer_id`. The key is chosen from the data's access pattern by a person who knows it.
- **`sharding.distributionKey` is already in the `replace` class**, refused by `replace_loss`.
- **The pooler already absorbs connection pressure.** `maxClientConn: 1000` with
  `defaultPoolSize: 25` means pgbouncer *queues* clients against a small set of server
  connections. Both fields are in the `live` class: they change without a restart.

One defect surfaced while measuring this, and it is fixed separately rather than here:
`sharding.workers.count` was named in no update class, so by ADR-0115 §3 it fell to `Replace` —
**growing** the shard count was classified as destroying the server. It is `grow-only` as of
PR #1450, which carries that correction and nothing else.

## Decision

### D1 — The engine never reshards on its own, and says so by name

No metric triggers a shard split, a shard merge, or a change of `distributionKey`. A request
counter is not an input to this decision at all. The refusal is printed, not silent, and it
names what to do instead.

Six reasons, in the order that decided it:

1. **A request counter cannot choose a distribution key.** The key is a property of the access
   pattern, not of the load. Automating the trigger while a person still chooses the key
   automates the half that was never the bottleneck.
2. **It is the engine doing what ADR-0120 taught it to refuse.** `sharding.distributionKey` is
   in `replace`. An automatic reshard is the largest destructive operation in the catalog,
   fired from a traffic metric, with no plan — which is `--replace all` with a different name.
3. **A split moves data while writes continue.** It puts I/O at its maximum at the moment the
   system is already hottest. That is positive feedback into an outage, not relief from one.
4. **Request rate is the wrong signal.** A database falls over when the working set outgrows
   RAM, when locks contend, when a plan flips, when writes amplify. Most request spikes are
   answered by an index or a cache. Resharding on request rate treats the symptom that is
   easiest to measure.
5. **Crossing a shard boundary changes the contract in silence.** Once there are shards there
   are cross-shard joins and distributed transactions. Automatic means silent, and silent is
   where correctness is lost — against the explicit requirement that no data be lost.
6. **Vitess, Citus and CockroachDB do split automatically, and this is not that.** Their split
   is a metadata operation over already-replicated ranges in a distributed store. Here it would
   be shard orchestration bolted onto separately provisioned PostgreSQL servers. That gap is
   the whole risk, and nothing in this engine closes it today.

Growth is therefore a **declared step**: raise `sharding.workers.count`, which is `grow-only`,
and the rebalance runs inside `maintenanceWindow`. Lowering it is refused by name.

### D2 — What does scale automatically is the pooler, because it is stateless

```yaml
apiVersion: data.delonix.io/v1beta1
kind: DatabasePooler
metadata: { name: shop-pool, namespace: shop }
spec:
  mode: transaction
  defaultPoolSize: 25
  maxClientConn: 1000
  scaling:                            # absent means a fixed replica count, as today
    minReplicas: 2                    # the floor: refused below 2, there is no HA at 1
    maxReplicas: 6                    # the ceiling: required, there is no unbounded growth
    target:
      clientConnUtilization: 0.8      # waiting clients ÷ maxClientConn, averaged over the window
    window: 120s                      # the floor is 60s; below that it is refused by name
    scaleDownAfter: 15m               # asymmetric on purpose: up fast, down slow
```

- **The floor and the ceiling are both required.** A `scaling` block without `maxReplicas` is
  refused by name. An engine that can grow without a stated limit is a bill, not a feature.
- **Up fast, down slow.** Scaling out reacts within one window; scaling in waits
  `scaleDownAfter`, because dropping a pooler replica drops the client connections on it.
- **The pooler is the shock absorber, not the save.** A connection storm is absorbed by
  pgbouncer's queue in milliseconds; the replica that follows arrives in a minute. Saying this
  plainly matters, because a mechanism sold as the save for a storm it cannot reach is worse
  than none.
- **It is bounded by the host budget of ADR-0129**, like every other parallel work in ADR-0134.
  The budget wins over `maxReplicas`.
- **The database server does not scale this way, and the refusal says why**: a standby takes no
  writes, and a primary cannot be added. Connection pressure is mixed read and write; more
  replicas do not relieve it.

### D3 — The engine recommends the step it will not take

The measurements that *would* justify a reshard are collected and published, and never acted
on. Through the telemetry of ADR-0124, as named series:

| signal | what it says |
| --- | --- |
| `shard_rows_skew` | the share of rows on the heaviest worker |
| `commit_latency_p99` | measured against the `maxCommitLatency` declared in ADR-0133 |
| `client_conn_utilization` | waiting clients ÷ `maxClientConn` — the same input as D2 |
| `working_set_over_ram` | the signal that most often explains what looks like a request spike |

The recommendation appears **in the plan**, which is already the deliverable, and it names the
command. It does not become a new verb and it does not become a daemon: there is no evidence yet
that either is needed, which is the bar `AGENTS.md` §2 sets and ADR-0132 had to clear.

```
plan  shop/shop-pg  DatabaseServer
  no change

  advisory  shard_rows_skew 0.68 — worker 3 holds 68% of rows
            the heaviest worker is not the one the key spreads to; this is a key problem,
            not a count problem. Resharding will not fix it and this engine will not try.
            the field is sharding.distributionKey, and changing it is refused by name
  advisory  commit_latency_p99 4.1ms — over the 2ms declared in storage.requires
            the declared guarantee is not being met by the pool, not by the shard count.
```

An advisory never changes the exit code. A plan that fails because a measurement moved is a plan
nobody trusts.

### D4 — The ceiling is checked against the server's `max_connections`

Scaling the pooler out **multiplies server connections**. Each replica keeps its own pool, so
`maxReplicas` replicas hold `maxReplicas × defaultPoolSize` server connections per (user, database)
pair. With the `defaultPoolSize: 25` and `maxReplicas: 6` written above, that is 150 per pair
against a server whose ADR-0131 example declares `max_connections: "300"` — two pairs and the
autoscale exhausts the server it exists to protect.

So the manifest is refused at parse time unless

```
maxReplicas × defaultPoolSize × pairs  ≤  max_connections − reserved
```

where `pairs` is counted from `upstreams` and `reserved` keeps room for
`superuser_reserved_connections` and for the standbys. The refusal names both numbers and the two
ways out: a smaller `defaultPoolSize`, or a larger `max_connections` — which is restart-class, so
it lands inside `maintenanceWindow`.

This was not one of the three questions. It came out of answering Q1, and it is the reason D2 as
first written was unsafe: an autoscale with a declared ceiling, and no relation between that
ceiling and the server's own limit, is a bounded mechanism pointed at an unbounded consequence.

## Decisions answered

Answered 2026-12-14 on the owner's instruction, and written into the decision above.

- **Q1 — `clientConnUtilization` stays the only scaling target; the queue wait is published and
  gates scale-*down*.** Two autoscaling targets means acting on the maximum of two signals, so the
  noisier one decides and the quieter one only ever adds surprise. Utilization is bounded in
  `[0,1]`, monotonic in the thing being changed, and caused by it. The queue wait is not: a slow
  query on the server raises it just as readily, and adding a pooler replica then makes the server
  worse, not better — the wait time as a scale-up trigger would scale the wrong resource at exactly
  the moment the server is the problem. But it is what a client feels, so it is published (D3) and
  it **blocks scale-down**: removing a replica while clients are waiting is wrong whatever the
  utilization says. Answering this is what surfaced D4.
- **Q2 — yes, `scaling` is refused by name on `mode: session`.** In session mode a client holds its
  server connection for the whole life of the session, so the relief per replica is the smallest of
  the three modes while the multiplication of server connections (D4) is the largest. A client
  arriving at a saturated replica waits for a session to end, which is unbounded. A mechanism that
  works worst where it costs most should not be offered and then explained; the refusal names the
  fix, `mode: transaction`, in the house pattern of refusing rather than silently doing the wrong
  safe thing.
- **Q3 — the advisory lives in `plan`, and there is no new verb.** The plan is already the
  deliverable and is already read before every change; a second surface is a second place to drift,
  and `AGENTS.md` §2 asks for evidence that the existing one did not solve the problem — there is
  none. The usual argument for a separate verb is that a plan is expensive, and here it is measured
  not to be: nothing in the apply path acquires a lock today (see the correction note on ADR-0134),
  so a plan neither blocks nor is blocked. The deciding reason is the one after that: an `advise`
  verb invites `advise --fix`, and `--fix` is the automatic reshard of D1 coming back through the
  door this ADR closed.

## Consequences

- A DBA grows a shardable database by editing one number and reading a plan, inside a window
  they chose. That is the autonomy the request asked for, and it is the part no IaC tool prints
  today.
- The engine will sometimes be *visibly* slower to react than a system that reshards by itself.
  That is the trade, stated rather than hidden: it is slower in the case where the automatic
  system would have been wrong.
- Connection pressure gets a real answer, bounded on both sides, with no resident process.
- Four measurements become public that nobody had before, and they are the four that explain
  most incidents misread as "too many requests".

## Phases

| | |
| --- | --- |
| G1 | `scaling` on `DatabasePooler`: parsed, validated, refused by name where **D2** and **D4** say so — including the ceiling checked against the server's `max_connections` — and printed in the plan. No scaling yet |
| G2 | the four signals of D3 published through ADR-0124 |
| G3 | the advisory block in the plan, from G2's signals |
| G4 | the pooler actually scales, inside the ADR-0129 budget |

G1 and G2 are independent; G3 needs G2; G4 needs G1 and the budget.
