# Cluster network profiles — compatibility matrix and what was measured

> **Read this first — current state (Delonix 0.2.1).** The three profiles
> (`cilium`, `calico`, `flannel`) are **Supported**: each passed ADR-0078's D7
> on a two-node kubeadm cluster (both nodes Ready, cross-node pod-to-pod both
> ways, ClusterIP DNS) on 2026-10-27/28, once the CRI defects the first lab found
> were fixed (the duplicated bpffs, the pod-identity `CNI_ARGS`, `cilium-envoy`'s
> `/dev/shm`). On a **multi-node** kubeadm cluster, `cni: default`
> **resolves to Cilium**, installed and waited for with no opt-in; a single node
> keeps the node-local bridge. `--experimental-cni` exists, but no profile
> needs it. Evidence: [`reports/cilium-d7-rerun-2026-10-27/`](../reports/cilium-d7-rerun-2026-10-27/FINDINGS.md)
> and the ADR-0078 amendment. What D7 does **not** cover: `NetworkPolicy`
> **enforcement** is still a separate, pending claim (ADR-0078 pendency #3) — an
> ingress default-deny/allow probe on Cilium is recorded
> ([`netpol-enforcement.txt`](../reports/cilium-d7-rerun-2026-10-27/netpol-enforcement.txt))
> but is not counted as the claim — and Flannel enforces none.
>
> The CRI under these clusters is measured separately, in
> [cri-conformance.md](cri-conformance.md): rootful + CNI, `delonix-cri` 0.1.2,
> 100/103 in the full critest run with its 2 real defects fixed and re-verified.
>
> Decision and trade-offs: [ADR-0078](adr/0078-selectable-pod-network-profiles.md).

The checks in §3 were measured on **2026-10-15**, against base commit
`67a0ba97`, on the development host (Linux 7.0.0-38-generic, cgroup v2, KVM).

## 1. Pinned versions

Every artefact is pinned by **version and content SHA-256**. A URL that starts
answering different bytes fails closed (DX-6704) instead of installing something
else. `latest` does not appear on any reproducible path — there is a test that
checks this per profile.

| component | version | sha256 | digest origin |
|---|---|---|---|
| `containernetworking/plugins` (amd64) | 1.9.1 | `b98f74a0f8522f0a83867178729c1aa70f2158f90c45a2ca8fa791db1c76b303` | publisher's `.sha256` sidecar + local `sha256sum` |
| `containernetworking/plugins` (arm64) | 1.9.1 | `56171987d3947707c3563db2f4001bccaf50fd63468611b9f3cbecb1375ee7ec` | publisher's `.sha256` sidecar |
| Cilium chart | 1.20.2 | `b2afd87b7f75f875f92a14559f14f59b7babbb479d968e3fd625a20bf30ec20e` | `sha256sum` of the obtained tarball |
| Calico manifest | 3.33.0 | `2de8f47595fb9c41b3f47d7b767a1f8e72ecf84057af834738ff12689a234da5` | `sha256sum` of the obtained manifest |
| `kube-flannel.yml` | 0.28.10 | `393bdbce53eb50c8eb97dd513b218518b7d6e7985dc7b889be956e112a711084` | `sha256sum` of the obtained manifest |
| Multus daemonset | 4.3.1 | `bd618d23a957729071ec81dcef740ffc03a5916102137afa6114d31a5d187843` | `sha256sum` of the obtained manifest |

**Architecture.** Only `amd64` is in the golden image's path (ADR-0018). `arm64`
has a pinned digest for the plugins; any other architecture is **refused**
instead of being downloaded unverified.

**What the pins do not cover.** The container images *inside* the Calico and
Flannel manifests are pinned by **tag** upstream, not by digest. The Cilium
chart is the best case, verified at render time, its three images all come
with `@sha256:`:

```
quay.io/cilium/cilium:v1.20.2@sha256:2939231d0d3e3ebddcd80fffa168b7ddcc78fdf0dc864d1c8c126ff523c54f01
quay.io/cilium/operator-generic:v1.20.2@sha256:64d8798350e8569b8e7622563fed6e44dce2625f311e4651b774816516c744fc
quay.io/cilium/cilium-envoy:v1.37.6-...@sha256:af7382699576b9e65e9184efa52eeca0b58aea70ad6e511bf260c91d9f740463
```

Resolving the other two to digests is an open item, not a detail.

## 2. Capability matrix by profile

| capability | cilium | calico | flannel | default | none |
|---|---|---|---|---|---|
| support level | **Supported** (D7 passed 2026-10-27) | **Supported** (D7 passed 2026-10-28) | **Supported** (D7 passed 2026-10-27) | supported | supported |
| nodes | several | several | several | one node: the node-local bridge; **more than one: resolves to `cilium`** | — |
| rendered dataplanes | `vxlan` (default), `geneve` | `vxlan` (default), `ipip` | `vxlan` | — | — |
| kube-proxy modes | `iptables` (default), `ipvs`, `none` | `iptables` (default), `ipvs` | `iptables` (default), `ipvs` | `iptables` | `iptables` |
| `NetworkPolicy` **implemented by the profile** | yes | yes | **no** | no | no |
| `NetworkPolicy` **enforcement claimed** | **no** — pending (ADR-0078 #3); an ingress default-deny/allow probe is recorded in `reports/cilium-d7-rerun-2026-10-27/netpol-enforcement.txt` but is not counted as the claim | **no** — pending | n/a | n/a | n/a |
| automatic MTU (1500 → ) | 1450 | 1450 (`vxlan`) / 1480 (`ipip`) | 1450 | — | — |
| plugins the chain runs | `loopback`, `portmap` | `loopback`, `portmap`, `bandwidth` | `loopback`, `bridge`, `host-local`, `portmap` | `loopback`, `bridge`, `host-local`, `portmap` | — |
| kernel modules | `vxlan` | `vxlan`/`ipip`, `ip_tables`, `nf_conntrack` | `vxlan`, `ip_tables`, `nf_conntrack` | — | — |
| images pinned by digest | **yes** | no (tag) | no (tag) | n/a | n/a |
| Multus as an extension | yes | yes | yes | no | no |
| Hubble | yes | n/a | n/a | n/a | n/a |

> **Flannel does not deliver isolation.** A `NetworkPolicy` in a Flannel
> cluster is accepted by the apiserver and **enforced by nobody**. It is a
> lab and CRI/CNI path diagnostic profile, and it is not equivalent to the
> other two. `delonix cluster network profiles` says so on every run.

### Kubernetes versions

`DEFAULT_K8S_VERSION` = **1.36**. The engine's validation accepts any numeric
version (`1.36`, `1.36.2`) and truncates to `major.minor` only on the apt
repository path. **There is no measured profile × Kubernetes-version matrix
here**: what is declared above is the profile version this binary installs,
not a claim that it was exercised against every supported Kubernetes
version.

## 3. What was measured — and with what

### PASS — measured on 2026-10-15

| # | what | how | result |
|---|---|---|---|
| 1 | Digest of each artefact | `delonix cluster network fetch` + independent `sha256sum` | **PASS** — 4 artefacts obtained and verified in 3.0 s; all four digests confirmed by `sha256sum` outside the engine |
| 2 | CNI plugin digest | `curl` of the `.sha256` sidecar + local `sha256sum` of the tarball | **PASS** — `b98f74a0…b303` in both |
| 3 | Plugin tarball contents | `tar tzf` | **PASS** — the 10 reference plugins present; 18 members total |
| 4 | Cilium chart render with the engine's values | `helm template` with the exact `cilium_helm_values` list | **PASS** — 22 objects; `routing-mode: tunnel`, `tunnel-protocol: vxlan`, `mtu: 1450`, `cluster-pool-ipv4-cidr: 10.244.0.0/16`, `kube-proxy-replacement: false`, `/opt/cni/bin` and `/etc/cni/net.d` — all present in the ConfigMap |
| 5 | Substitution against the **real** manifests | test `the_substitution_lands_on_the_real_upstream_manifests` against the cached artefacts | **PASS** |
| 6 | Node preflight, all 5 profiles | `sudo sh dist/delonix-node-preflight.sh <profile>` on the real host | **PASS** — each profile produces distinct, correct verdicts; detected active swap, absence of `delonix-cri`, and confirmed bpffs/cgroup v2/kernel 7.0/vxlan |
| 7 | Preflight fails closed without root | run as uid 1000 | **PASS** — `FAIL` + rc=1, never rc=0 |
| 8 | Preflight refuses incorrect usage | invalid argument | **PASS** — rc=2 |
| 9 | `shellcheck` of the preflight | `shellcheck dist/delonix-node-preflight.sh` | **PASS** — clean |
| 10 | The 10 refusals, end-to-end through the real CLI | `delonix cluster apply -f` with each invalid manifest | **PASS** — DX-1701/1702/1703/1704/1705/1706 and the unknown-field warning, all with rc=1 |
| 11 | New valid example | `delonix manifest validate -f examples/cluster/kubernetescluster.yaml` | **PASS** |
| 12 | Unit and contract tests | `cargo test -p delonix-bin --bin delonix` (affected suites) | **PASS** — 212 tests |
| 13 | Cilium agent CRI requirements | inspection of the rendered DaemonSet | **PASS by reading** — see §3.1 |
| 14 | `fmt`, CLI surface gate, published schema, PT translations | `cargo fmt --check`, `scripts/cli-tree.sh --gate`, drift tests | **PASS** — 273 leaves match the baseline |
| 15 | **Real golden image build** | `delonix vm image build -t k8s-golden --k8s-version 1.34 --offline`, isolated root `/var/tmp/delonix-lab`, this branch's release binaries, under an 8 GiB disk floor | **PASS** — `rc=0`, 608 MiB, 49 `virt-customize` steps, never hit the floor |
| 16 | Golden image's `/etc/machine-id` | `virt-ls -l -a … /etc/` | **PASS** — **0 bytes** (a cluster identity baked into the image is DX-6702) |
| 17 | The 10 reference plugins, and only them | `virt-ls -a … /opt/cni/bin` | **PASS** — `bandwidth bridge firewall host-device host-local ipvlan loopback macvlan portmap tuning`. The 8 excluded ones and `LICENSE`/`README.md` absent |
| 18 | Preflight installed as a COMMAND | `virt-ls -l -a … /usr/local/bin` | **PASS** — `delonix-node-preflight`, `0755`, alongside `delonix` and `delonix-cri` |
| 19 | Provenance in the image | `virt-cat -a … /etc/delonix-image-release` | **PASS** — `DELONIX_CNI_PLUGINS="v1.9.1 (amd64, sha256:b98f74a0f8522f0a)"` and `DELONIX_NET_PROFILES="cilium:1.20.2,calico:3.33.0,flannel:0.28.10,multus:4.3.1"` |
| 20 | Profile modules and sysctls persisted | `virt-cat` of `/etc/modules-load.d/delonix-cni.conf` and `/etc/sysctl.d/delonix-cni.conf` | **PASS** — the 9 modules (`vxlan geneve ipip ip_tables nf_conntrack ip_vs ip_vs_rr ip_vs_wrr ip_vs_sh`) and the 4 sysctls |
| 21 | Network diagnostics in the golden image | `virt-ls` of `/usr/bin` and `/usr/sbin` | **PASS** — `tcpdump`, `ethtool`, `conntrack` |
| 22 | The golden image carries no conflist | `virt-ls -l -a … /etc/cni/net.d` | **PASS** — only `.kubernetes-cni-keep`, 0 bytes, from the `.deb`. Not a `*.conflist`/`*.conf`, and `cni::list_conf_files` filters by extension, so it is invisible to the CNI layer |

### 3.1 Cilium agent CRI requirements — read from the rendered DaemonSet

Extracted from the rendered DaemonSet (what the agent actually asks for):

| the agent asks for | this engine | where |
|---|---|---|
| `privileged: true` (×1) | implemented, and the bootstrap **raises the ceiling** on its nodes | `cluster.rs` (`DELONIX_CRI_CAP_CEILING=all`, drop-in) |
| `SYS_ADMIN` ×5, `NET_ADMIN` ×4, `SYS_MODULE`, `SYS_RESOURCE`, `SYS_PTRACE`, `SYS_CHROOT`, `NET_RAW` | covered by the `all` ceiling | `cap_ceiling.rs` |
| `mountPropagation: Bidirectional` (×1) | implemented → `rshared` | `lifecycle.rs` → `delonix-linux` (`MS_SHARED\|MS_REC`, its own `mount()`) |
| `mountPropagation: HostToContainer` (×4) | implemented → `rslave` | the same |
| `hostNetwork: true` (×3) | implemented; the CNI is skipped | `lifecycle.rs` |
| bpffs at `/sys/fs/bpf` | **checked** by the preflight (not configured) | `dist/delonix-node-preflight.sh` |
| unified cgroup v2 | **checked** by the preflight | the same |

Every piece exists; the D7 run at the top of this page exercised them together
on a two-node cluster.

### NOT RUN

- **Profile × Kubernetes-version matrix.** Only the default version (1.36) is
  named; no combination was exercised.
- **Providers other than libvirt.** Nothing here was run against Proxmox or
  Cloud Hypervisor, and **nothing is extrapolated** from one provider to
  another.
- **Network policy enforcement.** The claim is pending (ADR-0078 #3): only an
  ingress probe on Cilium is recorded; Calico's enforcement and egress policy
  are not measured. Installing a profile **is not** delivering isolation, and
  this page does not claim it.
- **No recorded measurement** on a live cluster for: MTU with large packets,
  agent and node restarts, a partial `ADD` failure and its cleanup by `DEL`,
  leaks after repeated cycles, end-to-end offline install, live bootstrap
  idempotency, and the isolation of Multus secondary interfaces.

## 4. Known limitations

1. **Multi-node is proven on two nodes.** ADR-0078's D7 ran each profile on one
   control-plane node and one worker (see the top of this page).
2. **`ipFamily` only `ipv4`.** `ipv6` and dual-stack are refused (DX-1706) as
   **not implemented**, with ADR-0065 named. For dual-stack today:
   `cni: none` and your own CNI.
3. **Routed dataplanes absent.** `native` and BGP require the surrounding
   network to carry pod routes; this engine does not configure it.
4. **`kubeProxy: none` is a creation-time decision.** It changes `kubeadm init`
   (`skipPhases: addon/kube-proxy`) and cannot be toggled afterward.
5. **Switching CNI on a live cluster is not supported** (DX-6703). The cluster
   stays untouched; the way out is creating another cluster and migrating the
   workloads.
6. **`helm` is a host prerequisite for the Cilium profile.** Its absence is
   a refusal that names the alternatives, never a silent fallback.
7. **The Calico and Flannel images are pinned by tag**, not by digest.
8. **`cni: default` is the node-local bridge only on a single node.** On a
   multi-node kubeadm cluster it resolves to Cilium (see the top of this page),
   because a node-local bridge has no way to route between nodes.
9. **LoadBalancer, BGP and L2 announcements are out of this delivery.** The engine's
   own L4 load balancer (ADR-0066) is built for its `kind: Service` with
   `type: VirtualIP`; nothing here wires BGP or
   L2 announcements, and nothing here creates a second owner of an address
   pool. The boundary holds: pod network (this page), VM network and firewall
   (`guia-rede.md`), apiserver VIP (the HAProxy `cluster kubeadm`
   provisions), and `LoadBalancer` Services (not delivered).

## 5. Diagnosis and recovery

**The cluster does not reach `Ready`.** The bootstrap already failed with the
counts (`agent Ready on A/D nodes; N/E nodes Ready`) and **deleted nothing**:

```bash
delonix cluster network status <name>              # desired vs observed
delonix cluster --name <name> -n kube-system get pods -o wide
delonix cluster --name <name> -n kube-system describe ds <agent>
delonix cluster --name <name> -n kube-system logs -l k8s-app=<agent> --tail=100
ssh delonix@<node> sudo delonix-node-preflight <profile>   # what is missing ON THE NODE
```

**Retrying is how to resume.** `kubectl apply` is idempotent and the
installation converges; `delonix cluster apply -f <manifest>` with the
**same** profile resumes where it stopped. With another profile, DX-6703 and
nothing changes.

**Pods `Pending` with no address.** Almost always a pod CIDR too small for the
nodes — refused today at validation time (DX-1704), but a cluster created
before this release may be in that state.

**Unexplained slowness with large packets.** It is MTU. `ip link show eth0`
inside a pod must show the profile's MTU (1450 on VXLAN over 1500), and
`ping -M do -s <mtu-28>` must succeed while `-s 1500` fragments.

**Updating a profile.** There is no supported path to change a profile's
version on a live cluster in this release. The procedure is the upstream
project's own (`helm upgrade`/`kubectl apply`), outside the engine, and
remains **outside** what this page guarantees.
