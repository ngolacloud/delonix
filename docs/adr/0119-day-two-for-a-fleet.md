# ADR-0119 — Day-2 operations are verbs, and they run over a declared set of hosts

**Status:** Proposed (2026-12-05). **D1 (`system upgrade`) is BUILT** (2026-12-31), with the
departures listed in D1. **D4 (`system support-bundle`) is BUILT** and
its pre-Accept measurement (item 3) is done — and it corrected three claims this
document made, listed in D4. D3 is deliberately carried as a decision for the
owner and is not to be built with the rest — see D3.
**Relates to:** ADR-0010 (the management API stays local — **not** reopened by
this ADR, see «What this ADR does not do»), ADR-0015 (an intermediate cgroup
level with an aggregate ceiling, tenancy-free), ADR-0041 (the node-local
contract), ADR-0101 (`kind: Node`: labels, taints, schedulability), ADR-0114
(the site is the unit of recovery — shares D2's fan-out).

## Context

Measured on `origin/develop` `a5122d2c7`, 2026-12-05.

**The hot upgrade is a runbook, not a verb.** `docs/operations/upgrade-rollback.md`
answers the question the NO-GO→GO plan called the number-one disqualifier, and it
answers it with measurements, not claims: a `cp` over a mapped ELF fails with
`ETXTBSY`; an atomic rename succeeds and the live container stays `Up` with the
same id; `exec`/`logs` from the new CLI over an old container work; the rootless
network control plane keeps the replaced binary until `net netns up` restarts it
in place, and warns once in the meantime. `scripts/e2e_upgrade_rollback.sh`
exists and asserts it.

And then it asks the operator to type:

```sh
install -m 0755 delonix-new /usr/local/bin/.delonix.new
mv -f /usr/local/bin/.delonix.new /usr/local/bin/delonix
delonix net netns up
```

`delonix system` has no `upgrade` subcommand (measured: the `SystemCmd` variants
are `Events Info Features Doctor Setup Resources Metrics Regulate Df Snapshot
Virt Prune Monitor Thermal Namespace Boot`). So the one procedure on this node
that must not be improvised is the one the engine does not perform. Runbooks rot
— this repository has a gate for exactly that class (`adr_status_gate.py` exists
because a status line lied for twelve days) — and a runbook has no test that
fails when it stops being true.

**Nothing fans out, except the bootstrap.** `delonix cluster kubeadm` already
reaches other hosts: `cmd/remote.rs` shells out to the host's own `ssh`/`scp`,
the same pattern this repository uses for `ip`/`nft`/`qemu-img`, and it prepares
hosts, runs `init`/`join` and installs a pod-network profile. So the engine
*does* act on several hosts from one invocation — for bootstrap only. For
upgrade, backup, restore, drain and verification, M06 in
`docs/roadmap/13-improvements-traceability.md` is `BLOCKED`: `node add`/`cordon`/
`drain` do not exist, ADR-0010 is `Rejected`, and the stated condition for
reopening is **a successor ADR naming the concrete consumer, never a command**.

This is that successor ADR, and the consumer it names is below.

**The policy ceiling is one per node.** `cmd/policy.rs` says it in its own
doc-comment: «the file is a node-wide singleton, not owned content», and
`<root>/policy.json` is the single path. `kind: RuntimePolicy` raises or tightens
it declaratively and `delonix policy unset` is the only verb that removes it.
There is therefore no way to give one `metadata.namespace` a different ceiling
from another on the same node, although namespaces are a real isolation
dimension here (ADR-0011 for DNS, ADR-0022 for the network Kinds, and the
per-namespace nftables sets the dataplane already maintains).

**There is no bundle to hand to someone who has to help.** `system info`,
`system doctor [--strict]`, `system events`, `system metrics`, `dashboard --once`
and `provider ls` each answer a slice, and an operator reporting a problem is
asked to run them one at a time and paste the output. `delonix system` has no
verb that collects them. For a project with one maintainer, the cost of that is
measured in round-trips per issue.

### What the industry does

- **Upgrade as a verb:** `rpm-ostree upgrade`/`rollback`, Talos'
  `talosctl upgrade` (which reboots into the new version and rolls back on a
  failed health check), k3s' `system-upgrade-controller`. Docker and Podman have
  none: upgrading them is the package manager's job, and restarting the daemon
  is the disruption. Delonix has no daemon to restart — which is precisely why
  its upgrade can be a verb with a guarantee, and is the structural advantage
  the runbook already measured and nothing exposes.
- **Fan-out:** Ansible, `kubeadm upgrade` node by node, Talos' `talosctl --nodes`.
  All of them are client-side over SSH or an API, and all of them take an
  inventory as input. None of them need an agent the tool itself installed.
- **Support bundles:** `sosreport`, `kubectl cluster-info dump`,
  `talosctl support`, `omnictl support`, Velero's `debug`. Every serious
  on-prem product has one, and every one of them redacts.

### What this ADR does not do

It does not reopen ADR-0010. Nothing here listens, nothing resident is added,
and no engine-side API becomes remote. The fan-out in D2 is **the operator's own
CLI process** opening `ssh` to hosts the operator declared — the identical
mechanism, in the identical file, that `cluster kubeadm` has used since before
ADR-0010 was written. If that mechanism were remoteness, ADR-0010 would already
have forbidden `cluster kubeadm`, and it does not.

It also adds no tenant. See D3.

## Decision

### D1 — `delonix system upgrade`: the runbook becomes a verb with a guarantee

```
delonix system upgrade [--to <version>|--from-file <path>] [--check] [--yes]
delonix system upgrade --rollback
```

The verb performs, in order, what the runbook documents, and **refuses rather
than guesses** at each step:

1. **Resolve and verify.** `--from-file` takes a local binary; `--to` downloads
   the release and verifies `SHA256SUMS` against its minisign signature with the
   embedded public key — the same check `install.sh` already performs, not a
   second implementation. An unverifiable binary aborts (`DX-1905`) and nothing
   is replaced.
2. **`--check` stops here** and prints: the running version, the target, the
   state-format compatibility (the `format` gate the snapshot manifest already
   uses), the live supervisors that will keep the old code, and whether the
   network control plane and `delonix-cri` will need a restart. Read-only.
3. **Stage and swap.** The new binary is written **next to** the current one on
   the same filesystem and moved into place by `rename(2)`. A target on a
   different filesystem is refused by name (`DX-1906`) — rename is only atomic
   within one, and a `cp` fallback is the exact failure the runbook measured.
4. **Reconcile the long-lived processes.** `net netns up` restarts an outdated
   control plane inside the surviving pin, as the runbook prescribes; the
   namespaces, veths and nft ruleset stay. `delonix-cri`, when installed as a
   unit, is restarted only with `--yes` or an explicit `--restart-cri`, because
   that one disrupts pods and the operator owns that decision.
5. **Verify.** `--version`, `system doctor --strict`, a readback of every
   container and VM record, and the exit code of each. A failure here triggers
   step 6 without being asked.
6. **Roll back.** The previous binary is kept as `delonix-<version>` beside the
   new one and restored by the same atomic rename. `--rollback` does it on
   demand, later.

What the verb must say, and the runbook already knows: containers born under the
old binary keep running the old code. That is not a defect to fix, it is the
daemonless model; the verb **lists them** so the operator knows which workloads
have yet to adopt the new engine, which is information no runbook step produces.

**Built, and where it departs from the text above** (2026-12-31):

- **It also covers macOS and Windows**, which this ADR did not consider. There an
  installation is a client plus an engine in each guest, and re-running the installer
  replaced only the first. The client keeps `system upgrade` for itself instead of forwarding it. The
  shared half, verification and swap, is the crate `delonix-release`.
- **The signature is checked in-process** (`minisign-verify`), and its trusted comment has to
  name the version asked for: without that, an older signed release could stand in for a
  newer one. The guests use the release's own `install.sh`, which works on a guest of any
  version, the ones from before this command included.
- **`--from-dir` and not `--from-file`.** A lone binary cannot be verified; a directory with
  the signed `SHA256SUMS` can.
- **It uses `sudo` for the file operations** when the directory needs it, instead of handing over a
  `sudo delonix system upgrade`: that would run the whole command as root and check root's
  containers. `DX-1906` was not needed, because the new file is staged in the
  directory of the one it replaces.
- **`doctor --strict` is compared, not required.** A host may have an old finding, and
  that is no reason to refuse the upgrade that could fix it.
- **The previous files are kept in `.delonix-previous`**, not as `delonix-<version>` on the `PATH`.
- `--check` does not report the state format: a release does not publish which one it writes.

### D2 — A rolling plan over a declared set of hosts, client-side

**The consumer this names:** the on-prem operator performing a maintenance
window on N nodes from one workstation — the same human, running the same
binary, who already types `delonix cluster kubeadm --control-plane 3
--workers 5` and has it reach five hosts over SSH. Not a control plane, not an
agent, not a platform.

```yaml
apiVersion: delonix.io/v1
kind: HostSet
metadata: { name: sede }
spec:
  hosts:
    - { name: node-1, ssh: { host: 10.0.0.11, user: ops } }
    - { name: node-2, ssh: { host: 10.0.0.12, user: ops } }
  strategy:
    maxUnavailable: 1          # serial by default
    window: { start: "02:00", duration: 4h }   # refuses to start outside it
```

```
delonix hostset run <plan> --op upgrade|doctor|snapshot|restore [--resume]
```

- **Serial by default, and resumable.** Each host's outcome — started, succeeded,
  failed, skipped — is recorded in a ledger under the state root *before* the
  next host begins, so `--resume` continues where an interrupted run stopped
  instead of starting over. A run that cannot record its ledger does not start.
- **Cordon/drain are the Kubernetes verbs that already exist** (`cluster drain`,
  `cluster uncordon`) and are composed, not reimplemented.
- **A host that fails stops the run** and says which host, at which step, with
  that host's own error code. `--continue-on-failure` exists and is not the
  default: a rolling upgrade that keeps going past a broken node is how a
  cluster loses quorum.
- **Nothing is installed on the hosts.** The operator's `delonix` copies itself
  or the named release to each host over `scp`, exactly as `cluster kubeadm`
  copies what it needs, and removes it when the operation is an upgrade of the
  binary itself.
- Phase 2 of ADR-0114 (`site restore` across nodes) is this same mechanism with
  `--op restore`. They ship together or the second one waits.

### D3 — A policy ceiling per namespace: a decision for the owner, not a build

This decision is recorded, **not implemented**, because it sits against a
non-negotiable guardrail and the owner decides it, not an ADR author.

**What is proposed.** `kind: RuntimePolicy` gains an optional
`metadata.namespace`. A namespaced policy may only be **at or below** the node's
ceiling, never above it, and the effective ceiling for a workload is the
intersection of the node's and its namespace's. There is **no accounting**: no
usage counter, no total consumed, no allowance, no account, no plan, no tenant,
no billing — and therefore nothing that could grow into one. It is the same
shape ADR-0015 already accepted («an intermediate cgroup level with an aggregate
ceiling, tenancy-free»), moved from cgroups to the admission ceiling.

**Why it is worth the owner's time.** A platform team adopting this engine hands
a namespace to an application team. Today the only ceiling is node-wide, so
either every namespace may use `--privileged` and `--net host` or none may. The
engine's isolation dimension exists and its policy dimension does not reach it.

**Why it may still be the wrong decision.** «Quota» is named in the guardrail,
and a reviewer reading `namespace` plus `ceiling` will reasonably ask whether
this is multi-tenancy arriving by the side door. The distinction — a ceiling is
a refusal, a quota is a measurement — is real but thin, and it is the owner's to
weigh.

Either answer is cheap to act on. Nothing else in this ADR depends on D3.

### D4 — `delonix system support-bundle`: one file, redacted, offline — BUILT

```
delonix system support-bundle [-o <file.tar.gz>] [--events <N>] [--no-redact]
```

Collects what the engine already produces and nothing new, by re-execing this
same binary once per report — the pattern `cmd/dockerapi.rs`, `cmd/gitops.rs`
and `cmd/cluster.rs` already use, and `bins/` is exempt from the self-exec
ratchet. The collected set is a static table (`REPORTS` in
`cmd/support_bundle.rs`), one row per archive member with the argv that fills
it, so a reader audits what a bundle contains by reading data rather than
following a function.

Eighteen reports, each verified to exit 0 against a live node before the table
was written: `version`, `system info`, `doctor --strict`, `features`, `df`,
`resources`, `metrics`, `provider ls`, `provider matrix`, the records of
containers (`ps -a`), VMs, networks, volumes, pods and workloads, `secret ls`
(names, versions and users — the store prints no datum), the per-container
detail, and the event log only when `--events N` asks for it, it being the one
report whose size is unbounded.

**What the first draft of this section got wrong.** It wrote `--since
<duration>` and `events --since`: no such flag exists, `system events` takes
`-n`/`--tail`. It listed stack records: `stack ls` needs a manifest and exits 1
on a node (DX-1000), so it is not a node-level report and is not collected. And
it said `auth.json` and the credential paths are excluded "by the same
classifier style ADR-0114's D3 uses" — there is no classifier, and the built
answer is stronger: **the bundle opens no file of its own**, so `secrets/`,
`auth.json`, `tunnels/keyring.key` and every volume's data are outside it
because nothing reads them, not because a filter removed them afterwards.

- **Redaction is the default, enumerated, and proved from both sides.** Of the
  eighteen reports, exactly ONE carries an environment VALUE: `container
  inspect`. That was measured, not assumed — a container was created holding
  `PGPASSWORD=<sentinel>` and `DATABASE_URL=postgres://app:<sentinel>@db/erp`,
  and of the thirteen candidate reports only `container inspect` printed either.
  It is collected anyway, because the record is the whole answer to «how was
  this run» (seccomp, apparmor, userns, the cgroup limits, the mounts, the
  firewall) — and that is exactly why `redact` is not optional. `redact`
  replaces the value of every `KEY=value` and the password of every
  `scheme://user:pass@host`, keeps the key and the user, and the manifest
  records the count per member. Measured on the produced archive: the sentinel
  appears **0 times with redaction and once without it** — the second half is
  what makes the first half a proof rather than an observation that the bundle
  never collected the record. The key survives
  (`"PGPASSWORD=[redacted]"`), so the diagnosis is not thrown away with the
  value; a secret in the store travels by NAME and never by value; and every
  JSON member still parses after redaction, which is why a value ends at a
  backslash as well as at a quote.
- **It never reaches the network.** A diagnostic that phones home is not a
  diagnostic. Measured: under `unshare -rn`, with no network at all, the bundle
  completes rc=0.
- **A failed report travels WITH its failure.** `doctor --strict` exits 1 on a
  real finding; a missing member would read as «the engine does not have this»
  and an empty one as «there is nothing», and neither is «this exited 1». Each
  report's exit status is in the manifest and the summary names the ones that
  were not 0.
- **It is a file an operator can read**, 0600, plain text and JSON, no binary
  blobs, so the operator can satisfy themselves before sending it anywhere.

Cost paid in the same commit, which the gates demand: the leaf entered
`cli_baseline.tsv` (373), `cli_exec_baseline.json`'s `leaves` rose 372 → 373
with `executed` left at 272 — the recorded battery trace is from 2026-10-22 and
cannot honestly gain a line — `folhas.tsv` classifies it **B** (implemented, no
recorded run exercises it) with two `scripts/e2e.sh` cases added that take it to
A at the next recording, and `arch_fitness.py`'s Part D map places
`support_bundle` in `delonix-cli`, with `appdeploy`'s reasoning: it owns no node
substance, and the one thing it does own — what a report may SHOW — is
presentation.

### D5 — The event shapes get a version, because a bundle without one is unreadable

`system events` is the engine's own record of what happened and it travels in
the snapshot (`classify` includes the event log). Its payload shapes have no
version field, so a bundle from engine `X` read by tooling written for `Y` has no
way to tell a renamed field from a missing one. Each event payload gains a
schema version, bumped when a field's meaning changes, and the bundle records it.

**What is deliberately not decided here.** SLOs and error budgets (M08) are not
in this ADR. The engine publishes `/metrics` on the servers that have a
lifecycle to report and `system metrics` locally; an SLO needs a consumer that
burns a budget and acts, and this ADR cannot name one. An SLO with no consumer is
a dashboard, and this repository already refuses capabilities whose consumer is
unnamed (ADR-0010, ADR-0033).

## Consequences

- One new verb group (`hostset`), two new verbs on `system` (`upgrade`,
  `support-bundle` — the second BUILT), one new Kind (`HostSet`), and one Kind
  field left undecided (D3). No daemon, no listener, no agent on the managed
  hosts.
- `support-bundle` is the engine's first verb that collects across domains by
  re-execing itself. The cost is one process per report (eighteen), paid once,
  by an operator who has a problem — and the gain is that every formatter is
  reused verbatim and no report is reimplemented for the bundle.
- `system upgrade` writes to the directory holding the binary — the first verb
  that modifies the engine's own installation. It refuses when the path is not
  writable and hands over the `sudo` form, as D3 of ADR-0114 does for
  `/etc`.
- M06 stops being `BLOCKED` if and only if the owner accepts D2. The
  traceability matrix is updated in the same commit that lands it, which is that
  document's own rule.
- A `HostSet` holds SSH coordinates. It holds **no credential**: the key is the
  operator's, found by the host's `ssh` through its own configuration, as
  `cmd/remote.rs` already does. The ADR states this because a Kind that could
  hold a private key eventually does.

## What has to be measured before this is Accepted

1. **That the upgrade verb's step 5 catches a real regression.** The e2e harness
   exists; the verb must be measured against a deliberately broken target binary
   and shown to roll back, not merely to report.
2. **Two hosts, one plan, one interrupted run.** D2's resumability is the claim
   most likely to be wrong in practice, and it is the one that matters at 02:00.
3. ~~**The bundle's redaction, against a node that holds real secrets** — by
   grepping the produced bundle for the known plaintext, which is the only form
   of proof this repository accepts for a claim of absence.~~ **Done,
   2026-12-05**, and symmetrically: a container holding
   `PGPASSWORD=<sentinel>` and a `postgres://app:<sentinel>@db/erp` URL, a
   bundle produced, and the sentinel grepped for in the extracted archive — 0
   occurrences with redaction, 1 each with `--no-redact`. The second half is
   what makes it a proof: absence alone would equally be explained by the bundle
   never having collected the record. Also measured: the key survives the value,
   a stored secret travels by name only, every JSON member still parses after
   redaction, and the whole thing completes rc=0 under `unshare -rn` with no
   network. The two `scripts/e2e.sh` cases that carry this forward were
   themselves mutation-tested: with redaction switched off they fail and say
   «the secret survived redaction».
