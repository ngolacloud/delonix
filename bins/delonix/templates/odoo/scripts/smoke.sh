#!/bin/sh
# Smoke test against a RUNNING __NAME__ stack (after `delonix compose up`).
# Usage: scripts/smoke.sh [base-url]   (default http://127.0.0.1:__PORT__)
#   SMOKE_PROFILE=dev      when compose.yaml mounts config/odoo-dev.conf
#                          (the database manager is ON there, on purpose).
#   SMOKE_PROFILE=staging  when it mounts config/odoo-staging.conf — the
#                          production shape, so the production checks apply.
set -eu
BASE=${1:-http://127.0.0.1:__PORT__}
PROFILE=${SMOKE_PROFILE:-prod}
case $PROFILE in
    prod|staging|dev) ;;
    *) echo "smoke: unknown SMOKE_PROFILE '$PROFILE' (prod|staging|dev)" >&2; exit 2 ;;
esac

fail=0
check() { # check <description> <command...>
    desc=$1; shift
    if "$@" >/dev/null 2>&1; then echo "ok   $desc"; else echo "FAIL $desc"; fail=1; fi
}

check "/web/health answers pass" sh -c "curl -fsS '$BASE/web/health' | grep -q '\"pass\"'"
# staging runs the production checks on purpose: same workers, same
# `list_db = False`. An unknown profile is refused above rather than silently
# taking this branch — a typo must not report a passing production smoke.
if [ "$PROFILE" != dev ]; then
    check "the login page is served (the database exists)" \
        sh -c "curl -fsS '$BASE/web/login' | grep -q 'name=\"login\"'"
    check "the database manager is disabled" \
        sh -c "curl -fsS '$BASE/web/database/manager' | grep -qi 'disabled'"
    check "the factory password admin/admin no longer works" sh -c "
        curl -fsS -H 'Content-Type: application/json' \
          -d '{\"jsonrpc\":\"2.0\",\"params\":{\"db\":\"__NAME__\",\"login\":\"admin\",\"password\":\"admin\"}}' \
          '$BASE/web/session/authenticate' | grep -q 'AccessDenied'"
else
    check "the database manager is reachable (dev)" \
        sh -c "curl -fsSL '$BASE/web/database/manager' | grep -qi 'master password\\|database'"
fi

[ "$fail" -eq 0 ] && echo "smoke: all checks passed" || { echo "smoke: FAILED"; exit 1; }
