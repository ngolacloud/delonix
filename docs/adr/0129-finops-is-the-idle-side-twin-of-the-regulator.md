# ADR-0129: Native FinOps is the idle-side twin of the regulator — a meter, not a bill

- **Status:** **Accepted 2026-12-13** (by the owner) — the decisions below are taken. **F1, F2, F3
  and F4 BUILT** (2026-12-13). **F1 BUILT**
  (2026-12-13): the bounded ledger, `delonix system finops`, the two `config.json` keys and the
  sweep, measured live on this node's six running workloads. Building it uncovered and fixed a
  defect in how consumption is read at all — the meter was reading the init's cgroup, which on a
  `kindest/node` container reported 0,25 % of the CPU and 2 % of the memory (D2). **F2 BUILT**
  (2026-12-13): the nine `DLX-FIN-nnn` rules as a pure function over the ledger, with a corpus of
  twelve synthetic workloads whose goldens are computed by the rules themselves, and the ADR's own
  gate asserted over that corpus rather than over one example. **F3 BUILT** (2026-12-13): the
  reclaim pass, the event-driven fast out, and the arbiter that keeps the two passes from
  corrupting each other's memory of the original value. Building it uncovered a second, larger
  instance of F1's defect: the REGULATOR was turning its knobs on the init's cgroup too, which on a
  systemd container means it read 36 % of the resident set and would have throttled systemd while
  leaving the units untouched (D4). **F4 BUILT** (2026-12-13): `finops.usage` and
  `finops.recommend` at `Read`, `finops.apply` at `Disruptive`, each carrying ADR-0128's
  `RISK`/`Cost:` description discipline even though that ADR's own branch has not reached this line
  yet — the port of #1406 into `develop` must add the three names to `RECORD_FREE`, which is where
  they belong because they publish quantities keyed by id and name and no container record. **F5's
  spike has reported GO** (2026-12-13) and the owner has taken its one open design decision — the
  workload moves to a private port — so F5 is now cut into F5a/F5b/F5c and is no longer gated.
  **F5a BUILT** (2026-12-14): `container activate`, the socket and proxy unit writers, and the
  refusals that run before a byte of unit text is written. Driving it live found the defect the
  verb exists to prevent — it answered 0 in 0.09 s for a workload that did not serve, because the
  readiness wait believed a `healthy` written BEFORE the stop — and measured the price of doing it
  honestly: readiness is no finer than `--health-interval` (3.26 s cold at a 2 s interval,
  2.16 s at 1 s), where the spike's own 0.1 s loop reported 0.5 s. **F5b BUILT** (2026-12-14): the
  PORT SWAP and the opt-in it records — `--install-units` now takes the port the workload already
  publishes, moves the workload to a private one chosen against the engine's own ledger, and writes
  `activation_public` into the record, which is the opt-in and the only thing F5c will read. Both
  ports are shown (`ACTIVATION` beside `PORTS`, a second line in `container port`), and
  `--uninstall-units` gives the public port back. **F5c BUILT** (2026-12-14), and with it the phase
  closes: the reclaim pass STOPS an opted-in idle workload, on the same evidence a squeeze needs,
  and a workload that did not opt in is never stopped. The promise that FinOps «never touches the
  process itself» was true until this slice and is now false, so all four places that made it —
  the module doc, the engine's `never_touched`, the MCP tool description and the `--reclaim` long
  help — say what is true instead.
- **Date:** 2026-12-13
- **Deciders:** Walter (owner)
- **Related:** ADR-0010 (remote management API — **Rejected**, remoteness belongs to the PaaS),
  ADR-0015 (intermediate cgroup level with an aggregate ceiling, tenancy-free),
  ADR-0021 (pull reconciler — the precedent that a **timer firing a one-shot process is
  daemonless**), ADR-0040/0041 (socket activation with idle exit), ADR-0066 (the L4 load
  balancer's nftables DNAT in the holder), ADR-0095 (the warm pool's parked runners),
  ADR-0114 D1 (the fleet sits **above** the engine), ADR-0119 D3 (a ceiling's key lives in the
  single `policy.json`), ADR-0123 (the Kind table is being reduced pre-stable),
  ADR-0025/0128 (the MCP surface an agent reads this through),
  `crates/adapters/delonix-linux/src/regulate.rs`, `…/resource_advice.rs`,
  `bins/delonix/src/cmd/system.rs` (`system regulate --apply --once --install-timer`).

## Context

The request: bring the concept behind Cast AI into the engine as native FinOps — use compute more
deliberately, charge for what is consumed rather than for what is allocated, shrink what is not
needed and give it back when it is.

### What Cast AI actually is

Vendor-described; the internals are not published, so this is their account and not a measurement.
A continuous loop over a Kubernetes cluster that reads how workloads and nodes behave and then:
sets CPU and memory *requests* from observed usage instead of from what someone typed (their
published example moves an API workload from 4.0 to 1.5 vCPU); bin-packs pods onto fewer nodes and
decommissions the emptied ones; provisions the cheapest capacity that fits, preferring spot and
handling interruption by falling back to on-demand; and applies all of it inside operator-set
policies, opening a pull request when the change belongs in a repo rather than in the live cluster.

Four moves: **meter → right-size → repack → arbitrage the market**, under policy.

### Mapping those four onto this engine

