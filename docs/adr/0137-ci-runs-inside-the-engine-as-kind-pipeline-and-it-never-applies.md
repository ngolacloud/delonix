# ADR-0137: CI runs inside the engine as `kind: Pipeline`, and it never applies

- **Status:** **Accepted** (2026-12-14, by the owner) — F0 and F1 are BUILT on `develop`
  (`27f264be2`, #1463: the Kind in the catalogue); **F2 is BUILT** (the executor,
  `delonix pipeline run`; the cache by the owner's addendum of 2026-12-15 below); **F3 is
  BUILT** (the timer, `pipeline status`, `suspend`, `resume`; its gate measured in the F3
  addendum below); **F4a is BUILT** (the `scan` step and the recorded refusal — the first half
  of F4's gate, measured in the F4a addendum below); **F4b is BUILT** (building, `admit`,
  `publish by digest` and the append-only release record, which by the addendum of part seven
  ATTESTS rather than resolves); **F5 is BUILT** (`observe:`, and `observe.soak`); **F7 is BUILT**
  and its gate is MET on real workflows (`uses: docker://` and `pipeline import`, measured in
  parts twelve to fourteen below — 17 of this repository's own 41 CI jobs import and validate,
  and what does not fit is named). Only **F6** is left to build, and it stays gated on the egress
  spike of objection 4. F7 owes no code either: the **default runner image** in `mode: native` is
  a decision about whose image, and until it is made no workflow imports as WRITTEN (measured in
  part fourteen). All eleven decisions are
  answered: D1 to D6 and D10 decided by the owner as the design was written, and D7, D8, D9 and
  D11 confirmed by this Accept.
- **Date:** 2026-12-14
- **Deciders:** Walter Angolar (owner)
- **Relates to:**
  - ADR-0021. The pull reconciler this borrows its whole shape from — the source block, the
    `safety` policy, the timer-fired pass that runs once and exits. After D1, the
    `GitOpsSource` is also **the only thing that applies what a pipeline produces**.
  - ADR-0122. The build cache is already per step: a step runs on an overlay of the stage's
    read-only layers and its upper is the cache entry. A pipeline step reuses that verbatim;
    there is no second cache.
  - ADR-0123 and ADR-0127. By D2 a step is a `kind: Job`, so it inherits the Kubernetes
    translation those ADRs built rather than needing one of its own.
  - ADR-0120 D4. A new Kind must declare what a `Replace` destroys for good (`replace_loss`).
  - ADR-0056. The volatile overlay of ephemeral containers, which an ephemeral per-PR
    environment stands on.
  - ADR-0132. A pipeline that lives on one node dies with it; the failover work is where that
    is answered, not here.
  - ADR-0019 (stack revision history) and `docs/gitops.md`.

- **Number:** 0137, measured 2026-12-14 against every local and remote ref, every worktree, and
  the handoff drafts. The highest taken is 0136 (`adr-0136-appliances-de-software`, a handoff
  draft) and 0135 lives on a remote `origin/docs/adr-0135-*` branch; `main` shows only
  0125, which is the usual trap. **Remeasure before opening the PR** — neither 0135 nor
  0136 is merged and other sessions keep taking numbers.

## Context

Ten problems are named over and over by the people who run GitOps inside a confined cluster with
GitHub Actions or GitLab CI: the CI cannot reach the cluster and the cluster cannot reach the
Internet; secrets with no KMS to hold them; a mirrored registry and signature verification that
wants a network; two sources of truth once the CI commits back; a green pipeline that does not
mean a deployed change; drift that is not drift; a reconciler with cluster-wide rights that any
merge can steer; policy that only fails at runtime; a rollback that `git revert` cannot perform;
and the cost of operating the GitOps machinery itself.

Eight of the ten are not a missing tool. They are a missing **seam**. Nothing owns building,
admitting, applying and measuring convergence at the same time, so each of those four steps is
green in its own system and no one can answer "is this commit live".

### What already exists, measured against `main b9ab31691` (2026-12-14)

| Piece | Where | What it already does |
|---|---|---|
| `kind: GitOpsSource` | ADR-0021 | A repository, a ref and a path resolved to a commit; the commit's SSH signature verified against a `trustedKeysRef`; `safety` with `allow`, `prune`, `maximumDeletes`, `protectedResources` and `kinds`; passes fired by a `systemd` timer that run **one** pass and exit, nothing resident; `DX-1601` refuses a hand-run apply over the stack the passes own. |
| Per-step build cache | ADR-0122 | A step runs on an overlay of the stage's read-only layers; the upper is the cache entry. Neither a base nor a hit is copied. |
| `kind: Image` | `examples/artifact/image.yaml` | `pull` by reference or `build` from a Delonixfile, with `pullSecret` **named** as a `kind: Secret` and never carried in the manifest. |
| Admission and scanner | `crates/adapters/delonix-scanner/src/admission.rs` | Admission on `pull`, vulnerability scanning from local feeds, and the node's ceiling as `kind: RuntimePolicy` (`<root>/policy.json`), whose teardown is refused — only `delonix policy unset` takes it down. |
| `kind: Job` | `domain/kinds.rs` | A run-to-completion workload, lowered to one `Pod` with `restartPolicy: OnFailure`. |
| Secret projection | the `kind: Config` row of `domain/kinds.rs` | A `Job` reads a `Secret` through `envFrom`/`secretRef`, or as **files under `/run/secrets`** with `secretFiles`; injecting one key into one variable has no mapping and is refused by name. |
| `kind: Environment` | `domain/kinds.rs` | Where an application is deployed: a cluster, a kubeconfig and a namespace. Already the destination of a promotion. |
| `plan` / `drift` | the engine | Compare against the **record**, with no probe of the live node. This is the oracle a pipeline needs for "it converged". |
| The Kind table | `domain/kinds.rs` | One Kind is described in one place; adding one without answering every column does not compile. |

So the engine already knows how to **receive** desired state and how to **build** images with a
real cache. It has never known how to **produce** desired state, nor how to close the loop back
to whoever pressed merge.

### The gap in one sentence

A commit becomes an artefact in one system, the artefact becomes desired state by a human
copying a tag, and the desired state becomes reality in a third system — and no single thing can
be asked whether all three happened.

## The four objections this has to answer first

**1. A CI runner is the canonical daemon, and this engine is daemonless by design.**
GitHub's Actions Runner Controller long-polls `api.github.com` forever; the GitLab runner holds
a connection open. Either would break guardrail #1 outright. This ADR keeps the guardrail by
borrowing ADR-0021's shape exactly: a `systemd` timer (`delonix-pipeline-<ns>.<name>.timer`)
fires a pass, the pass runs one pipeline to completion and exits, and nothing stays resident
between runs. `observe:` waits **inside the run's own process**, bounded by
`safety.timeout`, not in a watcher that outlives it. The thing that would genuinely break the
guardrail — holding a socket open to a forge waiting to be given work — is what D3 refuses.

**2. This must not become a second apply path.**
The engine already refuses a hand-run apply over the stack the GitOps passes own (`DX-1601`). A
pipeline that applied would be the second writer on that stack and the refusal would have to be
relaxed — which would undo the one property that makes the arrangement safe. **D1 closes this**:
a pipeline writes a release record and proposes; the `GitOpsSource` pass applies. A pipeline
with nothing to propose to does not fall back to applying; it refuses to run, by name.

**3. No tenancy.**
`metadata.namespace` on a Pipeline is a name scope and the boundary for which `Secret` a step
may name. It is not a tenant: no per-pipeline quota, no licence, no billing, no owner field. A
pipeline's consumption reads on its `Job`'s cgroup leaf like any other workload, through the
surface that already exists, which owns no tenant model either.

**4. The forge status write is a new egress boundary, so F6 is gated on a GO/NO-GO spike.**
Today the node's outbound paths are the `git fetch` of a `GitOpsSource` (a shell-out) and the
registry pull. Writing a check to `api.github.com` or a commit status to a GitLab instance is a
third one, and the first that carries **a credential able to write to the forge**. Guardrail #5
requires a spike before a new privilege boundary. The spike answers: does the status write reuse
the egress discipline of the git fetch (a named `Secret`, nothing in the manifest, redacted in
logs); and what happens when it fails — it must **not** turn a green run red, because the run
already succeeded, and it must not be silent either (guardrail #6). Until that spike is GO, F6
does not start, and the state is read with `delonix pipeline status`.

## Decision

The decision numbers are the ones the owner has been answering by, kept from the design page so
that the trail is continuous. **All eleven are answered.** D1 to D6 and D10 were decided by the
owner as the design was written; D7, D8, D9 and D11 were answered at their recommendation and
confirmed by the Accept of 2026-12-14, which "What the Accept confirmed" at the end records.

### The Kind, in two modes

`kind: Pipeline` is one Kind with two modes, because the two deployments differ only in who owns
the trigger and whether anything is written back.

**`mode: attached`** — for a project hosted on GitHub or GitLab. The forge keeps what it is good
at: triggers in its UI, pull requests, review, approvals and the merge button. The engine
becomes the thing that **executes**, and the forge becomes a **client of the result**. The
direction is what closes problem 1: **the node polls the ref; the forge never enters.** No
registered runner, no webhook, no long-poll — the same polling a `GitOpsSource` already does,
over the same `interval`, and it works over a read-only mirror of the repository. The inverse
problem disappears rather than being solved: nothing on the forge needs to reach the cluster API,
because nothing on the forge applies.

**`mode: native`** — for a local project and for a site with no egress at all. The engine is the
whole CI. The trigger comes from a local repository (`file://` is already accepted by
`GitOpsSource`) or from `delonix pipeline run`. Steps, cache, artefacts, scanning, admission and
promotion all happen on the node. This is also the mode that runs on the machine of whoever is
writing the code, from the same file — which is what makes the pipeline testable before it is
pushed.

### The shape

```yaml
apiVersion: core.delonix.io/v1beta1
kind: Pipeline
metadata:
  name: web
  namespace: production
spec:
  mode: attached                 # attached | native

  source:                        # the GitOpsSource block, unchanged (ADR-0021)
    url: ssh://git@github.com/ngolacloud/web.git
    ref: refs/heads/main
    interval: 60s                # polling: ZERO inbound connections
    secretRef: web-deploy-key
    knownHostsRef: git-known-hosts
    signedCommitsRequired: true  # the commit is the authorisation control
    trustedKeysRef: web-signers

  forge:                         # mode: attached only; gated on the F6 spike
    kind: github                 # github | gitlab
    statusRef: forge-status-token
    checkName: delonix/pipeline
    reportSteps: true

  workspace:
    size: 8Gi                    # the run's ephemeral volume, removed at the end

  steps:
    - name: test
      image: ghcr.io/ngolacloud/rust-ci@sha256:ab12…
      run: cargo test --locked
      secretFiles: [ci-cargo-token]   # D5: files under /run/secrets, never env
      cache: [target/]                # the ADR-0122 cache, per step

    - name: build
      needs: [test]
      image:
        build: { tag: "web:${commit}", file: Delonixfile }
      produces: web@${digest}

    - name: scan
      needs: [build]
      scan: { image: web@${digest}, failOn: high }   # D6; a stale feed refuses

    - name: admit                # the REAL admission, before any apply
      needs: [scan]
      admit: { image: web@${digest}, against: RuntimePolicy/production }

    - name: publish
      needs: [admit]
      publish: { image: web@${digest}, to: 'registry.internal/ngolacloud/web:${commit}', by: digest }
      release: web               # digest + commit + provenance

  propose:                       # D1: the pipeline does not apply
    to: GitOpsSource/production
    as: release                  # D4: release by default, commit by opt-in

  observe:                       # the single end-to-end state
    gitopsSource: production
    until: plan-empty            # green ONLY when `plan` is empty
    timeout: 15m

  safety:                        # the GitOpsSource block, unchanged
    allow: [Create, Update]
    prune: false
    maximumDeletes: 0
    protectedResources: [Volume/*]
    timeout: 30m
    maxConcurrentRuns: 1

  retention:
    runs: 50
```

### D1 — The pipeline never applies (decided 2026-12-14)

A pipeline proposes to a `GitOpsSource` and nothing else. With no source to propose to it
**refuses to run**, with a named code, rather than falling back to applying on its own.

One writer per stack is the property that makes this "high criticality" instead of one more
runner holding credentials. Whoever merges remains the one who authorises, and `safety` remains
the ceiling over what a merge can cause.

Two consequences for the build:

- There is **no `apply` flag to implement**, anywhere. The whole surface of permissions such a
  flag would need does not get created.
- **`observe:` stops being optional.** If the pipeline never applies, then without `observe:` it
  has no way to know whether what it proposed came to exist. The phase that was "the one that
  pays for the Kind" becomes the one without which the Kind does not work, which is why F5 comes
  before F6.

### D2 — A step is a `kind: Job` (decided 2026-12-14)

A step lowers to a `kind: Job`, inheriting `restartPolicy: OnFailure`, the lowering to a `Pod`,
the namespace, and the Kubernetes translation of ADR-0123/0127 — rather than being a bare engine
container.

A step that was not a Kind would be the seventh list `domain/kinds.rs` exists in order not to
have. What the Pipeline keeps for itself is only the **order**: `needs` belongs to the graph,
never to the `Job`.

### D3 — The trigger is polling, and only polling (decided 2026-12-14)

A pass is fired by the timer. There is no webhook receiver, in either mode, and the forge is
never given a way in.

This protects guardrail #1 rather than expressing a preference: a receiver is a listening socket,
and a listening socket waiting to be handed work is precisely the resident process this engine
does not have. It is also what lets `mode: attached` work over a read-only mirror of the
repository and behind a firewall with no inbound rule at all.

Two costs, accepted knowingly:

- **Latency is bounded by `interval`.** A check appears on the forge up to one interval after the
  push. `GitOpsSource` already allows 15s at the low end, and `delonix pipeline run` fires a pass
  at once for whoever does not want to wait.
- **One ref is cheap; every branch is not.** Polling asks the remote about one ref. Watching
  every branch of a repository is a different query with a different cost, which is D11.

### D4 — A run proposes a release record, not a commit (decided 2026-12-14)

`propose.as: release` is the default; `commit` is an explicit opt-in. The commit back to the
configuration repository is where commit loops, polluted history and races between concurrent
pipelines come from, and none of that is worth paying by default.

The honest cost, which is part of the decision rather than a footnote: with `as: release`, **the
git tree no longer fully determines what is applied**. The manifest in the repository names a
release and the node's release record resolves it to a digest. Measured against the four
OpenGitOps principles that ADR-0021 holds this engine to, that weakens *versioned and immutable*
unless it is guarded. Three guards, which the decision includes:

1. A release record is append-only and named by digest. Nothing is mutated in place.
2. The pass **refuses an unpinned release reference**. There is no `latest`.
3. The resolved digest is written into the stack revision history (ADR-0019), so "what is live,
   and from which commit" stays answerable from the node alone.

Without those three, `as: release` trades a commit loop for an unanswerable question, which is
the worse of the two trades.

### D5 — Secrets reach a step as files (decided 2026-12-14)

A step names its secrets in `secretFiles` and they arrive as files under `/run/secrets`, with
the lifetime of the step. Asking for a secret in an environment variable is **refused by name**.
A variable leaks into logs, into `ps`, and into the environment of every child process.

With D2 beside it, this **costs no new code**: a `kind: Job` already reads a `Secret` through
`secretFiles` into exactly that path, and already refuses by name the injection of one key into
one variable. The Pipeline step declares `secretFiles` on the `Job` it lowers to, and that is
the whole mechanism.

### D6 — `scan` and `admit` fail the run, with `failOn: high` (decided 2026-12-14)

A finding at or above `high` fails the run. A gate that warns is not a gate, and a warning that
stops nothing is the silent failure guardrail #6 forbids.

**This decision is only safe if a stale feed cannot read as a clean scan**, and that is a
measured hazard in this project, not a hypothetical one: the `Debian:12/all.zip` feed has been
frozen since 2024-10 while the live one is `Debian/all.zip`, and a scan against the frozen feed
reported an image clean that was not. Under `failOn: high` that false negative stops being a bad
report and becomes **a green run that deploys**.

So feed freshness is part of the step's result, not an operational detail beside it: a feed older
than its threshold makes the `scan` step **refuse**, naming the feed and its age, rather than
reporting zero findings. *No findings* and *nothing to find with* must never render the same.

### D7 — A step's `Job` is visible, the run owns it, and the history is the Pipeline's own record

Four questions in one, and D2 is what makes them sharp: if a step is a real `kind: Job`, then a
five-step pipeline run fifty times would leave two hundred and fifty `Job` records behind.

**The step's `Job` record exists and is readable.** `get jobs` lists it, `describe` works on it,
its logs are reachable by the path that already exists. A step whose record cannot be read is a
silent step, which guardrail #6 forbids; and hiding it would make D2's justification false — a
`Job` that is not a `Job` is the seventh list again. It is named `<pipeline>-<run>-<step>` in
the Pipeline's namespace.

**The run removes its own `Job`s when it ends**, and a run killed in the middle leaves them for
the next pass of the same pipeline, which removes them before it starts: they carry that
pipeline's name and a run id that is not the current one, so the identification needs no
bookkeeping of its own. This deliberately does **not** route through the stack's `Action::Delete`.
`Delete` runs only with `prune: true`, and `prune` defaults to false — making step cleanup go
through it would force every pipeline to turn prune on, and that same switch then authorises
pruning real resources. Leftover containers from a crashed run are not worth that.

**The history is the Pipeline's own record, not a pile of `Job` records**:
`<root>/pipelines/<ns>.<name>/runs/<run-id>.json`, append-only, one file per run, each carrying
every step's name, image digest, exit code, duration and cache hit or miss, with the log beside
it. `retention.runs` trims the oldest, and the log is trimmed with its run — a run record whose
log is gone is half a record.

Retention counts **runs, not days**, because a count is bounded on disk and a duration is not: a
busy pipeline and an idle one differ by orders of magnitude under the same number of days.

**`replace_loss: ReplaceLoss::Always("the run history")`** — and the refusal then reads «does not
authorise destroying the run history», which is the enum's own shape. **The step cache is not in
that text**, correcting an earlier draft of this ADR: an ADR-0122 cache entry is content-addressed
and shared by whatever builds the same step, so it is not this Pipeline's to lose. A `Replace`
therefore costs the history and nothing else, and the next run is as fast as the last.

### D8 — A step image must be a digest in `attached`, a tag is tolerated in `native`

Reproducibility where it counts, convenience where nothing breaks. The consequence lands in F7
and is consistent with it: importing a workflow whose steps say `uses: actions/checkout@v4`
refuses in `mode: attached`, because a tag is not a digest, and that refusal joins the named list
rather than being resolved silently.

### D9 — Container actions in v1; JavaScript actions are not built

JavaScript actions cost node in the step image and a mirror of vendored actions, and neither is
payable in a confined site. They are built when somebody asks by name, not before.

### D10 — The Kind keeps the name `Pipeline` (decided 2026-12-14)

`domain/kinds.rs` refused `Deployment` as a Kind name because "Kubernetes owns that word, and
this engine already accepts a k8s `Deployment` verbatim in `kube play`, so the same noun would
mean two different things in the same CLI". That argument does not reach `Pipeline`: the
collision is with other products (Tekton, GitLab, Argo), none of whose documents this CLI ever
loads. `Workflow` collides with Argo and `Build` is too narrow.

Written down deliberately, so that the next naming review does not reopen it from nothing.

### D11 — A Pipeline watches one ref in v1, not a pattern

Per-PR environments need `refs/pull/*/head` on GitHub or `refs/merge-requests/*/head` on GitLab:
a different query, a different cost against the forge, and a different answer to "how many passes
is this". One ref keeps D3's cost bounded and measured. The pattern arrives when per-PR
environments are actually built, which keeps problem 10 honestly partial in the meantime rather
than promised.

### The row in the Kind table

| Column | Value | Why |
|---|---|---|
| `kind` | `"Pipeline"` | D10. |
| `plural` | `"pipelines"` | — |
| `short` | `&[]` | The module keeps shortnames sparse, and `pl` collides with `Pod` and `NetworkPolicy`. |
| `api_version` | `core.delonix.io/v1beta1` | The same as `GitOpsSource`, whose shape it borrows. |
| `in_stack` | `true` | Applied **after** `Secret` and `RuntimePolicy` and **before** `GitOpsSource`: a pipeline whose token and ceiling are not yet in place applies green and fails on its first run. |
| `stack_group` | `"pipelines"` | This column governs the expansion, the schema, the unknown-field warning and the generated docs. Without it the Kind cannot be written inside a `kind: Stack`. |
| `converges` | `true` | Changing `steps` or `interval` re-arms the timer; it is not "ensure present". |
| `teardown` | `true` | Removes the timer and the record. What happens to the run history is D7. |
| `namespaced` | yes | As on `GitOpsSource`: the namespace bounds which `Secret` a step may name. |
| `presence` | a record | `<root>/pipelines/<ns>.<name>`, read back by `get` and `describe`. |
| `replace_loss` | `Always("the run history")` | Required by ADR-0120 D4. The step cache is deliberately NOT in the text: an ADR-0122 entry is content-addressed and shared, so it is not this Kind's to lose (D7). |

A Kind that is missing from the `hot_fields` table becomes create-only **in silence** — the
defect `kind: Node` had, which the parity test could not see. The row above is not complete
until `hot_fields` has its entry.

### Running GitHub Actions images, honestly

**No compatibility with Actions is promised.** The Actions runtime is a moving target: node
runtimes that change major version, the `@actions/toolkit`, composite actions, the expression
language, the `GITHUB_*` context, service containers, matrices, reusable workflows, and a `uses:`
that resolves against the marketplace — which needs the egress that a confined site does not
have. Saying "it runs your workflow" and then breaking on `actions/cache` is worse than saying
nothing.

What is built instead is a **step type**, not a workflow engine:

- **Container actions.** `uses: docker://ghcr.io/org/linter@sha256:…` with `with:` runs honouring
  the contract those actions actually depend on: `GITHUB_WORKSPACE` mounted on the run's
  workspace; `GITHUB_OUTPUT`, `GITHUB_ENV` and `GITHUB_STEP_SUMMARY` as files; each `with` entry
  as `INPUT_<NAME>`; and the workflow commands on stdout parsed. None of this is emulation — it
  is a container with the right variables, and a container action is already a plain OCI image.
- **The runner image as the default step image** in `mode: native`, so a local pipeline resembles
  the hosted one without pretending to be it.
- **`delonix pipeline import .github/workflows/ci.yml`** emits a `kind: Pipeline` and **refuses,
  naming each one**, every construct it cannot honour: JavaScript `uses:`, `strategy.matrix`,
  `services:`, reusable workflows, expressions with functions. That refusal list is the honest
  product: it tells someone in ten seconds whether their workflow fits. Silently dropping any of
  them would break guardrail #6.

JavaScript actions are viable later — they need node in the step image and a mirror of vendored
actions — and that is D9, not v1.

## What this does not do

- **Database migrations.** A release reverts a digest; it does not revert a schema. Out of scope
  deliberately; the most this gives is a declared `migrate` step with a guard.
- **Public DNS and TLS** for an ephemeral per-PR environment. Those stay in the deploy repo.
- **Parity with the Actions marketplace.** It will never be reached, and promising it is the
  mistake.
- **Surviving the loss of the node.** A pipeline that lives on one node dies with it. ADR-0132.
- **Seeing a human's hand on the node.** `plan` compares against what was declared, so a change
  made with `kubectl` or by hand stays invisible to it. Problem 6 is reduced — a non-empty `plan`
  now fails a run instead of colouring a dashboard — not removed.
- **Removing the first human act with a secret.** Someone still puts the first key into the
  node's vault. What stops is having to repeat it.

## Phases, each with its gate

| Phase | What lands | Gate |
|---|---|---|
| **F0** | This ADR, with the six open decisions answered. | The README row and `adr_status_gate.py` agree; no code. |
| **F1** | The Kind with no execution: the row in the facts table, the `hot_fields` entry, the schema, the validator, `get pipelines`, `describe`, an example under `examples/`. | A Pipeline applies, is read back, and runs not one step. The parity test sees it as more than create-only, and `every_kind_with_a_teardown_has_answered_what_it_destroys` passes with the `Always` text of D7. |
| **F2** | The executor: the `needs` graph, the ephemeral workspace, `run:`, redacted logs, and the ADR-0122 cache reused per step. Each step lowers to a `Job` (D2) and secrets arrive by `secretFiles` (D5), so neither needs new code. | `delonix pipeline run` runs a three-step graph; a re-run with no change hits the cache on every step. |
| **F3** | The trigger: a `delonix-pipeline-<ns>.<name>.timer` firing a pass that runs once and exits, plus `pipeline status`, `suspend`, `resume`. One ref per pipeline (D3, D11). | No resident process and no listening socket between runs, measured, not assumed. |
| **F4** | The supply-chain steps: `image` (reusing `kind: Image`), `scan`, `admit`, `publish by digest`, and the append-only release record with its unpinned-reference refusal (D4). | A step whose image fails admission does not run and says which rule refused it; a scan against a feed past its threshold refuses instead of reporting zero (D6). |
| **F5** | `observe:` — the single end-to-end state. | A run is green only after the pass applied and that stack's `plan` is empty; a `plan` that stays non-empty turns the run red within `timeout` and names the resource. |
| **F6** | The forge: a check on GitHub, a commit status on GitLab, with a minimum-scope token. **Gated on the objection-4 spike.** | A failed status write does not change the run's result and is still reported. |
| **F7** | Actions compatibility: `uses: docker://` with the container-action contract, and `pipeline import` with its refusal list. | A real workflow imports, and every construct that does not fit is named rather than dropped. |

Each new CLI leaf (`pipeline run`, `status`, `suspend`, `resume`, `import`) needs its four records
in the documentation gates.

## The acceptance criterion

A commit pushed to a watched ref produces, with nobody at a keyboard and **no inbound connection
to the node**: an image admitted by the node's own policy, a release record naming its digest and
its commit, an applied stack whose `plan` is empty, and a status on the forge that says so. If
any one of those fails, the run is red and names which one, and the previous release is still
serving.

## What the Accept confirmed (2026-12-14)

Seven decisions were already the owner's (D1 to D6 and D10) and the Accept did not revisit them.
What it confirmed is the four that had been answered at their recommendation:

- **D7** — a step's `Job` is visible and named `<pipeline>-<run>-<step>`; the run removes its own,
  a crashed run's leftovers go to the next pass, cleanup does not borrow `Delete`/`prune`; the
  history is `<root>/pipelines/<ns>.<name>/runs/<run-id>.json`, append-only, trimmed by a count of
  runs; `replace_loss` is `Always("the run history")` and not the shared step cache.
- **D8** — a digest is required in `mode: attached`, a tag tolerated in `native`.
- **D9** — container actions in v1, JavaScript actions not built.
- **D11** — one ref in v1, a ref pattern only when per-PR environments are built.

F0 is this document and it is closed. **F1 may start**, with D7 fixing what the facts row's
`replace_loss` states — `Always("the run history")`, and not the shared step cache.

Two acts stay with the owner before any code is written, and neither is this document's to
perform: `allowLegacyEdits` in `.reversa/reversa-config.json` is `false`, so nothing can be
written outside the Reversa folders; and the work-in-progress ceiling already holds three
worktrees, so `gitflow start` refuses a fourth.

## Addendum 2026-12-15 — F2: the step cache is the ADR-0122 store, not its mechanism

Decided by the owner while F2 was being built, because two lines of this ADR could not both hold
as written. D2 makes a step a `kind: Job`, visible and named `<pipeline>-<run>-<step>` (D7). The
"What already exists" table and F2 say a step reuses the ADR-0122 cache **verbatim**: it runs on
an overlay of read-only layers and its upper becomes the entry. A `Job` lowers to a `Pod`, and the
lowers of a Pod container's overlay are written in `crates/adapters/delonix-oci/src/overlay.rs`:
stacking the earlier steps' entries under a Job's rootfs would need that crate, and it would also
carry a step's writes OUTSIDE `/workspace` (`~/.cargo`, `/tmp`, `/usr`) into the next step,
whatever image that one runs.

**The decision: a step stays a `Job`, and its cache entry is a copy of the workspace.** The
workspace is a host directory mounted at `/workspace` by `hostPath`. A step's key chains
`CACHE:pipeline-v1`, the image's local id (not its tag), the `run` text, the working directory,
the sorted names of its `secretFiles` (never their values) and the content hash of the workspace
as the step receives it. An entry lives in the same `build-cache` directory as the build's, is
published the same way (a temporary directory, a `committed` marker, one rename) and expires
through the same `system prune`; its format string keeps either kind from ever matching the
other's key. A hit skips the Job and puts the entry's workspace in place. The cost, accepted
knowingly: a copy of the workspace per step that runs and per hit, where the overlay would have
copied nothing.

What F2 built besides, each against its gate:

- `delonix pipeline run <name>` checks `source` out through the GitOpsSource's own fetch path
  (`gitops::fetch_source`, split from `checkout_source` by F3: pinned host keys, private `HOME`, size ceiling, signature check),
  runs the steps one after another in `needs` order, and records
  `<root>/pipelines/<ns>.<name>/runs/<run-id>.json` with each step's name, image, image id, exit
  code, duration and hit or miss, the redacted log beside it. `retention.runs` (default 50) trims
  the oldest, log with record.
- A step that fails fails the run, names itself, and every step that `needs` it is recorded as
  skipped. The generated Job writes `restartPolicy: Never`: the Job default `OnFailure` would turn
  a red test into a step retried until it passes.
- D1 at run time: a pipeline whose `propose.to` names no existing GitOpsSource refuses to run. A
  run that succeeds says it proposed nothing — the release record is F4.
- D7: the run removes its own Jobs; a run that died leaves them, and its workspace, for the next
  run of the same pipeline, which finds them by label and a run id that is not its own.
- `cache:` is honoured as the step's warm directories: copied into the workspace before a step
  that missed and saved after it succeeds, so a changed source still builds on a warm `target/`.
- `safety.timeout` stops a step at the run's deadline; `workspace.size` fails a step that leaves
  the workspace larger.

## Addendum 2026-12-15 — F3: the trigger, and its gate measured

**What landed.** Applying a Pipeline writes the record and then arms
`delonix-pipeline-<ns>.<name>.timer` beside a `Type=oneshot` service — the GitOpsSource's own
timer code, shared through `gitops::TimerOwner` rather than copied: `OnUnitInactiveSec` (one
interval after the previous pass ENDED, never overlapping), the same jitter, the same
`is-enabled`-AND-`is-active` oracle before `enable --now`. A fire runs
`delonix pipeline run <name> --namespace <ns> --if-moved`, which fetches the ref and exits at
once when the last recorded run already ran that commit: a run per push, not per interval, so
`retention.runs` is not filled with copies of one commit within the hour. A FAILED commit is not
retried by the timer either — it is reported, and `pipeline run` without the flag runs it again.
A suspended pipeline, a run already in progress and an unmoved ref each end a fire with exit 0 and
a line that says which; a hand `pipeline run` of a suspended pipeline is refused (DX-5000),
because exit 0 with nothing run would read as a green run. `suspend` is a marker beside the runs,
outside the spec, as `gitops suspend` is. `pipeline status` reads TIMER from systemd (enabled AND
active), never from the unit files. `delete pipeline`, `--prune`, `destroy` and a `Replace` remove
the timer before the record. `interval` joins the compared and hot fields, so changing it is an
`Update` that re-arms the timer.

**The gate, measured on 2026-12-15** against the user's real systemd, in an isolated
`DELONIX_ROOT` with a local repository and a 15 s interval:

- The first fire ran the commit (one step, a `kind: Job`), the next fire logged «still at
  4daab72b9cea, which run ecad8a3f already ran (succeeded) — nothing to do» and exited in 0.9 s;
  a new commit was picked up and run by the next fire, 9 s after it was made.
- **Between two fires, sampled six times over 24 s:** the service `inactive (dead)` with
  `MainPID=0` and its cgroup gone; 0 processes on the host carrying the pipeline's
  `DELONIX_ROOT`; of the 52 processes holding a listening socket on the host, 0 belong to it. The
  five listeners matching `delonix` were all the main root's `delonix-boot-*` units, started a day
  earlier.
- Changing `interval` from 15s to 30s was planned as an `Update`, applied with rc=0, systemd read
  `OnUnitInactiveSec=30s`, and the next `plan` was empty (`--detailed-exitcode` 0). `delete
  pipeline` and `stack destroy` each left 0 units and 0 timers.

**Three defects found while measuring, closed in the same change**, each one a pipeline that
applied green and then failed — before F3 when asked, after F3 at EVERY fire:

- `stack apply` of an edited Pipeline failed with «Pipeline/web: no live update path» (rc=1, on
  `063f61756`) after the record had been rewritten: the Kind was hot and had no converge arm.
- `source.path: .` — the example's own value — passed apply and failed every run with DX-1601.
  The GitOpsSource's path check now runs at apply, and the example writes no `path` (the
  repository root, as in a GitOpsSource).
- `propose.to: web` passed apply and failed every run (D1 wants `GitOpsSource/<name>`). The FORM
  is now checked at apply; whether that source exists stays the run's question, because the
  GitOpsSource is applied in a later layer of the same stack.

**What stays open, named.** A Pipeline has no equivalent of `sync.automated: false`: its trigger IS
the timer (D3), so on a node with no systemd manager its apply is refused with that reason. A switch
that registers a pipeline without a timer is a spec change and the owner's to decide. The pod
network of a step leaves an empty `/tmp/delonix-net-<uid>-<id>/` directory behind it — no socket,
no process; it predates this ADR.

## Addendum 2026-12-16 — F4a: the `scan` step, and a refusal that is recorded

F4 is two slices. **F4a** is the half of the gate that needs no new artefact: the `scan` step of
D6, and a step whose image fails admission not running and saying which rule refused it. **F4b**
is the rest — `image: {build}`, `admit`, `publish by digest` and the append-only release record
with its unpinned-reference refusal (D4) — and waits on one question for the owner: how a
manifest names a release, and what the pass refuses as «not pinned».

**The step.** `scan: { image, failOn }` (`failOn` defaults to `high`, D6) judges an image
against this node's advisories and runs nothing, so `image`, `run`, `cache` and `secretFiles`
beside it are refused at apply by name, as is a `failOn` the scanner does not know and, in
`mode: attached`, a tag (D8). The judgement fails the step, BEFORE the findings are read, on
every database that could not have found one: the embedded placeholder; an image with no
package inventory; a coverage gap (nothing for the image's release, a frozen feed, a frozen
export); and a feed synced more than `FEED_STALE_AFTER_DAYS` (14) ago, or with no sync time.
The threshold is the one the `image scan` report already warned at, now a single constant both
read. Vulnerabilities are counted as the report counts them — one CVE in `musl` and
`musl-utils` is one, not two (the first live run said «2 findings» against the report's «1
vulnerability», and was corrected). A scan is never cached: the same image judged against
tomorrow's feed is a different answer.

**The refusal.** A step whose image the pull's admission refuses (`Invalid`) or whose container
this node's RuntimePolicy refuses (`PermissionDenied`, DX-7802) is now a Failed step with the
refusal as its reason; what needs it is skipped and the run is recorded. Before, the error
propagated out of the executor and the run left no record, so with F3's `--if-moved` the next
fire ran the same refused commit again, every interval. Any other error — a registry that does
not answer, a full disk — still ends the run unrecorded, on purpose: that is the moment's
failure, not the commit's, and the next fire retries it. A recorded failure is not retried by
the timer (F3), which is right for a refusal and would be wrong for a timeout.

**The gate, measured on 2026-12-16** in an isolated `DELONIX_ROOT`, a native pipeline
`scan → test`, the user's real systemd:

- With no feed synced, the timer's own first fire: `scan` failed with «the advisories database
  is the embedded placeholder, not a synced feed — it cannot find anything in this image»,
  naming the feed to sync; `test` was skipped; the run was recorded; the unit exited 1.
- With the main root's feed copied in (synced 6 days before; Alpine and Debian): `alpine:3.20`
  failed at `failOn: high` with «1 vulnerability(ies), the worst high» — the same
  CVE-2026-107891 (musl, High 8.1) `delonix image scan alpine:3.20` reports. With
  `failOn: critical` the step passed and `test` ran, exit 0.
- The same feed with its sync time moved 30 days back, at `failOn: critical` — which otherwise
  passes: «the advisories feed was synced 30 days ago, past the 14-day threshold», rc=1.
- A RuntimePolicy with `denyLatestTag` and a step on `alpine:latest`: «refused before it ran:
  permission denied: refused by this node's runtime policy (<root>/policy.json): image
  'alpine:latest': this node's runtime policy refuses `:latest`…»; the step after it skipped;
  the record reads `scan succeeded`, `test succeeded (cache hit)`, `latest failed`,
  `after skipped`; `pipeline status` shows the run as failed; 0 containers left.

## Addendum 2026-12-16 — the two closed enums of the spec, refused rather than stored

Found while reading F4b's own surface: **D4 names two values and the parser accepted any
string.** `propose.as` is a free `String` with `release` as its serde default, so a manifest
saying `as: comit` parsed, passed every check, and reached a stored record. It then read back as
neither of the two things the author could have meant — and, worse, the phase that consumes it
would have taken the default and proposed a *release* to someone who had written the word
«commit». That is the silent divergence guardrail #6 forbids, in the one field whose whole
purpose is to say what a run proposes.

`forge.kind` had the same hole, one phase earlier than it is read: the ADR says `github` or
`gitlab`, the struct said `String`. `kind: githb` is stored today and consumed by F6, so the
defect would surface as a pipeline that writes its status nowhere, on the day F6 lands, in a
manifest that was accepted months before.

Both are now closed sets — `PROPOSE_AS_CHOICES` and `FORGE_KIND_CHOICES` — refused by name in
`validate`, before the document reaches a record, with the offending value in the message (a
sentence that only lists the good names leaves the author hunting for which field was wrong).

The refusal is published as well as enforced: both fields carry a `#[schemars(extend("enum" =
…))]` literal, so `docs/schema/v1/delonix.json` offers the same pair and an editor validating the
manifest gives the same answer as the engine, instead of calling the typo fine and leaving the
engine to be the only one that noticed. `the_published_schema_offers_the_same_propose_as_values_as_the_code`
is what keeps the literal and the constant from drifting — the same guard
`the_published_schema_offers_the_same_cni_values_as_the_code` provides for `cluster`'s `cni`,
added after exactly this defect cost an operator a DX-1701 on `cni: cilum`.

Measured on 2026-12-16: `cargo test -p delonix-bin -- cmd::pipeline` **24 passed, 0 failed** (21
before, 3 added); `examples/pipeline/pipeline.yaml`, which sets `kind: github` and `as: release`,
still validates (`stack validate: OK — 2 document(s)`); the regenerated schema differs only by
the two `enum` arrays and the two descriptions. This closes no phase of its own — it is the field
hygiene F4b builds on, and F4b (`building`, `admit`, `publish by digest`, the append-only release
record) is still to build.

## Addendum 2026-12-16 — F4b, first part: the `admit` step

### Why this and not F5

ADR-0143 placed F5 first, and building it showed that order is impossible. `pipeline_run.rs` says
so in the engine's own output: a successful run prints «nothing was proposed to {to}: **the release
record arrives with phase F4**». F5 waits until what a run proposed has been applied; a run
proposes nothing until F4b writes the release record, so F5 would be a wait on an event that cannot
occur.

Inside F4b the parts are ordered too. `release` names a digest that `publish by digest` produces
from what `image: {build}` built, so the record is last of the three, not first. **`admit` is the
one part with no such dependency**: it judges an image reference that already exists. So F4b starts
there.

ADR-0143's D5 is right about the property — a pipeline that proposes and cannot tell whether it
landed is not a GitOps pipeline — and wrong about the build order. The property arrives with F5;
F5 arrives after the release record.

### What `admit` is

`admit: { image, against }`, and the phase gate's sentence is the whole specification: «a step
whose image fails admission does not run and says which rule refused it».

It is judged by `policy::enforce`, the CLI's door onto `gate::decide` — **the single point
`delonix-node-api` and `delonix-cri` already share**. Reusing it rather than re-deriving the rules
is the entire value of the step. A pipeline that said «admitted» from its own copy of the rules and
was then refused at apply would be worse than having no step at all, because it would be a green
run that lied. This is the same reasoning D2 and D5 used to pay no new code: the Job, the secret
projection and now the admission are each borrowed whole.

Like `scan`, an `admit` step runs nothing, so `image`, `run`, `cache` and `secretFiles` beside it
are refused by name. A step may be a `scan` or an `admit` and not both: two verdicts and one
`StepRecord` to report them in.

### A node with no policy FAILS the step

`enforce` is permissive when the node has no policy — «no policy = no ceiling» — and that is right
for a `container run`, which an operator typed. It is wrong here. A step whose entire purpose is to
say «this image passed admission» must not report success when **nothing judged it**. That is the
accepted-then-meaningless shape this engine keeps removing, and on this path it would be printed as
a pass and recorded as one.

### `against` names the Kind, not a choice — measured

The ADR's example writes `against: RuntimePolicy/production`, which reads as a selection. It is
not one, and the code says why: `cmd/stack.rs` calls `RuntimePolicy` «a node-wide singleton — the
document's name never selects among several, there is only ever `<root>/policy.json`», and
`SecurityPolicy` in `delonix-security` **carries no name field at all**.

So there is nothing for the name after the slash to select. Two honest options were available —
refuse `against` entirely, or pretend the name selects — and both are wrong. What is built instead:
the **Kind** is enforced (`against: NetworkPolicy/x` is refused, because its author expected a
judgement this does not make), the name is accepted and selects nothing, and the verdict line
prints **the path that judged**, which is the only truthful answer to «admitted against what?».

Recording the policy's name at apply, so `against` could select, is a real follow-up and is **not**
done here. It would change what `kind: RuntimePolicy` means on a node, which is more than a step
needs.

### `stack validate` sees these refusals

Written in this slice on purpose. ADR-0069's addendum of the same day closed the door through which
`validate` ran no spec validator at all, and explicitly left «Kinds whose validation lives inside
their apply» outside the probe. `kind: Pipeline` was one of them, so the three refusals above would
have been invisible from `validate` and visible only from `plan`.

Adding refusals that `validate` cannot see would be repeating the defect that addendum closed in
the same week. `pipeline::spec_problem` parses and runs the same `validate` the apply runs, and
`spec_problem_of` gains the `k::PIPELINE` arm. Measured: all three refusals now answer rc=1 from
**both** `stack validate` and `stack plan`, the valid document rc=0 from both, and the 49 manifests
under `examples/` stay clean.

### Measured

`cmd::pipeline` 26 passed (24 before). The published example gains the step, with its `needs`
rewired so a refused scan or admission skips what follows.

## Addendum 2026-12-16, part two — F4b: `image: { build: … }`

The second part of F4b, and the one the ADR's own phrasing already decided: «reusing `kind: Image`».

### Reusing means calling the same function

A build step calls `build::build_from_spec` — the function `image::apply` calls for a `kind: Image`
carrying a `build:` block. Not a copy of it, and not a second implementation with the same field
names. `noCache`, `platform` and `target` have exactly one meaning on this node, and a pipeline
cannot drift from the Kind without something failing to compile.

This is the same economy D2 and D5 relied on: the Job, the secret projection, the admission and now
the build are each borrowed whole, so F4b costs a wiring change rather than a subsystem.

### `image:` has two shapes, and that is one field

The ADR writes the build **nested** under `image:`:

```yaml
    - name: build
      image:
        build: { tag: "web:${commit}", file: Delonixfile }
```

Built as written, rather than as a sibling `build:` field. A step has one image, obtained one of two
ways; two sibling fields would have made «both at once» expressible and then needed a refusal for
the state they allowed.

**D8 reaches the reference and not the build.** `mode: attached` demands a digest because a tag can
move under a run. A build *produces* the digest, so there is nothing for the rule to pin — demanding
one of it would be demanding something that cannot exist until the step has run.

### `untagged` swallowed the error, and a test found it

The enum was first derived with `#[serde(untagged)]`, which is the obvious way to accept a string
or a mapping. The test for an unknown key inside `build:` is what showed the cost:

```
build: { tag: 'x', fil: D }
  → data did not match any variant of untagged enum StepImage
```

serde tries each variant, **discards each variant's error**, and reports only that nothing matched.
An author who typed `fil` is told about an enum they never wrote and never learns which key is
wrong — the accepted-then-unexplained shape, wearing a different hat.

`Deserialize` is therefore written by hand: a string is a reference, anything else is the build
block, and the build block's **own** error reaches the author. Measured after the change:

```
unknown field `fil`, expected one of `tag`, `file`, `context`, `buildArgs`, `noCache`, `platform`, `target`
```

`#[serde(untagged)]` stays on the type for serializing and for the published schema, where it
becomes an `anyOf` — the honest description of a field with two shapes.

### A build cannot reach outside the workspace

`context` and `file` are joined onto the run's ephemeral workspace and never used as given. An
absolute `context`, or one climbing out with `..`, would build from something **the checked-out
source does not contain** — a supply-chain hole dressed as a convenience, on the one path in this
engine whose output is meant to be proposed and applied.

Refused at `validate` by name, and the join in `build_step` is the second half of the same rule,
where a spec that reached the store before the rule existed cannot bypass it.

### `${commit}` is substituted; everything else is refused by name

`${commit}` is the only placeholder this engine substitutes. `${digest}` appears in the example
above beside `produces:`, and **neither is built** — both belong to `publish by digest`.

They are refused by name rather than left to fail later, and the reason is the error an author would
otherwise get: an unsubstituted `${digest}` reaches the image resolver as a literal and comes back
as «no such image `web@${digest}`» — an error about a registry lookup, for someone whose actual
mistake was using a feature that has not arrived. The refusal names the placeholder, the field it is
in, and the ones the engine does know.

### Measured

`cmd::pipeline` 29 passed (26 before, 3 added). The 49 manifests under `examples/` stay clean. The
published example's `build` step, which used to run `./scripts/build.sh` under alpine, **becomes**
the image build rather than gaining a second step beside it, with the graph reordered to
test → build → scan → admit.

### What remains of F4b

`publish by digest`, the append-only release record, and `produces:` with `${digest}`. Then F5.

## Addendum 2026-12-16, part three — F4b: `publish by digest`

A step can now put an image in a registry and report the digest the registry stored it under:

```yaml
- name: publish
  needs: [admit]
  publish:
    image: 'web:abc1234'
    to: 'registry.internal/ngolacloud/web:${commit}'
    by: digest
```

The push is `registry::push_to_registry`, the function `delonix image push` calls — credentials
from `delonix login`, blob mounting, the OCI manifest twin and all. A second upload path would be a
second set of answers to «which manifest shape does this registry get», and that question has
already cost this engine one measured incompatibility (GAP-OCI-IMG-1, `podman`/`skopeo` rejecting a
Docker v2s2 manifest carrying OCI layer types).

### The step names its own image

`publish.image` is required, as `scan.image` and `admit.image` are, and is **not** taken from the
step this one `needs`. The example in this ADR omits it because the step before it happens to build
the image, but «the image of the step I need» is a coupling that cannot be read off the step, and a
step with two `needs` would have made it undefined.

### `to` must carry a reference — the example in this ADR did not

Measured, and it corrects this ADR's own example: `registry::parse_reference` resolves a target
with no reference to **`latest`**. So `to: registry.internal/ngolacloud/web`, exactly as written at
the top of this document, would publish every run of every commit over one moving tag — the mutable
reference D4 spends three guards avoiding, introduced by the step whose job is to make the artefact
pinnable.

A bare repository is therefore **refused by name**, and the refusal shows the reference to write
(`'<to>:${commit}'`). The engine knows which tag the author meant no better than the author does,
so it asks instead of choosing. The example above is corrected to carry `:${commit}`.

### `by` names the identifier, not whether a tag is written

A registry publishes under a reference or it does not publish; `to` carries that reference, so `by`
cannot be read as «write no tag». What it names is **which identifier the run records**, and
`digest` is the only answer: a tag can move under a release, which is what D4 guard 1 exists to
prevent. `by: tag` is refused by name rather than accepted and then contradicted by the record, and
`digest` is published in the schema as an `enum` of one — safe to publish because `validate`
already refuses everything else, proven by the refusal and not by the comment.

### The record carries the manifest digest, which is not the image id

`StepRecord` gains `published`. It is **not** `image_id`: the id is the config digest, which
identifies the image to this node, and `push_to_registry` builds the OCI manifest at push time
(`to_oci_manifest` keeps the same blobs, so «the image id is unchanged; only the manifest digest
differs»). They are different strings, and a release record naming the id would name something no
registry can serve. The field is `#[serde(default)]`, so run records written before this slice
still load.

`${digest}` stays refused by name. It gets a meaning when the release record arrives, which is the
thing that needs it; substituting it now would mean inventing a consumer to justify the producer.

### Measured

`cmd::pipeline` 21 passed (19 before, 2 added); the whole `delonix` suite green. Each of the five
refusals — a bare `to`, `by: tag`, `run:` beside `publish:`, a second verdict in one step, and
`${digest}` in `publish.to` — answers rc=1 from **both** `stack validate` and `stack plan`, and the
valid document rc=0 from both. The 37 delonix manifests under `examples/` stay clean, the published
native example gains the step, and five message pairs were added to `pt.po`.

One defect found while writing, by the test that asserts on the sentence an author reads: the
refusal printed `${{commit}}`. `po::tf` substitutes `{key}` from its pairs and is not a format
macro, so braces doubled for Rust's sake survive into the message. The example is now passed as a
parameter. A test asserting only that the refusal *happened* would not have seen it.

### What remains of F4b

The append-only release record, and `produces:` with `${digest}`. Then F5.

## Addendum 2026-12-16, part four — F4b: the append-only release record (D4 guard 1)

A publish step can now carry `release:`, and a successful run records the digest it published:

```yaml
- name: publish
  needs: [admit]
  publish: { image: 'web:abc1234', to: 'registry.internal/apps/web:${commit}', by: digest }
  release: web
```

The record lands at `<root>/releases/<namespace>.<release>/<algorithm>-<hex>.json`. **The digest is
the file name**, which is what makes guard 1 structural rather than a promise: a release is not a
row that moves, it is a set of artefacts each named by what it is. There is no `current` file and no
symlink, because there is nothing a later run could repoint without mutating the answer to «what was
released».

### A rerun of the same artefact changes nothing

`append` writes only when the file is absent, and otherwise hands back the record already there so
the caller can say which run released it. That is what append-only has to mean here: two runs of one
commit, or two commits that build reproducibly to the same bytes, are **the same artefact**, and the
release of it happened the first time. Overwriting would mutate in place; refusing would fail a
rerun that did nothing wrong. The run prints `already released: web@sha256:… (run …)` rather than
claiming a proposal it did not make.

A file that does not parse is reported and **not** overwritten. Treating it as absent would
overwrite it, which is the one thing the store promises not to do.

### What the record carries, and why each field is in it

Guard 3 wants «what is live, and from which commit» answerable **from the node alone**. Reading one
file answers it without reaching the forge: the digest says what, `commit` with `source_url` and
`source_ref` say from where, and `pipeline`, `run_id` and `step` say which run of which pipeline put
it there. `image` keeps the reference as it was **published** — with `${commit}` already substituted
— and is informative only: the digest is what resolves, and a tag can move under it.

Ordering lives in `created_unix` inside each record, not in the directory. Nothing needs it to
resolve a reference, because guard 2 is that a release reference is pinned and «there is no
`latest`»; the field is there for an operator reading the history.

### `release:` only beside `publish:`

A release record is named by a digest, and only a publish step reports one. `release:` anywhere else
is **refused by name** — on a `run` step, a `scan` or an `admit` — because the author expected
something recorded that cannot be. The name is also checked against the segment rule, since it
becomes a path component, and the refusal names the field rather than surfacing later as an
invalid-name error from the store.

### Writing the record is the proposal

D1 says the pipeline never applies, and D4 says a run proposes a release record. Writing it **is**
the proposal, so the line a successful run used to print — «nothing was proposed to {to}: the release
record arrives with phase F4» — is replaced by what actually happened, and a run with no `release:`
anywhere now says it released nothing instead of blaming an unbuilt phase.

### What is NOT in this slice, and why

Guards 2 and 3 belong to the **consumer**, not the producer: resolving a pinned release reference at
apply, and writing the resolved digest into the stack revision history (ADR-0019). Nothing resolves
a release reference yet, so guard 2 has nothing to guard — shipping a refusal for an unpinned
reference now would be a check on a path no manifest can take. They arrive with the `GitOpsSource`
side, which is also where `produces:` with `${digest}` acquires a consumer.

### Measured

`cmd::pipeline` 35 passed (32 before, 3 added) and `delonix-state` gains 4 store tests. The
append-only property is proved by content and not by inspection: a second `append` of the same
digest leaves `run_id` at the first run, the listing stays at one entry, and a corrupted file is
still byte-identical after the call that refused it. `release:` beside a `run` step, a `scan` and an
`admit` each refuse by name, and five bad release names refuse with «is not a name». Seven message
pairs were added to `pt.po`.

### What remains of F4b

`produces:` with `${digest}`, which needs the consumer side. Then F5.

## Addendum 2026-12-16, part five — F5: `observe:`, the single end-to-end state

The `#[allow(dead_code)]` is off `ObserveSpec`: the phase that reads a block is the phase that
removes it, and this is that phase. After the steps and the release record, a run **waits** for the
`GitOpsSource` it proposed to:

```yaml
observe:
  gitopsSource: production
  until: plan-empty
  timeout: 15m
```

It **reads** the status that source records and never runs a pass of its own. A second writer on one
stack is what `DX-1601` exists to prevent, and a pipeline that reconciled the source it is watching
would be applying, which D1 forbids outright.

### The blocker was a defect, and it was in the status, not in F5

`Outcome::Synced` has always carried `changed` — the fact that distinguishes *applied* from *nothing
left to do* — and `reconcile` **threw it away**, keeping only `message`. `message` is
`po::t("applied")` or `po::t("in sync")`, and both are translated: under `pt` they read «aplicado»
and «em sincronia». So the only machine-readable account of whether a stack's plan was empty did not
exist, and anything matching on the sentence would have answered differently per locale.

`PassStatus` now carries `changed: Option<bool>`. `Some(false)` is «the plan was empty». `None` is
**unknown**, not `false`: a status written before the field says nothing about its plan, and a reader
must not take silence for «in sync» — «no findings» and «nothing to find with» never read the same.
A refused pass also stores `None`, because it applied nothing *and never reached a plan*, which are
two different facts.

### Three states, three answers

* A `synced` pass with `changed: Some(false)` that ran **after this run began** — the plan is empty
  and the run is green. A pass older than the run proves nothing about it.
* A pass that refused — the run is red carrying the pass's own sentence, which already names the
  resource.
* Nothing conclusive before the timeout — the run is red and says what the last pass was, with
  `changed: None` reported as «unknown (the pass predates the field)» and never as «empty».

### `gitopsSource` and `propose.to` name one source

`observe.gitopsSource` is a bare name and `propose.to` is `GitOpsSource/<name>`: the asymmetry is the
ADR's own, and it is kept because `propose.to` addresses a proposal to a Kind while `observe` names
a source to read. They must **resolve to the same source**, refused by name otherwise. A run that
observes one source while proposing to another goes green or red for reasons that have nothing to do
with it — the worst shape a status can take, because it is wrong while looking answered.

`until` is a closed set of one, published as an `enum`: `plan-empty` is the state the ADR's gate
names, and `until: applied` is a pipeline whose author meant a weaker definition of «landed».

### A second defect, found on the way in

`parse_interval` is shared, and its message named `spec.source.interval` **for every caller**. A
Pipeline's `safety.timeout: 5s` was therefore refused with the name of a field it does not have, and
coded `DX-1601`, «an invalid GitOpsSource» — a Kind it is not. The rule is shared and the field name
and the code are now the caller's: `parse_duration(value, field)` returns a plain invalid-argument
naming the field it was asked about, and `parse_interval` wraps it with `DX-1601` because a
GitOpsSource's own interval really is one. Measured on both sides.

### Measured

`cmd::pipeline` 38 passed (35 before, 3 added) plus one in `cmd::gitops`. The three outcomes are
tested without sleeping, by splitting `observe_until` out with the window already in seconds —
`parse_duration`'s floor is 15s, right for a real wait and far too long for a test of what the wait
*concludes*. Each refusal — a source that is not the one proposed to, `until: applied`, a timeout
under the floor, an unknown key in the block — answers rc=1 from **both** `stack validate` and
`stack plan`, and the valid document rc=0 from both. `observe.timeout '5s'` now reports `DX-1000` and
names `observe.timeout`, while a GitOpsSource's `interval: 5s` still reports `DX-1601` and names
`spec.source.interval`. Twelve message pairs were added or rewritten in `pt.po`.

### What remains

`produces:` with `${digest}`, and D4's guards 2 and 3 — resolving a pinned release reference at apply
and writing the digest into the stack revision history (ADR-0019). Both are the consumer side. Then
F6, which stays gated on the egress spike, and F7.

## Addendum 2026-12-16, part six — `delonix pipeline releases`, and a guard met on paper

D4 guard 3 says «what is live, and from which commit» must stay answerable **from the node alone**.
Measured after the release store landed: **nothing read it.** The only references to `ReleaseStore`
outside the module were the writer and its own tests, so the records held the answer and no operator
could ask for it. A guard whose data exists and cannot be read is met on paper.

```
$ delonix pipeline releases
NAMESPACE    RELEASE   DIGEST                COMMIT         PIPELINE         RUN       AGE
staging      api       sha256:cd34ef56ab12   f00dbabe1234   staging/api      r-00007   2 hours ago
production   web       sha256:ab12cd34ef56   abc1234def56   production/web   r-00001   3 days ago
```

It rides the existing `pipeline` verb group rather than opening a `delonix release` one: the records
belong to a pipeline's phase F4b and nothing else writes them, so a new group would be a surface
with one reader. `-o json` carries every field, including the whole digest, the published reference
and the source URL — the table shows the algorithm and enough hex to be recognised, because a script
reads the JSON.

### It says *released*, never *live*

A release record is **what was offered**. D1 keeps the pipeline from applying, so what is running is
whatever the `GitOpsSource` took, and `gitops status` is the verb that answers that. Printing
«live» here would claim the thing this ADR spent D1 refusing to do.

### Two smaller decisions

A name that matches nothing is a **named refusal**, not an empty table: an operator who asks about
`web` and is shown a bare header cannot tell «released nothing yet» from «misspelled it». And it is
not `NoSuchPipeline` — a release is not a pipeline, and that variant's own sentence («no such
pipeline …») would send them looking for the wrong thing.

