# shellcheck shell=bash
# Shared library for the Delonix executable labs.
#
# Lab model (docs §7): each lab is four idempotent phases —
#   prepare.sh  → ensures the prerequisites and leaves the ground ready
#   run.sh      → runs the journey (the commands the reader learns)
#   verify.sh   → ASSERTS a FUNCTIONAL outcome (not an isolated exit code)
#   cleanup.sh  → removes ONLY what the lab created
# plus an orchestrator, lab.sh, that runs the four in order.
#
# Each phase `source`s this library. The binary is resolved from
# `${DELONIX:-delonix}`: a reader who installed with install.sh sets nothing;
# live validation points DELONIX at the binary that was built.
#
# State shared between phases (names, ports) lives in a file in the state
# directory, so that `verify` and `cleanup` know exactly what `run` created.

set -euo pipefail

DELONIX="${DELONIX:-delonix}"

# Lab state directory (overridable, to run several labs in parallel).
LAB_STATE_DIR="${LAB_STATE_DIR:-${TMPDIR:-/tmp}/delonix-lab-${LAB_ID:-unknown}}"
LAB_STATE_FILE="${LAB_STATE_DIR}/state.env"

mkdir -p "${LAB_STATE_DIR}"

# --- readable output ---------------------------------------------------------
_c() { printf '\033[%sm' "$1" 2>/dev/null || true; }
log()   { printf '%s▸%s %s\n' "$(_c 36)" "$(_c 0)" "$*"; }
ok()    { printf '%s✓%s %s\n' "$(_c 32)" "$(_c 0)" "$*"; }
warn()  { printf '%s!%s %s\n' "$(_c 33)" "$(_c 0)" "$*" >&2; }
die()   { printf '%s✗%s %s\n' "$(_c 31)" "$(_c 0)" "$*" >&2; exit 1; }

# --- state shared between phases ---------------------------------------------
state_set() { # key value
  local k="$1" v="$2"
  touch "${LAB_STATE_FILE}"
  grep -v "^${k}=" "${LAB_STATE_FILE}" > "${LAB_STATE_FILE}.tmp" 2>/dev/null || true
  mv "${LAB_STATE_FILE}.tmp" "${LAB_STATE_FILE}"
  printf '%s=%q\n' "$k" "$v" >> "${LAB_STATE_FILE}"
}
# shellcheck disable=SC1090  # state path resolved at runtime, not a constant
state_load() { [ -f "${LAB_STATE_FILE}" ] && . "${LAB_STATE_FILE}" || true; }

# --- prerequisites -----------------------------------------------------------
need() { command -v "$1" >/dev/null 2>&1 || die "missing from PATH: $1"; }

# --- removal that proves itself ------------------------------------------------
# Removes one resource and REPORTS WHAT HAPPENED, using the engine's classed exit
# codes: 0 = removed, 4 = it did not exist. Anything else is retried until the
# deadline — on a busy host `container rm -f` can answer DX-8101 ("still
# exiting", the record is kept on purpose) while the kernel flushes the
# container's writes — and then fails LOUDLY with the engine's own message.
# Never `rm … >/dev/null 2>&1 || warn "it no longer existed"`: that turns a
# failed removal into a lie and leaves the resource behind.
_remove_until() { # LABEL TIMEOUT_S COMMAND [ARGS...] -> 0 removed/gone, 1 still there
  local label="$1" timeout="$2" out rc deadline
  shift 2
  deadline=$((SECONDS + timeout))
  while :; do
    if out="$("$@" 2>&1)"; then rc=0; else rc=$?; fi
    case "$rc" in
      0) ok "${label}: removed"; return 0 ;;
      4) ok "${label}: already gone"; return 0 ;;
    esac
    if [ "$SECONDS" -ge "$deadline" ]; then
      warn "${label}: could not be removed (exit ${rc}): ${out}"
      return 1
    fi
    warn "${label}: not removed yet (exit ${rc}) — retrying"
    sleep 5
  done
}
# Before a run: a leftover that cannot be removed stops the lab here.
remove_or_die() { _remove_until "$@" || die "$1: still there — remove it and run the lab again"; }
# In cleanup: try EVERY resource, remember what stayed, and fail at the end
# (cleanup_finish) naming it — stopping at the first failure would leave the
# rest behind too.
CLEANUP_LEFT=()
remove_or_record() { _remove_until "$@" || CLEANUP_LEFT+=("$1"); }
cleanup_finish() {
  [ "${#CLEANUP_LEFT[@]}" -eq 0 ] || die "cleanup incomplete — still there: ${CLEANUP_LEFT[*]}"
}

