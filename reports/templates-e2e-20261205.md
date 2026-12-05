# Every template, `init` to `app deploy`: what was measured on 2026-12-05

This is a record of a moment, not documentation. It describes what thirteen
`delonix init` templates did on one machine on 2026-12-05, against one
Kubernetes cluster, with one binary. Where it names a defect, the defect was
reproduced; where it names a fix, the fix is in the same branch as this file.
Nothing here should be read as a statement about the present state of the
tree — read the code for that.

## What was run

For each of the 8 **application** templates (django, fastapi, go, rust, node,
nestjs, nextjs, laravel):

1. `delonix init <dir> -t <template> --name <template>demo`
2. a check that no placeholder (`__NAME__`, `__PORT__`, `__MODULE__`,
   `__TEMPLATE_VERSION__`, `__TLS_PORT__`, `__DISTROLESS_REGISTRY__`) survived
   anywhere in the generated project
3. `delonix app deploy <name> --cluster e2e-lab --engine docker`, in a process
   group of its own
4. the readiness-probe path read **from the rendered Deployment**, not guessed,
   then two requests from outside the machine against the public tunnel URL
5. a real `kill -INT -<pgid>` — the signal a terminal sends on Ctrl-C — and a
   check that the tunnel row is gone afterwards
6. `helm uninstall`

For each of the 5 **service/edge** templates (nginx, haproxy, httpd, odoo,
wordpress), which ship no chart:

1. `delonix init`, same placeholder check
2. `delonix app deploy`, which must **refuse**, naming the template
3. `docker compose up -d --build`, a wait for the project's own container to be
   `running`, then HTTP (and HTTPS where published) from the host
4. `docker compose down -v`

The cluster was `e2e-lab`, Kubernetes 1.37, created by `delonix cluster create`
on this host. It has no default StorageClass, which matters below.

## The result

With every fix below in place, **13 of 13 templates** complete the cycle.

The battery was run twice: once on the branch as first written, and again after
rebasing it onto a `develop` that had meanwhile changed 118 chart files and 8
`Dockerfile.prod` across the templates. The numbers below are the second run,
and they match the first in every cell. The first run is not quoted here,
because it described a tree that no longer exists.

The 8 application templates, each from `delonix init` to a public URL that
served the application, with the readiness path read from the rendered
Deployment and the probe made from outside the machine:

| Template | Replicas | Probe over the public URL | `/` | Tunnel removed on Ctrl-C |
|---|---|---|---|---|
| go | 2/2 | 200 | 404 | yes, no row left |
| node | 2/2 | 200 | 404 | yes |
| nestjs | 2/2 | 200 | 404 | yes |
| nextjs | 2/2 | 200 | 200 | yes |
| fastapi | 2/2 | 200 | 404 | yes |
| django | 2/2 | 200 | 200 | yes |
| rust | 2/2 | 200 | 404 | yes |
| laravel | 1/1 | 200 | 404 | yes |

`404` on `/` is the expected answer: those templates are APIs whose routes
live under `/api/v1`. django and nextjs serve `/` as well.

The 5 service/edge templates, each refusing `app deploy` by name and then
serving over compose:

| Template | `app deploy` | HTTP | HTTPS |
|---|---|---|---|
| nginx | refused, names the template | 308 → HTTPS | 200 |
| httpd | refused | 308 → HTTPS | 200 |
| haproxy | refused | 308 → HTTPS | 200 |
| odoo | refused | 303 to the login page | not published |
| wordpress | refused | 302 to the installer | not published |

No placeholder survived in any of the 13 generated projects.

One thing the order of the work showed: laravel needed **three** successive
fixes, and each was invisible until the one before it was in place. The build
had to succeed before the crash-loop could be seen, and the orphan command had
to go before the `execve` refusal surfaced. A template is not proven by a
deploy that got further than last time; it is proven by a deploy that ends with
a request served.

## Seven defects, all of them blocking a deploy or a start

Each was found by running the thing, not by reading it. None was catchable by
the repo's gates, and the reason is structural: `make check` compiles on the
host. It never builds a production image and never starts one.

### 1. rust shipped an image whose binary did nothing

`delonix init -t rust` built a production image carrying a 343 KB binary with
no `axum`, no `tokio` and no route in it. It exited 0 without listening, so the
Deployment never became Available and `app deploy` ended without a URL.

`Dockerfile.prod` builds dependencies in their own layer from a `fn main() {}`
stub — the right idiom. But the `COPY . /src` that follows preserves the build
context's mtimes, and the files a freshly scaffolded project carries are *older*
than the artefact that stub layer just produced. Cargo compares mtimes, judges
`target/release/<name>` current, skips the build, and the `cp` copies the stub.

