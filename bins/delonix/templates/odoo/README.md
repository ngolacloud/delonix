# __NAME__ (Odoo __TEMPLATE_VERSION__)

An Odoo stack scaffolded by `delonix init -t odoo -v __TEMPLATE_VERSION__` — the
official `odoo:__TEMPLATE_VERSION__` image plus a **PostgreSQL** container,
wired together on the Compose network with persistent volumes for both,
credentials in `.env`, and OCA's own module-authoring tooling already wired
in. Odoo can't boot without a database, so this template ships a
**`compose.yaml` stack, not a single container**. Development builds nothing:
`addons/` and `config/odoo.conf` are bind-mounted into the official image.

## Bring it up

```bash
delonix compose up                  # db first (waits until healthy), then odoo
# or, with Docker/Podman:  docker compose up -d
```

The health probe lives at `/web/health`. `config/odoo.conf` sets
`db_name = __NAME__`, so Odoo creates and initialises that database on its
first start (about ten seconds on an idle disk, minutes on a busy one;
`/web/health` answers once it is done). Open <http://localhost:__PORT__> and you
get the login page. The web database manager is off (`list_db = False`) — that
is why the database is named in the config rather than created in the UI.

**Development** — mount `./config/odoo-dev.conf` instead of
`./config/odoo.conf` in `compose.yaml` (the comment there marks the line), then
recreate the container: `delonix compose down && delonix compose up`. The
database manager is on there: open <http://localhost:__PORT__> and create as
many databases as you need.

**Staging** — mount `./config/odoo-staging.conf` the same way. It is the
production shape, not a middle point between prod and dev: same `workers = 2`,
same `list_db = False`, and `dev_mode` absent. The two differences are that
demo data is allowed (`without_demo = False`) and that the file carries a
ready `log_handler` line, commented, for raising one module's level without
raising everyone's. Verify it with
`SMOKE_PROFILE=staging scripts/smoke.sh`, which runs the production checks.

Read the mail note at the end of that file before you restore a production
dump into staging: Odoo's SMTP default is `localhost:25`, nothing listens there
inside the container, and that failure is the only thing standing between a
staging cron job and real invoices in real customers' inboxes.

### Change the factory password — before anything else

A database Odoo initialises itself has one user, `admin`, with the password
`admin`. Replace it before the port is reachable by anyone else:

```bash
printf 'env["res.users"].search([("login","=","admin")]).password = "%s"\nenv.cr.commit()\n' 'a-long-secret' \
  | delonix container exec -i __NAME__ /entrypoint.sh odoo shell -d __NAME__ --no-http
sh scripts/smoke.sh        # includes "the factory password admin/admin no longer works"
```

`/entrypoint.sh` is the official image's own wrapper: it adds the database
host and credentials from the container's environment, which a bare `odoo`
would not have.

> Heads-up: a lone `delonix container run odoo:__TEMPLATE_VERSION__` will
> **not** become healthy — Odoo needs the `db` service from `compose.yaml`.
> Always use `delonix compose up`.

## What's in `compose.yaml`

| Service / volume | Name | Purpose |
|---|---|---|
| service `db` | container `__NAME__-db` | `postgres:16`; Odoo reaches it at host `db` |
| service `__NAME__` | container `__NAME__` | `odoo:__TEMPLATE_VERSION__`, published on `__PORT__`; `addons/` and `config/odoo.conf` bind-mounted read-only |
| volume `db-data` | | PostgreSQL data (`/var/lib/postgresql/data`) |
| volume `odoo-data` | | Odoo filestore (`/var/lib/odoo`) |
| `.env` | | ONE generated Postgres password, read under both images' own env-var names (`POSTGRES_USER`/`POSTGRES_PASSWORD` for postgres, `USER`/`PASSWORD` for odoo) |

The `quality` profile adds SonarQube and its database
(`delonix compose up --profile quality`).

