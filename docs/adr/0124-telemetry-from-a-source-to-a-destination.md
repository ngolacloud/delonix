# ADR-0124: Telemetry from a source to a destination — one collector the engine runs, destinations named by kind, the app born wired

- **Status:** **Accepted** (2026-12-18, by the owner); **phases 1 to 5 are built** (closed
  2026-12-19, status corrected 2026-12-21). Both of the owner's decisions were made on the day it
  was accepted, each with its evidence: **D1**, the new `kind: Telemetry` (see D1), and **D7**,
  Graylog behind `--with graylog` and out of the default stack, decided with phase 1's measured
  figure in hand (see D7). What each phase was accepted on is in the Phases table.
  **Still open, each of them said by the engine or by this document rather than dropped:**
  - **D3's sources `cluster` and `vms`**: the document accepts the two fields and the renderer
    refuses them by name («is not collected yet»), so neither can collect nothing in silence.
  - **D3's workload metrics port**: no Kind can carry it, and which one should is a catalog
    decision (see D3).
  - **D5's read-back beyond Loki and Prometheus**: for the other destination kinds `probe` accounts
    for the canary leaving and says `no read-back measured for this destination kind yet`. Graylog
    and Tempo gave the canary back by hand in phase 1, not through the command.
  - **`stack up --with graylog` with Grafana in the default stack**: the six services together have
    not been started live (see phase 5).
- **Date:** 2026-12-10
- **Deciders:** Walter Angolar
- **Relates to:** ADR-0040 P3 (the engine's own observability: `delonix-telemetry`, OTLP spans,
  the Prometheus metrics the servers share), ADR-0061 D6 (what an `init` template promises about
  observability), ADR-0048 (service names under `delonix.internal`), ADR-0086 (the Kind catalog
  and its six groups).

## Context

Every piece needed to see an application's metrics, logs and traces already exists in the
engine, and none of them is connected to a place a team actually looks at.

Measured on `develop` and on the installed `delonix 4790c38b9`, 2026-12-10:

| what exists | where | what it is missing |
|---|---|---|
| The engine's own Prometheus metrics: 175 series, CPU and memory per container | `delonix serve api` → `/metrics` (unix socket or TCP) | nothing scrapes it unless someone writes a Prometheus config by hand |
| OTLP spans of the engine itself | `crates/adapters/delonix-telemetry` | an endpoint; nothing receives them by default |
| Apps that export OTLP/HTTP traces and metrics when `OTEL_EXPORTER_OTLP_ENDPOINT` is set | the `init` templates (ADR-0061 D6); `fastapi` measured: the same `trace_id` in the app log and in a collector, `http.server.*` metrics every 5 s | **closed** (2026-12-19): the variable is set by every generated `compose.yaml` and chart, and `rust` now exports its spans |
| A collector config in every template | `deploy/otel-collector.yaml` | its only exporter is `debug`: it prints to its own log |
| Container stdout/stderr | the log shim: a file per container (`json`, `cri`), or `journald`/`syslog` via `--log-driver` | no way to ship it to Loki, Graylog or Elasticsearch |
| A VM's host metrics | `vm image build --node-exporter` / `node_exporter:` in `vm.yaml` | nothing scrapes it |

Today, to watch the `gdg-arvore` demo in Grafana, a person has to: run a collector, write its
receivers, processors, exporters and pipelines; write a Prometheus scrape config for the engine
and for each app; find the container log files and add a file receiver per path; learn that the
collector-contrib `0.161.0` has **no** Loki exporter and **no** GELF exporter (measured with
`otelcol-contrib components`: 108 receivers, 48 exporters, neither of those two), so both are
reached over OTLP instead — and that it takes Graylog **7.2** for the OTLP/HTTP leg to exist at
all (D4); and finally set `OTEL_EXPORTER_OTLP_ENDPOINT` in every app.
Each of these is a configuration nobody on the team wants to own, and none of them says whether
data is arriving.

What a team wants to write is two things: **where the data comes from, and where it goes.**

## Decision

### D1. One document says *from* and *to* (owner's decision: its form)

```yaml
apiVersion: core.delonix.io/v1beta1
kind: Telemetry
metadata: { name: observabilidade }
spec:
  from:
    stack: gdg-arvore              # or: workloads by label, a cluster, VMs, `engine: true`
  to:
    - prometheus: http://prometheus:9090
    - loki: http://loki:3100
    - graylog: graylog:4317
    - otlp: https://otlp.example.com:4317   # anything that speaks OTLP: Tempo, Jaeger, a vendor
```

Each destination is named by its **kind**, with a URL and, when it needs one, a credential
reference (`secretRef`, the same shape as the rest of the catalog). The signals each kind receives
have a default (Prometheus: metrics; Loki and Graylog: logs; OTLP: all three) and an override
(`signals: [logs]`).

The CLI writes the same document, for the one-line case:

```sh
delonix telemetry send --from gdg-arvore --to loki=http://loki:3100 --to prometheus=http://prometheus:9090
```

**Built on 2026-12-19, and the line above is literally what it emits** — measured, not
transcribed. Three decisions it made, each with its reason:

- **It writes AND serves.** `send` is a verb about telemetry leaving, not about generating
  YAML; `--dry-run` prints the document and changes nothing. Printing always, the way
  `pipeline import` does, would have left the shortcut shortening nothing: the person would
  still redirect to a file and run `up` by hand.
- **The document lands in `$DELONIX_ROOT/telemetry/documents/<name>.yaml`, a directory of its
  own.** `up` owns `telemetry/otel.yaml`, so `--name otel` would have written the manifest
  exactly where the next `up` overwrites it with the collector's configuration. Separating the
  two costs a directory; a refusal protecting one filename costs a rule nobody can guess.
- **The shortcut emits the published shape and nothing else**, which is why the round trip is
  the test that matters: what `send` writes is parsed back by the real deserializer and handed
  to the same `validate_spec` the document path uses. A shortcut with its own dialect would be
  a second surface to break, against the one thing D1 settled.

What it deliberately does NOT express: the per-destination overrides (`signals:`,
`secretRef:`) and the sources that are a map or a list (`workloads`, `cluster`, `vms`). Those
have no honest one-flag form, and the document is the answer — which is precisely what this
command hands over, written.

The refusals are measured, all at rc=1: a `--to` with no `=`, with no kind before it, with no
endpoint after it; neither `--from` nor `--engine`; a name that would climb out of the
directory (`../fora`, `a/b`) or that the catalog would refuse anyway (`GRANDE`, `-x`, 64
characters). An unknown destination kind is refused ONCE, by the document rule, with the list
of nine — the flag parser deliberately does not check the kind, because two refusals for one
mistake drift apart.

One thing the live run caught that no unit test could: with the flags right but the workloads
not running, `send` writes the document, prints its path, and THEN `up` refuses for want of a
network. That is the wanted order — the person keeps a document that is correct and a path to
it, and the refusal already says to start the workloads and run `telemetry up` again.

**Decided by the owner, 2026-12-18: the new Kind in `core`, as written above.** The alternative
on the table was a `telemetry:` block on the Kinds that already carry workloads (`Pod`,
`Application`, `VirtualMachine`, `KubernetesCluster`), and it was not chosen.

The reason that settled it: one pipeline usually spans several workloads **and** an engine-wide
source (`engine: true`), which a block bound to a single workload has no way to express — it would
have to move somewhere else, most likely the `RuntimePolicy`. The cost is accepted with the
decision: the catalog goes from 34 Kinds to 35, and `Telemetry` has to earn that place against
ADR-0086, which asks exactly that of every Kind; a block repeated on four Kinds would not have
made the question easier, only quieter.

### D2. The engine runs one OpenTelemetry Collector; it does not reimplement one

A `Telemetry` document is rendered into the configuration of **one collector per node**, run by the
engine as a system container (`delonix-otel`), from the collector-contrib image **pinned by
digest**. It listens for OTLP on 4317/4318 and answers on a standard name,
`otel.delonix.internal` (ADR-0048). Every exporter, retry, batch and queue is the collector's, so
the engine owns a renderer and a supervisor, not a telemetry stack.

**The collector joins the networks of BOTH ends, and in that order** (measured and fixed on
2026-12-19). It is created on a network of the SOURCES — `otel.delonix.internal` is served on
the network the container is created on, and the workloads are the ones that have to resolve
it to push OTLP — and it is then connected to the network of every destination that is a
container of this engine. Until that second half existed, a document with the workload on one
network and Loki on another produced a collector with no route to the destination, and `up`
printed `ok`: `container inspect` showed one network and an empty `extra_networks`, `probe`
said `nothing left yet, 1 still queued — the destination is not answering`, and the read-back
failed against the destination's own IP. Every proof before that had put both ends on the
same network, which is the arrangement of the proof and not coverage of the case. A
destination this engine does not know — an external `https://vendor…` — is skipped rather
than refused: it has no network to join and leaves by the host's own route.

The rendered configuration is a file a person can read (`delonix telemetry config`), so the
abstraction never hides what is running.

**The container is named `otel`, not `delonix-otel`** (decided while building it, 2026-12-19). This
decision names a contradiction in the paragraph above: the name D2 promises, `otel.delonix.internal`,
is derived by this engine's internal DNS *from the container's own name*. Measured — a container
`dns-a` answered to `dns-a`, `dns-a.default.delonix.internal` **and** `dns-a.delonix.internal`, all
three on one address. Named `delonix-otel`, the collector would answer at
`delonix-otel.delonix.internal` and the promised name would be a lie, in this document and in the
header of every file the renderer writes. The promise is the contract, so the container took the
name that keeps it, and a test ties the two together.

**The collector is given the log directories, not just its configuration.** Measured on 2026-12-19,
and it is the quietest failure of the whole ADR: with only the configuration mounted, the collector
started, announced «Everything is ready. Begin running and processing data.», logged **not one line**
about the files it had been told to watch, and collected nothing — no error, no warning, nothing to
find. A `file_log` receiver whose path does not exist inside the container is simply silent. So each
collected container's own log directory is mounted read-only at the same absolute path the rendered
configuration names.

