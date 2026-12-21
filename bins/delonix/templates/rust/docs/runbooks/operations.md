# Operations runbook

## Health and readiness
- `GET /api/v1/health/live` — the process answers. Used by the container
  `HEALTHCHECK`.
- `GET /api/v1/health/ready` — 200 only when ready; 503 while starting or
  draining. Point the load balancer here.

## Configuration
All configuration is environment variables (see `.env.example`). A bad value
stops the process at startup with every problem listed at once — read stderr.

## Graceful shutdown
On `SIGTERM`/`SIGINT` the service: marks readiness `draining` (so the balancer
stops routing), waits `DRAIN_DELAY`, finishes in-flight requests, then drains
the outbound webhook queue within `SHUTDOWN_TIMEOUT`. `STOPSIGNAL SIGTERM` and
the exec-form `ENTRYPOINT` (the binary runs directly, no shell wrapper) make
sure the signal reaches the process as PID 1.

## Logs and tracing
Structured JSON on stdout. Every line emitted while handling a request carries
its `trace_id` and `request_id`; the same trace id is echoed on the response
(`x-trace-id`) and on the outbound webhook (`traceparent`), so one request is
one trace end to end.

The spans are also EXPORTED, over OTLP/HTTP, whenever
`OTEL_EXPORTER_OTLP_ENDPOINT` names a collector — which `compose.yaml` and the
Helm values already do (ADR-0124 D6), so a deployed container exports without
any edit. With export on, that `trace_id` is the exported span's own id, so the
log line and the trace are the same trace. A ready-made dev collector is in
`deploy/otel-collector.yaml`; `OTEL_SDK_DISABLED=true` switches export off with
the endpoint still set.

Export failures never fail a request. The SDK logs them on this process's own
stdout, as `Export.Failed.Exhausted` (target `opentelemetry-otlp`) and
`BatchSpanProcessor.ExportError` (target `opentelemetry_sdk`) — those lines mean
telemetry was dropped, not that the service is unhealthy. See README.md for the
full variable list.

## Cache
`REDIS_URL` turns on the read-through cache; unset uses an in-process cache. A
down Redis is a slow path, never an error — every lookup falls through to the
store and the outage is logged once.

## Messaging
`RABBITMQ_URL` turns on publishing/consuming `note.created`. The broker glue is
behind the `amqp` cargo feature; a binary built without it logs a warning and
runs with messaging off. The work queue dead-letters poison and
retry-exhausted messages to `notes.created.dead` — inspect it there.

## SonarQube
`vm.max_map_count=262144` on the host, then `docker compose --profile quality
up -d` and `make scan` once `GET :9000/api/system/status` is `UP`.