| Cast AI move | In this engine |
|---|---|
| meter actual usage | **missing** — the real gap, and the blocking one (below) |
| right-size requests | the knobs all exist (`cpus`, `memory_max`, `cpu.weight`, `memory.high`, `io.max`); nothing derives a value for them |
| repack onto fewer nodes | **not an engine concern** — one node has nothing to pack onto, and ADR-0114 D1 already put the fleet above the engine |
| spot/on-demand arbitrage | **not in this repo at all** — there is no price, no currency and no market here, and guardrail #2 forbids introducing one |

### The engine already has the loop — pointed the other way

`delonix-linux::regulate` is a shipped, tested, deterministic control loop. It reads PSI and
per-workload consumption; picks the *cause* of contention by share of consumption, not the victim
by its own stall ("throttling by highest own stall would punish exactly the wrong workload"); turns
exactly one soft knob — `cpu.weight`, a SHARE, so "with no contention a throttled container still
gets the whole machine", or `memory.high`, reclaim and never `memory.max`, because "a regulator
that can kill a database because a five-minute average crossed a threshold is not a regulator, it
is an incident" — and **gives it back**: `Action::Restore`, recovery winning over throttle, two
thresholds on two windows so it cannot oscillate, a `MEMORY_FLOOR_BYTES` floor, already-throttled
workloads excluded so a sustained event cannot ratchet one workload to the floor, and at most one
throttle per call because "pressure is measured over ten seconds and a weight change takes effect
immediately".

It keeps a memo per claim under `<root>/regulate/<id>[.memory]` holding the value it displaced, so
a restore puts back what was there and not a default; `forget_gone` sweeps the memos of workloads
that exited while throttled; every decision is written to the event log, "the only record a
daemonless engine leaves of a decision nobody watched happen". It runs as
`delonix system regulate --apply --once`, installed by `--install-timer` as
`delonix-regulate.service`/`.timer`.

That is "shrink what is not needed and give it back when it is", built and shipped. Its **trigger**
is host contention and its **objective** is to protect the neighbour.

FinOps is the same machine with both inverted: the trigger is a workload being *idle* rather than
the host being contended, and the objective is to return capacity to the pool rather than to the
neighbour. The knobs, the memo bookkeeping, the hysteresis discipline, the floor, the
one-action-per-tick rule, the event log, the `--once`/`--apply`/`--install-timer` vehicle and the
`DLX-xxx-nnn` stable-id finding shape all already exist.

### The one thing genuinely missing: history

The regulator is deliberately **memoryless** — it decides from the last 10 and 60 seconds. A cost
decision cannot be. Right-sizing from a 60-second window shrinks a nightly batch job to its 3 a.m.
idle footprint and then OOMs it at 2 a.m. the next night. Right-sizing needs a p95 over days, and
`resources.get` and `workload.usage` serve one instantaneous sample each: `workload.usage`'s own
contract says "the engine keeps no history, and the tool does not pretend it does […] Window,
quantiles and retention belong to whoever keeps the samples."

The same gap blocks the goal behind the request. The engine publishes **allocation** (`cpus`,
`memory_max` — what someone asked for) and **instantaneous usage** (one cgroup sample). It
publishes no **consumed quantity over an interval**. Billing for consumption instead of allocation
is arithmetic over exactly that quantity, and nobody above the engine can compute it from what the
engine emits today.

## Decision

### D1 — The engine ships a meter and an advisor. It never ships a price.

The engine publishes **quantities**: core-seconds, byte-seconds (memory integrated over time),
GiB-hours of volume, bytes in and out. No currency, no rate card, no account, no invoice, no
savings report, not behind a feature flag. Whoever bills multiplies a quantity by a price *above*
this repo — `delonix-paas` / `delonix-360` — exactly as `delonix-paas`'s `RemoteRuntime` already
layers on `delonix-mgmt` without linking its crates.

This answers guardrail #2 ("no tenant/licence/billing") rather than bending it, and it is the same
seam the engine already uses: the advisor "says WHAT, the CLI decides in which language"
(`resource_advice`); here the engine says *how much was consumed* and the platform decides what
that costs. A rate card in this repo is a tenant concept one field later.

**The consequence the request should hear plainly:** "charge less for what is consumed" is a
billing change, and this repo cannot make it. What this repo can do — and what nothing above it
can do without — is emit the consumption a consumption bill is computed from. That is the whole
engine-side deliverable, and it is the blocking one.

### D2 — A bounded usage ledger under the state root, written by a one-shot pass

`<root>/finops/usage/<id>.jsonl`: one line per sample per workload — timestamp, cumulative CPU
nanoseconds, `memory.current`, `memory.peak`, rx/tx bytes. **Cumulative counters, not rates**, the
same contract `workload.usage` already publishes: the reader differences two lines, so a missed
tick loses resolution and never correctness, and a reset of `process_started_at_unix` is visible
rather than subtracted across.

- Written by `delonix system finops --sample --once`, fired by the timer pattern ADR-0021 and
  `system regulate` already established. **No daemon, no new mechanism.**
