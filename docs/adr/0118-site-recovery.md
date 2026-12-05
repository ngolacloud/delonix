# ADR-0118 — The unit of recovery is the site, and a restore configures nothing

**Status:** Proposed (2026-12-05). **D5 is built** — the volume rebase, with
three unit tests and a live validation; every other decision is to build. Two of
the three measurements this ADR asks for before it is Accepted are done, and
both changed the text: the subuid-base claim in D5b was false, and absence 3 was
describing something already implemented. Their results are written in place,
not appended.
**Relates to:** ADR-0010 (the management API stays local), ADR-0019 (a stack's
revision history is a record, never a source of truth), ADR-0054
(`providers.yaml`, one provider configuration per node), ADR-0081
(`kind: ObjectStorage`), ADR-0090 (state versioning), ADR-0112 (the node's ULA
`/48` travels in the snapshot because losing it means renumbering).

## Context

Measured on `origin/develop` `a5122d2c7`, 2026-12-05.

The engine already archives, and it archives well. There are **four** archive
objects, each with its own verb, its own boundary and its own written reason for
what it leaves out:

| Object | Verb | What it covers | Where it is decided |
|---|---|---|---|
| A node's state | `system snapshot create\|restore` | everything under `$DELONIX_ROOT` that cannot be reconstructed; `--volumes`, `--images`, `--vm-images`, `--include-master-key` are opt-in | `classify()`, `bins/delonix/src/cmd/backup.rs` |
| One resource | `backup create\|schedule\|ls\|inspect\|restore\|remove` | one container/pod/vm/stack with its volume data; the rootfs is derived, so it does not travel | `bins/delonix/src/cmd/rbackup.rs` |
| A cluster's keyspace | `cluster backup\|restore` | `etcdctl snapshot save\|restore`, `etcd.mode: stacked` only — `external` is refused by name on both verbs | `bins/delonix/src/cmd/etcd_backup.rs` |
| One object's checkpoint | `vm snapshot`, `volume snapshot` | a VM's system checkpoint; a volume's data at an instant | `cmd/vm.rs`, `cmd/volume.rs` |

What no object covers is not an archive format. It is four absences, each
measured:

**1. The node, as opposed to its state.** `classify()` decides over paths
*relative to the state root*. The installer writes the node's configuration
**outside** it, and none of it travels:

- `/etc/delonix/providers.yaml` — the node's provider configuration (ADR-0054).
  Without it a restored `kind: VirtualMachine` has no backend and the
  `defaultProvider` fails closed, by that ADR's own design.
- `/etc/subuid` and `/etc/subgid` — the ranges in which **every rootless
  container's file ownership is expressed**. The archive carries files owned by
  subuids; the mapping that gives them meaning is in these two files.
- `/etc/sysctl.d/99-delonix.conf`, `-userns`, `-production`, `-lowports` — the
  kernel tuning without which a busy node hits the limits `--production` exists
  to raise, and `-p 80:80` stops being publishable.
- `/etc/modules-load.d/delonix.conf` and `/etc/modprobe.d/delonix-conntrack.conf`.
- `/etc/systemd/system/user@.service.d/50-delonix-delegate.conf` and
  `50-delonix-limits.conf` — without the first, `-m`/`--cpus`/`--pids-limit` are
  inert on a rootless node, which the installer's own `--no-delegate` help says.
- `/etc/systemd/user/delonix-gc.service` and `.timer`, `/etc/apparmor.d/delonix`,
  `/etc/cdi/nvidia.yaml`, and `/etc/delonix/proxmox.token` — a credential.

So a restore today puts back the state and not the node, and the operator is
expected to know, unwritten, that `install.sh` has to run first and with which
flags.

**2. The schedules.** A `backup schedule` writes a **systemd user timer**
(`cmd/rbackup.rs`, which chose user timers deliberately so they survive logout
under lingering), and a `kind: GitOpsSource` with `sync.automated` writes a unit
under `~/.config/systemd/user` rootless or `/etc/systemd/system` as root
(`cmd/gitops.rs:1084`). Neither path is under the state root. A restored node
therefore has the *records* of its schedules and none of its *timers*: the
backups stop, and nothing says so. A backup plan that stops silently is worse
than no backup plan, because it is believed.

