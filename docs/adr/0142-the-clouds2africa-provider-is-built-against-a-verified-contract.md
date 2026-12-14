# ADR-0142: The Clouds2Africa provider is built against a verified contract, and until there is one it answers `PROVIDER_API_UNVERIFIED`

- **Status:** **Proposed** (2026-12-14) — nothing built, and **nothing can be built yet**: the
  contract is unverified, measured below, and the paths the crate needs are closed. The
  deliverable of this ADR is therefore the *questionnaire* of §«What to ask the operator»: the
  smallest set of answers that turns this from a guess into an implementable contract.
- **Date:** 2026-12-14
- **Deciders:** Walter Angolar (owner)
- **Number:** 0142, measured 2026-12-14 against `origin/main` (`f26d2aaf7`), `origin/develop`
  (`1fdf9d304`), every local branch and every worktree. 0140 is open on
  `origin/docs/adr-0140-camada-de-firewall` and 0141 is open as PR #1473. **Remeasure before
  opening the PR** — 0130 was taken twice this month in parallel branches.
- **Relates to:**
  - **ADR-0141 D7.** The catalogue of African clouds is advisory data and never a write target;
    an entry is not a contract, and `PROVIDER_API_UNVERIFIED` is the answer when the contract
    cannot be read. This ADR is what turns one catalogue entry into a provider, and
    it is a *separate* ADR because writing at one named destination is ordinary provider work
    that does not touch the ADR-0114 boundary; only the automatic choosing does.
    **ADR-0141's D1 was decided (a) on 2026-12-14 — that Kind decides and never creates — which
    leaves this ADR untouched and makes the division plainer than when it was written:** a
    ComputePlacement recommends a destination and evidences it, and a cloud is then reached the
    way Proxmox already is, by an ordinary `vm apply` the operator runs there. Nothing in this
    ADR is reached automatically by a placement decision.
  - **ADR-0054.** `providers.yaml` and the `ProviderEntry` enum this registers into.
  - **ADR-0008** (Proxmox) and **ADR-0009** (TrueNAS). The two precedents: a remote API, a
    credential the operator configured, an endpoint outside the manifest, registered from the
    bin because that is where the target is known.
  - **ADR-0050.** The capability matrix's states and what evidence a `supported` cell owes.
  - **ADR-0129.** Budgets and the FinOps regulator — where a cost limit already lives, so that
    this provider does not grow a second one.
  - `AGENTS.md` guardrail #1 (daemonless) and guardrail #2 (no tenant, no fleet).

## Context

The ask (2026-12-14): when Clouds2Africa wins the comparison and the project has enabled it for
the tenant, region and resource type, `apply` should create the resource through the operator's
native, validated API — one invocation, with the profile already configured.

Nothing in that is architecturally novel for this engine. What is missing is the contract.

### What was measured, 2026-12-14

| Checked | Result |
|---|---|
| `docscloud.angolacables.co.ao:443` | refuses the connection — `Failed to connect ... after 1745 ms`. Not a 404, not a login wall: no TCP service answered. |
| `clouds2africa.com` | **HTTP 200**, with a valid DigiCert/RapidSSL `*.clouds2africa.com` certificate — but the server does **not** send the intermediate, so the chain does not verify in a strict client. |
| the landing page's HTML | a client-rendered application. The served HTML carries the title `Clouds2Africa` and no body text; its only outbound links are a CDN, Google Fonts and its own bundles. Zero occurrences of `token`, `OpenStack`, `Keystone`, `SDK`, `Terraform`, `docs` or `developer`, and no link to any documentation. |

Two consequences, and the second is easy to miss:

1. **No public API contract is discoverable.** Not "undocumented" — unreadable from here.
2. **The TLS chain as served would itself block this provider.** A client that validates
   properly cannot complete the handshake against `clouds2africa.com` today. Whatever the API
   turns out to be, the operator has to serve a complete chain on the host that carries it, or
   name a different host that does. This is a question for the operator (B4), not something to
   work around with a relaxed client: a provider that disables verification to reach a cloud is
   worse than no provider.

### What a provider in this repository actually is, measured

Not a guess — the shape is read off the Proxmox one, which is the closest analogue (a remote
HTTP API that creates VMs):