## Live reload in dev

`config/odoo-dev.conf` sets Odoo's own `dev_mode = all` — not a delonix
mechanism, the option Odoo itself has always shipped
(`odoo/tools/config.py`): it expands to `reload,qweb,xml`.

- **`reload`** — the server watches every addon's `.py` files and restarts
  itself on change.
- **`qweb`/`xml`** — templates and views are re-read from disk on every
  request, no restart at all.

So, with the dev config mounted: edit a Python file under `addons/`, the
server restarts itself in place; edit a view/template, refresh the browser.
With the production config, an addon or config edit lands on the next
`delonix container restart __NAME__` (Docker: `docker compose restart __NAME__`).
Nothing is rebuilt in development: the image is the official one.

## The production image

The `Dockerfile` bakes the same official `odoo:__TEMPLATE_VERSION__` image with
`addons/` and `config/odoo.conf` copied in, nothing bind-mounted:
`docker build -t __NAME__:prod .`. That is the image to ship; run it next to PostgreSQL with the same environment
`compose.yaml` gives the dev container. `compose.yaml` itself never builds it,
so development stays as above.

## Custom modules, the OCA way

Drop each module (a directory with its own `__manifest__.py`) into `addons/`.
This template ships the same module-authoring tooling a real OCA repository
runs, wired and ready:

