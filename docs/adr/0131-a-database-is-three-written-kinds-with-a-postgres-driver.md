# ADR-0131: A database is three written Kinds — `DatabaseServer`, `Database` and `DatabasePooler`, `driver: postgres`, credentials handed over as a generated Config and Secret

- **Status:** Accepted (2026-12-14, by the owner) — nothing built. Of the twelve decisions that
  are the owner's, **all twelve are answered** (2026-12-14) and written into the decision below.
  **D5** and **D8** split the resource into three Kinds, so the shape here is not the shape this
  ADR was first proposed with. **D3** rests on the watchdog of ADR-0132, written and accepted the
  same day: see «the watchdog this ADR does not grant itself».
- **Date:** 2026-12-14
- **Corrected:** 2026-12-14, after acceptance — `sharding.workers.count` was named in no update
  class, and by ADR-0115 §3 a field left out of the table falls to `Replace`. Growing the shard
  count was therefore classified as destroying the server. It is `grow-only`; see the classes
  below. Nothing else changed.
- **Number:** proposed as 0130 and renumbered to 0131 on 2026-12-14, because PR #1431 had taken
  0130 first; the two were written in parallel branches, which is the collision the number gate
  exists for.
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

Three written Kinds, with one driver in v1 (`postgres`):

- **`kind: DatabaseServer`** — the service: version, topology, storage, parameters,
  authentication, roles, maintenance window and backups.
- **`kind: Database`** — the logical database an application consumes, and the only one of the
  three that most people write more than once.
- **`kind: DatabasePooler`** — connection pooling, which may front more than one server
  (**D8**).

They are a composition of Kinds that already exist — `StoragePool`, `Volume`, `Secret`,
`Config`, `Service`, `Bucket`, `NetworkPolicy` and `Pod` — and introduce **no new dataplane**,
which is the same economy that made `kind: Dependency` cost nothing at the packet level.

The split is the owner's decision (**D5**, with the names in **D5a**, and **D8** for the
pooler). It costs two documents in the common case of one application with one database, and a
third when pooling is wanted; it buys three things: the word
`Database` means to a reader what it means in every operator and every managed service; a team
can be given its own database without being given the server's `parameters`; and the generated
credentials have an obvious owner, because each `Database` document generates exactly one pair.

The consumer Kind in every example here is `Pod`. ADR-0123 is accepted and decides that it is
the one Kind a person writes for a workload; this ADR does not reopen that.

### D-core: the server

```yaml
apiVersion: data.delonix.io/v1beta1
kind: DatabaseServer
metadata:
  name: shop-pg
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
    pool: data                                    # kind: StoragePool (ADR-0067)
    size: 200Gi                                   # grow-only
    wal: { pool: nvme, size: 50Gi }               # WAL on its own device

  defaultLocale:                                  # what a Database inherits when it names none
    provider: icu                                 # icu | glibc — see D9
    collation: pt-AO-x-icu
    version: "74.2"

  highAvailability:
    replicas: 2
    synchronous: quorum                           # off | quorum | all
    minSyncReplicas: 1
    failover: manual                              # automatic only on backend: kubernetes
    maxLagBytes: 16Mi

  access:
    defaultPolicy: reject
    tls: required
    rules:
      - { type: hostssl, databases: [orders], roles: [app],      from: pod-cidr,  method: scram-sha-256 }
      - { type: hostssl, databases: [all],    roles: [replica],  from: node-cidr, method: cert }
      - { type: local,   databases: [all],    roles: [postgres], method: peer }

  parameters:
    max_connections: "300"
    shared_buffers: 2GB
    work_mem: 16MB
    wal_level: replica
    max_slot_wal_keep_size: 20GB                  # required when slots are declared
  parametersFrom:
    - configRef: { name: pg-tuning }
    - secretRef: { name: pg-tls }

  roles:                                          # a role is a cluster object — D5b
    - name: app
      login: true
      superuser: false
      passwordSecret: shop-pg-app-pw              # kind: Secret
      connectionLimit: 40
      settings:
        statement_timeout: 30s
        idle_in_transaction_session_timeout: 60s
        search_path: app,public

  maintenanceWindow: { day: sunday, start: "02:00", duration: 2h, timezone: Africa/Luanda }

  backup:
    schedule: "0 2 * * *"
    retention: 14d
    destination: { bucketRef: { name: backups } } # kind: Bucket
    pitr: true
    verify: { schedule: "0 4 * * 0", method: pg_verifybackup+amcheck }

  restoreFrom:                                    # D11 — in v1; no `anonymize` field
    source: { serverRef: { name: shop-pg } }      # or a bucketRef, to restore in place
    pointInTime: "2026-12-13T22:11:35Z"
```

