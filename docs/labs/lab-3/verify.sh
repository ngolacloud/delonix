#!/usr/bin/env bash
# Lab 3 · verify — FUNCTIONAL assertion of internal DNS and directed isolation.
# Tells "blocked by policy" apart from "service down", and FAILS LOUDLY if the
# db was left open to everyone.
# shellcheck disable=SC2034  # LAB_ID is read by _lib/common.sh (an external file)
LAB_ID=lab-3
DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../_lib/common.sh
. "${DIR}/../_lib/common.sh"
state_load
: "${NET:?run prepare.sh first}" "${NAME_DB:?}" "${NAME_APP:?}" \
  "${IMG_THIRD:?}" "${DB_PORT:?}" "${HOST_PORT:?}"

log "A · the db and the app are Up"
for c in "$NAME_DB" "$NAME_APP"; do
  STATUS="$(container_field "$c" status)"
  case "$STATUS" in *Up*) ok "${c}: ${STATUS}" ;; *) die "container '${c}' is not Up (STATUS: ${STATUS:-empty})" ;; esac
done

log "B · internal DNS: the app resolves '${NAME_DB}' BY NAME"
IP="$(container_resolves "$NAME_APP" "$NAME_DB")"
printf '%s' "$IP" | grep -qE '^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$' \
  || die "'${NAME_APP}' did not resolve '${NAME_DB}' to an IP (getent returned: ${IP:-empty})"
ok "getent hosts ${NAME_DB} → ${IP} (internal DNS, no /etc/hosts and no variables)"

log "C · the port answers the AUTHORIZED peer (proves the service is UP)"
# If this fails, the db is down — and we say so in those words, not as if it
# were policy. It is also the anchor that makes step D unambiguous.
assert_reach "$NAME_APP" "$NAME_DB" "$DB_PORT" 30 "authorized app → ${NAME_DB}:${DB_PORT}"

log "D · DIRECTED isolation: the third container on the SAME network is BLOCKED"
TOK="$(ephemeral_reaches "$NET" "$IMG_THIRD" "$NAME_DB" "$DB_PORT" 4)"
case "$TOK" in
  REACH)
    die "the db was left OPEN TO EVERYONE: a third party on the network '${NET}' reached ${NAME_DB}:${DB_PORT}. The kind: Dependency restricted NOTHING — exactly the failure this lab exists to catch." ;;
  NOTOOL)
    die "no 'nc' in the ephemeral prober (${IMG_THIRD}) — cannot tell a block from a missing tool; assertion inconclusive." ;;
  BLOCK)
    # C proved the db serves the authorized peer RIGHT NOW; so the third party's
    # block can only be policy, not a service that is down. That is the distinction asked for.
    ok "third party → ${NAME_DB}:${DB_PORT} = BLOCKED, while the AUTHORIZED app reaches it (C). Blocked by POLICY, not service down." ;;
  *)
    die "unexpected outcome from the third party's probe: '${TOK:-empty}'" ;;
esac

log "E · the app is a real service: HTTP 200 on the host's published port"
assert_http "http://127.0.0.1:${HOST_PORT}/" 200 20

ok "ALL Lab 3 assertions passed"
