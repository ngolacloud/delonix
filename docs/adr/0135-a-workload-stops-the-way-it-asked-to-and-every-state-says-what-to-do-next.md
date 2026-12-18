# ADR-0135: A workload stops the way it asked to, and every lifecycle state says what to do next

- **Status:** Accepted (2026-12-14, by the owner) — **F1's compose half built** (2026-12-15:
  `stop_signal:` reaches the record and `compose down`; the lowering to a Pod refuses it by name).
  F1's Pod half (`lifecycle.stopSignal`, `POD_CONTAINER_FIELDS` in `delonix-compute`) and the k8s
  convert are not built; F2–F4 are not built. **Q1–Q4 all answered** on
  2026-12-14: the owner delegated them to the recommendations this ADR made, and each stays the
  owner's to overturn. Answering Q1 and Q3 closed two gaps the questions had left open: what a
  `postStart` that is still running means for routing, and what "stop" means for a command that
  finds an interrupted operation. Both are recorded with the answers below.
- **Date:** 2026-12-14
- **Deciders:** Walter Angolar (owner)
- **Relates to:**
  - ADR-0123 D2: `terminationGracePeriodSeconds` on a `kind: Pod`, the grace each member gets
    after `SIGTERM` on `pod stop` and `pod rm -f`.
  - ADR-0127: `readinessProbe` as what a compose `healthcheck:` lowers to, and the compose →
    `Pod` lowering this ADR extends.
  - PR #1439: `cluster ls` tells a `cluster create` that died from one still running
    (`incomplete` vs `starting`), with a `create.pid` in the cluster's directory. D4 and D5 are
    the general form of what that PR does for one command.

## Context

Measured on `origin/develop` at `9f343d06f` on 2026-12-14.

The Kubernetes pod lifecycle has three properties a production engine needs and this one has
only in part. A workload **chooses how it is asked to stop** (a signal, a hook, a grace
period). Every state it can be in is **one of a few phases** that say what to do next. And a
multi-step operation **writes its intent before it acts**, so an interruption leaves something
that can be named, resumed or undone.

### The stop signal exists in the engine and nowhere above it

- `container run --stop-signal` is stored in the record (`stop_signal`), and `container stop`
  sends it first, then `SIGKILL` after `-t` (`cmd_stop`, `container.rs`). That is docker's
  contract, and it works.
- **Compose refuses `stop_signal`.** It is outside `SUPPORTED_SERVICE`, and the test
  `a_service_key_outside_both_lists_is_refused` pins the refusal. The refusal is honest, but
  the engine has the mechanism the key would need.
- **A `kind: Pod` refuses `lifecycle`.** `POD_CONTAINER_FIELDS` has no `lifecycle` key, so
  `lifecycle.stopSignal` has no way in.
- **`manifest convert --to k8s` never emits `lifecycle.stopSignal`.**

So an nginx deployed through compose, a `Pod` or a `Stack` always receives `SIGTERM`. For
nginx that is the *fast* shutdown, which drops requests in flight. `SIGQUIT` is its graceful
one: it finishes them first, then exits.

### No hooks around start and stop

Compose `pre_stop` and `post_start` are refused (in `SPEC_SERVICE_KEYS`, not in
`SUPPORTED_SERVICE`), and so is the Pod's `lifecycle`. There is no point at which a workload
can drain, deregister or flush before its signal arrives.

### One probe of three

- `readinessProbe` is a Pod field (ADR-0127).
- `livenessProbe` and `startupProbe` are refused by the Pod validator.
- A healthcheck turns a container `unhealthy`, but I found no code path that restarts a
  container *because* it became unhealthy. A process that hangs while staying alive runs
  forever.

### Every surface has its own words for state

- **container:** `running`, `exited`, `created`, plus `healthy` / `unhealthy` / `starting` from
  the healthcheck;
