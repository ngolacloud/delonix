# __NAME__

A JSON-API reference service in Rust (axum + tokio). It comes complete: a small
example capability (notes), inbound and outbound webhooks, health probes,
request-id / access-log / JSON-error middleware, structured JSON logging with a
per-request trace id, OpenTelemetry span export over OTLP, a Redis read-through
cache, a RabbitMQ messaging module, a single-file container stack, and a test
suite that runs with no external service.

## Run it

```sh
cargo run                 # reads .env if present; listens on :__PORT__
make check                # fmt + clippy + cargo test (what CI runs)
./scripts/smoke.sh http://localhost:__PORT__
```

Or the whole stack (app + Redis + RabbitMQ) in one command:

```sh
docker compose up -d --build        # or: delonix compose up
```

This project has **two** image recipes, and only one of them ships:

| file | what it is | who builds it |
| --- | --- | --- |
| `Dockerfile.prod` | distroless/cc, one binary, no shell, uid 65532 | `compose.yaml`, `make image`, `make publish`, `publish.yml`, `delonix app deploy` |
| `Dockerfile` | the Rust toolchain, a shell, `cargo test`, clippy | `compose.dev.yaml`, `make image-dev`, `make devbox` |

`compose.yaml` on its own runs the **production** image — the same artefact
that ships, so a local run is a rehearsal and not an approximation. The
development stack instead puts the toolchain in the container and bind-mounts
this directory over `/src`, so it compiles the code you are editing; the cargo
registry and that build's `target/` live in `./.devcache` (git-ignored), kept
apart from the host's `target/` because the two are built against different
glibc.

```sh
mkdir -p .devcache
delonix compose up -f compose.yaml -f compose.dev.yaml
make devbox                               # the same, on Docker
docker compose restart __NAME__           # after an edit
docker compose exec __NAME__ cargo test --all-targets
```

The first start of that container compiles the whole dependency graph: minutes,
once. Cargo ships no file watcher and this template pins no third-party one, so
the edit loop is an explicit restart.

`delonix compose ps` shows it, `delonix compose logs --follow` follows it and
`delonix compose down` removes it (named volumes are kept; `down -v` removes
them too). After changing the code, `delonix compose down && delonix compose up`:
Delonix's `compose up` rebuilds the image but leaves an existing container as it
is (`docker compose up -d --build` recreates it on its own).

`delonix init` generated a `.env` with real random secrets for the compose
services; it is git-ignored. `.env.example` documents every variable.

## The API

| Method | Path | Purpose |
|---|---|---|
| GET | `/api/v1/health/live` | liveness |
| GET | `/api/v1/health/ready` | readiness (503 while starting/draining) |
| POST | `/api/v1/notes` | create a note |
| GET | `/api/v1/notes` | list, newest first (`offset`, `limit`) |
| GET | `/api/v1/notes/{id}` | get one |
| POST | `/api/v1/webhooks/inbound` | signed delivery (only with `WEBHOOK_INBOUND_SECRET`) |

`api/openapi.yaml` is the contract; `tests/openapi.rs` fails the build on any
drift between it and the routes.

## Telemetry

Spans are recorded in-process always, and exported over OTLP/HTTP as soon as an
endpoint is configured — the standard variables, no project-specific switch:

| variable | what it does | default |
| --- | --- | --- |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | the collector, e.g. `http://otel-collector:4318`. Set = export on | — (no export) |
| `OTEL_SERVICE_NAME` | `service.name` on every span; overrides `SERVICE_NAME` | `SERVICE_NAME` |
| `OTEL_RESOURCE_ATTRIBUTES` | extra resource attributes, `key=value,key=value` | — |
| `OTEL_SDK_DISABLED` | `true` switches export off with the endpoint still set | — |
| `OTEL_TRACES_SAMPLER`, `_ARG` | sampling, read by the SDK | parent-based, always on |
| `OTEL_BSP_*` | batch size and schedule, read by the SDK | 5 s, 2048, 512 |