| Piece | Where | What it is |
|---|---|---|
| The entry | `ProviderEntry::Proxmox` in `bins/delonix/src/cmd/providers_config.rs` | A variant of `providers.yaml`'s enum, with `deny_unknown_fields`. |
| Registration | `providers_config.rs:725` — `delonix_provider_proxmox::registration(target, opts)` | The bin reads the target and the credential and registers the backend. The crate never reads config. |
| The credential | `ProxmoxAuth`, `providers_config.rs:176` | **By reference only.** `secret_ref`, `token_secret_file`, `password_file` — and `token_secret`/`password` exist as fields *solely so an inline value is refused BY NAME* rather than as an unknown field, with `#[schemars(skip)]` keeping them out of the published schema. This is the pattern the ask's "never accept the value in flags or in the manifest" already has. |
| The capability declaration | `capability_report()`, `delonix-provider-proxmox/src/lib.rs:7795` | `ProviderReport::build(name, ProviderKind::Compute, configured, health, …)`, one arm per capability, each `Supported` carrying its evidence string (`live:…`, `test:…`). |
| The matrix | `docs/providers/capability-matrix.md` | **Generated** by `delonix provider matrix`; a test in `bins/delonix` fails when the file differs from the output. |

So the engine needs no new mechanism for this. `ProviderKind::Compute` already exists and needs
no new variant.

### What is closed

`.reversa/reversa-config.json` opens `bins/delonix/src/cmd/**` — which is where registration and
reporting live — but not the six paths a provider crate needs:

```
crates/providers/delonix-provider-clouds2africa/**
Cargo.toml
Cargo.lock
bins/delonix/Cargo.toml
docs/providers/capability-matrix.md
scripts/capability_baseline.json
```

The last one is a ratchet in **both** directions, currently `{"proved": 184, "applicable": 272}`:
a provider adds applicable cells, so the baseline moves in the same commit. Opening these is the
owner's act alone, and **there is no reason to open them before the contract is answered** — what
could be written without it is listed in D1 and needs none of them.

## Decision

### D1 — No capability is enabled without a verified contract

Until the operator's contract is documented and exercised, this provider ships as:

- the Rust interface and the `ProviderEntry` variant, with `deny_unknown_fields`;
- the profile and its credential-by-reference, with inline values refused by name;
- the write path **locked**, so no configuration can reach a create;
- tests against recorded/simulated responses, labelled as such;
- `PROVIDER_API_UNVERIFIED` from every operation, naming the documentation or access that is
  missing.

**A simulation is never presented as a working integration**, and an operator that was never
reached is never reported as if it had been. The version, source, date and evidence of every
operation are recorded here as they are answered.

### D2 — Capabilities are declared per operation, region, tenant and target

A capability reaches `Supported` only with evidence of the kind ADR-0050 requires — and for this
provider that evidence must be an integration test **in the authorized environment**, not a unit
test against a recorded body. Everything else is `Partial` with its written limit, or
`not-implemented`. A region the operator has not confirmed is not a region.

### D3 — The credential is by reference, and the inline forms are refused by name

Exactly the `ProxmoxAuth` pattern, for the same reason. No value in a flag, in the manifest or in
an environment variable the manifest names; `secretRef` into the engine's existing vault.
Missing credential → `CREDENTIALS_REQUIRED` *before* anything is attempted, no prompt in CI, and
hidden input only in an interactive configuration command. Invalid credential and insufficient
permission are distinguished, never merged into one message. Secrets are kept out of logs,
traces, errors, JSON, hashes and local state.

**No authentication method is assumed.** `apiToken` appears in the ask as an example; whether it
is the real mechanism is question B1. If the operator's documented flow already authorizes the
session, no extra token is requested, and no anonymous mode is ever invented.

### D4 — The write path is gated by the profile, and identity is checked before anything private

The profile carries `allowApply`, `allowedRegions` and `allowedKinds`, and a create is refused
unless all three admit it. Before any private read or any write, the effective identity and
scope are validated against the configured tenant; a divergence is `TENANT_MISMATCH` and stops
there. Cache, sessions and state are isolated per project, provider, tenant and region, and a
failure never falls back to a global account or to another profile.

