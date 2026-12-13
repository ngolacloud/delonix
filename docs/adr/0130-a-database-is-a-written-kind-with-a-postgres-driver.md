# ADR-0130: A database is a written Kind — `driver: postgres`, topology in its spec, credentials handed over as a generated Config and Secret

- **Status:** Proposed (2026-12-14) — nothing built. Twelve decisions are the owner's (**D1**–**D12**
  below); the first, **D1**, changes a shared enum and should be decided before any code.
- **Date:** 2026-12-14
- **Deciders:** Walter Angolar
- **Relates to:** ADR-0086 (the Kind catalog and its groups — this adds a group), ADR-0088
  (the update classes `live`/`replace` the plan prints), ADR-0090 (shared content carries no
  owner — why a generated Secret is not pruned), ADR-0115 §3 (a Kind left out of the hot-field
  table becomes create-only by accident), ADR-0117 (a node's declared region is true while it
  holds data), ADR-0120 D4 (what a `Replace` destroys that no manifest can rebuild), ADR-0123
  (the written Kinds and their translation to Kubernetes), ADR-0067 (storage pools — the
  allowlist a volume names), ADR-0021 (a pull pass is short-lived, never a resident process),
  ADR-0124 (telemetry from a source to a destination).

## Context

Infrastructure as code in this engine stops at the edge of the database. Measured on the
catalog, 2026-12-14: of the Kinds in `crates/contexts/delonix-stack/src/domain/kinds.rs`, none
names a database, and `grep -rn "postgres" crates/contexts/delonix-stack/src/` returns nothing.

So the way to declare a database today is a workload with `image: postgres:17` and a volume.
What the engine knows about that object is an image, a volume, ports and limits. What it
therefore cannot do — not «has not got round to», but *cannot*, because the information is not
in the document:

| the engine cannot | because | what the operator does instead |
|---|---|---|
| plan a parameter change | `shared_buffers` and `work_mem` are both «an env var changed» | edits `postgresql.conf` by hand, or bakes an image |
| converge roles, databases, extensions | they are not fields of anything | an `initdb` script nobody versions, or `psql` by hand |
| say which change needs a restart | there is no classifier for SGBD parameters | finds out in production |
| refuse to destroy the data | a workload's `ReplaceLoss` is `Rebuilt`, and for a container that is true | relies on the operator remembering |
| hand a connection string to a consumer | there is no record to read one from | copies host, port, user and password into a manifest |

The last row is the one that spreads. A password copied into a consumer's manifest is a
password in git, in every reviewer's terminal and in the stack revision history (ADR-0019), and
the copy goes stale the first time the primary moves.

The engine already has every piece needed to fix this, and the proof is a Kind that was built on
exactly this shape: `Bucket` (ADR-0081) provisions an identity on the object gateway and writes
`secret/<name>-s3`; a consumer reads it with `envFrom`. A database is the same shape with a
different protocol — and one extra question the bucket never had to answer, which is what
happens to the bytes on a `Replace`.

A second piece is already in place and named after this exact case. The header of
`kind: Dependency` describes its purpose as «the app knows the DB, the DB does not know the
app». The engine models the *relationship* with a database and does not model the database.

## Decision

A new written Kind, `kind: Database`, with one driver in v1 (`postgres`). It is a composition of
Kinds that already exist — `StoragePool`, `Volume`, `Secret`, `Config`, `Service`, `Bucket`,
`NetworkPolicy` and `Pod` — and introduces **no new dataplane**, which is the same economy that
made `kind: Dependency` cost nothing at the packet level.

The consumer Kind in every example here is `Pod`. ADR-0123 is accepted and decides that it is
the one Kind a person writes for a workload; this ADR does not reopen that.

### D-core: the document

