# Every command the README, CI and AGENTS.md mention is a target here.
BIN := server
VERSION ?= dev

.PHONY: fmt fmt-check vet test race cover vuln build run smoke check publish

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
ENGINE   ?= docker
REGISTRY ?= ghcr.io/$(shell git config --get remote.origin.url 2>/dev/null | sed -E 's#.*[:/]([^/]+)/[^/]+(\.git)?$$#\1#' | tr 'A-Z' 'a-z')
TAG      ?= dev
PUBLISH_IMAGE ?= $(REGISTRY)/__NAME__:$(TAG)

publish:           ## build and push the image (override ENGINE/REGISTRY/TAG/PUBLISH_IMAGE)
	@test -n "$(REGISTRY)" || { echo "set REGISTRY=ghcr.io/<owner> (no git remote to read it from)"; exit 1; }
	$(ENGINE) build -t $(PUBLISH_IMAGE) .
	$(ENGINE) push $(PUBLISH_IMAGE)
	@echo "published $(PUBLISH_IMAGE) — CI signs the tagged releases; this one is unsigned"