**3. The key, not the report.** `tunnels/keyring.key` is excluded unless
`--include-master-key`, and the exclusion is right — an archive that carries it
is a vault.

The reporting of the consequence is **already built**, and better than this ADR
first claimed: `verify_secrets` in `cmd/backup.rs` reopens every restored secret
through the `SecretStore`, lists by name the ones that did not decrypt, explains
that the key only travels with `--include-master-key`, and **fails**. The first
draft of this ADR said no verb said which secrets those were. That was wrong,
and it is corrected here rather than quietly dropped, because it is the same
«the baseline was wrong, it already existed» class this repository has already
paid for in M01, M04, M05 and M12.

What is genuinely missing is narrower, and it is not a report: **an archive and
the ability to open it cannot be stored apart**. The only two states available
today are «the key is inside the archive» and «the secrets are unopenable».
There is no third, and the third is the one an operator with an off-site copy
needs.

**4. A snapshot restored onto another node loses every volume's data.**
Measured on this host, 2026-12-05, with a binary built from `dec6084f`:

- a node with one volume holding two files, snapshotted with `--volumes`;
- restored into a **fresh** `$DELONIX_ROOT`: the state files went back, and the
  volume's data was refused with
  `error[DX-1000] … volume 'm1vol' names <source-root>/volumes/m1vol/_data as
  its data, which is not its own data directory — not restoring into it`,
  `rc=1`, and no `_data` anywhere under the destination root.

The refusal is correct, and the guard behind it is a good one: `volsnap restore`
**clears** the directory it is given before unpacking, so only a volume's own
`_data` may ever be named. The defect is upstream of it. A `meta.json` records
`mountpoint` as an **absolute path**, the restore puts that record back
verbatim, and the record then names a directory on the node the archive came
from — so the guard is shown a foreign path and does the only correct thing
with it.

Two halves of one feature therefore disagree, and the disagreement is written
down in the code: `Manifest.root` is documented as «printed, never enforced —
**restoring somewhere else is a legitimate use**», while the volume half cannot
restore somewhere else at all. A node snapshot is restorable everywhere except
onto another node, which is the only place a disaster needs it.

**5. The order, and the set.** Nothing in the engine records that a site *is*
these nodes, these VMs, this control plane and these stacks, nor in what order
they come back. The composition lives in the operator's memory, and it is
exercised for the first time on the worst day.

### What the industry does

- **Velero** has `Backup`, `Restore` and `Schedule` as cluster resources; the set
  is a label selector and the order is per resource type plus restore hooks. The
  cluster's own host configuration is out of scope by design — it belongs to
  whatever installed the cluster.
- **Proxmox VE** has `vzdump` per guest and a cluster-wide backup job; `/etc/pve`
  is replicated between nodes, and bare-metal recovery is a *documented manual
  sequence*, not a verb.
- **TrueNAS/ZFS** replicates a dataset tree; the set is the tree, and the
  appliance's own configuration is a separate download.
- **etcd** snapshots the keyspace; the PKI and the static manifests are the
  operator's problem.

Every one of them leaves the composition and the host to a higher layer. On-prem,
**the engine is the highest layer there is** — that is the premise of this
repository, and it is why the gap is the engine's to close.

### What this ADR does not do

It does not make the engine a fleet control plane. ADR-0010 is `Rejected` and
stays rejected: no remote management API, no resident process, nothing listening.
A plan is executed by **the operator's own CLI invocation**, and the multi-node
phase reaches other hosts the way `delonix cluster kubeadm` already does — the
host's own `ssh`/`scp` through `cmd::remote`, client-side, with no agent to
install. That is an existing, exercised pattern in this repository, not a new
privilege boundary.

## Decision

### D1 — `kind: RecoveryPlan`: the set and the order, declared

