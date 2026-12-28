# ADR 0038 — On the CRI path, the kubelet owns resource policy; the engine is the mechanism

**Status:** Accepted 2026-09-15 — the Decision's «Order» gated the work on the placement spike.
**Measured 2026-12-15:** the gate is **spent**; all five decisions have code:

| decision | where |
|---|---|
| 1. containers under the sandbox's `cgroup_parent` | `delonix-cri/src/runtime_svc/lifecycle.rs:54-58`, `:414` |
| 3. honour or refuse `oom_score_adj`/`cpuset_cpus` | `delonix-cri/src/lib.rs:111`, `:846`, `lifecycle.rs:201` |
| 4. `UpdateContainerResources` | `delonix-cri/src/runtime_svc.rs:409`, on `delonix-linux`'s `update_kube_resources` |
| 5. the stats the eviction manager reads | `runtime_svc.rs:500` (`container_stats`), `:510` (`ListContainerStats`) |

Decision 2 («an unspecified limit is no limit, only when (1) holds») rides on (1) and is not
measured separately here. The kind-mode eviction gap of issue #1334 was a DIFFERENT defect,
in `cmd/kindmode.rs` and not on this path: the thresholds measured the host's disk, and under
`fuse-overlayfs` the kubelet could not read `imageFs` at all. Both are closed there.

## Context

