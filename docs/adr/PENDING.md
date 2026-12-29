# What the ADRs still owe

The queue of work the decisions in this directory left open, in one place, so that a new session
(or another person) can pick the next item without reading 151 documents. The skill in
[`skill/SKILL.md`](skill/SKILL.md) works through it.

**Measured against `develop` at `112003db0` on 2026-12-21.** Rows marked ✔ were probed that day by
the symbol, RPC or file they name. The others come from the inventory of 2026-12-14 and from the
ADR's own `Status`: **probe them before starting**, because that inventory has been wrong before.

Rules of the file:

- **The ADR decides, this file only points.** When the two disagree, the ADR and the code win, and
  the row is corrected.
- **A slice that lands updates its row in the same pull request**: removed when nothing is left,
  reworded when something is.
- The order inside a section is a proposal. Changing it is the owner's call.
- Security defects are never listed here: this repository is public. They go through
  the private advisory process.

Sizes: **S** one short pull request, **M** one or two, **L** several slices.

## 1. Ready to build

Accepted, no decision missing, no special host.

| # | ADR | what is left | size | still open if |
|---|---|---|---|---|
| 1 | 0135 F1 | the Pod half: `lifecycle.stopSignal` in the Pod's fields and in the Kubernetes convert (the compose half is built) | S | ✔ no `stopSignal` under `crates/contexts/delonix-compute/src` |
| 2 | 0145 C4 | each `verify-<name>.sh` reads the image's contract; a deliberately wrong `ports` must make it fail | S | the ADR's `Status` says C4 is not built |
| 3 | 0124 D3 | `spec.from.vms`: scrape the `node_exporter` of the named VMs; today it is refused by name | M | ✔ `is not collected yet` in `bins/delonix/src/cmd/telemetry.rs` |
| 4 | 0124 D5 | `probe` reads its canary back from Graylog and Tempo, as it does from Loki and Prometheus | M | ✔ `no read-back measured` in the same file |
| 5 | 0138 M3, M4 with 0146 L-d | glpi and monitoring make their own database and admin login on first boot, instead of shipping a default | M | 0146's `Status` says L-d is not built |
| 6 | 0134 O-F3, O-F4, O-F5 | a row completes and then stops; parallel execution inside a row within the host budget; output in document order | M | ✔ no Kind sets `parallel_within_kind: true` |
| 7 | 0054 slices 5, 6 | the node API, management, CRI and MCP servers read `providers.yaml`; the lifecycle executor runs each provider from that file alone | M | ✔ only `bins/delonix` uses its `providers_config` module |
| 8 | 0065, 0082 phase 5 | internal DNS answers `AAAA`; a static v6 `--ip`; v6 port publishing | M | ✔ `NoData` for `AAAA` in `crates/adapters/delonix-sdn/src/infra.rs` |
| 9 | 0112 step 4 | drop the old derived v6 gateway prefix from the bridge when its last container leaves | S | listed in the ADR's «Step 4» |
| 10 | 0061 | the `rust` template goes through the clean-room `scripts/init-ci.sh` | S | ✔ `rust` is not in that script |
| 11 | 0021 phases 7, 8 | GitOps gauges; failure injection for two concurrent fires, a crash mid-apply, a reboot and a deleted source | M | ✔ no `gitops_` metric in the telemetry crate |
| 12 | 0043 | `DX-` codes for the spiffe and ceph crates | S | ✔ none under either crate's `src` |
| 13 | 0022 | the qualified `<namespace>/<name>` form for the network Kinds | M | the ADR's state table says not built |
| 14 | 0099, 0100 | stamp and emit versions on the node API's write paths beyond containers | M | ✔ in the node API, only its two container files call `versioning::stamp_*` and `emit_*` |
| 15 | 0002 phase 2b | the `ComputeDriver` trait moves out of the CLI into shared code | S | ✔ the trait lives in `bins/delonix/src/cmd/workload.rs` |
| 16 | 0078 | network-policy enforcement tested per profile; image references inside the Calico and Flannel manifests pinned by digest | M | ✔ `net_profiles.rs` calls the enforcement «still untested» |
| 17 | 0046 phase 4 | `IPPool` with `announce: l2`; `hosts: guest` | M | ✔ `ippool.rs` says `announce: local` is the only mode built |
| 18 | 0018 | arm64 VM images: base downloads by architecture, golden images in CI | M | ✔ `GOLDEN_ARCH` is the constant `amd64` in `bins/delonix/src/cmd/vmimage.rs` |

## 2. Large, ready, several slices each

Take one slice at a time, in the order the ADR's own phase table gives.