```yaml
apiVersion: data.delonix.io/v1beta1
kind: Database
metadata:
  name: orders
  namespace: shop
  labels:
    app.delonix.io/owner: payments-team
    data.delonix.io/classification: pii          # pii | internal | public — INTERPRETED, see D7
    data.delonix.io/criticality: tier-1
    data.delonix.io/residency: ao-luanda         # checked against the node's region (ADR-0117)
  annotations:
    data.delonix.io/retention: "7y"
spec:
  driver: postgres                                # the only driver in v1
  version: "17"
  backend: engine                                 # engine | kubernetes | external
  mode: cluster                                   # single | cluster | sharded

  storage:
    pool: data                                   # kind: StoragePool (ADR-0067)
    size: 200Gi                                   # grow-only
    wal: { pool: nvme, size: 50Gi }               # WAL on its own device

  locale:
    provider: icu                                 # icu | glibc — see D9
    collation: pt-AO-x-icu
    version: "74.2"

  highAvailability:
    replicas: 2
    synchronous: quorum                           # off | quorum | all
    minSyncReplicas: 1
    failover: manual                              # automatic only on backend: kubernetes
    maxLagBytes: 16Mi

  pooler:
    enabled: true
    mode: transaction                             # session | transaction | statement
    defaultPoolSize: 25
    maxClientConn: 1000

  access:
    defaultPolicy: reject
    tls: required
    rules:
      - { type: hostssl, databases: [orders], roles: [app],     from: pod-cidr,  method: scram-sha-256 }
      - { type: hostssl, databases: [all],     roles: [replica],  from: node-cidr, method: cert }
      - { type: local,   databases: [all],     roles: [postgres], method: peer }

  parameters:
    max_connections: "300"
    shared_buffers: 2GB
    work_mem: 16MB
    wal_level: replica
    max_slot_wal_keep_size: 20GB                  # required when slots are declared
  parametersFrom:
    - configRef: { name: pg-tuning }
    - secretRef: { name: pg-tls }

  databases:
    - name: orders
      owner: app
      encoding: UTF8
      extensions: [pgcrypto, pg_stat_statements]

  roles:
    - name: app
      login: true
      superuser: false
      passwordSecret: orders-app-pw              # kind: Secret
      connectionLimit: 40
      settings:
        statement_timeout: 30s
        idle_in_transaction_session_timeout: 60s
        search_path: app,public
      grants:
        - { database: orders, schema: app, privileges: [usage, select, insert, update, delete] }
      defaultPrivileges:
        - { schema: app, for: tables, privileges: [select, insert, update, delete] }

  maintenanceWindow: { day: sunday, start: "02:00", duration: 2h, timezone: Africa/Luanda }

  backup:
    schedule: "0 2 * * *"
    retention: 14d
    destination: { bucketRef: { name: backups } } # kind: Bucket
    pitr: true
    verify: { schedule: "0 4 * * 0", method: pg_verifybackup+amcheck }
```

`mode: sharded` adds one block and no second Kind:

```yaml
  mode: sharded
  sharding:
    strategy: citus
    coordinator: { replicas: 1 }
    workers: { count: 4, replicas: 1 }
    distributionKey: cliente_id
```

`backend: external` is a reference to a server this engine did not provision — the same shape
`Bucket` already uses for a foreign S3 store, field for field:

```yaml
  backend: external
  external:
    host: db.cliente.ao
    port: 5432
    credentialsSecret: db-cliente
```

### D-core: how a consumer connects

**Not** by interpolation. The only `interpolate` in the engine
(`crates/contexts/delonix-stack/src/domain/interpolate.rs`) is Compose variable expansion over
the process environment and a project `.env`; it does not reference other documents. Adding
cross-document references would introduce an evaluation order where today there is only an
apply order — the row order of the Kind table — and that order is what every gate reads.

Instead the apply hands the connection over as data, splitting it by whether it is secret:

```
config/<name>-db    PGHOST  PGPORT  PGDATABASE  PGSSLMODE  PGHOST_RO
secret/<name>-db    PGUSER  PGPASSWORD  DATABASE_URL  DATABASE_URL_RO  pgpass
```

Three properties of that split, each one measured against the code rather than assumed:

1. **The coordinates are not secret.** Host, port and database name belong in a `kind: Config`,
   whose data is stored in cleartext on purpose; putting them in a `Secret` would route a
   `describe` through the credential vault to read what is already public.
2. **The keys are the ones libpq already reads.** No mapping is needed on the consumer, which
   matters because this engine *refuses* `valueFrom.secretKeyRef` by name — one key into one
   variable has no mapping here — and refuses `envFrom[].prefix` as well.
