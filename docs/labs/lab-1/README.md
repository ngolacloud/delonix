# Lab 1 — First service, in 60 seconds

> **Identifier:** `lab-1` · **Level:** beginner · **Journey:** first contact

## Concrete objective

Run a real web service with Delonix and rigorously observe the
`run → ps → observe → logs → exec → rm` cycle — and what "daemonless" means in this
engine (there is no central daemon; there are lightweight per-resource holders).

## Prerequisite knowledge

Linux terminal and a notion of TCP ports. No prior container knowledge is assumed.

## Tested version and environment

`delonix 0.2.1` built from `develop` at `1bc8da9d` plus this documentation change (help text only), Zorin OS 18.1, kernel 7.0, cgroup v2 with `cpu memory pids` delegated to `user@.service`, rootless, in an isolated state root (`DELONIX_ROOT` and `DELONIX_NET_RUNTIME_DIR`), on a host under load (load average between 20 and 35, from other builds). Validated on **2026-12-03**: the full cycle `prepare → run → verify → cleanup` passed (`EXIT=0`), with nothing left behind.

## Minimum resources

~150 MiB of disk for the `nginx:alpine` image; network for the first `pull`.

## Required privileges and access

No `sudo`. Runs as your user (rootless). Needs a free
local TCP port (the harness picks the first one starting from 18080).

## Estimated duration

~2 minutes (dominated by the image's first `pull`).

## Preparation files

No external files. The harness lives in this folder:

| File | Phase |
|---|---|
| `prepare.sh` | ensures prerequisites and the local image |
| `run.sh`     | runs the journey |
| `verify.sh`  | functional-outcome assertions |
| `cleanup.sh` | removes only what the lab created |
| `lab.sh`     | orchestrator `prepare → run → verify → cleanup` |

## How to run

```bash
# with delonix on the PATH (normal install):
bash docs/labs/lab-1/lab.sh

# pointing at a specific binary (e.g. a local build):
DELONIX=/path/to/delonix bash docs/labs/lab-1/lab.sh

# leave the service up to explore (no cleanup):
bash docs/labs/lab-1/lab.sh --no-clean
```

## Steps (what `run.sh` does) and why

1. `container run -d --name web -p <port>:80 nginx:alpine` — background
   service, port published on the host.
2. `container ps` — `STATUS` confirms it is `Up`.
3. Lists the one resident process this container has: its own **supervisor** (the
   `container run` that `-d` left behind, the role `conmon` plays for Podman). Its
   PPID is your `systemd --user`, not a system daemon. User networks
   (`--net <network>`) add a network holder (`netns pin`/`netns control`); the
   default `--net private` needs none.
4. Waits until the service answers HTTP 200 (on a busy host nginx can take a moment
   after `run -d` returns), then `curl localhost:<port>`.
5. `container exec web …` — goes inside the container.
6. `container logs web` — reads what nginx wrote.

## Checkpoints / success assertions (what `verify.sh` requires)

- **A** — the container is `Up` (read from `container ps -o json`).
- **B** — `GET localhost:<port>` returns **HTTP 200** (functional outcome, with
  retry up to 20 s; not an isolated exit code).
- **C** — the nginx logs are not empty.
- **D** — **this** container has its own supervisor (a `delonix` process whose
  arguments name it), and its parent is your user's init, not `dockerd`,
  `containerd`, `podman` or `conmon`. Only this container's process counts:
  other `delonix` processes on the host prove nothing about this lab.

## Cleanup

`cleanup.sh` removes the `lab1-web` container and the lab's state. It does **not** remove the
`nginx:alpine` image (other labs reuse it).

## Lesson learned

A service runs and responds with no central daemon at all; the engine keeps it alive
through a minimal per-resource holder, which disappears with `rm`.

## Next lab

**Lab 2 — Resource limits that actually stick** (rootless cgroups).
