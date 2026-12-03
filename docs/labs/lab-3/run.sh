#!/usr/bin/env bash
# Lab 3 · run — a network of your own, internal DNS by name, and DIRECTED
# reachability with `kind: Dependency`. "Same network, two outcomes."
# shellcheck disable=SC2034  # LAB_ID is read by _lib/common.sh (an external file)
LAB_ID=lab-3
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../_lib/common.sh
. "${DIR}/../_lib/common.sh"
state_load
: "${NET:?run prepare.sh first}" "${NAME_DB:?}" "${NAME_APP:?}" \
  "${IMG_DB:?}" "${IMG_APP:?}" "${IMG_THIRD:?}" "${DB_PORT:?}" "${HOST_PORT:?}" "${DEP_FILE:?}"

log "1. a network of your own (internal DNS comes for free, nothing to configure)"
"${DELONIX}" network create "$NET"

log "2. database and app, both on the network ${NET}"
"${DELONIX}" container run -d --name "$NAME_DB"  --net "$NET" -e POSTGRES_PASSWORD=x "$IMG_DB"
"${DELONIX}" container run -d --name "$NAME_APP" --net "$NET" -p "${HOST_PORT}:80" "$IMG_APP"

log "3. the app resolves '${NAME_DB}' BY NAME — no /etc/hosts, no variables"
IP="$(container_resolves "$NAME_APP" "$NAME_DB")"
[ -n "$IP" ] && printf '    getent hosts %s → %s\n' "$NAME_DB" "$IP" || warn "no resolution yet (verify retries)"

# Wait for the db to OPEN 5432 (postgres is slow to warm up). Without this, the
# step-4 baseline would say BLOCK because the service is not ready yet — not
# because of policy.
log "3b. wait for the db to open ${DB_PORT} (postgres warms up slowly)"
assert_reach "$NAME_APP" "$NAME_DB" "$DB_PORT" 120 "db ready (via app)"

log "4. BEFORE the policy: a third container on the SAME network REACHES the db"
BEFORE="$(ephemeral_reaches "$NET" "$IMG_THIRD" "$NAME_DB" "$DB_PORT" 4)"
printf '    third party → %s:%s = %s\n' "$NAME_DB" "$DB_PORT" "$BEFORE"

log "5. close the db to everything but the app — kind: Dependency (lowers to NetworkPolicy)"
cat > "$DEP_FILE" <<EOF
apiVersion: networking.delonix.io/v1beta1
kind: Dependency
metadata:
  name: app-knows-db
spec:
  from: ${NAME_APP}
  to: ${NAME_DB}
  ports: ["${DB_PORT}"]
EOF
"${DELONIX}" stack apply -f "$DEP_FILE"

log "6. AFTER the policy: the SAME third party no longer reaches it — directed reachability"
AFTER="$(ephemeral_reaches "$NET" "$IMG_THIRD" "$NAME_DB" "$DB_PORT" 4)"
printf '    third party → %s:%s = %s  (the app still reaches it)\n' "$NAME_DB" "$DB_PORT" "$AFTER"

ok "journey done — now run verify.sh"
