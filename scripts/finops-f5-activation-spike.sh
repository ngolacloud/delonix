#!/usr/bin/env bash
# =============================================================================
# GO/NO-GO spike — ADR-0129 D5/F5: can an idle workload be STOPPED and brought
# back by the first packet, without a daemon?
#
# F5 is the one phase of ADR-0129 that is gated: "no code until it reports".
# This is the report's apparatus. It builds a throwaway workload of its own on a
# high port, measures six things, prints a verdict table, and removes everything
# it created — including the systemd user units.
#
# What it measures, and why each matters:
#
#   1 WHO HOLDS THE PORT.    In rootless, a published port is held by
#                            `slirp4netns`, not by nftables. Therefore ADR-0066's
#                            DNAT is NOT the lever here.
#   2 WHAT A STOP LEAVES.    The slirp dies with the container, so after a stop
#                            NOTHING is listening: the first packet meets
#                            ECONNREFUSED in microseconds. There is no
#                            first-packet signal in the existing publish path —
#                            that is the finding the whole phase turns on.
#   3 COLD ACTIVATION.       A systemd user socket unit holds the port with ZERO
#                            processes; the first connection starts the workload
#                            and `systemd-socket-proxyd` splices to it. The
#                            client's SYN waits in the kernel backlog.
#   4 IDLE EXIT.             `--exit-idle-time` makes the proxy exit and the
#                            socket re-arm, so the steady state is again zero
#                            processes. This is the guardrail-#1 property.
#   5 THE PORT CONFLICT.     The engine REFUSES to publish a port already held.
#                            So an activated workload cannot keep its public
#                            port: the socket unit owns it and the workload
#                            moves to a private one. That is a visible change to
#                            what `-p` means, and it is a product decision.
#   6 WHAT COMES BACK.       A stop removes the whole cgroup, so the resident set
#                            returns in full — but the RESIDENT SET, never the
#                            declared ceiling, which was not held to begin with.
#
# Usage:  scripts/finops-f5-activation-spike.sh [path-to-delonix]
# Needs:  systemd --user (with linger), /usr/lib/systemd/systemd-socket-proxyd,
#         curl, ss, and a local python image. Touches no existing workload.
# =============================================================================
set -u

BIN="${1:-${DELONIX_BIN:-delonix}}"
IMAGE="${F5_IMAGE:-python:3.12-slim-bookworm}"
NAME="f5-spike-$$"
PUBLIC=19890   # held by systemd while the workload is down
BACKEND=19880  # the workload's own published port
CONFLICT=19881 # for measurement 5
PROXYD=/usr/lib/systemd/systemd-socket-proxyd
UNITS="$HOME/.config/systemd/user"
WORK="$(mktemp -d)"
PASS=0
FAIL=0

say() { printf '%s\n' "$*"; }
ok()   { PASS=$((PASS + 1)); printf '  PASS  %s\n' "$*"; }
bad()  { FAIL=$((FAIL + 1)); printf '  FAIL  %s\n' "$*"; }
note() { printf '  ----  %s\n' "$*"; }

cleanup() {
  systemctl --user stop "$NAME.socket" "$NAME.service" "$NAME-port.socket" \
    "$NAME-port.service" >/dev/null 2>&1
  rm -f "$UNITS/$NAME.socket" "$UNITS/$NAME.service" \
        "$UNITS/$NAME-port.socket" "$UNITS/$NAME-port.service"
  systemctl --user daemon-reload >/dev/null 2>&1
  systemctl --user reset-failed >/dev/null 2>&1
  "$BIN" container rm -f "$NAME" >/dev/null 2>&1
  "$BIN" container rm -f "$NAME-conflict" >/dev/null 2>&1
  rm -rf "$WORK"
}
trap cleanup EXIT

for need in "$PROXYD" "$(command -v curl)" "$(command -v ss)"; do
  [ -x "$need" ] || { say "missing prerequisite: $need"; exit 77; }
done
mkdir -p "$UNITS"

# A near-full disk makes a container start take tens of seconds and turns every
# latency below into a measurement of the disk. Measured on 2026-12-13: the same
# activation took 0.7s with room and 28-44s with none.
FREE_MB=$(df -Pm "$HOME" | awk 'NR==2 {print $4}')
if [ "${FREE_MB:-0}" -lt 2048 ]; then
  say "only ${FREE_MB}MB free on \$HOME — a start would measure the disk, not the activation"
  exit 77
fi

# A port already in use would make every number below a lie about the wrong
# socket, so refuse rather than measure something else.
for p in "$PUBLIC" "$BACKEND" "$CONFLICT"; do
  if ss -ltn | grep -q ":$p "; then
    say "port $p is already in use — this spike needs $PUBLIC, $BACKEND and $CONFLICT free"
    exit 77
  fi
