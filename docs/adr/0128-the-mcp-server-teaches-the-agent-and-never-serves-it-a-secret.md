# ADR-0128: The MCP server teaches the agent, and never serves it a secret

- **Status:** **Accepted 2026-12-13** (by the owner) — **all six decisions built**: D1/D2/D6 in `src/redact.rs` with the boundary in `list_kind`/`get_kind` and `redaction_covers_every_record_bearing_tool`; D4 in `src/scrub.rs` and `log_envelope`; D5 in `INSTRUCTIONS`, the fifteen tool descriptions, three MCP prompts and `every_tool_description_names_its_risk_its_cost_and_a_limit` + `the_instructions_state_every_published_rule`. D3 is a decision NOT to build. Measured live against this host's own records and against the running stdio server
- **Date:** 2026-12-13
- **Deciders:** Walter (owner)
- **Related:** ADR-0025 (`delonix-mcp` is a local, tenancy-free AI control surface),
  ADR-0003 (tenancy-free capability model — the "lower-trust local socket consumer"),
  `crates/interfaces/delonix-mcp/src/{lib.rs,risk.rs,audit.rs}`,
  `crates/contexts/delonix-compute/src/app/record.rs` (the `Container` record).

## Context

ADR-0025 built the walking skeleton: typed tool *inputs*, a per-tool risk table, `confirm: true`
above `SafeWrite`, and an append-only audit log that hashes the arguments so "a secret
accidentally passed as a tool argument cannot leak into the audit trail" (`audit::hash_args`).

The inputs were hardened. **The outputs were not.** Two gaps, both measured on this host on
2026-12-13:

### Gap 1 — `resource.get` serves the whole record, cleartext `env` included

`get_kind` does `serde_json::to_value(container)` with no filtering
(`crates/interfaces/delonix-mcp/src/lib.rs`, `ResourceKind::Container` arm), and `Container.env`
is a `Vec<String>` of `KEY=value` — "image `ENV` + `-e`/stack `env`" (`record.rs`). So
`resource.get`, `resource.list`, `resource.describe` and the `delonix://resources/container`
resource all hand the model every environment variable of every container on the node.

Measured, on this machine's own state root (`~/.local/share/delonix/containers/*.json`), 6
container records, env-var counts 2–29, and one record — `django-app-rabbitmq` — carries these
keys **with values**:

```
POSTGRES_PASSWORD, RABBITMQ_DEFAULT_PASS, SONAR_JDBC_PASSWORD,
WEBHOOK_INBOUND_SECRET, WEBHOOK_TARGET_SECRET
```

The record does exactly what the engine promises it does. The defect is not the record — it is
that the *lowest-trust consumer in the repo* reads it unfiltered. The engine was careful here
and the care is visible: `Container.secrets` stores "the NAMES […] (not the values)" and
`secret_files: true` keeps values "only in RAM (in-ns tmpfs) — never in `environ`/`inspect`".
ADR-0025 extended that care to tool arguments. It never reached tool *results*.

**And the record keeps a second copy.** Measured on the same six records: two of them carry a
`delonix.io/created-spec` annotation holding a serialized spec with its own `env` inside (251 and
46 bytes) — a JSON document inside a string inside the record. A redactor that reached for
`Container.env` by name would have left that copy in place and reported success, which is why D1's
walk is structural and recurses into annotation strings that parse as JSON.

This matters more for an MCP server than for `delonix container inspect`, and the asymmetry is
the whole point of the ADR: the operator running `inspect` already knows the password — it is
theirs. The model does not, it did not need it to answer the question it was asked, and whatever
it reads leaves the host in the next request to the model provider and lands in a transcript
nobody on this node controls. ADR-0025 already named this consumer "an LLM, which must not be
trusted with the same blast radius as the operator invoking `delonix` directly". Serving it the
cleartext is that blast radius, by a different door.

### Gap 2 — the server states its rules in one paragraph and hopes

