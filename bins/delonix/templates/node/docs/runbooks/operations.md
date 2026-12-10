# Operations runbook — __NAME__

## Start
- Local: `pnpm dev` (watch mode) or `pnpm build && pnpm start`. Expect a `Server listening` log line.
- Compose: `delonix compose up` (Docker/Podman: `docker compose up -d --build`);
  it builds the image from `Dockerfile.prod` — the distroless one that ships — and
  starts the app with its Redis and RabbitMQ.
- Development stack (pnpm and `tsx watch` in the container, over the bind-mounted
  source): `delonix compose up -f compose.yaml -f compose.dev.yaml`, or `make devbox`.
- A cluster: `delonix app deploy --name __NAME__` — image, chart, cluster and a public URL.
- Healthy when `GET /api/v1/health/ready` is 200.

## Common failures
| Symptom | Check |
|---|---|
| process exits at start | the `fatal: configuration:` error lists each bad variable |
| ready stays 503 `starting` | the listener did not come up — look for a bind error |
| ready 503 `draining` | a SIGTERM was received; the process is stopping |
| 413 on requests | body over `HTTP_MAX_BODY_BYTES` |
| `webhook delivery failed` logs | receiver down or answering 4xx; see `webhook.deliveries{outcome}` |
| `webhook queue full` logs | receiver slower than note creation; events are being dropped |

## Observability
Run a local collector and point the service at it:
```bash
docker run --rm -p 4318:4318 -v "$PWD/deploy/otel-collector.yaml:/etc/otelcol-contrib/config.yaml:ro" \
  otel/opentelemetry-collector-contrib:0.161.0
OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318 pnpm start
```
Send a request, copy `trace_id` from its log line, and find the same id in the
collector output (`Traces … trace_id`). Stop the collector: the service keeps
serving; only export fails (logged by the SDK).

## Shutdown
SIGTERM (what `delonix container stop` sends) or SIGINT. Order: readiness 503 →
`DRAIN_DELAY` → in-flight requests finish → webhook queue drains → telemetry
flushes. All bounded by `SHUTDOWN_TIMEOUT`; exit 0 on a complete stop, 1 when
the deadline cut it. A second signal kills immediately.

## Deploy and roll back
Build a new tag (`docker build -t __NAME__:<version> --build-arg VERSION=<version> .`),
set `image:` of the `__NAME__` service in `compose.yaml` to that tag, then
`delonix compose down && delonix compose up` (Delonix's `compose up` leaves an
existing container as it is; `docker compose up -d` recreates it on its own).
To roll back, put the previous tag back and do the same. State is in memory,
so a restart empties it — expected for the example.