### Measured

`cmd::pipeline` 39 passed (38 before, 1 added). The ordering is tested across releases and not only
within one, the provenance fields are asserted on the row rather than in the store, and the filters
are checked in all four combinations. `docs_cli_gate` resolves 2652 citations with the new verb
cited in the published example. The not-found path answers `DX-4000` and names the release.

## Addendum 2026-12-16, part seven — D4 no longer resolves: the record attests

**The owner decided (2026-12-16) to follow the market pattern**, and that changes what D4's first
sentence means. The decision, with the measurement behind it, is **ADR-0143 D7**; this addendum
records the consequence here, where the contradicted text lives.

D4 reads: "the manifest in the repository names a release and the node's release record resolves it
to a digest", and it names its own cost — "**the git tree no longer fully determines what is
applied**". Measured against the tools this engine is held to:

* **Flux** commits the resolved image reference **back to git**, and its automation credential needs
  write access for exactly that.
* **Kargo** builds a `Freight` whose name is a SHA-1 of a canonical representation of its artefacts
  — "a unique 'fingerprint' of the collection of artifacts" — and a promotion **writes those
  references into git**.
* **Argo CD** reads the plain pinned digest already in the repository.

**None of them resolves a release name on the node.** They pay the commit loop, with all of its
noise, precisely so the tree keeps determining the artefact. The cost D4 was prepared to pay is the
one the market refuses.