- **Bounded, and the bound is a decision rather than a deferral**: a per-workload line cap (rotate) and a
  retention window, both keyed in `<root>/config.json` — **not** in `policy.json`, and not a new
  Kind (the Kind table is being reduced pre-stable per ADR-0123, so a `kind: OptimizationPolicy`
  would be the eighth Kind too many). A metering file that grows without a ceiling is how a FinOps
  feature becomes the disk-full incident it was meant to prevent, and this machine has already had
  one (the memcg OOM that was a full disk, PR #1320).

  **Why `config.json` and not `policy.json`, against the first reading of ADR-0119 D3.** Measured
  while building: `<root>/policy.json` deserializes directly into
  `delonix_security::SecurityPolicy`, which carries `deny_unknown_fields`. A FinOps key there would
  be *rejected* by every binary that predates the field — including the CRI and node-API readers,
  which read the same file — turning a retention preference into a node-wide admission failure on
  a mixed-version host. And semantically it does not belong: `SecurityPolicy` is "what this node
  refuses to run", while how long a metering file is kept refuses nothing. ADR-0119 D3's precedent
  was a *ceiling*, which is an admission decision and is at home there; retention is not.
  `<root>/config.json` is the node-local preference file, per-field `#[serde(default)]`, with
  `KNOWN_KEYS` refusing an unknown key by name rather than failing the load. That module's own doc
  warns against adding a key "because the plan wanted more keys" and asks for a single choke point
  a default can hook into; the ledger's append path is exactly one, which is what earns these keys
  their place.
- **The meter reads the container's own cgroup leaf, not its init's cgroup — a defect this
  decision uncovered.** `live_cgroup` answers "where is the init process", which is the right
  question for a *write* (a knob, a freeze, an exec must land on the process) and the wrong one for
  accounting as soon as the container runs a cgroup manager of its own: systemd moves its init into
  `init.scope` and puts the work in sibling cgroups. Measured on this node (2026-12-13, a
  `kindest/node:v1.37.0` container): `…/dlx-<id>/init.scope` reported **6 s of CPU and 18 MiB of
  memory** where the container's own leaf `…/dlx-<id>` reported **2 474 s and 920 MiB** — 0,25 % of
  the CPU and 2 % of the memory. That is not a rounding error, it is the difference between a
  ceiling set from evidence and a ceiling that strangles the workload, and it would have hit
  precisely the shape this engine ships as `SystemContainer`. Readers now resolve an **accounting
  cgroup**: the nearest ancestor that is the container's own leaf, unchanged for a plain container
  whose init already sits in it, and the live cgroup itself when the container never got a leaf
  (which is the honest reading, and the one `limits_enforced` reports as `false`). `live_cgroup`
  itself is untouched, because every write still has to find the process.

  Two consequences recorded rather than acted on here: `regulate`'s culprit share reads the same
  function, so it was picking culprits from the same 0,25 %; and `limits_enforced` asks
  `is_own_leaf` of the init's cgroup, so it answers `false` for a systemd container whose leaf
  *does* carry the knobs, one level up. The first is fixed by the same change. The second is a
  separate report and a separate decision.

  **The second is fixed too (2026-12-16):** `limits_enforced` now asks `is_own_leaf` of the same
  accounting cgroup, because cgroup v2 limits are hierarchical — `memory.max`, `cpu.max` and
  `pids.max` on `…/dlx-<id>` hold every process in its subtree, `init.scope` included. A container
  with no leaf of its own still reads `false`, since the walk returns the live cgroup unchanged
  when it finds none. Pinned by `limits_hold_for_a_systemd_container_whose_init_is_below_its_leaf`
  and `limits_enforced_still_says_false_without_a_leaf_of_this_container`.

- **A record, not a source of truth**, in the spirit of ADR-0019's revision history and ADR-0025's
  audit log. Losing the ledger loses recommendations, never state. It is swept the way
  `regulate::forget_gone` sweeps memos: a workload that no longer exists stops being metered.

### D3 — Right-sizing is code with stable ids, read by an agent, never produced by one

A pure function over the ledger emits findings in the existing `resource_advice` shape — a new
`DLX-FIN-nnn` family with the same `Severity`/`Class`/`Message` template split, so they translate
and aggregate like every other finding — comparing p95 and max over the window against the declared
`cpus`/`memory_max`: over-allocated (the Cast AI 4.0 → 1.5 case), under-allocated (headed for an
OOM), never sampled, idle.

Code and not a model, for the three reasons `resource_advice` already gives and which apply
verbatim: the findings must be identical on a laptop and on the thousandth node so they can be
counted and suppressed; a gate can only fail on something deterministic; and **an advisor that runs
a model consumes the very CPU, RAM and GPU it is advising about** — under pressure it becomes a
cause of the pressure. The model's job is to explain these findings and correlate them with logs,
never to produce them.

**A finding never carries a window shorter than its claim.** A recommendation computed over four
hours says four hours, and an idle verdict over one tick is not published at all. `resource_advice`
already separates `Class::Load` ("what is happening right now", never gates) from `Config` and
`Capacity`; a right-sizing finding is only ever `Config` once it has the history to earn it.

**Two rules the building added, because measuring them is what showed they were needed.** First,
*the recommendation* has to clear the over-allocation bar and not only the p95: a workload quiet at
0,05 of a core with one three-core minute has a p95 far under half of the four CPUs it was given,
and the honest ceiling is still 3 — this engine has ONE ceiling and the peak governs it, so
"over-allocated, drop 4 to 3" would be the noise that teaches operators to ignore the report.
Second, a workload that is **not running and was never metered earns nothing at all**; measured
live, a stopped container fell through to the window rule and announced "0 m of history over 0
intervals", which is true and useless. A stopped workload *with* a ledger still earns its findings
— sizing it before it is started again is exactly when the advice is cheapest to act on.

### D4 — Reclaim uses only the regulator's soft knobs, and one arbiter owns each knob

An idle workload's `cpu.weight` goes down and its `memory.high` is set just **above** its resident
set and below its `memory_max` — above, so the workload keeps every page it already holds. Its
`memory_max`, its `cpus` ceiling and its process are **not touched**. Three properties, and they
are why automating this is acceptable at all:

1. `cpu.weight` is a share — an idle workload that wakes on an uncontended host still gets the
   whole machine, so the worst case of a wrong idle verdict is fair scheduling.
2. `memory.high` reclaims page cache and *slows*; it never kills. The workload keeps its resident
   set and pays only to grow.
3. Both are already undone by `Action::Restore`, against a memo of what was displaced.

**The restore trigger is where FinOps differs from the regulator, and it has to be written down.**
The regulator restores when the *host* calms down; FinOps must restore when *this workload* starts
working again. Two paths, both already available: the next timer pass sees its own usage rise
(latency bounded by the timer period, stated in the manual, not hidden), and any engine-mediated
event on that workload — `start`, `exec`, a `Service`/`HTTPRoute` backend becoming ready —
restores it immediately.

**One arbiter per knob, and contention always wins.** The two passes write the same two cgroup
files, and leaving that uncoordinated has a concrete, nameable defect, not a vague risk: the
regulator's `apply` memoises *the value it found* as the original. If a FinOps squeeze got there
first, the regulator records the **squeezed** weight as the original, and its own restore then puts
the workload back to the squeezed value — permanently, because the FinOps claim is gone and nothing
remembers the real one. So:

- FinOps records its claims separately (`<root>/finops/claims/<id>[.memory]`), never in
  `<root>/regulate/`.
- FinOps refuses a knob the regulator already holds.
- When the regulator wants a knob FinOps holds, **FinOps restores first and the regulator acts on
  the restored value** — contention is the higher-stakes objective, and a ceiling that protects a
  neighbour outranks one that saves capacity.
- A claim whose workload is gone is swept, exactly as `forget_gone` already does.

**What building F3 added to this decision** (2026-12-13, each measured, not reasoned):

- **The knobs were being turned on the wrong cgroup, and that is the regulator's bug, not only
  FinOps's.** F1 fixed *accounting* by reading the container's own leaf; `regulate::sample` was
  still resolving `Workload.cgroup` through `live_cgroup`, which answers «where is the init». On a
  container that runs systemd the init sits in `init.scope` and every unit in a sibling cgroup. On
  `delonix-control-plane` (`kindest/node:v1.37.0`) that cgroup reported `memory.current` **41 484
  288** against the leaf's **116 109 312** — 36 % of the real resident set — and both knobs this
  ADR relies on are HIERARCHICAL, so a `cpu.weight` written there would have throttled systemd and
  left `kubelet.slice`, where all the work is, untouched. `regulate::sample` now resolves
  `accounting_cgroup`; for every container that does not manage cgroups the two paths are the same
  string. Verified live after the change: the regulator reports 114 548 736 and the kernel leaf
  says 114 548 736.
- **A `start` forgets a claim; it does not restore one.** D4 lists `start` among the events that
  restore, and that is wrong in one detail: a container that starts gets a NEW cgroup carrying the
  kernel's defaults, so there is no squeezed value to undo and the claim describes a directory that
  no longer exists. `forget_one` drops the claim and writes nothing; `release_all` + `apply` is for
  events on a LIVE cgroup, which is `exec` (and, later, a backend becoming ready).
- **A squeeze that creates a ceiling must not report having lowered one.** The first live dry run
  printed `memory.high 28.4 MiB → 128.0 MiB`, having taken the resident set as the «from». The
  guard is `memory_high.is_none()`, so the «from» is always `max`: that is what the plan prints now
  and what the claim file records.
- **The floor wins over the ratio, and that is deliberate.** 110 % of a 28,4 MiB resident set is
  31 MiB, under `MEMORY_FLOOR_BYTES`; the squeeze lands at the 128 MiB floor, which leaves the
  workload 100 MiB of free growth before it feels anything. The three cases where `idle_memory_high`
  **refuses** rather than clamping are unchanged.

### D5 — Stopping an idle workload and activating it on demand is a later phase, spike-gated

> **The spike has reported (2026-12-13), and the owner has decided: the workload moves to a
> private port.** The verdict and its evidence are below, under «What the spike measured»;
> `scripts/finops-f5-activation-spike.sh` re-runs it. F5 is no longer gated — it is cut into
> F5a/F5b/F5c in the phase table.

Soft knobs return *share*, not *capacity*. On a single node the money appears only when an idle
workload stops holding RAM altogether — stop it, start it on the first connection. That needs a
first-packet trigger, which is daemon-shaped, and so it gets the treatment this repo gives every
new privilege or philosophy boundary: a **GO/NO-GO spike before any code**, against machinery that
already exists (the holder's nftables DNAT from ADR-0066, the warm pool's parked runners from
ADR-0095, socket activation with idle exit from ADR-0040/0041). Promised as a phase with a gate,
never as a feature.

**What the spike measured** (`scripts/finops-f5-activation-spike.sh`, on this node, 2026-12-13):

1. **A published port is held by `slirp4netns`, in userspace — so ADR-0066's nftables DNAT is not
   the lever.** The rootless path never puts that port in a table.
2. **After a `stop` there is NOTHING listening**, and the first packet is refused in microseconds
   (`curl rc=7` at 0.013 s). **There is no first-packet signal in the engine's publish path at
   all**, because the thing holding the port is torn down with the workload. This is the finding
   the whole phase turns on: the trigger cannot be *added* to the existing path, it has to be a
   different holder.
3. **A systemd user socket unit is that holder, and it is daemonless.** It keeps the port with
   **zero processes**; the first connection starts the workload and `systemd-socket-proxyd` splices
   to it, with the client's SYN waiting in the kernel backlog. Guardrail #1 names socket activation
   explicitly, so this needs no daemon ADR. Measured cold, from a STOPPED workload:
   **5/5 HTTP 200 at 0.45–0.58 s**, each with `backend_listeners_before=0`; and 20/20 concurrent
   clients served on one cold activation. **That is the budget F5a has to defend**: half a second
   of first-byte latency, paid once per idle period.
4. **The steady state really is empty.** With `--exit-idle-time`, the proxy exits and the socket
   re-arms: measured `service=inactive socket=active proxyd_processes=0 armed=1`.
5. **The workload cannot keep its public port.** The engine REFUSES to publish a port something
   else already holds — measured, with its own error message. So the socket unit owns the public
   port and the workload moves to a private one. **Owner's decision, 2026-12-13: the workload moves
   to the private port.** The visible cost is that the port the CLI reports for an activated
   workload is the private one, not the one clients use, and F5b owes the operator a way to see
   both.
6. **A stop returns the whole resident set** — the cgroup disappears, proven by reading
   `memory.current` immediately before the stop and the directory's absence after it (**17 MiB** in
   the final run) — but the RESIDENT SET, never the declared ceiling, which was never held. For a
   genuinely idle workload that set is small (10–48 MiB for the spike's own; 28 MiB for an idle
   nginx on this node; 110 MiB for a `kind` node). **The prize is therefore smaller than this
   decision first assumed**, and it is largest exactly where a cold start hurts most: an idle
   workload with a big warm cache.