`restoreFrom` is how a point-in-time restore and a staging fork are declared rather than
performed by hand. It carries **no `anonymize` list** (**D11**): that would be the one field in
this ADR that names columns, and naming columns is the boundary the rest of it refuses — even
in a copy. Cloning production into a less protected environment stays a decision a person makes
with the data they hold, not a field that makes it look handled.

`mode: sharded` adds one block and no third Kind:

```yaml
  mode: sharded
  sharding:
    strategy: citus
    coordinator: { replicas: 1 }
    workers: { count: 4, replicas: 1 }
    distributionKey: customer_id
```

`backend: external` is a reference to a server this engine did not provision — the same shape
`Bucket` already uses for a foreign S3 store, field for field:

```yaml
  backend: external
  external:
    host: db.customer.ao
    port: 5432
    credentialsSecret: db-customer
```

### D-core: the database

```yaml
apiVersion: data.delonix.io/v1beta1
kind: Database
metadata:
  name: orders
  namespace: shop
spec:
  serverRef: { name: shop-pg }                    # same namespace unless it says otherwise
  dbName: orders                                  # defaults to metadata.name
  owner: app                                      # a role the server declares — D5b
  encoding: UTF8
  locale:                                         # per database, because PostgreSQL makes it so
    provider: icu
    collation: pt-AO-x-icu
    version: "74.2"
  extensions: [pgcrypto, pg_stat_statements]
  grants:                                         # a privilege is per database — D5b
    - { role: app,    schema: app, privileges: [usage, select, insert, update, delete] }
    - { role: reader, schema: app, privileges: [usage, select] }
  defaultPrivileges:
    - { role: app, schema: app, for: tables, privileges: [select, insert, update, delete] }
```

Two field placements in that document are PostgreSQL's doing rather than ours, and the ADR
records the reason so a later reader does not «tidy» them upward into the server:

- **`locale` is per database.** Collation and ctype are fixed by `CREATE DATABASE` and cannot be
  changed afterwards without recreating the database or reindexing every text index. The server
  carries `defaultLocale` for databases that name none; a `Database` that names its own is the
  one that survives a server whose default later moves.
- **`owner` names a role the server declares, and is not a role definition.** A role is a
  cluster-wide object in PostgreSQL: two databases that each defined `app` with a different
  password would be two documents fighting over one object, and one of them would have to lose
  silently. So roles exist once, on the server (**D5b**), and the database says which of them
  owns it and what each may do inside it.

### D-core: the pooler

**D8** makes pooling a Kind of its own, so that one pooler can front more than one server — the
way it is deployed once a fleet is real:

```yaml
apiVersion: data.delonix.io/v1beta1
kind: DatabasePooler
metadata:
  name: shop-pool
  namespace: shop
spec:
  mode: transaction                               # session | transaction | statement
  defaultPoolSize: 25
  maxClientConn: 1000
  upstreams:
    - serverRef: { name: shop-pg }
    - serverRef: { name: catalog-pg }
```

That choice costs the thing the pooler-inside-the-server would have given for free: with the
pooler outside, something has to decide whether a consumer's `PGHOST` names the primary or the
pooler. **It is the `Database` that decides, never the consumer:**

```yaml
spec:
  serverRef: { name: shop-pg }
  via: { poolerRef: { name: shop-pool } }         # omit it and PGHOST names the primary
```

Two consequences worth stating, because both are the kind of thing that is discovered in
production otherwise:

- **The consumer's document still never changes.** Pooling is turned on by editing the
  `Database`, and the generated `config/<name>-db` points wherever that says. The `Pod` reads
  the same Config under the same name either way, which is the promise this ADR is built on.
- **A pooler does not capture traffic by appearing.** A `DatabasePooler` that lists a server as
  an upstream changes nothing until a `Database` names it in `via`. The alternative — every
  consumer silently moving onto a pooler the moment one is created — is precisely the silent
  action this engine refuses elsewhere, and it would move the connections of databases whose
  owners never asked.

