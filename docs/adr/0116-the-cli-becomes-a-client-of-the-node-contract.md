# ADR-0116: `delonix node-api` — the CLI becomes a client of the contract the engine already serves, so a fleet can be read without `ssh`

- **Status:** **Accepted** (2026-12-16, by the owner) — **implemented** by PR #1187
  (`bins/delonix/src/cmd/node_api.rs`, four read leaves, 1950 tests green) since 2026-12-05, so
  this Accept was a decision and not a build. Reads only in this pass; mutations are
  deliberately out of scope (D4). §6 records the architecture exception the implementation
  needed, and the guard that keeps it narrow.
- **Date:** 2026-12-05
- **Deciders:** Walter Angolar (owner)
- **Relates to:** ADR-0096 (A1 — the contract over TCP + mTLS: this is the client that transport
  was built for). ADR-0097 (A2 — the enrollment that issues the client certificate this command
  presents; today nothing in this repository presents it). ADR-0098 (A3 — authorization by
  certificate identity and audit: unchanged, and this client is subject to it like any other).
  ADR-0107 (the contract's stability promise a client pins to). ADR-0108 (client-certificate
  renewal). ADR-0010 (**Rejected** — the *management* API stays local; this does not reopen it,
  see D5). ADR-0114 D2 (which authorizes this as additive under either boundary). ADR-0115 (the
  topology keys this client is the first thing able to read across a fleet).
- **Supersedes nothing.**

## Context

Phase A made the node contract remotely consumable: a TCP transport with mutual TLS (A1), an
enrolled short-lived identity with a CRL (A2), authorization by the caller's certificate identity
with an audit record per call (A3), readable convergence (A4), an event stream (A5) and a placement
surface (A6).