done

say "=== ADR-0129 F5 activation spike ==="
say "binary: $BIN   image: $IMAGE   workload: $NAME"
say ""

"$BIN" container run -d --name "$NAME" -p "$BACKEND:8000" --memory 256M \
  "$IMAGE" python3 -m http.server 8000 >/dev/null 2>&1 \
  || { say "could not start the throwaway workload"; exit 1; }
for _ in $(seq 1 60); do
  curl -sf -o /dev/null --max-time 1 "http://127.0.0.1:$BACKEND/" && break
  sleep 0.5
done

# --- 1. who holds the port ---------------------------------------------------
say "1. who holds a published port"
HOLDER=$(ss -ltnp 2>/dev/null | grep ":$BACKEND " | grep -oE 'users:\(\("[^"]+' | head -1 | sed 's/.*"//')
note "holder of 127.0.0.1:$BACKEND = ${HOLDER:-unknown}"
case "$HOLDER" in
  slirp4netns|passt|pasta) ok "a USERSPACE proxy holds it — ADR-0066's nftables DNAT is not the lever" ;;
  *) bad "unexpected holder '${HOLDER:-none}': re-read the publish path before trusting 2-6" ;;
esac

# --- 6a. the resident set while running (read before the stop) ---------------
# `container inspect` prints no cgroup path and takes no --output: the record
# carries the PID, and /proc/<pid>/cgroup is what the engine itself resolves.
# A container that runs systemd puts its init in .../init.scope; the knobs and
# the accounting live on the leaf ONE LEVEL UP, so strip it (ADR-0129 F1/F3).
CG_PID=$("$BIN" container inspect "$NAME" 2>/dev/null \
      | grep -oE '"pid": *[0-9]+' | head -1 | grep -oE '[0-9]+')
CG_REL=$(sed 's/^0:://' "/proc/${CG_PID:-0}/cgroup" 2>/dev/null | head -1)
CG_REL=${CG_REL%/init.scope}
CG=""
[ -n "$CG_REL" ] && [ -d "/sys/fs/cgroup$CG_REL" ] && CG="/sys/fs/cgroup$CG_REL"
RESIDENT=$(cat "$CG/memory.current" 2>/dev/null || echo 0)
if [ -z "$CG" ] || [ "$RESIDENT" = "0" ]; then
  bad "the cgroup of $NAME did not resolve (pid=${CG_PID:-none} rel=${CG_REL:-none}): measurement 6 cannot run"
fi

# --- 2. what a stop leaves ---------------------------------------------------
say ""
say "2. what the first packet meets after a stop"
"$BIN" container stop -t 1 "$NAME" >/dev/null 2>&1
sleep 0.5
if ss -ltn | grep -q ":$BACKEND "; then
  bad "something still listens on $BACKEND after the stop"
else
  ok "nothing listens on $BACKEND: the listener dies WITH the workload"
fi
T0=$(date +%s.%N)
curl -s -o /dev/null --max-time 5 "http://127.0.0.1:$BACKEND/" 2>/dev/null
RC=$?
T1=$(date +%s.%N)
note "a cold client gets curl rc=$RC after $(printf '%.4f' "$(echo "$T1-$T0" | bc)")s"
[ "$RC" = "7" ] && ok "ECONNREFUSED, not a queue: there is NO first-packet signal to hook" \
                || bad "expected curl rc=7 (refused), got $RC"

# --- 6b. what came back ------------------------------------------------------
if [ -n "$CG" ] && [ ! -d "$CG" ]; then
  ok "the cgroup is gone: the whole resident set ($((RESIDENT / 1024 / 1024)) MiB) came back"
  note "the RESIDENT SET, never the declared 256M — that ceiling was never held"
else
  bad "the cgroup $CG outlived the stop: nothing was given back"
fi

# --- 3 and 4. activation, and the steady state -------------------------------
cat > "$WORK/start-and-wait.sh" <<EOF
#!/bin/bash
set -u
"$BIN" container start "$NAME" >/dev/null 2>&1
READY=no
for n in \$(seq 1 1200); do
  if curl -sf -o /dev/null --max-time 1 http://127.0.0.1:$BACKEND/ 2>/dev/null; then
    READY=yes; break
  fi
  sleep 0.1
done
# LOUD on give-up. The first version budgeted 20s and returned 0 regardless, so
# the proxy spliced to a dead backend and the client saw an unexplained http=000
# — the measurement blamed activation for a backend that had not finished
# starting (and, on 2026-12-13, for a FULL DISK).
echo "\$(date +%s.%N) ready=\$READY after \$n polls" >> "$WORK/activator.log"
[ "\$READY" = yes ] || exit 1
EOF
chmod +x "$WORK/start-and-wait.sh"

