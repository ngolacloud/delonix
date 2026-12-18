#!/usr/bin/env python3
"""Ensure a TrueNAS data pool exists, over the appliance's own REST API.

The installer this repo drives (`build-truenas.sh`) lays down the OS and
nothing else: a fresh appliance has NO data pool, and a pool is not something
an image can carry -- it lives on a data disk, and the image is one disk, the
boot disk. So the pool is a FIRST-BOOT step against a running appliance, the
way the install is a step against a running installer.

  TRUENAS_PASSWORD=... truenas_pool.py https://127.0.0.1:19443 tank DLX-DATA-0001

Measured against TrueNAS SCALE 25.10.5 on 2026-12-18:

  * `/api/v2.0` is alive and asks for auth (HTTP 401 before credentials). The
    `delonix-provider-truenas` crate speaks that same API, so this helper and
    the provider stand or fall together.
  * `/disk/get_unused` is GONE (404) in this release; `/disk` is not, so the
    candidate disks are filtered here instead.
  * `pool.create` REFUSES two disks that report the same serial:
    `[EINVAL] pool_create.topology: Disks have duplicate serial numbers:
    None (vda, vdb)` -- which is what a pair of plain `-drive if=virtio` disks
    looks like, both with an empty serial. There is an `allow_duplicate_serials`
    override, and this helper does NOT use it: that guard is how the NAS stops
    you striping across one physical disk it saw twice. Give the drives real
    serials instead (`-device virtio-blk-pci,serial=...`), which is what
    `verify-truenas.sh` does and what this helper then selects on.

Stdlib only, on purpose: the appliance serves a self-signed certificate, which
`ssl` can be told to accept, and that is the only unusual thing about the
transport. No venv, nothing to install.
"""
import json
import os
import ssl
import sys
import time
import urllib.error
import urllib.request

BASE = sys.argv[1].rstrip("/") if len(sys.argv) > 1 else "https://127.0.0.1:19443"
POOL = sys.argv[2] if len(sys.argv) > 2 else "tank"
SERIAL = sys.argv[3] if len(sys.argv) > 3 else ""
USER = os.environ.get("TRUENAS_USER", "truenas_admin")
# From the environment, never argv: argv is world-readable in `ps`.
PASSWORD = os.environ.get("TRUENAS_PASSWORD")
DEADLINE = int(os.environ.get("TRUENAS_API_DEADLINE", "600"))

if not PASSWORD:
    raise SystemExit("TRUENAS_PASSWORD must be set (the appliance's web password)")
if not SERIAL:
    raise SystemExit("usage: truenas_pool.py <base-url> <pool> <data-disk-serial>")

CTX = ssl.create_default_context()
CTX.check_hostname = False
CTX.verify_mode = ssl.CERT_NONE


def call(path, payload=None, method=None, timeout=60):
    """One REST v2.0 call. Returns parsed JSON, or raises with the NAS's text."""
    url = f"{BASE}/api/v2.0{path}"
    data = json.dumps(payload).encode() if payload is not None else None
    req = urllib.request.Request(url, data=data, method=method or ("POST" if data else "GET"))
    req.add_header("Content-Type", "application/json")
    # Basic auth by hand: one header beats pulling in a credential manager.
    import base64

    token = base64.b64encode(f"{USER}:{PASSWORD}".encode()).decode()
    req.add_header("Authorization", f"Basic {token}")
    try:
        with urllib.request.urlopen(req, timeout=timeout, context=CTX) as r:
            body = r.read().decode()
    except urllib.error.HTTPError as e:
        raise SystemExit(f"!! {method or 'GET'} {path} -> HTTP {e.code}: {e.read().decode()[:400]}")
    return json.loads(body) if body.strip() else None