**Nothing in this repository is a client of it.** Measured on `develop` @`a5122d2c`: a search across
`bins/` and `crates/` for a generated client (`NodeServiceClient`, a `tonic` channel aimed at
another host, an HTTP client aimed at `/v1`) finds only proto citations inside doc comments —
`bins/delonix/src/cmd/provider.rs:16` ("the JSON of `ls` mirrors `ProviderInfo` in
`proto/delonix/node/v1/common.proto`") and `crates/contexts/delonix-compute/src/app/ports.rs:221`.
The binary serves the contract (`delonix serve node-api`) and consumes nothing.

Two consequences, both live today:

1. **`node-ca` + `node-enroll` issue client certificates that no client in the tree uses.** The
   whole A2 flow — a one-time token traded for a CSR-signed short certificate, with a CRL to take
   it away — exists to authenticate a caller that this repository does not contain. The only way
   to exercise it is a third-party client or `curl`.
2. **"A delonix cluster" cannot be read.** The only delonix↔delonix links that exist are `ssh`
   (`cluster apply` shells out to the system `ssh`/`scp` with remote `sudo -n`) and the WireGuard
   dataplane. To ask ten nodes what region, capacity and cordon state they are in, an operator
   runs ten `ssh` invocations against ten local CLIs — which is precisely the path ADR-0010
   endorsed for Terraform and Ansible, and precisely what A1–A6 made unnecessary.

The gap is not a missing feature; it is a missing direction. The client is the inverse of what is
already built, and it needs no new transport, no new identity, no new authorization and no new
daemon — the CLI is ephemeral, so the client is ephemeral.

## Decision

### 1. `delonix node-api` — a read client of `delonix.node.v1`, addressed explicitly

```
delonix node-api info     --server <host:port> [-o json]
delonix node-api health   --server <host:port>
delonix node-api capacity --server <host:port> [-o json]
delonix node-api providers --server <host:port> [-o json]
```

- **The spelling is `node-api`, not `node`.** `delonix node` is already taken: it is a hidden
  Docker/Podman compatibility stub that answers "feature not run by this daemonless engine"
  (`bins/delonix/src/main.rs:845-850`). `node-api` joins the family that already exists at top
  level — `node-ca`, `node-enroll` (`:748-762`) — and matches `serve node-api`, which is what it
  talks to. The declarative `kind: Node` keeps going through `stack apply`, where
  `k::NODE => super::node::apply(docs)` dispatches it (`bins/delonix/src/cmd/stack.rs:3003`);
  nothing about that moves.
- **`--server` is required, never discovered.** There is no fleet registry (ADR-0114 §2) and this
  ADR does not create one. The address is an argument, like the `SshTarget` of `cluster apply` and
  like a provider's `base_url`.
- **One verb per RPC that already exists, and nothing else.** `GetNodeInfo`, `GetHealth`,
  `GetCapacity`, `ListProviders`. No verb invents a server-side capability.

### 2. The identity is the one A2 already issues

`--client-cert` / `--client-key` (the pair `node-enroll` writes) and `--ca` (the node CA cert the
member pins). The same material, the same files, no new format and no new store.

- `GetHealth` on a server whose certificate does not chain to `--ca` **fails**, loudly, with the
  handshake's reason. A client that falls back to no verification is a client that teaches people
  to run without it.
- There is no token path. A token authenticates *enrollment* (ADR-0097), not a call; a caller that
  has not enrolled has nothing to present and should enroll.

### 3. gRPC, and the REST encoding is not a second client

The contract is served as both (ADR-0042). This client speaks **gRPC only**: it is the surface
`buf breaking` guards and the one the stability tiers of ADR-0107 are written against. The REST
encoding exists for callers that are not this binary — `curl`, a browser at `/docs`, a consumer in
another language. Two clients in one command would mean two code paths refusing differently.

### 4. Reads only, in this pass

`SetNodeLabels`, `SetNodeTaints`, `SetSchedulability`, `ApplyStack` and every `*Operation` stay out,
and the reason is not caution for its own sake:

- A remote mutation needs an answer to "what does this command do when the operation is accepted
  but not yet converged" — which is the `Operation` ledger, `WatchOperation`, and a `--wait` story
  with its own failure modes. That is a second ADR's worth of decisions, not a flag.
- A remote write also needs the `Idempotency-Key`/`request_id` and `If-Match`/`etag` rules of
  ADR-0042 D2 threaded through a CLI's retry behaviour, and ADR-0106's plan binding if it ever
  touches a stack.
- A read client is immediately useful on its own: it is what makes a fleet *legible*, which is the
  thing an operator needs before they trust a write.

So the refusal is explicit: a mutating verb is not quietly absent, it is refused by name with the
sentence that says a remote mutation is not built and the local CLI (or `ssh`) is the path today.

### 5. This does not reopen ADR-0010

ADR-0010 rejected making **`delonix-mgmt`** — the local management API over a unix socket, with
`SO_PEERCRED` as its only identity — remote. That API is frozen (ADR-0041) and is untouched here.
The contract this client speaks is `delonix.node.v1`, which ADR-0096 *already* made remote, with
the identity, authorization and audit that ADR-0010 listed as the five things a remote decision
would have to settle. All five were settled by A1–A3. This ADR adds a caller, not a surface.

### 6. The CLI links the interface crate, under a declared exception with a guard

The generated stubs live in `delonix-node-api`, the crate that *serves* the contract — that
crate's `Cargo.toml` says why, and the reason it gives is "a crate of generated code with one
consumer is the dead scaffolding ADR-0040 P1 refuses". This ADR gives it a second consumer, so
that reason weakens; but a `delonix-node-proto` crate is not the answer either, because
`arch_fitness.py` puts `tonic` in `HEAVY` and forbids a FOUNDATION or CONTEXT crate from naming
it, and calling generated wire types an *adapter* or an *assembly* to get around that would be
mislabelling a crate to pass a gate.

So the CLI depends on `delonix-node-api`, and `arch_fitness.py`'s one-interface-per-binary rule
(ADR-0040 D2.4) fires, because `delonix-bin` already composes `delonix-mgmt`. The decision:

- **It is a declared exception, labelled P5**, not a widened rule. The LAYERS table already records
  that `delonix-node-api` **replaces** `delonix-mgmt` in P5; when it does, the bin is back to one
  interface. What exists today is the overlap, not a second role.
- **Measured, not assumed.** The edge adds **4 crates** to the bin's dependency graph (457 → 461):
  `delonix-node-api`, `pbjson`, `pbjson-types`, `base64`. `tonic`, `hyper` and `axum` were already
  reachable from the CLI. The weight the rule guards against is nearly absent *here*; the role
  confusion it guards against is the real cost.
- **The real cost is guarded, not argued away.** Nothing in a dependency graph distinguishes
  "names the generated messages" from "composes the server": they are the same edge. So the
  distinction is enforced in source instead — `cli_names_only_the_contract` fails if any file in
  `bins/delonix` names a `delonix_node_api::` path outside `proto::v1`. Today that is three paths,
  all under `proto::v1`. The exception therefore cannot grow into the thing D2.4 forbids without a
  gate naming the file and line.

## Consequences

- **A2 stops being unexercised.** The enrollment flow gains its first in-tree client, so a broken
  CA, an expired certificate or a CRL that does not take effect becomes a thing the repository's
  own tests can catch.
- **A fleet becomes readable with the engine's own binary**, which is the precondition for the
  registry of ADR-0114 R2 — and, with ADR-0115, the first way to ask ten nodes their region and get
  ten answers in one spelling.
- **One more client of the stability promise.** ADR-0107's tiers now bind something inside the
  repository, so a breaking change to a served RPC breaks a build here first.
- **No new dependency, no new process.** `tonic`, `tokio` and `tokio-rustls` are already in this
  binary's tree (`bins/delonix/Cargo.toml:63-80` records that they arrived transitively via
  `delonix-cri`/`tonic` and the ingress proxy's TLS). The generated client comes from the proto
  already compiled for the server.
- **A new surface to keep stable.** `docs/cli-stability.md` has to say what this group promises;
  the honest answer on arrival is "not stable yet", like `serve api` before it.
- **An operator can now point the CLI at a host they do not control.** The client verifies the
  server against `--ca` and that is the whole of its trust decision. Nothing here authenticates
  *which* node answered beyond that chain, which is the server's identity problem (ADR-0102,
  SPIFFE) and not this client's.

## Open questions

1. **Does `-o json` of a remote read match the local `-o json` byte for byte?** It should, since
   `provider ls` already mirrors `ProviderInfo`, but it is not proven and a consumer will assume it.
2. **Where does the client material live by default?** `node-enroll` writes where it is told; a
   default path under the state root would save a flag and create a lookup rule. Not decided.
3. **Does a `--server` list (fan-out over several nodes) belong here or in the control plane?**
   One address keeps this a client; a list makes it an inventory tool, which is ADR-0114 R2's job.