`compose.yaml` and `deploy/helm/__NAME__/values.yaml` already set the first
three, so a container started from either exports with no edit (the endpoint
differs: `otel.delonix.internal:4318` on the engine's own network,
`otel-collector:4318` in a cluster). Nothing listening there costs nothing: the
exporter connects lazily, a request is never blocked by it, and dropped batches
are reported as warnings on this process's own log.

Two things the deployment decides and the process does not overwrite:
`OTEL_SERVICE_NAME` and `deployment.environment.name`. `APP_ENV` is the
framework's MODE and stays `production` everywhere; which environment is
reporting is a different axis, and `artifacts/values-staging.yaml` is what sets
it to `staging` (`src/telemetry.rs`, `fallback_attributes`).

With export on, the id in `x-trace-id`, the id on every log line of the request
and the trace id of the exported span are the same id — `tests/export.rs` is
that sentence as a test. With export off the service makes its own W3C id, so
the logs still correlate; there is simply no trace to join them to.

The OTLP exporter brings a second `reqwest` major into the dependency tree
(`cargo tree -d`). That is deliberate: the SDK's batch processor owns an OS
thread with no tokio reactor on it, so the export call has to use a *blocking*
client and cannot share this project's async one.

## Layout

```
src/
  main.rs         composition root (config, wiring, lifecycle)
  config.rs       env -> validated Config
  notes.rs        the use cases + ports (Store, Publisher) — no I/O
  memstore.rs     in-memory Store adapter
  httpapi.rs      routing, decoding, error mapping, middleware
  webhook.rs      Standard Webhooks sign/verify, dedup, outbound dispatcher
  cache.rs        Cache port, in-memory + Redis adapters, cache-aside decorator
  messaging.rs    note.created events, publisher, consumer (RabbitMQ)
  telemetry.rs    W3C trace context, tracing spans, OTLP span export
  logging.rs      JSON logging + secret redaction
tests/            api, notes, webhook, cache, messaging, config, logging,
                  trace, export, openapi, architecture
```

The dependency direction is enforced by `tests/architecture.rs`; see
`ARCHITECTURE.md`.

## Architecture: where to take this

The shape is hexagonal on purpose, so the obvious next steps are adapter swaps,
not rewrites:

- **Persistence** — replace `memstore::InMemoryStore` with a database adapter
  implementing `notes::Store` (sqlx/Postgres). The use cases and their tests do
  not change; wire the new adapter in `main.rs`.
- **Durable webhooks/events** — add an outbox table written in the same
  transaction as the note, and have a relay publish it, for delivery that
  survives a restart (today the queue is in memory).
- **Metrics** — the service exports traces, not metrics: it registers no metric
  instruments, and `tracing-opentelemetry`'s metrics layer turns every other
  field of the event into an attribute, so turning the access log into a counter
  would publish `duration_ms` as a label — unbounded cardinality. Add explicit
  instruments (`opentelemetry::global::meter`) with the labels you chose, and a
  `MeterProvider` beside the tracer provider in `telemetry::start_export`.
- **Inbound trace context** — a request that arrives with a `traceparent` header
  starts a new trace here instead of joining the caller's. Extract it in
  `httpapi::request_context` and attach it as the span's parent.
- **The broker for real** — build with `--features amqp` and run the consumer.

### What not to do yet

- Do not reach from `notes` into HTTP, the cache, messaging, or a database
  driver — `tests/architecture.rs` will fail. Put technology behind a port.
- Do not add a second source of truth for the routes: change `api/openapi.yaml`
  and the route table together.
- Do not rely on the in-memory store, cache or dedup across replicas or
  restarts — they are per-process. Swap the adapter before you scale out.
- Do not log secrets; pass anything sensitive through `logging::redact`.

## Messaging and the broker

The publisher/consumer logic is transport-agnostic and always tested with
in-process fakes, so `cargo test` needs no broker. The real RabbitMQ glue
(lapin) is behind the `amqp` cargo feature — build the image with it to publish
and consume for real:

```sh
cargo build --release --features amqp
```

## Code quality (SonarQube)

```sh
sudo sysctl -w vm.max_map_count=262144      # once, persist in /etc/sysctl.d
docker compose --profile quality up -d      # SonarQube on :9000 + its database
make scan                                   # after the server is UP
```

