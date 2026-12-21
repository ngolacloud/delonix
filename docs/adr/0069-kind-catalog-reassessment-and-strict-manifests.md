# ADR-0069: The Kind catalog after reassessment, and manifests that refuse what they do not understand

- **Status:** Accepted (2026-10-03, by the owner's mission brief) — D1–D5 implemented; D6–D8 are decisions with their work still pending, listed in «Pending»
- **Date:** 2026-10-03
- **Deciders:** Walter Angolar
- **Relates to:** ADR-0020 (CLI restructuring, Kind names), ADR-0028 (NetworkAccessRule), ADR-0032 (Service), ADR-0035 (App), ADR-0044 (provider ports), ADR-0046 (HTTPRoute, IPPool), ADR-0058 (system containers), ADR-0059 (network providers by role)

## Context

A static review of commit `681d3de8` proposed a smaller Kind set and listed defects. Every claim
was re-checked against that commit's code before acting (read-only audits with file:line
evidence); the review is a hypothesis, this ADR records what the code showed.

Confirmed at `681d3de8`:

| Claim | Result |
|---|---|
| Unknown manifest fields only warn on `plan`/`apply` | TRUE — only `stack validate --strict` failed |
| The unknown-field check recurses into Pod `containers[]` | FALSE — `readinessProbe:` on a member vanished without a word |
| `App` rebuilds on every apply | TRUE — `desired()` said `converges: false`, no input fingerprint |
| CNI plugins run without deadline or output cap | TRUE — `wait_with_output`, nothing bounded |
| `Service` membership is readiness-aware | FALSE — `Starting`/`Unhealthy` containers were handed out |
| Plan treats an unreadable store as «nothing there» | TRUE for VM, share volumes, and the presence probe |
| Same pod name in two namespaces | `create_pod` answered «already exists, nothing to do» for the second: success for a pod never created |
| Policy Kinds apply after workloads, no quarantine | TRUE (`run_layers`) — see D6 |
| VM `actual()` reads the registry only | PARTIAL — it refreshes status per VM best-effort but compares recorded fields, and a VM only the provider knows is invisible |
| `Ingress`, `Workload`, `Dependency` have their own executors | FALSE — all three already lower to `HTTPRoute`, `Container`/`Pod`/`VirtualMachine`, `NetworkPolicy` at load; there is no second executor to remove |
| OpenStack backend | does not exist (ADR-0039 *Proposed*; only an appliance image) |
| `Gateway` is a tunnel | TRUE — one local port exposed through a third-party provider; `NetworkGateway` is the perimeter-appliance Kind |

## Decisions

**D1. A manifest the engine does not fully understand is refused before any effect.**
`manifest::load` fails when any field was ignored, on every path that applies, plans, diffs or
drifts. The warnings are still printed (they say which field), and the error says nothing was
applied. `stack validate` keeps reporting (it uses `load_lenient`), and `--strict` keeps turning
the report into an exit code. `DELONIX_MANIFEST_LENIENT=1` is the explicit escape for a manifest
written for a newer binary. The check now covers each `spec.containers[]` item of a Pod-shaped
spec (`POD_CONTAINER_FIELDS`): probes, `lifecycle`, `initContainers`-style keys and typos are
refused instead of dropped. The count is per thread, so concurrent loads do not see each other's
warnings.

**D2. `App` converges on its inputs.** The catalog row said `converges: true`, the Kind's
`desired()` said `false`. Both now say true, honestly: `desired()` computes a SHA-256 over the
builder choice and the source tree (paths, sizes, bytes; symlinks by target; `.git`,
`node_modules`, `target`, `.delonix` skipped), `actual()` reads the fingerprint recorded when the
image under the tag was built — trusted only while the tag still points at the digest recorded —
and `apply` skips the build when both match. A retagged or hand-made image reads as «inputs
unknown» and plans a rebuild. Build remains an operation that produces an image; the record is
`<state>/apps/<name>.json`.

**D3. CNI plugins are bounded.** Deadline (60 s, `DELONIX_CNI_TIMEOUT_SECS`), 1 MiB cap per
stream (the plugin keeps being drained so it never blocks on a full pipe), stdin written from a
thread, and a timed-out plugin is killed and reaped before the error returns.

