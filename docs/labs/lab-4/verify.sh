#!/usr/bin/env bash
# Lab 4 · verify — FUNCTIONAL assertion of the HEALTHCHECK. Proves that the
# STATUS column of `container ps -o json` shows `(healthy)` (not just `Up`), and
# TELLS APART «the build failed» from «the healthcheck never passed». Fails loudly on either.
# shellcheck disable=SC2034  # LAB_ID is read by _lib/common.sh (an external file)
LAB_ID=lab-4
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../_lib/common.sh
. "${DIR}/../_lib/common.sh"
state_load
: "${TAG:?run prepare.sh first}" "${NAME:?}" "${BUILD_DIR:?}" "${WAIT_TIMEOUT:?}"

log "A · the BUILD produced the image (${TAG})"
# First fork: with no image, the build failed — and we say so in that word.
# Everything that follows assumes the image exists.
image_exists "$TAG" \
  || die "BUILD FAILED: the image '${TAG}' does not exist. The error is in the 'build', NOT in the healthcheck — run run.sh and read the build output."
ok "image '${TAG}' present in the local store"

log "B · precedence: the Delonixfile beat a Dockerfile that would have failed"
# The decoy (a Dockerfile with a nonexistent base) must have been there for the
# proof to make sense: the build passed (A) WITH it present → it picked the Delonixfile.
[ -f "${BUILD_DIR}/Dockerfile" ] \
  || die "the decoy Dockerfile is not in ${BUILD_DIR} — I cannot claim the Delonixfile took precedence; run run.sh."
assert_contains "$(cat "${BUILD_DIR}/Dockerfile")" "esta-imagem-nao-existe" \
  "the decoy Dockerfile would fail the build; since the build PASSED, 'delonix build' without -f picked the Delonixfile first"

log "C · the container is Up (it did not exit)"
STATUS="$(container_field "$NAME" status)"
case "$STATUS" in
  *Up*) ok "${NAME}: ${STATUS}" ;;
  "")   die "container '${NAME}' does not exist — the image built but 'run' did not create it." ;;
  *)    die "container '${NAME}' is not Up (STATUS: ${STATUS}) — the process exited; this is not a healthcheck that never passes, it is the container dying." ;;
esac

log "D · HEALTHCHECK: the STATUS column shows (healthy), with retries"
# `(healthy)` only appears after one or two probes, even after --wait has
# returned — so we retry over `container ps -o json`, never a single snapshot.
# Since A already proved the build ran, a «never becomes healthy» here is
# UNAMBIGUOUSLY the healthcheck not passing, not the build.
HEALTHY=""
for _ in $(seq 1 "${WAIT_TIMEOUT}"); do
  STATUS="$(container_field "$NAME" status)"
  case "$STATUS" in
    *"(healthy)"*)   HEALTHY=1; break ;;
    *"(unhealthy)"*) die "HEALTHCHECK FAILED: STATUS='${STATUS}'. The image built (A), but the probe went 'unhealthy' — the problem is the HEALTHCHECK, not the build." ;;
  esac
  sleep 1
done
[ -n "$HEALTHY" ] \
  || die "HEALTHCHECK NEVER PASSED within ${WAIT_TIMEOUT}s: last STATUS='${STATUS:-empty}'. The image exists (A) and the container is Up (C) — so it is NOT the build; it is the health probe that never turned green."
ok "STATUS='${STATUS}' — the engine probed the HEALTHCHECK on its own (no systemd) and the container became (healthy)"

ok "ALL Lab 4 assertions passed"