Measured on 2026-09-15, on a real kubeadm node (`delonix-vm-k8s:1.36`, Kubernetes 1.36.4,
`delonix-cri` as the kubelet's runtime), and with `crictl` against `delonix serve cri`:

1. **`linux.resources` was read by nobody** until #309. A pod asking for 48 MiB ran with the
   engine's default ceiling (6646 MiB on that host). Fixed: explicit limits now reach the
   container and were verified in the kernel (`cpu.max = 400000 100000`,
   `memory.max = 3221225472` on the control-plane containers).
2. **A pod with NO limits still gets the engine's house ceiling** — a quarter of the engine's
   memory budget and at most one core (`default_memory_max`/`default_cpus`). On the 4-vCPU,
   4 GiB node every control-plane container ran at `cpus 0.85`, `memory_max 830M`; etcd and the
   apiserver were measurably throttled at startup (12 of 72 CFS periods, 1.67 s in ~7 s).
3. **The sandbox's `cgroup_parent` is ignored.** The kubelet sends one on every
   `RunPodSandbox` (`kubepods/burstable/pod<uid>` or the systemd-slice form), and the engine
   puts every container under its own `delonix.slice` instead. Everything Kubernetes builds on
   that hierarchy — Node Allocatable enforcement (`--enforce-node-allocatable=pods`,
   `system-reserved`, `kube-reserved`), the QoS classes, pod-level limits and pod overhead — does
   not apply to the containers this runtime starts.
4. **The kubelet's eviction manager cannot get pod stats** (`stat failed on
   /var/lib/delonix/containers/cri-<id>`), so node-pressure eviction — the last line of node
   protection — is not working either.
5. `UpdateContainerResources` is `todo`, and `cpuset_cpus` is silently not applied where the
   `cpuset` controller is not delegated (measured in a rootless session: `nproc` 32 inside a
   container that asked for `0-1`).

Points 2 and 3 are one problem seen from two sides. The engine's house ceiling exists because,
standing alone, nothing else stops one unlimited container from taking the host
(`default_memory_max`'s own comment). On a Kubernetes node something else does — the kubelet —
but only if the runtime places containers where the kubelet enforces its policy. Today the
runtime does neither half: it ignores the kubelet's hierarchy and substitutes its own ceiling,
which is wrong in both directions (too tight for etcd, and not the node budget the operator
configured).

What the reference is. The CRI's `LinuxContainerResources` defines `0`/empty as «not
specified». containerd and CRI-O translate an unspecified limit to no limit in the container's
cgroup and place the container under the sandbox's `cgroup_parent`; node protection is the
kubelet's job (Node Allocatable on the `kubepods` cgroup, QoS `oom_score_adj`, eviction). In-place
pod resize (KEP-1287) drives `UpdateContainerResources`, and the CPU and memory managers use it
for `cpuset`.

Guardrails this touches: **no silent failure** (points 1, 4, 5 are exactly that); **spike before
a new privilege boundary** (writing into a cgroup hierarchy the engine does not own is one);
**no tenancy** (the parent path is opaque — the engine does not learn what a pod or a QoS class
is, the same shape as ADR 0015). Daemonless is unaffected: `delonix-cri` is already the long-lived
endpoint the kubelet talks to, and nothing here adds a process.

## Decision

On the **CRI path only**, the engine stops being a policy engine and becomes the mechanism for
the kubelet's policy. The standalone CLI keeps its house ceiling unchanged.

1. **Place containers under the sandbox's `cgroup_parent`.** Both kubelet cgroup drivers:
   `cgroupfs` (`/kubepods/burstable/pod<uid>`) and `systemd` (`kubepods-burstable-pod<uid>.slice`,
   expanded to its slice path). The path is a privilege boundary: it must resolve under the
   cgroup2 mount, contain no `..`, and must NOT be the root or the engine's own base. A parent
   that fails validation is **refused at `RunPodSandbox`**, never silently replaced by
   `delonix.slice`.
2. **An unspecified limit is no limit — only when (1) holds.** Inside the kubelet's hierarchy the
   node is protected by Node Allocatable and eviction, so `memory.max`/`cpu.max` are `max` when
   the pod did not ask. Without a `cgroup_parent` (a bare `crictl`, a misconfigured kubelet), the
   engine keeps its house ceiling — removing it there would remove the only ceiling that exists.
3. **Honour or refuse, never ignore**: `oom_score_adj` (the QoS OOM ordering), `cpuset_cpus`/
   `cpuset_mems`, `unified`, `hugepage_limits`. Where a controller is not available, the
   container is refused with the reason, as #307 does for memory and CPU.
4. **Implement `UpdateContainerResources`** on top of the existing `update_limits`.
5. **Fix the stats the eviction manager reads**, so node-pressure eviction works.

Order: a spike first for (1) — create a container under a kubelet-shaped parent with `crictl`,
and read back `cgroup.procs` and the limits in the kernel — then (1)+(2) together (never (2)
alone), then (5), (3), (4).

## Alternatives considered

- **Keep the house ceiling for CRI pods.** Rejected: contradicts the CRI's own definition of an
  unspecified limit, throttles control-plane components measurably, and is not the node budget
  the operator configured in the kubelet.
- **Remove the ceiling without honouring `cgroup_parent`.** Rejected: on today's code it removes
  the only ceiling a BestEffort pod has, with Node Allocatable still not covering it. This is
  why (2) is gated on (1).
- **A Delonix-side node budget knob for CRI pods.** Rejected: a second policy engine next to the
  kubelet's, which would disagree with it the first time an operator changes `system-reserved`.
- **Do nothing until a kubelet stays up on this image.** Rejected as a reason to wait on the
  decision (the control-plane crash-loop predates this work and is investigated separately), but
  it IS why end-to-end validation of (1)-(2) with a stable cluster is not claimed here.

## Consequences

- Kubernetes QoS, Node Allocatable, pod overhead and in-place resize start to mean on a Delonix
  node what they mean elsewhere.
- The CRI path gains a validated write into a cgroup hierarchy the engine does not own — needs
  the spike and a `delonix-runtime-sec` pass before merge.
- Two semantics for «no limit» coexist, deliberately: CLI = house ceiling; CRI under a kubelet
  parent = unlimited. Documented where each is decided, not discovered.
- Known limitation until the crash-loop is fixed: validation of the placement and eviction
  behaviour under a real, stable kubelet cannot be claimed.

## Spike result (2026-09-15): GO, with the systemd transient scope

Run on a VM of `delonix-vm-k8s:1.36` (systemd 259, cgroup v2, `delonix-cri` as root), without a
kubelet — `crictl` plus the slice a kubelet's **systemd** cgroup driver builds
(`kubepods-burstable-pod<uid>.slice`, the default `cgroupDriver` of kubeadm 1.36):

| question | measured |
|---|---|
| A. where does a CRI container land today with `cgroup_parent` set | `/delonix.slice/delonix-<id>` — **outside** the pod slice |
| C1. engine-created leaf written directly into the slice | placement held across `daemon-reload` and `set-property`; the slice's `MemoryMax=200M` OOM-killed a real allocator |
| C2. transient scope requested over D-Bus (`StartTransientUnit`, `Slice=`, `Delegate=yes`) | same placement and ceiling results as C1 |
| C2, limits as unit properties | `MemoryMax`/`CPUQuotaPerSecUSec`/`CPUWeight` at creation → `memory.max 67108864`, `cpu.max 50000 100000`, `cpu.weight 20`; `SetUnitProperties` live → `134217728` and `150000 100000` **with the same PID**; `AllowedCPUs` → `cpuset.cpus 0` |
| C2, OOM detection | **systemd removes the scope's cgroup the instant it empties** — `memory.events.local` was gone before it could be read, and the unit ends `Result=success`, `not-found` (only the journal says «The kernel OOM killer killed some processes»). With a second, long-lived process in the same scope the directory survives the OOM, `oom_kill 1` is readable, it survives `daemon-reload`, and systemd removes it when that process exits. |

Design that follows:

- **systemd driver → transient scope, not a foreign leaf.** C1 worked for every operation
  measured, but it writes inside a unit systemd was never asked to delegate; C2 is the contract
  systemd offers for exactly this, and the one runc's systemd cgroup manager uses. Limits go in as
  unit properties and `UpdateContainerResources` becomes `SetUnitProperties`.
- **The container's supervisor joins its scope.** Without it the OOM detection of #309 has
  nothing to read: the cgroup is gone before `waitpid` returns. With it, the scope's lifetime is
  the supervisor's, the counter is read after the wait, and systemd does the cleanup. Cost: the
  supervisor's few MiB are accounted to the pod.
- **cgroupfs driver → a leaf under the given path** (C1's mechanism), since there is no systemd
  unit to ask.
- **D-Bus without a new dependency**: `busctl` (part of systemd, present wherever the systemd
  driver is) behind the same shell-out discipline as `ip`/`nft`. A D-Bus crate in an engine crate
  would be a supply-chain decision of its own (guardrail 4).

Not measured by the spike: the cgroupfs driver end to end, `oom_score_adj`, `unified`,
hugepages, and anything under a live kubelet (the control-plane crash-loop on this image is
investigated separately).

## Item 3 implemented: `cpuset_mems`/`unified`/`hugepage_limits` honour-or-refuse

`CriResources` gained the three proto fields; `refuse_unenforceable_resources` runs in
`start_container`, before `StartContainer` reports success, and checks the controller the
container is actually about to land in — the engine's own `leaf_controllers()` without a
`cgroup_parent`, the parent's own `cgroup.controllers` with one (item 1's placement decides
which). The write side mirrors `cpuset.cpus` across all three write paths (delegated rootless
leaf, non-delegated root slice, the kubelet-parent leaf/scope), with `AllowedMemoryNodes` added
as a systemd unit property for `cpuset_mems` and raw writes for `hugepage_limits`/`unified`
(neither has a systemd property). `oom_score_adj` needed no change: it never touches a
controller. See AGENTS.md, "`cpuset_mems`/`unified`/`hugepage_limits`: honour-or-refuse
on the CRI path (ADR 0038 item 3)" for the full account. Not validated against a live kubelet (the
crash-loop above); unit/pure tests only. The sibling gap `cpuset_cpus` had — wired into
`apply_resources` since before this item existed, with no preflight of its own — was closed in
the same preflight (`wanted_resource_controllers`).

## Item 4 implemented: `UpdateContainerResources`

`CriResources::merge_update` turns the request's zero/empty fields into "leave unchanged" (the
opposite of `CreateContainer`'s own reading of the same wire value), merging field by field —
`cpu_quota`/`cpu_period` as a pair — so updating one field never erases the others. The same
`refuse_unenforceable_resources` check `StartContainer` runs gates it first.
`delonix_linux::update_kube_resources` is `update_limits` widened to every item 3 field and
placement-aware: `SetUnitProperties` (only the properties given) under a kubelet systemd scope,
a direct cgroup write otherwise — `hugepage_limits`/`unified` always write straight to the
scope/leaf's own cgroup (no systemd property for either), and `oom_score_adj` writes
`/proc/<pid>/oom_score_adj` from outside. See AGENTS.md, "`UpdateContainerResources`: the
live update, placement-aware (ADR 0038 item 4)" for the full account, including the
live validation (non-systemd path, real `crictl update`, same pid, partial update confirmed to
leave the untouched field alone) and what is still only unit-tested (the systemd
`SetUnitProperties` branch, which needs a stable kubelet to measure for real).

With items 1–4 all implemented, this ADR's decision is fully built. What remains is the
end-to-end validation against a live kubelet. The control-plane crash-loop that blocked it
is closed — it was the kubelet's cgroup driver, and the CRI now answers `cgroupfs`
(AGENTS.md, «RESOLVIDO — o crash-loop do control-plane de nó único») — so what remains is
a kubelet run, scheduled as Sprint 19 of `docs/discovery/68_ENGINE_COMPLETION_PLAN.md`.

## Deviation recorded (2026-12-05): the CRI answers `cgroupfs`, and the docs recommend `systemd`

`engine_cgroup_driver()` answers `CgroupDriver::Cgroupfs` to the `RuntimeConfig` CRI RPC, and the
golden image makes `delonix-cri` the node's runtime **in place of containerd** — `kubeadm` is
pointed at `--cri-socket=unix:///run/delonix-cri.sock`. The image is Ubuntu 24.04: systemd as
init, cgroup v2 unified. That is precisely the pairing the Kubernetes documentation advises
against, on every cluster the `vm`/`ssh` path builds. It is P2 of the 2026-12-05 Kubernetes audit,
and it is recorded here as a conscious deviation rather than changed. This section is that record.

**What the documentation says.** From `kubernetes.io/docs/setup/production-environment/container-runtimes/`,
read 2026-12-05, verbatim:

> The `cgroupfs` driver is **not** recommended when systemd is the init system because systemd
> expects a single cgroup manager on the system.

> Additionally, if you use cgroup v2, use the `systemd` cgroup driver instead of `cgroupfs`.

> In some cases, nodes that are configured to use `cgroupfs` for the kubelet and container
> runtime, but use `systemd` for the rest of the processes become unstable under resource
> pressure.

and `kubernetes.io/docs/concepts/architecture/cgroups/` lists among cgroup v2's requirements:
«The kubelet and the container runtime are configured to use the systemd cgroup driver».

**Why the answer stays `cgroupfs`.** Three reasons, in descending weight.

1. **It is the truth about this engine, and the same page calls the truth critical**: «It's
   critical that the kubelet and the container runtime use the same cgroup driver and are
   configured the same.» The engine writes `/sys/fs/cgroup` directly — `mkdir` of the leaf,
   limits, `cgroup.procs` — and asks systemd for no unit. That *is* the `cgroupfs` driver.
   Answering `systemd` would not make it a systemd runtime; it would make the pair disagree,
   which is the one thing that sentence forbids. The deviation is from a recommendation; the
   alternative would be a deviation from a requirement.
2. **The alternative was measured and it is worse.** With the CRI silent (`linux: None`) the
   kubelet used its own `systemd` setting, built the pod cgroups as slices with nothing inside
   them, and systemd — which drops a controller from a slice no unit under it needs — removed
   `cpuset` from `kubepods.slice` on every unit change. The kubelet read that as «pod cgroup does
   not exist» and killed pods: 20 `StopContainer` in 3 minutes, against 0 and `/livez` 84/84 over
   7 minutes on the same node with only the driver changed (2026-09-15, `delonix-vm-k8s:1.36`,
   k8s 1.36.4).
3. **It is not an exotic setting**: «The `cgroupfs` driver is the default cgroup driver in the
   kubelet.»

**Correction to the audit finding that raised this.** P2 quoted «This fallback behavior will be
dropped in a future release.» and read it as a deadline on this deviation. Both halves were
wrong. The sentence, verbatim, is: «In a future release of Kubernetes, this fallback behavior
will be dropped, and older versions of containerd will fail with newer kubelets.» — and the
fallback it names is the *kubelet's* fallback to its own flag when the runtime cannot answer:
«However, older versions of container runtimes (specifically, containerd 1.y and below) do not
support the `RuntimeConfig` CRI RPC, and may not respond correctly to this query, and thus the
Kubelet falls back to using the value in its own `--cgroup-driver` flag.» `delonix-cri`
implements that RPC — «Kubernetes expects that you're using a container runtime with support for
the `RuntimeConfig` CRI RPC.» — so the deprecation does not touch this deviation. It touches
runtimes that stay silent, which is exactly what this code did before and no longer does. There
is no clock here, only a recommendation. (The dedicated «Configuring a cgroup driver» task page
is now a 404; the mechanism lives on the container-runtimes page as RPC detection.)

**Measured 2026-12-05: the RPC answer is what the kubelet uses, not the file.** On
`delonix-dev-cp-1` (kubelet and kubeadm v1.36.4, containerd 2.2.2 configured
`SystemdCgroup = true`), the kubelet says so itself, verbatim from its journal:

    "Using cgroup driver setting received from the CRI runtime" cgroupDriver="systemd"

and the hierarchy matches that driver and only that driver: `/sys/fs/cgroup/kubepods.slice`
exists, `/sys/fs/cgroup/kubepods` does not. The chain containerd config → RPC answer → effective
driver → cgroup layout is consistent end to end, and the kubelet names the RPC as its source.

What this does **not** show: the *disagreeing* case. On that node the file
(`/var/lib/kubelet/config.yaml:15`, `cgroupDriver: systemd`) and the runtime happened to say the
same thing, and the node runs containerd with no `delonix` binary on it — it is not an instance of
the configuration this section is about. The case where the file says `systemd` and the runtime
answers `cgroupfs` needs `delonix-cri` as a live node's runtime, which is the kubelet run this
ADR already defers.

**The diagnosability cost, which is the real price.** On a delonix node kubeadm writes
`cgroupDriver: systemd` into `/var/lib/kubelet/config.yaml` and the node then runs `cgroupfs`.
An operator who reads that file concludes the opposite of what is true, and the only thing that
says otherwise is one kubelet log line at startup. `delonix cluster apply` does not write
`cgroupDriver` (the rendered `KubeletConfiguration` deliberately omits it) precisely so that
there is one authority and not two — but kubeadm's own defaulting still writes the file.

**What would change the answer.** Items 1–4 of this ADR, running under a live kubelet, with the
engine placing containers in a **transient systemd scope under the pod slice** (Spike result,
above). Then `SYSTEMD` becomes the true answer and this section is deleted rather than amended.
Until that run happens, flipping the answer re-creates a measured crash-loop.

**And the exit is not a flag flip**, verbatim: «Changing the cgroup driver of a Node that has
joined a cluster is a sensitive operation.» The page's own remedy is to replace or reinstall the
node, so this changes with a new image and new nodes, not with an edit on a running cluster.

**`kind` is a different path and a correct different answer.** `kindmode.rs` writes
`cgroupDriver: systemd`, because a kind node runs **containerd**, not `delonix-cri`, and
containerd there reports `systemd`. The two paths of the same product answer opposite things to
the same question, and both are right for their runtime; the config now carries a line saying so,
because a future reader comparing them would otherwise read it as a bug.