- **`.pre-commit-config.yaml`** — OCA's own quality gate
  ([OCA/pylint-odoo](https://github.com/OCA/pylint-odoo),
  [OCA/odoo-pre-commit-hooks](https://github.com/OCA/odoo-pre-commit-hooks),
  `ruff`/`ruff-format`, `prettier`, `eslint`, plus the generic whitespace/
  merge-conflict/XML checks). Install once, then it runs on every commit:
  ```bash
  pip install pre-commit
  pre-commit install
  pre-commit run --all-files   # first run: pulls its own tool environments
  ```
- **`.pylintrc`** — the full OCA check list (loaded by an IDE so nothing is
  silently skipped); **`.pylintrc-mandatory`** — the subset pre-commit
  actually blocks on. Both pin `valid-odoo-versions=__TEMPLATE_VERSION__`.
- **`.editorconfig`** — the same indent/charset/line-ending rules OCA module
  repos use, so an editor without the OCA extensions still formats correctly.
- **`requirements.txt`/`test-requirements.txt`** — where a dependency on
  another OCA repo's addon lands (`git+https://github.com/OCA/<repo>.git@__TEMPLATE_VERSION__#subdirectory=<addon>`),
  the current convention (replaced `oca_dependencies.txt`+git-aggregator).

`compose.yaml` bind-mounts `addons/` read-only at `/mnt/extra-addons`, where
Odoo scans for modules on startup.

## Commands

| Task | Command |
|---|---|
| Up | `delonix compose up` (Docker/Podman: `docker compose up -d`) |
| Status | `delonix compose ps` |
| Smoke test | `sh scripts/smoke.sh` (dev: `SMOKE_PROFILE=dev sh scripts/smoke.sh`) |
| Logs | `delonix container logs -f __NAME__` |
| Odoo shell | `delonix container exec -it __NAME__ /entrypoint.sh odoo shell -d __NAME__ --no-http` |
| Install or update an addon | `delonix container exec __NAME__ /entrypoint.sh odoo -d __NAME__ -i <addon> --stop-after-init` (`-u` to update) |
| Run an addon's tests | `delonix container exec __NAME__ /entrypoint.sh odoo -d __NAME__-test -i <addon> --test-enable --test-tags /<addon> --stop-after-init --no-http` |
| Lint the addons | `pre-commit run --all-files` |
| PostgreSQL prompt | `delonix container exec -it __NAME__-db psql -U odoo postgres` |
| Restart after an addon or config edit | `delonix container restart __NAME__` |
| Apply an `.env`/`compose.yaml` change (recreates the containers, keeps the data) | `delonix compose down && delonix compose up` |
| Stop and remove the containers, KEEP the data | `delonix compose down` |
| Remove EVERYTHING — containers AND both data volumes (the database is gone) | `delonix compose down -v` |

Addon tests run against a database of their own (`__NAME__-test` above) so a
test run never touches the data of the one being served. `--test-tags
/<addon>` is not optional: without it a fresh database also runs the test
suites of `base` and every dependency (about a thousand tests, some of which
fail outside Odoo's own CI), and the command exits non-zero for reasons that
have nothing to do with your addon. The last log line reads `0 failed, 0
error(s) of N tests`. That name does not
match `dbfilter`, which only affects HTTP requests — the command line is not
filtered.

## Credentials

`delonix init` generated `.env` with a fresh random PostgreSQL password, once;
it is git-ignored, never baked into an image, and `init` never overwrites it.
That ONE password feeds the `db` service (`POSTGRES_PASSWORD`) and Odoo's
connection (`PASSWORD`) — rotate it in `.env` and recreate the stack
(`delonix compose down && delonix compose up`). PostgreSQL only reads
`POSTGRES_PASSWORD` when it creates its data volume, so on an existing database
change the role's password with `ALTER ROLE` first.

## Production hardening already in `config/odoo.conf`

`db_name`/`dbfilter` (one database, named), `list_db = False`,
`proxy_mode = True`, `without_demo = True`, per-worker memory/CPU/request
limits, and logging to stdout — see the file itself for the reasoning behind
each. `workers = 0` ships as the safe default for a small deployment; size it
to `(2 * cpu_cores) + 1` once you outgrow it.

`proxy_mode = True` means Odoo trusts `X-Forwarded-*` headers. That is only
safe behind a reverse proxy that sets them. `compose.yaml` publishes
`__PORT__` as `"__PORT__:8069"`, which Docker binds on every interface: write
`"127.0.0.1:__PORT__:8069"` to keep it on this machine. Put a proxy in front
(`delonix init -t nginx` is one) before exposing it; Odoo itself sends no
security headers and does not terminate TLS.

## What this template does not do

- **It does not migrate a filestore volume written as root.** The official
  image runs Odoo as its own `odoo` user. A filestore volume (`odoo-data`) that
  an earlier run filled as root keeps its owner, and Odoo then cannot write to
  it. Remove the volume, or fix its ownership from a one-off container running
  as root.
- **It does not let Odoo write into `addons/` in development.** A bind mount
  keeps the ownership your host gave it; Odoo reads your addons and does not
  write there.
- **No OpenTelemetry.** Odoo has no built-in exporter; what you get is its
  own log on stdout (`delonix container logs`), one line per request with
  timing and query counts.
- **No backups.** The data is in the `db-data` and `odoo-data` volumes, and
  `delonix compose down -v` deletes both. Archive first:
  `delonix backup create container __NAME__-db` (and `__NAME__`).
- **The first production start can outlast `--up`.** `delonix init --up`
  waits a bounded time for `/web/health`; on a very busy disk the database
  initialisation can take longer, `--up` then reports a failure, and Odoo
  finishes on its own — check with `sh scripts/smoke.sh`.

## Tests and CI

```bash
pre-commit run --all-files    # pylint (OCA rules), ruff, prettier, XML checks
sh scripts/smoke.sh           # against a running instance
```

`pre-commit` is what `.github/workflows/ci.yml` and `.gitlab-ci.yml` both run.
It covers the addons you write under `addons/`; the Compose/CI glue this
template generates is excluded in `.pre-commit-config.yaml`, because those
files are not addon code.

Addon TESTS need a live database and are deliberately not in that gate — run
them with `--test-tags /<addon>` against a running instance (above).

`sonar-project.properties` is ready for a `sonar-scanner` run; `CONTRIBUTING.md`
has the branching model, Conventional Commits and SemVer.

## Architecture: where to take this

**A rule before the menu: an architecture no test enforces is not an
architecture, it is an intention.** This project ships one — `pre-commit run --all-files` (OCA's own rules), run in CI — and the
paths below each say what changes *in that test*. Move the folders without
moving the test and the dependency direction is back to where it was within a
few sprints.

### What this project is today

An Odoo deployment, not an application you wrote: the ERP is the image, the
database and the network are in `compose.yaml`, and `addons/` is where
YOUR code goes. The architectural decisions here are about what belongs in an
addon, what belongs outside Odoo, and how you keep upgrades survivable.

### Path 1 — one addon per bounded area

An addon is already a module boundary with a manifest and declared
dependencies. Use it: one addon per area, depending on the standard modules and
on each other explicitly. *Patterns:* Module per area, explicit dependency in
`__manifest__.py`. **Do not create one `custom` addon that grows forever** — it
is the single most common Odoo mistake and it makes every upgrade a rewrite.

### Path 2 — extend, do not fork

Inherit (`_inherit`, view inheritance) instead of copying standard code.
*Patterns:* Open/closed by inheritance, delegation. *The sign you chose wrong:*
an upgrade of Odoo means re-applying your diffs by hand.

### Path 3 — integrations outside the ERP

For anything that is not an ERP concern — a public API, a high-traffic
front-end, a heavy integration — put a separate service beside Odoo on the same
Compose network and talk to it over its API, rather than growing an addon that
serves HTTP to the world. *Patterns:* Anti-corruption layer, Outbox for events
leaving Odoo. **Keep the ERP's web surface private**; the templates `nginx` and
`haproxy` are the edge for anything public.
### Choosing

| If your problem is… | Go to | The sign you chose wrong |
|---|---|---|
| "a CRUD endpoint takes all afternoon" | nothing — the layout is not the problem | you are adding folders and the endpoint still takes all afternoon |
| "I cannot test a rule without a database" | you already have the answer: keep rules off the adapters | a unit test that needs Docker |
| "two features keep breaking each other" | modular: one folder per bounded area, public surface only | a fix in one area ships a regression in another |
| "the read path and the write path pull in opposite directions" | split the read model (CQRS), with a number to back it | two models to keep in step and nobody remembers why |
| "this side effect does not belong in the request" | events + outbox | the user waits for something they did not ask for |
| "two teams block each other on every deploy" | separate services — AFTER the modules are clean | a deploy of one service breaks another |

### What not to do yet

- **Do not add a layer because it reads well.** Every indirection is paid on
  every change; add one when a concrete change is hard, not before.
- **Do not go distributed to get modularity.** A module boundary that a test
  enforces gives you the decoupling; a network hop gives you retries,
  timeouts, partial failures and a tracing bill.
- **Do not let the persistence shape the rules.** The moment a use case
  mentions a column name, the next storage decision is a rewrite.
- **Do not change the architecture and the architecture test in different
  commits.** They are one change.

See also the local [ARCHITECTURE.md](ARCHITECTURE.md) for this project's current rules.

## Troubleshooting

- **"Odoo database manager has been disabled"** — you are on the production
  config and `db_name` does not name an existing or creatable database; check
  `config/odoo.conf` and the container log.
- **`invalid addons directory '/mnt/extra-addons', skipped`** in the log —
  `addons/` has no module yet. It goes away with the first directory that has
  an `__init__.py` and a `__manifest__.py`.
- **The Odoo container exits right after a host reboot** — PostgreSQL was
  still recovering and the image's entrypoint gave up waiting; `restart:
  always` in `compose.yaml` starts it again.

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

For a manual push (unsigned):

```bash
docker login ghcr.io                                   # podman and Delonix take the same verbs
docker build -t ghcr.io/<owner>/__NAME__:dev .
docker push ghcr.io/<owner>/__NAME__:dev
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