3. **`pgpass` exists because the file path is fixed.** With the workload's `secretFiles: true`,
   the Secrets named in `envFrom` arrive as files under `/run/secrets/<name>/` on tmpfs instead
   of as environment variables; the engine fixes that path and refuses the Kubernetes shape
   (`volumes[].secret` mounted wherever the author likes) rather than mount somewhere it cannot
   honour. A key holding the `host:port:db:user:password` line lets libpq read the password
   through `PGPASSFILE` and keeps it out of the environment — out of `/proc/<pid>/environ`,
   out of crash dumps, out of log aggregators.

`secretFiles` and `configFiles` are separate booleans on the workload, which is what makes the
useful combination legal: credentials as files, coordinates as environment variables.

```yaml
apiVersion: compute.delonix.io/v1beta1
kind: Pod
metadata: { name: orders-api, namespace: shop }
spec:
  replicas: 3                       # the Deployment shape ADR-0123 decided; its slices are unbuilt
  secretFiles: true
  configFiles: false
  containers:
    - name: api
      image: ghcr.io/ngolacloud/orders:1.4
      envFrom:
        - configRef: { name: orders-db }
        - secretRef: { name: orders-db }
      env:
        - { name: PGPASSFILE, value: /run/secrets/orders-db/pgpass }
---
apiVersion: networking.delonix.io/v1beta1
kind: Dependency
metadata: { name: api-usa-orders, namespace: shop }
spec:
  from: orders-api
  to: [orders]
```

The two endpoints a database serves are not invented fields: they are two `kind: Service`
documents the `Database` owns, `<name>-rw` and `<name>-ro`, which already converge, tear down
and are read back. When `pooler.enabled` is true, `PGHOST` in the generated Config names the
pooler instead of the primary — the point of a declarative connection is that turning the pooler
on changes no consumer document.

**One cost this ADR does not hide:** `Dependency` resolves `from`/`to` to workloads. For
`to: [orders]` to mean a database, `Dependency` must learn this Kind and expand to the primary
*and* its replicas. It is a small change, and it is a change — it appears in the phases below
rather than being promised as free.

### D-core: the row in the Kind table

The table does not compile unless every column is answered, which is the point of it.

| column | value | why |
|---|---|---|
| `plural` / `short` | `databases` / `db` | unambiguous and worth typing |
| `api_version` | `data.delonix.io/v1beta1` | a new group; the column exists per Kind for exactly this |
| `domain` | `Data` (a new variant) | `Storage` is «holds bytes»; a database holds rows and speaks a protocol — **D1** |
| `form` | `Primary` | its own apply, survives the load |
| `in_stack` | `true`, ordered after `Secret`, `Config`, `StoragePool` and `Volume` and before the workload rows | the row order *is* the apply order, and the generated Config and Secret must exist before a consumer's `envFrom` is read |
| `stack_group` | `databases` | |
| `converges` | `true`, per document | `engine` and `kubernetes` converge; `external` stays ensure-present and `not_converged_reason` says so, exactly as a `Secret` that reads `fromEnv` |
| `teardown` | `false` | a manifest that stopped mentioning the database is not an authorisation to delete it — the reasoning and the wording of `Bucket`'s row |
| `namespaced` | `PerDocument` | on `backend: kubernetes` the namespace decides where the operator creates; on `engine` it does not |
| `presence` | `Registry` | a record of its own |
| `replace_loss` | `Always("a database's rows")` | **no `--replace all` authorises destroying a database** (ADR-0120 D4) |

### D-core: the update classes

ADR-0115 §3 is the reason this is part of the decision and not an implementation detail: a Kind
left out of the hot-field table becomes create-only by accident, and nothing notices.

- **`live`** — `roles`, `databases[].extensions`, `grants`, `backup`, `maintenanceWindow`,
  `labels`, `highAvailability.replicas` (adding a standby never touches the primary), `pooler`
  sizing, `access.rules` (a `pg_hba` reload), and the *reload-class* parameters of PostgreSQL
  (`work_mem`, `log_*`, `statement_timeout`, `autovacuum_naptime`).
- **`grow-only`** — `storage.size`, `storage.wal.size`.
- **`replace`**, and therefore refused by `replace_loss` — `driver`, `mode`,
  `sharding.distributionKey`, and the *restart-class* parameters (`shared_buffers`,
  `max_connections`, `wal_level`). A restart-class change is applied **inside
  `maintenanceWindow`** and refused outside it, instead of restarting a primary at 10:00.
