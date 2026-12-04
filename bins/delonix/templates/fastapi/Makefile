# Every command the README, CI and AGENTS.md mention is a target here.
# `uv run --locked` never rewrites uv.lock: a stale or missing lock is an error.
RUN := uv run --locked
URL ?= http://localhost:__PORT__

# The container engine for the compose targets: `docker compose` by default,
# or Delonix' own path with `make up ENGINE="delonix compose"`.
ENGINE ?= docker compose

# `up` flags differ by engine: Docker/Podman need `--build` to rebuild the image
# from source changes, while `delonix compose up` ALWAYS builds and rejects the
# flag (`error: unexpected argument '--build'`). Pick the right set per engine.
ifeq ($(findstring delonix,$(ENGINE)),delonix)
UP_FLAGS := -d
else
UP_FLAGS := -d --build
endif

.PHONY: lock install fmt fmt-check lint typecheck test cover audit build openapi run dev smoke check \
        up down logs ps scan tls publish

lock:        ## resolve the dependencies and write uv.lock (commit it)
	uv lock
install: uv.lock  ## create .venv exactly as locked
	uv sync --locked
uv.lock:
	@echo "uv.lock is missing. Run 'make lock' (or 'uv lock') and commit uv.lock:" >&2
	@echo "installs are reproducible only from the lock, and CI refuses to resolve." >&2
	@exit 1
fmt:         ## rewrite files (format, then the lint fixes that are safe)
	$(RUN) ruff format .
	$(RUN) ruff check --fix .
fmt-check:   ## fail if a file is not formatted
	$(RUN) ruff format --check .
lint:
	$(RUN) ruff check .
typecheck:   ## mypy --strict on src/, tests type-checked too
	$(RUN) mypy
test:        ## unit, HTTP, webhook, one-trace, contract-drift and architecture tests
	$(RUN) pytest
cover:
	$(RUN) pytest --cov --cov-report=term --cov-report=xml
audit:       ## known vulnerabilities in the locked runtime dependencies (network)
	uv export --locked --no-dev --no-emit-project --format requirements-txt -o .audit-requirements.txt -q
	uvx pip-audit@2.10.1 --disable-pip --require-hashes -r .audit-requirements.txt
build:       ## sdist and wheel in dist/
	uv build
openapi:     ## regenerate the checked-in contract from the routes
	$(RUN) python -m __MODULE__.contract > api/openapi.json.tmp
	mv api/openapi.json.tmp api/openapi.json
run:         ## the production entry point
	$(RUN) python -m __MODULE__
tls: tls/tls.crt   ## ensure ./tls has a local certificate (mkcert, else self-signed)
tls/tls.crt:
	sh ./scripts/tls.sh
dev: tls     ## auto-reload on change; HTTPS on __TLS_PORT__ from ./tls
	$(RUN) uvicorn __MODULE__.server:dev_app --factory --reload \
	  --port __TLS_PORT__ --ssl-certfile tls/tls.crt --ssl-keyfile tls/tls.key
smoke:       ## against a running instance: make smoke URL=http://localhost:__PORT__
	sh ./scripts/smoke.sh $(URL)
check: install fmt-check lint typecheck test build  ## what CI runs

# ---- the stack (compose.yaml): app + Redis + RabbitMQ; +SonarQube with the
# `quality` profile). Works with Docker/Podman Compose and `delonix compose`. --
up:          ## build and start the app, Redis and RabbitMQ (detached)
	$(ENGINE) up $(UP_FLAGS)
down:        ## stop the stack (keeps the named volumes / data)
	$(ENGINE) down
logs:        ## follow the app's logs
	$(ENGINE) logs -f __NAME__
ps:          ## what is running
	$(ENGINE) ps
scan:        ## run SonarQube + its DB, then analyse (needs SONAR_TOKEN; see README)
	$(ENGINE) --profile quality up -d
	$(MAKE) cover
	@test -n "$(SONAR_TOKEN)" || { echo "set SONAR_TOKEN (see README: SonarQube)"; exit 1; }
	uvx pysonar-scanner@0.3.4 -Dsonar.host.url=$${SONAR_HOST_URL:-http://localhost:9000} -Dsonar.token=$(SONAR_TOKEN)

# --- publishing the image ------------------------------------------------
# The MANUAL publish. The signed one is `.github/workflows/publish.yml`, which
# runs on a `v*` tag and needs no stored secret (OIDC + keyless cosign).
# Engine-neutral on purpose: `docker`, `podman` and `delonix` all answer to
# these verbs. Authenticate once with `docker login ghcr.io`.
ENGINE   ?= docker
REGISTRY ?= ghcr.io/$(shell git config --get remote.origin.url 2>/dev/null | sed -E 's#.*[:/]([^/]+)/[^/]+(\.git)?$$#\1#' | tr 'A-Z' 'a-z')
TAG      ?= dev
PUBLISH_IMAGE ?= $(REGISTRY)/__NAME__:$(TAG)

publish:           ## build and push the image (override ENGINE/REGISTRY/TAG/PUBLISH_IMAGE)
	@test -n "$(REGISTRY)" || { echo "set REGISTRY=ghcr.io/<owner> (no git remote to read it from)"; exit 1; }
	$(ENGINE) build -t $(PUBLISH_IMAGE) .
	$(ENGINE) push $(PUBLISH_IMAGE)
	@echo "published $(PUBLISH_IMAGE) — CI signs the tagged releases; this one is unsigned"