- **cluster** (after #1439): `stopped`, `partial`, `starting`, `incomplete`, `not-ready`,
  `unreachable`, `ready`;
- **`stack` and `pod`:** `running`, `starting`, `ready`, `failed`, `pending`, `unknown`,
  `stopped`, `created`.

Nothing maps one set of words onto another. In `cluster ls`, a probe that could not run at
all still reads `starting`, which is a guess and not an observation.

### A multi-step operation that dies leaves no trace of its plan

- **The incident.** On 2026-12-13 a `cluster create` of an HA cluster died between its first
  node and its second: `install-system` replaced the binary under it, fixed by `own_exe()` in
  #1435. It left a node container that `cluster ls` showed as `starting` for 12 hours, and
  nobody could tell what had created it.
- **What #1439 does.** It tells a create that is still running from a dead one. It does not
  record *which steps* finished, so the only way out is `destroy`.
- **Where ordered cleanup already exists.** `pod rm` already orders its teardown: members
  newest first, each given its grace, then the shared netns once after all of them. So the
  idea exists in one place, but not as a general mechanism.

## Decision

### D1 — The stop signal reaches every way of declaring a workload

- **compose:** `stop_signal` is accepted and lands in the record's `stop_signal`, exactly what
  `run --stop-signal` does.
- **`kind: Pod`:** `spec.containers[].lifecycle.stopSignal`, the Kubernetes spelling.
- **`manifest convert --to k8s`:** emits `lifecycle.stopSignal` together with
  `spec.os.name: linux`, which Kubernetes requires before it accepts that field. The field is
  recent in Kubernetes and behind a feature gate (KEP-4960). The convert says so in its notes
  instead of assuming the target cluster honours it.
- **Validation:** the signal is checked by the same `parse_signal` that `stop` uses, **at
  validate time**. Today a stored value that does not parse falls back to `SIGTERM` in
  silence. That fallback stays for records written before this ADR, but no new one can carry
  a bad value.

### D2 — `preStop` and `postStart`, plus a drain the engine does itself

- **`lifecycle.preStop`** takes `exec.command` or `sleep.seconds`, as in Kubernetes. It runs
  before the stop signal and **inside** the grace period: when the grace ends, `SIGKILL`
  follows whether or not the hook finished.
- **`lifecycle.postStart`** takes `exec.command`. It runs after the container starts. Until it returns the
  container is not ready and receives no traffic; if it fails, the container is killed (Q1).
- **Compose** `pre_stop` and `post_start` lower to these.
- **The drain.** Before `preStop` runs, the engine takes the workload out of what it routes
  to it: `HTTPRoute` backends, the service LB, ingress forwards. In Kubernetes that is the
  endpoint controller's job, racing the kubelet, which is why `preStop: sleep 5` became
  folklore. Here one process owns both the routes and the stop, so the order can be exact:
  withdraw, then `preStop`, then the signal, then the grace, then `SIGKILL`.

### D3 — `livenessProbe` and `startupProbe` on the Pod

- **`livenessProbe`:** after `failureThreshold` consecutive failures, the container is
  restarted by its `restartPolicy`, through the same stop path as D1/D2, hook included.
- **`startupProbe`:** while it has not passed, readiness and liveness are not evaluated. That
  is what keeps a slow starter from being killed by its own liveness probe.
- **A compose `healthcheck:` stays a readiness probe** (ADR-0127). Docker never restarts a
  container for being unhealthy, and a compose user does not expect it.

### D4 — One phase, with the detail kept as the reason

- **The phase.** Every workload and every cluster reports one of `Pending`, `Running`,
  `Succeeded`, `Failed` or `Unknown`.
- **The reason.** Today's detailed words (`incomplete`, `not-ready`, `partial`,
  `unhealthy`…) become the reason, the way Kubernetes pairs a phase with a reason such as
  `CrashLoopBackOff`.
- **`Unknown` is an observation.** It is reported whenever the look could not be taken: the
  exec into the node failed, or the probe could not run. The `starting` that #1439 still uses
  for that case becomes `Unknown`.
- **Where it appears.** `-o json` carries `phase` and `reason` for every surface. Tables keep
  today's words until v0.3, when they move to `PHASE` and `REASON` (Q2).

### D5 — A multi-step operation writes its plan before it acts

- **The journal.** `cluster create` / `destroy`, `stack apply` and `app deploy` write
  `<root>/operations/<id>.json` before their first step. It holds the operation, its pid, the
  ordered steps and which of them are done. The file is removed when the operation returns,
  whether it succeeded or failed.