**`up` refuses a document it cannot serve, and it refuses it before it breaks anything.** Measured
on 2026-12-19, two defects of the first version, both in the same place. A document whose sources
resolved to no container fell back to the literal network `"default"` — which is not a network of
this engine at all, whose own default is `private` — and died with `error[DX-4000] no such network
default`, naming a network the person never wrote. Falling back to `private` instead would be worse
than the error: the collector starts, listens on 4317/4318 where nothing can connect, and the name
this decision promises resolves for nobody, because the internal DNS derives it from the container's
**network**. So `up` refuses by name and says what to start. The second defect was the order: `up`
wrote the configuration, overwrote `source.json` and **removed the running collector**, and only
then worked out the network. Any refusal in that tail therefore took a working collector down with
it and left `status` reporting `absent` against a configuration nobody served — with the drift
reading `no`, because the on-disk state had already been replaced. Everything that can refuse now
runs first: proved live, a refused `up` left `State: Running`, the same document and the
configuration file byte-identical.

**Phase 2's acceptance criterion is met for logs** (2026-12-19). From one document, through
`delonix telemetry up`: a busybox container's lines arrived in the pinned `grafana/loki:3.3.2` and
came back out of `query_range` carrying the engine's own attributes —
`delonix_container=f2d-app`, `delonix_stack=f2d-stack`,
`container_image_name=docker.io/library/busybox:latest` — plus `log_iostream=stdout` and the real
file path. One nuance for the probe of D5: those arrive as **structured metadata**, not as indexed
stream labels, so a Loki query selects on `service_name` and filters on them.

### D3. Sources the engine already knows, with no change to the app

| source | how it is collected |
|---|---|
| traces, metrics and logs the app pushes over OTLP | the collector's OTLP receiver |
| the app's Prometheus endpoint, when it has one | a scrape the engine writes from the workload's declared port (`metricsPort`, or the label the catalog settles on) |
| the engine itself | a scrape of `serve api /metrics` |
| container stdout/stderr | a file receiver on the log shim's files, with the container name, stack and image as attributes: **no** app change, **no** log driver change |
| VMs | the `node_exporter` the image already ships (`--node-exporter`), plus OTLP from inside the guest |

**The workload metrics port does not exist yet, and that is measured** (2026-12-19). The row above
says the engine scrapes "the workload's declared port (`metricsPort`, or the label the catalog
settles on)". Neither exists today, in any shape:

- **`metricsPort` is in no Kind.** `grep` over every crate and binary finds the identifier nowhere.
- **No workload Kind names its ports**, so the Kubernetes convention — scrape *the port called
  `metrics`* — cannot be expressed. `PodPort` carries `containerPort`, `hostPort`, `protocol` and
  `hostIP` and **no `name`**, unlike Kubernetes' `ContainerPort`; `ServiceSpec` carries a single
  `port: u16`; `kind: Container` and `Workload`'s container block carry publish strings
  (`ports: ["8080:80"]`); `kind: Job` carries no port at all.
- **The label mechanism does exist**: fourteen `delonix.io/*` keys are in use, `delonix.io/stack`
  being the one F2c's receiver already resolves workloads by.
- **And the engine already has a precedent for naming a metrics source in a spec**, in the one place
  the row above says is solved: `kind: VirtualMachine` and `vm image` take `node_exporter`, where a
  bare `true` means `0.0.0.0:9100` and a string is the listen address.

So the open part of D3 is narrower than "the label the catalog settles on" suggests: either a field
is added to the container-side workload Kinds — following `node_exporter`'s shape, which the engine
already ships — or `PodPort` gains a `name` and the Kubernetes convention becomes expressible, or a
label carries it without touching any schema. Whichever it is, it is a catalog decision and no
measurement decides it; what is measured here is only that **nothing in the tree can carry it
today**, so this row of the table describes a collection the engine cannot yet perform.

**Container stdout/stderr was measured on 2026-12-18**, against the real files the log shim writes
and the pinned collector, because every line of that receiver is a place a log can disappear
silently:

| what the renderer writes | the answer that forced it |
| --- | --- |
| the receiver is `file_log`, not `filelog` | `"filelog" alias is deprecated; use "file_log" instead` |
| `include: [<log>, <log>.1]` | with `include: [<log>]` alone the collector delivered **7,331** of the **18,606** lines on disk; with both, all 18,606 and **no duplicates** — the fingerprint is what stops a file being read twice, so naming the rotated generation costs nothing and omitting it loses 60 % of the log |
| `include_file_path: true` | without it the `container` operator's internal `recombine` warns `entry does not contain the source_identifier`, and the operator itself refuses: `'add_metadata_from_filepath' enabled, but ... 'log.file.path' is missing` |
| `format: containerd` | `cri` is not a value: `operator config has an invalid 'format' field`. The operator takes `docker`, `containerd` and `crio`, and the shim's CRI line (`<RFC3339Nano> stdout F <line>`) is the `containerd` one |
| `add_metadata_from_filepath: false` | that metadata is read out of the kubelet's `/var/log/pods/<ns>_<pod>_<uid>/<container>/0.log` path, which this engine's layout is not |
| no operators for a container without `--log-cri` | the shim writes bare lines there. Measured: those records arrive with **no `Timestamp`**, only the `ObservedTimestamp` of the read, and with no stdout/stderr marking. `--log-cri` is what carries both |

The whole thing was then proved end to end with the engine's own bytes: `telemetry config` over a live
container, its output handed to the pinned collector unchanged but for the exporter, **28 records in
30 s**, each with the real write time, `log.iostream` and the engine's `delonix.container` /
`delonix.stack` attributes, and zero errors.

One operational constraint came out of that run, and the `delonix-otel` container of the next slice
has to respect it: **the collector image runs as a non-root uid**. With the engine's default root
under `/home/<user>` (mode `0750`) it read nothing at all — zero records and *zero errors*, the
quietest failure of the lot. It needs to run as uid 0 inside the rootless user namespace, or with a
root it can traverse.

### D4. Each destination gets the exporter it actually speaks