def wait_for_api():
    """Retry until the middleware answers at all.

    A TCP probe proves nothing through a QEMU hostfwd, which accepts the
    connection from the first second of boot whether or not anything listens
    inside the guest. An HTTP status -- even 401 -- is the first thing that
    does.
    """
    waited = 0
    while True:
        try:
            urllib.request.urlopen(f"{BASE}/api/v2.0/system/info", timeout=5, context=CTX)
            break
        except urllib.error.HTTPError:
            break  # 401 is an answer: the middleware is up
        except Exception as e:
            if waited >= DEADLINE:
                raise SystemExit(f"!! the API never answered after {waited}s: {e!r}")
            time.sleep(10)
            waited += 10
            if waited % 60 == 0:
                print(f"    still waiting for the middleware ({waited}s)", flush=True)
    print(f"==> the API answers after ~{waited}s", flush=True)
    return waited


def job(jid, timeout=900):
    """Wait on a middleware job, and fail with the NAS's own error."""
    waited = 0
    while waited < timeout:
        j = call(f"/core/get_jobs?id={jid}")[0]
        if j["state"] in ("SUCCESS", "FAILED", "ABORTED"):
            if j["state"] != "SUCCESS":
                raise SystemExit(f"!! job {jid} {j['state']}: {j.get('error')}")
            return j
        time.sleep(3)
        waited += 3
    raise SystemExit(f"!! job {jid} still {j['state']} after {timeout}s")


def main():
    wait_for_api()
    info = call("/system/info")
    print(f"==> TrueNAS {info['version']} on {info['hostname']}", flush=True)

    for p in call("/pool"):
        if p["name"] == POOL:
            print(f"==> pool {POOL!r} already exists: {p['status']} at {p['path']}", flush=True)
            return 0

    # Never the boot disk. The NAS knows which one that is, so this is its
    # answer and not an assumption about naming: `vda` today, anything
    # tomorrow.
    boot = set(call("/boot/get_disks"))
    disks = call("/disk")
    match = [d for d in disks if (d.get("serial") or "") == SERIAL]
    if not match:
        seen = {d["name"]: d.get("serial") for d in disks}
        raise SystemExit(f"!! no disk with serial {SERIAL!r}; the NAS sees {seen}")
    if len(match) > 1:
        raise SystemExit(f"!! {len(match)} disks share serial {SERIAL!r}: {[d['name'] for d in match]}")
    disk = match[0]
    if disk["name"] in boot:
        raise SystemExit(
            f"!! {disk['name']} (serial {SERIAL}) is the BOOT disk -- creating a pool on it "
            f"would wipe the appliance"
        )
    print(f"==> creating pool {POOL!r} on {disk['name']} ({disk['size']} bytes, serial {SERIAL})", flush=True)

    jid = call(
        "/pool",
        {
            "name": POOL,
            # One disk, so STRIPE: there is nothing to mirror against. A
            # single-disk pool has NO redundancy, which is fine for a test
            # target and is not fine for data anyone would miss.
            "topology": {"data": [{"type": "STRIPE", "disks": [disk["name"]]}]},
        },
    )
    j = job(jid)
    print(f"    job {jid} {j['state']}", flush=True)

    got = [p for p in call("/pool") if p["name"] == POOL]
    if not got:
        raise SystemExit(f"!! the job succeeded but {POOL!r} is not in /pool")
    p = got[0]
    ds = call(f"/pool/dataset/id/{POOL}")
    print(f"==> {p['name']}: {p['status']} healthy={p['healthy']} warning={p['warning']}", flush=True)
    print(f"    {p['size']} bytes, {p['free']} free, mounted at {ds['mountpoint']}", flush=True)
    if p["status"] != "ONLINE" or not p["healthy"]:
        raise SystemExit(f"!! pool {POOL!r} is {p['status']} (healthy={p['healthy']})")
    if ds["mountpoint"] != f"/mnt/{POOL}":
        raise SystemExit(f"!! {POOL!r} is mounted at {ds['mountpoint']}, not /mnt/{POOL}")
    return 0


sys.exit(main())
