# The DEVELOPMENT image: Node with pnpm, the Nest CLI and a shell, and nothing
# of the application. NOT the one you ship — `Dockerfile.prod` builds the
# distroless image that `compose.yaml` runs and that
# `.github/workflows/publish.yml` signs and pushes, and that is the only one
# which should ever reach a registry.
#
#   docker build -t __NAME__:devbox -f Dockerfile .
#   docker compose -f compose.yaml -f compose.dev.yaml up -d --build
#   delonix compose -f compose.yaml -f compose.dev.yaml up
#
# What it has that the production image deliberately has not: a shell, pnpm,
# the dev dependencies and the Nest CLI — so the container runs `pnpm
# start:dev`, which recompiles and restarts the service on every save, and the
# test suites run inside it:
#
#   docker compose exec __NAME__ pnpm test
#
# The SOURCE is not copied in: compose.dev.yaml bind-mounts it, so the code the
# container runs is the code on your disk — and so is `node_modules`, which is
# why this image installs none. The entrypoint installs them on first start if
# the checkout has none, into the bind mount, so a machine with no Node at all
# can still run this stack.
#
# Node 24, the same major as the distroless runtime `Dockerfile.prod` uses (and
# the minimum `package.json` declares), so a `node_modules` built here (native
# addons included) is the one that runs in production.
FROM node:24-slim
# pnpm comes from corepack, at the exact version `package.json` pins
# (`packageManager`), fetched HERE so the container needs no network to start
# and no writable HOME to unpack a package manager into. COREPACK_HOME is
# /opt/corepack and world-readable because the container runs as uid 1000,
# while this install runs as root.
ENV COREPACK_HOME=/opt/corepack \
    COREPACK_ENABLE_DOWNLOAD_PROMPT=0 \
    NODE_ENV=development \
    SERVICE_VERSION=dev \
    APP_VERSION=dev
# curl: what the development healthcheck uses. The production image has neither
# a shell nor curl, which is why its probe is a one-line `node -e` instead.
RUN apt-get update \
 && apt-get install -y --no-install-recommends curl ca-certificates \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /app
# Only the manifest, and only so `corepack install` can read `packageManager`
# from it. The bind mount replaces it at runtime with the same file.
COPY package.json ./
RUN corepack enable && corepack install && chmod -R a+rX /opt/corepack
# HOME must be writable (pnpm keeps its store and its logs there) and the root
# filesystem is read-only in compose.yaml, which an overlay cannot undo — so
# HOME is /tmp, which compose.yaml mounts as a tmpfs. The store being on a
# different filesystem from node_modules costs pnpm its hard links; it copies
# instead, which is slower and correct.
ENV HOME=/tmp XDG_CACHE_HOME=/tmp/.cache XDG_DATA_HOME=/tmp/.local/share
# node:24-slim already ships a `node` user at uid 1000 — the same id
# compose.dev.yaml runs as, so files the container writes into the checkout
# (node_modules, dist/, a changed pnpm-lock.yaml) come out owned by you and not
# by root.
USER 1000:1000
EXPOSE __PORT__
HEALTHCHECK --interval=10s --timeout=5s --start-period=180s --retries=5 \
    CMD curl -fsS "http://127.0.0.1:__PORT__/api/v1/health/live" >/dev/null || exit 1
STOPSIGNAL SIGTERM
# `pnpm start:dev` is `nest start --watch`: it recompiles into dist/ and
# restarts on every save, which is the whole point of this image. The
# dependencies are installed on first start if the bind mount has none — that
# is the one case where this container writes into your checkout, and it writes
# exactly what `pnpm install` would have written on the host.
#
# `exec` so that pnpm, and through it the Nest CLI, is the process that
# receives SIGTERM. In production there is no watcher and no package manager:
# node is PID 1 itself and owns the ordered shutdown.
ENTRYPOINT ["/bin/sh", "-c", "[ -d node_modules ] || pnpm install; exec pnpm start:dev"]
CMD []
