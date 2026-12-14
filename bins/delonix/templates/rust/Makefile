# Thin wrappers over cargo and Compose, so the common tasks are one
# word. `make help` lists them.
.DEFAULT_GOAL := help
PORT ?= __PORT__

.PHONY: help
help: ## List the targets
	@grep -E '^[a-zA-Z_-]+:.*?## ' $(MAKEFILE_LIST) | awk 'BEGIN{FS=":.*?## "}{printf "  \033[36m%-12s\033[0m %s\n", $$1, $$2}'

.PHONY: dev
dev: ## Run the service locally (reads .env if present)
	cargo run

.PHONY: check
check: ## Format check, lint and test — what CI runs
	cargo fmt --all --check
	cargo clippy --all-targets -- -D warnings
	cargo test --all-targets

.PHONY: fmt
fmt: ## Format the code
	cargo fmt --all

.PHONY: build
build: ## Build the release binary
	cargo build --release

# The two images this project has. `Dockerfile.prod` is distroless/cc (one
# binary, no shell) and is what ships; `Dockerfile` carries the Rust toolchain
# and never leaves your box.
PROD_IMAGE ?= __NAME__:prod
DEV_IMAGE  ?= __NAME__:devbox

.PHONY: dist
dist: build ## The binary the VM image is built from: dist/__NAME__ (see artifacts/VMfile)
	@mkdir -p dist
	cp target/release/__NAME__ dist/__NAME__

.PHONY: image
image: ## Build the production image (distroless, Dockerfile.prod)
	docker build -f Dockerfile.prod -t $(PROD_IMAGE) .

.PHONY: image-dev
image-dev: ## Build the development image (Dockerfile)
	docker build -f Dockerfile -t $(DEV_IMAGE) .

# compose.yaml alone runs the PRODUCTION image — the same distroless thing that
# ships. Adding compose.dev.yaml swaps in the dev image, bind-mounts this
# directory over /src and compiles from it, with the cargo caches kept in
# ./.devcache so a restart is an incremental build.
#
# The Delonix engine builds on `up` and takes no --build:
#   delonix compose up -f compose.yaml -f compose.dev.yaml
.PHONY: devbox
devbox: ## Development stack: the Rust toolchain, compiling the source you are editing
	mkdir -p .devcache
	docker compose -f compose.yaml -f compose.dev.yaml up -d --build
	@echo "http://localhost:$(PORT)/ — the first build is slow; after an edit: docker compose restart __NAME__"

# --- the Kubernetes chart ------------------------------------------------
# `delonix app deploy` installs this chart; these two targets are how you check
# it without a cluster. CHART is the directory `delonix init` generated.
CHART ?= deploy/helm/__NAME__

.PHONY: chart-lint
chart-lint: ## helm lint the chart
	helm lint $(CHART)

.PHONY: chart-template
chart-template: ## Render the chart to stdout (what would be applied)
	helm template __NAME__ $(CHART)

.PHONY: up
up: ## Bring the whole stack up (app + redis + rabbitmq)
	docker compose up -d --build

.PHONY: down
down: ## Stop the stack
	docker compose down

.PHONY: scan
scan: ## Run a SonarQube scan (needs the quality profile up)
	sonar-scanner

.PHONY: smoke
smoke: ## Smoke-test a running instance
	./scripts/smoke.sh http://localhost:$(PORT)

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

.PHONY: publish
publish:           ## build and push the PRODUCTION image (override PUBLISH_ENGINE/REGISTRY/TAG/PUBLISH_IMAGE)
	@test -n "$(REGISTRY)" || { echo "set REGISTRY=ghcr.io/<owner> (no git remote to read it from)"; exit 1; }
	$(PUBLISH_ENGINE) build -f Dockerfile.prod -t $(PUBLISH_IMAGE) .
	$(PUBLISH_ENGINE) push $(PUBLISH_IMAGE)
	@echo "published $(PUBLISH_IMAGE) — CI signs the tagged releases; this one is unsigned"