### D5 — The portal is never automated

If the operator publishes no API for a given answer, the fallback is an **operator-supplied
inventory** with its date, validity and verifiable provenance (ADR-0141 D7) — never scraping a
portal, and never a logged-in browser session standing in for a contract.

### D6 — Creation spends money, so an unverifiable limit blocks it

A create is refused unless the project policy authorizes consumption and the configured limits
can be **verified**. A limit that cannot be checked is not a limit, and the refusal says which
one could not be checked. Budgets live where ADR-0129 already put them; this provider does not
grow a second cost model.

### D7 — Where it lives

`crates/providers/delonix-provider-clouds2africa`, registered from
`bins/delonix/src/cmd/providers_config.rs` and reported by `cmd/provider.rs`, exactly as Proxmox
is. The crate reads no configuration of its own.

## The profile

Illustrative, and every field below is a question in the next section rather than a claim:

```yaml
providers:
  - type: clouds2africa
    tenantRef: erp-ao
    endpointRef: c2a-official          # endpoint out of the manifest, from trusted config
    auth:
      secretRef: secret://erp-ao/c2a-credential
    allowedRegions: [<confirmed by the operator>]
    allowedKinds: [VirtualMachine]
    allowApply: false                  # default; opening it is a deliberate act
```

## What to ask the operator

The questions below are the deliverable. Each says **why** it is asked and **what it unblocks**,
so that an answer can be checked off rather than interpreted. A question whose answer is "there
is no such thing" is a *useful* answer and closes the item — what blocks is silence.

### A — Access and documentation

| # | Question | Unblocks |
|---|---|---|
| A1 | Is there API documentation, and at what URL? `docscloud.angolacables.co.ao` refuses TCP connections from outside — is it internal-only, retired, or moved? | Everything. |
| A2 | Is the documentation public, or released per tenant under agreement? If the latter, what is the process and who signs it? | Whether this ADR can cite a public source at all. |
| A3 | Does the API have a version, and is it versioned in the path, in a header, or not at all? What is the compatibility policy? | The `api_version` this provider pins to, and what a breaking change looks like. |
| A4 | Is there a sandbox or trial tenant for integration tests that create and destroy real resources, and at what cost? | D2 — a capability cannot reach `Supported` without it. |

### B — Transport and authentication

| # | Question | Unblocks |
|---|---|---|
| B1 | What is the authentication mechanism? API token, OAuth2 client credentials, signed request, mTLS, something else? **Do not answer "like OpenStack" — we need the actual contract.** | D3 and the whole client. |
| B2 | How is a credential issued, where does it appear, what is its lifetime, and how is it rotated or revoked? Is there a non-interactive flow for CI? | D3, and whether a create can run unattended. |
| B3 | What exactly is sent: which header, which scheme, which parameter name? Is the credential ever expected in a query string? | The client, and the redaction rules. |
| B4 | **`clouds2africa.com` serves a valid certificate without its intermediate, so a strict client cannot verify the chain.** Which host carries the API, and will it serve a complete chain? Is there a private CA we must trust, and where is its root published? | Whether a correctly-validating client can connect at all. This one blocks everything else. |
| B5 | What is the base URL per region — one global endpoint with a region parameter, or one endpoint per region? | Request routing and `allowedRegions`. |

### C — Identity, tenant and scope

| # | Question | Unblocks |
|---|---|---|
| C1 | How does a client read back **the identity and scope its own credential actually has** — account, tenant/project, roles, permitted regions? | D4's `TENANT_MISMATCH` check, which must happen before any private read. |
| C2 | Can one credential span several tenants or projects? If so, how is the acting tenant selected per request? | Whether a request can act on the wrong tenant by omission. |
| C3 | What are the stable identifiers for an account, a tenant and a region, and are they guaranteed not to be reused after deletion? | Idempotency and the stable tie-break of ADR-0141. |

### D — Regions and physical location

