# The DEVELOPMENT image: the Go toolchain and nothing of the application. NOT
# the one you ship — `Dockerfile.prod` builds the distroless image that
# `compose.yaml` runs and that `.github/workflows/publish.yml` signs and
# pushes, and that is the only one which should ever reach a registry.
#
#   docker build -t __NAME__:devbox -f Dockerfile .
#   mkdir -p .devcache          # the module and build caches, on the host
#   docker compose -f compose.yaml -f compose.dev.yaml up -d --build
#   delonix compose -f compose.yaml -f compose.dev.yaml up
#
# What it has that the production image deliberately has not: a shell, `go`
# itself, `go test`, `gofmt`, `git` — everything `make check` needs, inside the
# container, against the code you are editing:
#
#   docker compose exec __NAME__ go test ./...
#
# The SOURCE is not copied in. compose.dev.yaml bind-mounts it, so the code the
# container compiles is the code on your disk; and the module/build caches are
# a bind mount too (./.devcache), which is why this file does not warm them —
# anything baked in at /home/dev would be masked by that mount at runtime.
FROM golang:__TEMPLATE_VERSION__-alpine
# git: `go mod download` needs it for any dependency fetched from a VCS, and
# govulncheck wants it on PATH. curl: what the development healthcheck uses,
# since this image (unlike the distroless one) has a shell and a network tool.
# gcc and musl-dev: `make check` runs `go test -race`, and the race detector
# needs cgo and a C toolchain — measured, without them it is "-race requires
# cgo; enable cgo by setting CGO_ENABLED=1". They are the price of this image
# being able to CHECK the code and not only build it.
RUN apk add --no-cache git curl gcc musl-dev
# CGO is NOT disabled here, unlike the production build: `go test -race` needs
# it. The entrypoint's own build passes `CGO_ENABLED=0` explicitly, so the
# binary this container runs is linked the same way the image that ships is.
# -trimpath keeps the paths stable between the two.
# The caches live under /home/dev, which compose.dev.yaml binds to ./.devcache
# so they survive `compose down` — a read-only root filesystem (compose.yaml
# sets one, and an overlay cannot turn it off) leaves nowhere else to put them.
ENV GOFLAGS=-trimpath \
    GOPATH=/home/dev/go \
    GOCACHE=/home/dev/.cache/go-build \
    GOMODCACHE=/home/dev/go/pkg/mod \
    APP_VERSION=dev
# A non-root uid, the same one compose.dev.yaml runs as: a file the container
# writes into the bind-mounted source (go.sum after a `go get`) comes out owned
# by uid 1000 on the host, not by root. If your own uid is not 1000, run
# `chown -R 1000:1000 .devcache` once, or change `user:` in compose.dev.yaml.
RUN addgroup -g 1000 dev && adduser -u 1000 -G dev -s /bin/sh -D dev \
 && mkdir -p /home/dev/go /home/dev/.cache /src \
 && chown -R 1000:1000 /home/dev /src
WORKDIR /src
USER 1000:1000
EXPOSE __PORT__
# This image HAS a shell and curl, so the probe is the plain HTTP one rather
# than the binary's own `healthcheck` subcommand (which is what the distroless
# production image must use). The start period is long: the first container
# start downloads the modules into the empty cache and then compiles.
HEALTHCHECK --interval=10s --timeout=5s --start-period=180s --retries=5 \
    CMD curl -fsS "http://127.0.0.1:__PORT__/api/v1/health/live" >/dev/null || exit 1
STOPSIGNAL SIGTERM
# Compile from the bind mount, then `exec` the binary. `go run` is the obvious
# spelling, but it does not pass SIGTERM on to the program it starts, so a
# `compose down` would wait out the timeout and kill the service instead of
# letting it drain. Building to /tmp (a tmpfs compose.yaml already mounts) and
# exec'ing the result makes the service PID 1 itself, so its ordered shutdown
# runs here exactly as it does in production.
#
# There is no file watcher: Go ships none, and this template pins no
# third-party one rather than pin a version it cannot keep current. After an
# edit, restart the one container — with the build cache in ./.devcache that is
# a couple of seconds, not a cold compile:
#
#   docker compose restart __NAME__      # or: delonix compose restart __NAME__
ENTRYPOINT ["/bin/sh", "-c", "CGO_ENABLED=0 go build -o /tmp/app ./cmd/__NAME__ && exec /tmp/app"]
CMD []