A new Kind in the `core` group. It names what a site is made of and in what
order it comes back, and it holds **no state of its own** (ADR-0045's rule for
`kind: Stack`, for the same reason):

```yaml
apiVersion: delonix.io/v1
kind: RecoveryPlan
metadata:
  name: sede
spec:
  target:                      # where archives are written and read
    type: path | volume | objectStorage
    path: /srv/backups/sede
  nodes:                       # phase 1: exactly one, the local node
    - name: node-1
      include: [state, hostConfig, volumes, vmImages]
  clusters:                    # kind: KubernetesCluster by name
    - name: k8s-sede
  resources:                   # kind: Container/Pod/VirtualMachine/Stack
    - kind: Stack
      name: erp
  order:                       # the phases of a restore, by name
    - hostConfig
    - state
    - volumes
    - clusters
    - resources
```

`order` is explicit rather than inferred. An inferred order is a rule nobody can
read on the day it matters, and the one real dependency is already known: the
host configuration before the state root (D3), the state before the volumes it
indexes, the cluster before the workloads that schedule onto it.

A plan with a phase in `order` that no section populates is **refused**
(`DX-1001`), and so is a plan naming a node that is not this one while phase 2 is
not built (`DX-6002`) — never silently skipped.

### D2 — `delonix site backup` and `delonix site restore` execute a plan

Two verbs, one new top-level group. They **compose the four existing objects and
implement none of them again**: `site backup` calls the same code paths as
`system snapshot create`, `backup create`, `cluster backup` and the snapshot
verbs, and records a **site manifest** next to the archives — the plan as
resolved, the version of the engine that wrote it, each object's archive, its
digest, and the order.

`site restore` reads that manifest and nothing else. On a fresh host the whole
procedure is:

```sh
curl -fsSL .../install.sh | bash --no-binary   # or the binary alone
delonix site restore --from /srv/backups/sede
```

Phases:

- **Phase 1 — one node.** Everything above, local only. This is the phase that
  can be validated live on this workstation, and it is the shape of the on-prem
  case the engine is adopted for first.
- **Phase 2 — several nodes over SSH.** The same plan, each node reached through
  `cmd::remote` exactly as `cluster kubeadm` does, serially, with each node's
  result recorded before the next starts. Gated on a **live two-node
  validation**, not on review.

`site backup --dry-run` and `site restore --dry-run` print the resolved plan and
what each phase would do, and change nothing. `restore --dry-run` is what makes a
plan testable on any day other than the worst one.

### D3 — The node's host configuration is a scope of the snapshot

`system snapshot create --host-config` adds a fifth area to the archive, and the
plan-driven backup turns it on by default. What travels is a **declared list
owned by the engine** — the paths enumerated in the Context, each with the flag
that created it — and nothing else: the archive never walks `/etc`.

On restore:

- The host configuration is put back **before** the state root, because the state
  root's meaning depends on it (`/etc/subuid` above all).
- A path that exists and **differs** from the archive's is not overwritten
  silently: the restore reports it and, without `--force`, refuses (`DX-5004`),
  naming every divergent path at once. A node someone has since configured by
  hand is a legitimate state, and ADR-0054 already protects `providers.yaml` from
  being rewritten by the installer for exactly this reason.
- A path whose directory does not exist, or which the invocation has no privilege
  to write, is reported as such (`DX-7001`) — the restore says what a `sudo` run
  would have to finish, and never pretends it succeeded.
- `/etc/delonix/proxmox.token` is a credential: it travels **only** under the
  same escrow rule as the master key (D4), never in a plain archive.

### D4 — The master key travels under escrow, and a restore says what it cannot open

`--include-master-key` keeps its current meaning and its current warning: the key
in the clear, inside the archive. Two things are added:

- `system snapshot create --escrow <file>` writes the master key **wrapped** to a
  recipient outside the archive, so the archive and the ability to open it are
  two objects that can be stored apart. The wrapping is an AEAD envelope under a
  passphrase read from the terminal or from a file — the same primitive
  `cred_vault` already uses, not a new cryptosystem.
