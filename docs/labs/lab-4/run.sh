#!/usr/bin/env bash
# Lab 4 · run — from Delonixfile to image, with NO daemon, and run what you
# built. The engine probes the HEALTHCHECK on its own; `--wait` blocks until it passes.
# shellcheck disable=SC2034  # LAB_ID is read by _lib/common.sh (an external file)
LAB_ID=lab-4
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../_lib/common.sh
. "${DIR}/../_lib/common.sh"
state_load
: "${IMG_BASE:?run prepare.sh first}" "${TAG:?}" "${NAME:?}" "${BUILD_DIR:?}" \
  "${HEALTH_INTERVAL:?}" "${WAIT_TIMEOUT:?}"

log "1. a build directory with a Delonixfile and the file it COPYs"
mkdir -p "$BUILD_DIR"
cat > "${BUILD_DIR}/Delonixfile" <<EOF
FROM ${IMG_BASE}
RUN apk add --no-cache curl
COPY hello.txt /hello.txt
HEALTHCHECK CMD test -f /hello.txt
CMD ["sh", "-c", "cat /hello.txt; sleep 300"]
EOF
echo "built with delonix" > "${BUILD_DIR}/hello.txt"

# A decoy to PROVE the precedence: a Dockerfile that would fail the build (a
# nonexistent base). If `build` without `-f` picked it, the build would die
# here. The build passing with this file present IS the proof that the
# Delonixfile comes first. verify confirms the decoy really was there.
cat > "${BUILD_DIR}/Dockerfile" <<'EOF'
FROM esta-imagem-nao-existe:nunca
RUN false  # if the build picked the Dockerfile, it would die here
EOF

log "2. build WITHOUT -f — the Delonixfile is looked for before any Dockerfile"
"${DELONIX}" build -t "$TAG" "$BUILD_DIR"

log "3. run with --wait: the engine probes the HEALTHCHECK and blocks until it passes"
# Without --wait you would write `until ...; do sleep 1; done` by hand — and badly.
"${DELONIX}" container run -d --name "$NAME" \
  --wait --wait-timeout "$WAIT_TIMEOUT" --health-interval "$HEALTH_INTERVAL" "$TAG"

log "4. the state, through the CLI"
"${DELONIX}" container ps

ok "journey done — now run verify.sh"
