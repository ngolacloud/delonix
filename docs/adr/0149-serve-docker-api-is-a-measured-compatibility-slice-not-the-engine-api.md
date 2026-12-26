# ADR-0149: `serve docker-api` is a measured compatibility slice, not the engine's API — and its coverage is a published three-state contract

- **Status:** **Proposed** (2026-12-26) — a retroactive record. The layer is **built and measured**:
  `bins/delonix/src/cmd/dockerapi.rs` (4,354 lines) and `bins/delonix/src/cmd/dockerio.rs`
  (919 lines), reported as the `delonix-docker-api` component (5,300 lines) in
  `reports/architecture.md`. It was written across many pull requests with no ADR; this one writes
  the decisions down after the fact, for the owner to accept. Nothing here asks to change code.
- **Date:** 2026-12-26 (the decisions it records were taken incrementally from 2026-08)
- **Deciders:** Walter Angolar (owner)
- **Relates to:** ADR-0042 (the engine's **own** `v1` API — the node contract served as gRPC+REST;
  this is a *different* surface and must not be confused with it), ADR-0080 (`oci-runtime` CLI —
  another external-contract surface this engine exposes), ADR-0003 (the `SO_PEERCRED` capability
  boundary at the control socket, whose posture this reuses), ADR-0027 (`pidfd` to kill the children
  of `exec`/`attach` — the stdio half in `dockerio`), and the two hardening pull requests #1678
  (foreground `docker run`, `attach`, terminal size) and #1679 (fd hygiene: `O_CLOEXEC` pty, session
  release, honest `attach` status under descriptor pressure). Guard-rails of `delonix-adr` it leans
  on: #1 (daemonless) and #6 (no silent failure).

## Context

`delonix serve docker-api` publishes a slice of the Docker Engine API on a Unix socket, so that
`docker version`/`ps`/`images`/`info`/`run`, `kind create cluster`, a `compose` create→start→rm
sequence and Testcontainers can be pointed at this engine with `DOCKER_HOST=unix://<path>` and work
without a Docker daemon. It is a top-level serve surface alongside `cri` and `api` (see
`bins/delonix/src/cmd/serve.rs`), not a crate or a context of its own and not a daemon: it is a
translation layer in the binary that rides the existing serve infrastructure.

Three forces shaped it, and none was written down:

1. **The Docker Engine API has hundreds of routes, and real tooling touches a handful.** Serving
   "the API" is neither finishable nor honest. The question is *which* routes, decided by *what*.
2. **A compatibility layer that lies is worse than one that is absent.** A route that silently does
   the wrong thing — a created container quietly ignoring the network the client asked for, a
   missing route answered with a client-side parse error — costs the operator more than a clear
   refusal. This is guard-rail #6 (no silent failure) applied to a wire protocol.