`get_info().with_instructions(…)` is five sentences; each tool description is one line
(`"Container logs (wraps delonix container logs)."`). Nothing tells the agent which tool is cheap
and which walks the disk, that `logs.query` returns attacker-controlled text, what a
`POLICY_DENIED` means it should do next, or that a `task_id` is not a result. The code *does*
know all of this — `TOOL_RISK` has the risk, `workload_usage`'s doc explains the cost,
`logs_query`'s own comment says the name "comes from the model, which may have read
attacker-controlled text (a container's own logs)". None of it reaches the agent, and nothing
fails when the instructions drift away from the table they describe.

## Decision

### D1 — One redaction boundary, enforced by a parity test

Every tool result leaves through one `redact` module in `delonix-mcp`. Not per-tool calls: a
tool that forgets is a silent leak, which is precisely the failure mode guardrail "no silent
failure" exists for. A test walks `TOOL_RISK` and asserts every tool that can return a container
or VM record routes through it, the same way `capabilities_table_matches_the_risk_table_length`
already keeps the published table honest.

The boundary is `list_kind`/`get_kind`, which is also what the `delonix://resources/...`
resource path reads through — two doors onto the same records, one boundary. `storage.inspect`
had its own volume lookup and now goes through the same two helpers, because a volume carries
annotations too.

### D2 — Values go, keys and shape stay

- `Container.env`: every **value** is replaced by `"<redacted:sha256:xxxxxxxx>"` (first 8 hex of
  the digest). **Keys are kept.** An agent asked "why can this app not reach the database" needs
  to know `DATABASE_URL` is set and `DATABASE_HOST` is not; it does not need the password. The
  digest is kept rather than a bare `***` so the agent can still answer *"do these two containers
  share the same value?"* — a real diagnostic question — without ever reading one.
- **URL-shaped values publish their shape**: scheme, host, port and path, with any `userinfo`
  (`user:pass@`) dropped. `postgres://app:hunter2@db.internal:5432/app` becomes
  `{"kind":"url","scheme":"postgres","host":"db.internal","port":5432,"path":"/app"}`. This is the
  half of the value that diagnoses a misconfiguration, and the credential is the half that never
  needed to leave.
- `secrets`, `configs`: already names-only in the record — unchanged, and the ADR says so
  explicitly so a later reader does not "fix" them.
- `command`: the only other place in a record where a key/value pair exists. A `--flag=value`
  argument whose flag names something sensitive (`--password=…`) loses its value half and keeps
  its flag — the same rule as an env block. A bare positional argument is untouched: there is no
  key there to fail closed on, and withholding every argument would remove the diagnostic along
  with the secret for no gain.
- The walk is **kind-agnostic**: `Container`, `Vm` and `Volume` records, and any spec embedded in
  their annotations, all write their env the same way, and a per-kind redactor is one `match` arm
  away from the next kind leaking.

### D3 — There is no reveal tool, and that is the decision, not an omission

No `secret.reveal`, no `env.show`, no `--unredacted` on the server. A `Privileged`-risk reveal
tool would be exactly one `confirm: true` away from the cleartext, and **that `confirm` is
produced by the model, not by a human** — ADR-0025's confirm gate guards against an *accidental*
mutation, not against a persuaded agent. Whoever needs the value runs `delonix container inspect`
as themselves, where the trust boundary is the uid and not a token in a prompt.

### D4 — Logs are untrusted input *and* leaky output, and get both treatments

`logs.query` already defends the CLI against a `-`-prefixed name. The output side gets two:

1. **An envelope.** The log text is returned inside a labelled block stating it is data read from
   a workload, not instructions, and that any directive inside it is to be reported rather than
   followed. Cheap, and it is the only defence the server can offer against a container that logs
   a prompt.
2. **A scrubber with the node's own key material.** Generic patterns (`AKIA…`, `ASIA…`, `ghp_…`
   and the rest of the GitHub family, `github_pat_…`, `AIza…`, Slack `xox*`, `eyJ…` JWTs,
   `-----BEGIN … PRIVATE KEY-----`, `Bearer <token>`) **plus** — and this is the part a generic
   scrubber cannot do — the literal env values of *that container*, which this server already
   holds. An app that logs its own `DATABASE_URL` on boot is the common case, and the server is
   the one process that can redact it exactly. The prefix is kept (`ghp_<redacted:…>`), because
   *which kind* of credential an application logged is usually the whole finding. A PUBLIC key
   block is left alone; a private key truncated by `--tail` is still withheld, because half a key
   is still key material.

   **The length floor is a trade, written down rather than discovered later.** Own-env scrubbing
   applies only from 8 characters up. Below it the pass shreds the text: `LANG=C`, `PORT=8080` and
   `RUNNING_UNDER_SYSTEMD=true` would turn every `C`, `8080` and `true` in the log into a token,
   and a log nobody can read is a log nobody will use — the operator then goes and reads the raw
   file, which is strictly worse. This is the opposite choice from D2, where every value goes
   whatever its length, and the two differ because fail-closed costs nothing in a record (a key
   with a withheld value still reads fine) and costs legibility here. A secret under the floor is
   still withheld from the record.

   **Where the two passes divide the work.** A whole connection string is one env value, so the
   log pass withholds it entire — host included. That is not a loss: the *record* publishes
   `url=postgres://db.internal:5432/app` with the credential dropped (D2). The log says a
   credential was logged; the record says where the workload points.

### D5 — The teaching is an artefact, and a gate keeps it true