## Kubernetes

`deploy/helm/__NAME__/` is a complete chart, generated with the project and
yours to keep. It installs, in one release:

| object | why |
| --- | --- |
| `Deployment` | 2 replicas, distroless image, read-only root, `drop: ALL`, three probes |
| `Service` | ClusterIP on port 80 → the container's `__PORT__` |
| `Ingress` | the public entry point; `ingress.host` is what it answers on |
| `ConfigMap` + `Secret` | the environment; generated secrets survive `helm upgrade` |
| `ServiceAccount` | with no mounted API token |
| `PodDisruptionBudget` | a node drain never takes the last pod |
| `HorizontalPodAutoscaler` | off by default (`autoscaling.enabled`) |

Check it with no cluster at all:

```bash
make chart-lint                       # helm lint
make chart-template                   # the YAML that would be applied
```

...and deploy it, image and cluster included, with one command:

```bash
delonix app deploy --name __NAME__ -e staging           # builds, loads, installs, prints a public URL
delonix app deploy --name __NAME__ -e staging --dry-run # every command it would run, and none of them run
```

### The three probes, and the `Host` header

`startupProbe` is what lets the other two be impatient: a cold start gets 60
seconds of grace, and after that a liveness failure means something is really
wrong. All three send `Host: localhost` rather than the pod IP the kubelet
would otherwise use — this service does not validate the header, but the charts are the
same shape across the templates and the ones that do (Django, Laravel) answer
`400` to their own probe without it.

### The database, and the things that are off

This template keeps notes in memory, so the chart ships with
`postgresql.enabled=false`, `migrations.enabled=false` and
`databaseRequired=false`: it installs a stateless service and nothing else.
The PostgreSQL `StatefulSet`, the migration `Job` and the host-validation
block are all in the chart, switched off — turning one on is a `--set`, not a
rewrite:

```bash
helm upgrade __NAME__ deploy/helm/__NAME__ --set postgresql.enabled=true
```

`REDIS_URL` and `RABBITMQ_URL` are unset for the same reason: the service
falls back to its in-process cache and drops outbound events, which is honest
for a first deploy.

A URL with a password goes in `secrets` or `extraEnvFrom` — never in `env`,
which becomes a ConfigMap that anything able to read the namespace can read.

## Publishing

Two different things are called "publishing". This project does both.

### The image → a registry

`.github/workflows/publish.yml` runs on a `v*` tag (and on demand) and pushes to
GitHub Container Registry. **No secret is stored**: the registry login uses the
workflow's own `GITHUB_TOKEN`, and the signature is keyless — `id-token: write`
gets a short-lived OIDC token, and cosign turns it into a certificate recording
which workflow and which commit built the image. The push also carries an SBOM
and SLSA provenance.

Anyone can check an image before running it:

```bash
cosign verify \
  --certificate-identity-regexp '^https://github.com/<owner>/<repo>/' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  ghcr.io/<owner>/__NAME__@sha256:<digest>
```

For a manual push (unsigned — `make publish` builds and pushes; `ENGINE=podman` to switch):

```bash
docker login ghcr.io                      # podman and Delonix take the same verbs
make publish                              # ghcr.io/<owner>/__NAME__:dev
make publish TAG=1.2.3                    # ...or a tag of your own
make publish PUBLISH_IMAGE=registry.example.com/team/__NAME__:1.2.3
```

### The service → the public internet

To show a running instance to someone without deploying it, Delonix opens a
tunnel — no account, no public IP, no port forwarding on your router:

```bash
delonix net tunnel expose __PORT__        # pinggy (default), prints the public URL
delonix net tunnel expose __PORT__ --provider cloudflare
delonix net tunnel expose __PORT__ --provider ngrok --token-secret ngrok-token
delonix get gateway                       # what is published right now
delonix delete gateway tunnel-__PORT__    # stop publishing
```

The tunnel forwards the **public** host name in the `Host:` header. A framework
that validates it has to be told the name, or it refuses every request while the
health probe — which answers before host validation — still reports the service
alive. `delonix net tunnel expose` prints the name and the setting to change.