`mode` is the one field here that behaves unlike the rest of this ADR: changing it restarts
pgbouncer and drops open connections, but it rebuilds completely and destroys no rows. So
`DatabasePooler` is the only one of the three Kinds whose `replace_loss` is `Rebuilt`.

### D-core: how a consumer connects

**Not** by interpolation. The only `interpolate` in the engine
(`crates/contexts/delonix-stack/src/domain/interpolate.rs`) is Compose variable expansion over
the process environment and a project `.env`; it does not reference other documents. Adding
cross-document references would introduce an evaluation order where today there is only an
apply order — the row order of the Kind table — and that order is what every gate reads.

Instead the apply hands the connection over as data, splitting it by whether it is secret
(**D12**):

```
config/<name>-db    PGHOST  PGPORT  PGDATABASE  PGSSLMODE  PGHOST_RO
secret/<name>-db    PGUSER  PGPASSWORD  DATABASE_URL  DATABASE_URL_RO  pgpass
```

`<name>` is the `Database` document's own name, and the pair carries the credentials of the role
in `spec.owner`. A role that holds grants but does not own the database gets its own pair,
`config/<name>-db-<role>` and `secret/<name>-db-<role>` — so `reader` above is handed over
without ever being handed the owner's password. **This answers D4**, which asked how the
generated names avoid privileging a «first» database: with one `Database` per document there is
no first, and the only remaining axis is the role.

Three properties of the split, each one measured against the code rather than assumed:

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
metadata: { name: api-uses-orders, namespace: shop }
spec:
  from: orders-api
  to: [orders]