**D4. `Service` membership is readiness-aware.** A backend is `Running`, and when it declares a
health check, `healthy`. `Starting`, `Unhealthy`, `Paused` and `Created` are out. A container
with no health check is ready when it runs. Name resolution of the container itself is
unchanged. This is discovery, not connection draining.

**D5. Observation errors are errors.** VM, scoped-volume and container-presence listings
propagate their failure; an unreadable store no longer plans `Create` for every declared
resource. A pod name is unique on the node, so the same name in another namespace is a
`Conflict`, not «already exists».

**D6. Policy before activation (implemented for containers).** A container that some
`NetworkPolicy`, `NetworkAccessRule` or (lowered) `Dependency` in the manifest names is created
**closed**: `RunOpts.policy_hold` makes `cmd_run` install a default-deny chain for its address
right after the network attach and before the process exists, and the record carries the same
state (`delonix.io/policy-hold`) so a restart cannot reopen it. While the annotation is there,
`apply_firewall_everywhere` writes what the policy documents say to the RECORD and keeps the
closed chain on the dataplane, so a policy that has applied its default but not yet its rules
opens nothing. After the policy layers succeed, `release_policy_holds` removes the annotation
and applies the record: a direction the manifest declared keeps its policy, one it did not
returns to the open default. If a policy layer fails the workload stays closed, the apply says
so, and the next apply releases it; a second apply of an unchanged manifest holds nothing. The
hold is written with the policy fields the dataplane has always understood (`deny`/`deny`), so a
holder from before this change enforces it too. **Pods are covered** (see D6b). Not covered: VMs and
system containers (their firewall is the provider's, `scope: vm`/`systemcontainer`, and a hold there is
provider-specific). Lab: `scripts/chaos.sh policy_hold` — 8
checks pass, and with the hold disabled 3 fail, including the ping that gets through after a
failed policy.

**D6b. A Pod is one policy target.** A `NetworkPolicy` / `NetworkAccessRule` / `Dependency` naming a
Pod used to pass `stack validate` and fail at apply with `no such container: <pod>`, after the layers
before it had created things — five shipped examples did it. `update_locked` and `load_governed`
(`cmd/firewall.rs`) now resolve a name that is no container to the pod's **view**
(`pod::pod_view`): the head member's record wearing the shared netns as identity and the pod's
address, so every policy path (default policy, rules, origin-keyed rules, `fromWorkload`) runs
unchanged on it and only `firewall` and `annotations` are written back, under the head's lock.
`apply_pod_namespace_isolation` reapplies the persisted firewall (or the hold) when a pod's netns is
recreated, so a holder respawn does not reopen it. A VM named by a container-scope policy is now
refused by `stack validate` (use `scope: vm`). The imperative `net ingress|egress <pod>` verbs
still answer `no such container`. Also fixed on the way: a Pod on `network: appnet` planned a
replace on every second apply, because `actual()` read the network back from the member's record
(`--net host`); the declared network now travels on the members (`delonix.io/pod-network`).
Lab: `scripts/chaos.sh policy_hold_pod` — 7 checks pass (closed after a failed policy, marked, opened
by the next apply, no drift in the following plan, `deny` closes the pod, a member restart does not
reopen it); with the pod hold disabled 2 fail.

