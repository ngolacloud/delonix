# The DEVELOPMENT image: the Rust toolchain and nothing of the application. NOT
# the one you ship — `Dockerfile.prod` builds the distroless image that
# `compose.yaml` runs and that `.github/workflows/publish.yml` signs and
# pushes, and that is the only one which should ever reach a registry.
#
#   docker build -t __NAME__:devbox -f Dockerfile .
#   mkdir -p .devcache          # the cargo registry and target/ cache, on the host
#   docker compose -f compose.yaml -f compose.dev.yaml up -d --build
#   delonix compose -f compose.yaml -f compose.dev.yaml up
#
# What it has that the production image deliberately has not: a shell, `cargo`
# itself, `rustfmt` and `clippy` — everything `make check` needs, inside the
# container, against the code you are editing:
#
#   docker compose exec __NAME__ cargo test --all-targets
#
# The SOURCE is not copied in. compose.dev.yaml bind-mounts it, so the code the
# container compiles is the code on your disk; the cargo caches are a bind
# mount too (./.devcache), which is why this file does not warm them — anything
# baked in at /home/dev would be masked by that mount at runtime.
#
# bookworm, like Dockerfile.prod: the glibc the binary links against is the one
# on the runtime image, so a binary built here also runs there.
FROM rust:__TEMPLATE_VERSION__-slim-bookworm
# curl: what the development healthcheck uses, since this image (unlike the
# distroless one) has a shell and a network tool. pkg-config/libssl-dev: the
# usual price of a dependency that links against OpenSSL; harmless if none does.
RUN apt-get update \
 && apt-get install -y --no-install-recommends curl ca-certificates pkg-config libssl-dev \
 && rm -rf /var/lib/apt/lists/*
# `rust:*-slim` ships cargo, rustc and the standard library and NOTHING else —
# measured: `cargo clippy` in it answers "'cargo-clippy' is not installed for
# the toolchain". `make check` is fmt + clippy + test, so the two components it
# needs are added here; without them this image could build the service but not
# check it, which is half of what it exists for.
RUN rustup component add clippy rustfmt
# The caches live under /home/dev, which compose.dev.yaml binds to ./.devcache
# so they survive `compose down` — a read-only root filesystem (compose.yaml
# sets one, and an overlay cannot turn it off) leaves nowhere else to put them.
# CARGO_TARGET_DIR is deliberately NOT inside the bind-mounted source: a
# target/ written by the container would collide with the one `cargo build`
# writes on the host, and they are not interchangeable (different glibc, and
# `make check` on the host would rebuild the world on every switch).
ENV CARGO_HOME=/home/dev/.cargo \
    CARGO_TARGET_DIR=/home/dev/target \
    RUSTUP_HOME=/usr/local/rustup \
    APP_ENV=development LOG_LEVEL=debug APP_VERSION=dev
# A non-root uid, the same one compose.dev.yaml runs as: a file the container
# writes into the bind-mounted source (Cargo.lock after a `cargo add`) comes out
# owned by uid 1000 on the host, not by root. If your own uid is not 1000, run
# `chown -R 1000:1000 .devcache` once, or change `user:` in compose.dev.yaml.
RUN groupadd -g 1000 dev && useradd -u 1000 -g 1000 -m -s /bin/bash dev \
 && mkdir -p /home/dev/.cargo /home/dev/target /src \
 && chown -R 1000:1000 /home/dev /src
WORKDIR /src
USER 1000:1000
EXPOSE __PORT__
# This image HAS a shell and curl, so the probe is the plain HTTP one rather
# than the binary's own `healthcheck` subcommand (which is what the distroless
# production image must use). The start period is long for a reason: the first
# container start compiles the whole dependency graph into an empty cache.
HEALTHCHECK --interval=10s --timeout=5s --start-period=600s --retries=5 \
    CMD curl -fsS "http://127.0.0.1:__PORT__/api/v1/health/live" >/dev/null || exit 1
STOPSIGNAL SIGTERM
# Build, then `exec` the binary. `cargo run` is the obvious spelling, but it
# stays in the process tree as the parent of the program, so SIGTERM arrives at
# cargo and the service never sees it — a `compose down` would wait out the
# timeout and kill it instead of letting it drain. Building and exec'ing makes
# the service PID 1 itself, so the ordered shutdown in main.rs runs here exactly
# as it does in production.
#
# Debug profile on purpose: a release build of the dependency graph is minutes,
# and this container exists to shorten the edit loop, not to measure throughput.
# There is no file watcher (cargo ships none, and this template pins no
# third-party one). After an edit, restart the one container — with the cache in
# ./.devcache that is an incremental build:
#
#   docker compose restart __NAME__      # or: delonix compose restart __NAME__
ENTRYPOINT ["/bin/sh", "-c", "cargo build && exec \"$CARGO_TARGET_DIR/debug/__NAME__\""]
CMD []