- **When a journal outlives its process.** A command that finds a journal whose pid is dead
  names it, together with the steps it finished.
- **The way out is explicit:** `--resume` continues from the first step not done, and the
  existing `destroy` / `rm` are the undo.
- **Relation to #1439.** This is the general form of #1439's `create.pid`, which becomes one
  case of it.
- **What it replaces.** This is the daemonless answer to "the API server writes to etcd
  first": no controller loop, just an intent that survives the process that wrote it.

## Alternatives considered

- **Keep refusing `stop_signal` in compose.** The refusal is honest, but it refuses a key the
  engine already serves. Refusing is for keys with no destination, and this one has one.
- **A `preStop: sleep` without the drain.** It copies Kubernetes's workaround for a race this
  engine does not have. It is kept as an option for the workload, not used as the mechanism.
- **Lowering a compose `healthcheck:` to a liveness probe.** Rejected: it would restart
  containers that docker and podman leave running, a surprise at the worst moment.
- **A reconciliation daemon instead of D5.** Out: the engine is daemonless by design.
  Writing the journal before acting gives the property that matters (an interruption is named
  and recoverable) without a resident process.

## Questions answered

All four were answered on 2026-12-14 by delegation: the owner accepted the recommendation each
question carried.

- **Q1 (D2). A failing `postStart` kills the container, as Kubernetes does.** A workload whose
  start hook failed is not in the state its author declared, and leaving it running would serve
  traffic from it. What happens next is the container's `restartPolicy`, with the failure as the
  reason (`PostStartHookFailed`). The answer also fixes what the question left open: **while
  `postStart` runs, the container is not ready.** It receives no traffic until the hook returns,
  so a hook that warms a cache or runs a migration finishes before the first request.
- **Q2 (D4). `phase` and `reason` go into `-o json` now; the tables keep today's words until
  v0.3.** In v0.3 the STATE column becomes `PHASE` plus `REASON`, with an entry under
  `### BREAKING` in the CHANGELOG, because scripts that read `cluster ls` break. The JSON fields
  are additive and land with F4.
- **Q3 (D5). An interrupted operation is reported, never resumed on its own.** `--resume` is the
  only way to continue it. "Report and stop" means two things depending on the command:
  - A command that only reads (`ls`, `inspect`, `status`) names the interrupted operation and the
    steps it finished, then does its own job.
  - A command that would change the **same object** (a second `cluster create` of that name, a
    `stack apply` of that stack) refuses. It names the journal and offers the two ways out:
    `--resume`, or the existing `destroy` / `rm`.

  As in #1439, a journal counts as interrupted only when its pid is dead **or** belongs to a
  process that is not `delonix`, so a reused pid is not mistaken for a live operation.
- **Q4 (D3). Liveness belongs to the `Pod`, not to compose.** `livenessProbe` and
  `startupProbe` go on a `Pod` container (`PodContainer` in the schema, where `readinessProbe`
  already lives). Every Kind that lowers to Pods inherits them: a `Pod` in a Stack, the
  instances of a `Deployment`, a `Job`. Compose stays what docker reads. A compose user who
  wants liveness runs `manifest convert` to a Pod and adds the probe there.

## Phases

Each phase is its own PR and needs nothing from the ones after it.

- **F1 — D1.** Compose `stop_signal`, `lifecycle.stopSignal` on the Pod, and the convert.
  This is the smallest phase and it fixes a real defect.
  - *Proof:* a request in flight during `compose down` completes with `SIGQUIT` and is cut
    with `SIGTERM`, measured against the same nginx.
- **F2 — D2.** `preStop` / `postStart` and the drain.
  - *Proof:* during a stop, a client that sends requests continuously sees no connection
    refused and no reset.
- **F3 — D3.** `livenessProbe` and `startupProbe`.
  - *Proof:* a process that hangs while staying alive is restarted, and a slow starter is
    not killed by its own liveness probe.
- **F4 — D4.** `phase` and `reason` in JSON for every surface, with the `Unknown`
  observation. The tables move to `PHASE` and `REASON` in v0.3, with a BREAKING entry (Q2).
- **F5 — D5.** The operations journal, starting with `cluster create`, the case that
  produced the 12-hour orphan, then `stack apply` and `app deploy`.