Fixed by `cargo clean --release -p <name>` after the `COPY`: this crate's
artefacts and no others, so the dependency layer still earns its keep.

### 2. laravel's production image did not build at all

The `composer` stage failed outright:

    php-amqplib/php-amqplib require ext-sockets * -> it is missing from your system

The vendor stage runs inside `composer:2`, whose PHP has no ext-sockets, while
`php-amqplib` — pulled in by the RabbitMQ queue connection the template
declares — requires it. Composer was resolving against the *build* PHP instead
of the PHP the application runs on; that one, FrankenPHP, installs it
(`install-php-extensions pcntl redis sockets`) in both the dev and the prod
image.

Fixed in `composer.json` by declaring the runtime's platform in
`config.platform` — where `php: 8.4.1` already sat for the same reason — plus
ext-pcntl, ext-redis and ext-sockets.

### 3. the chart generated TWO database passwords on a first install

A fresh `helm install` left the application holding a password the database
never had. `app deploy` of a django project ended with:

    Job/default/djangodemo-migrate-1 not ready. status: Failed
    Available: 0/2

Two templates need the password — the Secret the application reads
(`DATABASE_URL`) and the Secret the postgres StatefulSet reads
(`POSTGRES_PASSWORD`) — and each called `app.keepSecret` independently. That
helper reuses the value already in the cluster through `lookup`; on a **new**
install `lookup` finds nothing, so both calls fall through to
`randAlphaNum 50` and return different strings. On `helm upgrade` the two
agreed, which is why the defect survived: it only shows on the first install.

Visible with no cluster at all. Before:

    POSTGRES_PASSWORD: "tDtWmwhjI3g2eyj3l7RC009ncZhgNereKIjKvqZp0pgyQrO8Uz"
    DATABASE_URL: "postgres://djangodemo:r3eLMQYg4Uh5QQI3FeTzpagdhoMuDgnI5yRYVFPlXebTAYREVt@…"

Fixed by `app.dbPassword`, which generates at most once per render and memoises
in `.Values`, the one map every template of a render shares. Measured before
and after on all seven charts that ship postgres. It hit django on every
install, because django is the only template with `postgresql.enabled: true`;
in the other six it was latent, waiting for whoever turned postgres on. The
laravel chart has no postgres and was never affected.

### 4. the application's Service also selected the database pod

`app deploy` printed a public URL that answered nothing — `curl` returned 000 —
with the Deployment fully ready. The log said:

    error: Pod 'djangodemo-postgresql-0' does not have a named port 'http'

The Service, the Deployment and the PodDisruptionBudget selected on
`app.selectorLabels`, i.e. `app.kubernetes.io/name` and `/instance`. The
PostgreSQL StatefulSet's pods and the migrate Job's pod carry those two labels
as well, plus a `component`, and a selector matches on a **subset** — so the
application's Service covered the database. `kubectl port-forward svc/<name>`
resolves the Service's *selector* to a pod, not its endpoints, and picked the
database; that port-forward is what carries the tunnel.

Measured on the same cluster, the PDB reported `expectedPods: 4` — the two
replicas plus the database and the finished migrate pod — so the disruption
budget was computed over the wrong set, and node drains with it.

Real Service traffic was **not** misrouted, and that is said here so the
finding is not read for more than it is: the endpoint controller puts a pod
with no port named `http` into an EndpointSlice of its own with `ports: null`,
which kube-proxy ignores. Measured: two slices, and 30 of 30 in-cluster
requests served by the application.

Fixed with `app.serverSelectorLabels` (the selector labels plus
`app.kubernetes.io/component: server`) on the Service, the Deployment and the
PDB, and `component: migrate` on the migrate Job's pod. Every workload in the
release now has a component of its own.

A Deployment's `spec.selector` is immutable, so carrying this chart into an
already-installed release needs
`kubectl delete deploy <name> --cascade=orphan` before the upgrade. The chart
travels inside the generated project, so a project generated before this change
is unaffected until someone updates its chart by hand.

### 5. laravel crash-looped in production

With the image building, the pod restarted without end and `app deploy` gave
up on `Available: 0/1`. The `app` container said:

    Class "App\Models\User" not found
    at app/Console/Commands/CreateAdminUser.php:21

`docker/entrypoint.sh` ran `php artisan admin:create-user` at startup, and the
command used `App\Models\User` — a class this template does not have. The
template is an API: it ships `Note` and `WebhookReceipt`, no `users` table, no
user migration, no authentication, no Sanctum, and no route that asks for an
identity. There was nowhere for that administrator to sign in.