**D7. Catalog.** Keep: `RuntimePolicy`, `Secret`, `Network`, `NetworkRoute`, `Volume`, `Image`,
`App` (as the build operation's declarative front), `VirtualMachine`, `Pod`, `Service`,
`NetworkPolicy`, `NetworkAccessRule`, `NetworkGateway`, `IPPool`, `HTTPRoute`, `Gateway`,
`Stack`, and the two optional-infrastructure Kinds `NetworkZone` and `SystemContainer`.
Not merged, with reasons:

- `NetworkAccessRule` into `NetworkPolicy`: `NetworkPolicy` declares the whole state of a
  (target, direction); `NetworkAccessRule` owns one rule by `origin` and retracts only that
  one. Merging would either lose that retraction or make `NetworkPolicy` two things. They share
  the dataplane (`FwRule`, one `nft -f`), which is where the sharing belongs.
- `NetworkZone` into `Network`: a zone is a provider-side segment realised through a
  `SegmentProvider` (Proxmox today), with no native implementation and no update-in-place;
  `Network` is the native rootless SDN. Different realisers, different lifecycles.
- `Gateway` rename: the review proposed `Tunnel`. The contract did not change, so a rename is
  cosmetic and costs every template, example and doc; `Tunnel` already resolves as an alias. Kept.
- `Container` stays a `Sunset(Pod)` Kind. A `Container` lowered to a one-member `Pod` would get a
  shared netns holder it never had; the sunset is announced, not rewritten (ADR-0020).
- `KubernetesCluster` stays outside `stack apply` (`in_stack: false`): it is a remote SSH
  procedure, documented as bootstrap, not a convergent resource.
- `Ingress`, `Workload`, `Dependency`: already sugar over one executor each (see Context); no
  duplicate lifecycle exists to remove.

**D8. Providers.** One selection mechanism already exists (configured target + capability
catalog); no `Provider` Kind is added. OpenStack stays *Proposed*: no backend, no claim.

## Pending (real, with the prerequisite)

1. DONE: D6 for VMs and system containers is built — a guest a `scope: vm` or `scope: systemcontainer` policy governs is created with the provider's own firewall in force, closed both ways, before the guest has a CPU, and a backend that cannot do that (`VmBackend::holds_at_boot`) REFUSES by name (DX-1501) instead of creating the guest open. Only Proxmox holds at boot today; the two local backends refuse, and the refusal says where the scope serves. The release reads the directions the manifest declared, so an undeclared one returns to the guest's own default, and the annotation is written LAST. The holder-respawn test for a held pod and the `net ingress|egress <pod>` reads landed in #713 (stage `policy-hold-pod-respawn` of the `policy_hold` chaos scenario).
2. RESOLVED, and the premise was wrong for two of the four — measured 2026-10-06, not reasoned:
   > **Superseded for VMs by ADR-0086 D7** (a VM name is unique within its namespace). The record
   > lives in `vms/<namespace>/`, two namespaces may each hold a `web`, and since 2026-12-21 the
   > plan names a VM `<namespace>/<name>` outside `default` on both sides. What follows about VMs
   > is the record of the earlier decision; what it says about Pods still holds.
   - **Container, Service and a share Volume ARE scoped** (`manifest::scoped_plan_name`:
     `<namespace>/<name>` outside `default`). Two tenants may each own a `db`, and the plan keeps
     them as two resources.
   - **Pod and VM must NOT be.** A pod name is unique on the node — the shared netns
     (`pod-<name>`) and the member names (`<pod>-<member>`) are not namespaced — and a VM's record
     is `vms/<name>.json` whatever namespace it declares. Scoping their plan name would make the
     plan believe in two resources the node cannot hold: the second would plan `Create` forever
     over a store key that is already taken.
   - So the honest answer for both is a **conflict**, which the Pod already had and the VM now
     has: a manifest asking for a VM name that the node holds in ANOTHER namespace is refused
     (`Conflict`, exit 5), before anything is resolved or created. Before this, that manifest had
     `stack plan` print `= 1 unchanged` and `stack apply` print `vm/<name>: ensured` with rc 0 —
     while the VM stayed in the FIRST namespace. On a VM the namespace IS the isolation boundary
     (`@dlxns_<ns>`), so the tenant that asked for the second got a VM the first can reach and it
     cannot. Gates: `the_same_vm_name_in_another_namespace_is_a_conflict` and the battery section
     «vm: o mesmo nome noutra namespace é um conflito», whose first two checks fail with the
     refusal reverted (verified).
   What is left is not a defect: `destroy_one` takes the PLAN name, which for a scoped Kind
   carries the namespace and each arm splits by the convention `find` already accepts. A
   `ResourceKey` type would make that structural instead of conventional; nothing measured
   depends on it.
3. DONE: `plan` asks the provider (`VmBackend::holds_vm`, Proxmox implements it) before a VM `Create`; a VM the provider holds and the registry does not is a `Conflict`. Other backends cannot enumerate and keep trusting the registry.
4. DONE: every change carries a `planDigest` and `apply --plan-digest` refuses a stale one; each apply layer writes `apply-started`/`apply-done`/`apply-failed` to the node event log.
5. Pod standalone: `emptyDir` on disk, `network: host|none` that mean what they say, `requests`
   admission semantics, probes/init containers. D1 makes the unsupported ones refuse; it does not
   implement them.
6. DONE: a Secret carries a `version` the store assigns on save (1 on creation, +1 when the values change); `secret apply` reports `created`/`unchanged`/`rotated to version N (changed: KEYS)` by key name only. `stack plan` now converges a Secret that carries its values (`stringData`), comparing key names and a KEYED fingerprint (never a value; the node's master key is in it, and a node without one plans a `Create` and creates nothing). A Secret that reads `fromEnv`/`fromEnvFile` stays ensure-present, because a plan that read the environment would differ by who ran it. A container records the version of each `--secret` it started with (`delonix.io/secret-versions`), and `container describe` says when it has been rotated since.
7. OpenStack spike (ADR-0039) — requires a lab cloud.
8. CNI `VERSION`/`GC`, persisted netconf for `DEL` after a conflist change.
9. OCI/CRI/CNI/CSI conformance suites — not run in this change; no conformance is claimed.

## Consequences

- A manifest that used to apply with a warning now fails. Fix the spelling, or set
  `DELONIX_MANIFEST_LENIENT=1`. Examples and templates are covered by the existing «examples
  raise no warning» tests.
- A second `stack apply` of an unchanged `App` prints `up to date` and builds nothing.
- Rollback: each decision is a separate commit on `kinds/refactor-canonical`.

## Addendum 2026-12-16 — `stack validate` did not run the spec validators at all

D6b fixed one instance of a defect and named it in passing: «a `NetworkPolicy` naming a Pod used
to **pass `stack validate` and fail at apply**». That was treated as a Pod problem. It is not. It
is the door.

Measured on `develop` `06bd34fd7`, each of these printed `stack validate: OK — 1 document(s), all
references resolved` and was then refused by `stack plan` with `DX-1000`:

| manifest | `validate` | `plan` |
|---|---|---|
| `kind: VirtualMachine`, `restartPolicy: alway` | **OK** | refused |
| `kind: VirtualMachine`, `restart_policy: alway` (the legacy spelling of the same field) | **OK** | refused |
| `kind: VirtualMachine`, `extraNics: [{ type: brige }]` | **OK** | refused |
| `kind: Container`, `restartPolicy: alway` | **OK** | refused |

`kind: FirewallPolicy` with `scope: netowrk` was refused by both, which is what made the pattern
legible rather than looking like four unrelated gaps: the firewall's checks live in
`validate_graph_both`, and everything that does **not** live there was invisible from this door.

Reading `validate` says why. It ran the reference graph, plus exactly three narrow probes — a VM's
`shape_problem`, a `GitOpsSource`'s `spec_problem`, a container's `name_problem` — and **not one of
the `*_spec_of` validators that `plan` and `apply` run**. So every refusal written at those
chokepoints was enforced at apply and absent from the command whose whole job is to say, before
anything happens, whether the manifest is good.

This is the wrong way round for the command a pipeline runs as its gate. `--strict` exists on this
subcommand with the stated reason «for CI», and the help calls it a dry-run of the manifest. A
dry-run that green-ticks what the next step refuses is not a safety net.

### What was done

`spec_problem_of` calls the **same** functions `plan` calls — `vm::vm_spec_of`,
`container::container_spec_of`, `httproute::spec_problem`, `storage_pool::spec_of` — and `validate`
folds their errors into its issue list. Calling them rather than re-deriving the rules is the whole
point: a second list of what a spec may hold is the thing that drifts, and `domain/kinds.rs` exists
to have removed the sixth such list.

Nothing here touches a store or a node. Every one of these takes a document and returns a spec, so
`validate` remains the command that touches nothing.

`GitOpsSource` is deliberately **not** in the match: `spec_problem` already covers it and the
summary counts it separately, so listing it twice would report one problem twice. The count line
gains its own category, «N spec(s) the apply would refuse», and subtracts from the reference count
like the other three — an unreadable spec is not an unresolved reference.

### The mistake this made, and what caught it

The first version of the probe sent `kind: HTTPRoute` through `httproute::ingress_spec_of`. That
function is for `kind: Ingress`, the k8s spelling, which **converts** before validating; a real
HTTPRoute through it fails with «invalid type: map, expected a sequence». The result was that
`examples/gateway/httproute.yaml` — a published, working example that `plan` accepts — turned red.

A validator that refuses what the engine accepts is worse than the gap it closes, and nothing in
the unit tests would have found it. What found it was running `stack validate` over **all 49**
manifests under `examples/`, which is now the check this kind of change is measured by:
**49 files, 0 refused**, with the four cases above still red.

`httproute::spec_problem` now takes each Kind through its own door, and both arms run
`validate_spec`, so `validate` refuses what `apply` refuses and not one thing more.

### Still open

`stack validate` is still not `plan`. It does not resolve what already exists in the stores the way
an apply does, and Kinds whose validation lives inside their apply rather than in a `*_spec_of`
remain outside this probe. Closing that is a bigger decision about what `validate` promises; this
addendum closes the part where the promise was already made and not kept.

## Addendum 2026-12-16, part two — one field written twice, resolved in silence

The addendum above closed the door through which a refusal was invisible. This one closes a
case where there was no refusal to be invisible: **a field written in its group and flat at the
same time.**

`hoist` opens with `if m.contains_key(to) { return; }`. That single line is the whole behaviour:
the flat spelling wins and the grouped value is discarded with no warning, **in either file
order**. Measured on `develop` `7ae9c7702`:

```yaml
spec:
  image: alpine:3
  memory: 256M
  resources:
    memory: 1G          # discarded, silently
```

`stack validate` said OK, `stack plan` said OK, and `manifest render` printed `memory: 256M` —
and printed the same when the group came first. On a memory ceiling that is not a cosmetic
difference: the author who moved to the grouped shape the handbook recommends and left one stale
flat field runs with the stale one and is told nothing.

It is the failure mode the comment inside `normalize_container_spec` already names, for the
sibling `env:` bug it fixed: «Accepted-then-ignored is the failure mode this repo has removed
everywhere else; it survived here because **nothing ever compared the parsed spec against the
file**.» It survived in `hoist` for the same reason.

### What was done

`container::group_and_flat_collisions` and its VM twin walk `CONTAINER_GROUPS` and `VM_GROUPS` —
the tables the hoist itself uses, not a copy — and refuse the document by name, at the same two
chokepoints (`container_spec_of`, `vm_spec_of`) the rest of this work uses. Seven groups,
`resources`, `security`, `limits`, `storage` on a Container and `resources`, `boot`, `cloudInit`,
`libvirt` on a VM. A group added to either table is covered without anyone remembering to come
back, and a test asserts exactly that by walking the table.

**Equal values are refused too**, and that is the decision rather than an oversight. serde already
answers `duplicate field` for a field written under both its canonical name and its alias, equal
values included — measured on `restartPolicy`/`restart_policy`, `sshKeys`/`ssh_keys`,
`extraNics`/`extra_nics`, `cpuModel`/`cpu_model` and `vcpusMax`/`vcpus_max`. Leaving the grouped
collision tolerant would have been two doors to one field answering differently, which is the
ambiguity this removes, by another name. Equal today also means one of the two is edited tomorrow
and the other is not.

### What this is NOT

The canonical/alias pair was never ambiguous in the engine. That was checked and found the other
way round: serde refuses `duplicate field` on every pair tried, and has all along. The reason it
briefly looked ambiguous is itself the subject of the addendum above — the measurement was taken
through `stack validate`, which at the time ran no spec validator at all and therefore answered
`OK` to a document the engine refuses. A door that reports nothing makes everything behind it look
permissive.

### Measured

69 manifests under `examples/`, `images/`, `docs/` and `scripts/` carry **zero** such collisions,
so nothing that exists is turned red by this. `cmd::container` 152 passed, `cmd::vm` 404 passed.
