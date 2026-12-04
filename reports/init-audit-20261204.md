# `delonix init` and the 13 templates — a measured audit

**Date:** 2026-12-04 · **Binary:** `delonix 0.2.1` (`64e25e73e`, +57 commits since v0.2.1, built 2026-12-04)
**Method:** everything below was **run**, not read. The 13 templates were generated
(`delonix init <dir> -t <t> --name demo-<t>`), the Django one was installed, migrated, put
to serve and exposed to the internet through all three tunnel providers. Every finding
carries the command that reproduces it.

> This report is a record of a moment, not current documentation. It is in `reports/` for
> that reason: the paths and line numbers it cites were true on 2026-12-04, and some of
> the code it describes has since been fixed — §7 and the three addenda say which.

---

## 0. The state of this analysis (updated 2026-12-04, after P0)

**P0 was implemented and measured**; see §7. Two things changed in the report itself:

- **G2 is withdrawn.** I had recommended putting `delonix-manifest.yaml` in the templates.
  That is wrong: it contradicts an **owner decision of 2026-12-02** (commit `53d3536b`,
  PR #1116 — "templates come up from `compose.yaml` only"), which deliberately removed
  `Delonixfile`, `delonix-manifest.yaml` and `delonix-tunnel.yaml` from the 13, because
  they were a second description of the same project that only Delonix could read. A test
  guards it (`no_template_ships_the_delonix_glue`) — and that test is what caught me.
- **A new bug, B9**, found by the gate P0 added (see §7).

---

## 1. Verdict

The engine is good; what fails is the **seam** between the engine and what it generates.

| Layer | State |
|---|---|
| Generating the 13 templates | ✅ 13/13 generate, `rc=0`, no orphan placeholders, git `main` with one commit |
| Input validation (`--name`, `-v`) | ✅ correct refusals, with an actionable message |
| Manifest detection | ⚠️ correct about what it covers; **lies** about what it does not |
| `delonix net tunnel` (the *publish*) | ✅ pinggy, ngrok and cloudflare all measured working, clean lifecycle |
| The generated apps **behind** the tunnel | ❌ serve 400 on every real route |
| The generated app's CI | ❌ Django: red at commit 1 |
| Django for web development | ❌ admin routed but without static files |
| README as onboarding | ⚠️ excellent as reference, weak as onboarding; 3 false statements |
| Cloud-native posture | ⚠️ exemplary image; zero Kubernetes manifests, zero delonix manifests |

**What compromises production, in order:** B1 (red CI), B2 (`--up` does not exist, cited in
23 files), B3 (tunnel + app = 400), B5 (`compose.yml` ignored), G1 (`.env` with secrets in
a repo with no `.gitignore`).

---

## 2. Bugs

### B1 — The generated Django project is born with a red CI ❌ *critical*

`make lint` — which the generated `ci.yml` runs — **fails on the freshly created project**:

```
$ delonix init /tmp/x -t django --name demo-django && cd /tmp/x && make check
uv run ruff format --check .   → 70 files already formatted
uv run ruff check .
S606 Starting a process without a shell
  --> docker/launch.py:91:5
Found 1 error.
make: *** [Makefile:17: lint] Error 1
```

Everything else passes: `fmt-check` ✅, `migrations-check` ✅ (*No changes detected*),
`deploy-check` ✅ (*0 issues, 1 silenced*), `pytest` ✅ **114 passed in 1.30s**. Only the lint.

**Root cause:** `pyproject.toml` pins `django==5.2.*` with surgical care but leaves
`ruff>=0.9` floating. The `uv lock` that `init` runs resolves today to **ruff 0.17.6**,
whose `S606` rule (new in the `S` ruleset) flags the `os.execv` at `docker/launch.py:91` —
which is *exactly* the point of ADR-0003 (the launcher `exec`s so gunicorn inherits PID 1).

**Two fixes, both needed:**
1. `# noqa: S606` on line 91 with the reason (deliberate `exec`, argv does not come from
   input), or `"docker/launch.py" = ["S606"]` under `[tool.ruff.lint.per-file-ignores]`.
2. **Pin the linter**: `ruff==0.17.*` (django) and `ruff==0.17.*` (fastapi, today `>=0.16`).
   A linter with an open lower bound is a CI that breaks itself over time — and `uv.lock`
   does not protect you, because it is generated at `init` time.

> Suggested standing rule: a test in `bins/delonix/tests/` that generates each template and
> runs its own `check`. It is the only gate that catches this class of regression.

### B2 — `delonix init --up` does not exist, and 23 generated files tell you to run it ❌

```
$ delonix init . --up
error: unexpected argument '--up' found
```

The flag exists on `stack init`, not on `init`. It is cited **23 times across 23 files** of
the templates — 8 of them as a README instruction:

```
go/README.md:189      …`delonix init --up` recreates it too).
odoo/README.md:185    - **The first production start can outlast `--up`.** `delonix init --up`…
nginx|httpd|haproxy/README.md:54-55
nestjs:219 nextjs:250 node:203
+ 13 header comments in compose.yaml and Dockerfile
```

**Fix (3 lines):** `init` already forwards everything else to `stack::init_for`, whose
signature is `(…, up: bool, edge)` — and `init.rs` passes `false` by hand at both call
sites (`bins/delonix/src/cmd/init.rs`). Add `--up` to `init` and propagate it. The worse
alternative is rewriting 23 files.

### B3 — The tunnel publishes the app, and the app refuses every route ❌ *this is the "publish" failing*

The tunnel itself is **good**. Measured, with Django serving on `:8111`:

| Provider | Command | Public URL | Result |
|---|---|---|---|
| pinggy | `net tunnel expose 8111` | `https://ikbgd-…free.pinggy.net` | ✅ `running (origin ready)` |
| cloudflare | `… --provider cloudflare` | `https://obtained-…trycloudflare.com` | ✅ `running` |
| ngrok | `… --provider ngrok` | `https://repose-…ngrok-free.dev` | ✅ `running (origin ready)` |

`get gateway`, `describe gateway` and `delete gateway` ✅ — and `delete` **really does** kill
the agent (verified: PID gone, `trycloudflare` turns into error 1033, `tunnels/` empty).

**But the app behind it answers like this, on all three providers:**

```
/api/v1/health/live   → 200  {"status": "alive"}
/api/v1/notes         → 400  {"error":{"code":"bad_request",…}}
/admin/               → 400  {"error":{"code":"bad_request",…}}
```

**Cause:** `config/env.py:26` → `DEV_ALLOWED_HOSTS = ("localhost","127.0.0.1","[::1]")`.
The tunnel delivers a random public `Host:`; Django rejects it with `DisallowedHost` → 400.

**What makes this worse than a 400:** `core.middleware.health_probes` runs *before* host
validation (by design, and documented). So **the health check lies**: the probe says 200
and the service serves nothing. Whoever publishes sees green and a dead site.

**Fix, on both sides:**

*In the engine* — `net tunnel expose` knows the public hostname and does not use it to help.
Add the allowlist note to the output, because the user has no way to guess it:
```
tunnel/t-pinggy: running — https://ikbgd-….free.pinggy.net
note: frameworks with a Host allowlist need this name:
      Django  → ALLOWED_HOSTS=ikbgd-….free.pinggy.net  + TRUSTED_PROXY
      Next.js → allowedDevOrigins   Laravel → APP_URL   WordPress → WP_HOME/WP_SITEURL
```
*In the templates* — have `ALLOWED_HOSTS` accept the tunnel host under
`APP_ENV=development` (e.g. the suffixes `.free.pinggy.net`, `.trycloudflare.com`,
`.ngrok-free.dev`, behind an explicit variable such as `TUNNEL_HOSTS=auto`), **never** in
`production`. And document the `ALLOWED_HOSTS` + `TRUSTED_PROXY` pair in the onboarding
section — without `TRUSTED_PROXY`, production's `SECURE_SSL_REDIRECT` enters a redirect
loop behind an HTTPS tunnel.

### B4 — "detected an empty directory" said about directories that are full ❌

`detect()` falls through to the final `Detection::generic("an empty directory")` for
anything it does not recognise. Measured:

```
maven    (pom.xml + src/main/java/App.java)   => detected an empty directory → generic scaffold
gradle   (build.gradle.kts, settings.gradle)  => detected an empty directory → generic scaffold
gemfile  (Gemfile, config.ru)                 => detected an empty directory → generic scaffold
dotnet   (App.csproj, Program.cs)             => detected an empty directory → generic scaffold
```

Two failures in one: the *evidence* is false — and the module promises the opposite in its
own doc comment ("*Printed, so the guess is auditable*") — and the `unknown` path is
skipped, so the user does **not** get the useful warning (`pass -t <template> to choose one`).

**Fix:** distinguish "empty directory" from "not recognised". If `read_dir` returns entries,
return `Detection::unknown("no known manifest (pom.xml/Gemfile/*.csproj/… are not
supported)")` with a list of what was seen.

### B5 — `compose.yml` is not recognised → the two sources of truth the code says it avoids ❌

`detect()` tests `docker-compose.yml`, `docker-compose.yaml` and `compose.yaml`, but **not
`compose.yml`** — which is a canonical name in the Compose Specification. Measured:

```
$ ls && delonix init . --name probe2
compose.yml
…
$ ls -a
cluster-kind.yaml  compose.yml  Delonixfile  delonix-manifest.yaml  .dockerignore  README.md
```

The result: a `delonix-manifest.yaml` written next to an existing `compose.yml` — literally
the scenario the code comment says it prevents ("*generating a parallel manifest here would
leave the project with two sources of truth*"). With `compose.yaml`, the same project is
correctly refused.

**Fix:** one line — add `"compose.yml"` to the condition. And the test
`a_vmfile_and_compose_do_not_fall_into_the_generic_scaffold` should cover all four names.

### B6 — The compose evidence names the wrong file ⚠️

With `compose.yaml` present:
```
warning found docker-compose.yml — this project already runs natively with `delonix compose up`
```
`Detection::generic("docker-compose.yml")` hardcodes the string instead of using the file it
found. Same class as B4: the evidence printed is not the evidence.

### B7 — The Django and FastAPI READMEs state the opposite of what `init` does ⚠️

`init` **does generate** the lockfile (output: `generated uv.lock`; measured: 135,647 bytes).
The generated READMEs say the opposite:

```
django/README.md:44   The template ships no `uv.lock` because `-v` changes the dependency ranges;
django/README.md:31   uv lock   # writes uv.lock — COMMIT IT (CI installs with --locked …)   ← Quickstart step 1
fastapi/README.md     `uv.lock` is not generated by `delonix init` (it never runs a package manager)
```

The last one is factually false: `init` does run the package manager — it generated
`uv.lock` (django, fastapi), `pnpm-lock.yaml` (node, nestjs, nextjs) and `Cargo.lock`
(rust). The first Quickstart step is noise, and the sentence teaches the user a wrong mental
model of the tool.

### B8 — `done. Full project in ..` ⚠️ cosmetic, but it is the last line anyone reads

```
$ cd dir && delonix init .
done. Full project in .. Now:
```
`"in {dir}."` with `dir="."` gives `in ..`, which reads as *the parent directory*. Resolve
`dir` to an absolute path (or say "in the current directory") before formatting.

---

## 3. Gaps

### G1 — `.env` with secrets in a repo with no `.gitignore`: only a warning 🔴 *security*

When adopting an existing project (measured, a Fastify app with its own history):

```
warning .env holds generated passwords and this project's .gitignore does not list it
        — add `.env` to .gitignore before the next commit
$ git status --short
?? .env            ← 1392 bytes, mode 0600, 5 generated secrets
$ cat .gitignore
cat: .gitignore: No such file or directory
$ git add -A --dry-run | grep -c '\.env'
1
```

The rest of the adoption path is **exemplary**: the code is not touched, CI is omitted when
the lockfile does not match the template's package manager, pre-existing history is
respected, and it warns that the Dockerfile assumes the demo layout. Only this last step
fails: `init` already writes 5 files into the project — writing (or appending) `.env` to
`.gitignore` is of the same nature and closes the hole. `git add -A && git commit` is the
most likely next action in the world.

### G2 — ~~Choosing a template loses delonix's declarative surface~~ ❌ WITHDRAWN

**This section was wrong.** What it describes is not a gap: it is the owner's decision of
2026-12-02 (`53d3536b`), which removed `Delonixfile`, `delonix-manifest.yaml` and
`delonix-tunnel.yaml` from the 13 templates precisely because they were a second
description of the same project, readable only by Delonix, that had to be kept in step with
`compose.yaml` by hand. A test guards the decision. The original text is kept for the record:

<details><summary>what I had written</summary>

#### (withdrawn) Choosing a template loses delonix's declarative surface

| | `compose.yaml` | `delonix-manifest.yaml` | `cluster-kind.yaml` | `VMfile`/`vm.yaml` | k8s |
|---|---|---|---|---|---|
| generic scaffold | – | ✅ | ✅ | – | – |
| the 8 app templates | ✅ | **❌** | **❌** | ✅ | ❌ |

Whoever picks a template is left with compose alone — and loses `delonix apply`, `plan`,
`diff`, `drift`, `gitops`, which are the engine's flag. The richer path produces the
delonix-poorest project. The templates should ship `delonix-manifest.yaml` alongside
`compose.yaml` (the generic scaffold already proves the generator can write one).

</details>

### G3 — "Cloud native" without a single Kubernetes manifest 🔴

Zero `kind: Deployment` across the 750+ files of the 13 templates. No Service, Ingress, HPA,
PDB, `securityContext`, k8s probes, `kustomize` or Helm — in an engine that has
`delonix cluster` (kubeadm bootstrap) and writes `cluster-kind.yaml` in the generic
scaffold. The image is ready for Kubernetes; the project has no way of getting there.

Minimum per app template: `deploy/k8s/` with a Deployment (the probes already exist:
`/api/v1/health/live` and `/ready`), a Service, a `securityContext` mirroring
`USER 65532:65532`, requests/limits mirroring the compose `mem_limit`/`cpus`, and a
`kustomization.yaml` with `dev`/`prod` overlays.

### G4 — Supply chain: no SBOM, no signature 🟠

None of the 13 templates produces an SBOM (syft/`docker buildx --sbom`) or signs the image
(cosign). For "production ready / cloud native" in 2026, and for a project on its way to
CNCF Sandbox, this is the most visible gap. The rest of the posture is there: distroless
image, `USER 65532:65532`, `HEALTHCHECK`, `--chown`, SHA-pinned actions, Dependabot.

### G5 — Without the package manager on PATH, the project is born incomplete 🟠

```
warning composer is not on PATH — skipping composer.lock; run `composer update …`
```
And Laravel's `ci.yml` has an explicit gate: `test -f composer.lock || error`. So: a machine
without composer → a project without a lockfile → a red CI at commit 1 (same effect as B1,
different cause).

**An opportunity, and an elegant one:** delonix **is** a container engine. When the manager
is absent from the host, run it in a container —
`delonix run --rm -v .:/app composer:2 update --no-install` — and the same for `pnpm`, `uv`,
`cargo`. It closes the hole for every template and demonstrates the product.

### G6 — Two tiers of template, without saying so 🟠

| | AGENTS | ARCHITECTURE | Makefile | VMfile | cloud-init | deploy/ | onboarding in README |
|---|---|---|---|---|---|---|---|
| django, fastapi, go, rust | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ (rust ❌) |
| node, nestjs, nextjs, laravel | ✅ | ✅ | ❌ | ✅ | ✅ | ✅ | ✅ |
| odoo, nginx, httpd, haproxy, wordpress | ❌ | ❌ | ❌ | ❌ | ❌ | ❌ | ❌ |

Defensible for pure config (nginx/httpd/haproxy). **Not** for `odoo` and `wordpress`, which
are real applications and end up with no VMfile, no cloud-init, no ARCHITECTURE and no
onboarding. And a `Makefile` in 4 of 13 means that `make check` — the verb the READMEs and
`AGENTS.md` teach — only exists in 4 projects.

### G7 — The `rust` template is the least finished 🟠

52 files (vs 60–109), a 110-line README (vs 244–446), **no** onboarding section, **no**
vulnerability audit in CI (no `cargo-audit`/`cargo-deny` — the only app template without
one), and it is the **only** one whose `ci.yml` uses unpinned actions
(`actions/checkout@v4`, `Swatinem/rust-cache@v2`) while the other 12 pin by SHA with the tag
in a comment. In a Rust project, it is the template people will see most.

### G8 — Detection covers 9 frameworks; the world has more 🟠

It recognises: odoo, wordpress, django, laravel, go, rust, nextjs, nestjs, fastify, fastapi.
It does not recognise — and instead of `unknown` falls into B4: **Spring Boot/Maven/Gradle,
Rails, .NET, Flask, Express, Symfony, Angular, Vue/Vite, Svelte, Nuxt, Astro, Phoenix**.
It also ignores `Pipfile`, `setup.py`, `requirements/*.txt`, `requirements-dev.txt`, and
does not read a monorepo's `package.json` (a `next` in a child workspace yields `unknown`).

A robustness note: `Manifests::read` uses `read_to_string(...).ok()` — a manifest that
exists but is unreadable (permissions) or non-UTF-8 is treated as **absent**, and detection
silently moves to the next rule. It should distinguish absent from unreadable.

### G9 — 10 of 13 templates do not say how to publish the service 🟠

Only `nginx`, `httpd` and `haproxy` mention the tunnel in their README. The 8 apps and
odoo/wordpress say nothing — despite it being the fastest way to show someone the result,
and despite it being exactly where B3 bites.

---

## 4. Django: "it must start for web development"

**It starts, and it serves the API.** Measured end to end:

```
uv sync → ✅   manage.py check → ✅ 0 issues   migrate → ✅ migrations applied
runserver 8111 → ✅   114 tests → ✅ 1.30s   deploy-check → ✅
GET /api/v1/health/live  → 200 {"status":"alive"}
GET /api/v1/health/ready → 200 {"status":"ready"}
POST /api/v1/notes       → 201  ·  GET /api/v1/notes → 200
```
Degradation with an unreachable `REDIS_URL` is **correct**: 0 errors in the log, 2–4 ms per
request, falls back to the database.

**But for web development the essentials are missing:**

1. **The admin is routed and it is broken.** `django.contrib.admin` is in `INSTALLED_APPS`
   and `path("admin/", admin.site.urls)` is at `config/urls.py:12` — but there is **no
   `django.contrib.staticfiles`, no `STATIC_URL`, no `STATIC_ROOT`, no `collectstatic` and
   no whitenoise** anywhere in the project. Measured consequence:
   ```
   GET /admin/login/ → 200, and the HTML asks for:
     <link rel="stylesheet" href="admin/css/base.css">     ← relative, no leading "/"
   GET /admin/css/base.css   → 302   (falls into the admin's redirect)
   GET /static/admin/css/base.css → 404
   ```
   The page serves without a line of CSS and with its JS 404ing. In production it is the
   same or worse: the `Dockerfile` does not run `collectstatic` and the distroless image
   does not serve static files. The README **never mentions the admin**, and there is no
   `createsuperuser` in the Makefile — in other words, nobody tested it.
2. **`DEBUG = False` hardcoded** (`settings.py:31`, deliberate and commented). Defensible
   for an API; for web development it removes error pages and `runserver`'s static serving.
3. **No `/`**: the root returns `404 {"error":{"code":"not_found"}}`. No `templates/`, no
   `static/`, no HTML view — nothing to open in a browser.
4. **No `config/asgi.py`** (only `wsgi.py`): that shuts the door on Channels, WebSockets and
   anything asynchronous, which is half of what "web development" means today.
5. **`.env` points at compose hostnames** (`redis://redis:6379/0`,
   `amqp://…@rabbitmq:5672/`). It works by degradation, but the file itself tells you to
   comment lines out by hand before a `make dev`. There should be a target that does it.

**Proposal (consistent with the existing design):** an `APP_ENV=development` that actually
turns web mode on — `django.contrib.staticfiles` + `STATIC_URL="/static/"` + `STATIC_ROOT` +
`DEBUG` from a variable with a refusal in `production` (`env.py` already has the refusal
pattern ready), `whitenoise` to serve static files from the distroless image,
`collectstatic` in the Dockerfile, `make superuser` and `make dev-web`, a welcome view at
`/` with `templates/`, and `config/asgi.py`. If the decision goes the other way — keep the
template as a pure API — then **remove the admin from `urls.py`**, because today it promises
a door that does not open.

---

## 5. README as onboarding

The READMEs are **high-quality reference** (command tables, annotated layout, linked ADRs,
limits declared up front, three architectural evolution paths). As *onboarding* they are
upside down:

| Template | Lines | Onboarding section starts at line |
|---|---|---|
| django | 428 | 411 (96%) |
| fastapi | 446 | 424 (95%) |
| nextjs | 381 | 361 (95%) |
| nestjs | 350 | 332 (95%) |
| laravel | 368 | 355 (96%) |
| node | 312 | 298 (96%) |
| go | 295 | 286 (97%) |
| rust, odoo, nginx, httpd, haproxy, wordpress | 110–280 | **does not exist** |

Onboarding lives in the last 4% — or does not live at all. Whoever arrives reads 400 lines
of reference before finding what to do on day one.

**Proposal:** invert it. Open with *Your first 30 minutes* (clone → `make install` →
`make check` → `make dev` → open it in a browser → `delonix net tunnel expose` to show
someone → where to touch first → the first real task), move the reference into `docs/`
(`docs/commands.md`, `docs/configuration.md`, `docs/operations.md`) and have the README
point there. In the 6 templates without onboarding, write it. And fix B7's three false
statements.

---

## 6. The plan, in order

**P0 — what compromises production**
1. B1: `noqa`/`per-file-ignores` for `S606` + pin `ruff==0.17.*` (django, fastapi).
2. B1-gate: a test that generates each template and runs its own `check`.
3. B2: `--up` on `delonix init`, propagated to `init_for` (3 lines).
4. B3: the allowlist note in `net tunnel expose`'s output + tunnel hosts in `ALLOWED_HOSTS`
   under `development`, with `TRUSTED_PROXY` documented.
5. G1: have `init` write/append `.env` to `.gitignore` instead of only warning.
6. B5: `compose.yml` in the name list + a test over all four names.

**P1 — honesty and value**
7. B4/B6: separate "empty" from "not recognised"; evidence = the file found.
8. B7: fix the django/fastapi READMEs about the lockfile.
9. Django web: staticfiles + whitenoise + `collectstatic` + `/` + `asgi.py` +
   `make superuser`/`make dev-web` — **or** remove the admin.
10. G9: a publishing section (`net tunnel expose`) in the 10 READMEs that lack one.
11. B8: `done. Full project in <absolute path>`.

**P2 — cloud native for real**
12. G2: `delonix-manifest.yaml` in the 8 app templates.
13. G3: `deploy/k8s/` (Deployment+Service+kustomize) in the 8 app templates.
14. G4: SBOM (syft) + cosign in the templates' CI.
15. G6/G7: level up odoo/wordpress; finish rust (onboarding, `cargo-deny`, SHA-pinned actions).
16. G5: generate lockfiles in a container when the manager is absent from the host.
17. G8: widen detection (Spring/Maven/Gradle, Rails, .NET, Flask, Express, Symfony,
    Vite/Angular/Vue/Svelte, monorepos) and distinguish an unreadable manifest from an
    absent one.

---

## Appendix — reproduction

```bash
B=./target/release/delonix
for t in django fastapi go haproxy httpd laravel nestjs nextjs nginx node odoo rust wordpress; do
  mkdir -p /tmp/lab/$t && $B init /tmp/lab/$t --name demo-$t -t $t
done
cd /tmp/lab/django && uv sync && make check          # B1
cd /tmp/lab/x && touch compose.yml && $B init .      # B5
mkdir /tmp/mvn && touch /tmp/mvn/pom.xml && cd /tmp/mvn && $B init .   # B4
cd /tmp/lab/django && uv run python manage.py migrate && uv run python manage.py runserver 8111 &
$B net tunnel expose 8111                            # B3: /health/live 200, /api/v1/notes 400
curl -s localhost:8111/admin/login/ | grep base.css  # Django: href with no leading "/"
$B delete gateway tunnel-8111
```

---

## 7. P0 — implemented and measured (2026-12-04)

### B9 — the `rust` template was also born with a red CI 🆕

Found by the new gate, the first time it ran:

```
$ delonix init /tmp/x -t rust && cd /tmp/x && make check
Diff in tests/webhook.rs:53 … (16 files unformatted)
make: *** [Makefile:17: check] Error 1
```

And the cause runs deeper than "nobody ran rustfmt": **two rustfmt decisions depend on the
project's name** — the crate's own `use <name>::…` lines sort alphabetically by that name
among the other imports, and a `use <name>::m::{…}` wraps or does not wrap depending on the
name's length. The template has `__MODULE__`; the user has `their_project`. **Formatting the
template is not enough** — measured with four names of different lengths.

Fixed in three layers: format the template's sources, group the crate's own imports into a
paragraph of their own (which makes the order independent of the name), and — the one that
closes the case — have the scaffolder run `cargo fmt` over the **generated** tree, which is
the only place where formatting can be decided. Verified with `ab`, `mid-name`,
`zzz-last-alphabetically` and `a-very-long-project-name-here`: `fmt OK` on all four.

### What was done

| # | Item | Fix | Proof |
|---|---|---|---|
| B1 | Django with a red CI | `per-file-ignores` for `S606` in `docker/launch.py` (the `exec` is ADR-0003) + `ruff==0.17.*` pinned in django and fastapi | `make check` ✅ 114 tests |
| B9 | rust with a red CI | rustfmt over the template + the crate's imports in their own group + `format_sources()` in the scaffolder | `make check` ✅ with 4 names |
| B2 | `delonix init --up` did not exist | flag added to `init`, propagated to both `init_for` calls; example in `--help` and a pt.po translation | `delonix init --help` shows `--up`; the 23 citations become true |
| B3 | Tunnel publishes, app refuses | the allowlist note in `net tunnel expose` (it prints the `Host:` and what to change) + tunnel domains in `ALLOWED_HOSTS` and `CSRF_TRUSTED_ORIGINS` **in development only** | measured: `/api/v1/notes` 400 → **200**; the POST on `/admin/login/` passes CSRF |
| B4 | "empty directory" said about full ones | `detect` takes `non_empty`; not-recognised ≠ empty, and it now fires the warning that names `-t` | maven/gradle/Gemfile/.csproj ✅ |
| B5 | `compose.yml` ignored | `COMPOSE_NAMES` with the spec's four names | all 4 ✅ |
| B6 | evidence with a hardcoded name | the evidence is the file found | `compose.yml` says `compose.yml` |
| G1 | `.env` with secrets, no `.gitignore` | `init` **writes** the line instead of warning | `git add -A --dry-run` → 0 `.env` |
| — | **publish** (as asked) | `publish.yml` in all 13 (ghcr, OIDC, keyless cosign, SBOM, SLSA provenance), `make publish` in the 4 with a Makefile, a *Publishing* section in all 13 READMEs — the image **and** the tunnel | 13/13 valid YAML |
| — | the missing gate | `.github/workflows/templates.yml`: generates the 13 and runs `make check` on 4. With a weekly `schedule` — B1 did not come from a commit, it came from ruff shipping a release | it caught B9 on its first run |
| — | docs gate blind to the templates | `bins/delonix/templates/**` enters `docs_cli_gate.py` | 2734 citations ✅ |

**An honest note about the docs gate:** it resolves *subcommands*, not *flags*. Measured: it
catches `delonix frobnicate`, it would **not** have caught `delonix init --up`. It would not
have prevented B2 — the flag is what was added. A gate over flags is separate work.

---

# Addendum — 2026-12-04, afternoon: two engine defects on the `app deploy` path

Found while proving `delonix app deploy` live. Neither belongs to `init` or to the
templates: both are in `delonix cluster create`, and both make the cluster it creates
unusable for what the user asked.

## B10 — `cluster create --api-port` publishes the apiserver to an address that does not route

**Severity: high.** The `kubeconfig` that `cluster create` writes is useless from the host —
and it is the host's only path, because the rootless SDN does not route from outside.

Reproduction (measured):

```
$ delonix cluster create --name appdeploy-lab --api-port 6451
  ... ✓ Waiting for control-plane to be Ready ⏳ 19.5s
  kubeconfig: ~/.local/share/delonix/clusters/appdeploy-lab-kubeconfig.yaml

$ kubectl get nodes
Unable to connect to the server: net/http: TLS handshake timeout

$ curl -sk https://127.0.0.1:6451/readyz        # hangs, no answer
$ bash -c 'exec 3<>/dev/tcp/127.0.0.1/6451'     # tcp connect OK
```

The apiserver is fine. **Inside** the node:

```
$ delonix container exec appdeploy-lab-control-plane sh -c \
    "curl -sk -o /dev/null -w '%{http_code}\n' https://127.0.0.1:6443/readyz; ss -ltn | grep 6443"
200
LISTEN 0 4096 *:6443 *:*
```

And republishing the SAME port to the SAME IP fixes it immediately:

```
$ delonix net netns unpublish 6451
unpublished host port 6451
$ delonix net netns publish appdeploy-lab-control-plane 6451:6443 --ip 10.236.48.93
published 6451:6443 → 10.236.48.93 through the ingress
$ curl -sk -o /dev/null -w '%{http_code}\n' https://127.0.0.1:6451/readyz
200
```

So the path (slirp hostfwd + DNAT at the ingress) is correct; **the rule created at node
boot is what is wrong**. It is not `--publish` in general: an ordinary container on a new
network publishes fine —

```
$ delonix network create pubtest-net && delonix run -d --name pubtest \
    --net pubtest-net -p 19191:80 nginx
$ curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:19191/
200
```

What is different about the node: it is `privileged`, it runs systemd, and the apiserver only
starts listening minutes after the container boots (`kubeadm init`). The likeliest hypothesis
is that the DNAT is installed before the node has its final IP, or with the deterministic
name-derived IP instead of the real IP on the cluster network (`boot_node` passes
`ports: publish` through the ordinary `container::cmd_run`, and `net netns publish` warns
that "its IP is derived unless `--ip` is given").

A diagnostic note that cost time: `cluster health` passes green over this, because it
`exec`s **inside** the node. It is only the host that cannot reach the apiserver. Anyone who
trusts `health` does not see the problem.

**Where to look:** `bins/delonix/src/cmd/kindmode.rs:1010` (`boot_node`), and the IP the
publish resolves inside `container::cmd_run`.

## B11 — `cluster create` installs no storage provisioner: the cluster has no StorageClass

**Severity: high** for anything stateful — which includes the database in the chart the
templates now ship.

```
$ kubectl get storageclass
No resources found

$ kubectl get pvc
NAME                       STATUS    ...   STORAGECLASS
data-myshop-postgresql-0   Pending         <unset>

$ kubectl describe pod myshop-postgresql-0 | grep -A3 Events:
Warning  FailedScheduling  default-scheduler  0/1 nodes are available: \
  pod has unbound immediate PersistentVolumeClaims. not found
```

Real `kind` installs `local-path-provisioner` and marks it default; this engine installs
nothing. The cascade, with none of the three symptoms naming the cause:

1. the PostgreSQL StatefulSet stays `Pending` forever;
2. the migration Job fails in a loop until it exhausts `backoffLimit`;
3. `helm --wait` reports a timeout **of the Deployment** — the symptom furthest from the cause.

**Workaround already implemented** in `delonix app deploy`: it reads the StorageClasses
before installing and, if none is default, installs with
`postgresql.persistence.enabled=false` (emptyDir) **and says so out loud**, with the command
to install a provisioner. It is a workaround, not the fix: the fix is for `cluster create` to
install a provisioner, as `kind` does.

---

# Addendum — 2026-12-04, evening: the six remaining app templates

§7 closed P0 and the previous addendum recorded two engine defects. This one closes the work
on the templates: the `Dockerfile` (dev) / `Dockerfile.prod` (production) pair, the
`compose.dev.yaml` and the Helm chart now exist in **all eight** application templates —
`django`, `fastapi`, `go`, `rust`, `node`, `nestjs`, `nextjs`, `laravel` — not just the first
two.

## What each template gained

| template | dev image | reload | chart |
|---|---|---|---|
| `go` | `golang:<v>-alpine`, toolchain + `go test` | explicit restart (Go ships no watcher) | no DB, no migrations |
| `rust` | `rust:<v>-slim-bookworm`, cargo + clippy | explicit restart (cargo ships no watcher) | no DB, no migrations |
| `node` | `node:22-slim` + pnpm | `tsx watch`, on every save | no DB, no migrations |
| `nestjs` | `node:24-slim` + pnpm + Nest CLI | `nest start --watch` | no DB, no migrations |
| `nextjs` | `node:22-slim` + pnpm | `next dev`, Fast Refresh | no DB; `HOSTNAME` pinned |
| `laravel` | FrankenPHP + Composer + `php.ini-development` | none — PHP re-reads the file | SQLite on a PVC, worker sidecar |

Three decisions that do not repeat across them and are worth justifying:

1. **The compiled ones (go, rust) keep their caches in a `./.devcache` bind mount**, not in a
   named volume. The `read_only: true` of `compose.yaml` cannot be turned off by a later
   `-f` (the engine ORs the flag), and a fresh named volume belongs to root under at least
   one of the two engines while the container runs as uid 1000. A host directory is the only
   option that behaves the same under both. `mkdir -p .devcache` is in `make devbox` and in
   the README; `.devcache/` goes into `.gitignore` and `.dockerignore`.
2. **The three JS ones do not install `node_modules` into the image**: the bind mount would
   cover whatever was there. The entrypoint runs `pnpm install` on first boot if the checkout
   has none — the only time the container writes into the user's code, and it writes exactly
   what their own `pnpm install` would. A good consequence: the development stack starts on a
   machine **with no Node installed**.
3. **`go run` and `cargo run` are not the dev entrypoints' command.** Neither passes SIGTERM
   to the program it starts, so a `compose down` would wait out the timeout and kill the
   service instead of letting it drain. Both compile and then `exec` the binary, which
   becomes PID 1 — the same orderly shutdown the production image has.

## The `laravel` chart is not the others' chart 🆕

The template's `config/database.php` defines the SQLite connection **and only that** (the
file replaces Laravel's, so `pgsql`/`mysql` do not even exist). A chart with
`replicaCount: 2` and a PostgreSQL `StatefulSet` would be a chart the application cannot
use. What is there instead:

- `replicaCount: 1` and `strategy: Recreate` — a `ReadWriteOnce` claim holding a SQLite file
  cannot be mounted by the new pod while the old one has it, and a RollingUpdate would
  deadlock;
- the **worker is a container in the same pod**, not a second Deployment: it shares the file
  (`QUEUE_CONNECTION=database`), and an RWO claim does not mount on two nodes;
- **no HPA and no PDB**, and no `hpa.yaml` at all: scaling a single SQLite writer to N
  writers is not an option that should sit one `--set` away; and a "at least one available"
  PDB over a single pod blocks every drain;
- **no migration Job**: the entrypoint migrates before FrankenPHP listens, and with one
  replica there is no race;
- `APP_KEY` generated as `base64:` + 32 bytes — the only format
  `App\Support\ConfigValidator` accepts. The chart's generic generator (`randAlphaNum 50`)
  would be **refused at boot**; `laravel` has its own `app.appKey` for that.

## Defects found while doing this (not the engine's: the templates') 🆕

### B12 — `nestjs` shipped a runtime older than the code declares 🔴
`package.json` requires `node >= 24.9`, `ci.yml` tests on 24, `.gitlab-ci.yml` builds on
`node:24-slim` — and the image was `node:22-slim` for `distroless/nodejs22`. That is: tested
on 24, delivered on 22. **Fixed**: build on `node:24-slim`, runtime on
`nodejs24-debian12:nonroot` (I verified the tag exists: `HTTP 200` on the manifest of
`gcr.io/distroless/nodejs24-debian12:nonroot`).

### B13 — three READMEs claimed Node versions the project does not use ⚠️
`node/README.md` said "Node.js 24 LTS" with `.node-version` saying 22; `nextjs/README.md`
said "Node.js 24" in three places, likewise with everything else on 22. **Fixed** to 22 in
both (which is what `.node-version`, `engines`, the CI and `.gitlab-ci.yml` say). `nestjs`
went the other way — see B12.

### B14 — the Node Dockerfiles promised a fallback the engine does not have ⚠️
All three said "`__DISTROLESS_REGISTRY__` … with a conventional fallback (node:22-slim) if it
cannot be pulled". `cmd/distroless.rs` has **no** entry for Node, and says explicitly why:
the interpreter lives at `/nodejs/bin/node` on distroless and at `/usr/local/bin/node` on
`node:*-slim`, so a silent swap would give a container whose command is ENOENT. **Fixed**:
the comments now say what the code does, and how to take that path deliberately
(`--image node:22-slim`).

### B15 — the FastAPI chart's `NOTES.txt` told you to run `manage.py createsuperuser` ⚠️
Inherited from the Django chart when I derived it. It only rendered with
`migrations.enabled=true` (false by default), but it was a Python command in a project that
might be Go. **Removed** from the seven charts that are not Django's.

### B16 — `go/docs/services.md` described the wrong image ⚠️
It said "golang:1.26-alpine → alpine:3.24"; the image runs on
`distroless/static-debian12:nonroot` (`alpine:3.24` is the *fallback*, not the runtime). The
same in `rust` ("→ debian:bookworm-slim" instead of `distroless/cc-debian12`). **Both
fixed**, and both now use the `__TEMPLATE_VERSION__` token instead of a hand-written version
that ages.

### B17 — `Ctrl-C` left the tunnel publishing, orphaned 🔴
The worst bug of this round, and precisely the one the code's own comment called "the one
failure of this command a user cannot see".

`delonix app deploy` ends with a foreground `kubectl port-forward` and, when that ends, tears
the tunnel down. `--help` promises it: "Ctrl-C tears the tunnel down and leaves the deploy
running". **That was not true.** Inspecting `/proc/<pid>/status` on a real deploy showed
`SigCgt: 0000000000001440` — the process catches SIGPIPE, SIGSEGV and SIGBUS and **nothing
else**. SIGINT was left at its default action, which means Ctrl-C killed `delonix` before it
ever reached the teardown.

Measured live, with `kill -INT -<pgid>` (exactly what a terminal sends):

| after Ctrl-C | state |
|---|---|
| `delonix` | dead, without printing `==> stopping the tunnel` |
| `delonix net tunnel expose … --name shopapi-deploy` (pid 244502) | **alive** |
| `ssh -p 443 … -R 0:localhost:44161 free.pinggy.io` (pid 244503) | **alive** |
| `delonix get gateway` | `shopapi-deploy … Running  Up 31 seconds` |
| the public URL | still resolved; the local port no longer answered |

The user is left believing they stopped publishing, and left with a registered tunnel
pointing at a local port nothing is listening on — and if something else comes to occupy
that port, it is that something which is exposed to the internet.

**Fixed** in `cmd/appdeploy.rs`:

* `catch_stop_signals()` installs a handler for SIGINT, SIGTERM and SIGHUP. The handler is
  *async-signal-safe* on purpose: one store to an `AtomicBool` and nothing else — no
  allocation, no `println!`, no spawning.
* `SA_RESETHAND` keeps the emergency exit: the handler runs **once** and the disposition
  returns to the default, so a second Ctrl-C kills the process even if the teardown itself
  were to block.
* the wait is no longer `status()` but `spawn()` + `try_wait()` in a loop, so the signal has
  a voice: a terminal's Ctrl-C also reaches `kubectl` (they share the process group), but a
  `kill -INT` to this PID alone does not, and then the child has to be terminated here or it
  outlives the teardown.
* regression test `the_stop_signals_are_caught_so_the_teardown_can_run`: it reads the three
  signals' dispositions with `sigaction(2)` and requires that none is `SIG_DFL` or
  `SIG_IGN`, restoring them at the end.

### B18 — the `app` group arrived without the four registrations the repo requires ⚠️
`app` is a new root group and it was missing: the stability classification
(`NOT_STABLE_GROUPS` + `docs/cli-stability.md`) and the entry in `manual_entries.rs`. Four
tests failed because of it (`every_root_group_is_classified_exactly_once`,
`every_command_has_a_manual_entry`, `the_root_help_maps_every_top_level_group`,
`render_group_keeps_every_child_of_every_group`).

The fourth was the most interesting: with no manual entry, `manual.rs` falls into the `else`
branch and prints a `COMMAND MAP` — a tail only the root should have. A single entry fixed
three of the four failures. The examples reuse `msgid`s that already had translations, so
i18n stayed at zero pending.

### A note on the "pre-existing" codes-dictionary failure
For several hours I filed a failure of
`cmd::codes::tests::every_dictionary_text_has_a_portuguese_translation` (DX-1362/DX-5309,
IPv6 prefixes, ADR-0112) as pre-existing and unrelated. **No such failure exists.** Neither
`subnet6`, nor `fc00::/7`, nor `ula-prefix`, nor ADR-0112 appears anywhere in the working
tree or at HEAD — but they were baked into `target/debug/deps/libdelonix_model-*.rlib`
(8 occurrences of `subnet6`). It was **stale build cache** in the shared `target/`. A `touch`
on `delonix-model`'s `codes.rs`/`lib.rs` forced a rebuild and the test passed.

The lesson: before filing a failure as "pre-existing", confirm that the text it cites exists
in the code.

---

## Where this work landed, and the final measurement

The three commits that answer this report went to `develop` through a single PR:

1. `fix(init)`: the generated projects are born with a green CI, and they publish
   (B1, B2, B3, B4, B5, B6, B9, G1, G4 for the templates, plus the two gates).
2. `feat(init,django)`: the Django project starts for web development (§4).
3. `feat(init,app)`: the projects are born production-configured — the dev/prod Dockerfile
   pair, `compose.dev.yaml` and a Helm chart in all 8 app templates (G3), and
   `delonix app deploy` (B10's workaround, B11's workaround, B12–B18).

Measured on the branch, at the tip:

- the repo's 18 gates green (the list taken from `ci.yml`, not from the summary table in
  the docs);
- 4549 tests across 117 suites, 0 failures; `clippy -D warnings` 0; `cargo fmt --check` clean;
- the 5 generators idempotent;
- the 13 templates generate with no placeholder left behind; `helm lint` and `helm template`
  pass on the 8 charts;
- `delonix app deploy` proven live against a real Kubernetes 1.37 (`appdeploy-lab`, kind
  v1.37.0): image built, loaded into the nodes without a registry, chart installed, and the
  pinggy URL serving the in-cluster pod.

## What remains

- **B10 and B11 are not fixed**, only worked around inside `app deploy`. The fix belongs to
  `cluster create`: publish the apiserver to the node's real IP, and install a storage
  provisioner the way `kind` does.
- **The create-a-cluster path of `app deploy`** (when no healthy cluster exists) is proven by
  `--dry-run` only, not live: automatic selection would pick one of the operator's own
  clusters.
- **No chart ships a NetworkPolicy.**
- **P1/P2 items still open** from §6: G5 (lockfiles in a container), G6/G7 (level up
  odoo/wordpress, finish rust), G8 (widen detection), the README inversion of §5, and a gate
  over *flags* rather than subcommands.