So, from this decision:

* A manifest carries a **pinned OCI reference and nothing else**. There is no `release://`, no
  `releaseRef`, no new field — and therefore no migration. D8 already requires a digest in
  `mode: attached`.
* `propose.as: release` means the run **records** the release; the promotion writes the digest. It
  does not mean the node looks a name up at apply.
* **Guard 2 becomes structural.** "The pass refuses an unpinned release reference. There is no
  `latest`" has no subject any more: there is no release reference to be unpinned. A check that
  cannot have a subject beats a check that always passes.
* **Guard 3 is unaffected and still owed**: the resolved digest written into the stack revision
  history (ADR-0019). `delonix pipeline releases` is its reading half, built in part six.
* The record keeps its whole value, because what was worth having was never the indirection — it was
  the **provenance**. A bare digest cannot answer «from which commit»; the record can.

What replaces the resolution is **attestation**: at apply, a digest with no release record is
accepted and recorded as unattested, and refused under policy. That adds an answer to «was this
built here, and by what» without adding a way to write a manifest.

### What remains, restated

`produces:` with `${digest}`; the attestation above; guard 3's write into the revision history; a
soak time before promotion (Kargo's `requiredSoakTime`, the cheapest remaining guard). Then F6, still
gated on the egress spike, and F7.

## Addendum 2026-12-16, part eight — the attestation, built

Part seven said what replaces D4's resolution. This is it, built: a pass asks its **own** release
store about every pinned digest the commit names, and records the answer whether or not it is yes.

### The question is asked without knowing the release

A manifest carries the digest and nothing else — that is the whole point of D7 — so the store needed
a lookup that takes only a digest. `ReleaseStore::find_by_digest` is that, and it is cheap for the
same reason guard 1 is simple: **the digest is the file name**, so the answer costs one read per
release rather than a parse of every record. It crosses namespaces, because a digest released under
`staging/api` is still attested when `production/web` applies it. A digest published under two names
is attested either way, and the sorted order of `releases()` decides which record answers, so the
answer never depends on directory order.

An **unreadable** record is skipped rather than failing the lookup. The alternative is the false
negative the image store's `(unreadable)` bug had (#1237): a node answering «never released» about
something it did release. There is a test for exactly that, with the corrupt record placed where the
sort reads it first.

### Only a pinned reference is a subject

A reference with no `@<algorithm>:<hex>` is **left alone** — not reported unattested. A tag names
something that can move, so no record could answer for it, and counting it would make «1 of 2
attested» mean something other than what it says. The workloads walked are the ones that PULL,
`Container` and `Pod`, each `Pod` member on its own.

### Where the question is asked, and why there

After the guards, before the plan. An unattested digest inside a commit that is going to be refused
for host access or an undeclared volume would be a **second complaint about something that was never
going to run**. The guards are also what make the documents here the ones that would be applied, so
the count means «what this commit would put on the node».

### `spec.safety.attestation`, and the default that changes nothing

`record` — apply it, write down what could and could not be attested. `require` — refuse the commit,
apply **nothing**, and name each digest with the document that carries it. Absent reads as `record`,
which is why the field changes no existing source's behaviour: before it, every pass applied every
pinned digest without asking anything.

`record` is the default rather than `require` because a node that has never run a pipeline attests
nothing, and a `require` default would refuse every commit on every node that pulls images built
elsewhere — which is most of them. An operator who wants the guard says so.

### Three states, not two

The status keeps them apart, because collapsing them is how a reader learns the wrong thing:

| the status says | it means |
| --- | --- |
| field absent | **not asked** — the pass was refused, or the status predates the field |
| empty list | asked, and **the commit named no pinned digest** |
| entries, some without a `release` | asked, and **those** are unattested |

`describe` reads it back as one line plus a line per unattested digest; `-o json` carries the
release, the commit, the pipeline and the run, which is the provenance D4 guard 3 wanted answerable
from the node alone.

### Measured

Proved live in an isolated `DELONIX_ROOT` with one release record planted and a commit naming two
pinned digests, one of them released here:

* under `require`, the pass **refuses at rc=1** with `DX-1602`, names `Container/api` and the digest
  it cannot attest, and does **not** name `Container/web`; the status reads `rejected` and carries
  **no** `attested` field, because nothing was applied;
* under `record`, the same commit passes the attestation and fails later at the pull (`DX-9401`),
  which proves the policy is not what refused it;
* `describe` renders «1 of 2 pinned digest(s) attested by a release record on this node» and the one
  unattested digest with the document that carries it;
* a status written **without** the field prints no `Images` line at all, and an **empty** list prints
  «no pinned digest».

`cmd::gitops::tests` 56 passed (49 before, 7 added) and `delonix-state` 62 (60 before, 2 added).
The schema publishes
`AttestationPolicy` as a closed set of `record` and `require`.

### What remains, restated again

`produces:` with `${digest}`; guard 3's write into the revision history; a soak time before promotion.
Then F6, still gated on the egress spike, and F7.

## Addendum 2026-12-16, part nine — guard 3, written into the revision history

D4 guard 3 wants «what is live, and from which commit» answerable **from the node alone**. Part six
built the reading half for releases and part eight built the attestation; what was still missing is
the half that makes the answer survive the next pass.

### Why the pass status was not enough

A `GitOpsSource`'s status holds **one** pass. The next reconcile overwrites it, so «when did that
digest arrive» had no answer the moment a second pass ran — and a second pass runs every interval.
The stack revision history (ADR-0019) is the record that already keeps one entry per apply, with
retention, so guard 3's write belongs there and nowhere new. No new state, which is what ADR-0019
asks of anything that wants to be a record.

### One type, in the foundation

`ImageAttestation` moved from the CLI into `delonix-model::records`, because two persisted records
now carry it: the pass status and the revision. Two copies of that shape would be two chances for the
two answers to disagree about the same digest. The move is also the only one the layer table allows
— `delonix-stack` is a context and may not reach the state adapter where `ReleaseRecord` lives, so
the shared shape has to sit in the foundation both can see.

### What a revision carries now

`commit` and `images`, both **omitted** from the JSON when there is nothing to say. A hand-run
`stack apply` has no commit and no pass, and its revision reads exactly like one written before these
fields existed — which is the point: «no pass» and «a pass that attested nothing» must not collapse
into the same record. A **failed** apply records them too, for the reason ADR-0019 already gives
about failures: after an incident the question is what the machine was asked to do, and «which commit
asked» is the first half of that.

The pass hands them over as a borrowed `Provenance`, not a copy. It already holds the commit it
resolved and the attestation it computed before planning; copying both to record them would be a
second place for them to drift.

### `stack history` gains one column

`COMMIT`, with the attested count folded into the same cell — `c9ddfdc3dc85 (1/2)`. The count rides
the commit rather than taking a column of its own because it is only ever asked about alongside it,
and an apply with no pinned digest says nothing instead of «0 of 0». A hand-run apply prints `-`.

The digests themselves stay out of the table and come out whole under `-o json`, for the reason the
error column already documents: one more column of 71-character references wrecks the table to carry
one cell.

### Measured

Proved live in the same isolated `DELONIX_ROOT` as part eight, with one release record planted:

```
$ delonix stack history --name gitops.default.prod
REV   WHEN                  RESULT                        COMMIT               …   CHANGES
1     2026-12-16 21:20:52   failed: registry error: …     c9ddfdc3dc85 (1/2)   …   2 create
```

* the revision of a pass carries the commit **and** `1/2` — one of the two pinned digests attested;
* `-o json` carries each digest with its release, the commit it was built from and the run that
  published it, and the unattested one with none of those;
* a hand-run `delonix apply` on the same node prints `-` in `COMMIT`, and its revision JSON carries
  neither key.

`delonix-stack`'s revision tests 7 passed (5 before, 2 added). One of the two asserts on the **bytes**
of the record rather than the parsed struct, because `skip_serializing_if` is the whole mechanism
keeping «no pass» and «nothing attested» apart and a parsed `None` cannot tell them apart.

A `cargo build` does **not** compile `#[cfg(test)]` call sites: the ninth argument broke one inside
`stack.rs`'s own tests and only `cargo clippy --all-targets` found it.

### What remains, restated again

`produces:` with `${digest}`, and a soak time before promotion. Then F6, still gated on the egress
spike, and F7.

## Addendum 2026-12-16, part ten — `produces:` with `${digest}`, and what it is NOT

The ADR's own example has had this in it since the beginning:

```yaml
    - name: build
      image: { build: { tag: "web:${commit}", file: Delonixfile } }
      produces: web@${digest}

    - name: scan
      needs: [build]
      scan: { image: web@${digest}, failOn: high }
```

Both lines were refused by name until now. This builds them.

### It is a reference, not a template

`${digest}` is **not substituted into text**, and that is a decision rather than an omission.
Measured: this node's image store resolves a tag or an id, and `web@sha256:<id>` is **neither** — the
`@` form a registry uses names a *manifest* digest, while a local build has produced a *config*
digest, and `ImageStore::resolve` strips `sha256:` only from the front of the whole string. A
textual substitution would therefore have produced a reference that cannot resolve, and the author
would have been told «no such image» about a feature that had in fact arrived.

So `<name>@${digest}` is one token: a **reference to a produced artefact**, which the engine resolves
in full to the identifier that does resolve. `produced_artefact` requires the whole text to be the
token — `web@${digest}:1` and `web:${digest}` are an author writing something else, and come back as
unsubstituted-placeholder refusals exactly as before.

`publish.to` is deliberately **not** exempt. It is a registry reference, not a local one, and an
artefact name says nothing about where the image should be pushed.

### Four rules, each refusing by name

1. **Only a build may produce.** A `scan`, an `admit`, a plain `run:` step and a step naming an image
   reference made no digest, so there is nothing for the name to stand for.
2. **The form is `<name>@${digest}`**, and the name must be one an image can be pushed under —
   lowercase, digits, `-`, `_`, `.`, `/`. A name that cannot become a repository is a name that
   cannot leave the node, and refusing it here is cheaper than refusing it at `publish`.
3. **One name, one artefact.** Two producing steps leave a later step unable to say which it meant.
4. **The producer must be in the transitive `needs`.** `needs` is the only thing that orders steps,
   so «produced somewhere in this pipeline» is not enough. Declaring the producer *later in the
   document* is fine — the order of the list is not the order of the run — and there is a test for
   that, because it is the case a reader expects to be refused and should not be.

### The check that was written and then removed

A fifth rule was written first: a step may not refer to its **own** artefact, because the digest does
not exist until the step has run. It cannot fire. `produces:` requires a build, and a build is
already refused beside `scan:`, `admit:`, `publish:` and an `image:` reference — the four fields a
reference can appear in. So the rule has no subject, and it was removed rather than kept as a check
that always passes, which is the rule D7 applied to guard 2. A test proves the shape cannot be
written, naming the refusals that already cover it, so the absence stays justified if those rules
move.

### A guard that named a feature as absent, and outlived it

Writing the ADR's own example and running it found this:

```
Pipeline 'web', step 'build': no run — a step runs a command (image + run) or judges
an image (scan); building, admit and publish arrive with phase F4b
```

A build-only step was refused at the run's preflight, by a sentence still announcing that building
«arrives with phase F4b» — three slices after it arrived. Building **is** a step's work, and running
what was just built is an option beside it. Fixed, and the sentence now lists what a step may do
instead of what the engine cannot yet do.

The lesson is general: **a guard that names a feature as absent has to be revisited by whoever makes
it present.** Nothing failed when `build:`, `admit:` and `publish:` landed, because no test ran the
ADR's own example end to end.

### Measured

Run live in an isolated `DELONIX_ROOT`, with the example above built from a real `Delonixfile`:

```
build:  built web:fd3adcd5803a… (148d68a8f112)
scan:   image=web@${digest}   image_id=sha256:148d68a8f112
```

The scan step's record keeps `web@${digest}` **as the author wrote it**, and ran on
`sha256:148d68a8f112` — the exact id the build produced. (It then failed on the embedded placeholder
advisory feed, which is D6's own known condition and not this slice's subject; a reference that had
not resolved would have failed earlier, with «no such image».)

The three refusals, live:

```
scan.image refers to the artefact 'web', which no step of this pipeline produces —
  a step that builds it writes `produces: web@${digest}`
scan.image refers to 'web', produced by step 'build', which this step does not need —
  add 'build' to its needs, or nothing orders the two
produces 'web@${digest}', but the step does not build an image —
  only a build makes a digest for a name to stand for
```

`cmd::pipeline` 45 passed (39 before, 6 added). One existing test changed meaning rather than
breaking: `an_unsubstituted_placeholder_is_refused_by_name` used `web@${digest}` as its example of a
refused placeholder, and that is now a legal reference — it was rewritten to use a **bare**
`${digest}` (whose name half is empty), a `:` instead of an `@`, and `publish.to`, which is the set
of shapes that are still not references.

### What remains, restated again

A soak time before promotion (Kargo's `requiredSoakTime`). Then F6, still gated on the egress spike,
and F7.

## Addendum 2026-12-16, part eleven — `observe.soak`, the cheapest remaining guard

ADR-0143 lists four things that protect production, in the order they actually work, and names the
second as **not built**: a soak time, Kargo's `requiredSoakTime` — "the minimum duration (following a
successful promotion), for which the requested `Freight` must have continuously occupied ('soaked
in') in an upstream `Stage`". This builds it.

### It attaches to `observe:`, and needs no new state

There is no promotion verb yet (that is D4 of ADR-0143, still a question for the owner), so the only
place a soak can attach is the thing that already waits: F5's `observe:`. Until now it went green on
the **first** pass with an empty plan. With `soak:` it keeps reading, and the plan must have been
empty **continuously** for that long.

Continuity is measured **by the observer itself**, in the run that is already polling. That matters,
because the alternative needs history the node does not keep: a `GitOpsSource`'s status holds ONE
pass, and a synced pass with an empty plan writes no stack revision at all (ADR-0019 stopped
spending a revision on an entirely `NoOp` apply). So there is nothing to ask «was it empty five
minutes ago?» — the observer has to watch. It is still a one-shot run, so guardrail 1 holds: no
resident process.

Anything that is not «synced with an empty plan» **restarts** the window. A soak that merely totalled
up empty moments would go green for a source that flapped, which is the opposite of what the word
means.

### Refused at apply, not at the run

`soak` must be shorter than `observe.timeout`, which bounds the whole wait — and when no timeout is
written, shorter than the 15m default. A soak at least as long as its window can never elapse inside
it: the run would wait out the entire timeout and then report that the plan was not empty, about a
plan that was empty the whole time. The refusal names **both** values, because «the soak must be
shorter» without them sends the author looking for the other one.

### Two failures, two sentences — and the second one was wrong twice

A run that ends without going green can fail for two different reasons, and one sentence for both
was a lie, caught twice:

1. **By a test.** A plan that was empty throughout, with a soak that had not elapsed, was told «did
   not reach an empty plan» — which sends the operator to look at a plan that was fine. It now reads
   «reached an empty plan but did not hold it for 20s within 60s».
2. **By running it.** With the first fix in, a run whose source had no pass at all since the run
   began was told «plan empty, soak 20s not met (empty for 0s at the end, restarted 0 time(s))» —
   three claims, of which the only true one was that nothing qualified. When no qualifying pass was
   ever seen the soak is **beside the point**, and naming it sends the reader to shorten a window
   that was never the obstacle. The soak is now named only when it is what failed.

The second one is the reason this addendum exists in the shape it does: the first fix was written
from a unit test and looked finished.

### A soak over a source with no timer says so

A soak measures that a state **persisted**. If the `GitOpsSource` has `sync.automated: false`,
nothing re-checks it, so what persisted is one observation rather than a reconciled state. The run
says that out loud instead of leaving the operator to work it out from a green result.

### Measured

Unit, without sleeping: a soak that cannot have elapsed is not green and says which of the two
failures it is; a soak of zero is the old behaviour byte for byte; and a soak set over a pass that
**predates** the run is not blamed for a run nothing qualified for.

Live, in an isolated `DELONIX_ROOT`, with a real build step and a real `GitOpsSource`:

```
corrida começa 22:41:22
reconcile       22:41:34      ← the qualifying pass
run rc=0        22:41:57      ← 23s later, with soak: 20s and a 5s poll
  gitops/default/production: plan empty at c6766693f883…
  gitops/default/production: it stayed empty for 20s
```

And the restart, with a change pushed into the middle of the window:

```
corrida começa 22:42:18
  [t+10s] an empty pass          → the window starts filling
  [t+20s] a pass WITH a change   → "the plan is no longer empty — the soak restarts"
  [t+26s] empty again            → the window starts again
run rc=0        22:43:08         ← 20s after the SECOND empty pass, not the first
```

Without the restart it would have gone green around `:48`. It went green at `:08` of the next
minute, which is what «continuously occupied» has to mean.

`cmd::pipeline::tests` 29 passed and `cmd::pipeline_run::tests` 19 (2 added each). The schema
publishes `observe.soak`.

### What remains, restated again

F6, still gated on the egress spike, and F7. Progressive delivery with automatic abort is ADR-0143's
third mitigation and an ADR of its own.

## Addendum — part twelve, F7's container action (2026-12-17)

`uses: docker://<reference>` runs, with `with:` inputs, honouring the contract those actions
actually depend on. This is the **step type** this ADR promised, not a workflow engine: nothing
here emulates Actions, and the parts that cannot be honoured are refused by name.

### `docker://` is the line, and it is drawn at apply

The scheme is the whole decision. It names an OCI image, which this engine already runs; anything
else names a JavaScript action, which needs a node runtime in the image and the marketplace egress
a confined site has not got. So `uses: actions/checkout@v4` is **refused, by name**, with the one
form the engine runs — the refusal list is the honest product, and silently dropping a `uses:`
would break guardrail #6.

With the scheme off, what is left is an ordinary step reference, so **D8 reaches it**: a digest in
`attached`, a tag tolerated in `native`.

### Three more refusals, each with a subject

- `with:` on a step with no `uses:` — inputs reaching something that reads none.
- `run:`, `image:`, `scan:`, `admit:` or `publish:` beside `uses:` — a container action **is** its
  image and runs its own entrypoint, so each of those is an author expecting something else.
- The preflight `no image` and `no run` guards no longer reach an action, which has neither by
  construction. It still makes a `kind: Job`, so the name rules stay on: skipping the whole step
  there would have exempted it from the pod-name length a Job actually has to satisfy.

### `command` is NOT set, and that is the feature

A Pod container's `command` overrides the image ENTRYPOINT. Setting the usual `/bin/sh -c` for an
action would have run an empty shell and exited 0 — a green step that did nothing, which is the
worst shape a result can take.

### The contract, and nothing invented beside it

`GITHUB_WORKSPACE` is the workspace mount. `GITHUB_OUTPUT`, `GITHUB_ENV` and
`GITHUB_STEP_SUMMARY` are **files**, created empty before the action starts, because an action
appends to them and `>> "$GITHUB_OUTPUT"` on a path whose directory does not exist is a shell
error its author never wrote. Each `with` entry arrives as `INPUT_<NAME>`.

A variable this engine cannot answer honestly — `GITHUB_TOKEN`, the event context — is **absent**
rather than empty, so an action reads "not set" instead of "set to nothing".

`INPUT_<NAME>` follows `@actions/core` exactly: `getInput` computes
`INPUT_${name.replace(/ /g, '_').toUpperCase()}`, so a SPACE becomes an underscore and a HYPHEN
does **not**. `with: { my-input: x }` therefore has to arrive as `INPUT_MY-INPUT`, which is not a
name a shell can export — it reaches the container through the Pod's `env`, which carries a name
and a value and asks nothing of the shell. Matching the toolkit is the point: an action calling
`getInput('my-input')` finds nothing under `INPUT_MY_INPUT`, and an input that silently did not
arrive is the accepted-then-ignored shape this engine keeps removing.

The three files live at `<workspace>/.delonix/action/<step>/`, inside the workspace so the step
needs one mount and the container sees them under `GITHUB_WORKSPACE` as the hosted runner does.
The engine reads them into the step's log and removes the whole `.delonix` directory **before** the
workspace is hashed for the next step or copied into the cache, so a later step's checkout is
byte-identical to the one it would have seen without the action. Measured: the step after an action
lists `.`, `..`, `README.md` and nothing else.

### Workflow commands: only what the engine can act on

`::add-mask::<value>` joins the step's own secrets. An action that computes a secret says so this
way, and a value it asked to have hidden that then appeared in the run's log would be a leak its
author had explicitly tried to prevent. `::error::`, `::warning::` and `::notice::` are surfaced,
because an action that reports a problem this way and exits 0 would otherwise leave a green step
with the problem buried. `::set-output` and `::set-env` are **not** honoured: there is no
expression language for a later step to read them with, GitHub deprecated both, and pretending
would be the emulation this ADR refuses. Their lines stay in the log as the action wrote them.

### A cache defect this slice found and closed, measured on the host

A container action has no `run:`, and the step cache key was `image + run + workdir + secretFiles +
workspace`. So two steps running the **same action image** over the same workspace keyed
identically, whatever their inputs. Measured, before the fix, with two pipelines whose only
difference was `with:`:

```
== step lint (cache hit) ==
path input=.
hyphen input=hyphen-value      ← from the OTHER pipeline's inputs
```

The second step declared no `my-input` at all and its log claimed one. `with:` is now part of the
key — a `BTreeMap`, so the order an author wrote them in is not an input — and the same pair now
reads:

```
== step lint (ran) ==
path input=docs
hyphen input=
```

### Measured

`clippy` 0/0. `cmd::pipeline` 54 (48 before, 6 added), `cmd::pipeline_run` 22 (19 before, 3 added).
`po_coverage_ratchet` ok after one rewritten pair and three new ones. `cli_context_lines`
182500 → 183000 (measured 182653). The schema publishes `StepSpec.uses` and `StepSpec.with`.

Live, on this host, with an action image whose entrypoint prints its inputs, masks a value, writes
a notice and appends to two of the three files:

```
== step lint (ran) ==
action running, workspace=/workspace
path input=.
hyphen input=hyphen-value
::add-mask::***
the token is ***
[notice] the action finished
== GITHUB_OUTPUT ==
sha=abc123
== GITHUB_STEP_SUMMARY ==
built by the action
```

The mask reached a value printed **after** the command, the record keeps `local/action:1` without
the scheme, and all four refusals answer rc=1 from `stack validate`, before any apply.

### What remains of F7

The **runner image as the default step image** in `mode: native` — the `no image` guard still says
it "arrives with phase F7", and it has not — and **`delonix pipeline import`** with its refusal
list. Both are their own slices; neither is blocked by anything in this one.

## Addendum — part thirteen, `delonix pipeline import` (2026-12-17)

F7's other half, and the one this ADR calls the honest product: "that refusal list … tells someone
in ten seconds whether their workflow fits. Silently dropping any of them would break guardrail #6."

```
delonix pipeline import .github/workflows/ci.yml \
  --source-url https://… --ref refs/heads/main --propose-to GitOpsSource/production
```

It reads ONE file, fetches nothing, applies nothing, and writes a `kind: Pipeline` to stdout.

### It builds the real struct, not YAML

The document is a `PipelineSpec` serialized. A hand-written emitter would be a second description
of the Pipeline schema and the two would drift, which is the failure `domain/kinds.rs` exists to
have removed — and the one this file would hit first, since every later phase adds a field.

**Measured, and it cost a wrong answer before it was fixed:** the `apiVersion` was a literal,
`ci.delonix.io/v1beta1`. It looked right, and the engine answered «unknown apiVersion 'ci.delonix.io/v1beta1'
(expected 'core.delonix.io/v1beta1' or 'delonix.io/v1')». An import that emits a document only the
importer believes in is worse than no importer. It now comes from the Kind table, so a Kind that
moves domain moves this with it.

### What it emits is pruned, and why that is not `skip_serializing_if`

`manifest::to_yaml` materializes every default on purpose — it shows what WOULD be applied,
`kubectl --dry-run` style — and that is the wrong shape for a document a person has to read,
adjust and own: sixty lines of `null` would bury the three that came from their workflow. So the
value is pruned here (null, empty sequence, empty mapping) rather than by changing the structs,
which are also what the published schema is generated from. An empty STRING is kept: `path: ''` is
a real answer to "which directory of the repository".

### The needs chain is the one thing the workflow was certain about

A workflow's steps are sequential. A Pipeline runs its steps in `needs` order and is free to order
the rest, so a flat list would lose that. Each step therefore `needs` the one before it, which
reproduces the sequence exactly and says so in the document.

### The refusal list, each naming its subject

Per job: a reusable workflow (`jobs.<id>.uses`), `strategy.matrix`, `services:`, no `container:`
at all, any key beside `container.image`, an expression in the image, and no steps. Several jobs in
one workflow is a **choice**, not a silent merge — they run on separate runners that share nothing
but artifacts, while a Pipeline's steps share ONE workspace — so it refuses with the ids and
`--job`.

Per step: `if:`, `env:` (D5), `continue-on-error`, a `uses:` that is not `docker://`, an expression
in `run:` or in any `with:` value, a `with:` value that is not a scalar, `working-directory`, both
`uses:` and `run:`, and neither.

`${{ … }}` is refused wherever it appears rather than passed through: passed through,
`${{ github.sha }}` reaches a shell that expands `$` into something, which is a wrong answer
dressed as a working one.

`continue-on-error` is refused and not ignored because ADR-0137 D1 makes the run's RESULT the whole
product — a step allowed to fail quietly is a green run that proposed on a broken build.

### The one thing it cannot do, and why it is a refusal and not a default

A job with `runs-on: ubuntu-latest` and no `container:` has no image this engine could use, and
**there is no default step image yet** — F7's third piece. Inventing one would mean naming a
third-party runner image, which is a new default egress and a name this repository does not
control, so it is refused with the line to add:

```
job 'a' runs on the hosted runner image — this engine has no default step image,
so write `container: { image: <reference> }` on the job and import it again
```

That message carried `{{ image: … }}` for one measurement, because `po::tf` substitutes `{key}`
from its pairs and is not a format macro — **the same mistake this ADR's part ten already
recorded**. The example is now a parameter.

### Measured

`clippy` 0/0. `cmd::pipeline_import` 7 tests. `po_coverage_ratchet` ok after 23 new pairs.
`make fmt-check gates gates-tools gate-tests` rc=0 (51). `arch_fitness` needed the new module's
Part D destination declared (`delonix-stack`, with the Kind whose document it writes);
`cli_context_lines` 183000 → 184000 (measured 183655).

Live, end to end on this host: a workflow with a `run:` step and a container action imported,
`stack validate` rc=0, applied, and **ran to success** —

```
== step show-the-checkout (ran) ==
.
..
README.md
== step the-container-action (ran) ==
action running, workspace=/workspace
path input=src
```

— which is this phase's gate: "a real workflow imports, and every construct that does not fit is
named rather than dropped." All sixteen refusals answer rc=1, each naming its job and, where it has
one, its step.

### What remains of F7

Only the **default runner image** in `mode: native`. It is a decision about which image, not code:
this repository publishes `delonix-vm-base`, `delonix-vm-appliances` and `delonix-vm-k8s`, all VM
images, and no OCI base a step could run in — so the default would have to name somebody else's
image. That is the owner's call, and the `no image` guard keeps saying so until it is made.

## Addendum — part fourteen, F7's gate measured against real workflows (2026-12-17)

F7's gate is «**a real workflow imports**, and every construct that does not fit is named rather
than dropped». Part thirteen proved the second half on a workflow written for the purpose. This
part measures the first half against workflows nobody wrote for it: the **eight under
`.github/workflows/` of this repository**, 41 jobs in all, imported one job at a time.

### What the first run said, and why it is the owner's question and not a defect

**0 of 41 imported.** Forty refused for one single reason and the forty-first for two:

```
error[DX-1000] invalid argument: job 'fmt' runs on the hosted runner image — this engine
has no default step image, so write `container: { image: <reference> }` on the job and
import it again (ADR-0137 F7)
```

That is the `no image` guard doing exactly what part thirteen said it would keep doing until the
owner names a default runner image. It is worth writing down what it costs: **a workflow as
written imports never**, because no workflow written for a hosted runner declares a `container:`
— the runner image is the thing the author did not have to think about. Whatever the owner
decides, this is the measurement behind the decision, not an argument for one answer.

### Behind that wall: one step, in 38 of 41 jobs

With `container: { image: docker.io/library/rust:1.90 }` injected into each job — the engine's
question answered for the sake of the measurement — **1 of 41 imported** and 38 of the remaining
40 refused at the same place:

```
uses 'actions/checkout@11d5960a326750d5838078e36cf38b85af677262' is not a container
action — this engine runs `uses: docker://<reference>` and nothing else; a JavaScript
action needs a node runtime in the image and the marketplace egress a confined site has
not got
```

Every sentence of that is true, and none of it is usable. `actions/checkout` is the most common
step in any real workflow and it is the one step a Pipeline needs **none** of: `source:` resolves
the repository and the ref to a commit and checks that commit out into the workspace *before the
first step runs*. The author is not missing a node runtime. They have a step that has already
happened.

So this slice gives it its own refusal, by what the step DOES rather than by what it is built in:

```
uses 'actions/checkout@11d5…' checks the source out, which a Pipeline has already done:
its source: block resolves the repository and the ref and checks that commit out before
the first step runs — delete the step (ADR-0137 F7)
```

It matches `actions/checkout` at any ref and ignoring case, because any workflow that passes its
own supply-chain gate pins the action **by digest** — a refusal that recognised only `@v4` would
have missed all 38 of these. Other JavaScript actions keep the general refusal, which is the
right answer for them: `actions/setup-node` really does need a node runtime. A test holds both
arms apart, so narrowing one cannot quietly swallow the other.

**It still refuses rather than drops.** Skipping the step silently was the other option and it is
the one this ADR forbids: the author would get a document that works for a reason they were never
told, and the next workflow construct to be «helpfully» dropped would have no principle standing
in its way. The owner can overturn that — the honest form of the overturn is «import drops
`actions/checkout` and says so in a line above the document», not silence.

### With both answered, the gate is met

`container:` declared and the checkout step deleted — the two edits the refusals themselves ask
for, both one line — **17 of the 41 real jobs import, and all 17 pass `stack validate` (rc=0)**:

| Workflow | Jobs that import |
|---|---|
| `ci.yml` | `fmt`, `lang`, `capability`, `cli-exec`, `folhas`, `po-coverage`, `template-vm`, `installer-split`, `arch`, `version`, `vm-image-defaults`, `actions-pinned`, `ci-coverage`, `script-tests`, `perf-probe`, `official-images` |
| `chaos.yml` | `userns` |

The 24 that still refuse name their reason, each with its job and step: 16 other JavaScript
actions (`./.github/actions/protoc`, `Swatinem/rust-cache`, `actions/download-artifact`), 3 `env:`
blocks (D5 — a value a step reads arrives as a file under `/run/secrets`), 3 Actions expressions,
1 `working-directory`, 1 `strategy.matrix`. Not one was dropped.

That is the gate: a real workflow imports, and what does not fit is named. **F7 is met.** What it
still owes is unchanged and is not code — the default runner image, measured above at its full
price: without it, zero real workflows import as written.

### What this does NOT claim

That the 17 would RUN. They import and validate; running them needs an image with this repo's
toolchain in it, which is the same unmade decision. Nothing here was applied, and no workflow
file in `.github/` was touched: every job was imported from a copy in the scratchpad.