3. **The engine already has its own API (ADR-0042) and its own CLI.** This slice must not reopen
   either, must not become a second engine API, and must not drag in a daemon or a new privilege
   boundary (guard-rail #1).

## Decision

**D1. It is a *measured* compatibility slice, scoped by observed usage — not the Docker Engine
API.** The routes served are the routes the tools this engine targets were *seen* using, each with
its source named: `kind` (52 wrapped `docker` invocations during a real `kind create cluster`,
transcribed in `AGENTS.md`), `compose` (the create→start→inspect→stop→rm sequence), and
`testcontainers` (testcontainers-python 4.8.2 / docker-py 7.2.0 through a logging proxy, in
`docs/paridade-docker-podman.md`). The behaviour is verified against a **real** `docker` CLI
(27.3.1, later 29.8.1) on the wire, not only against the published spec — including the version
handshake (`HEAD /_ping` first, then the API version negotiated from *this* server's `Api-Version`
header, then `/v<version>/...`; `/_ping` stays unversioned).

**D2. Coverage is a published, enforced, three-state contract — never two states.** The code carries
three lists, and the gate checks them against the router:
- `API_MATRIX` — **served**, one line per route with what it does and its caveats.
- `API_UNIMPLEMENTED` — **refused with a reason**, each saying why and which native `delonix` verb
  covers it instead. "Not in the list" and "will never be in the list" are different answers.
- `API_UPSTREAM_USED` — the routes real tooling actually calls, each with where it was **observed**.
  This third list exists because two states cannot distinguish "not implemented" from "nobody ever
  considered it", and that difference decides whether a reader waits or goes elsewhere.
A route the matrix does not serve returns **404 with a clear message**, not a confusing client-side
parse error.

**D3. Docker's network model is not translated, and that is stated, not silent.** A created
container always gets delonix's own default (`--net host`) regardless of the request's
`HostConfig.NetworkMode`/`NetworkingConfig`. The bridge/user-defined-network model is out of scope;
`docker compose up`, which needs those routes, is therefore not served (measured with compose
5.8.1). The limitation is documented on the route and in the matrix — the operator is told, not
surprised.

**D4. The socket posture is `delonix-mgmt`'s, not Docker's.** `0600` + `SO_PEERCRED`, own-uid only
(ADR-0003's boundary). A real `docker.sock` is usually group-readable (the `docker` group);
same-uid-only is the safer default and is consistent with every other control socket in this
codebase. An operator who wants group access does the `chmod`/`chgrp` themselves, deliberately. This
introduces no new privilege boundary, so no GO/NO-GO spike was owed.

**D5. The live stdio of `docker run`/`attach`/`exec -it` is a separate concern (`dockerio`).** The
hijack (HTTP 101), the pty lifecycle and the per-connection sessions live in `bins/delonix/src/cmd/
dockerio.rs`, kept apart from the request routing in `dockerapi.rs`. Its security surface — file
descriptors crossing between concurrent containers, sessions outliving a removed container, honest
status when the host is out of descriptors — is governed by #1679 and by ADR-0027 (`pidfd`), not by
this ADR's routing decisions.

**D6. Scope boundary — where this slice ends.** `/events`, `/build`, `/networks*`, `/volumes*` are
**not** reimplemented on the Docker surface; each is delegated to its native `delonix` verb
(`system events`, `build`, `network`, `volume`) and listed in `API_UNIMPLEMENTED` with that
pointer. This slice stays a thin translation of the container/image lifecycle real tools exercise;
it does not grow toward API parity for its own sake, and anything beyond the observed set waits for
a tool that is seen needing it.

## Consequences

- **Honest by construction.** The three-list gate means the published matrix cannot drift from the
  router, and a reader always gets one of three true answers (served / refused-with-reason /
  missing) instead of a guess. This is the ADR-0007 "the table is the test" discipline applied to a
  wire protocol.
- **Bounded.** Scoping by observed usage keeps the surface finite and the claims measurable; it also
  means a new tool may need a route that is not yet served, which is a known and cheap outcome (add
  the row once it is observed), not a silent failure.
- **Two engine-facing contracts, deliberately distinct.** ADR-0042 is the engine's own `v1` API;
  this is a foreign-protocol compatibility shim. Keeping them separate (different socket, different
  code, different version story) is the decision, not an accident — collapsing them would make the
  Docker surface a second source of truth for the engine's own model.
- **Cost.** It is ~5,300 lines in the binary that track an external protocol the engine does not
  own, so an upstream change can require a matching change here. The three-list gate localizes that
  cost: the matrix says exactly what is promised, and nothing more is.

## What is built (measured)

- Served routes include `/_ping`, `/version`, `/info`, `/containers/json`, `/images/json`, the full
  `docker run` container lifecycle (`create`/`start`/`stop`/`kill`/`wait`/`restart`/`rename`/
  `DELETE`/`inspect`), `attach`/`resize`, `exec` (`create`/`start`/`resize`/`inspect`), streamed
  `images/create` (the pull), multiplexed `logs`, `images/{name}/json` and a one-shot `stats`.
- `POST /images/create` was verified end to end against docker 29.8.1 (`docker pull alpine:3.20` and
  `nginx:alpine`, 8 layers, through this socket), and `logs`/`exec`/`stats` against
  testcontainers-python on 2026-10-12.
- The hardening behind D5 is proven in #1679: the pty is `O_CLOEXEC` from birth (no descriptor
  leaks between concurrent containers), a removed container's session is released, and `attach`
  under descriptor exhaustion answers 503 with the accept loop surviving, rather than a misleading
  404.

## What this ADR does not decide

It does not reopen ADR-0042 (the engine's own API stays the one source of truth for the engine's
model), it does not make the Docker surface remote (ADR-0010 stays rejected — this is a local
socket), and it does not promise `compose` network parity. A future decision to translate Docker's
network model, or to serve `/build`/`/events` on this surface, would be its own ADR.
