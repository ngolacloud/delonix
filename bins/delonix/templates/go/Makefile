# Every command the README, CI and AGENTS.md mention is a target here.
BIN := server
VERSION ?= dev

.PHONY: fmt fmt-check vet test race cover vuln build dist run smoke check \
        image image-dev devbox chart-lint chart-template publish

fmt:        ## rewrite files with gofmt
	gofmt -w .
fmt-check:  ## fail if a file is not gofmt-formatted
	@test -z "$$(gofmt -l .)" || { gofmt -l .; exit 1; }
vet:
	go vet ./...
test:       ## unit, integration, contract (OpenAPI drift) and architecture tests
	go test ./...
race:
	go test -race -count=1 ./...
cover:
	go test -coverprofile=coverage.out ./...
vuln:       ## known vulnerabilities in the code paths actually used
	go run golang.org/x/vuln/cmd/govulncheck@v1.8.0 ./...
build:
	CGO_ENABLED=0 go build -trimpath -ldflags "-s -w -X main.version=$(VERSION)" -o $(BIN) ./cmd/__NAME__
dist:       ## the binary the VM image is built from: dist/__NAME__ (see artifacts/VMfile)
	@mkdir -p dist
	CGO_ENABLED=0 go build -trimpath -ldflags "-s -w -X main.version=$(VERSION)" -o dist/__NAME__ ./cmd/__NAME__
run: build
	./$(BIN)
smoke:      ## against a running instance: make smoke URL=http://localhost:__PORT__
	sh ./scripts/smoke.sh $(or $(URL),http://localhost:__PORT__)
check: fmt-check vet race build  ## what CI runs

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
# The two images this project has. `Dockerfile.prod` is distroless (one static
# binary, no shell) and is what ships; `Dockerfile` carries the Go toolchain and
# never leaves your box.
PROD_IMAGE ?= __NAME__:prod
DEV_IMAGE  ?= __NAME__:devbox

image:             ## build the production image (distroless, Dockerfile.prod)
	$(PUBLISH_ENGINE) build -f Dockerfile.prod -t $(PROD_IMAGE) .
image-dev:         ## build the development image (Dockerfile)
	$(PUBLISH_ENGINE) build -f Dockerfile -t $(DEV_IMAGE) .

# --- the development stack -----------------------------------------------
# compose.yaml alone runs the PRODUCTION image — the same distroless thing that
# ships. Adding compose.dev.yaml swaps in the dev image, bind-mounts this
# directory over /src and compiles from it, with the module and build caches
# kept in ./.devcache so a restart is a couple of seconds.
#
# The Delonix engine builds on `up` and takes no --build:
#   delonix compose up -f compose.yaml -f compose.dev.yaml
devbox:            ## development stack: the Go toolchain, compiling the source you are editing
	mkdir -p .devcache
	docker compose -f compose.yaml -f compose.dev.yaml up -d --build
	@echo "http://localhost:__PORT__/ — after an edit: docker compose restart __NAME__"

# --- the Kubernetes chart ------------------------------------------------
# `delonix app deploy` installs this chart; these two targets are how you check
# it without a cluster. CHART is the directory `delonix init` generated.
CHART ?= deploy/helm/__NAME__

chart-lint:        ## helm lint the chart
	helm lint $(CHART)
chart-template:    ## render the chart to stdout (what would be applied)
	helm template __NAME__ $(CHART)

publish:           ## build and push the PRODUCTION image (override PUBLISH_ENGINE/REGISTRY/TAG/PUBLISH_IMAGE)
	@test -n "$(REGISTRY)" || { echo "set REGISTRY=ghcr.io/<owner> (no git remote to read it from)"; exit 1; }
	$(PUBLISH_ENGINE) build -f Dockerfile.prod -t $(PUBLISH_IMAGE) .
	$(PUBLISH_ENGINE) push $(PUBLISH_IMAGE)
	@echo "published $(PUBLISH_IMAGE) — CI signs the tagged releases; this one is unsigned"