```

The two endpoints a database serves are not invented fields: they are two `kind: Service`
documents the `DatabaseServer` owns, `<server>-rw` and `<server>-ro`, which already converge,
tear down and are read back. When the `Database` names a pooler in `spec.via`, `PGHOST` in the
generated Config names that pooler's Service instead of the primary — the point of a declarative
connection is that turning pooling on changes no consumer document.

**One cost this ADR does not hide:** `Dependency` resolves `from`/`to` to workloads. For
`to: [orders]` to mean a database, `Dependency` must learn both Kinds: resolve the `Database` to
its server, then expand to the primary *and* its replicas, or to the pooler when it is on. It is
a small change, and it is a change — it appears in the phases below rather than being promised
as free.

### D-core: the three rows in the Kind table

The table does not compile unless every column is answered, which is the point of it.

| column | `DatabaseServer` | `DatabasePooler` | `Database` |
|---|---|---|---|
| `plural` / `short` | `databaseservers` / `dbserver` | `databasepoolers` / `dbpool` | `databases` / `db` |
| `api_version` | `data.delonix.io/v1beta1` | `data.delonix.io/v1beta1` | `data.delonix.io/v1beta1` |
| `domain` | `Data` (a new variant — **D1**) | `Data` | `Data` |
| `form` | `Primary` | `Primary` | `Primary` |
| `in_stack` | `true`, after `Secret`, `Config`, `StoragePool` and `Volume` | `true`, after `DatabaseServer` | `true`, after `DatabasePooler` and before the workload rows |
| `stack_group` | `databases` | `databases` | `databases` |
| `converges` | `true`, per document | `true`, per document | `true`, per document |
| `teardown` | `false` | `true` | `false` |
| `namespaced` | `PerDocument` | `PerDocument` | `PerDocument` |
| `presence` | `Registry` | `Registry` | `Registry` |
| `replace_loss` | `Always("a database server and every database on it")` | `Rebuilt` | `Always("a database's rows")` |

The row order *is* the apply order, and it is why the three sit in this sequence: a `Database`
may name a pooler in `spec.via`, so the pooler must exist before the Config that points at it is
generated, and all three must precede the workloads, whose `envFrom` reads that Config.
`domain: Data` is **D1**: `Storage` means «holds bytes», and merging a volume with a database
would spoil the column `get` prints.

`teardown: false` on the server and the database carries the same reasoning as `Bucket`'s row —
a manifest that stopped mentioning the database is not an authorisation to delete it. The pooler
is the exception in this column as it is in `replace_loss`: it holds no data, so a manifest that
stops mentioning it may take it down, and a `Database` still naming it in `via` keeps it alive
by reference. On `backend: external` the server stays ensure-present, and
`not_converged_reason` says so, exactly as a `Secret` that reads `fromEnv`.

### D-core: the update classes

ADR-0115 §3 is the reason this is part of the decision and not an implementation detail: a Kind
left out of the hot-field table becomes create-only by accident, and nothing notices. Three
Kinds mean three entries, and the two added by D5 and D8 are the ones that would have been
forgotten.

On `DatabaseServer`:

- **`live`** — `roles`, `backup`, `maintenanceWindow`, `labels`, `highAvailability.replicas`
  (adding a standby never touches the primary), `access.rules` (a `pg_hba` reload), and the
  *reload-class* parameters of PostgreSQL (`work_mem`, `log_*`, `statement_timeout`,
  `autovacuum_naptime`).
- **`grow-only`** — `storage.size`, `storage.wal.size`, `sharding.workers.count`. Adding a
  worker is a rebalance, not a recreate: the new worker joins empty and the coordinator moves
  shards onto it, which is why it is applied **inside `maintenanceWindow`** and refused outside
  it, like a restart-class parameter. **Lowering** the count is refused by name — it moves data
  off a worker before the worker goes away, and a field edit is not where that belongs.
- **`replace`**, and therefore refused by `replace_loss` — `driver`, `mode`,
  `sharding.distributionKey`, and the *restart-class* parameters (`shared_buffers`,
  `max_connections`, `wal_level`). A restart-class change is applied **inside
  `maintenanceWindow`** and refused outside it, instead of restarting a primary at 10:00.
- **Refused by name, not classified** — a major `version` change. It is neither a live update
  nor a recreate but a procedure (`pg_upgrade`, or logical replication and a switchover), so the
  refusal names `delonix database upgrade`, in the house pattern of refusing rather than
  silently doing the wrong safe thing.

On `Database`:

- **`live`** — `extensions`, `grants`, `defaultPrivileges`, `owner`, `labels`.
- **`replace`**, and therefore refused — `dbName`, `encoding`, `locale`. These are fixed by
  `CREATE DATABASE`; a `locale` change is refused by name with the reindex it would require,
  rather than being applied as if it were free.
- **Refused by name** — `serverRef`. Moving a database to another server is a migration with a
  dump, a restore and a cutover, not a field edit. `via.poolerRef` is **not** in this class: it
  is `live`, because moving between the primary and a pooler changes an address and no data.

On `DatabasePooler`:

- **`live`** — `defaultPoolSize`, `maxClientConn`, `upstreams`, `labels`.
- **`replace`** — `mode`. It restarts pgbouncer and drops open connections, which is why it is
  not `live`; but it rebuilds whole and destroys nothing, which is why its `replace_loss` is
  `Rebuilt` and `--replace` is not refused on it.

The plan is the deliverable for a DBA, and no infrastructure-as-code tool prints this today:

```
DatabaseServer/shop-pg
  parameters.work_mem        16MB → 32MB    live     (reload, same PID)
  parameters.shared_buffers  2GB  → 4GB     replace  (primary restart — maintenance window)
  roles[+] reader                           live
  version                    17 → 18        REFUSED  (use: delonix database upgrade)
DatabasePooler/shop-pool
  defaultPoolSize            25   → 50      live
  mode                       session → transaction   replace  (pgbouncer restart, no rows lost)
Database/orders
  extensions[+] pg_stat_statements          live
  grants[+] reader on schema app            live
  via.poolerRef[+] shop-pool                live     (PGHOST moves to the pooler)
  locale.collation  pt-AO-x-icu → en-US     REFUSED  (recreate + REINDEX; see ADR-0131 D9)
