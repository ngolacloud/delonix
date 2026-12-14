# Every command the README, CI and AGENTS.md mention is a target here.
# CI sets UV_LOCKED=1, so every `uv run` there refuses a missing or stale uv.lock.
PORT ?= __PORT__

.PHONY: install lock fmt fmt-check lint test migrations-check deploy-check vuln migrate static superuser dev dev-web devbox run consume smoke check image image-dev publish chart-lint chart-template dist

install:           ## create .venv and install (writes uv.lock on the first run — commit it)
	uv sync
lock:              ## re-resolve dependencies into uv.lock
	uv lock
fmt:               ## rewrite files with ruff format, apply safe lint fixes
	uv run ruff format .
	uv run ruff check --fix .
fmt-check:         ## fail if a file is not formatted
	uv run ruff format --check .
lint:
	uv run ruff check .
test:              ## unit, integration, contract (OpenAPI drift), architecture and trace tests
	uv run pytest
migrations-check:  ## fail if a model changed without its migration
	APP_ENV=test uv run python manage.py makemigrations --check --dry-run
deploy-check:      ## Django's deployment checklist against production settings; warnings fail
	APP_ENV=production ALLOWED_HOSTS=example.com DATABASE_URL=sqlite:///deploy-check.sqlite3 \
	TRUSTED_PROXY=127.0.0.1 SECRET_KEY=$$(python3 -c 'import secrets; print(secrets.token_urlsafe(50))') \
	uv run python manage.py check --deploy --fail-level WARNING
vuln:              ## known vulnerabilities in the locked dependencies (needs network)
	uv export --locked --no-dev --no-emit-project --format requirements-txt -o .audit-requirements.txt -q
	uvx pip-audit@2.10.0 --require-hashes --disable-pip -r .audit-requirements.txt; rc=$$?; rm -f .audit-requirements.txt; exit $$rc
migrate:           ## apply database migrations (an explicit step, never done by the server)
	uv run python manage.py migrate
static:            ## collect the admin's CSS/JS (and static/) into staticfiles/
	uv run python manage.py collectstatic --noinput
superuser:         ## create the admin account (the container does it on its own)
	uv run python manage.py createsuperuser
dev:               ## development server with autoreload (no graceful shutdown)
	uv run python manage.py runserver $(PORT)
dev-web:           ## ...the same, with DEBUG on: tracebacks, and the admin's CSS served
	DEBUG=true uv run python manage.py runserver $(PORT)

dist:              ## the tree the VM image is built from: dist/ (see artifacts/VMfile)
	@rm -rf dist && mkdir -p dist
	cp -r manage.py gunicorn.conf.py pyproject.toml config core notes webhooks messaging docker dist/
	@if [ -f uv.lock ]; then cp uv.lock dist/; \
	 else echo "no uv.lock: the guest will RESOLVE instead of installing a locked set — run 'uv lock' and commit it" >&2; fi
	@find dist -name '__pycache__' -type d -prune -exec rm -rf {} + 2>/dev/null || true

run:               ## the production server: gunicorn, configured by gunicorn.conf.py
	PORT=$(PORT) uv run gunicorn config.wsgi:application
consume:           ## run the RabbitMQ event consumer (no-op when RABBITMQ_URL is unset)
	uv run python manage.py consume_events
smoke:             ## against a running instance: make smoke URL=http://localhost:__PORT__
	sh ./scripts/smoke.sh $(or $(URL),http://localhost:$(PORT))
check: fmt-check lint migrations-check deploy-check test  ## what CI runs

# --- the development stack -----------------------------------------------
# compose.yaml alone runs the PRODUCTION image (distroless, gunicorn, DEBUG
# off) — the same thing that ships. Adding compose.dev.yaml swaps in the dev
# image, bind-mounts this directory over /app and runs Django's autoreloader,
# so an edit here restarts the server with no rebuild.
#
# The Delonix engine builds on `up` and takes no --build:
#   delonix compose up -f compose.yaml -f compose.dev.yaml
COMPOSE ?= docker compose

devbox:            ## development stack: bind-mounted source, autoreload, DEBUG on
	$(COMPOSE) -f compose.yaml -f compose.dev.yaml up -d --build
	@echo "http://localhost:$(PORT)/ — edit a file and the server reloads"

# --- publishing the image ------------------------------------------------
# The MANUAL publish. The signed one is `.github/workflows/publish.yml`, which
# runs on a `v*` tag and needs no stored secret (OIDC + keyless cosign).
# Engine-neutral on purpose: `docker`, `podman` and `delonix` all answer to
# these verbs. Authenticate once with `docker login ghcr.io`.
# PUBLISH_ENGINE and not ENGINE: `ENGINE` is already taken in some of these
# Makefiles by the COMPOSE engine ("docker compose"), and a second `?=` on a
# variable that is already set never takes — `make publish` then ran
# `docker compose build -t … .`, which is not a build. Measured on this
# template; the name is distinct in all of them so the collision cannot
# come back.
PUBLISH_ENGINE ?= docker
REGISTRY ?= ghcr.io/$(shell git config --get remote.origin.url 2>/dev/null | sed -E 's#.*[:/]([^/]+)/[^/]+(\.git)?$$#\1#' | tr 'A-Z' 'a-z')
TAG      ?= dev
PUBLISH_IMAGE ?= $(REGISTRY)/__NAME__:$(TAG)
# The two images this project has. `Dockerfile.prod` is distroless and is what
# ships; `Dockerfile` adds a shell and the dev tools and never leaves your box.
PROD_IMAGE ?= __NAME__:prod
DEV_IMAGE  ?= __NAME__:devbox

image:             ## build the production image (distroless, Dockerfile.prod)
	$(PUBLISH_ENGINE) build -f Dockerfile.prod -t $(PROD_IMAGE) .
image-dev:         ## build the development image (Dockerfile)
	$(PUBLISH_ENGINE) build -f Dockerfile -t $(DEV_IMAGE) .

publish:           ## build and push the PRODUCTION image (override PUBLISH_ENGINE/REGISTRY/TAG/PUBLISH_IMAGE)
	@test -n "$(REGISTRY)" || { echo "set REGISTRY=ghcr.io/<owner> (no git remote to read it from)"; exit 1; }
	$(PUBLISH_ENGINE) build -f Dockerfile.prod -t $(PUBLISH_IMAGE) .
	$(PUBLISH_ENGINE) push $(PUBLISH_IMAGE)
	@echo "published $(PUBLISH_IMAGE) — CI signs the tagged releases; this one is unsigned"

# --- the Kubernetes chart ------------------------------------------------
# `delonix app deploy` installs this chart; these two targets are how you check
# it without a cluster. CHART is the directory `delonix init` generated.
CHART ?= deploy/helm/__NAME__

chart-lint:        ## helm lint the chart
	helm lint $(CHART)
chart-template:    ## render the chart to stdout (what would be applied)
	helm template __NAME__ $(CHART)