- **Refused by name, not classified** — a major `version` change. It is neither a live update
  nor a recreate but a procedure (`pg_upgrade`, or logical replication and a switchover), so the
  refusal names `delonix database upgrade`, in the house pattern of refusing rather than
  silently doing the wrong safe thing.

The plan is the deliverable for a DBA, and no infrastructure-as-code tool prints this today:

```
Database/orders
  parameters.work_mem        16MB → 32MB    live     (reload, same PID)
  parameters.shared_buffers  2GB  → 4GB     replace  (primary restart — maintenance window)
  roles[+] reader                          live
  databases[0].extensions[+] pg_stat_statements   live
  version                    17 → 18        REFUSED  (use: delonix database upgrade)
```

### D-core: `metadata` is not inert

Two labels are interpreted rather than stored. `data.delonix.io/residency` is checked against
the node's declared region, which ADR-0117 already holds to be true only while the node holds
data — a database is the clearest case of a node holding data. `data.delonix.io/classification:
pii` *requires* `access.tls: required`, `backup` encryption and `roles[].superuser: false`, and
the apply is refused when they are absent (**D7** asks whether it refuses or warns). Everything
else under `labels`/`annotations` stays uninterpreted, like the rest of the engine's metadata,
with the existing named exceptions (`delonix.io/ignore-fields`, and the reconcile annotations
the engine writes itself).

### D-core: what this Kind never does

- **Schema DDL — tables, columns, indexes, migrations.** That belongs to the application and
  runs as a `kind: Job`. The reason is not taste: a declarative table gives the engine the power
  to `DROP COLUMN`, which destroys data no manifest can rebuild — the exact thing this Kind's
  `replace_loss` exists to forbid. The Kind owns roles, databases, extensions, parameters,
  authentication and topology; never rows and columns.
- **Per-table tuning** (`ALTER TABLE … SET (autovacuum_*)`) — same boundary. Instance-level
  autovacuum defaults are in `parameters`; per-table settings are the application's.
- **Automatic failover inside the engine.** Electing a leader requires a resident watchdog, and
  this engine reconciles with short-lived passes and no resident process (ADR-0021). So
  `failover: automatic` is accepted **only** on `backend: kubernetes`, where an operator holds
  the watchdog, and is refused by name on `backend: engine`, which offers synchronous replicas
  and an explicit `delonix database promote`. Accepting a flag that never fires would be the
  silent failure the guardrails forbid.

### D-core: documentation names only the successor

Documentation, examples and templates name only the Kind a reader should write: the successor,
never the spelling it replaced — in guides, in `examples/`, in generated pages and in new ADRs.
The authority for «which one» is the Kind table for a spelling already retired there, and the
accepted decision for one on its way (ADR-0123 is the live case: it decides that the workload a
person writes is `Pod`, and its slices are not built yet). Accepted ADRs are never rewritten,
so the historical records keep their original spellings and are the only place an older name
survives.

Measured on this tree, 2026-12-14, and the measurement is the reason this is a convention and
not a sweep. A plain count of the retired spellings reads **208 occurrences in 73 files**, and
almost all of it has to stay:

| occurrences | files | what it is |
|---|---|---|
| 80 | 19 | generated (`docs/*.html`, the search indexes) — tracks `gen.py` and the table, never hand-edited |
| 79 | 28 | the dated record (`docs/releases/`, `docs/RELEASES.md`) and the generated JSON schema, which must keep listing every spelling the engine still LOADS |
| 30 | 10 | Kubernetes' own `kind: Ingress` in the Helm charts the templates ship (`networking.k8s.io/v1`) — a different Kind that shares a word |
| 19 | 16 | contrast and migration notes: «NOT `kind: NetworkZone` — it is `kind: Network` with `spec.provider`» |
| **0** | **0** | a document DECLARING a retired Kind |

So nothing teaches a retired Kind today, and the 19 notes are the only sentence a reader holding
an old manifest has. Deleting them would not apply the rule, it would delete the migration
guidance. What the rule needs is therefore a floor, not a rewrite: a gate counting declarations,
whose baseline is zero and whose list of retired spellings is read off the Kind table rather
than copied.

## Open decisions — the owner's