| # | Question | Unblocks |
|---|---|---|
| D1 | What regions exist, what are their API identifiers, and **in which country and city does each one physically sit**? | ADR-0141's residency rules, which are about physical location and not about the operator's nationality. |
| D2 | Is there an endpoint that lists regions, or is the list static and published? | Whether the catalogue can be refreshed or must be shipped. |
| D3 | For each region: is it operated by Angola Cables directly, or resold/hosted by a partner? In whose datacentre? | ADR-0141 D7's distinction between a local operator and a multinational with a region in Africa — stated, not inferred. |
| D4 | Are there data-residency guarantees or restrictions we must honour or surface — including for replicas and backups? | The residency intersection, which applies to copies too. |

### E — Catalogue

| # | Question | Unblocks |
|---|---|---|
| E1 | How is the catalogue of instance types/flavours listed? What does an entry carry — vCPU, RAM, disk, architecture, network? | Translating a `kind: VirtualMachine` into the tenant's identifiers. |
| E2 | How are images listed, and can a tenant upload one? What architectures are offered? | Whether the VM target can be satisfied at all. |
| E3 | Is the catalogue per region, and can an entry exist in the catalogue but be unavailable in a given region? | The ADR-0141 distinction between a listed type and proved stock. |
| E4 | Are prices exposed by API, with unit and currency? | The price column, which ADR-0141 prints only when known. |

### F — Quota versus capacity *(the one that decides the whole design)*

| # | Question | Unblocks |
|---|---|---|
| F1 | Is there an endpoint for **the account's quota** — the ceiling it is allowed to consume? | Half the answer. |
| F2 | Is there an endpoint for **actual regional capacity or stock** — whether the resource can be created *right now*? These are different questions and the engine must not confuse them. | The other half. **ADR-0141 D7 treats quota alone as "capacity unconfirmed" and keeps it out of verified recommendations**, so a "no" here is decisive, not fatal. |
| F3 | If there is no capacity API: does the operator publish, or will it supply, a dated inventory with a validity period and verifiable provenance? In what format, and how often? | D5's fallback — the only honest substitute. |
| F4 | How does a create fail when the region is out of stock, and is that failure distinguishable from a quota refusal and from a transient error? | Whether a refusal can be reported honestly instead of retried blindly. |

### G — Creating a virtual machine

| # | Question | Unblocks |
|---|---|---|
| G1 | What is the create call, and what is the **minimum** body? Which fields are mandatory? | The create path. |
| G2 | How are network, private network, public address and security rules expressed at creation? | Translating the manifest. |
| G3 | How is an SSH key or cloud-init user-data supplied? | A VM that is reachable after boot. |
| G4 | What does the response carry — a resource ID, an operation ID, or both? | G/H, and the recovery protocol. |
| G5 | Which dependent resources does a create implicitly bring into being (volume, address, network interface), and are they destroyed with it or left behind? | Reporting partial resources and preserving volumes with data. |

### H — Asynchronous operations and idempotency

| # | Question | Unblocks |
|---|---|---|
| H1 | Is creation synchronous or asynchronous? If asynchronous, how is an operation polled, and what are its terminal states? | Distinguishing accepted, in-progress, Ready, Failed. |
| H2 | **Is there native idempotency** — an idempotency key, a client token, a request ID the API honours on replay? What are its semantics and its retention window? | The whole of ADR-0141's recovery protocol. Without it we must reconcile by listing and matching, which is weaker and must be stated as such. |
| H3 | After an ambiguous answer (timeout, 5xx, dropped connection), **how does a client determine whether the resource was created**, without risking a second one? | The `UNKNOWN` state, and the promise never to create twice. |
| H4 | What are the rate limits, and what does the API return when they are hit — status, headers, retry guidance? | Backoff that does not read as a failure. |

### I — Reading back and deleting

| # | Question | Unblocks |
|---|---|---|
| I1 | How is a resource fetched by its identifier, and what does it report about state and readiness? | Confirming the create by remote read. |
| I2 | How are a tenant's resources listed, filtered by region and by tag/label? | Reconciliation after an ambiguous answer. |
| I3 | Can we set a tag or label at creation, so that a resource this engine created is recognisable as ours? | Ownership marking, and reconciliation without guessing. |
| I4 | How is a resource deleted, is deletion asynchronous, and does it take its dependents with it? | Cleaning up test resources, which ADR-0141's acceptance requires us to document. |

### J — Errors