cat > "$UNITS/$NAME.socket" <<EOF
[Unit]
Description=ADR-0129 F5 spike: holds the public port while the workload is stopped
[Socket]
ListenStream=127.0.0.1:$PUBLIC
Accept=no
EOF
cat > "$UNITS/$NAME.service" <<EOF
[Unit]
Description=ADR-0129 F5 spike: starts the workload on the first packet, then proxies
Requires=$NAME.socket
After=$NAME.socket
[Service]
ExecStartPre=$WORK/start-and-wait.sh
ExecStart=$PROXYD --exit-idle-time=10s 127.0.0.1:$BACKEND
EOF
systemctl --user daemon-reload
systemctl --user start "$NAME.socket" >/dev/null 2>&1

say ""
say "3. cold activation, five times"
COLD_OK=0
for i in 1 2 3 4 5; do
  systemctl --user stop "$NAME.service" >/dev/null 2>&1
  "$BIN" container stop -t 1 "$NAME" >/dev/null 2>&1
  sleep 0.5
  BEFORE=$(ss -ltn | grep -c ":$BACKEND ")
  S=$(date +%s.%N)
  CODE=$(curl -s -o /dev/null -w '%{http_code}' --max-time 60 "http://127.0.0.1:$PUBLIC/" 2>/dev/null)
  E=$(date +%s.%N)
  printf '  cold %d: backend_listeners_before=%s http=%s elapsed=%.2fs%s\n' \
    "$i" "$BEFORE" "$CODE" "$(echo "$E-$S" | bc)" \
    "$([ "$CODE" = "200" ] || printf '  [%s]' "$(tail -1 "$WORK/activator.log" 2>/dev/null)")"
  [ "$CODE" = "200" ] && [ "$BEFORE" = "0" ] && COLD_OK=$((COLD_OK + 1))
done
[ "$COLD_OK" = "5" ] \
  && ok "5/5 served from a STOPPED workload: the kernel backlog holds the SYN" \
  || bad "only $COLD_OK/5 cold activations served"

say ""
say "4. the steady state after the idle interval"
for _ in $(seq 1 12); do
  [ "$(systemctl --user is-active "$NAME.service")" != "active" ] && break
  sleep 2
done
# By COMM and not `pgrep -f`: the pattern would match this script's own command
# line (the trap that once killed this session's shell), and `pgrep -x` cannot
# match a name over 15 characters at all — it says so and answers 0, which reads
# exactly like the guardrail holding.
PROCS=$(ps -u "$(id -u)" -o comm= 2>/dev/null | grep -c 'proxyd')
ARMED=$(ss -ltn | grep -c ":$PUBLIC ")
note "service=$(systemctl --user is-active "$NAME.service") socket=$(systemctl --user is-active "$NAME.socket") proxyd_processes=$PROCS armed=$ARMED"
if [ "$ARMED" = "1" ] && [ "$PROCS" = "0" ]; then
  ok "the port stays reachable with ZERO resident processes (guardrail #1 holds)"
else
  bad "expected the socket armed and no proxy process"
fi

# --- 5. the port conflict ----------------------------------------------------
say ""
say "5. can the workload keep its public port?"
cat > "$UNITS/$NAME-port.socket" <<EOF
[Unit]
Description=ADR-0129 F5 spike: a held port, for the conflict measurement
[Socket]
ListenStream=127.0.0.1:$CONFLICT
Accept=no
EOF
cat > "$UNITS/$NAME-port.service" <<EOF
[Unit]
Description=ADR-0129 F5 spike: no-op activated service
Requires=$NAME-port.socket
After=$NAME-port.socket
[Service]
ExecStart=/bin/true
EOF
systemctl --user daemon-reload
systemctl --user start "$NAME-port.socket" >/dev/null 2>&1
if [ "$(ss -ltn | grep -c ":$CONFLICT ")" != "1" ]; then
  bad "could not hold $CONFLICT — a socket unit refuses to listen without its service loaded"
else
  if "$BIN" container run -d --name "$NAME-conflict" -p "$CONFLICT:8000" \
      --memory 128M "$IMAGE" python3 -m http.server 8000 >/dev/null 2>&1; then
    bad "the engine published a port systemd already holds — re-check the bind"
  else
    ok "the engine REFUSES a held port: an activated workload must move to a private one"
    note "so the published port shown by the CLI is the private one, not the one clients use"
  fi
fi

say ""
say "=== $PASS pass, $FAIL fail ==="
[ "$FAIL" = "0" ] || exit 1