**And one methodological finding, which cost this spike its first verdict.** The first scripted run
reported 1/5 activations and 27–44 s, against 5/5 and 0.54–1.04 s measured by hand minutes earlier.
Neither was wrong: **the disk had filled between them** (0 MB free), and a container start under a
full disk takes tens of seconds — the same root cause as the «VM OOM» that was also a full disk
(PR #1320). The script now refuses to run below 2 GB free, and its readiness wait fails LOUDLY
instead of letting the proxy splice to a backend that never came up. A latency measured on a full
disk is a measurement of the disk.

**And one silent skip, for the same reason the engine has an `accounting_cgroup`.** Measurement 6
resolved the cgroup through `container inspect --output json`, a flag that command does not take;
the error went to `/dev/null` and the script printed «reading skipped» and counted it as neither a
pass nor a fail. The record carries no cgroup path — it carries the **PID**, and the cgroup comes
from `/proc/<pid>/cgroup`, with a trailing `/init.scope` stripped so a systemd container reports
the leaf that actually holds the knobs (F1/F3 above). A skipped measurement must be LOUD: it is now
a `bad`, and the final run is **7 pass, 0 fail**.

**What building F5a then measured** (on this node, 2026-12-14):

1. **The verb answered 0 for a workload that did not serve.** `container activate` on a stopped
   workload returned in **0.09 s**, rc 0, with nothing listening — because `wait_until_healthy`
   read the `healthy` the monitor had written BEFORE the stop. This is precisely the failure the
   verb exists to prevent, since whatever called it splices a client onto the backend the moment it
   returns. `start_container` now clears `health_state`, next to where F3 taught it to drop a
   FinOps claim, and for the same reason: both describe a process that no longer exists.
2. **Readiness is no finer than the probe interval, and the cost is measured, not assumed.** The
   same cold activation took **3.26–3.36 s** with `--health-interval 2` and **2.16–2.25 s** with
   `--health-interval 1`; the difference is exactly one interval. The spike's own loop polled at
   0.1 s and reported 0.5 s, so **the verb is slower than the spike on purpose**: it waits for a
   reading the monitor owns instead of inventing a second prober. An activated workload wants a
   short interval, which is now what the manual example shows.
3. **Three refusals, each measured with its own message**: no health probe at all, a `--listen` on
   the port the workload publishes itself, and two names that sanitise onto one unit file.
4. **The guardrail holds through the verb as it did through the spike**: after `--exit-idle`,
   `service=inactive socket=active proxyd=0 armed=1`, with 3/3 cold activations served through the
   public port and zero listeners on the backend before each.

And a counting trap worth the line: `pgrep -f 'systemd-socket-proxyd'` matched the measuring
shell's own command line and answered **2** with no proxy running, while `pgrep -x` refuses a name
over 15 characters and answers **0** — which reads exactly like the guardrail holding. Counted by
`comm` instead, in the spike script too.

**What building F5b then measured** (on this node, 2026-12-14):

1. **The criterion holds, and the record is what makes it hold.** After `container stop` +
   `container start` the record still carries `activation_public: 127.0.0.1:19890`, the workload is
   back on `127.0.0.1:32767`, the socket still holds the public port (one listener on it, one on
   the private one), and a client on the public port gets **200**. Nothing re-derives the swap at
   start: the publish spec in `ports` IS the private port now, and the public one survives because
   it is written down.
2. **A live bind check would have handed two sleeping workloads the same private port.** This is
   the whole reason the choice goes through the engine's ledger first: an activated workload is
   STOPPED most of the time, so its private port binds freely right now. Measured with two armed
   workloads — `f5b-a` got 32767 and `f5b-b` 32766, with both public ports answering cold (2.26 s
   and 2.29 s) — where a bind probe alone would have given both 32767 and they would have collided
   only once both happened to be awake.
3. **The private port is chosen from BELOW the ephemeral range**, and not by `bind(addr, 0)`, which
   is the obvious way to ask the kernel what is free and the wrong question: it answers from the
   range it also hands out as outbound source ports, and nothing holds that port between the
   command and a next start that may be days away.
4. **The install has to stop the workload, and the cost is the workload's own grace period.**
   Measured at **11 s and 20 s** for a `python3 -m http.server` as pid 1 — an init that ignores
   SIGTERM, so the stop waits out the whole grace and then kills. It uses the record's
   `--stop-timeout` rather than a number invented in the verb, and it says what it is doing on
   stderr first: a command that sits silent for twenty seconds looks hung, not careful. The
   uninstall has no such side effect and that asymmetry is the reason — the install has a port to
   free, the uninstall has none.
5. **A publish with no address is refused rather than guessed**, for the reason `fmt_ports` already
   refuses to print `0.0.0.0` for one: the swap writes that address into both the socket's
   `ListenStream` and the proxy's target, and inventing it would move the workload's exposure —
   narrowing a published service to loopback, or widening a loopback one — in the course of a
   command about idle memory.
6. **Three refusals measured, with nothing written by any of them**: a `--listen` on the port a
   SIBLING holds (answered by the ledger, which can name the conflict, rather than by a failing
   `systemctl enable`), a `--listen` that is not an address and a port, and a PAUSED workload —
   which still holds its port and cannot be asked to let go, since a SIGTERM to a frozen cgroup is
   delivered only once something thaws it. After all three, no unit file existed and the record
   still published `127.0.0.1:19890:8000`.
7. **The no-op uninstall was LOUD before it was quiet.** A second `--uninstall-units` printed two of
   systemd's own failures (`Failed to disable unit…`, `Failed to stop…`) immediately before the
   verb's own «no activation units were installed», which reads like a broken uninstall rather than
   the no-op it is. systemd is now asked only when the engine has reason to think something is
   armed — the unit files, OR the record, because an operator who deletes the files by hand can
   leave a socket loaded and still holding the port.

And the column that earns its place by disappearing: `ACTIVATION` sits next to `PORTS` and
`Table::drop_uninformative` removes it on a host where nothing has opted in — measured in the same
listing before and after arming. Its emptiness is the information: a dash means this workload will
NOT be stopped when it goes idle.

**What building F5c then measured** (on this node, 2026-12-14). The idle verdict needs an hour of
ledger, which cannot be waited for, so the ledger was FORGED — thirteen samples over 3720 s with a
flat CPU counter, written exactly as `--sample` writes them. It is the INPUT to the decision and
never the decision, and it was given to BOTH workloads so that the only difference between them was
the opt-in:

1. **The criterion holds, and it was asserted on two identical workloads.** `f5c-in` and `f5c-out`
   are the same image, the same probe, the same declared memory and the same forged hour of
   idleness; only `f5c-in` carries an activation endpoint. The pass stopped `f5c-in` and left
   `f5c-out` running, squeezing its two soft knobs instead. The opt-in is the only gate that is not
   about evidence, and it is the one that decides.
2. **The stop is an event, and the activation is another** — 13 s apart in the same log, both
   `kind: finops`: `action: hibernate` with the reason that names the endpoint, then
   `action: activate` with «first packet on the activation endpoint». An operator reading the log
   afterwards sees a workload sleep and wake instead of inferring it from a gap in `container ps`.
   The activation event is emitted only for a workload that opted in: `container activate` is
   usable on its own, and a FinOps line about a workload FinOps never touched would be noise in the
   one log that should answer «why did this stop?».
3. **A stop never travels among the knob actions.** It has its own key in the JSON
   (`hibernations`), its own type in the planner (`Hibernation`, not `regulate::Action`) and its
   own planner. Both of that enum's variants turn a SOFT knob that cannot kill anything — which is
   the whole argument for automating them — so an agent reading `actions` must not find a stop
   there. Asserted in the live run, on the parsed document.
4. **What is about to be stopped is taken OUT of the knob plan.** `f5c-in` got the stop and no
   squeeze: turning knobs on a cgroup that is about to disappear is work for nothing, and it would
   leave a claim file behind on a workload the next pass can no longer see.
5. **`--output json` stays JSON with a stop in it.** `container stop` prints a line, and
   `system finops --reclaim --apply --output json` is exactly what `finops.apply` runs and reads
   back through the MCP — one bare name on stdout ahead of the document and it stops being JSON.
   The stop was split into `stop_container`, which returns that line instead of printing it, and
   the live run parses both documents from byte 0 (3923 and 3917 bytes, `applied` false then true).
6. **The first packet brought it back in 2.15 s**, `http=200` through the public port, with the
   workload stopped and its resident set (10.5 MiB, reported as `gives_back_bytes`) handed back.

And a stale promise the slice had to retire, found in the advice it was implementing: `DLX-FIN-006`
told the operator that «stopping it and starting it on demand is ADR-0129 F5 and is not built». It
is built. An advice that tells an operator a thing cannot be done, when it can, is worse than no
advice, so it now names the verb.

#### Amendment, 2026-12-26: what «idle» means, and who runs the pass

F5c let an idle verdict STOP a workload, but the verdict was still the one written to size a
ceiling. Three things were wrong with it for that use, all found by reading the rule against the
cases it would meet and each now a fixture or a test:

- **It judged the longest clean stretch, not the current one.** A workload woken a minute ago still
  had the idle hour that put it to sleep as its longest stretch, and could be stopped again at the
  next pass. The verdict is now the quiet stretch the ledger ENDS with, never across a restart,
  under the same 3600 s and 10 intervals. `DLX-FIN-006` reports that same window, so the report and
  the pass cannot disagree. A workload that worked and then went quiet is now called idle after its
  hour, where before its busy stretch had to age out first.
- **It read the CPU alone.** A GPU job runs on the card and leaves the CPU near zero. Each sample now
  records whether an accelerator the workload holds was working; idle needs every sample of the
  stretch to say it was not. Only NVIDIA is read (`nvidia-smi`, and only on a node where a running
  container holds a card). An accelerator that cannot be read (AMD, Intel, an NPU, a card in MIG
  mode) is unmeasured and never quiet, so such a workload is not reclaimed at all. The reading is per
  card, so two containers sharing one keep each other awake.
- **It did not look at who was connected.** A websocket costs no CPU. Before a stop, the pass counts
  established inbound connections in the workload's own network namespace; one, or a table that cannot
  be read, keeps it running. The squeeze does not ask, because it cuts nobody off.

A ledger whose newest sample is older than 900 s earns no verdict either: a dead meter must not leave
an «idle» behind for a later pass to act on. Whatever is kept awake says why, in the table and in
`kept_awake_by`/`kept_awake`.

**The timer stays a meter unless asked.** `--install-timer --reclaim --apply` writes the SAME unit
with a second `ExecStart`, so the pass always reads the sample taken a moment before; installing it
again without the two flags turns reclaiming off and keeps the meter. Nothing resident is added.

Not measured: no GPU was available where this was built, so the NVIDIA path is covered by fixtures
of the tool's output and not by a live card.

### D6 — The fleet, the market and the bill are out of scope, by name

Bin-packing across nodes, deciding to power a node down, spot/on-demand arbitrage, commitment
coverage and any savings report are **not** this repo's. ADR-0114 D1 placed the fleet above the
engine; ADR-0010 placed remoteness there. They are named here so a later reader does not mistake
their absence for an oversight, the same way ADR-0025 names what it left out.

### D7 — The agent reads FinOps through MCP, under ADR-0128's rules

`finops.usage` and `finops.recommend` at `Read`, `finops.apply` at `Disruptive` — `confirm: true`,
a `task_id`, the audit trail. ADR-0128 D5's prompt *"what is safe to right-size"* already exists
and already warns, in its own body, that one sample is not a series; it is the entry point this
ADR gives a real answer to. The agent explains and proposes; the deterministic pass decides and
acts.

**What building F4 added** (2026-12-13):

- **`finops.apply` runs the VERB, it does not reach for the knobs.** It spawns
  `delonix system finops --reclaim --apply --output json`, which means the arbiter, the claims
  directory and the event log are the same ones a timer would use. An MCP tool that wrote
  `cpu.weight` itself would be a second writer of the thing D4 exists to arbitrate.
- **`unmeasured` is the field the description is written against.** An agent that cannot tell
  «idle» from «never metered» will confidently recommend shrinking a workload nobody has measured,
  so the usage document carries a `metering` line that says, in words, whether anything writes the
  ledger on this node at all, and a row of an unmetered workload carries NO `core_seconds` key
  rather than a zero.
- **The two halves of `recommend` answer different questions, and the tool says so.** A `DLX-FIN`
  finding is about a DECLARED ceiling that only a human or a manifest can change; `plan` is what
  `finops.apply` would turn. Nothing applies a resize — not this tool, not any tool — and an agent
  that conflated the two would promise one.
- **One shape for the rows.** `finops::rows` moved from the CLI into `delonix_linux::finops`, and a
  test asserts the tool's rows equal that function's output over the same root. Written twice they
  would drift, and an agent reading different numbers from the operator is the drift that matters
  most.
- **`finops.apply` is `Disruptive` and not `SafeWrite`**, although both knobs are soft and
  reversible: it changes how a RUNNING workload is scheduled, and the point of the level is that
  the operator decides that. The refusal text tells the model to report the plan and wait, never
  to resend the call with `confirm: true` on its own initiative — ADR-0128 D3's reasoning, applied
  to a tool ADR-0128 never saw.

### D8 — `finops` is a verb of its own, not a flag on `regulate`

Tempting to add `--idle` to `system regulate`, since it is the same machine. Rejected: the
regulator's contract is "relieve contention now" from a memoryless 60-second window, and a cost
pass needs days of history and a different arbiter. One command with two objectives behind one
`--apply` hides which one acted. They share the module, the knobs and the arbiter (D4); they do not
share the verb.

## Phases

| Phase | What | Gate |
|---|---|---|
| F1 | D2 — the ledger, `system finops --sample --once`, the `config.json` keys, the sweep | the four records a new CLI leaf needs; a test that a missed tick loses resolution, not correctness |
| F2 | D3 — the `DLX-FIN-nnn` findings as a pure function over the ledger, with fixtures | a fixture corpus like `tests/advisor_fixtures.rs`; no finding claims a window it does not have |
| F2 ✅ | **Built 2026-12-13**: `finops_advice.rs`, nine ids, `tests/finops_fixtures.rs` (12 workloads, goldens derived) | both halves of the window rule asserted over the whole corpus; every id has a fixture; the right-sized workload earns nothing |
| F3 | D4 — reclaim and restore on the soft knobs, with the shared arbiter | a test that proves the regulator never memoises a squeezed value as the original |
| F3 ✅ | **Built 2026-12-13**: `finops_reclaim.rs`, `system finops --reclaim [--apply]`, the arbiter inside `cmd_regulate`, the fast out on `container exec`, the forget on `container start` | `regulator_never_memoises_a_squeezed_value` reproduces the defect and then closes it; mutation-proven (`yield_to_regulator` stubbed out ⇒ that test alone fails) |
| F4 | D7 — `finops.*` on the MCP, classified in `TOOL_RISK` | ADR-0128's `redaction_covers_every_record_bearing_tool` and description gate |
| F4 ✅ | **Built 2026-12-13**: three tools, two new `EngineReads` methods, `Engine::finops_usage`/`finops_recommend`, and `finops::rows` moved into the adapter so the CLI and the agent read one shape | an unmetered node says `unmetered` and serves NO zero; the tool's rows are asserted equal to `finops::rows` over the same root; `finops.apply` without `confirm` is denied and starts nothing |
| F5 | D5 — stop an idle workload, activate on first demand | **GO/NO-GO spike first**; no code until it reports |
| F5 ✅ | **Spike reported 2026-12-13: GO**, `scripts/finops-f5-activation-spike.sh`. Owner decided the workload moves to a private port | a cold client served from a STOPPED workload; zero resident processes in the steady state; the engine's refusal of a held port measured, not assumed |
| F5a ✅ | the activator as a VERB — `container activate` starts and waits for readiness — plus the socket/service unit writers, sharing `install_timer_unit`'s systemd plumbing | **BUILT 2026-12-14.** Idempotent through `start_verb`; the wait fails loudly; the socket and proxy texts are pinned by tests, and so are the timer units they share a writer with |
| F5b ✅ | the opt-in and the port swap: remember the public port, republish on a private one, and show BOTH to the operator | **BUILT 2026-12-14.** The round trip measured: the record keeps `activation_public`, the workload comes back on the private port, the socket still answers on the public one. `ACTIVATION` sits beside `PORTS` and vanishes where nothing has opted in; `container port` prints both. The private port is chosen against the ledger, because a bind probe gave two SLEEPING workloads the same one |
| F5c ✅ | the reclaim pass stops an opted-in idle workload, and `finops.*` reports it | **BUILT 2026-12-14.** Proven on two IDENTICAL workloads given the same forged hour of idleness, differing only in the opt-in: one stopped, the other merely squeezed. `hibernate` and `activate` are two `kind: finops` events 13 s apart; the stop has its own key and its own type, so no agent reading `actions` finds one there; and `--output json` still parses from byte 0 with a stop applied |
| F5d ✅ | the idle verdict judges NOW, the accelerator and the open connections; the reclaim pass can ride the meter's timer | **BUILT 2026-12-26.** Five new fixtures (`idle-after-work`, `just-woken`, `gpu-at-work`, `gpu-unread`, `gpu-quiet`); the unit text is pinned with and without the opt-in. The GPU reading is fixture-tested only |

## Alternatives considered

- **A continuous optimizer process, as Cast AI runs.** Rejected: guardrail #1. The timer plus a
  one-shot pass is the accepted shape here (ADR-0021, `system regulate`) and costs nothing but
  latency, which D4 states rather than hides.
- **A `kind: OptimizationPolicy`.** Rejected: ADR-0123 is reducing the Kind table pre-stable.
- **The caps in `policy.json`, reading ADR-0119 D3 as covering every node-wide key.** Rejected on
  measurement — see D2. `deny_unknown_fields` plus three other readers of that file make it a
  compatibility event, and retention is not an admission decision.
- **The caps as CLI flags only, with no stored default.** Rejected: the pass runs from a systemd
  timer whose `ExecStart` an operator does not edit, so a flag-only cap is a cap nobody sets — the
  same "a regulator nobody starts regulates nothing" problem `--install-timer` exists to fix.
- **Extend `system regulate` with `--idle`.** Rejected — see D8.
- **Price the quantities behind a feature flag.** Rejected: guardrail #2 does not have a flag.
- **Right-size from the instantaneous sample the engine already serves, skipping the ledger.**
  Rejected on the measurement in the Context: a 60-second window right-sizes a nightly batch job to
  its idle footprint. The ledger is the irreducible new part.
- **Write the ledger from the regulator's existing tick**, since it already samples every workload.
  Rejected for F1: the regulator's tick exists to be cheap and frequent, and making it also durable
  couples a contention decision to a disk write. Revisit once the ledger's cost is measured — the
  two passes may share a sampler without sharing a tick.

## Consequences

**Easier**: a workload's declared ceilings can be set from what it actually consumed instead of
from what someone guessed; idle workloads stop holding share they are not using; and anything above
the engine can finally bill, charge back or report on consumption, because the engine finally emits
consumed quantities.

**Harder / deferred, explicitly**: no money appears on a dedicated single node until F5 clears its
spike — F1–F4 return *share*, and this ADR says so rather than claiming a percentage. Nothing in
this repo will ever produce a currency figure (D1). The ledger costs disk, bounded by D2 and by a
key an operator can set to zero. The `--install-timer` path inherits `system regulate`'s
dependency on a user systemd session, which is already documented there and is not new here.

**Guardrail audit**: daemonless ✅ (timer plus one-shot, the ADR-0021/`system regulate` precedent;
F5's activation path is spike-gated precisely because it is not) · no tenant/licence/billing ✅
(D1 — quantities, never prices; D6 names the rest as out of scope) · no private-repo dependency ✅
· engine crates dependency-clean ✅ (the decision function joins `delonix-linux` beside `regulate`
and `resource_advice`; the MCP reaches it through the existing `EngineReads` port) · GO/NO-GO spike
before a new privilege boundary ✅ (D5) · no silent failure ✅ (a never-sampled workload is a
`DLX-FIN-nnn` finding, not a missing row; D4's arbiter makes two passes over one knob a refusal
rather than a race).