The idea came from the django template, where it is correct: there
`django.contrib.auth.models.User` exists out of the box and `/admin/` is there
to use it. Only production broke, because `entrypoint.dev.sh` never called the
command — the development path passed.

Fixed by removing the orphan command and its call. Adding authentication to a
template that has none would be inventing a feature nobody asked for; what was
missing was coherence.

### 6. laravel's binary could not be executed under a hardened securityContext

With the image building and the orphan command gone, the container still
restarted without end:

    /app/docker/entrypoint.sh: 27: exec: frankenphp: Operation not permitted

The official FrankenPHP image ships its binary with
`cap_net_bind_service=ep`, so it can bind :80. A file carrying capabilities
cannot be `execve`d under `no_new_privs` — and `no_new_privs` is precisely what
`allowPrivilegeEscalation: false` sets. The chart sets it, alongside
`capabilities: drop: [ALL]` and `readOnlyRootFilesystem: true`, and is right to:
the hardening is not the fault.

Nor does the capability buy anything here. The Caddyfile listens on
`{$PORT:__PORT__}`, which in this template is 8000 — well clear of the 1024
that would need it. Removed from both runtime stages with `setcap -r`, rather
than weakening the pod to accommodate it. Set PORT below 1024 and it has to go
back, in both places.

Only production broke: compose does not set `no-new-privileges`, so the
development path passed throughout.

### 7. a destroyed cluster's published port poisoned the next one

`delonix cluster create` failed because a host port publication left behind by
a destroyed cluster still pointed at the old node address, so the new cluster's
API server was unreachable through it — `readyz` never answered. No explicit
`--api-port` was involved, which is broader than the earlier audit describes.

Proven by `net netns unpublish` followed by `net netns publish --ip <the real
node IP>`, which restored `readyz=200`, and by a clean destroy-then-create
succeeding afterwards. **Not fixed in this branch** — it is an engine defect,
not a template one, and it is recorded here so it is not lost.

## A smaller finding

On the error path, `app deploy` leaves its tunnel row behind in `Stopped`
state instead of removing it; the Ctrl-C path removes it correctly. Measured:
after two failed deploys, `delonix get gateway` listed two `Stopped` rows.
Also not fixed here.

## Two inconsistencies worth a note, not a fix

- `nginx`, `httpd` and `haproxy` publish their compose ports on `127.0.0.1:`,
  so only the machine itself. `odoo` and `wordpress` publish on every
  interface, which puts a development stack on the local network. The three
  edge templates have the better default.
- `delonix app deploy` refuses a service template with a message that is worth
  keeping as it is — it names every application template and every service
  template, so the reader learns the distinction from the refusal itself:

      error[DX-1000] invalid argument: app deploy: <dir> has no deploy/helm/ —
      this command deploys a project `delonix init` generated from an
      application template (django, fastapi, go, rust, node, nestjs, nextjs,
      laravel); the service templates (nginx, haproxy, httpd, odoo, wordpress)
      ship no chart

## Errors in the measurement, and what they cost

Said plainly, because a test harness that lies is worse than no harness.

- **All five service templates were first reported `ok` when none of them had
  started.** Host ports 8080, 8443 and 8069 were held by processes unrelated to
  this work (a rootless nginx container, the host's own nginx, and an Odoo
  belonging to another project). Every compose stack failed to bind, and the
  `200` the harness measured came from the unrelated nginx answering on 8080.
  The runner also read its port number out of a *comment* in compose.yaml, and
  wrote `ok` without ever looking at the HTTP code. Re-run with the host side
  of each published port shifted by +20000, and with a verdict that reads the
  code, all five pass for real.
- **django was first reported `ok` with probes of 000.** Same cause: the
  verdict was "a URL appeared", not "the URL served the application". That is
  what hid defect 4 for a round.
- **rust was first reported as failing for a reason that was the harness's.**
  The wait for the public URL was 600 s; the rust image takes about ten and a
  half minutes to build, so the runner's own `kill -INT` cancelled the helm
  install. The window is now 2400 s. That first rust row was deleted, not
  explained away.

## What was not verified

- No template was exercised under load, over time, or across a node restart.
- Persistence was off throughout: the cluster has no default StorageClass, and
  `app deploy` detects that and installs with persistence disabled, which it
  warns about. The persistent paths of these charts are therefore untested here.
- TLS was not exercised end to end; the tunnel terminates it.
- The 5 service templates were proven through `docker compose`, not through
  `delonix compose`.
- Defect 7 and the gateway row are recorded, not fixed.
- One host, one cluster, one architecture, one day.