```

### D-core: `metadata` is not inert

Two labels are interpreted rather than stored, on the server and inherited by its databases.
`data.delonix.io/residency` is checked against the node's declared region, which ADR-0117
already holds to be true only while the node holds data — a database is the clearest case of a
node holding data. `data.delonix.io/classification: pii` *requires* `access.tls: required`,
`backup` encryption and `roles[].superuser: false`, and the apply is **refused** when they are
absent (**D7**: refused, not warned — a warning about where personal data lives is a warning
nobody reads twice). Everything else under `labels`/`annotations`
stays uninterpreted, like the rest of the engine's metadata, with the existing named exceptions
(`delonix.io/ignore-fields`, and the reconcile annotations the engine writes itself).

### D-core: the watchdog this ADR does not grant itself

**D3** decides that `failover: automatic` is to work on `backend: engine`, not only under a
Kubernetes operator. Electing a leader means noticing a primary has gone within seconds, and
this engine reconciles with short-lived passes that leave nothing running between fires
(ADR-0021).

Read exactly, ADR-0021 does not forbid that. It quotes the guardrail in `AGENTS.md` — «a
resident process needs its own ADR with the evidence of what the timer did not resolve» — and
takes the timer path for itself, putting `watch` mode out of its own scope on the grounds that
nobody had produced that evidence. So D3 does not contradict ADR-0021 and does not supersede it;
it triggers the clause ADR-0021 pointed at.

Therefore this ADR does not grant the watchdog. That is **ADR-0132**, written the same day and
proposed separately, which carries the evidence and answers the questions below; this section
records what it had to carry, which is a database's answer to the question nobody had the
evidence for:

- what the timer cannot resolve: a 30-second pass cannot promote a standby inside a failover
  budget measured in seconds, and lengthening the pass is not an option for anything else;
- fencing: how the old primary is kept from accepting writes after promotion, which is the
  failure that loses data rather than availability;
- quorum: a single watchdog deciding a primary is dead is a watchdog that splits the brain the
  first time its own network blinks;
- what happens to every other Kind while a resident process exists on the host, which is the
  part the guardrail is really protecting.

Until ADR-0132 is accepted and built, `failover: automatic` on `backend: engine` is refused by
name, with the refusal naming it rather than pretending the field is unsupported. ADR-0132 also
adds two fields to the block below, `highAvailability.witness` and `failoverBudget`, which is
why it and not this ADR owns their shape.
**F5 below is blocked on it**, and is the only phase that is blocked on something outside this
ADR.

### D-core: what these Kinds never do

- **Schema DDL — tables, columns, indexes, migrations.** That belongs to the application and
  runs as a `kind: Job`. The reason is not taste: a declarative table gives the engine the power
  to `DROP COLUMN`, which destroys data no manifest can rebuild — the exact thing `replace_loss`
  exists to forbid. These Kinds own roles, databases, extensions, parameters, authentication and
  topology; never rows and columns. This is also why the second Kind is `Database` and not
  `Schema`: the word would promise what it never does.
- **Per-table tuning** (`ALTER TABLE … SET (autovacuum_*)`) — same boundary. Instance-level
  autovacuum defaults are in `parameters`; per-table settings are the application's.
- **Elect a leader with no watchdog.** `failover: automatic` is accepted on `backend:
  kubernetes`, where an operator holds the watchdog, and — by **D3** — on `backend: engine` too,
  once the engine has a watchdog of its own. Until that exists it is refused by name on
  `engine`, which offers synchronous replicas and an explicit `delonix database promote`:
  accepting a flag that never fires would be the silent failure the guardrails forbid. What this
  Kind never does is *imply* the watchdog; see the next section.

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

## Decisions the owner has answered

Answered 2026-12-14, and written into the decision above:

- **D1 — a new `Domain::Data`.** Not `Storage`, which means «holds bytes».
- **D2 — `backend: engine` first**, `kubernetes` second. The Kind is proved without depending on
  a third-party operator.
- **D4 — the generated names** follow from D5: one pair per `Database` document, named after it,
  carrying `spec.owner`'s credentials, and one extra pair per role that holds grants without
  owning the database.
- **D5 — two Kinds**, server and database, as the Kubernetes operators split it; **D5a** names
  them `DatabaseServer` and `Database`. `Cluster` was refused because that word already means
  Kubernetes inside this engine, and `Schema` because the Kind never runs schema DDL.
- **D5b — a role is declared on the server, a privilege on the database**, following PostgreSQL:
  the role is a cluster object, the privilege is per database.
- **D7 — an unmet `classification: pii` refuses the apply**, it does not warn.
- **D8 — the pooler is a Kind of its own**, `DatabasePooler`, able to front several servers. The
  question it forces — who decides that `PGHOST` names the pooler — is answered by the
  `Database`, in `spec.via`, so that no consumer document changes and no pooler captures traffic
  merely by existing.
- **D9 — `provider: icu` by default.** The collation version is pinned in the document and a
  plan that would move it is refused until a `REINDEX` is planned. This matters because we build
  the base images: a glibc whose collation version moves under a database corrupts text index
  ordering in silence.
- **D10 — `roles[].superuser: true` is refused only under `classification: pii`.** Refusing it
  everywhere would push people to create the role by hand, outside the engine, where drift
  cannot see it at all.
- **D3 — `failover: automatic` is to work on `backend: engine` as well**, with a watchdog of
  the engine's own. That watchdog is **ADR-0132**, which carries the evidence `AGENTS.md` asks
  for; until it is built the field is refused by name on `engine`. See «the watchdog this ADR
  does not grant itself».
- **D6 — `mode: sharded` is specified here and built last** (F7), after `single` and `cluster`
  are proved. The shape is fixed now, while nobody is writing these documents yet.
- **D11 — `restoreFrom` is in v1**, with no `anonymize` list.
- **D12 — two generated objects**, a `Config` for the coordinates and a `Secret` for the
  credentials.

## Phases

| phase | content | gate |
|---|---|---|
| F1 | this ADR accepted with D1–D12 answered | — |
| F2 | the **three** table rows, the update classes for all three, the schema, the `pt.po` catalog, `cli_baseline.tsv` and the four records a new CLI leaf needs | the Kind-table tests; the catalog coverage gate |
| F3 | `backend: external`: the generated Config and Secret, the two Services, `Dependency` learning both Kinds | a consumer reaches a foreign server with no credential written in its own document |
| F4 | `backend: engine`, `mode: single`: `DatabaseServer` roles, `access`, `defaultLocale` and `parameters` with the reload/restart classifier; `Database` with its `dbName`, `owner`, `locale`, `extensions` and `grants`; `DatabasePooler` and the `via` that points at it | `plan` prints the three classes and refuses the fourth |
| F5 | `mode: cluster`: replicas, synchronous commit, lag, `promote`/`switchover`, `maintenanceWindow` enforcement. `failover: automatic` on `engine` is **blocked on ADR-0132** (D3) and ships after it | a measured promotion with zero lost transactions under `synchronous: quorum` |
| F6 | `backup` with its `Bucket` destination, `verify`, and `restoreFrom` with point-in-time and staging fork (D11, no `anonymize`) | a restore that is verified by the engine, not by the operator |
| F7 | `backend: kubernetes` (operator-backed, `failover: automatic`), then `mode: sharded` | — |

`access`, `defaultLocale` and the pooler are in F4 and not later on purpose: each one changes
what the generated Config contains, and that cannot change afterwards without breaking the
manifests of everyone already consuming it. `via` ships with the pooler for the same reason —
shipping the pooler without it would mean a pooler nothing can point at.

F2 carries all three rows and all three hot-field entries in one slice on purpose. Splitting
them would leave a Kind in the tree for a while with no entry in the hot-field table, which
ADR-0115 §3 says is exactly how a Kind becomes create-only without anyone noticing.

## Consequences

- A database stops being a container with a volume and becomes a resource with a plan, a record,
  a drift report and a refusal to be destroyed by a manifest that changed its mind.
- A connection string has exactly one source. A consumer names the resource, never the address.
- The repo gains a new API group (`data.delonix.io`), three Kinds in it, and with D1 a new
  domain in a shared enum — the one change here that every Kind sees.
- D5 and D8 cost a reader up to three documents where one would have done, and cost this repo
  three rows, three hot-field entries and three schemas. What they buy is that `Database` means
  what it means everywhere else, that a team can hold a database without holding the server, and
  that one pooler can front a fleet instead of one per server.
- D3 puts a resident watchdog on the roadmap, which is the largest thing this ADR touches and
  the one it does not decide: it is ADR-0132, with the evidence `AGENTS.md` requires. This ADR's
  contribution was to state precisely what that evidence had to answer.
- The engine takes on an opinion about PostgreSQL versions, collation providers and parameter
  classes. That opinion is data (tables, per driver), so a second driver does not rewrite the
  Kind; but it is maintenance this repo did not have before, and it is the honest price of the
  plan output above.