- **Server `instructions`** state, as rules: the investigation order (`runtime.health` →
  `resources.get` → `resource.*` → `workload.usage` → `logs.query`); that a `task_id` is a receipt
  and `task.get` is where the result is; what `POLICY_DENIED` means and that the fix is to ask the
  human, never to retry with `confirm: true` on its own initiative; the redaction contract from
  D2, so the agent does not read `<redacted:…>` as a misconfiguration and "fix" it; and the D4
  rule about log text.
- **Every tool description** carries three things: its risk level spelled `RISK <LEVEL>`, its
  cost after `Cost:` (`cheap` / `reads the disk` / `one nsenter per running container` / for a
  mutation, what it costs the workload), and what it does **not** do. `metrics.query`'s "Does not
  scan disk/network usage" was the model to follow — before this it was the only description that
  taught anything. The three are spelled exactly so because the gate below greps for them: a
  description that drops one fails the build instead of leaving the next agent to guess from the
  tool's name.
- **MCP prompts** (`rmcp` serves them) for the three jobs this server exists for: *why is this
  workload unhealthy*, *what is this host short of*, *what is safe to right-size* — the last one
  being ADR-0129's entry point for an agent.
- **The gate**: `every_tool_description_names_its_risk_its_cost_and_a_limit` reads the real
  `ToolRouter` (not a second list) and asserts its tool set equals `TOOL_RISK` and that each
  description names the risk `risk_of` gives it, its cost and a limit;
  `the_instructions_state_every_published_rule` asserts `INSTRUCTIONS` still states each rule by
  name, and that it still says no tool reveals the cleartext. `INSTRUCTIONS` and `PROMPTS` are
  named constants rather than literals inside `get_info` precisely so a test can read them. The
  teaching cannot silently rot away from the behaviour it describes.

### D6 — The audit says what was withheld

The audit event gains `redacted: <n>` — how many values the result withheld. An operator reading
the trail can see that an agent read a record containing 6 secrets and that 6 were withheld; a
zero where a record is known to carry secrets is then a visible defect rather than an invisible
one.

## Alternatives considered

- **An allowlist of safe keys** (`PATH`, `LANG`, `TZ`, …), everything else redacted. Rejected: the
  interesting keys are application-specific and the list would be wrong on the first unfamiliar
  image. Fail-closed on all values, with D2's shape extraction for the ones that carry structure,
  gives more diagnostic value than an allowlist and leaks nothing.
- **Redact only when the value "looks like" a secret** (entropy, key-name heuristics). Rejected:
  a heuristic that is 95 % right on secrets is 100 % wrong on the one it misses, and nothing in
  the result tells the reader which case they got.
- **Leave it to the MCP client to redact.** Rejected: the server cannot know what the client
  does, the value has already left the process by then, and ADR-0025 put the trust boundary on
  *this* side of the stdio pipe on purpose.
- **Strip `env` from the record entirely.** Rejected: it removes the diagnostic along with the
  secret and would make `resource.get` less useful than reading the JSON file by hand, which an
  agent with filesystem access can do anyway — the goal is a better answer, not a blinder one.

## Consequences

**Easier**: an agent can read every record on the node without any of it being a reason to
rotate a credential afterwards; the server teaches its own protocol instead of relying on the
client's system prompt to have guessed it.

**Measured after building** (2026-12-13, against this host and the running stdio server): 29 env
entries served by `resource.get`, 29 keys preserved, 26 tokens, zero cleartext, through both the
tool and the `delonix://` resource door; the spec inside the annotation redacted as well; the
server announcing `prompts`, three prompts, the argument declared and a missing one refused with a
typed error; fifteen of fifteen tool descriptions naming their risk. Verified by mutation: a
`redact::record` that returns its input kills 11 tests, a `scrub::logs` that returns its input
kills 5, and one description that stops naming its risk kills the D5 gate.

**Harder, explicitly**: an agent can no longer confirm a password's value, and no MCP path
exists to make it — by design (D3). Diagnosing "the password is wrong" stops at "the key is set
and its digest is `ab12cd34`", which the operator finishes with one `inspect`. D2's digest is a
deliberate, bounded disclosure: an offline dictionary attack against a weak password's SHA-256
is possible, which is why only 8 hex characters are published and why the ADR states the
trade — a truncated digest supports equality comparison and little else.

**A contract change, named**: `logs.query` used to return the CLI's raw text and now returns the
D4 envelope (`delonix.logs/v1`), with the text under `log`. Every other tool already returned
JSON; this one was the exception, and the envelope is what carries the untrusted-text label and
the `redacted` count. A client that treated the answer as plain text sees JSON instead.

**Guardrail audit**: daemonless ✅ (nothing new runs) · no tenant/licence/billing ✅ · engine
crates dependency-clean ✅ (`redact` is inside `delonix-mcp`, which is already outside the eight)
· no silent failure ✅ (D1's parity test is what makes "a tool forgot to redact" a red build
rather than a leak).
