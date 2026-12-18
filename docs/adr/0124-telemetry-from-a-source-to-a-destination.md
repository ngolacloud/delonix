# ADR-0124: Telemetry from a source to a destination — one collector the engine runs, destinations named by kind, the app born wired

- **Status:** **Accepted** (2026-12-18, by the owner) — both of the owner's decisions were made
  the same day, each with its evidence: **D1**, the new `kind: Telemetry` (see D1), and **D7**,
  Graylog behind `--with graylog` and out of the default stack, decided with phase 1's measured
  figure in hand (see D7). **Nothing is built yet.** Phase 1 is partly measured: the Graylog
  memory cost and the three pinned digests are in; the OTLP inputs of Loki and Graylog, the D5
  canary and the Prometheus/Grafana versions are not. Phases 2-5 are free to be built.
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
| Apps that export OTLP/HTTP traces and metrics when `OTEL_EXPORTER_OTLP_ENDPOINT` is set | the `init` templates (ADR-0061 D6); `fastapi` measured: the same `trace_id` in the app log and in a collector, `http.server.*` metrics every 5 s | the variable is empty by default, and the `rust` template exports nothing (only W3C ids) |
| A collector config in every template | `deploy/otel-collector.yaml` | its only exporter is `debug`: it prints to its own log |
| Container stdout/stderr | the log shim: a file per container (`json`, `cri`), or `journald`/`syslog` via `--log-driver` | no way to ship it to Loki, Graylog or Elasticsearch |
| A VM's host metrics | `vm image build --node-exporter` / `node_exporter:` in `vm.yaml` | nothing scrapes it |

Today, to watch the `gdg-arvore` demo in Grafana, a person has to: run a collector, write its
receivers, processors, exporters and pipelines; write a Prometheus scrape config for the engine
and for each app; find the container log files and add a file receiver per path; learn that the
collector-contrib `0.161.0` has **no** Loki exporter and **no** GELF exporter (measured with
`otelcol-contrib components`: 108 receivers, 48 exporters, neither of those two), so Loki and
Graylog are reached some other way; and finally set `OTEL_EXPORTER_OTLP_ENDPOINT` in every app.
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
    - otlp: https://otlp.example.com   # anything that speaks OTLP: Tempo, Jaeger, a vendor
```

Each destination is named by its **kind**, with a URL and, when it needs one, a credential
reference (`secretRef`, the same shape as the rest of the catalog). The signals each kind receives
have a default (Prometheus: metrics; Loki and Graylog: logs; OTLP: all three) and an override
(`signals: [logs]`).

The CLI writes the same document, for the one-line case:

```sh
delonix telemetry send --from gdg-arvore --to loki=http://loki:3100 --to prometheus=http://prometheus:9090
```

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

The rendered configuration is a file a person can read (`delonix telemetry config`), so the
abstraction never hides what is running.

### D3. Sources the engine already knows, with no change to the app

| source | how it is collected |
|---|---|
| traces, metrics and logs the app pushes over OTLP | the collector's OTLP receiver |
| the app's Prometheus endpoint, when it has one | a scrape the engine writes from the workload's declared port (`metricsPort`, or the label the catalog settles on) |
| the engine itself | a scrape of `serve api /metrics` |
| container stdout/stderr | a file receiver on the log shim's files, with the container name, stack and image as attributes: **no** app change, **no** log driver change |
| VMs | the `node_exporter` the image already ships (`--node-exporter`), plus OTLP from inside the guest |

### D4. Each destination gets the exporter it actually speaks

| `to:` kind | signals by default | how the collector reaches it |
|---|---|---|
| `prometheus` | metrics | `prometheus_remote_write` (the destination must have the remote-write receiver on), or a scrape endpoint the collector exposes |
| `loki` | logs | OTLP/HTTP to Loki's native OTLP endpoint (there is no Loki exporter in contrib 0.161.0) |
| `graylog` | logs | OTLP to a Graylog OpenTelemetry input; `syslog` as the fallback (there is no GELF exporter) |
| `otlp` | traces, metrics, logs | `otlp_grpc` / `otlp_http` |
| `elasticsearch`, `opensearch`, `kafka`, `splunk`, `syslog` | logs (metrics where the exporter has them) | the contrib exporter of the same name |

The versions of Loki and Graylog whose OTLP endpoints this table relies on are **to be measured in
phase 1**, not assumed: the table is the intent, and the phase pins each version that passes the
canary of D5.

### D5. "Is it arriving?" is answered by the destination, not by the sender

- `delonix telemetry status` shows, per destination, what the collector has sent and failed to
  send (its own `otelcol_exporter_sent_*` and `otelcol_exporter_send_failed_*`), and the last
  error.
- `delonix telemetry probe` sends a **canary** with a unique id — one log line, one metric sample,
  one span — and **reads it back** through each destination's own query API (Prometheus
  `/api/v1/query`, Loki `/loki/api/v1/query`, Graylog's search API, the OTLP backend's when it has
  one). A destination is green only when its canary came back. A send that succeeded and a
  destination that never stored anything look the same from the sender; only the read-back tells
  them apart.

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

### D7. A local telemetry environment in one command (owner's decision: Graylog's place)

```sh
delonix telemetry stack up      # Prometheus, Loki and Grafana; the destinations of D4 pre-wired
```

Pinned images, Grafana with the Prometheus and Loki data sources provisioned, and a `Telemetry`
document pointing at them, so `telemetry probe` is green on a fresh machine.

**Decided by the owner, 2026-12-18: Graylog stays OUT of the default stack, behind
`--with graylog`.** It was decided with phase 1's figure in hand, not before it.

What phase 1 measured, on 2026-12-18, in a disposable VM the engine itself created (4 vCPU /
8 GiB, Docker 29.1.3, load **0.01** inside it against 17 on the host), reading
`memory.current` on each container's own cgroup leaf after five minutes at rest:

| component | cgroup leaf |
|---|---|
| `graylog/graylog:6.1` | **908 MiB** |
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
script that produced it beside it. **Still unmeasured from phase 1:** the OTLP inputs of Loki
and Graylog, the D5 canary read back from each destination, and the Prometheus and Grafana
versions.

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

## Phases

| phase | what | done when |
|---|---|---|
| 1 | Pin the collector, Loki, Prometheus, Grafana and Graylog versions; measure Loki's and Graylog's OTLP inputs and Graylog's memory | the canary of D5 read back from each, by hand, with the commands written down |
| 2 | `kind: Telemetry` (or the block D1 settles), the renderer, the `delonix-otel` system container, `telemetry send` and `telemetry config` | `gdg-arvore`'s logs and the engine's metrics arrive in Loki and Prometheus from one document |
| 3 | `telemetry status` and `telemetry probe` | a stopped destination turns red, and a restarted one green, without reading a log |
| 4 | The templates (D6), the `rust` exporter, the ADR-0061 amendment | a fresh `init` project arrives at the destinations with no edit |
| 5 | `telemetry stack up` (D7) | green `telemetry probe` on a machine that had none of it |