| ADR | what is left | depends on |
|---|---|---|
| 0131 | the three database Kinds (`DatabaseServer`, `Database`, `DatabasePooler`); ✔ nothing built | — |
| 0132 | the failover watchdog; nothing built | 0131 |
| 0133 | database placement and durability refusals; nothing built | 0131 |
| 0136 | declared growth steps and the reshard advice; nothing built | 0131, 0133 |
| 0135 F2–F5 | `preStop`/`postStart` and drain; liveness and startup probes; `phase` and `reason` on every surface; the operations journal | 0135 F1 |
| 0140 | `spec.enforcedBy` on a `NetworkPolicy`; P1's proof needs a live OPNsense. Measure P3 first: `scope: vm` already works on Cloud Hypervisor | — |
| 0047 | the L7 proxy authorises container sources; ✔ no 403 path yet | — |
| 0087 | one `ResourceService` on the node socket; ✔ absent from `proto/` | — |
| 0041, 0042 | the missing RPCs (`StopPod`, gateway, cluster, stack history, VM console); then removing `delonix-mgmt`; ✔ all absent, and the crate is still a member | — |
| 0003 | a default-off capability gate on the local socket; ✔ no required capability per RPC | 0041 |
| 0094 | the rootless default network isolates the host's namespace; touches 32+ call sites | — |
| 0040, 0044 | the architecture ratchets down to zero (`scripts/arch_baseline.json`) | — |

## 3. Waiting for the owner

One question each. Nothing here is built before the answer is written into the ADR.

| ADR | the question |
|---|---|
| 0143 | **D3** how much live state may a status read cost; **D4** does promotion become a Kind; **D6** what is escalated before self-healing |
| 0137 F7 | whose image is the default runner of `mode: native` |
| 0127 F5 | where an application deployed from git takes its `env_file` from |
| 0124 D3 | how a workload names its metrics port: a field, a named port or a label |
| 0158 | accept or reject: growing a volume, and snapshots that restore beside; **D4** refuse a snapshot of a local volume in use, **D7** refuse deleting a volume that has snapshots |
| 0104, 0105, 0106, 0107, 0108 | accept or reject: five designs about gateways, plan digests, the contract's promise and certificate renewal |
| 0091 | make `baseline: cloud-v1` the default of the shipped Debian and Ubuntu recipes |
| 0118 | accept or reject the site as the unit of recovery (D5 is already built) |
| 0119 | accept or reject day-2 verbs over a declared set of hosts (D4 is already built) |
| 0139 | accept or reject the NAS as a block pool; its proof also needs a real target |
| 0067 | the three open questions at the end of the document |
| 0086 | when the old API groups leave |

## 4. Waiting for a host, a lab or a third party

| ADR | what is missing |
|---|---|
| 0137 F6 | the egress spike of objection 4, before the forge status is written |
| 0004, 0077 | a rootless CRIU spike; the measured per-syscall cost of user notification |
| 0039, 0069 #7 | a live OpenStack |
| 0142 | the operator's answers to the questionnaire |
| 0036 phase 1, 0148 | a guest on a real ARM64 Windows (x86-64 was measured on 2026-12-27), and macOS in CI |
| 0013 | root on a host with a spare network card |
| 0049, 0068 | a Proxmox node with a guest agent, for the live cases |
| 0063 | a lab with room for a NetBox stack |
| 0067 P5 | root and spare disks in a lab VM |
| 0012 | a live reboot of a guest on each of the three backends |
| 0038 | a kubelet, before the systemd cgroup driver becomes the default |

## 5. Features and defects with no ADR

| what | size | where |
|---|---|---|
| the L7 proxy tunnels WebSocket (today it refuses with 501, which is honest and not enough); ✔ | M | `bins/delonix/src/cmd/ingress_proxy.rs` |
| `init -t go ./go` (also `django`, `fastapi`) generates a project whose name is its own dependency and does not build | S | `bins/delonix/src/cmd/scaffold.rs` |
| `vm logs` of a VM on the system libvirt cannot read the console; ✔ | M | `bins/delonix/src/cmd/vm.rs` |
| a root-mode build refuses `--target` naming an intermediate stage; ✔ | M | `bins/delonix/src/cmd/build.rs` |
| the vulnerability scanner does not read Python packages installed in `site-packages`; ✔ | M | `crates/adapters/delonix-scanner/src` |
| the CRI contract lags the one critest 1.36 uses: seven RPCs | M | `crates/interfaces/delonix-cri` |
| `concurrent_manual_updates_lose_nothing` can fail when the disk is saturated (seen once on 2026-12-21, then 10 out of 10 alone): eight writers wait for one file lock that has a deadline; #1670 fixed the same class in the network records | S | `bins/delonix/src/cmd/ingress_proxy.rs` |
| a VM may have no network after `vm stop` and `vm start` (nested Cloud Hypervisor); reproduce first | M | `crates/adapters/delonix-vm/src` |
| `cluster create` may publish the API server on an address the host cannot reach; reproduce first | M | `bins/delonix/src/cmd/cluster.rs` |

## 6. Closed, kept here because an old note may still say otherwise

- **0123** is built (slices 1 to 6), **0124** phases 1 to 5, **0126**, **0128**, **0129**, **0141**
  (F5 is out of scope by its D1), **0144**.
- **0138 M1 and M2**: wazuh and carbonio were rebuilt `FROM` the published Ubuntu base under
  ADR-0147 T4. The branch of pull request #1474 predates that, is superseded, and must not be merged.
- **0147 T5** is ADR-0126's layered push, which is built and measured there.
