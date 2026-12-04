# Thin wrappers over cargo and Compose, so the common tasks are one
# word. `make help` lists them.
.DEFAULT_GOAL := help
PORT ?= __PORT__
IMAGE ?= __NAME__:dev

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

.PHONY: image
image: ## Build the container image (the Dockerfile compose.yaml uses)
	docker build -t $(IMAGE) .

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
ENGINE   ?= docker
REGISTRY ?= ghcr.io/$(shell git config --get remote.origin.url 2>/dev/null | sed -E 's#.*[:/]([^/]+)/[^/]+(\.git)?$$#\1#' | tr 'A-Z' 'a-z')
TAG      ?= dev
PUBLISH_IMAGE ?= $(REGISTRY)/__NAME__:$(TAG)

.PHONY: publish
publish:           ## build and push the image (override ENGINE/REGISTRY/TAG/PUBLISH_IMAGE)
	@test -n "$(REGISTRY)" || { echo "set REGISTRY=ghcr.io/<owner> (no git remote to read it from)"; exit 1; }
	$(ENGINE) build -t $(PUBLISH_IMAGE) .
	$(ENGINE) push $(PUBLISH_IMAGE)
	@echo "published $(PUBLISH_IMAGE) — CI signs the tagged releases; this one is unsigned"