- **Every restore reports, by name, the secrets it cannot decrypt** (`DX-4802`),
  as part of its summary and in `-o json`. Not a warning in a log: a listed set,
  with the count, because that list is the operator's work queue on recovery day.

A restore with neither the key nor an escrow still succeeds — the blobs are
restored and the report names them. Refusing would be worse: the rest of the site
is recoverable and the secrets are re-creatable.

### D5 — A restored volume's data directory is repointed at the restoring root

**Built, 2026-12-05.** The fix for absence 4, and the smallest change that makes
a node snapshot restorable onto another node at all.

`VolumeStore::rebase_managed_data_dir(name, previous_root)` repoints a volume
whose record names `<previous_root>/volumes/<name>/_data` at this store's own
`_data`, creates that directory, and persists the record. `system snapshot
restore` calls it for each volume in the archive, using `Manifest.root` as the
previous root, **before** anything reads the record.

The property the guard existed for is kept, and that is the whole design:

- a record already naming this root's `_data` → nothing happens;
- a record naming **anything else** → nothing happens, and the existing guard
  goes on refusing to restore into it. An external share
  (`register_external`), a volume carved out of another one, a network mount
  and a path an archive was edited to name are all in this case. The only
  directory a restore can ever clear is still a volume's own `_data`.

So the rebase does not widen what a restore may destroy; it corrects the record
that was pointing the restore at the wrong node. Three unit tests cover the
three outcomes, and the first one fails without the change.

What is **not** decided here: the mountpoint of a volume that a running
container is using. The rebase runs during a restore, and a restore already
refuses while workloads are running unless `--force` — so the case is bounded by
a gate that predates this ADR rather than by a new one.

### D5b — A restore refuses on a host whose prerequisites moved, by name

Before writing anything, `site restore` and `system snapshot restore` compare the
archive's manifest against the host and **refuse** (`DX-5004`), listing every
divergence, unless `--force`:

- the state root's filesystem lacks a feature the archive's records assume;
- the archive's `format` is newer than this engine's (already a gate — kept);
- cgroup delegation is absent while the archive holds containers with limits;
- the restoring user's subuid **range is shorter** than the highest mapped uid
  the archive's volume data carries, so the unpack cannot express an owner.

The subuid **base** is deliberately **not** in that list. The first draft of
this ADR called a differing base «the one divergence that silently corrupts
ownership». That was measured on 2026-12-05 and it is false: volume data travels
with **mapped** ownership, not host subuids. A file written in-container by uid
0 and one by uid 1234 sat on the host as `1000` and `101233` (base 100000) and
went into the archive as `0/0` and `1234/1234` — read back with `tar -tv
--numeric-owner`. `volsnap_create` and `volsnap_restore` both run inside the
mapped userns, so the engine already normalizes the base at both ends, and a
different base on the restoring host is handled rather than dangerous.

The range **size** is a real residue of the same mechanism and is listed above,
but it is reasoned, not measured: it needs a host with a shorter range than this
one, which this ADR does not have. It ships as a warning until it is measured,
never as a refusal — a refusal built on an unmeasured mechanism is how the base
claim got into the first draft.

The manifest therefore grows the fields this comparison needs: the subuid range
the archive was taken under, and the state root's filesystem. `system doctor`
already probes every one of these on a live host (measured: `br_netfilter`,
cgroup2 delegation, conntrack and ARP tables, ephemeral port range, subuid
range, lowest publishable port, `slirp4netns`/`nft`/`ip`), so the comparison
reuses it rather than growing a second prober.

### D6 — `kind: BackupPolicy`: the schedule is declared, so it survives

`backup schedule` stays. What is added is the declarative form of the same thing,
which is what makes it travel — in git, and in the snapshot:

```yaml
apiVersion: delonix.io/v1
kind: BackupPolicy
metadata: { name: nightly }
spec:
  selector: { matchLabels: { tier: data } }   # or an explicit resource list
  schedule: "0 3 * * *"
  target: { type: path, path: /srv/backups }
  retention: { daily: 7, weekly: 4, monthly: 6 }
  encrypt: { recipient: /etc/delonix/backup.pub }
```