# --- container queries (stable JSON output, ADR-0005) ------------------------
# `delonix container ps` does not mimic Docker's `--format`: the structured
# output is `-o json`. We read the fields with python3 (always present), not jq.
_ps_json() { "${DELONIX}" container ps -a -o json 2>/dev/null; }
container_field() { # NAME FIELD(name|status|image|ports|id) -> value or empty
  _ps_json | python3 -c '
import sys, json
name, field = sys.argv[1], sys.argv[2]
try: data = json.load(sys.stdin)
except Exception: sys.exit(0)
for c in data or []:
    if c.get("name") == name:
        print(c.get(field, "")); break
' "$1" "$2"
}
container_exists() { [ -n "$(container_field "$1" name)" ]; }

# Is there a local image with this repo:tag? (reads `image ls -o json`, not a
# grep of the table — the structured output is the stable truth, ADR-0005.)
image_exists() { # REPO:TAG
  "${DELONIX}" image ls -o json 2>/dev/null | python3 -c '
import sys, json
tag = sys.argv[1]
try: data = json.load(sys.stdin)
except Exception: sys.exit(1)
for img in data or []:
    if tag in (img.get("repo_tags") or []):
        sys.exit(0)
sys.exit(1)
' "$1"
}

# --- VM queries (stable JSON output, ADR-0005) -------------------------------
# `vm ls -o json` carries name/status/ip/backend/image/... We read one field
# with python3, as in `container_field`. (`snapshot ls`/`describe vm` do NOT
# accept `-o json` — they are text.)
vm_field() { # NAME FIELD(status|ip|backend|image|memory|vcpus) -> value or empty
  "${DELONIX}" vm ls -o json 2>/dev/null | python3 -c '
import sys, json
name, field = sys.argv[1], sys.argv[2]
try: data = json.load(sys.stdin)
except Exception: sys.exit(0)
for v in data or []:
    if v.get("name") == name:
        val = v.get(field, ""); print("" if val is None else val); break
' "$1" "$2"
}

# Is there a LOCAL VM image with this name/tag? (reads `vm image ls -o json`,
# the stable truth — ADR-0005 — not a grep of the table). The counterpart of
# `image_exists`, but for the VM image store, not the container one.
vm_image_exists() { # NAME[:TAG]
  "${DELONIX}" vm image ls -o json 2>/dev/null | python3 -c '
import sys, json
want = sys.argv[1]
try: data = json.load(sys.stdin)
except Exception: sys.exit(1)
for img in data or []:
    if img.get("name") == want:
        sys.exit(0)
sys.exit(1)
' "$1"
}

# Waits for the VM to be Running with an IPv4 assigned (cloud-init/DHCP takes
# time). Echoes the IP and returns 0; returns 1 on timeout. The caller's
# message tells "never Running" apart from "Running but no IP".
vm_wait_running_ip() { # NAME [timeout_s] -> echoes IP
  local name="$1" timeout="${2:-60}" st ip
  for _ in $(seq 1 "${timeout}"); do
    st="$(vm_field "$name" status)"; ip="$(vm_field "$name" ip)"
    if [ "$st" = "Running" ] && printf '%s' "$ip" | grep -qE '^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$'; then
      printf '%s' "$ip"; return 0
    fi
    sleep 1
  done
  return 1
}

delonix_ok() {
  if ! "${DELONIX}" version >/dev/null 2>&1 && ! "${DELONIX}" --version >/dev/null 2>&1; then
    die "the binary '${DELONIX}' does not respond. Install Delonix or set DELONIX=<path>."
  fi
  ok "delonix present: $("${DELONIX}" --version 2>/dev/null | head -1)"
}

# First free TCP port starting at $1 (default 18080) — avoids collisions.
free_port() {
  local p="${1:-18080}"
  while ss -ltn 2>/dev/null | awk '{print $4}' | grep -qE "[:.]${p}$"; do
    p=$((p + 1))
  done
  printf '%s' "$p"
}

# --- functional assertions ---------------------------------------------------
# Retries until the timeout: the FUNCTIONAL outcome, not an instantaneous exit code.
assert_http() { # url expected_code [timeout_s]
  local url="$1" want="${2:-200}" timeout="${3:-20}" code=""
  for _ in $(seq 1 "${timeout}"); do
    code="$(curl -s -o /dev/null -w '%{http_code}' "$url" 2>/dev/null || echo 000)"
    [ "$code" = "$want" ] && { ok "HTTP ${code} at ${url}"; return 0; }
    sleep 1
  done
  die "expected HTTP ${want} at ${url}, got ${code}"
}

assert_contains() { # haystack needle message
  local hay="$1" needle="$2" msg="${3:-expected content}"
  if printf '%s' "$hay" | grep -qF -- "$needle"; then ok "$msg"; else die "$msg (not found: $needle)"; fi
}

# --- user network: internal DNS and directed reachability --------------------
# Name resolution THROUGH the internal DNS, from INSIDE a container (getent, musl).
# Echoes the IP (first column of the first line), or empty if it does not resolve.
container_resolves() { # CONTAINER NAME -> IP or empty
  "${DELONIX}" container exec "$1" getent hosts "$2" 2>/dev/null | awk 'NR==1{print $1}'
}