- **D1 — a new `Domain::Data`, or reuse `Domain::Storage`?** Recommended: the new variant.
  `Storage` means «holds bytes»; merging a volume and a database spoils the column `get` prints.
- **D2 — which backend first?** Recommended `engine`, so the Kind is proved without depending on
  a third-party operator, with `kubernetes` second.
- **D3 — failover.** Recommended as written above: manual on `engine`, `automatic` accepted only
  on `kubernetes`, refused by name elsewhere.
- **D4 — the generated names** when more than one logical database is declared:
  `secret/<name>-db` for the primary one and `secret/<name>-db-<database>` for the others, or
  one rule only, always `-db-<database>`.
- **D5 — `kind: Database` holding `spec.databases[]`** puts the same word at two levels. The
  alternative is one Kind for the server and one for the database, as the Kubernetes operators
  split it. This repo has already refused a name for colliding (`Environment` is not called
  `Deployment` because Kubernetes owns that word), so the question is a real one.
- **D6 — `mode: sharded` in v1, or after `single` and `cluster` are proved?** Recommended: the
  field is specified here, built last.
- **D7 — interpreted labels** (`classification`, `residency`): refuse the apply, or warn?
  Recommended: refuse, because a warning about where personal data lives is a warning nobody
  reads twice.
- **D8 — the pooler inside this Kind** (so `PGHOST` can name it) or a Kind of its own?
  Recommended: inside. Outside, the consumer has to know which endpoint to write, and the
  copy-paste this ADR removes comes straight back.
- **D9 — `provider: icu` by default instead of glibc.** This one is ours, not PostgreSQL's: we
  build our own base images, so we move the C library. When glibc's collation version changes
  under a database, text index ordering is silently wrong — wrong results from `=` on
  `varchar`, unique keys accepting duplicates. With `icu` the version is pinned in the document
  and a plan that would move it is refused until a `REINDEX` is planned.
- **D10 — `roles[].superuser: true`:** refused always, or only under `classification: pii`?
- **D11 — `restoreFrom`** (restore to a point in time, and forking production into staging) in
  v1, and if so, whether its `anonymize` list is in scope at all — it is the one field that
  touches columns, and it touches them only in the copy.
- **D12 — two generated objects** (a `Config` for the coordinates and a `Secret` for the
  credentials), confirming the split above, or one `Secret` holding everything.

## Phases

| phase | content | gate |
|---|---|---|
| F1 | this ADR accepted with D1–D12 answered | — |
| F2 | the table row, the update classes, the schema, the `pt.po` catalog, `cli_baseline.tsv` and the four records a new CLI leaf needs | the Kind-table tests; the catalog coverage gate |
| F3 | `backend: external`: the generated Config and Secret, the two Services, `Dependency` learning the Kind | a consumer reaches a foreign server with no credential written in its own document |
| F4 | `backend: engine`, `mode: single`: roles, databases, extensions, grants, `access`, `locale`, `pooler`, and `parameters` with the reload/restart classifier | `plan` prints the three classes and refuses the fourth |
| F5 | `mode: cluster`: replicas, synchronous commit, lag, `promote`/`switchover`, `maintenanceWindow` enforcement | a measured promotion with zero lost transactions under `synchronous: quorum` |
| F6 | `backup` with its `Bucket` destination, `verify`, `restoreFrom` | a restore that is verified by the engine, not by the operator |
| F7 | `backend: kubernetes` (operator-backed, `failover: automatic`), then `mode: sharded` | — |

`access`, `locale` and `pooler` are in F4 and not later on purpose: each one changes what the
generated Config contains, and that cannot change afterwards without breaking the manifests of
everyone already consuming it.

## Consequences

- A database stops being a container with a volume and becomes a resource with a plan, a record,
  a drift report and a refusal to be destroyed by a manifest that changed its mind.
- A connection string has exactly one source. A consumer names the resource, never the address.
- The repo gains a new API group (`data.delonix.io`) and, with D1, a new domain in a shared
  enum — the one change here that every Kind sees.
- The engine takes on an opinion about PostgreSQL versions, collation providers and parameter
  classes. That opinion is data (tables, per driver), so a second driver does not rewrite the
  Kind; but it is maintenance this repo did not have before, and it is the honest price of the
  plan output above.