| `to:` kind | signals by default | how the collector reaches it |
|---|---|---|
| `prometheus` | metrics | `prometheus_remote_write` (the destination must have the remote-write receiver on), or a scrape endpoint the collector exposes |
| `loki` | logs | OTLP/HTTP to Loki's native OTLP endpoint, `POST /otlp/v1/logs` — measured on Loki 3.3.2: HTTP 204, and the canary came back through `query_range` with `service.name` as an indexed label (there is no Loki exporter in contrib 0.161.0) |
| `graylog` | **logs only** | OTLP/gRPC to Graylog's `OTelGrpcInput` on **4317** (`otlp_grpc`, logs *Stable*) — **measured end to end on 2026-12-19**, not only read out of the jar — or OTLP/HTTP to `OTelHttpInput` on **4318** `/v1/logs` from Graylog 7.x. **Needs Graylog >= 6.2**; there is no GELF exporter, and the `syslog` fallback is withdrawn — see below |
| `otlp` | traces, metrics, logs | `otlp_grpc` / `otlp_http`. **The pinned trace backend is Tempo 3.1.2** (owner's decision, 2026-12-18): measured — a span sent through `otlphttp` came back from `/api/traces/<id>` in 5 s, whole |
| `elasticsearch`, `opensearch`, `kafka`, `splunk`, `syslog` | logs (metrics where the exporter has them) | the contrib exporter of the same name. `syslog` needs a transform in front of it, or it delivers an empty record — see the third rule below |

**The two OTLP endpoints this table relies on were measured, not assumed** (2026-12-18; proof in
`.handoffs/delonix/adr-0124-phase1/` and `.handoffs/delonix/adr-0124-fase2/`):

- **Loki 3.3.2 has one.** `POST /otlp/v1/logs` answered HTTP 204 and the canary came back.
- **Graylog's arrived in 6.2.0**, and the version this ADR first pinned — `6.1` — does not have
  it. Read in each image's `graylog.jar`, with the configuration read out of the bytecode
  (`javap -c`): `6.2` has `OTelGrpcInput` (`AbstractGrpcTransport$Config`: `port=4317`, plus
  `bind_address`, `bearer_token`, `tls_cert`, `tls_key`, `tls_client_ca`); `7.2` adds
  `OTelHttpInput` (`port=4318`, `max_chunk_size=4194304`, path `/v1/logs`,
  `application/x-protobuf` and `application/json`). `6.1` has neither.
- **The input takes logs and nothing else.** `org/graylog/inputs/otel` holds `OTelLogsCodec` and
  `OTelLogsService`, and the handler knows only `ExportLogsServiceRequest`: no
  `ExportMetricsServiceRequest`, no `ExportTraceServiceRequest`. A `to: graylog` destination can
  therefore never carry this document's metrics or traces, and the renderer must refuse to send
  them there rather than send them into a silence. The Graylog 6.2.0 changelog says the same in
  one line: "Add input for OpenTelemetry logs."
- **The `syslog` fallback is withdrawn.** It existed only because the draft believed no direct
  path existed. The `syslog` exporter is *Alpha* for logs and flattens the OTLP record; the
  indirect paths that contrib does offer (`kafka` Beta, `rabbitmq` Alpha, feeding Graylog's
  `*KafkaInput`/`*AMQPInput`) each add a broker to the stack. None of that is worth avoiding a
  minor version bump, so the decision is the direct path and a newer pin.
- **One reported defect, checked and dismissed.** `graylog2-server#22691`, "OpenTelemetry (gRPC)
  Input is listening on UDP instead of TCP", is closed and was never about the transport: the
  *input diagnosis page* showed UDP because it infers the protocol from the `tcp_keepalive`
  attribute, which the OTLP input does not have. Fixed in the 7.1.0 changelog (#24646); no
  backport to 6.x is noted. The transport was TCP throughout.
- **The gRPC path delivers, and that is now measured and not inferred** (2026-12-19; proof in
  `.handoffs/delonix/adr-0124-phase1/d5-canary-graylog72-grpc-20261219.log`). Until this run the
  renderer's default for `to: graylog` — `otlp_grpc` on 4317 — rested on reading the jar, while the
  only canary that had ever come back had come back over `otlp_http`. The default was the one path
  of the two that had never carried anything end to end. It does: the collector's own counters read
  `receiver_accepted_log_records 1`, `exporter_sent_log_records{exporter="otlp_grpc/graylog"} 1`,
  and the failed series was absent entirely; the record came back from Graylog's search with
  `otel_attributes_canary_id` **verbatim** and `otel_resource_attributes_service_name`,
  `otel_severity_text` and `otel_time_unix_nano` preserved — the same semantics the HTTP path
  gives. Queried by the exact field, not by text: Graylog's search tokenizes, and `query=<id>`
  also returned a *different* canary of the same run, so a text query is not proof of which record
  came back. A nonexistent id returns `total_results: 0`, which is what makes the `1` mean
  something.
- **The input's required configuration is three fields, one of which this ADR did not name.**
  `GET /api/system/inputs/types/org.graylog.inputs.otel.OTelGrpcInput` answers with ten fields, of
  which **`bind_address`, `port` and `max_inbound_msg_size` (4194304) are required** and the other
  seven — `throttling_allowed`, `bearer_token`, `insecure`, `tls_cert`, `tls_key`, `tls_client_ca`,
  `override_source` — are optional. A create call without `max_inbound_msg_size` is refused with
  `Missing or invalid input configuration`, which is not the same answer as an unknown type: the
  type was accepted. Whatever creates this input must read the contract from the instance rather
  than from this table.
- **A destination that cannot index stops indexing in silence, and only a read-back catches it.**
  The first canary of the run reported `total_results: 0`, `_count: 0` on the index and
  `throughput: 0` — and had in fact arrived. Graylog's journal said
  `uncommitted_journal_entries: 1`: the message was held, not lost. The cause was in Graylog's log,
  `PUT /gl-system-events_0 → 403 index_create_block_exception: blocked by [FORBIDDEN/10/cluster
  create-index blocked (api)]` — OpenSearch had seen `disk.percent 95` against its default
  `flood_stage` of 95% and had set `cluster.blocks.create_index` itself. With the watermark lowered
  on that throwaway container, the missing index was created and **both** held messages appeared.
  Two things follow. Graylog **does not drop in silence** when the store refuses it — the opposite
  of the `syslog` exporter, which answers 200 and stores `- -`. And a telemetry stack on a node
  past 95% disk **stops indexing while every hop reports success**: the collector counts the record
  as sent and the emitter sees 200. D5's probe has to tell that apart from delivery, and reading
  the record back from the destination is the only check that does.

**What each exporter accepts was measured too** (2026-12-18, `validate` on the pinned
`otel/opentelemetry-collector-contrib:0.161.0`), because a rendered file that the collector refuses
to start with, or silently drops a credential from, is exactly the failure D5 exists to catch:

| the renderer writes | for | because the collector answered |
| --- | --- | --- |
| `endpoint: <address>` | `prometheus`, `loki`, `graylog`, `otlp`, `elasticsearch`, `splunk`, `syslog` | they validated with it |
| `brokers: [<address>]` | `kafka` | `'kafkaexporter.Config' has invalid keys: endpoint` |
| `http: {endpoint: <address>}` | `opensearch` | `'opensearchexporter.Config' has invalid keys: endpoint` |
| `headers: {Authorization: "Bearer ${env:...}"}` | `prometheus`, `loki`, `graylog`, `otlp`, `elasticsearch` (and nested under `http:` for `opensearch`) | they validated with it |
| `token: ${env:...}` | `splunk` | `exporters::splunk_hec: requires a non-empty "token"` — it will not start without one |
| *nothing, and a `secretRef` there is refused* | `kafka`, `syslog` | both answered `has invalid keys: headers`: they authenticate through blocks of their own |

Three more rules came out of the same run:

- **An `otlp_grpc` destination needs an explicit port**, whatever the scheme:
  `endpoint: https://otlp.example.com` was refused with `exporters::otlp_grpc::clientconfig:
  address otlp.example.com: missing port in address`, while both `https://otlp.example.com:4317`
  and the bare `otlp.example.com:4317` validated. `otlp_http` has no such rule. So the engine
  refuses a portless gRPC endpoint in the document, where the person can still see it.
- **An unset `${env:VAR}` expands to the empty string**, and the collector then starts with an
  empty credential. Measured: `splunk_hec` refused, and the exporters that carry a header started
  and would have exported unauthenticated. The rendered file therefore names, in its header, every
  variable it references and does not contain.
- **The `syslog` exporter does not read the record's body**, so a destination reached through it
  needs a transform in front of it. It reads `attributes["message"]` and `attributes["hostname"]`,
  and sends RFC5424's nil value `-` for every field it does not find. Measured against a Graylog
  Syslog TCP input: the export answered **HTTP 200**, the collector logged no error, and the
  destination **stored** a message — `message: "- -"`, `source: "-"`. The body and the sender were
  gone and nothing on the sending side said so, which is worse than a refused export: a credential
  dropped in silence fails loudly at the destination, while a body dropped in silence stores an
  empty record that looks like delivery. The renderer therefore gives these destinations their own
  `logs/syslog` pipeline with a `transform/syslog` that maps `body` onto `attributes["message"]`
  and `service.name` onto `attributes["hostname"]`. The pipeline is separate because every other
  logs destination takes the body as it is. The pinned collector **accepts** what the renderer now
  writes (`validate`, rc=0), and it does check the OTTL rather than merely the processor's name:
  the same file with one statement broken on purpose came back with `processors::transform/syslog:
  statement has invalid syntax at 1:34`.

### D5. "Is it arriving?" is answered by the destination, not by the sender

- `delonix telemetry status` shows, per destination, what the collector has sent and failed to
  send (its own `otelcol_exporter_sent_*` and `otelcol_exporter_send_failed_*`), and the last
  error.
- **There is no "failed" counter while a destination is merely unreachable.** Measured on
  2026-12-19 on `otel/opentelemetry-collector-contrib:0.161.0`: with Loki stopped and lines still
  being produced, the collector published `otelcol_exporter_queue_size` (21) and
  `otelcol_exporter_in_flight_requests` (10) and **no `otelcol_exporter_send_failed_*` series at
  all** — it retries from the queue and only counts a failure once it gives a batch up. A
  `status` that reads only the two counters this decision names therefore reports "nothing
  failed" about a destination that has stopped receiving. So the command shows sent, failed,
  queued and in-flight side by side, never summed, and its verdict reads *retrying — nothing
  given up yet* while the queue is above zero. The same measurement also fixed the counter names:
  this version publishes them **without** the `_total` suffix the OpenTelemetry convention asks
  for, so the reading matches on the prefix.
- **The counters are served on the host loopback, not inside the network.** The collector's own
  `/metrics` defaults to `localhost:8888`, which nothing outside the container reaches, so the
  renderer writes a `service.telemetry.metrics.readers` block binding it to `0.0.0.0:8888` and
  `telemetry up` publishes it as `127.0.0.1:8888`. Binding it on the network alone was tried
  first and does not work: rootless, the bridge lives in a user namespace the CLI cannot route
  into, so `status` read nothing from the container's own leased IP — the page answered a probe
  run *inside* the network (79 `otelcol_*` lines) and not the CLI. On the loopback the same page
  also answers a Prometheus on the host, which is the operator's own way to watch the watcher.
- `delonix telemetry probe` sends a **canary** with a unique id — one log line, one metric sample,
  one span — and **reads it back** through each destination's own query API (Prometheus
  `/api/v1/query_range`, Loki `/loki/api/v1/query_range`, Graylog's search API, Tempo's
  `/api/traces/<id>`; the two that are built are the `_range` forms, because a window said out loud
  is a window that cannot close before the event it is looking for).
  A destination is green only when its canary came back. A send that succeeded and a destination
  that never stored anything look the same from the sender; only the read-back tells them apart.
- **The probe carries the canary id as an attribute, and looks for that.** Measured on
  2026-12-18, across the four destinations: what the sender uses to name the canary comes back
  transformed by three of them. Prometheus **renames the metric** (`unit: "1"` made `canario_d5`
  into `canario_d5_ratio`; counters also gain `_total`), Tempo **re-encodes the trace id** into
  base64 in its JSON while the URL path takes hex, and Graylog puts the **sender's IP** in
  `source`, not the service name (that is in `otel_resource_attributes_service_name`). In every
  one of the four, the attribute the canary carried arrived verbatim. So the probe must not
  recognise its canary by the metric name, the trace id or `source`: only by its own attribute.
  A probe that queries the name it sent reports a **red destination with the data sitting in
  it** — this was measured, not reasoned: the first Prometheus read-back returned an empty vector
  while the sample was already stored under the renamed series.

**The canary leaves from the host, through a published port** (2026-12-19). `telemetry probe` posts
one OTLP/HTTP record per signal the document carries, so `up` publishes `4318` on `127.0.0.1` as
well. Measured, and it is the same wall as the metrics page: a `POST` to the collector's own leased
IP on `4318` answered **000, no connection**, while the published `8888` answered **200** — rootless,
the CLI cannot route into the bridge's user namespace. Only HTTP is published; `4317` stays inside
the network, where the containers are. Proved end to end: canary `8fcc07af3193d099`, the counters
moved to `1 record(s) left for the destination`, and the same id came back out of the pinned
`grafana/loki:3.3.2`, in the record body and as `delonix_canary` in the response's `stream` object.

**The canary id is not an indexed label, even on the resource** (2026-12-19). The payload carries
`delonix.canary` on the **record** and on the **resource**, and in Loki both come back inside
`stream`. But `{delonix_canary="8fcc07af3193d099"}` as a selector returned an **empty** result — the
same empty result a canary id that was never sent returns, which is the control that makes the
reading mean something. So the F2d note holds for resource attributes too: in Loki 3.3.2 only
`service_name` and its few siblings are indexed, everything else is structured metadata. The
read-back selects on `{service_name="delonix"}` and filters on the attribute; a read-back written
against the selector reports a **red destination with the canary sitting in it**.

**What the counters prove, and what the read-back adds.** The counters are the collector's, so a
green reading there means the record *left*, not that the destination kept it — and D5's own
criterion is the read-back. `probe` prints both, and says which is which.

**The vantage point, decided 2026-12-19: the read-back runs from inside the collector's netns, with
no ephemeral container and no new image.** A destination named inside the network
(`http://loki:3100`) is reachable by the collector and not by the CLI, for the same reason the canary
needed a published port. The engine already solves this exact problem one layer down: `probe-ports`
is a hidden internal subcommand that `vm ls --ports` launches with `nsenter` inside the holder's
netns, because that is the only place a cloud-hypervisor VM's address is routable, and `capture` runs
the host's `tcpdump` in a container's netns the same way. The read-back is `probe-get`, the same shape
one layer up. It runs **our own binary** rather than the host's `curl`, so unlike `capture` it adds no
optional host dependency. The two alternatives were costlier for no gain: an ephemeral container would
have forced a new pinned image (this repo pins only `kindest/node` and the collector itself), and
limiting the read-back to what the host can reach would have excluded the local stack, which is what
D5 uses to prove itself.

**Four outcomes, not two.** `found`, `absent`, `could-not-ask` and `unsupported`. Collapsing
«the question could not be put» into «the answer was no» is the defect `vm ls --ports` paid for in
#1133, where a VM that was serving read as closed; here it is worse, because a red destination is the
line a person acts on. Measured: a **stopped** destination reads `could not ask`, not `absent` — a
container that is down answered nothing, and saying it dropped the record would be inventing. And
`unsupported` is separate because only `loki` and `prometheus` have a **measured** read-back query
today; the other seven kinds say so by name rather than guess a URL, which is this ADR's own
standard.

**The Prometheus read-back selects on the canary's ATTRIBUTE, and the metric name is the trap**
(2026-12-19, against the pinned `prom/prometheus:v3.17.0`). The probe's own metric arrives
**unrenamed** — `delonix_canary`, because the payload carries no `unit` — which is exactly what makes
`query=delonix_canary` look like the obvious read-back. It was measured to be wrong by reproducing
the rename on demand: the same canary sent with `unit: "1"` is stored as `delonix_canary_ratio`, and
the name query then answered **HTTP 200 with a non-empty vector that did not contain the id just
stored** — a red destination with the data sitting in it, the same defect D5 names for the first
Prometheus read-back. `{delonix_canary!=""}` found it. The selector is DERIVED from `CANARY_ATTR`
with every non-alphanumeric character underscored, which is Prometheus's own label rule, measured:
`delonix.canary` arrives as the label `delonix_canary`, value verbatim.

`{job="delonix"}` was measured to work too (14 series, 7 canaries and 7 `target_info`) and was NOT
chosen: `job` is the remote-write translation of `service.name`, so a `service.namespace` added one
day would make it `<namespace>/delonix`. Three further measurements shape the URL. The **instant**
query returns only the current canary (2 series of the 14) because the older samples are stale, so
history cannot produce a false green; the explicit window is kept anyway, to say so rather than lean
on a default lookback. `step` is **mandatory** — without it the API answers HTTP 400, `cannot parse
"" to a valid duration`, which this command would report as «could not ask», blaming the destination
for a URL of ours. And `target_info`, which carries the resource attributes and therefore the canary
id, is **not** an independent path to a false green: a payload whose resource names the canary but
whose `dataPoints` are empty answered 200 at the collector and left **nothing** in Prometheus, not
even `target_info`.

**What a metric is CALLED in this stack, and who it says sent it** (2026-12-19, measured by posting
each shape by hand through the pinned collector into the pinned `prom/prometheus:v3.17.0`; the
`prometheus_remote_write` exporter is on its defaults, which is what the rendered document gives it).

| sent | stored as |
|---|---|
| gauge, no unit | the name, unchanged |
| gauge, `unit: "1"` | `…_ratio` |
| gauge, `unit: "s"` | `…_seconds` |
| gauge, `unit: "By"` | `…_bytes` |
| gauge, `unit: "ms"` | `…_milliseconds` — **not converted to seconds** |
| gauge, `unit: "%"` | `…_percent` |
| gauge, `unit: "By"`, name already ending in `_bytes` | unchanged — **the suffix is not doubled** |
| monotonic sum, no unit | `…_total` |
| monotonic sum, `unit: "1"` | `…_total` only — **the counter suffix wins; no `_ratio`** |

The de-duplication row is read against the `By` row above it, and both were in the SAME payload:
`probe_size` arrived as `probe_size_bytes` while `probe_bytes` stayed `probe_bytes`. That control is
not decoration — **the first reading of this table was wrong without it**. A first pass used a fixture
called `…_percent` with `unit: "%"`, saw the name come back unchanged, and recorded «an unmapped unit
is dropped in silence»; re-run with a name that does not already carry the suffix, `%` turned out to
map to `_percent` like the rest. An absent suffix means the name already ends in it, never that the
unit was ignored.

| the resource the record carried | `job` |
|---|---|
| `service.name=sample-app` | `sample-app` |
| the same, plus `service.namespace=production` | `production/sample-app` |
| neither | **no `job` label at all** |

The third row of the second table is the one that costs something, and it is not a naming
inconvenience: the samples are stored, queryable and complete, and **nothing keyed on `job` finds
them** — no dashboard variable, no `{job=~".+"}`, no per-service panel. It is the shape of quiet
failure this ADR exists to remove, arriving from the one direction the engine does not control: a
workload somebody else wrote. What the engine does control is protected, and was already: every app
service of every `init` template sets `OTEL_SERVICE_NAME` to its own name, asserted over the
generated `compose.yaml` of all eight, and the assertion now carries this measurement as its reason.
Inventing a `service.name` for a record that arrived without one was NOT done: a placeholder identity
is worse than an absent one, because it reads as an answer.

For the probe's own canary the two tables are why the metric carries **no unit and is no counter**,
pinned by a test beside the payload. The read-back is immune either way — it selects on the attribute
— but anything that queries `delonix_canary` by name would go quietly empty, and the place to say so
is where the unit would be added.

**The control is an id that was never sent, looked for in the SAME answer.** Without it `found` is
worth little: a read-back that matched on something present in every response would report every
destination green forever. One request serves both, because asking twice would let the destination
change between the two reads. Where no destination could be read back, `probe` says the control
proves nothing rather than printing reassurance over a failed reading.

**Three things the live run corrected, each now pinned by a test and killed as a mutant:**

1. **A netns is named after a CONTAINER, not after a network.** Passing the network's name fails with
   `Cannot open network namespace "f3-net": No such file or directory`. The collector's own netns is
   also the right vantage point, not merely a working one: it is the process whose reachability is
   being asserted.
2. **Name resolution, not connectivity, was the obstacle.** From inside that netns the read-back
   reached `http://10.219.43.29:3100` and failed on `http://loki:3100` with `error sending request`.
   `join_argv` enters with `-m`, so the child reads the **holder's** `/etc/resolv.conf`, and the
   engine's internal DNS is what serves `loki` to containers on that network. The fix resolves the
   host through the engine's own records — the name in the document *is* a container whose address the
   engine assigned. A host it does not know is left as written, so an external `https://…` still goes
   through real DNS, which works from here.
3. **A window that ends before the event it looks for.** The first version passed `end = now` with
   `now` captured *before* the canary was posted; Loki answered 200, with streams, and without the one
   record being looked for. The canary was in the destination the whole time — the query had excluded
   it. `end` is now the instant of the read, recomputed on every retry, and `absent` is the only
   outcome worth retrying: DNS does not heal and a downed holder stays down, but a destination still
   has its own ingestion to do after the record leaves.

**Proof of class A, 2026-12-19, against the pinned `grafana/loki:3.3.2`:** canary `f1fb3d7d16b28508`
sent, `1 record(s) left for the destination`, and `read back — the destination kept it`, with control
`d70a66c3882c70c8` not coming back. With Loki **stopped**, the same probe reads `could not ask`; with
Loki restarted, `read back` again — which is phase 3's acceptance criterion, met without reading a
log. Measured alongside it: `GET /loki/api/v1/labels` returns exactly `["service_name"]` on this pin,
which is why the selector cannot be the canary.

### D6. The app is born wired

`delonix init` writes, in the generated `compose.yaml`, manifests and Helm values:

```
OTEL_EXPORTER_OTLP_ENDPOINT=http://otel.delonix.internal:4318
OTEL_SERVICE_NAME=<project>
OTEL_RESOURCE_ATTRIBUTES=deployment.environment.name=<environment>
```

With no `Telemetry` document, nothing listens on that name and the app behaves as today (ADR-0061
D6 already requires that a collector being down never fails a request). With one, the same app
starts arriving at the destinations without a rebuild. The `rust` template gains the OTLP exporter
the others have. This is an amendment to ADR-0061 D6.

**Which templates can export at all, measured** (2026-12-19). Eight of the thirteen declare an
OpenTelemetry SDK in their dependency manifest — `django`, `fastapi`, `go`, `laravel`, `nestjs`,
`nextjs`, `node` and, since this decision was built, `rust` — carrying **ten** app services between
them, the Django consumer and the Laravel worker included. That declared dependency is the right
test of "can export", and it had to be measured to find out: looking for the variable's NAME in a
template's source instead caught `rust` while its crate still had no exporter at all, only a comment
naming `OTEL_EXPORTER_OTLP_ENDPOINT`. Reading a name in a comment is not being able to export, so
`rust` was out of the first two slices and the gate was written to fail the moment it gained the
dependency without the wiring — which is exactly how the third slice went. The five server
templates
(`nginx`, `httpd`, `haproxy`, `wordpress`, `odoo`) are out for good: they are third-party programs
that never read an `OTEL_*` variable, and wiring one would be a comment pretending to be a feature.
Each wired service must name **itself** in `OTEL_SERVICE_NAME`, not the project, or a destination
cannot tell the web process from the worker.

**The Compose wiring is done** (2026-12-19). Those ten services are born with the three variables
in `compose.yaml`, each naming itself, and a gate in `scaffold.rs` derives the scope from the
dependency manifests rather than from a list — which is what made the `rust` slice fail loudly until
its `compose.yaml` was wired too.

**The Helm half is done too, with the one difference the cluster forces** (2026-12-19). The eight
charts carry the same three variables, and the endpoint is **not** the Compose one:
`otel.delonix.internal` is served by this engine's own resolver and does not reach a pod — measured,
there is not one reference to `delonix.internal` in the cluster, CNI or CRI paths, because a pod's
DNS comes from the kubelet and CoreDNS. A chart shipping the Compose value would ship a name that
never resolves, so the charts use `http://otel-collector:4318`, the in-namespace Service the
OpenTelemetry Operator's own chart creates. The chart does not create it, and nothing breaks while
it is absent (ADR-0061 D6 again), so the app ships pointing at it and starts exporting the day the
collector exists.

`values-staging.yaml` overrides `deployment.environment.name` and nothing else, which is the one
place the environment differs. Two things were measured with `helm template` rather than assumed:
Helm **deep-merges** the `env` map, so the overlay flips that single attribute and leaves
`APP_ENV`, `LOG_LEVEL`, `PORT`, the endpoint and the service name intact; and the Deployment really
reads it (`envFrom: configMapRef`). `helm lint`: 0 failed. And `deployment.environment.name` is
**not** the same axis as `APP_ENV`, which stays `production` in every environment because it is the
framework's *mode* — debug off, real settings — while this one says which deployment is reporting.
Conflating them is why staging's numbers would otherwise land in production's.

There are **no plain Kubernetes manifests** in the templates to wire: the only Kubernetes artefact a
template ships is its Helm chart (measured — the `apiVersion: apps/v1` files all live under
`deploy/helm/`, and a test already forbids the old `delonix-manifest*` files). The one remaining
Kubernetes-shaped file, `deploy/otel-collector.yaml`, is a collector *configuration* with a `debug`
exporter — the very thing the rejected alternative above describes — and its header no longer tells
the reader to point the app at it by hand, because the app is already pointed somewhere.

**The `rust` exporter is done** (2026-12-19), and with it D6 is complete: the eight templates that
can export are all born wired. `opentelemetry` + `opentelemetry_sdk` + `opentelemetry-otlp`
(0.33) + `tracing-opentelemetry` (0.34) in `Cargo.toml`, a `start_export` in `src/telemetry.rs` that
builds the OTLP/HTTP span exporter when — and only when — the standard variables ask for it, and a
`tracing-opentelemetry` layer that `logging::init` now takes as an argument, so `logging` still
imports nothing from OpenTelemetry. Measured against a receiver on `127.0.0.1:4318`, from a project
generated by the built binary: `http.request` and `notes.create` spans arrive, with the resource the
deployment asked for. `make check` (fmt, clippy `-D warnings`, 13 test binaries) and `helm lint` on
the generated project: rc=0.

Four things the exporter had to get right, each measured:

- **One id, not two.** A span exporter installed next to a service that already invents its own
  trace id gives every request *two* ids: the one in the logs and the one in the exported span.
  Searching a destination by the id a client was given would then return nothing. So the middleware
  now asks OpenTelemetry for the id of the span it just created (`telemetry::span_trace_id`) and
  only invents one when there is no exporter. `tests/export.rs` reads the spans back out of an
  in-memory exporter and asserts the three — `x-trace-id`, the access log line, the exported span —
  are the same id; both mutants (the id always invented, the access line emitted outside the span)
  fail it.
- **The access log had no trace id at all.** The one line an operator greps was emitted after the
  handler returned, outside the span's scope, so it carried `status` and `duration_ms` and nothing
  to join them to. Pre-existing, and invisible until export made the id worth something.
- **`APP_ENV` must not overwrite the environment the deployment named.** `values-staging.yaml`
  exists to say `deployment.environment.name=staging`; a process that sets that attribute from
  `APP_ENV` (which stays `production` everywhere, being the framework's mode) silently puts
  staging's spans in production's bucket. The Rust side adds the attribute only when
  `OTEL_RESOURCE_ATTRIBUTES` does not already carry it, same for `OTEL_SERVICE_NAME`, with four unit
  tests. **The `go` template has exactly this defect** (measured on the Go SDK, 2026-12-19:
  `resource.New(WithFromEnv(), WithAttributes(...))` lets the explicit attribute win, so with
  `OTEL_RESOURCE_ATTRIBUTES=deployment.environment.name=staging` in the environment the resource
  still reads `production`, and `OTEL_SERVICE_NAME` loses to the code's own name too). Its
  `values-staging.yaml` was therefore inert. **Fixed, and all eight templates measured** — see
  below.
- **A second `reqwest` major, on purpose.** The SDK's batch processor owns an OS thread with no
  tokio reactor on it, so the export call has to use a *blocking* HTTP client and cannot share the
  project's async one; `opentelemetry-otlp`'s own default client is `reqwest-blocking-client`, and
  it pins `reqwest` 0.13 while the template pins 0.12. The alternative — moving the whole template
  to `reqwest` 0.13 — renames the `rustls-tls` feature and touches every outbound call, which is a
  decision about the template's HTTP client and not about telemetry. Documented in the generated
  `README.md` so nobody has to rediscover it from `cargo tree -d`.

**Who wins the deployment's own attributes, measured in all eight wired templates** (2026-12-19).
The overlay only works if the process does not overwrite what it sets, and each SDK decides that
differently. Measured by running each SDK, not by reading its documentation, with
`OTEL_RESOURCE_ATTRIBUTES=deployment.environment.name=staging` and
`OTEL_SERVICE_NAME=named-by-the-deployment` in the environment and `production` / the code's own
name passed in the call the template makes:

| template | what the template calls | who won before the fix |
| --- | --- | --- |
| `go` | `resource.New(WithFromEnv(), WithAttributes(…))` | **the code** — the later option wins (Go SDK, go 1.26.2) |
| `django`, `fastapi` | `Resource.create({…})` | **the code** (Python SDK 1.46.2) |
| `laravel` | `ResourceInfoFactory::emptyResource()->merge(ResourceInfo::create(…))` | **the code** — and from an EMPTY base, so no detector runs at all (PHP `open-telemetry/sdk` 1.20.0) |
| `nextjs` | `new NodeTracerProvider({resource: resourceFromAttributes(…)})` | **the code** — the environment is never read (`@opentelemetry/sdk-trace-node` 2.11.0) |
| `node`, `nestjs` | `new NodeSDK({resource: resourceFromAttributes(…)})` | **the environment** — NodeSDK's own detectors run and win, with the code's value as the fallback (`@opentelemetry/sdk-node` 0.222.0) |
| `rust` | the fallback-only attributes of the slice above | **the environment**, by construction |

So the overlay already worked in `node`, `nestjs` and `rust`, and was inert in the other five. The
measurement also showed each fix's shape, and the shapes are not the same: in PHP and in JS `merge`
lets the ARGUMENT win, so there the environment goes in the argument and the code's values stay as
the base — the opposite of the Go and Python order, where the code is a dictionary of fallbacks the
SDK's detector never sees.

**`go` is fixed** (2026-12-19). `newResource` adds `service.name` only when neither
`OTEL_SERVICE_NAME` nor `OTEL_RESOURCE_ATTRIBUTES` names it, and `deployment.environment.name` only
when `OTEL_RESOURCE_ATTRIBUTES` does not, exactly as the Rust side does — one rule, two languages.
Four tests in `internal/telemetry/telemetry_test.go` use `t.Setenv`, so they measure the real merge
and not a fake: restoring the old unconditional attributes fails three of them. Proof over the wire,
with the built binary and a receiver on `127.0.0.1:4318`: the exported resource reads
`deployment.environment.name=staging` and the bytes contain no `production` at all, where the same
binary before the fix exported `production`. `make check` (gofmt, vet, `go test -race`, build):
rc=0.

**The remaining four are fixed** (2026-12-19). One rule, four more languages: `service.name` only
when neither `OTEL_SERVICE_NAME` nor `OTEL_RESOURCE_ATTRIBUTES` names it, and
`deployment.environment.name` only when `OTEL_RESOURCE_ATTRIBUTES` does not. Where that rule is
written differs because the SDKs differ, and each shape was measured before it was chosen:

- `django` and `fastapi` get a `_resource(service, version, environment)` helper beside the
  `configure`/`setup_telemetry` they already had, and a `_named_in_env(key)` that parses
  `OTEL_RESOURCE_ATTRIBUTES`. `Resource.create` already merges the environment detector's values
  under the dictionary it is given, so leaving a key out of that dictionary is enough — nothing has
  to be reordered.
- `nextjs` gets an exported `telemetryResource(options)` that returns
  `resourceFromAttributes(code).merge(detectResources({ detectors: [envDetector] }))`. Here the rule
  is the merge order itself: this SDK lets the argument win, so the environment is the argument and
  the code is the base, and `@opentelemetry/sdk-trace-node` reads no environment on its own — the
  detector has to be run by hand. An attribute the deployment adds and the code never mentions, such
  as `team=platform`, arrives too.
- `laravel` gets a public static `TracerProviderFactory::resource($config)` — public like `sampler`,
  because that is the behaviour a test has to reach — reading the two variables through
  `config('service.otel')`, so `.env` and `config:cache` both work. The base stops being
  `emptyResource()`, which ran no detector at all, and becomes `defaultResource()`. Flipping the two
  instead would publish `service.name = unknown_service:php` whenever `OTEL_SERVICE_NAME` is unset,
  because that placeholder is part of the default resource — measured, not assumed.

Each fix is proved by tests in the generated project, written against the real environment
(`monkeypatch.setenv`, `vi.stubEnv`, `putenv` plus `$_SERVER`) and not against an injected stand-in,
so they measure the SDK's own merge: 4 in `django/tests/test_trace.py`, 4 in
`fastapi/tests/test_trace.py`, 3 in `nextjs/tests/telemetry-resource.test.ts`, 4 in
`laravel/tests/Feature/TelemetryResourceTest.php`. Restoring the old unconditional attributes fails
three of the four in `django`, three in `fastapi`, three of the four in `laravel` and two of the
three in `nextjs`. Full checks of a freshly generated project: `django` `make check` rc=0 (122
tests), `fastapi` `make check` rc=0 (95 tests), `nextjs` `pnpm lint`/`typecheck`/`test` rc=0 (90
tests). `laravel` has no `make check` and its `composer check` needs PHP 8.4.1, which this host does
not have, so it ran in a `php:8.4-cli` container: `phpunit` 53 tests, `pint --test` PASS on 67
files. Two failures there are the project's own and predate this slice, measured by running the same
commands with the templates from `origin/develop`: `OneTraceTest` leaves one row in `jobs`, and
PHPStan reports an unmatched ignore in `tests/Unit/NoteServiceTest.php`. The generated `nextjs`
project's `pnpm format:check` is also red at birth, on four files this slice never touched — CI runs
only `generate` for `nextjs`, so nothing was watching.

What the Rust service exports is **traces**, not metrics: it registers no metric instruments, and
`tracing-opentelemetry`'s metrics layer turns every other field of the event into an attribute — so
making a counter out of the access log would publish `duration_ms` as a label, which is unbounded
cardinality. The generated `README.md` says so, and says where to add real instruments. A request
that arrives carrying a `traceparent` still starts a new trace instead of joining the caller's;
that was true before the exporter and is now worth fixing, which the README also records.

### D7. A local telemetry environment in one command (owner's decision: Graylog's place)

```sh
delonix telemetry stack up      # Prometheus, Loki and Grafana; the destinations of D4 pre-wired
```

Grafana with the Prometheus and Loki data sources provisioned, and a `Telemetry` document
pointing at them, so `telemetry probe` is green on a fresh machine.

**The pinned images** — tag *and* digest, every one of them read in the registry, resolved for
`linux/amd64` through the OCI index:

| image | digest | bytes |
|---|---|---|
| `otel/opentelemetry-collector-contrib:0.161.0` | `sha256:fd328de2552466ad78385e1b1289c3f2402b1c45f265b252aab1955b42845ac1` | 112,767,624 |
| `grafana/loki:3.3.2` | `sha256:8af2de1abbdd7aa92b27c9bcc96f0f4140c9096b507c77921ffddf1c6ad6c48f` | 33,249,739 |
| `prom/prometheus:v3.17.0` | `sha256:a6f2ddb4d32d78318cb4b13444db5bc15121785be19b74599ae1067a9a20761c` | 119,032,617 |
| `grafana/grafana:13.4.0` | `sha256:0dcf4655bb133fe9f477dadc16c89b28d3da234b4598221ea693c391ac0d68b2` | 517,620,409 |
| `graylog/graylog:7.2` | `sha256:6aa8a8f968b1599118c8d0a11cff39ed0863b93b228ff27811466a46d56ad77a` | 452,617,177 |
| `grafana/tempo:3.1.2` | `sha256:9864b014568ad47fb5e8aab0a7b177c93fd4c0de73d80b2d7375a17cf0b0a731` | 40,961,532 |

**Decided by the owner, 2026-12-18: the Graylog pin is `7.2`**, not the `6.1` this ADR was
drafted against and not the `6.2` that is merely the minimum. 7.2 is the current line
(2026-12-02) and the only one of the three with `OTelHttpInput`, so a destination can be reached
over OTLP/HTTP as well as gRPC, which matters because `otlp_http` needs no gRPC plumbing in the
renderer. The consequence is stated plainly below: the memory figure in this section was
measured on `6.1` and does not carry over.

**Decided by the owner, 2026-12-18: the trace backend is Tempo**, pinned at `3.1.2`. It is the
lightest image of the six (40.9 MB against Grafana's 518 MB), and the span canary of D5 came back
from it. Two things measured while pinning it, both of which the phase 2 renderer needs:

- **This repository's `:latest` must not be trusted.** `grafana/tempo:latest` is
  `sha256:1ce31d6d…`, built **2026-06-02** — older than `3.1.1` (2026-10-21) and `3.1.2`
  (2026-12-10). For Prometheus and Grafana `:latest` agreed with the highest stable tag and
  confirmed it; for Tempo it is six months stale, so the tag was chosen as the highest stable
  semver and validated by running it instead.
- **Tempo 3.x dropped the top-level `ingester` block** (`field ingester not found in type
  app.Config`); it uses a `livestore` instead (`ring=livestore-partitions` at start-up). A
  configuration copied from Tempo 2.x will not parse. The minimal working one is in the proofs.

**Decided by the owner, 2026-12-18: Graylog stays OUT of the default stack, behind
`--with graylog`.** It was decided with phase 1's figure in hand, not before it.

What phase 1 measured, on 2026-12-18, in a disposable VM the engine itself created (4 vCPU /
8 GiB, Docker 29.1.3, load **0.01** inside it against 17 on the host), reading
`memory.current` on each container's own cgroup leaf after five minutes at rest:

| component | cgroup leaf |
|---|---|
| `graylog/graylog:6.1` (**not the pinned version**) | **908 MiB** |
| `opensearchproject/opensearch:2.19.1` | **1,472 MiB** |
| `mongo:7.0` | **101 MiB** |
| **total** | **2,481 MiB (2.42 GiB)** |

Cross-checked against the system: 390 MiB in use before any container, 2,926 MiB after — a
delta of 2,536 MiB, which the cgroup figures plus the runtime account for. Graylog answered
`/api` after 90 s and grew only 41 MiB between answering and the five-minute reading, so this
is a settled number and not one taken mid-startup. Images: 1.72 GB for the three.

**And the figure carries a condition.** OpenSearch ran with a fixed 1 GiB heap
(`-Xms1g -Xmx1g`). Left alone, its JVM sizes itself from the RAM it can see, so on a 16 GB
laptop OpenSearch alone would reserve several GiB. 2.42 GiB is the best configured case, not
what a naive `run` costs. So when `--with graylog` is implemented in phase 5, it pins the heap
explicitly; shipping it without that would make the opt-in cost far more than this table says.

Measured proof: `.handoffs/delonix/adr-0124-phase1/graylog-memory-20261218.log`, with the
script that produced it beside it.

**`--with graylog` is built** (2026-12-19, F5c), and building it measured four things this
section did not have. Each was measured against the pinned `graylog:7.2` and
`opensearchproject/opensearch:2.19.1`, in rootless containers on a developer's own machine.

- **The switch that turns OpenSearch's security off is not the one this ADR implies.**
  `plugins.security.disabled=true` is not enough: from 2.12 the image's entrypoint runs the
  demo-configuration installer and **quits** without `OPENSEARCH_INITIAL_ADMIN_PASSWORD`, so the
  container dies before OpenSearch starts, with its own message and not the engine's. The switches
  that work are `DISABLE_SECURITY_PLUGIN` and `DISABLE_INSTALL_DEMO_CONFIG`. With them, OpenSearch
  answered 200 in 37 s and Graylog 23 s after that — on a quiet machine with warm images, which is
  exactly the number that must not become the budget.
- **The OTLP input takes FOUR fields, not three.**
  `GET /api/system/inputs/types/org.graylog.inputs.otel.OTelGrpcInput` declares three mandatory
  (`bind_address`, `port`, `max_inbound_msg_size`) and declares `insecure` **optional**, with a
  default of `true` — and a `POST` carrying only the three mandatory ones is refused with
  `HTTP 400 Missing or invalid input configuration.`, the same opaque message a missing mandatory
  field earns. Bisected: three fields 400, three plus `insecure` 201, three plus the empty `tls_*`
  and no `insecure` 400 again, all ten with their defaults 201. The message names no field, so this
  is not discoverable by reading the error. `max_inbound_msg_size` is mandatory on the gRPC input
  only; `OTelHttpInput` has two mandatory fields.
- **A published port accepts TCP with no input behind it.** With zero inputs created, a connection
  to the published `127.0.0.1:4317` is accepted — the runtime publishes the port whether or not
  anything listens. So «the port answers» is not evidence that Graylog can receive; the evidence is
  `/api/system/inputstates` reporting `RUNNING`, and `telemetry probe` reading the canary back.
- **Graylog's readiness is asked without a credential.** `/api/system/lbstatus` answers 200 `ALIVE`
  with no credential while `/api/system` answers 401, so the probe asks the first. One aimed at the
  second would read 401 until the budget ran out and then report a Graylog that was serving as one
  that never started.

**And the memory figure, re-measured a third time.** Rootless, with the heap pinned, reading each
container's own cgroup leaf with `anon` separated from cache: graylog **798 MiB** anon of 825
`current`, opensearch **1,615** of 1,685, mongo **88** of 271 — **2,501 MiB irreducible** of 2,781
total. That is *more* than the 2,114 the disposable VM reported in phase 5, and seven times the
default stack's ~360 MiB. **The owner's decision to keep Graylog behind an opt-in comes out
stronger each time it is measured**, and the heap is pinned in the services table for the reason
stated above: unpinned, this figure describes nothing.

**One host prerequisite, refused by name before anything is pulled.** OpenSearch needs
`vm.max_map_count` at 262,144 or more; the Linux default is 65,530 and a rootless engine cannot
raise it. `--with graylog` reads `/proc/sys/vm/max_map_count` first and refuses with the `sysctl`
command that fixes it, because 2.3 GB of images and three containers, followed by a Java exception
out of a container the operator did not choose to run, is the worst possible way to learn about a
sysctl. A kernel that does not publish the knob is **not** refused: absence is not knowledge that it
is too low.

**Three defects of this slice were found by RUNNING it, not by reading it**, and each is now
guarded by a test:

1. **OpenSearch refuses to be root.** F5a runs every service as `0:0`, for a measured reason of its
   own — the bind-mounted data directory belongs to the engine's owner and these images run as a uid
   that cannot write into it. OpenSearch run as uid 0 prints «OpenSearch cannot run as root. Please
   start your container as another user.» and exits; under `restart: always` it did so eleven times.
   The two constraints collide, so this one service runs as the image's own user and its data
   directory is created world-writable instead. Proved: the files come out owned by subuid 100999
   and survive `stack down`, which is what this section promises.
2. **The collector and Graylog both wanted `127.0.0.1:4317`.** Publishing Graylog's OTLP port took
   the port the collector publishes; the collector then died **without writing a single line**,
   because in rootless it is the engine's forwarder that fails, and `stack up` reported five
   services `ready` over a dead collector. Nothing on the host sends to that port — the canary goes
   to the collector on 4318, the collector reaches Graylog by the DNS name of D2, and the read-back
   is Graylog's HTTP API on 9000 — so it is not published at all.
3. **A service with no endpoint was reported `ready`.** The first version answered `Ready::Yes`
   whenever there was nothing to ask, and the live run printed `opensearch  Failed(1)  ready`: a
   dead container called ready, which is exactly the silent success this ADR exists to remove. A
   service with nothing to ask now reads `not asked`, which is also not `not answering` — blaming a
   service for silence nobody asked for is the mirror image of the same mistake.

**Proof, end to end, on a node with neither network nor container** (2026-12-19): one
`telemetry stack up --with graylog` created the network, started Mongo, OpenSearch, Graylog, Loki
and Prometheus in that order, waited until each that has an endpoint answered, created the OTLP
input, wrote the document and put the collector on it. `stack status` then read
`opensearch ready`, `graylog ready`, `loki ready`, `prometheus ready`, `mongo not asked`;
`/api/system/inputstates` read `{'delonix-otlp': 'RUNNING'}`; `telemetry status` read
`Drift: no` with the three destinations listed; and `telemetry probe` sent canary
`709a9b80aa8dd8f6` and accounted for it at all three — with Loki reading it back and Graylog
reporting, truthfully, that no read-back is measured for its kind yet. A second `up` changed
nothing and took **0.09 s**.

**The other two destinations of the default stack, measured the same way** (2026-12-18, disposable
VM, default configuration of each image, cgroup leaf, five minutes at rest **after each reported
healthy**):

| component | `memory.current` | of which anonymous | file cache | ready in |
|---|---|---|---|---|
| `prom/prometheus:v3.17.0` | **34 MiB** | 33 MiB | ~0 | **3 s** |
| `grafana/grafana:13.4.0` | **408 MiB** | **192 MiB** | **197 MiB** (+12 slab) | **>181 s** (see below) |

**Grafana costs neither 408 MiB nor the 210 MiB `docker stats` prints.** The two were reconciled by
reading `memory.stat` rather than picking one: **`docker stats` = `memory.current` −
`inactive_file`**, and it closes to the MiB (408 − 197 = 211). The difference is file cache, all of
it reclaimable — Grafana's SQLite. What cannot be reclaimed is the **192 MiB** of anonymous memory.
So: ~192 MiB is what has to be reserved for Grafana and 33 MiB for Prometheus; 408 MiB and 34 MiB
is what shows as occupied on a machine under no pressure.

**This puts a condition on the 2,481 MiB above, and phase 5 must honour it.** That total was read
from `memory.current` too, which includes this same file cache, and nobody separated the anonymous
part. OpenSearch is Lucene, which lives on file cache, so an appreciable share of those 2,481 MiB
is expected to be reclaimable as well. **This does not overturn D7** — Graylog remains by far the
heaviest of the six, two orders of magnitude above Prometheus — but the phase 5 re-measurement of
`7.2` must record **`anon` and `file` separately**, not just `memory.current`, or it compares a
number that mixes irreducible cost with cache.

**Phase 5's re-measurement is done, and it reinforces D7 rather than softening it** (2026-12-19,
`graylog/graylog:7.2` — the pinned version — with OpenSearch's heap pinned at 1 GiB exactly as
before; proof in `.handoffs/delonix/adr-0124-phase1/phase5-memory-graylog72-20261219.log`). Read on
each container's own cgroup leaf, five minutes after Graylog answered `ALIVE`, with `anon` and
`file` separated as the condition above requires:

| container | `memory.current` | `anon` | `file` | 6.1, for comparison |
|---|---:|---:|---:|---:|
| `graylog/graylog:7.2` | 814 MiB | **501 MiB** | 300 MiB | 908 MiB |
| `opensearchproject/opensearch:2.19.1` | 1,737 MiB | **1,514 MiB** | 211 MiB | 1,472 MiB |
| `mongo:7.0` | 201 MiB | **98 MiB** | 98 MiB | 101 MiB |
| **total** | **2,753 MiB** | **2,114 MiB** | 610 MiB | 2,481 MiB |

The expectation behind the condition was that a good share of the 2,481 MiB would turn out to be
reclaimable cache. It is not: **cache is 610 MiB of 2,753 — 22%** — and the irreducible anonymous
part alone, 2,114 MiB, is already 85% of the figure D7 was decided on. The pinned version's total is
**higher** than 6.1's, not lower. Two facts sit inside that: **Graylog 7.2 itself costs less than
6.1** (814 against 908), and the whole increase comes from OpenSearch (+265) and MongoDB (+100).

Two measured cautions follow. `docker stats` reports `memory.current` − `inactive_file`, confirmed
again here — 545.9 MiB for Graylog against its 814, 1.622 GiB for OpenSearch against its 1,737 — so
anyone sizing a node from `docker stats` understates it by about a fifth. And **Graylog took 215 s
to answer `ALIVE`** in this run against 80 s in another run on the same host the same night, the
difference being host load (~40); `telemetry stack up` therefore cannot carry a short fixed timeout
for it, for the same reason Grafana cannot.

**Grafana 13.4.0 took longer than 181 s to become healthy on that 2 vCPU node**, running its
unified-storage migrations (`folders-dashboards`, `playlists`); until then `curl` gets
`Connection reset by peer` with the port published and the container `running`. A reading taken
before that is worthless: at 134 MiB it was still migrating. So `telemetry stack up` must not call
Grafana ready when `run` returns — it waits for `/api/health` to answer
`{"database":"ok"}`.

**The upper bound is NOT measured, and an earlier revision of this ADR said «about eleven minutes»
on the strength of it.** The log is explicit about why: the script polled `/api/health` every 3 s
from `22:32:33` and gave up at `22:35:34`, reporting it NOT ready; the next probe was a separate
reading at `22:44:17`, which found it healthy on its fourth attempt. Nothing asked in the 528 s in
between. So the evidence bounds the time at **more than 181 s and less than 704 s**, and «eleven
minutes» was the distance between two measurements rather than a time to ready. F5b measured the
same image seven times and found the real spread; the correction is in that section. Measured
proof:
`.handoffs/delonix/adr-0124-phase1/prometheus-grafana-memory-20261218.log` and
`...-cgroup-stat-20261218.txt`.

**This table measures `6.1`, and the pin is now `7.2`.** The figure is kept because it is the
one the owner decided D7 with, and because it is the only settled Graylog measurement there is;
it is not evidence about `7.2`. Phase 5 re-measures the pinned version before `--with graylog`
ships, under the same conditions (cgroup leaf, five minutes at rest, OpenSearch heap fixed) so
the two numbers can be compared. **Nothing from phase 1 is unmeasured.**

## Consequences

- A team writes *from* and *to*; the engine owns the collector configuration, its upgrades and its
  supervision. The rendered file stays readable, so nothing is hidden.
- Adding a destination kind is a row in D4's table and a renderer case, not a new agent.
- The collector image becomes a pinned dependency of the engine, with the same verification as the
  others; its CVE scan is part of the release.
- One collector per node is a single point of loss for telemetry on that node. It is supervised
  like the engine's other system containers, and an app never blocks on it (D6).
- The demo (`gdg-arvore`) can show the whole path on stage: `telemetry stack up`,
  `telemetry send`, the app's requests appearing in Grafana and Graylog, `telemetry probe` green.

## Alternatives considered

- **One agent per signal** (Promtail or Alloy for logs, a Prometheus scrape config, `node_exporter`,
  Filebeat for Graylog): three or four configurations to keep in step, each with its own idea of
  labels. Rejected: it is the situation this ADR exists to end.
- **Exporters written in Rust inside the engine:** every destination's protocol, retries and
  batching would be ours to maintain. Rejected: the collector already does this and is the
  standard a team will meet elsewhere.
- **A collector sidecar per app:** isolation per workload, at the cost of N collectors and N
  configs on a laptop. Rejected as the default; a `Telemetry` scoped to one workload covers the
  case where isolation matters.
- **Only documenting a collector config:** the templates already ship one, with a `debug`
  exporter, and nobody connects it to anything. Documentation does not answer D5.

### The local stack, measured before it was written (F5a, 2026-12-19)

Both destinations of the minimum stack were run from their pinned digests, on a
quiet host, before a line of `telemetry stack up` existed.

| | `memory.current` | anonymous | cache | ready in |
| --- | --- | --- | --- | --- |
| `grafana/loki:3.3.2` | 122 MiB | **46 MiB** | 73 MiB | ~15–18 s |
| `prom/prometheus:v3.17.0` | 35 MiB | **34 MiB** | 0 | **on the first probe** |

Prometheus confirms to the MiB the 34 recorded above. **Loki's number is new** —
this ADR had Prometheus, Grafana and Graylog and never Loki. The minimum stack
therefore costs **80 MiB that cannot be reclaimed**, against the Graylog trio's
2,114: D7 is reinforced a third time, now with the opt-out side measured too.

**A caveat that narrows what this ADR says about `docker stats`.** The formula
`memory.current − inactive_file` closes to the MiB on Grafana and understates
Graylog by ~20 %, but on Loki it subtracts almost nothing, because Loki's cache
sits in `active_file`: it reports 121 MiB for 46 MiB of real cost, an
overstatement of 2.6×. For Loki the split has to be read from `anon` in
`memory.stat`. The formula is an approximation whose error depends on where the
process leaves its cache, not a law.

**Readiness has two shapes, not one.** Loki answers `503` while its ingester
joins the ring — but **before the process opens the socket there is no status at
all**, only a refused connection. A wait that knew only about 503 would not
cover start-up, and one that knew only about connection errors would call a
starting Loki broken. `telemetry stack up` tolerates both, and reports whichever
it saw last when the budget runs out.

**The receiver each destination needs, measured in both directions.** Without
`--web.enable-remote-write-receiver` the pinned Prometheus answers
`POST /api/v1/write` with **404** and the text «remote write receiver needs to be
enabled with --web.enable-remote-write-receiver»; with the flag, **400** on an
empty body, because the route now exists and is trying to decompress. The
control that makes this evidence is a 404 on a route that does not exist, which
separates «route absent» from «route refusing the body». Loki's own OTLP door
answered **204** and returned the canary through `query_range`, with the id in
structured metadata (`delonix_canary`) and NOT as an indexed label — the
read-back therefore filters and cannot select on it.

**`stack up` is idempotent, and that was a defect first.** The first version
removed and recreated both destinations on every run: 27.6 s, and — far worse
than the seconds — it restarted a Loki that was serving and took the collector's
in-flight queue with it. With the check, a second run costs 0.103 s and touches
nothing. Three things have to hold to leave a service alone: the configuration
on disk is the one this binary would write (these read their file once, at
start-up, exactly like the collector), the image is the pinned one, and the
container is actually running.

**A name this command needs is refused, never taken.** The engine's internal DNS
derives `loki.delonix.internal` from the container name, so the stack needs
exactly `loki` and `prometheus`. A container of that name that does not carry the
stack's label stops `up` at `rc=1` **before the network exists** — measured, with
nothing created.

### Grafana, measured (F5b, 2026-12-19)

**Seven starts of the same pinned `13.4.0` on the SAME machine ranged from 26 s
to 339 s** — a thirteen-fold spread with nothing changed but the state of the
page cache:

| CPU cap | `/api/health` green in |
|---|---:|
| 22 cores, first start after `pull` (cold cache) | **339 s** |
| 22 cores | 176 s |
| 22 cores | 88 s |
| 22 cores | 26 s |
| **2 vCPU** | **83 s** |
| **1 vCPU** | **43 s** |

Three more starts while this section was being written, with the image already
unpacked, landed at 31 s, 36 s and 42 s — inside the same range and at its fast
end, which is what a warm page cache predicts.

**Less CPU was faster.** The capped starts beat two of the uncapped ones, so the
spread is not the core count: it is the page cache and the disk, over a 518 MB
image and the 832 migrations the start-up log counts across five migrators
(`HTTP Server Listen` appears only at +23.9 s of the process's own log). An
earlier revision of this section read the phase-1 figure as «~11 minutes on a
2-vCPU node» and gave it as the reason for the budget. The conclusion survives,
the reason does not: phase 1 never measured an upper bound (see above), and
capping this machine to 2 vCPU produced 83 s, not eleven minutes.

The budget is **per service** because of the spread, not because of the core
count: wide enough for Grafana's cold start it would leave `up` stuck for twelve
minutes on a Loki that is never coming back, and narrow enough for Loki it would
fail a Grafana that was working. Grafana's budget is 720 s — over twice the
slowest start there is evidence for — and the other two have 300 s each.

Before the listener exists `curl` gets no status at all (`000`), which matches
what phase 1 saw and is the second readiness shape `stack up` has to tolerate.

**Memory, at rest for five minutes:** `memory.current` 382 MiB, **229 MiB
anonymous**, 136 MiB cache. Against the 192 MiB anonymous this ADR recorded for
a default Grafana, **provisioning two data sources and serving queries costs
~37 MiB more** — the honest number for the Grafana this stack actually runs.
Read right after provisioning and querying it was 737 MiB, almost all of it
reclaimable cache; the irreducible figure is the one above.

**The whole minimum stack therefore costs ~309 MiB that cannot be reclaimed**
(Loki 46 + Prometheus 34 + Grafana 229), of which Grafana alone is three
quarters. Against the Graylog trio's 2,114 MiB it is still an order of magnitude
below, so D7 holds with both sides now measured.

**The image takes 3m45s to unpack** (517 MB, the largest of the six). That is
not start-up time and is paid once per node, but it is most of what a first
`stack up` spends — and it is the same unpacking that makes the first start the
slowest of the seven above.

**Anonymous read access, and no credential anywhere** (owner's decision,
2026-12-19). `telemetry stack up` ends by printing one address — the provisioned
dashboard — and nothing to type. The engine starts this stack on the operator's
own node, on the loopback, so a login form between them and the panels buys no
security and costs the thing the stack is for. Measured in both directions on
the pinned image: with `GF_AUTH_ANONYMOUS_ENABLED=true` and
`GF_AUTH_ANONYMOUS_ORG_ROLE=Viewer`, `/api/search` and
`/api/dashboards/uid/delonix-telemetry` answer **200** with no credential; the
control is the SAME pinned image started beside it without those two variables,
which answers **401** on both routes. A write is still refused: an anonymous
`POST /api/dashboards/db` gets **403** with «Permissions needed: any of
dashboards:create, dashboards:write». `Viewer` and not `Editor`: a panel changed in the browser must not
become the truth, the provisioned file is — which is also why the dashboard
provider sets `allowUiUpdates: false`.

**The stack ships a dashboard, not an empty Grafana.** Three provisioned files,
each mounted individually: `datasources/delonix.yaml`, the provider
`dashboards/delonix.yaml`, and `dashboards/telemetry.json`. Its panels read the
collector's OWN counters and Loki's logs, so the dashboard answers this ADR's
opening question — «did anything arrive?» — before any workload is instrumented.
The dashboard lives under the configuration mount and not under
`/var/lib/grafana`: it is part of what this engine version ships, so `stack up`
replaces it like any other configuration file, while `down` deliberately keeps
the data volume.

**Two defects were found by measuring the dashboard instead of looking at it,
and both are the ADR's own failure shape.** First, `scrape_configs: []` — the
honest shape of a Prometheus that only receives remote writes — meant that the
collector served `otelcol_receiver_accepted_log_records` on `:8888` for the whole
run and **nothing read it**: a query through Grafana answered `status: success`
with **zero series**, so a panel asking «did anything arrive?» would have been
empty for ever with all four containers healthy. Prometheus now scrapes exactly
one target, `otel:8888`, taken from the same two constants the renderer uses.
Second, the panels first written asked for `otelcol_receiver_accepted_spans`,
which this collector **never creates**: a signal's counters appear only once that
signal has been accepted, and no document of this stack collects traces. Measured
in three steps — 20 metric names scraped before anything was sent, none of them a
receiver counter; `otelcol_receiver_accepted_log_records{receiver="otlp"} = 1`
within one scrape of the canary; 35 names afterwards, `*_spans` in neither set. A
panel whose metric does not exist reads «No data», which is indistinguishable
from a broken one.

**A third defect was found by a mutant, not by a test.** With the container's
`RunOpts` built inline inside `stack up`, DELETING the line that passes the
service's environment left all 105 tests green: the owner's read-only access was
a table entry that reached nothing, and the only way to notice would have been to
start Grafana and meet a login form. Asserting on the table is not asserting on
what the engine does with it, so what `run` is told is now built by a pure
function of its own and measured — the environment, one mount per configuration
file, the loopback port and the owner label. Twelve mutants, twelve dead.

**What the dashboard shows is therefore in, out and lost**: accepted and sent on
one panel per signal (accepted without sent is a collector holding a queue, and
that difference is the diagnosis), plus a panel of `refused` and `failed`, which
is how a record disappears while every container reports healthy. That panel is
the standing version of what D5's canary answers for a single moment. Measured
through the anonymous proxy after a canary: all nine expressions answer `200` and
`success` with real series — `accepted` 1 and 10, `sent` 11, metric points 1 and
1, and every loss counter at 0.

**Provisioning file by file, and not by mounting the directory.** Measured on
2026-12-19: mounting the whole `provisioning` directory COVERS the empty
`plugins/` and `alerting/` subdirectories the image ships, and Grafana logs two
`level=error` lines on every start. Mounted file by file the start-up log is
clean.

**Proof of class A, end to end:** canary `b5f87c8606d2ab5b` left `telemetry
probe`, went through the collector into Loki, and came back **through Grafana's
data source proxy** (`/api/datasources/proxy/uid/delonix-loki/...`), carrying
`delonix_canary` verbatim; an id that was never sent was absent from the same
answer. Both data sources also pass Grafana's own health check — «Successfully
queried the Prometheus API» and «Data source successfully connected».

**`access: proxy` is load-bearing, not a default.** With `direct` the BROWSER
resolves the data source URL, and a browser on the host cannot reach a rootless
bridge: every panel would fail while Grafana reported itself healthy. The URLs
are container names for the same reason the collector's document can name the
destinations — the engine's internal DNS serves them on this network.

**The uids are fixed (`delonix-prometheus`, `delonix-loki`), not generated**,
because a dashboard refers to a data source by uid: generated ones would make
every dashboard this stack ever ships unportable between two `stack up`s.

## Phases

| phase | what | done when |
|---|---|---|
| 1 | Pin the collector, Loki, Prometheus, Grafana, Graylog and Tempo versions; measure Loki's and Graylog's OTLP inputs and the stack's memory | the canary of D5 read back from each, by hand, with the commands written down — **done**: six images pinned by digest, both OTLP inputs read in the artefacts, and the canary read back over **five paths** (Loki, Prometheus, Tempo, Graylog/HTTP, Graylog/gRPC). Memory re-measured on the pinned `7.2` with `anon` separated from cache |
| 2 | `kind: Telemetry` (or the block D1 settles), the renderer, the `delonix-otel` system container, `telemetry send` and `telemetry config` — **done**: `telemetry config` renders a document the pinned collector accepts (`validate`, rc=0), its `file_log` receivers deliver a live container's lines, and `telemetry send` writes the one-liner's document and serves it | **met** — a live busybox's lines arrived in the pinned Loki and came back from `query_range`; on 2026-12-19 `telemetry send --from f2e --to loki=…` went from one command line to a canary read back out of that same Loki |
| 3 | `telemetry status` and `telemetry probe` — **done**: `status` reads the collector's counters, `probe` sends the canary, accounts for it per destination and **reads it back** from inside the collector's netns | **met** — measured on the pinned Loki: the canary read back, a stopped destination reads `could not ask`, a restarted one reads back again, with no log read. **And on the pinned Prometheus** since 2026-12-19, the second kind with a measured query: canary `c179facd7a2fffa5` read back out of `http://prometheus:9090`, a stopped Prometheus read `could not ask` (not `absent`) while the same probe still read Loki back, and a restarted one read back again with `3a2c485a4cf7f409`. The control is now checked against **two** answers, not one |
| 4 | The templates (D6), the `rust` exporter, the ADR-0061 amendment — **done**: the ten app services of the eight templates that declare an OpenTelemetry SDK are born pointing at `otel.delonix.internal:4318`, and the eight charts at `otel-collector:4318`, each naming itself, with `values-staging.yaml` saying it is staging — all behind gates whose scope is derived; there were no plain Kubernetes manifests to wire; and `rust` exports its spans, proved end to end from a generated project. The defect found by doing it is measured in all eight and **fixed in the five that had it**: `APP_ENV` overwrote the `deployment.environment.name` the overlay sets in `go`, `django`, `fastapi`, `laravel` and `nextjs`, while `node`, `nestjs` and `rust` always honoured it. All eight now honour it, each proved in a freshly generated project | a fresh `init` project arrives at the destinations with no edit |
| 5 | `telemetry stack up` (D7) | **met, and the opt-in with it** — Prometheus, Loki AND Grafana, the data sources provisioned. On 2026-12-19, on a node with none of the three containers and no network, one `telemetry stack up` brought up all three and the collector in **47 s**; `telemetry probe`'s canary came back out of the pinned Loki **through Grafana's own data source proxy**, with a never-sent control absent from the same answer. **`--with graylog` is built too (F5c)**: the three images pinned, the heap pinned where the decision assumed it, the OTLP input created with the four measured fields, readiness asked where Graylog answers without a credential, and the host's `vm.max_map_count` refused by name before anything is pulled — on the same day, `up --with graylog` reached five services ready with the input `RUNNING`, and `probe` left canary `709a9b80aa8dd8f6` at all three kinds. That run was made **before Grafana joined the default stack**, so the five were Mongo, OpenSearch, Graylog, Loki and Prometheus; the six-service combination has not been started live, and what is measured about it is the table, not a run. **The phase closes here**: the canary now reads back out of Prometheus as well as Loki, and the last two open questions of the phase — what a metric is CALLED in this stack and who it says sent it — are measured above, with the one that costs something (no `service.name` means no `job` label at all) carried as the reason of the assertion that protects the templates |