# TCP probe made from INSIDE the network — the only vantage point that sees the
# policy. Echoes exactly ONE token, so the caller does NOT confuse three outcomes:
#   REACH  — the port answered (TCP connection established)
#   BLOCK  — refused/no route (policy or service) within the timeout
#   NOTOOL — the prober has no `nc`: this is NOT a block, it is a missing tool
_probe_body() { # TARGET PORT TIMEOUT -> sh script that echoes the token
  printf 'command -v nc >/dev/null 2>&1 || { echo NOTOOL; exit 0; }; if nc -z -w%s %s %s 2>/dev/null; then echo REACH; else echo BLOCK; fi' "$3" "$1" "$2"
}
# From a container that is ALREADY running (a peer with identity — e.g. the authorized app).
container_reaches() { # CONTAINER TARGET PORT [timeout_s]
  "${DELONIX}" container exec "$1" sh -c "$(_probe_body "$2" "$3" "${4:-3}")" 2>/dev/null | tail -1
}
# From a new EPHEMERAL container on the network (the "third party" with no identity).
ephemeral_reaches() { # NETWORK IMAGE TARGET PORT [timeout_s]
  "${DELONIX}" container run --rm --net "$1" "$2" sh -c "$(_probe_body "$3" "$4" "${5:-3}")" 2>/dev/null | tail -1
}

# Asserts, with retries, that the AUTHORIZED peer reaches the target (the target
# may still be warming up — e.g. postgres takes a while to open 5432). Tells a
# service that is down apart from a missing tool; passes only when the token is
# exactly REACH.
assert_reach() { # CONTAINER TARGET PORT [timeout_s] [label]
  local c="$1" host="$2" port="$3" timeout="${4:-20}" label="${5:-$1→$2:$3}" tok=""
  for _ in $(seq 1 "${timeout}"); do
    tok="$(container_reaches "$c" "$host" "$port" 2)"
    case "$tok" in
      REACH)  ok "${label}: port ${port} answers (REACH, from inside the network)"; return 0 ;;
      NOTOOL) die "${label}: no 'nc' in '${c}' — cannot prove reachability (this is not a block, it is a missing tool)" ;;
    esac
    sleep 1
  done
  die "${label}: the AUTHORIZED peer cannot reach ${host}:${port} (last: ${tok:-empty}) — service down, NOT policy"
}

# --- cgroup v2 (rootless limits) ---------------------------------------------
# PID of the container's root process. `container inspect` returns an ARRAY
# (ADR-0005), so we read `[0].pid` — with python3, not jq.
container_pid() { # NAME -> pid or empty
  "${DELONIX}" container inspect "$1" 2>/dev/null | python3 -c '
import sys, json
try: data = json.load(sys.stdin)
except Exception: sys.exit(0)
if isinstance(data, dict): data = [data]
for c in data or []:
    if c.get("pid"): print(c["pid"]); break
'
}

# Relative cgroup v2 path of a PID (the `0::` line of /proc/PID/cgroup).
cgroup_path_of_pid() { # PID -> /user.slice/.../dlx-<id>  or empty
  awk -F: '/^0::/{print $3}' "/proc/$1/cgroup" 2>/dev/null
}

# Asserts a REAL kernel cgroup file (the truth, not the CLI's output).
# Tells THREE outcomes apart — does not conflate them:
#   controller absent (file does not exist) → die with its own message
#   limit NOT applied (value == "max")      → die: delegation missing / silent
#   value != expected                       → die: wrong limit
# and passes only when the value is exactly the expected one.
assert_cgroup() { # PID file expected [label]
  local pid="$1" file="$2" want="$3" label="${4:-$2}"
  local rel abs got
  rel="$(cgroup_path_of_pid "$pid")"
  [ -n "$rel" ] || die "${label}: could not read the cgroup of PID ${pid}"
  abs="/sys/fs/cgroup${rel}/${file}"
  if [ ! -e "$abs" ]; then
    die "${label}: controller ABSENT (${file} does not exist in ${rel}). This is NOT 'limit not applied' — it is the controller that was never delegated down to you (e.g. cpuset/io on a stock host)."
  fi
  got="$(cat "$abs" 2>/dev/null || true)"
  if [ "$got" = "max" ]; then
    die "${label}: limit NOT applied (${file}=max). cgroup delegation is not in place — the container runs with NO ceiling, silently. This is exactly what the lab asks you to prove."
  fi
  if [ "$got" != "$want" ]; then
    die "${label}: expected ${file}=${want}, read ${got} from the REAL cgroup — the limit did not take hold."
  fi
  ok "${label}: ${file}=${got} (read from the REAL kernel cgroup, not from the command's output)"
}
