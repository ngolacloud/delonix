#!/usr/bin/env bash
# A published TCP port takes a burst of connections (#1742).
#
#   e2e_publish_burst.sh <scenario> <binary> [prefix]
#
#   own      a container with its own slirp4netns (`-p`, no network)
#   restart  the same container after `container restart`
#   shared   a container on a network, published by the node's one slirp4netns
#
# Called by `scripts/e2e.sh`, one scenario per check; runs on its own against
# any binary, with `DELONIX_ROOT` and `DELONIX_NET_RUNTIME_DIR` already isolated
# by the caller. Exits 0 (right), 1 (defect, with the measurement in the output)
# or 77 (the host does not let it measure).
#
# libslirp opens every port with `listen(s, 1)`. The length of the queue is the
# verdict that does not depend on timing: `ss -ltn` prints it, 1 on the binary
# without the fix. The burst is what a user sees: 100 connections at once, and
# none may wait the second a dropped SYN costs. With the short queue SOME runs
# of the burst pass, so it never stands alone.
#
# The server is nginx because its own queue is 511. busybox `httpd` listens with
# 9 and drops part of a burst of 100 by itself, with or without a published port.
set -u
SC=$1 BIN=$2 PFX=${3:-pb}
IMG=${E2E_NGINX_IMAGE:-docker.io/library/nginx:1.29-alpine}
NAME="$PFX-burst-$SC" NET="${PFX}burst"

for t in ss python3; do
  command -v "$t" >/dev/null 2>&1 || { echo "no $t on this host"; exit 77; }
done
MAX=$(cat /proc/sys/net/core/somaxconn)
[ "$MAX" -ge 128 ] || { echo "net.core.somaxconn is $MAX: no room for a burst of 100"; exit 77; }

cleanup() {
  "$BIN" container rm -f "$NAME" >/dev/null 2>&1
  [ "$SC" = shared ] && "$BIN" network rm "$NET" >/dev/null 2>&1
}
trap cleanup EXIT
cleanup
"$BIN" image pull "$IMG" >/dev/null 2>&1 || { echo "cannot pull $IMG"; exit 77; }

PORT=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')
NETARGS=()
if [ "$SC" = shared ]; then
  "$BIN" network create "$NET" >/dev/null || exit 1
  NETARGS=(--net "$NET")
fi
"$BIN" container run -d --name "$NAME" "${NETARGS[@]}" -p "$PORT:80" "$IMG" >/dev/null || exit 1
if [ "$SC" = restart ]; then
  "$BIN" container restart -t 1 "$NAME" >/dev/null || exit 1
fi

python3 - "$PORT" <<'P' || exit 1
import socket, subprocess, sys, threading, time

port = int(sys.argv[1])

def ask():
    with socket.create_connection(("127.0.0.1", port), 10) as s:
        s.sendall(b"GET / HTTP/1.0\r\n\r\n")
        return s.recv(12).startswith(b"HTTP/")

for _ in range(100):
    try:
        if ask():
            break
    except OSError:
        pass
    time.sleep(0.1)
else:
    sys.exit(f"nothing answers on port {port}")

row = subprocess.run(["ss", "-Hltn", f"sport = :{port}"], capture_output=True, text=True).stdout.split()
queue = int(row[2])
print(f"accept queue: {queue}")
if queue <= 1:
    sys.exit("the published port still holds one waiting connection")

n, gate, took, bad = 100, threading.Barrier(100), [], []
def one():
    gate.wait()
    start = time.monotonic()
    try:
        (took if ask() else bad).append(time.monotonic() - start)
    except OSError as e:
        bad.append(type(e).__name__)
threads = [threading.Thread(target=one) for _ in range(n)]
for t in threads: t.start()
for t in threads: t.join()
slow = sum(t > 1 for t in took)
print(f"{n} at once: {len(took)} answered, {len(bad)} failed, {slow} over 1 s, slowest {max(took, default=0):.3f} s")
sys.exit(1 if bad or slow else 0)
P