| # | Question | Unblocks |
|---|---|---|
| J1 | What is the error format, and is there a stable machine-readable error code — as opposed to a human message that can be reworded? | Refusals that name a cause instead of echoing a string. |
| J2 | How are these distinguished: invalid credential, insufficient permission, wrong tenant, quota exceeded, out of stock, invalid argument, transient failure? | D3's and F4's distinctions, which are the difference between a useful refusal and a retry loop. |

### K — Managed PostgreSQL

| # | Question | Unblocks |
|---|---|---|
| K1 | Is there a managed database service, and specifically PostgreSQL? Which versions? | Whether the `Database` target of ADR-0141 has a `managed` path here at all. |
| K2 | If yes: is it driven by API, with creation, sizing, storage, private network, TLS, backups and high availability as **API-expressed** properties? | ADR-0141's rule that an offer which cannot evidence a demanded guarantee is excluded, not discounted. |
| K3 | How are credentials delivered, and how is the connection endpoint published? | Returning a connection reference without printing secrets. |
| K4 | What exactly does "high availability" mean in the offer — synchronous replicas, failover target, across which failure domains? | A VM on its own never satisfies HA; the claim must be checkable. |
| K5 | If there is no managed PostgreSQL: is that a "not yet" or a "never"? | **ADR-0141's rule stands either way: no VM is ever created as a substitute for a managed database.** |

### L — Commercial and operational

| # | Question | Unblocks |
|---|---|---|
| L1 | Who is the technical contact for API questions, and is there a status page or a change/deprecation notice channel? | Operating this once it exists. |
| L2 | Is there a written limit on automated creation we should honour — per minute, per day, per tenant? | D6's limits, which must be verifiable to be enforceable. |
| L3 | Is API access included in an ordinary account, or does it require a specific plan or agreement? | Whether any of this is reachable at all for this tenant. |

## What this does not do

- **It does not choose.** Choosing a destination automatically is ADR-0141's D1 and ADR-0114's
  boundary. This ADR is about writing at one destination that something else named.
- **It does not create clusters, subscriptions, reservations or anything outside the request.**
- **It does not automate the portal**, under any circumstances (D5).
- **It does not assume OpenStack**, or Bearer, or a header name, or that an API token exists.
  Every one of those is a question above, and answering them by inspection of a login page is
  exactly the mistake this ADR exists to prevent.
- **It does not relax TLS verification** to reach an endpoint whose chain is incomplete (B4).

## Phases, each with its gate

| Phase | What lands | Gate |
|---|---|---|
| **F0** | This ADR and the questionnaire sent. | The README row and `adr_status_gate.py` agree; no code. |
| **F1** | The answers recorded in this ADR — version, source, date and evidence per operation — and the owner opening the six paths. | Every question above is answered or explicitly closed as "no such thing". **F2 does not start on a partial contract**, because a client written against a guessed field is worse than none. |
| **F2** | The crate, the `ProviderEntry`, the profile, the credential by reference, the capability report with every cell honest, and the write path locked. | `provider ls` shows the provider as configured and unverified; every operation returns `PROVIDER_API_UNVERIFIED`; the matrix and `capability_baseline.json` are re-derived in the same commit. |
| **F3** | The read path: identity and scope, regions, catalogue, quota, and capacity if F answered yes. | Against the real API in the authorized environment. A quota-only answer surfaces as "capacity unconfirmed", never as proved stock. |
| **F4** | The write path for `VirtualMachine`, behind `allowApply`, with idempotency, async polling, read-back confirmation and the recovery protocol. | A concurrent double apply, a restart and a timeout after acceptance each leave one logical instance or `UNKNOWN` — never two. Test resources are cleaned up and the final inventory is shown. |
| **F5** | Managed PostgreSQL, **only if K answered yes**. | No VM is ever created as a substitute. |

## The acceptance criterion

With a configured profile and `allowApply: true`, a single create reaches one logical instance in
the authorized region, confirmed by reading it back by the provider's own identifier, repeated
without producing a second, and measured for latency afterwards — and every capability this
provider declares `supported` names the integration test that proved it. Until the questionnaire
is answered, the criterion is simply that **every operation refuses with
`PROVIDER_API_UNVERIFIED` and names what is missing**, and that nothing in the tree claims
otherwise.