- Applying it writes the same systemd user timer `backup schedule` writes, and
  the **record of the policy lives under the state root**, so a restored node
  rewrites its own timers in the restore's last phase. That is the fix for
  absence 2, and it is the reason this Kind exists rather than a flag.
- `retention` generalizes today's `--max-for-day` to grandfather-father-son. The
  pruning says what it removed (`cmd/rbackup.rs` already returns that, so the
  caller can print it) and **never** removes the last archive of a resource.
- `encrypt.recipient` encrypts the archive to a public recipient, so the writing
  node cannot read what it wrote. Opt-in, and named in `backup inspect`.
- `target.type: objectStorage` references a `kind: ObjectStorage` (ADR-0081),
  which is how an off-node destination enters without a second S3 client in the
  tree. **An off-node target is what makes this a backup**; a `path` on the node
  being backed up is a copy.

### D7 — A restore is proved, not assumed

Two additions, in order of value:

- `backup verify <archive>` and `site verify --from <dir>`: read every member,
  check every digest against the manifest, and report. Cheap, offline, and it
  catches the truncated-archive class that is only ever found on recovery day.
- `site restore --rehearse`: a restore into a **throwaway state root**
  (`DELONIX_ROOT` under a temporary directory) with the network and the
  schedules inert, followed by a readback of the records that came back and a
  teardown. It answers «would this archive restore», which is the only question
  a backup exists to answer, and `BackupPolicy` may schedule it.

A rehearsal is not a drill of the real site: it does not boot the VMs or form the
cluster. It is stated as what it is, and what it does not prove is written in the
docs beside it — this repository's rule is that a partial proof is published with
its boundary, never as a whole one.

### D8 — `cluster backup`/`restore` stop refusing `etcd.mode: external`

The refusal is honest (the external mode has its own PKI layout under
`/etc/etcd/pki`, and `cmd/etcd.rs` already builds it), but it leaves the topology
this engine recommends for a production control plane without disaster recovery.
The external mode's PKI is the engine's own: `cmd/pki.rs` issued it. So the verbs
gain the external layout, and the refusal is replaced by support — gated, like
every other cluster claim in this repository, on a **live validation against a
real external-etcd cluster**, not on the code compiling.

## Consequences

- One new top-level CLI group (`site`), two new Kinds (`RecoveryPlan`,
  `BackupPolicy`), one new snapshot scope (`--host-config`), two new snapshot
  flags (`--escrow`, `--force`), two new verbs on the existing backup group
  (`verify`), and no new daemon, no new listener and no new privilege boundary.
- `system snapshot restore` becomes refusing where it was permissive (D5). That
  is a behaviour change on a `Preview` surface, and it ships with `--force` in
  the same commit so no recovery becomes impossible — only louder.
- The archive format gains fields. `format` is already the gate (`Manifest`), so
  an older engine reading a newer archive fails on the number it already checks.
- `--host-config` writes outside the state root on restore. It is the first
  restore path that does, which is why D3 refuses by default on divergence and
  reports what privilege it would need.

## What has to be measured before this is Accepted

1. ~~**The subuid claim.**~~ **Measured 2026-12-05, and the answer was no.**
   A volume written in-container by uid 0 and by uid 1234 sat on the host as
   `1000` and `101233`, and entered the archive as `0/0` and `1234/1234`
   (`tar -tvzf --numeric-owner`). Both ends run inside the mapped userns, so the
   engine normalizes the subuid base already. D5b now lists only the range
   **size**, as a warning, and says that it is reasoned rather than measured.
2. **Which of the enumerated host paths actually block a restore**, one by one,
   on a VM that the installer configured and that is then restored from an
   archive. The list in the Context is what the installer *writes*; the list that
   belongs in D3 is what a restore *needs*, and the second is a subset of the
   first.
3. **The rehearsal's cost** on a real archive, before `BackupPolicy` is allowed
   to schedule one.
