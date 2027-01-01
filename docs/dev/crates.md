# The crates

**Before you read:** [Architecture](architecture.md), above all [Layers and the allowed direction](architecture.md#layers-and-the-allowed-direction).

This page is the map you keep open while reading the code. The table below is
generated from `Cargo.toml` and `scripts/arch_fitness.py`; everything after it is
written by hand, and every pointer (`path:symbol`) was read in the tree before it
was written down. Where a claim could not be confirmed it is not here. After it you can find the
crate that owns a change, the files to read first in it, and the traps it has already paid for.

How to use it:

- Find the crate that owns what you want to change (layer first, see
  [Architecture](architecture.md) for why the layers exist and which
  direction a dependency may point).
- Read its **Start reading at** list in order, then its **Gotchas**: each one is a
  trap this code base has already paid for, and the comment that records it is
  still in the file.
- Before you add a `use delonix_…` line, check the table: an edge that is not in
  the "Depends on" column will fail `scripts/arch_fitness.py` unless it goes in the
  allowed direction.

Two conventions you will meet everywhere:

- **Pure versus effect.** Contexts and foundation crates decide; adapters touch the
  kernel, the disk, a subprocess or the network. When a use case in a context needs
  an effect, it declares a *port* (a trait) and an adapter implements it. Ports are
  wired to adapters and providers by the composition roots: the `delonix-engine`
  assembly crate, which every binary mounts, and the binaries themselves (the
  `delonix` CLI still registers the configured remote providers).
- **"Talks to" means the mechanism, not just the dependency.** A crate may depend on
  another and still reach it by running the `delonix` binary as a subprocess (the
  CRI and the local management API do this for anything that forks), or by writing
  a line on a unix control socket (the network holder).

## Reference table

<!-- dev-docs:begin crates-table -->
| Crate | Layer | Path | Binaries | Depends on (engine crates) | Used by |
|---|---|---|---|---|---|
| `delonix-model` | Foundation | `crates/foundation/delonix-model` | — | — | `delonix-bin`, `delonix-compute`, `delonix-cri`, `delonix-cri-bin`, `delonix-engine`, `delonix-host`, `delonix-linux`, `delonix-machine`, `delonix-mcp`, `delonix-mcp-bin`, `delonix-mgmt`, `delonix-mgmt-bin`, `delonix-networking`, `delonix-node`, `delonix-node-api`, `delonix-node-api-bin`, `delonix-oci`, `delonix-pool-helper`, `delonix-provider-cloud-hypervisor`, `delonix-provider-libvirt`, `delonix-provider-opnsense`, `delonix-provider-powerdns`, `delonix-provider-proxmox`, `delonix-provider-truenas`, `delonix-release`, `delonix-scanner`, `delonix-sdn`, `delonix-security`, `delonix-stack`, `delonix-state`, `delonix-storage`, `delonix-storage-helper`, `delonix-vm`, `delonix-volume` |
| `delonix-net-rules` | Foundation | `crates/foundation/delonix-net-rules` | — | — | `delonix-bin`, `delonix-compute`, `delonix-networking`, `delonix-sdn` |
| `delonix-spiffe` | Foundation | `crates/foundation/delonix-spiffe` | — | — | — |
| `delonix-compute` | Contexts | `crates/contexts/delonix-compute` | — | `delonix-model`, `delonix-net-rules`, `delonix-node` | `delonix-bin`, `delonix-cri`, `delonix-cri-bin`, `delonix-engine`, `delonix-linux`, `delonix-mcp`, `delonix-mcp-bin`, `delonix-mgmt`, `delonix-mgmt-bin`, `delonix-node-api`, `delonix-node-api-bin`, `delonix-oci`, `delonix-provider-cloud-hypervisor`, `delonix-provider-libvirt`, `delonix-provider-opnsense`, `delonix-provider-proxmox`, `delonix-sdn`, `delonix-state`, `delonix-vm`, `delonix-volume` |
| `delonix-networking` | Contexts | `crates/contexts/delonix-networking` | — | `delonix-model`, `delonix-net-rules` | `delonix-bin`, `delonix-provider-opnsense`, `delonix-provider-proxmox`, `delonix-sdn` |
| `delonix-node` | Contexts | `crates/contexts/delonix-node` | — | `delonix-model` | `delonix-bin`, `delonix-compute`, `delonix-cri`, `delonix-linux`, `delonix-mcp`, `delonix-mcp-bin`, `delonix-mgmt`, `delonix-mgmt-bin`, `delonix-node-api`, `delonix-node-api-bin`, `delonix-oci`, `delonix-provider-cloud-hypervisor`, `delonix-provider-libvirt`, `delonix-sdn`, `delonix-security`, `delonix-state`, `delonix-vm`, `delonix-volume` |
| `delonix-security` | Contexts | `crates/contexts/delonix-security` | — | `delonix-model`, `delonix-node` | `delonix-bin`, `delonix-cri`, `delonix-node-api` |
| `delonix-stack` | Contexts | `crates/contexts/delonix-stack` | — | `delonix-model` | `delonix-bin`, `delonix-node-api` |
| `delonix-storage` | Contexts | `crates/contexts/delonix-storage` | — | `delonix-model` | `delonix-bin`, `delonix-node-api`, `delonix-pool-helper`, `delonix-provider-btrfs`, `delonix-provider-ceph`, `delonix-provider-lvm`, `delonix-provider-zfs`, `delonix-storage-helper`, `delonix-volume` |
| `delonix-host` | Adapters | `crates/adapters/delonix-host` | — | `delonix-model` | `delonix-bin`, `delonix-cri`, `delonix-cri-bin`, `delonix-linux`, `delonix-mcp`, `delonix-mcp-bin`, `delonix-mgmt`, `delonix-mgmt-bin`, `delonix-node-api`, `delonix-node-api-bin`, `delonix-oci`, `delonix-provider-libvirt`, `delonix-sdn`, `delonix-state`, `delonix-vm` |
| `delonix-linux` | Adapters | `crates/adapters/delonix-linux` | — | `delonix-compute`, `delonix-host`, `delonix-model`, `delonix-node`, `delonix-state` | `delonix-bin`, `delonix-cri-bin`, `delonix-engine`, `delonix-node-api-bin` |
| `delonix-oci` | Adapters | `crates/adapters/delonix-oci` | — | `delonix-compute`, `delonix-host`, `delonix-model`, `delonix-node`, `delonix-state` | `delonix-bin`, `delonix-cri-bin`, `delonix-engine`, `delonix-node-api-bin`, `delonix-scanner` |
| `delonix-pool-helper` | Adapters | `crates/adapters/delonix-pool-helper` | — | `delonix-model`, `delonix-storage` | `delonix-bin`, `delonix-node-api`, `delonix-storage-helper` |
| `delonix-release` | Adapters | `crates/adapters/delonix-release` | — | `delonix-model` | `delonix-bin`, `delonix-machine` |
| `delonix-scanner` | Adapters | `crates/adapters/delonix-scanner` | — | `delonix-model`, `delonix-oci` | `delonix-bin`, `delonix-cri-bin`, `delonix-engine`, `delonix-node-api-bin` |
| `delonix-sdn` | Adapters | `crates/adapters/delonix-sdn` | — | `delonix-compute`, `delonix-host`, `delonix-model`, `delonix-net-rules`, `delonix-networking`, `delonix-node`, `delonix-state` | `delonix-bin`, `delonix-cri-bin`, `delonix-engine`, `delonix-node-api-bin` |
| `delonix-state` | Adapters | `crates/adapters/delonix-state` | — | `delonix-compute`, `delonix-host`, `delonix-model`, `delonix-node` | `delonix-bin`, `delonix-engine`, `delonix-linux`, `delonix-node-api-bin`, `delonix-oci`, `delonix-sdn`, `delonix-vm`, `delonix-volume` |
| `delonix-telemetry` | Adapters | `crates/adapters/delonix-telemetry` | — | — | `delonix-bin`, `delonix-cri`, `delonix-cri-bin`, `delonix-engine`, `delonix-mcp-bin`, `delonix-mgmt`, `delonix-mgmt-bin`, `delonix-node-api-bin` |
| `delonix-vm` | Adapters | `crates/adapters/delonix-vm` | — | `delonix-compute`, `delonix-host`, `delonix-model`, `delonix-node`, `delonix-provider-cloud-hypervisor`, `delonix-provider-libvirt`, `delonix-state` | `delonix-bin`, `delonix-engine` |
| `delonix-volume` | Adapters | `crates/adapters/delonix-volume` | — | `delonix-compute`, `delonix-model`, `delonix-node`, `delonix-state`, `delonix-storage` | `delonix-bin`, `delonix-engine`, `delonix-node-api-bin`, `delonix-storage-helper` |
| `delonix-warm` | Adapters | `crates/adapters/delonix-warm` | — | — | `delonix-bin`, `delonix-cri-bin` |
| `delonix-provider-btrfs` | Providers | `crates/providers/delonix-provider-btrfs` | — | `delonix-storage` | `delonix-bin`, `delonix-storage-helper` |
| `delonix-provider-ceph` | Providers | `crates/providers/delonix-provider-ceph` | — | `delonix-storage` | `delonix-bin`, `delonix-node-api-bin`, `delonix-storage-helper` |
| `delonix-provider-cloud-hypervisor` | Providers | `crates/providers/delonix-provider-cloud-hypervisor` | — | `delonix-compute`, `delonix-model`, `delonix-node` | `delonix-vm` |
| `delonix-provider-libvirt` | Providers | `crates/providers/delonix-provider-libvirt` | — | `delonix-compute`, `delonix-host`, `delonix-model`, `delonix-node` | `delonix-vm` |
| `delonix-provider-lvm` | Providers | `crates/providers/delonix-provider-lvm` | — | `delonix-storage` | `delonix-bin`, `delonix-storage-helper` |
| `delonix-provider-opnsense` | Providers | `crates/providers/delonix-provider-opnsense` | — | `delonix-compute`, `delonix-model`, `delonix-networking` | `delonix-bin`, `delonix-node-api-bin` |
| `delonix-provider-powerdns` | Providers | `crates/providers/delonix-provider-powerdns` | — | `delonix-model` | `delonix-bin` |
| `delonix-provider-proxmox` | Providers | `crates/providers/delonix-provider-proxmox` | — | `delonix-compute`, `delonix-model`, `delonix-networking` | `delonix-bin`, `delonix-node-api-bin` |
| `delonix-provider-truenas` | Providers | `crates/providers/delonix-provider-truenas` | — | `delonix-model` | `delonix-bin` |
| `delonix-provider-vz` | Providers | `crates/providers/delonix-provider-vz` | — | — | `delonix-machine` |
| `delonix-provider-wsl` | Providers | `crates/providers/delonix-provider-wsl` | — | — | `delonix-machine` |
| `delonix-provider-zfs` | Providers | `crates/providers/delonix-provider-zfs` | — | `delonix-storage` | `delonix-bin`, `delonix-storage-helper` |
| `delonix-cri` | Interfaces | `crates/interfaces/delonix-cri` | — | `delonix-compute`, `delonix-host`, `delonix-model`, `delonix-node`, `delonix-security`, `delonix-telemetry` | `delonix-cri-bin` |
| `delonix-mcp` | Interfaces | `crates/interfaces/delonix-mcp` | — | `delonix-compute`, `delonix-host`, `delonix-mgmt`, `delonix-model`, `delonix-node` | `delonix-mcp-bin` |
| `delonix-mgmt` | Interfaces | `crates/interfaces/delonix-mgmt` | — | `delonix-compute`, `delonix-host`, `delonix-model`, `delonix-node`, `delonix-telemetry` | `delonix-bin`, `delonix-mcp`, `delonix-mgmt-bin` |
| `delonix-node-api` | Interfaces | `crates/interfaces/delonix-node-api` | — | `delonix-compute`, `delonix-host`, `delonix-model`, `delonix-node`, `delonix-pool-helper`, `delonix-security`, `delonix-stack`, `delonix-storage` | `delonix-bin`, `delonix-node-api-bin` |
| `delonix-engine` | Assembly | `crates/assembly/delonix-engine` | — | `delonix-compute`, `delonix-linux`, `delonix-model`, `delonix-oci`, `delonix-scanner`, `delonix-sdn`, `delonix-state`, `delonix-telemetry`, `delonix-vm`, `delonix-volume` | `delonix-bin`, `delonix-cri-bin`, `delonix-mcp-bin`, `delonix-mgmt-bin`, `delonix-node-api-bin` |
| `delonix-bin` | Binaries | `bins/delonix` | `delonix` | `delonix-compute`, `delonix-engine`, `delonix-host`, `delonix-linux`, `delonix-mgmt`, `delonix-model`, `delonix-net-rules`, `delonix-networking`, `delonix-node`, `delonix-node-api`, `delonix-oci`, `delonix-pool-helper`, `delonix-provider-btrfs`, `delonix-provider-ceph`, `delonix-provider-lvm`, `delonix-provider-opnsense`, `delonix-provider-powerdns`, `delonix-provider-proxmox`, `delonix-provider-truenas`, `delonix-provider-zfs`, `delonix-release`, `delonix-scanner`, `delonix-sdn`, `delonix-security`, `delonix-stack`, `delonix-state`, `delonix-storage`, `delonix-telemetry`, `delonix-vm`, `delonix-volume`, `delonix-warm` | — |
| `delonix-cri-bin` | Binaries | `bins/delonix-cri-bin` | `delonix-cri` | `delonix-compute`, `delonix-cri`, `delonix-engine`, `delonix-host`, `delonix-linux`, `delonix-model`, `delonix-oci`, `delonix-scanner`, `delonix-sdn`, `delonix-telemetry`, `delonix-warm` | — |
| `delonix-machine` | Binaries | `bins/delonix-machine` | `delonix-machine` | `delonix-model`, `delonix-provider-vz`, `delonix-provider-wsl`, `delonix-release` | — |
| `delonix-mcp-bin` | Binaries | `bins/delonix-mcp-bin` | `delonix-mcp` | `delonix-compute`, `delonix-engine`, `delonix-host`, `delonix-mcp`, `delonix-model`, `delonix-node`, `delonix-telemetry` | — |
| `delonix-mgmt-bin` | Binaries | `bins/delonix-mgmt-bin` | `delonix-mgmt` | `delonix-compute`, `delonix-engine`, `delonix-host`, `delonix-mgmt`, `delonix-model`, `delonix-node`, `delonix-telemetry` | — |
| `delonix-node-api-bin` | Binaries | `bins/delonix-node-api-bin` | `delonix-node-api` | `delonix-compute`, `delonix-engine`, `delonix-host`, `delonix-linux`, `delonix-model`, `delonix-node`, `delonix-node-api`, `delonix-oci`, `delonix-provider-ceph`, `delonix-provider-opnsense`, `delonix-provider-proxmox`, `delonix-scanner`, `delonix-sdn`, `delonix-state`, `delonix-telemetry`, `delonix-volume` | — |
| `delonix-storage-helper` | Binaries | `bins/delonix-storage-helper` | `delonix-storage-helper` | `delonix-model`, `delonix-pool-helper`, `delonix-provider-btrfs`, `delonix-provider-ceph`, `delonix-provider-lvm`, `delonix-provider-zfs`, `delonix-storage`, `delonix-volume` | — |
<!-- dev-docs:end crates-table -->

## Foundation

Foundation crates carry no mechanism: pure types and rules. They may depend only on
other foundation crates. The persisted `Container` and `Vm` records are not here
(they belong to `delonix-compute`), and the files that hold records are read and
written by the `delonix-state` adapter.

### `delonix-model`

**Purpose.** The part of the model any layer can name without depending on a
mechanism: the engine's shared `Error` type with the stable `DX_*` code of each
variant, the generated workload names, and the mapping from an `Error` to a process
exit code, the numbered `DX-CDNN` code dictionary, the secret model (what a
secret is and what a valid name and key look like), and the records
that are plain data: a workload's `Status`, the per-container firewall
(`ContainerFw`, `FwRule` and the pure validators `fw_proto_ok`, `fw_port_ok`,
`fw_src_ok`), `default_namespace`, and the compile-time lifecycle `typestate`. Pure —
no I/O, no process state (crate doc). The `Container` and `Vm` records that use these
types are in `delonix-compute`; the files that store records are in `delonix-state`.

**Key modules**

| Module | Responsibility |
|---|---|
| `error` | `Error`, `Result`, and `Error::code` (the `DX_*` string of each variant) |
| `exitcode` | exit-code classes (`NOT_RUNNING`, `NOT_FOUND`, `CONFLICT`, …) and `for_error` |
| `names` | default names (`derived_name`, `random_name`) |
| `codes` | the dictionary of numbered codes `DX-CDNN` (ADR-0043): class digit, domain digit, number |
| `secret` | `Secret` and the pure rules `valid_name`, `valid_env_key`, `parse_env_file`; the encrypted store is `delonix-state` |
| `records` | `Status` (`from_wait`, `is_terminal`, `exit_code`), `ContainerFw`/`FwRule`, `fw_proto_ok`/`fw_port_ok`/`fw_src_ok`, `default_namespace` |
| `typestate` | compile-time lifecycle phases `Phase<Created/Running/Stopped>`; illegal transitions do not compile |

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `Error::code` | the stable machine code (`DX_*`) of an error | `crates/foundation/delonix-model/src/error.rs:code` |
| `exitcode::for_error` | the one place an `Error` becomes an exit code | `crates/foundation/delonix-model/src/exitcode.rs:for_error` |
| `exitcode::merge` | the code for a batch of results | `crates/foundation/delonix-model/src/exitcode.rs:merge` |
| `names::derived_name` | deterministic name from an id | `crates/foundation/delonix-model/src/names.rs:derived_name` |
| `secret::Secret`, `secret::parse_env_file` | the secret record and the `KEY=value` file parser, used by `delonix-compute` without depending on an adapter | `crates/foundation/delonix-model/src/secret.rs` |
| `records::Status` | lifecycle state of a workload | `crates/foundation/delonix-model/src/records.rs:Status` |
| `records::ContainerFw`, `records::FwRule` | the persisted per-container firewall; `delonix-sdn` applies it with nftables | `crates/foundation/delonix-model/src/records.rs` |
| `typestate::Phase` | typed lifecycle phases | `crates/foundation/delonix-model/src/typestate.rs:Phase` |

**Talks to.** No other engine crate: it is a root of the graph, and every other
engine crate that returns the shared error imports it from here. The CLI re-exports `exitcode` and `names` as
`cmd::exitcode` and `cmd::names`
(`bins/delonix/src/cmd/mod.rs`).

**Notable external dependencies.** `thiserror` (the `Error` derive), `serde_json`
(the `Error::Json` variant wraps `serde_json::Error`) and `serde` (the `Secret`
derive).

**Tests.** Inline unit tests (`codes`, `error`, `exitcode`, `names`, `typestate`)
and a doc-test in `src/typestate.rs`.

**Start reading at.** `src/exitcode.rs` (its module doc explains why classes exist),
then `src/records.rs`, then `src/names.rs`.

**Gotchas.**

- The `match` in `for_error` is exhaustive on purpose: a new `Error` variant must
  be classified here or the build fails.
- Two import paths reach the same type: `delonix_model::records::FwRule` and
  `delonix_sdn::FwRule` (a re-export, `crates/adapters/delonix-sdn/src/lib.rs`). They
  are one type, so both compile; `grep` for both paths when you look for callers.

### `delonix-net-rules`

**Purpose.** Network rules that can be computed without touching the kernel:
bridge names, IP derivation inside a prefix, the `Cidr` value type, label
matching, parsing of `iptables-save` output. It has **zero dependencies**, so any
caller can compile the same rules the engine uses. It deliberately excludes
anything that reads shared state (IP allocation reads the IPAM registry, so it
stays in `delonix-sdn`).

**Key modules.** A single `lib.rs`.

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `Cidr` | IPv4 prefix type, no external crate | `crates/foundation/delonix-net-rules/src/lib.rs:Cidr` |
| `bridge_name` | the one formula for a network's bridge device name | `crates/foundation/delonix-net-rules/src/lib.rs:bridge_name` |
| `derive_ip_in`, `valid_ip_in_subnet` | preferred address for an id, and membership check | `crates/foundation/delonix-net-rules/src/lib.rs` |
| `matches_labels` | label selector matching (used by `kind: Service`) | `crates/foundation/delonix-net-rules/src/lib.rs:matches_labels` |
| `parse_overlay_peer` | parse an overlay peer spec | `crates/foundation/delonix-net-rules/src/lib.rs:parse_overlay_peer` |

**Talks to.** Nothing. `delonix-sdn` re-exports its items, so callers of
`delonix_sdn::Cidr` etc. keep compiling.

**Notable external dependencies.** None.

**Tests.** Inline unit tests.

**Start reading at.** `src/lib.rs` — the module doc lists what was left out and why.

**Gotchas.** Parts of the module doc are still in Portuguese (LANG-01 debt); the
code is the reference.

### `delonix-spiffe`

**Purpose.** The node's SPIFFE identity as rustls material (ADR-0102). It turns the
three PEM artefacts a SPIFFE authority delivers — the X.509-SVID chain, its private
key and the trust bundle — into a rustls `ServerConfig`/`ClientConfig` that
**presents** the node's SVID and **verifies** a peer's SVID by its
`spiffe://<trust-domain>/<path>` id. An external authority such as SPIRE can be the
issuer with no product-specific code; `self_signed` mints an SVID of the same shape,
so the engine's own CA stays a first-class fallback on the same code path (crate
doc). It is **not** a SPIRE agent nor the Workload API: no resident process, no
rotation loop, and no transport of its own.

**Key modules.** `id` (`SpiffeId`), `material` (`SvidMaterial`, `TrustBundle`),
`config` (`server_config`, `client_config`, `self_signed`), `verify` (`PeerPolicy`),
`san` (`uri_sans`).

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `SpiffeId::parse` | a validated `spiffe://` id | `crates/foundation/delonix-spiffe/src/id.rs:SpiffeId` |
| `server_config`, `client_config` | rustls configs that present the SVID and verify the peer | `crates/foundation/delonix-spiffe/src/config.rs` |
| `self_signed` | an SVID and bundle minted by the node itself | `crates/foundation/delonix-spiffe/src/config.rs:self_signed` |
| `PeerPolicy` | which peer is accepted: one exact id, or any id in a trust domain | `crates/foundation/delonix-spiffe/src/verify.rs:PeerPolicy` |

**Talks to.** No engine crate, and no engine crate depends on it yet (see the
reference table).

**Notable external dependencies.** `rustls`, `rustls-webpki`, `rcgen` (all with
`ring`); `tokio`/`tokio-rustls` only as dev-dependencies, for the handshake test.

**Tests.** Inline unit tests, a doc-test in the crate doc, and
`crates/foundation/delonix-spiffe/tests/handshake.rs` (a real mTLS handshake).

**Start reading at.** The crate doc in `src/lib.rs`, then `src/config.rs`, then
`src/verify.rs`.

## Contexts

A context owns a domain's decisions and the ports its use cases need. No context
mounts, spawns or configures the network; `delonix-node` is the one that reads the
host directly (`/proc`, `/sys`, `kill(pid, 0)`). The `SO_PEERCRED` check and the
other process-and-file mechanism are in the `delonix-host` adapter.

### `delonix-compute`

**Purpose.** The Compute context (`compute.delonix.io`): the records the engine
persists for a container and a VM (`Container`, `Vm`, and what they carry — `Mount`,
health checks, cgroup placement, extra networks, disks and NICs), the run
specification every entry point translates into (`RunOpts`), and the `container run`
use case as pure steps over ports — preflight, resolve, build the record, wire the
network, start. It also holds the Pod specification types and their translation to
`RunOpts`, the workload IPv4 range, and the VM use
cases (`vm::VmEngine`: create, stop, start, status, list, remove and the day-2 verbs).
It does **not** spawn processes, pull images or configure networks; it
calls traits that adapters implement.

**Key modules**

| Module | Responsibility |
|---|---|
| `record` (private, re-exported at the crate root) | `Container`, `Vm`, `Mount`, `HealthConfig`/`Health`/`HealthState`, `CgroupParent`, `KubeCgroupParent`/`KubeCgroupDriver`, `ExtraNet`, the VM types (`CpuTopology`, `ExtraDisk`, `ExtraNic`, `VmVolume`, `VmBootSpec`), `DELONIX_SLICE`, `safe_cgroup_segment` |
| `workload_net` | the workload IPv4 range (`is_workload_ipv4`), defined once |
| `run_opts` | `RunOpts`, the one run specification |
| `preflight` | refuse flag combinations that mean nothing, before any effect |
| `run` | `resolve_run` (through ports) and `build_record` (pure) |
| `network` | the network phase: `attach_custom_network`, `wire_network` |
| `launch` | `Launch` intent, `WorkloadRuntime` port, `start` use case, restart policy |
| `ports` | `WorkloadImages`, `WorkloadVolumes`, `DeviceResolver`, `RunHost`, `WorkloadNetwork`, `VmNetwork`, `ImageDefaultsReader`, `ProcessLeaves`, and the three ports of the VM use cases: `VmBackends` (the backend registry, as the use cases see it), `LocalDiskImages` (the local overlay), `SeedBuilder` (the NoCloud seed) |
| `vm` | the VM use cases as methods of `VmEngine<'a, R, B, D, S>`, which receives the state root, a `StateRepository<Vm>`, the three ports above and the optional `VmNetwork`; and the pure halves they use (`valid_vm_name`, `vm_namespace_of`, `admission_verdict`, `resolve_required_capabilities`, `boot_spec_of`/`config_from`, `adopt_pid_starttime`/`argv_is_vmm_for`) |
| `pod` | Pod spec types and `pod_to_run_opts`/`container_to_run_opts` |
| `notice` | `Notice`, a warning returned as data instead of printed |
| `capability`, `capability_host` | the versioned capability catalog (ADR-0050): `Capability`, `CapabilityState`, `ProviderReport`, `CATALOG_VERSION`; and the one "is this tool on `PATH`" probe every provider report reuses |
| `vm_backend`, `vm_error`, `vm_firewall` | the `VmBackend` port with `VmConfig`, `BackendRegistration`/`BackendFactory`, the VM error groups and the per-VM firewall policy (ADR-0052), re-exported by `delonix-vm` |
| `vm_provider` | the VM provider port of ADR-0044: `VmSpec`, `Extensions`, `Provider`, `VmProvider` |
| `vm_registry` | the VM backend registry: `seed`, `register_backend`, `select_backend`, auto-detection, `backend_for`, `mac_for`, and the process-wide `set_network`/`set_process_leaves` the composition root fills |
| `system_container` | the system-container provider port of ADR-0058 (`SystemContainerSpec`, `SystemContainerProvider`: create, start, stop, destroy, observe, resize, snapshots, `grow_rootfs`, backups, `clone_as`, `move_to`, firewall) — a system container is not a `Container` |

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `Container` | the container record everything reads and writes | `crates/contexts/delonix-compute/src/app/record.rs:Container` |
| `Vm` | the VM record | `crates/contexts/delonix-compute/src/app/record.rs:Vm` |
| `KubeCgroupParent::parse` | validation of the cgroup parent the kubelet sends | `crates/contexts/delonix-compute/src/app/record.rs:KubeCgroupParent` |
| `DELONIX_SLICE` | the root-mode cgroup slice | `crates/contexts/delonix-compute/src/app/record.rs:DELONIX_SLICE` |
| `RunOpts` | the run specification | `crates/contexts/delonix-compute/src/domain/run_opts.rs:RunOpts` |
| `preflight::check_run_opts` | pure refusal of impossible combinations | `crates/contexts/delonix-compute/src/domain/preflight.rs:check_run_opts` |
| `run::resolve_run` | resolve image, volumes, devices, user, defaults through ports | `crates/contexts/delonix-compute/src/app/run.rs:resolve_run` |
| `run::build_record` | turn spec + resolution into a `Container` (pure) | `crates/contexts/delonix-compute/src/app/run.rs:build_record` |
| `network::wire_network` | publish ports, record network/IP, namespace isolation, shaping — before start | `crates/contexts/delonix-compute/src/app/network.rs:wire_network` |
| `launch::start` | supervised or direct start, and cleanup of a start that never happened | `crates/contexts/delonix-compute/src/domain/launch.rs:start` |
| `launch::WorkloadRuntime` | port that turns a `Launch` into a process | `crates/contexts/delonix-compute/src/domain/launch.rs:WorkloadRuntime` |
| `ports::WorkloadNetwork` | port for attach/publish/firewall/shaping | `crates/contexts/delonix-compute/src/app/ports.rs:WorkloadNetwork` |
| `ports::VmNetwork` | port for a VM tap on the rootless network | `crates/contexts/delonix-compute/src/app/ports.rs:VmNetwork` |
| `vm::VmEngine` | the VM use cases over injected ports; never opens a store, runs a command or names a backend | `crates/contexts/delonix-compute/src/app/vm.rs:VmEngine` |
| `vm::valid_vm_name` | name validation at the engine boundary (re-exported by `delonix-vm`) | `crates/contexts/delonix-compute/src/app/vm.rs:valid_vm_name` |
| `ports::VmBackends`, `ports::LocalDiskImages`, `ports::SeedBuilder` | what the VM use cases ask of the backend registry, of `qemu-img` and of `cloud-localds` | `crates/contexts/delonix-compute/src/app/ports.rs` |

**Talks to.** Only `delonix-model` and `delonix-node` (`safe_to_signal` for the
records, `generate_id` in tests; `proc_starttime` and `mem_available_mib` for the VM use
cases), by direct call. Everything else arrives through its
ports, implemented in adapters:

| Port | Implemented by |
|---|---|
| `WorkloadImages` | `crates/adapters/delonix-oci/src/run_images.rs:HostImages` |
| `WorkloadVolumes` | `crates/adapters/delonix-volume/src/lib.rs:HostVolumes` |
| `DeviceResolver` | `crates/adapters/delonix-linux/src/cdi.rs:HostDevices` |
| `RunHost` | `crates/adapters/delonix-linux/src/run_host.rs:HostRuntime` |
| `WorkloadRuntime` | `crates/adapters/delonix-linux/src/workload.rs:HostWorkload` |
| `WorkloadNetwork` | `crates/adapters/delonix-sdn/src/run_network.rs:HostNetwork` |
| `VmNetwork` | `crates/adapters/delonix-sdn/src/vm_network.rs:HostVmNetwork` |
| `ImageDefaultsReader` | `crates/adapters/delonix-vm/src/local_ports.rs:VmImageJsonDefaults` |
| `ProcessLeaves` | `crates/adapters/delonix-linux/src/lib.rs:HostProcessLeaves` |
| `VmBackends` | `crates/adapters/delonix-vm/src/local_ports.rs:RegistryBackends` (over the backend registry, `crates/contexts/delonix-compute/src/app/vm_registry.rs`) |
| `LocalDiskImages` | `crates/adapters/delonix-vm/src/local_ports.rs:QemuImgDisks` |
| `SeedBuilder` | `crates/adapters/delonix-vm/src/local_ports.rs:CloudLocaldsSeed` |
| `StateRepository<Vm>` | `delonix_state::JsonStore<Vm>`, handed in by `delonix-vm` (`engine` in `crates/adapters/delonix-vm/src/lib.rs`) |

**Notable external dependencies.** `serde`, `schemars` (Cargo.toml comment: the
spec types derive their JSON Schema next to their definition, so the published
schema cannot drift from the types).

**Tests.** Inline unit tests with fake port implementations (`FakeNet`,
`FakeRuntime`, `Fake` in `network.rs`, `launch.rs`, `run.rs`) — the use case is
tested without a kernel. `vm::tests` does the same for the VM use cases: an in-memory
store, a backend that records the calls it gets, and a fake disk and seed.

**Start reading at.** `src/app/record.rs` (the `Container` and `Vm` structs), then
`src/app/ports.rs`, then `src/app/run.rs`, then `src/domain/launch.rs`. For VMs,
`src/app/vm.rs` (`VmEngine::create_with`) and `src/app/vm_registry.rs` (the backend
registry: `seed`, `register_backend`, auto-detection, `backend_for`).

**Gotchas.**

- `Container.userns` says whether the container **created** its own user
  namespace, not whether it runs in a different one. Workloads that join the
  network holder's user namespace have `userns = false` and are still in a
  different user namespace than the caller. `mount_live` in `delonix-linux`
  records this and always opens the `user` namespace instead of trusting the field
  (`crates/adapters/delonix-linux/src/lib.rs:mount_live`).
- `Container.ip` is the address on the **primary** network only; a multi-homed
  container has more (see the `NetPlan` doc comment in
  `crates/adapters/delonix-sdn/src/infra.rs` and `apply_firewall_all`, which exists
  because firewalling only the primary IP was bypassable).
- `Container::cgroup()` is the static root-mode path. For a running rootless
  container the real cgroup is read from `/proc/<pid>/cgroup` by
  `delonix_linux::live_cgroup`.
- `app/record.rs`'s module doc still says the records "came out of
  `delonix-runtime-core`", a crate that no longer exists. The module list above is the
  reference.

- The image port is `delonix_compute::ports::WorkloadImages`; `delonix_oci::ImageStore`
  is the concrete store (a struct), and `HostImages` adapts the second to the first.
- `wire_network` must run **before** `launch::start`; its module doc records that a
  supervised `-d` otherwise missed the network settings.
- The use cases are **generic** over their ports (`resolve_run<I, S, D, H>`,
  `VmEngine<'a, R, B, D, S>`), not handed `&dyn` ports: `StateRepository<T>` has a generic
  method (`update<F>`), so it cannot be a trait object.
- A context never runs a program. `scripts/arch_fitness.py` counts `Command::new` under
  `crates/contexts/` (`context_spawns`, baseline 0): the VM use cases could move here only
  because `qemu-img` and `cloud-localds` went behind `LocalDiskImages` and `SeedBuilder`.

### `delonix-node`

**Purpose.** The node context (crate doc, ADR-0040 D2.2): the node's own concerns
that more than one crate needs and would otherwise copy — the append-only event log,
the virtualisation and host checks, and the questions asked of the host and of
processes (the clock, the user namespace, pid liveness, a fresh id). The
process-and-filesystem mechanism — atomic writes, `flock`, the dispatch contract and the
`SO_PEERCRED` check — is in the [`delonix-host`](#delonix-host) adapter. It does **not** create processes, mount, or configure the network, and
holds no workload record.

**Key modules**

| Module | Responsibility |
|---|---|
| `host` (private, re-exported at the crate root) | `now_unix`, `in_initial_userns`, `initial_uid_map`, `is_rootless`, `fmt_local_ts`, `is_alive`, `proc_starttime`, `safe_to_signal`, `generate_id`, `own_exe` (this binary's own path, the one re-execs use), `mem_available_mib` (the host's `MemAvailable`, read for the VM admission check) |
| `events` | append-only `events.jsonl` event log (`emit`, `read`, `read_from`, `size`) |
| `alloc_tuning` | allocator tuning for the processes that outlive a command (the servers) |
| `virt` | virtualization/virtio detection from `/sys` and `/proc` (`detect`, `blk_scheduler`, `set_blk_scheduler_none`) |

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `events::emit` | append one event line | `crates/contexts/delonix-node/src/app/events.rs:emit` |
| `is_alive`, `proc_starttime`, `safe_to_signal` | pid checks that survive pid recycling | `crates/contexts/delonix-node/src/app/host.rs` |
| `in_initial_userns`, `is_rootless` | whether uid 0 here is the host's root | `crates/contexts/delonix-node/src/app/host.rs` |
| `generate_id`, `now_unix` | a 16-hex-digit id, seconds since the epoch | `crates/contexts/delonix-node/src/app/host.rs` |
| `dispatch::check_version`, `dispatch::cli_bin` | how `delonix-cri`/`-mgmt`/`-mcp` refuse a mismatched release and find the `delonix` CLI to run back | `crates/adapters/delonix-host/src/dispatch.rs` |
| `peer_cred::peer_uid` | the uid on the other end of a unix socket | `crates/adapters/delonix-host/src/peer_cred.rs:peer_uid` |

**Talks to.** `delonix-model` only (per `Cargo.toml`). No subprocesses: detection
reads `/sys` and `/proc` directly, and `is_alive` uses `kill(pid, 0)`.

**Notable external dependencies.** `serde`/`serde_json` (the event lines), `libc`.

**Tests.** Inline `#[cfg(test)]` modules in `src/app/`; no `tests/` directory.

**Start reading at.** `src/lib.rs` (the re-exports), then `src/app/host.rs`, then
`src/app/events.rs`.

**Gotchas.**

- `geteuid() == 0` is not "root on the host": use `in_initial_userns` (its doc
  comment records two places that took the root path inside a nested user namespace).
- In `src/app/host.rs` the rustdoc of `is_alive` begins with a paragraph about the `Vm`
  record, left behind by the split; the one-line sentence after it is the function's
  real documentation.

### `delonix-stack`

**Purpose.** The Stack context (`core.delonix.io`): the table of Kinds and their
facts, the three-way reconciler that plans a manifest against what exists, and the
revision history of an apply. Planning is pure — nothing here opens a store of a
concrete resource or runs a command (crate doc). Loading manifests and applying
each Kind stay in the CLI.

**Key modules**

| Module | Responsibility |
|---|---|
| `kinds` | Kind name constants and `KindFacts` (domain, form, converges, teardown, namespaced, presence) |
| `reconcile` | `Desired`/`Actual`/`Change`, `plan`, the ownership label and last-applied annotation |
| `revision` | record and list apply revisions (for rollback) |
| `condition` | the `Condition` type |

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `kinds::facts`, `kinds::stack_kinds`, `kinds::converges` | the single table the CLI consults per Kind | `crates/contexts/delonix-stack/src/domain/kinds.rs` |
| `reconcile::plan` | desired vs actual → `Vec<Change>` | `crates/contexts/delonix-stack/src/app/reconcile.rs:plan` |
| `reconcile::STACK_LABEL`, `LAST_APPLIED` | ownership label and three-way diff annotation | `crates/contexts/delonix-stack/src/app/reconcile.rs` |
| `reconcile::hot_fields_for` | which field changes can be applied live | `crates/contexts/delonix-stack/src/app/reconcile.rs:hot_fields_for` |
| `reconcile::is_hot_change` | whether one field change converges live: a hot field always, a grow-only field (today `SystemContainer.rootfs`) only when the number does not shrink | `crates/contexts/delonix-stack/src/app/reconcile.rs:is_hot_change` |
| `revision::record`, `revision::list` | apply history | `crates/contexts/delonix-stack/src/app/revision.rs` |

**Talks to.** `delonix-model` only. The CLI re-exports `kinds`, `reconcile`
and `revision` as `cmd::kinds` etc. (`bins/delonix/src/cmd/mod.rs`).

**Notable external dependencies.** `serde`, `serde_json`.

**Tests.** Inline unit tests (plans as data).

**Start reading at.** `src/domain/kinds.rs`, then `src/app/reconcile.rs`, then
`bins/delonix/src/cmd/stack.rs` to see it consumed.

**Gotchas.** Adding a Kind is not only a row in `domain/kinds.rs`: the CLI has per-Kind
code (`desired_of`/`actual_of`, `converge_and_stamp`, `destroy_one` in
`cmd/stack.rs`) and schema/completion tables with their own tests. Run the full
test suite of `delonix-bin` after touching the table. A Kind whose apply
decides by itself whether a change needs a recreate must ask `is_hot_change`, as
`cmd/system_container.rs` does, so `plan` and `apply` never disagree.

### `delonix-security`

**Purpose.** The node's security **decisions**: the policy file, the single
admission evaluation for containers and VMs, the security event, an explainable
posture score, and redaction of secrets in text. Pure functions of their arguments.
It deliberately has no sensors, watchers or resident process (crate doc: daemonless
by design), and no tenant, project or environment field anywhere.

**Key modules**

| Module | Responsibility |
|---|---|
| `policy` | `SecurityPolicy`, `Mode`, lints |
| `admission` | `Request`, `evaluate`, `Decision`, `Violation` |
| `event` | `SecurityEvent` on the engine's event log |
| `gate` | the admission gate as the engine reaches it — `load` reads `<root>/policy.json`, `admit` decides and records the outcome — so the node API and the CRI run the same gate on the same file as the CLI |
| `score` | `Score` with deductions and reasons |
| `redact` | redaction of sensitive keys/values in hostile input |
| `severity` | `Severity`, `ActionRisk`, `Confidence` |

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `SecurityPolicy::parse` | load a policy | `crates/contexts/delonix-security/src/domain/policy.rs:SecurityPolicy` |
| `admission::evaluate` | decide one request | `crates/contexts/delonix-security/src/domain/admission.rs:evaluate` |
| `admission::Request` | container or VM admission input | `crates/contexts/delonix-security/src/domain/admission.rs:Request` |
| `redact::redact_text` | mask secrets in text | `crates/contexts/delonix-security/src/domain/redact.rs:redact_text` |

**Talks to.** `delonix-model` and `delonix-node` (`events`, `now_unix`). Consumed by the CLI
through `bins/delonix/src/cmd/policy.rs`, which `cmd_run` calls before
any image is resolved, and through `gate` by `delonix-cri` and `delonix-node-api`.

**Notable external dependencies.** `serde`, `serde_json`.

**Tests.** Inline unit tests, including a `boundary_tests` module in `lib.rs` and a
doc-test in the crate doc.

**Start reading at.** `src/lib.rs` (crate doc), `src/domain/admission.rs`,
`src/domain/policy.rs`.

**Gotchas.** None beyond the crate doc: do not add a background sensor here — the
doc explains why an inert control in rootless mode is worse than none.

### `delonix-networking`

**Purpose.** The networking context (`networking.delonix.io`, ADR-0040 D2.2,
ADR-0059): the role ports a remote network provider implements, their registries
by name, which registered provider answers a role, and the owner mark a remote
object carries. `GatewayProvider` and `SegmentProvider` live here, not in
`delonix-sdn`, so the providers that implement them depend on a context and not on the
native dataplane; `delonix-sdn` re-exports `gateway`, `ownership` and `segment`
(crate doc). It holds no client and runs no program.

**Key modules**

| Module | Responsibility |
|---|---|
| `gateway` | `GatewayProvider` (a perimeter appliance's aliases and rules) and its registry: `register_gateway_provider`, `gateway_provider_for`, `choose_gateway_provider` |
| `segment` | `SegmentProvider` (a cluster's own SDN zone and vnets, behind `kind: NetworkZone`) and its registry |
| `ipam`, `dns`, `nat` | the `IpamProvider`, `DnsProvider` and `NatProvider` roles, with their pure drift rules (`subnet_change`, `gateway_entry_mismatches`, `dns_drift`, `nat_drift`, …) |
| `ownership` | `OwnerMark`: an object the engine created on a remote provider is recognised by a mark, never by its name |
| `resolve` | which registered provider answers a role (`choose`, `require_capabilities`) |
| `ledger` | `StepLedger`: each step of a network apply written before it runs and settled after |
| `policy` | `TargetPolicy`, the total parse of a workload's `ContainerFw` into the typed policy IR |
| `plan` | `plan_digest` and the per-role fingerprints an apply recomputes to refuse a stale plan |

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `GatewayProvider` | the gateway role port | `crates/contexts/delonix-networking/src/domain/gateway.rs:GatewayProvider` |
| `SegmentProvider` | the segment (zone/vnet) role port | `crates/contexts/delonix-networking/src/domain/segment.rs:SegmentProvider` |
| `IpamProvider` | the IPAM role port | `crates/contexts/delonix-networking/src/domain/ipam.rs:IpamProvider` |
| `OwnerMark` | the ownership mark | `crates/contexts/delonix-networking/src/domain/ownership.rs:OwnerMark` |
| `plan::plan_digest` | the digest `apply` compares against | `crates/contexts/delonix-networking/src/app/plan.rs:plan_digest` |

**Talks to.** `delonix-model` and `delonix-net-rules`, by direct call. Implemented by
`delonix-provider-opnsense` (gateway, NAT) and `delonix-provider-proxmox` (segment,
IPAM, DNS); the CLI registers them (`bins/delonix/src/cmd/gatewayproviders.rs`,
`bins/delonix/src/cmd/network_zone_providers.rs`).

**Notable external dependencies.** `thiserror`, `serde`, `serde_json`, `sha2` (the plan
digest).

**Tests.** Inline unit tests.

**Start reading at.** The crate doc in `src/lib.rs`, then `src/domain/gateway.rs`,
`src/domain/segment.rs`, then `src/domain/resolve.rs`.

**Gotchas.** The roles have their own drift rules here, pure; a provider reads what
the remote side holds and hands it in, so `plan` and `apply` judge with the same
function.

### `delonix-storage`

**Purpose.** The storage context (`storage.delonix.io`, ADR-0040 D2.2, ADR-0067): the
port a storage-pool driver implements, the registry of drivers by id, the
administrator's allowlist of pools, and the owner stamp a pool volume carries
(crate doc). The `dir` driver lives in `delonix-volume`
(`crates/adapters/delonix-volume/src/pool_dir.rs`); the block drivers (btrfs, ZFS,
LVM-thin, Ceph) are provider crates, one per backend. The port carries only what has
a caller: probe, allocate, release and usage.

**Key modules**

| Module | Responsibility |
|---|---|
| `pool` | `StoragePoolDriver`, `PoolRef`, `VolumeRequest`, `Allocation`, `PoolUsage`, `valid_volume_name` |
| `registry` | `register`, `driver`: the drivers by id; registering does no I/O |
| `allowlist` | `Allowlist`, `Entry`: `/etc/delonix/storage-pools.yaml`, the root-owned file that says which pools exist and what backs them; a manifest only names a pool |
| `ownership` | `Owner`, `Stamp`: the owner stamp written on the volume itself |
| `admin` | `PoolAdmin`: `create-pool`/`destroy-pool`, never on the driver port nor the helper's socket |
| `exec` | `Run`, `Output`: the port through which a driver runs a host tool, with a fixed `PATH` |
| `mounts`, `helper` | mount-point helpers; `HELPER_REMEDY`, the remedy a "no helper" refusal names |

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `StoragePoolDriver` | the driver port | `crates/contexts/delonix-storage/src/app/pool.rs:StoragePoolDriver` |
| `registry::register`, `registry::driver` | the driver registry | `crates/contexts/delonix-storage/src/app/registry.rs` |
| `allowlist::Allowlist` | the administrator's pools | `crates/contexts/delonix-storage/src/app/allowlist.rs:Allowlist` |
| `exec::Run` | the tool-running port the drivers use | `crates/contexts/delonix-storage/src/domain/exec.rs:Run` |

**Talks to.** `delonix-model` only. It does not parse YAML itself: the composition
root hands the allowlist reader its decoder (`bins/delonix/src/cmd/storage_pool.rs`).
Implemented by `delonix-volume` (`dir`) and the four storage provider crates;
consumed by `delonix-pool-helper`, `delonix-node-api`, the CLI and
`delonix-storage-helper`.

**Notable external dependencies.** `thiserror`, `serde`, `serde_json`, `libc`.

**Tests.** Inline unit tests.

**Start reading at.** The crate doc in `src/lib.rs`, then `src/app/pool.rs`, then
`src/app/allowlist.rs`.

**Gotchas.** The engine never creates nor destroys a pool, and never adopts an object
in it by name: a volume is ours only by its stamp (`app/ownership.rs`).

## Adapters

Adapters are where the engine meets the kernel, the disk, host tools and remote
registries. They depend on foundation and contexts, never on each other — except on
`delonix-host`, the one adapter others may use directly (ADR-0040 A1), and the
declared exceptions listed in [Architecture](architecture.md).

### `delonix-linux`

**Purpose.** The low-level container runtime: `clone` with namespaces,
`pivot_root`, cgroups v2, capabilities and seccomp, `exec` via `setns`, stop and
remove, and the detached supervisor behind `run -d`. Its crate doc states the rule:
the syscall boundary for containers lives here. It does not resolve images, parse
CLI flags or configure the network; network effects arrive as hooks from the
caller.

**Key modules**

| Module | Responsibility |
|---|---|
| `lib.rs` | `RunSpec`, `create_with`/`spawn`, `container_init`, rootfs setup and overlay mount, `exec`, `stop`, `remove`, live mounts, cgroups, `reconcile_status` |
| `workload` | `HostWorkload`, the `WorkloadRuntime` port implementation |
| `launch_spec` | `run_spec`, the one builder of `RunSpec` from a `Launch` |
| `supervise` | `run_supervised`, the forked parent of a detached container |
| `capabilities` | capability name↔number table and default set |
| `seccomp_profile` | OCI seccomp profile loading |
| `cdi` | CDI device spec consumer (`HostDevices`) |
| `run_host` | `HostRuntime`, the `RunHost` port implementation |
| `regulate`, `resource_advice`, `workload_view` | resource pressure, host advice, requested-vs-enforced view |
| `usage` | one sample of a workload's cumulative counters (`cgroup_sample`, `process_sample`), with what could not be read named in `Unmeasured` instead of reported as zero — what MCP's `workload.usage` returns |
| `pressure` | contention series of one workload read from its cgroup v2 files: `cpu.stat` throttling, `*.pressure` (PSI), `memory.events` OOM; pure parsers, and a `Why` per group that could not be read (`read_cgroup`, `vmm_cgroup`) |
| `provider_report` | the Linux provider's answer to the capability catalog for containers and pods |

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `RunSpec` | everything a spawn needs | `crates/adapters/delonix-linux/src/lib.rs:RunSpec` |
| `create_with` | start a container (calls `spawn`) | `crates/adapters/delonix-linux/src/lib.rs:create_with` |
| `exec` | run a command inside a running container | `crates/adapters/delonix-linux/src/lib.rs:exec` |
| `stop`, `remove` | lifecycle | `crates/adapters/delonix-linux/src/lib.rs` |
| `reconcile_status` | refresh a record against the live process | `crates/adapters/delonix-linux/src/lib.rs:reconcile_status` |
| `mount_live`, `update_limits`, `set_frozen` | hot changes to a running container | `crates/adapters/delonix-linux/src/lib.rs` |
| `mount_overlay_if_marked` | overlay mount with the new mount API | `crates/adapters/delonix-linux/src/lib.rs:mount_overlay_if_marked` |
| `supervise::run_supervised` | detached supervisor | `crates/adapters/delonix-linux/src/supervise.rs:run_supervised` |
| `workload::HostWorkload` | `WorkloadRuntime` adapter | `crates/adapters/delonix-linux/src/workload.rs:HostWorkload` |

**Talks to.** `delonix-model`, `delonix-node`, `delonix-compute` and `delonix-state` (`Store`,
`SecretStore`, `write_private_temp`; a declared layering exception removed in ADR-0040 P4), by direct call.
Syscalls through `nix`, `libc` and `rustix`. Host tools it runs: `busctl` (systemd
scopes for the kubelet cgroup parent), `apparmor_parser`, `ldconfig`,
`nvidia-smi`. The slirp for `-p` is not started here: `HostWorkload` takes an
`attach_slirp` hook that the CLI fills with `delonix_sdn::slirp_attach`
(`bins/delonix/src/cmd/container.rs:with_host_workload`).

**Notable external dependencies.** `nix`, `libc`, `seccompiler`; `rustix` with
`mount`/`fs` (Cargo.toml comment: `nix` has no wrapper for
`fsopen`/`fsconfig`/`fsmount`/`move_mount`, needed to avoid the page-size limit of
the classic `mount(2)` data argument); `serde_yaml` for CDI specs.

**Tests.** Inline unit test modules in `lib.rs` and the module files;
integration tests in `crates/adapters/delonix-linux/tests/` (`cgroup_parent.rs`,
`advisor_fixtures.rs`).

**Start reading at.** `src/workload.rs`, then `src/launch_spec.rs`, then
`src/lib.rs` from `RunSpec` through `spawn` and `container_init`.

**Gotchas.**

- `spawn` does not return, and the record is not saved with a `pid`, until the init
  has finished its mounts; the comment before `store.save` in `spawn` explains the
  host-root race this closes. Do not move that save earlier.
- `supervise::run_supervised` and the rootless handshake assume a single-threaded
  caller (`fork`). That is why multi-threaded servers (the CRI, the management API,
  the Docker API shim) run the `delonix` binary instead of calling this crate to
  start containers.
- Use `live_cgroup(container)`, not `container.cgroup()`, for a running rootless
  container.

### `delonix-oci`

**Purpose.** OCI images: a content-addressed blob store, the image store and its
metadata, registry pull/push with auth, per-container rootfs preparation (shared
overlay layers), Dockerfile/Delonixfile parsing and build helpers, Cloud Native
Buildpacks planning, archive load/save, and signature sign/verify. It does not run
containers; a build runs its steps through the CLI.

**Key modules**

| Module | Responsibility |
|---|---|
| `cas` | `Cas`, sha256-addressed blobs |
| `image` | `Image`, `ImageConfig`, `ImageStore` |
| `registry` | reference parsing, `resolve_or_pull`, pull/push, OCI artifacts |
| `overlay` | `prepare_container_rootfs`, `prepare_overlay`, `existing_rootfs_path` |
| `build` | Dockerfile parser (`parse_dockerfile`), stages, `commit_flat_rootfs` |
| `run_images` | `HostImages`, the compute `WorkloadImages` port |
| `auth` | registry credentials (`login`/`lookup`) |
| `load`, `save` | Docker archive in, OCI archive out |
| `sign` | `sign_image`, `verify_signature` (ECDSA P-256) |
| `buildpack`, `detect`, `internal_registry` | CNB plan, language detection, throwaway registry |
| `rootfs_user` | `--user` resolution against a rootfs |
| `error` | the crate's own `Error`, one dictionary number per failing group (ADR-0043), converted into `delonix_model::Error` |

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `ImageStore` | open, resolve, list, remove images | `crates/adapters/delonix-oci/src/image.rs:ImageStore` |
| `registry::resolve_or_pull` | local image or pull | `crates/adapters/delonix-oci/src/registry.rs:resolve_or_pull` |
| `pull_from_registry_with_creds` | pull with credentials (used by the CRI) | `crates/adapters/delonix-oci/src/registry.rs` |
| `ImageStore::prepare_container_rootfs` | rootfs for a container id | `crates/adapters/delonix-oci/src/overlay.rs` |
| `build::parse_dockerfile` | Dockerfile/Delonixfile grammar | `crates/adapters/delonix-oci/src/build.rs:parse_dockerfile` |
| `Cas` | blob store | `crates/adapters/delonix-oci/src/cas.rs:Cas` |
| `verify_signature` | cosign-style verification | `crates/adapters/delonix-oci/src/sign.rs:verify_signature` |
| `write_oci_media_archive` | an OCI layout archive with OCI media types (the store's blobs byte for byte, only the manifest rewritten), which a Proxmox VE node accepts; `image save` keeps `write_oci_archive` | `crates/adapters/delonix-oci/src/save.rs:write_oci_media_archive` |

**Talks to.** `delonix-model`, into whose `Error` its own errors convert
(`src/error.rs`, `impl From<Error> for delonix_model::Error`, ADR-0043); `delonix-node`;
`delonix-compute` (it implements the `WorkloadImages` port); `delonix-host`; and `delonix-state`
(`write_atomic_mode`; a declared layering exception removed in ADR-0040 P4). Registries over
HTTPS with a blocking `reqwest` client. No host subprocesses in its source.

**Notable external dependencies.** `reqwest` (blocking, rustls), `oci-spec`
(canonical OCI image types), `sha2`, `tar`, `flate2`, `zstd`, `base64`, `ring`
(signature verification); dev-only `proptest` (parser robustness on stable Rust)
and `criterion`.

**Tests.** Inline unit tests; a benchmark in
`crates/adapters/delonix-oci/benches/parse_reference.rs`.

**Start reading at.** `src/image.rs`, then `src/registry.rs` (`resolve_or_pull`),
then `src/overlay.rs`.

**Gotchas.**

- `delonix_oci::ImageStore` (struct) is the store; the compute port it is adapted to
  is `WorkloadImages` (trait); see `run_images.rs`.
- The rootfs a container starts from is an overlay over shared layers with a marker
  file; the mount itself happens inside the container's init
  (`delonix_linux::mount_overlay_if_marked`), not here.
- A blob upload starts as one `PUT`, after a `HEAD` (a blob the registry already holds is
  not sent twice). After a failure the same client switches to resumable `PATCH` chunks
  (`chunked`, `upload_chunk` in `registry.rs`), because chunks cost a round trip each; a
  pull resumes with `Range`. A cut upload reports how far it got (`connection lost with
  N of M bytes …`).

### `delonix-sdn`

**Purpose.** The rootless SDN and the firewall. A long-lived *pin* process holds a
user+network namespace; a restartable *control* process inside it serves a unix
control socket and owns the bridges, nftables rules, DHCP and internal DNS; one
`slirp4netns` bridges that namespace to the host. It also covers the
slirp-per-container path for `-p` without a custom network, IPAM, CNI plugin
execution, WireGuard overlay, and optional eBPF flow accounting. It re-exports
`delonix-net-rules`, and re-exports the `gateway`, `ownership` and `segment` modules
of [`delonix-networking`](#delonix-networking), where the ports of
the remote network providers live (ADR-0059). It does not spawn
containers.

**Key modules**

| Module | Responsibility |
|---|---|
| `lib.rs` | `NetworkStore`, publish spec parsing, `slirp_attach`, slirp orphan reaping |
| `infra` | the holder: `ensure_up`, `acquire`, `attach_container`, `publish_port`, `apply_firewall_all`, `network_route`, `vm_attach`, the control socket |
| `run_network` | `HostNetwork` (`WorkloadNetwork` port), `publish_with_retry` |
| `vm_network` | `HostVmNetwork` (`VmNetwork` port) |
| `ipam` | lease registry for addresses |
| `cni` | CNI conformance: run plugin binaries |
| `wg` | WireGuard over the overlay |
| `bpf` | optional eBPF flow accounting |
| `discover` | listening ports of a workload from `/proc/<pid>/net` |
| `pin_userns` | the pin's own namespaces and id maps |
| `gateway`, `ownership`, `segment` | re-exports of `delonix_networking::{gateway, ownership, segment}` |
| `gc` | `find_strays`/`terminate`: network infra (pins, controls, slirps) whose state root is gone, for `net netns gc` |
| `provider_report` | the network provider's answer to the capability catalog |

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `NetworkStore` | declarative network registry | `crates/adapters/delonix-sdn/src/lib.rs:NetworkStore` |
| `parse_publish`, `parse_publish_addr` | `-p` grammar | `crates/adapters/delonix-sdn/src/lib.rs` |
| `slirp_attach` | a container's own slirp, with host forwards | `crates/adapters/delonix-sdn/src/lib.rs:slirp_attach` |
| `infra::ensure_up` | bring the holder up (pin + control + slirp) | `crates/adapters/delonix-sdn/src/infra.rs:ensure_up` |
| `infra::attach_container` | veth on a network, IP lease | `crates/adapters/delonix-sdn/src/infra.rs:attach_container` |
| `infra::apply_firewall_all` | per-container chain for every IP it holds | `crates/adapters/delonix-sdn/src/infra.rs:apply_firewall_all` |
| `run_network::HostNetwork` | `WorkloadNetwork` adapter | `crates/adapters/delonix-sdn/src/run_network.rs:HostNetwork` |

**Talks to.** `delonix-model`, `delonix-node`, `delonix-net-rules`, `delonix-networking`
(the re-exported modules), `delonix-host`, `delonix-compute`
(ports, `workload_net`), `delonix-state` (`write_atomic`, `write_private_temp`; a declared layering
exception removed in ADR-0040 P4). Host tools: `ip`, `nft`, `nsenter`, `slirp4netns`, `conntrack`, `wg`, CNI
plugin binaries. The holder is started by re-executing the engine binary
(`netns pin`, `netns control`, intercepted in the CLI's `main` before argument
parsing — `bins/delonix/src/main.rs`). Everything that must happen
inside the namespace is a line written to the control socket
(`infra.rs:control_query`), served by `handle_control`. Port forwards go to
`slirp4netns` over its API socket (`slirp_add_hostfwd`). `build.rs` compiles the
eBPF object only if `clang` and the headers exist; eBPF is never required.

**Notable external dependencies.** `libc`, `serde`, `serde_json`, `tracing`;
dev-only `proptest` for IP allocation invariants.

**Tests.** Inline unit test modules; integration tests in
`crates/adapters/delonix-sdn/tests/`.

**Start reading at.** `src/infra.rs` module doc and `ensure_up`, then
`attach_container`, then `src/run_network.rs`.

**Gotchas.**

- The private `capture()` helper in `src/lib.rs` returns stdout **without checking
  the exit status**. Read its output; never treat its `Ok` as "the command
  succeeded". (The helper of the same name in `delonix-vm` is different: it returns
  `None` on failure.)
- The control socket path is derived from the uid **and**, when `DELONIX_ROOT` is not
  the default, from a hash of it (`runtime_dir` + `root_suffix`, ADR-0014);
  `DELONIX_NET_RUNTIME_DIR` overrides both. Anything re-executed across a user namespace must carry
  `runtime_dir_env()` as well as `DELONIX_ROOT`; see how the pin is spawned in
  `infra.rs`. When isolating a test run, set both `DELONIX_ROOT` and
  `DELONIX_NET_RUNTIME_DIR`.
- A firewall that only knows `Container.ip` misses additional networks; use
  `apply_firewall_all`.

### `delonix-vm`

**Purpose.** The VM adapter: it seeds the backend registry (which lives in
`delonix_compute::vm_registry`) with the two local backends —
Cloud Hypervisor and libvirt, which are provider crates
([`delonix-provider-cloud-hypervisor`](#delonix-provider-cloud-hypervisor),
[`delonix-provider-libvirt`](#delonix-provider-libvirt)) — keeps the default-backend
file, and re-exports the `VmBackend` port and its companions from `delonix-compute`.
A remote backend is registered by the composition root from a registration its
provider crate builds. The VM use cases —
create, stop, start, status, list, remove, snapshots and the other day-2 verbs — live in
`delonix_compute::vm::VmEngine`; this crate implements the ports they call
(`local_ports.rs`), assembles an engine per call over its `JsonStore<Vm>`, and keeps
its public functions (`create_with`, `stop`, `start`, …) as one-line wrappers. It does not hold an HTTP client or provider credentials.

**Key modules**

| Module | Responsibility |
|---|---|
| `lib.rs` | re-exports of `VmConfig`/`VmBackend`, the seeding of the registry (`seeded`, `builtin_backends`) and thin wrappers over it (`register_backend`, `select_backend`, `provider_reports`), the default-backend file, and the lifecycle wrappers over `engine(base)` |
| `local_ports` | this adapter's implementations of the VM use cases' ports: `RegistryBackends` (`VmBackends`, over the registry), `QemuImgDisks` (`LocalDiskImages`, the qcow2 overlay), `CloudLocaldsSeed` (`SeedBuilder`) |
| `cloudinit` | `build_user_data`, `build_network_config`, `generate_seed_iso` |
| `capabilities` | what each local backend declares against the capability catalog, and the host probe that turns a declared "yes" into "not on this host" |
| `provider` | the two local backends on the ADR-0044 `VmProvider` port (`LocalVmProvider`) |
| `firewall` | re-export of `delonix_compute::vm_firewall` |

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `VmBackend` | the backend port (`boot`, `stop`, `destroy`, `resume`, `snapshot`, `ip`, `manages_own_storage`, `auto_selectable`, …), re-exported | `crates/contexts/delonix-compute/src/domain/vm_backend.rs:VmBackend` |
| `register_backend` | add a backend by its `BackendRegistration` (seeds the registry first) | `crates/adapters/delonix-vm/src/lib.rs:register_backend`, over `crates/contexts/delonix-compute/src/app/vm_registry.rs:register_backend` |
| `provider_reports` | the capability report of every registered backend, for `provider ls` | `crates/adapters/delonix-vm/src/lib.rs:provider_reports` |
| `set_network` | register the `VmNetwork` port once per process, re-exported | `crates/contexts/delonix-compute/src/app/vm_registry.rs:set_network` |
| `VmConfig` | what to create, re-exported | `crates/contexts/delonix-compute/src/domain/vm_backend.rs:VmConfig` |
| `create_with`, `start`, `stop`, `remove`, `status`, `list` | lifecycle: each builds a `VmEngine` and calls the method of the same name | `crates/adapters/delonix-vm/src/lib.rs`; the logic in `crates/contexts/delonix-compute/src/app/vm.rs` |
| `snapshot`, `restore`, `snapshots`, `delete_snapshot`, `backup_disk_live` | checkpoints and the live disk backup, same shape | `crates/adapters/delonix-vm/src/lib.rs` |
| `valid_vm_name` | name validation at the engine boundary, re-exported | `crates/contexts/delonix-compute/src/app/vm.rs:valid_vm_name` |

**Talks to.** `delonix-model`, `delonix-node`, `delonix-compute` (the `Vm` record, the `VmEngine`
use cases, the registry, and the ports it implements or calls), the two local backend
provider crates (a declared exception in `scripts/arch_fitness.py`, removed in P5: no
layer below the interfaces may depend on a provider, and this crate is the VM
composition root until the application layer exists), `delonix-state`
(`JsonStore<Vm>`, `write_atomic`; a declared layering exception removed in ADR-0040 P4 — the
engine reaches the store through `StateRepository<Vm>`, but `engine(base)` still opens the
`JsonStore` it hands in). Host tools: `cloud-hypervisor` (and its HTTP API on a unix
socket, e.g. `PUT /api/v1/vm.pause`) and `virsh` through the backends; `qemu-img`
and `cloud-localds` here.
The network is reached only through the registered `VmNetwork`; the CLI registers
`delonix_sdn::vm_network::HostVmNetwork` at startup
(`bins/delonix/src/main.rs`).

**Notable external dependencies.** `libc`, `tracing` — deliberately few.

**Tests.** Inline unit test modules in `lib.rs`; the use cases themselves are tested in
`delonix-compute` (`vm::tests`) against fake ports.

**Start reading at.** `src/lib.rs` (`seeded`) and `src/local_ports.rs`, then
`VmEngine::create_with` in `crates/contexts/delonix-compute/src/app/vm.rs`, then one backend
(`CloudHypervisorBackend` in `crates/providers/delonix-provider-cloud-hypervisor/src/lib.rs`).

**Gotchas.**

- For Cloud Hypervisor the IP is **computed** from the MAC, not observed
  (`VmNetwork::lease_ip`, `ip_is_predicted`). A predicted IP is not proof the guest
  booted.
- Tool output is parsed with a pinned `C` locale (`stable_cmd`, in
  `src/local_ports.rs` and, as their own copies, in each local backend provider); use
  it for any new host tool call whose output you parse.
- `stop` and `destroy` are distinct trait methods: for a remote backend, destroying
  also removes the disk.
- A change to what a VM operation *does* goes into `delonix_compute::vm`; knowledge of one
  hypervisor (a `virsh` call, the libvirt-only anti-spoof opt-out, a domain left without a
  record) goes into the backend or behind `VmBackends` (`admit`, `unrecorded`,
  `stop_unrecorded`, `remove_unrecorded`). The wrappers here should stay one line.

### `delonix-volume`

**Purpose.** Named volumes (`<root>/volumes/<name>/_data`) and bind mounts,
including the `-v` grammar, quotas and usage measurement, network-backed volumes
(NFS/CIFS/WebDAV mounted by host tools), shares under a parent volume, and
snapshots, and the `dir` storage-pool driver (`pool_dir.rs`). It implements the compute
`WorkloadVolumes` port. It does not create a
NAS dataset (that is `delonix-provider-truenas`).

**Key modules.** `lib.rs`, and `provider_report` (the storage provider's answer to the
capability catalog).

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `VolumeStore` | create, list, remove, quota, mount | `crates/adapters/delonix-volume/src/lib.rs:VolumeStore` |
| `VolumeStore::resolve_spec` | `-v` spec → `Mount` | `crates/adapters/delonix-volume/src/lib.rs` |
| `Volume` | the volume record | `crates/adapters/delonix-volume/src/lib.rs:Volume` |
| `measure`, `Usage` | disk usage with an unreadable counter | `crates/adapters/delonix-volume/src/lib.rs` |
| `HostVolumes` | `WorkloadVolumes` adapter | `crates/adapters/delonix-volume/src/lib.rs:HostVolumes` |

**Talks to.** `delonix-model`, `delonix-node`, `delonix-compute`, `delonix-state`
(`write_atomic`; a declared layering exception removed in ADR-0040 P4). Host tools: `mount`,
`umount`, `losetup`. Removal of trees owned by mapped uids is injected by the
caller (`remove_with` takes an `rmtree` closure; the CLI passes
`delonix_linux::remove_tree_mapped`).

**Notable external dependencies.** `serde`, `serde_json`.

**Tests.** Inline unit tests.

**Start reading at.** `VolumeStore` in `src/lib.rs`, then `resolve_spec`, then
`ensure_mounted`.

**Gotchas.** An unreadable directory is not an empty one: `Usage.unreadable > 0`
means `bytes` is a lower bound. In rootless mode a database volume made `0700` by a
mapped uid is the normal case.

### `delonix-scanner`

**Purpose.** Image vulnerability scanning without root and without running the
image: extract an SBOM (Alpine `apk`, Debian/Ubuntu `dpkg`) by reading layers from
the CAS, and match it against an advisory database. A `pytree` module scans Python
module trees (manifest and dependency checks). It does not download the advisory
database itself (no HTTP client in its dependencies).

**Key modules**

| Module | Responsibility |
|---|---|
| `lib.rs` | `extract_sbom`, `AdvisoryDb`, `Finding`, `advisories_from_osv`, version comparison |
| `error` | the crate's own `Error`, converted into the engine's `delonix_model::Error` class (`DX_*` codes) |
| `pytree` | Python module-tree scanning |

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `extract_sbom` | packages of an image | `crates/adapters/delonix-scanner/src/lib.rs:extract_sbom` |
| `AdvisoryDb` | advisories to match against | `crates/adapters/delonix-scanner/src/lib.rs:AdvisoryDb` |
| `advisories_from_osv` | load OSV-format advisories | `crates/adapters/delonix-scanner/src/lib.rs:advisories_from_osv` |

**Talks to.** `delonix-oci` (`ImageStore`, `Image`) by direct call — a declared
layering exception (see [Architecture](architecture.md)) — and `delonix-model`, into whose
`Error` its own errors convert (`src/error.rs`, `impl From<Error> for delonix_model::Error`).

**Notable external dependencies.** `tar`, `flate2`, `serde`, `serde_json`.

**Tests.** Inline unit tests.

**Start reading at.** `src/lib.rs` from `extract_sbom`.

**Gotchas.** None recorded in code beyond the crate doc.

### `delonix-telemetry`

**Purpose.** Observability for the engine's binaries: structured `tracing`
logging, optional OpenTelemetry span export over OTLP, and the shared Prometheus
registry the servers expose. It is a crate of its own so that a crate needing a
`Container` type does not compile an OTLP client (crate doc).

**Key modules**

| Module | Responsibility |
|---|---|
| `telemetry` | `init` — `fmt` subscriber, plus OTLP when configured |
| `metrics` | Prometheus counters/gauges and `encode` |
| `workload` | per-workload contention series (`WorkloadSeries`), rendered at scrape time by a collector |

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `telemetry::init` | call once at the start of each binary | `crates/adapters/delonix-telemetry/src/telemetry.rs:init` |
| `metrics::encode` | text exposition for `/metrics` | `crates/adapters/delonix-telemetry/src/metrics.rs:encode` |
| `metrics::publish_workloads` | replace the per-workload snapshot before a scrape | `crates/adapters/delonix-telemetry/src/metrics.rs:publish_workloads` |

**Talks to.** No engine crate. OTLP export to a collector when configured.

**Notable external dependencies.** `tracing-subscriber`, `opentelemetry`,
`opentelemetry_sdk`, `opentelemetry-otlp`, `tracing-opentelemetry`,
`prometheus-client`.

**Tests.** Inline unit tests.

**Start reading at.** `src/telemetry.rs`, then `src/metrics.rs`.

**Gotchas.** The OTLP exporter batches. The short-lived `delonix` CLI does not
flush on exit, so spans from a quick CLI invocation can be lost; long-running
servers deliver reliably (module doc of `telemetry.rs`).

### `delonix-state`

**Purpose.** The engine's persisted state (crate doc, ADR-0040 D2.3): one JSON file
per record behind an exclusive `flock`, the atomic-write helpers every adapter uses
for its own files, and the secret vault encrypted at rest. The record **types** live elsewhere
(`Container`, `Vm` in `delonix-compute`; `Status` and the firewall records in
`delonix-model`), the files that hold them live here. It does not decide anything about a
workload; it loads, saves and locks.

**Key modules**

| Module | Responsibility |
|---|---|
| `store` (private, re-exported) | `Store` (containers, `<root>/containers/<id>.json`), `JsonStore<T>` (any other record type), the per-key `flock` (`FileLock`), `safe_key`, `write_atomic`, `write_atomic_mode`, `write_private_temp` |
| `secret` | `SecretStore`: named secrets under `<root>/secrets/<name>.json`, sealed with the host master key; re-exports the pure model from `delonix_model::secret` |
| `cred_vault` | `CredVault`: XChaCha20-Poly1305 credentials under `<root>/tunnels/cred/`, master key `<root>/tunnels/keyring.key` (0600), key rotation; `random_bytes`, `valid_cred_name` |
| `error` (private, re-exported) | the crate's own `Error`, each variant with its dictionary number (ADR-0043), and its conversion into `delonix_model::Error` |

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `Store` | container records: `open`, `default_root`, `base`, `load` (exact id, id prefix, name, or `<namespace>/<name>`), `save`, `list` (newest first), `remove`, and `update` for read-modify-write | `crates/adapters/delonix-state/src/store.rs:Store` |
| `JsonStore<T>` | the same pattern keyed by string for other records (VMs, tunnel records, …): `open`, `load`, `save`, `exists`, `list`, `remove`, `update` | `crates/adapters/delonix-state/src/store.rs:JsonStore` |
| `write_atomic`, `write_atomic_mode` | unique temp file per writer + `fsync` + `rename` + best-effort directory `fsync`; `write_atomic_mode` sets the file mode at creation | `crates/adapters/delonix-state/src/store.rs` |
| `write_private_temp` | a new `O_EXCL`, 0600 file in the system temp dir, for handing content to a tool | `crates/adapters/delonix-state/src/store.rs:write_private_temp` |
| `SecretStore` | `open`, `save`, `update`, `load`, `list`, `remove`, `resolve_env`, `materialize`, `rotate_key` | `crates/adapters/delonix-state/src/secret.rs:SecretStore` |
| `CredVault` | `seal`/`unseal`, `put`/`get`/`exists`/`list`/`remove`, `rotate_key` | `crates/adapters/delonix-state/src/cred_vault.rs:CredVault` |
| `Error`, `Result` | `NoSuchContainer`, `AmbiguousContainer`, `NoSuchRecord`, `NoSuchSecret`, `InvalidSecretName`, `InvalidEnvKey`, `InvalidCredentialName`, `CorruptMasterKey`, `Vault`, `Lock`, `Entropy`, and `Engine` wrapping a `delonix_model::Error`; `number`, `is_not_found`, `is_invalid_argument`, `into_root` | `crates/adapters/delonix-state/src/error.rs` |

**Talks to.** `delonix-compute` (the `Container` type the `Store` holds),
`delonix-model` (`default_namespace`, the error class its errors convert into, and
the secret model) and `delonix-node` (`generate_id`, in tests). No subprocesses and no network: only the filesystem.
Callers, all by direct call: `delonix-linux` (`Store`, `SecretStore`,
`write_private_temp`), `delonix-vm` (`JsonStore`, `write_atomic`), `delonix-sdn`
(`write_atomic`, `write_private_temp`), `delonix-oci` (`write_atomic_mode`),
`delonix-volume` (`write_atomic`), `delonix-cri`, `delonix-mgmt` and `delonix-mcp`
(`Store`), and the CLI. The five adapter dependencies are declared layering
exceptions in `scripts/arch_fitness.py`, removed in ADR-0040 P4 by a
`StateRepository` port (see [Architecture](architecture.md)).

**Notable external dependencies.** `serde`/`serde_json`, `thiserror`, `libc`
(`flock`), `chacha20poly1305` and `getrandom` (the `Cargo.toml` comment: AEAD in pure
Rust, no C, builds on musl/aarch64).

**Tests.** Inline unit tests in `store.rs`, `secret.rs`, `cred_vault.rs` and
`error.rs`; no `tests/` directory.

**Start reading at.** `src/lib.rs` (the crate doc and the re-exports), then
`src/store.rs` from `FileLock::acquire` and `Store::update`, then `src/secret.rs`.

**Gotchas.**

- **The messages are a contract.** Each `Error` variant converts into the
  `delonix_model::Error` class the call sites used to build by hand, with the same
  text, wrapped with its number, so the CLI prints what it printed before and exits
  with the same code (module doc of `error.rs`). `NoSuchRecord` is `4000`, the class
  entry itself, and converts without a coded wrapper.
- **`Store::update` and `JsonStore::update` refuse to run without the lock**
  (`FileLock::acquire` returns `Error::Lock`); the doc comment explains why a silent
  unlocked read-modify-write is worse than an error. **`SecretStore::update` does
  not**: its own `FileLock::acquire` returns `Option` and proceeds without a lock
  when the lock file cannot be opened.
- **Lock files are never deleted** (`.<key>.lock` next to the record): deleting one
  opens a window where two processes lock different inodes (doc comment of
  `Store::lock_path`).
- **A bare name that exists in several namespaces is refused**
  (`AmbiguousContainer`), while an ambiguous id **prefix** still resolves to the
  newest container (doc comment of `Store::load`).
- **Every key from outside passes through `safe_key`** before a `PathBuf::join`;
  `SecretStore` checks `valid_name` in `load`/`remove` too, after a path-traversal
  bug the doc comment of `SecretStore::load` records.
- `CredVault` protects against casual disk reads, backups and leaks, **not**
  against someone with the engine user's privileges, who can read the master key
  (module doc of `cred_vault.rs`).

### `delonix-host`

**Purpose.** The host adapter (crate doc, ADR-0040 R2, the `delonix-node` split): the
process-and-filesystem mechanism the engine's servers and adapters share — atomic
file writes, advisory file locking, the dispatch contract between `delonix` and its
sibling servers, and the local-socket peer credential. It is the one adapter that
other adapters and providers may depend on directly (ADR-0040 A1,
`HOST_ADAPTER` in `scripts/arch_fitness.py`). The host **facts** and the event log
stay in the `delonix-node` context.

**Key modules**

| Module | Responsibility |
|---|---|
| `atomic` (private, re-exported) | `write_atomic_mode`, `unique_tmp_suffix` |
| `flock` (private, re-exported) | `flock_exclusive`, `flock_exclusive_until`, `FLOCK_DEADLINE` |
| `dispatch` | `check_version` (a server refuses a `delonix` of another release, `DELONIX_DISPATCH_VERSION`), `cli_bin` (the `delonix` binary to run back, `DELONIX_BIN`), `parse_idle_timeout` |
| `peer_cred` | `peer_uid` from `SO_PEERCRED` |

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `dispatch::check_version`, `dispatch::cli_bin` | how `delonix-cri`/`-mgmt`/`-mcp`/`-node-api` refuse a mismatched release and find the CLI to run back | `crates/adapters/delonix-host/src/dispatch.rs` |
| `peer_cred::peer_uid` | the uid on the other end of a unix socket | `crates/adapters/delonix-host/src/peer_cred.rs:peer_uid` |
| `write_atomic_mode` | atomic write with the mode set at creation | `crates/adapters/delonix-host/src/atomic.rs:write_atomic_mode` |
| `flock_exclusive_until` | an exclusive `flock` with a deadline | `crates/adapters/delonix-host/src/flock.rs:flock_exclusive_until` |

**Talks to.** `delonix-model` only. Used by the four interfaces and their binaries,
`delonix-oci`, `delonix-sdn`, `delonix-state`, `delonix-provider-libvirt` and the CLI
(see the table).

**Notable external dependencies.** `libc`.

**Tests.** Inline unit tests.

**Start reading at.** `src/lib.rs`, then `src/dispatch.rs`.

**Gotchas.** A server never re-runs its own executable to run a command:
`cli_bin` exists because doing so once bound the server's socket again.

### `delonix-pool-helper`

**Purpose.** The privileged storage helper's protocol (crate doc, ADR-0067 D3; lifted
out of the storage context into its own adapter in ADR-0040 R2c). Some pool
operations need root — everything LVM does, mounting a ZFS dataset — and the engine
runs without root, so they cross into `delonix-storage-helper`: socket-activated,
one process per connection, gone when the request is answered. This crate is the
whole contract between the two sides, so they cannot disagree about it.

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `Request`, `Op` | ONE JSON object per connection: a pool, an operation, and for a volume its name, shape and size — never a path, a device, an option or a command | `crates/adapters/delonix-pool-helper/src/lib.rs:Request` |
| `Request::check` | the validation the helper runs before anything else | `crates/adapters/delonix-pool-helper/src/lib.rs` |
| `serve` | what the helper does with a checked request, given the caller's uid from `SO_PEERCRED`, the allowlist it read itself and its drivers — pure of sockets | `crates/adapters/delonix-pool-helper/src/lib.rs:serve` |
| `Routed`, `route` | the engine side: wraps a driver and sends the operations that need the helper across the socket, running the rest in-process | `crates/adapters/delonix-pool-helper/src/lib.rs:Routed` |
| `SocketClient`, `DEFAULT_SOCKET` | the client, on `/run/delonix-storage-helper.sock` (or `DELONIX_STORAGE_HELPER_SOCKET`) | `crates/adapters/delonix-pool-helper/src/lib.rs` |

**Talks to.** `delonix-model` and `delonix-storage` (the driver port). Used by the CLI,
`delonix-node-api` and `delonix-storage-helper`.

**Notable external dependencies.** `serde`, `serde_json`.

**Tests.** `src/tests.rs` — `serve` is tested as data.

**Start reading at.** The crate doc in `src/lib.rs`, then `Request::check`, then
`serve`, then `Routed`.

**Gotchas.** Pool creation and destruction are never on the socket: they are
administrator commands at a terminal (ADR-0067 D3.3, D5).

### `delonix-release`

**Purpose.** What `delonix system upgrade` does on every platform (ADR-0119 D1): find a
published release, prove it, and replace the installed files with a way back.

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `Release::open`, `fetch` | a release whose `SHA256SUMS` is signed by the release key **for the version asked for**, and a file of it that matches its digest | `crates/adapters/delonix-release/src/release.rs:Release` |
| `Installation::apply` | stages, keeps the current files in `.delonix-previous`, renames, runs the caller's check, and puts the files back when it fails | `crates/adapters/delonix-release/src/install.rs:Installation` |
| `Version` | numbers and not text, because it goes into a URL and into a guest's script | `crates/adapters/delonix-release/src/version.rs` |

**Talks to.** `delonix-model` (its error becomes the shared one) and GitHub through the
host's `curl`. Used by the CLI and by `delonix-machine`, so it builds on Linux, macOS and
Windows and knows nothing of containers.

**Notable external dependencies.** `minisign-verify` (no platform ships `minisign`),
`sha2`, `tempfile`.

**Tests.** Inline, against the real signed files of v0.3.0 in `tests/data/`.

**Gotchas.** An old release is signed too: the version in the signature's trusted
comment is what stops one from standing in for another.

### `delonix-warm`

**Purpose.** The warm-plane pool behind the persistent servers (crate doc, ADR-0095).
The measured cold-start cost of a container is the `pre_spawn` a freshly executed
`delonix __apirun` re-pays on every start (binary loaded, image resolved, rootfs
prepared), not the container mechanics. This crate keeps a pool of parked,
single-threaded `delonix __poolrunner` processes with that work already done; a
start hands a parked runner the run spec over a socket, and the runner does the same
engine work (`cmd_run`) with its warm state. A runner serves exactly one start and
exits, so the supervisor's `fork()` still runs in a pristine single-threaded process.

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `WarmPool`, `ParkedRunner` | the pool of parked runners and one of them | `crates/adapters/delonix-warm/src/lib.rs` |
| `WarmPlane` | what a server holds: runners per image, taken under a brief lock (`take_runner`) and refilled off the hot path (`refill_recipe`, `spawn_from_recipe`, `deposit`) | `crates/adapters/delonix-warm/src/lib.rs:WarmPlane` |
| `StartRequest`, `StartOutcome`, `serve_parked` | the line protocol between server and runner, and the runner's side | `crates/adapters/delonix-warm/src/lib.rs` |

**Talks to.** No engine crate: it only spawns processes and frames a line protocol
over a `UnixStream`; the container mechanics live in the `delonix` binary it
launches. Used by the CLI (the runner) and `delonix-cri-bin`
(`bins/delonix-cri-bin/src/warm.rs`, the CRI's `WarmOps` port).

**Notable external dependencies.** `libc`.

**Tests.** `src/tests.rs`.

**Start reading at.** The crate doc in `src/lib.rs`, then `WarmPlane`, then
`serve_parked`.

**Gotchas.** The cold CLI (`delonix container run`) never touches a pool: the pool is
opt-in and only legitimate where a process is already alive (the CRI or API servers)
or in the measurement harness (crate doc, ADR-0040 daemonless).

## Providers

Providers implement a context's port for one backend: a hypervisor (libvirt,
Cloud Hypervisor, Proxmox VE, Apple Virtualization.framework), a storage-pool
technology (btrfs, ZFS, LVM-thin, Ceph) or an external system reached over its
management API (Proxmox VE, OPNsense, PowerDNS, TrueNAS). They depend only on the
foundation and the contexts — never on an adapter or on each other — and the
composition root registers them. Keeping a remote management API out of the engine
adapters is one reason for the layer, not a rule that adapters have no HTTP:
`delonix-oci` has its own OCI registry client, and `delonix-telemetry` exports OTLP
over HTTP.

### `delonix-provider-libvirt`

**Purpose.** The libvirt/KVM VM backend (crate doc, ADR-0044): QEMU under
`libvirtd`, driven through `virsh`, behind the `VmBackend` port of `delonix-compute`.
It is a crate of its own, not part of `delonix-vm`, so the provider depends only on
the foundation and the contexts; the composition root registers it with `registration`.

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `LibvirtBackend` | the `VmBackend` implementation | `crates/providers/delonix-provider-libvirt/src/lib.rs:LibvirtBackend` |
| `registration` | the `BackendRegistration` the composition root seeds | `crates/providers/delonix-provider-libvirt/src/lib.rs:registration` |
| `libvirt_domain_xml` | the domain XML from a `VmConfig` (pure) | `crates/providers/delonix-provider-libvirt/src/lib.rs:libvirt_domain_xml` |
| `libvirt_report`, `LibvirtHost` | the capability declaration and the host probe behind it | `crates/providers/delonix-provider-libvirt/src/lib.rs` |
| `libvirt_uri`, `system_libvirt_usable`, `libvirt_cleanup` | which connection a domain lives on, and its teardown | `crates/providers/delonix-provider-libvirt/src/lib.rs` |

**Talks to.** `delonix-compute`, `delonix-model`, `delonix-node` and `delonix-host`, by
direct call. Host tools: `virsh` and `qemu-img`. Used by `delonix-vm`, which seeds
the registry with it.

**Notable external dependencies.** `tracing`, `libc`, `serde_json`.

**Tests.** Inline unit tests; `tests/live.rs` (`#[ignore]`, run with `--ignored`) boots a
real libvirt domain and fails naming what it lacks.

**Start reading at.** The crate doc, then `impl VmBackend for LibvirtBackend`, then
`libvirt_domain_xml`.

**Gotchas.** The process helpers at the top (`stable_cmd`, `capture`, `run_quiet`,
`binary_in_path`) are this crate's own copy: a provider may depend neither on another
provider nor on an adapter. What the copies must never diverge on is the fixed `C`
locale, and the test that pins it lives here too (crate doc).

### `delonix-provider-cloud-hypervisor`

**Purpose.** The Cloud Hypervisor VM backend (crate doc, ADR-0044): one
microVM per VMM process, driven over its api-socket, behind the `VmBackend` port of
`delonix-compute`. Its VMs sit on the holder's SDN through the node's `VmNetwork`,
reached through `delonix_compute::vm_registry::network()`; the composition root
registers it with `registration`.

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `CloudHypervisorBackend` | the `VmBackend` implementation | `crates/providers/delonix-provider-cloud-hypervisor/src/lib.rs:CloudHypervisorBackend` |
| `registration` | the `BackendRegistration` the composition root seeds | `crates/providers/delonix-provider-cloud-hypervisor/src/lib.rs:registration` |
| `cloud_hypervisor_report`, `CloudHypervisorHost` | the capability declaration and the host probe (binary, KVM, firmware) | `crates/providers/delonix-provider-cloud-hypervisor/src/lib.rs` |
| `DEFAULT_CH_FIRMWARES` | the firmware search order (EDK2 `CLOUDHV.fd` first) | `crates/providers/delonix-provider-cloud-hypervisor/src/lib.rs:DEFAULT_CH_FIRMWARES` |
| `VMM_MEMORY_OVERHEAD_MIB` | what the VMM's cgroup leaf is given on top of the guest's memory | `crates/providers/delonix-provider-cloud-hypervisor/src/lib.rs:VMM_MEMORY_OVERHEAD_MIB` |

**Talks to.** `delonix-compute`, `delonix-model` and `delonix-node`, by direct call.
Host tools: `cloud-hypervisor` (and its HTTP API on a unix socket) and `qemu-img`
for offline snapshots. Used by `delonix-vm`.

**Notable external dependencies.** `tracing`, `libc`, `kvm-ioctls` (the native KVM
probe).

**Tests.** Inline unit tests; `tests/live.rs` (`#[ignore]`, opt-in) proves CPU and memory
hotplug against a real Cloud Hypervisor VMM.

**Start reading at.** The crate doc, then `impl VmBackend for CloudHypervisorBackend`.

**Gotchas.**

- The IP of a Cloud Hypervisor VM is **computed** from its MAC, not observed
  (`ip_is_predicted`); a predicted IP is not proof the guest booted.
- The firmware order matters: with `rust-hypervisor-fw` first, none of the
  project's images boot; `DEFAULT_CH_FIRMWARES` puts the EDK2 build first.

### `delonix-provider-proxmox`

**Purpose.** A Proxmox VE target reached over its REST API, behind several of the
engine's ports: a `VmBackend` (VMs), the per-guest firewall of the node a VM or a system
container runs on (ADR-0052), the networking context's `SegmentProvider` (the cluster's
own SDN zones and vnets, behind `kind: NetworkZone`), `IpamProvider` and `DnsProvider`
(ADR-0059), and a `SystemContainerProvider` for the node's LXC containers (ADR-0058,
`kind: SystemContainer`). The target is one node, named explicitly — no inventory, no scheduling —
but each VM is addressed on the node it actually runs on, so a VM moved inside the
cluster is still found (ADR-0053). It never touches a local disk
(`manages_own_storage` is `true`) and is never auto-detected (`auto_selectable` is
`false`: answering "available?" would cost a network round trip). Its coverage of
the Proxmox API is a measured matrix, not a claim (ADR-0049,
`docs/proxmox/matrix-9.2.2.md`).

**Key modules**

| Module | Responsibility |
|---|---|
| `lib.rs` | `Target`, `Auth`, `Client` (every VM, disk, backup, guest-agent and upload call), the task `Ledger`, `ProxmoxBackend` (`impl VmBackend`), `registration`, `capability_report` |
| `error` | the crate's typed errors, one per HTTP status class |
| `cluster` | read-only view of the target's cluster (`provider describe proxmox --probe`) |
| `vm_firewall` | the node's own per-guest firewall: one policy engine over `GuestFirewall`, implemented for a VM (`QemuFirewall`, `/qemu/{vmid}/firewall/…`) and for a system container (`LxcFirewall`, `/lxc/{vmid}/firewall/…`) |
| `sdn`, `sdn_routing`, `sdn_lock` | the cluster's own SDN (zones, vnets, subnets, controllers, fabrics, DHCP, IP reservations, prefix lists, route maps) and the global SDN lock used as a transaction (`sdn_transaction`) |
| `network_zone` | `ProxmoxSegmentProvider`, the `SegmentProvider` implementation behind `kind: NetworkZone` |
| `ipam` | `ProxmoxIpamProvider`, the `IpamProvider` over the SDN's own IPAM (subnets, DHCP ranges, per-MAC reservations) |
| `dns` | `ProxmoxDnsProvider`, the `DnsProvider` over the zone's DNS controller (the node writes the records) |
| `lxc` | `ProxmoxSystemContainerProvider`, a system container on the node (ADR-0058): create from a template staged under its manifest digest, start/stop/destroy, live `resize` and `grow_rootfs`, snapshots, backups on the node's storage, full `clone_as`, offline `move_to` another node, and the firewall through `LxcFirewall` |

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `Target`, `Auth`, `ClientOptions` | node endpoint, node name, credentials, route trace | `crates/providers/delonix-provider-proxmox/src/lib.rs` |
| `Client` | the API client (`connect_with`, `wait_task`, `stage_import`, `stage_template`, …) | `crates/providers/delonix-provider-proxmox/src/lib.rs:Client` |
| `ProxmoxBackend` | the `VmBackend` implementation | `crates/providers/delonix-provider-proxmox/src/lib.rs:ProxmoxBackend` |
| `ProxmoxSystemContainerProvider` | the `SystemContainerProvider` implementation (`new(client, template_storage, rootfs_storage)`) | `crates/providers/delonix-provider-proxmox/src/lxc.rs:ProxmoxSystemContainerProvider` |
| `registration` | the `BackendRegistration` the composition root registers; does no I/O until the backend is chosen | `crates/providers/delonix-provider-proxmox/src/lib.rs:registration` |
| `capability_report`, `network_capability_report` | what the provider declares against the capability catalog (declared, never probed) | `crates/providers/delonix-provider-proxmox/src/lib.rs` |

**Talks to.** `delonix-compute` (the `VmBackend` and `SystemContainerProvider`
ports, the `Vm` record, the capability catalog), `delonix-networking` (the
`SegmentProvider`, `IpamProvider` and `DnsProvider` ports) and `delonix-model`. The node over
HTTPS with blocking `reqwest`. The CLI builds its target from the providers file or
the environment and registers it at startup
(`bins/delonix/src/cmd/vmbackends.rs:register_configured`).

**Notable external dependencies.** `reqwest` (blocking, rustls), `serde`,
`serde_json`, `sha2` (the checksum an upload is verified against by the node).

**Tests.** Inline unit tests; `tests/failure_injection.rs` drives the client
against a TLS mock node (401/403/404/409/5xx, a truncated body, a failed task, a
timeout); `tests/live.rs` runs against a real node and skips with a printed line
unless `DELONIX_PROXMOX_TEST_URL` is set (see
[Environment variables](environment-variables.md)).

**Start reading at.** Crate doc in `src/lib.rs`, then `Client::wait_task` and
`task_verdict`, then `impl VmBackend for ProxmoxBackend`.

**Gotchas.**

- Most operations return a task id, not a result. A finished task reports
  `status: stopped` whether it succeeded or not; the verdict is `exitstatus`, and
  `WARNINGS: <n>` is a success with warnings, not a failure (`task_verdict`).
- A lost answer is not a lost request: the task id is written to the VM's ledger
  (`<vmdir>/proxmox-tasks.json`) before the wait, and after a transport failure
  the client looks for the task or its effect instead of resending a write that is
  not idempotent. A test reads the crate's source and fails on a write outside the
  task path.
- A system container is addressed by the locator in its record (`proxmox:<node>:<vmid>`), but every
  operation resolves it through `located` (`src/lxc.rs`): when the container is not on the
  recorded node, the cluster (`/cluster/resources`) is asked where it is, so a move whose
  record was never updated is followed instead of read as gone — which would plan a second
  container.
- A privileged or nested system container is refused by design (ADR-0058): the provider's
  `refuse` and the CLI's `reject_privilege` (`unprivileged`, `privileged`, `features`, `nesting`
  in a manifest) answer DX-1540, instead of creating an unprivileged container and exiting 0.

### `delonix-provider-vz`

**Purpose.** Apple Virtualization.framework as a guest provider (crate doc,
ADR-0036 phase 2), **macOS-only**. It does not port the engine: it boots a real
Linux guest on the host's own hypervisor so the unmodified engine runs inside it —
the same shape `podman machine`, Colima and Lima take. Unlike every other VM backend
it is driven **in-process** through `objc2`, because on macOS the hypervisor is a
framework, not a VMM binary to shell out to.

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `GuestSpec` | what to boot | `crates/providers/delonix-provider-vz/src/lib.rs:GuestSpec` |
| `boot_blocking` | boot the guest and return only when it stops | `crates/providers/delonix-provider-vz/src/lib.rs:boot_blocking` |
| `Error` | the crate's own failure vocabulary | `crates/providers/delonix-provider-vz/src/lib.rs:Error` |

**Talks to.** No engine crate — it speaks its own failure vocabulary, and the
composition root (`delonix-machine`) classifies it. The framework binding is in
`src/darwin.rs`, compiled only on macOS.

**Notable external dependencies.** `thiserror`; on macOS only, `objc2`, `block2`,
`objc2-foundation` and `objc2-virtualization`.

**Tests.** Inline unit tests.

**Start reading at.** The crate doc, then `boot_blocking`, then `src/darwin.rs`.

**Gotchas.**

- The calling process must carry the `com.apple.security.virtualization`
  entitlement; an ad-hoc signature carrying it suffices (crate doc, `docs/macos.md`).
- The guest's lifetime is the process's lifetime: `boot_blocking` does not return
  while the guest runs, so the caller is a dedicated supervisor process.

### `delonix-provider-wsl`

**Purpose.** WSL2 as a guest provider (ADR-0148), for a **Windows** host. It drives
`wsl.exe` and builds nothing of its own: Windows already ships the hypervisor, the
kernel and the forwarding of the guest's ports to `localhost`. It compiles on every
target, so its tests run everywhere.

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `Wsl` | import, run, hold, stop and delete a distribution | `crates/providers/delonix-provider-wsl/src/lib.rs:Wsl` |
| `guest_path` | `C:\\src` as the guest sees it, `/mnt/c/src` | `crates/providers/delonix-provider-wsl/src/lib.rs:guest_path` |
| `Error` | the crate's own failure vocabulary | `crates/providers/delonix-provider-wsl/src/lib.rs:Error` |

**Talks to.** No engine crate, like `delonix-provider-vz`.

**Notable external dependencies.** `thiserror`.

**Tests.** Inline, over argument lists and captured output. The life cycle against a
stand-in for `wsl.exe` is in `bins/delonix-machine/src/wsl.rs`.

**Start reading at.** `crates/providers/delonix-provider-wsl/src/lib.rs`.

**Gotchas.** WSL stops a distribution when no `wsl.exe` is attached to it, whatever
runs inside: `Wsl::hold` is what keeps a detached container alive.

### `delonix-provider-opnsense`

**Purpose.** A `GatewayProvider` (ADR-0051) backed by an OPNsense appliance's own
REST API: firewall aliases and filter rules for node-egress and perimeter policy,
behind `kind: NetworkGateway`, and — through `OpnsenseNatProvider` — the
networking context's `NatProvider` (source and destination NAT, ADR-0059 F5). Only a generated key/secret pair authenticates (a GUI
account is refused by the appliance). Registering does no I/O; the appliance is
contacted the first time the provider is selected.

**Key modules**

| Module | Responsibility |
|---|---|
| `lib.rs` | `Target`, `Auth`, `Client` (`ensure_alias`, `ensure_rule`, `commit`, `pending_changes`, …), `OpnsenseGatewayProvider` (`impl GatewayProvider`), `register_with` |
| `nat` | `OpnsenseNatProvider` (`impl NatProvider`): source NAT and destination NAT |
| `capabilities` | `capability_report`, declared and never probed |
| `error` | the crate's typed errors |

**Talks to.** `delonix-networking` (the `GatewayProvider` and `NatProvider` ports and
their registries), `delonix-compute` (the capability catalog),
`delonix-model`. The appliance over HTTPS with blocking `reqwest`. The CLI
registers it from the providers file or the environment
(`bins/delonix/src/cmd/gatewayproviders.rs`).

**Notable external dependencies.** `reqwest` (blocking, rustls), `serde`,
`serde_json`.

**Tests.** Inline unit tests; `tests/failure_injection.rs` against a TLS mock
appliance (302/401/403/404, a validation failure at HTTP 200, a truncated body);
`tests/live.rs` against a real appliance, skipped when unconfigured.

**Start reading at.** Crate doc in `src/lib.rs` (what the live spike measured, and
the ownership rules), then `Client::request`, then `impl GatewayProvider`.

**Gotchas.**

- A validation failure comes back as HTTP **200** with `"result":"failed"`;
  `Client::request` inspects every 2xx body for it. No credentials at all answer
  `302` (a redirect to the GUI login), so the client never follows redirects.
- An object is the engine's by its mark, not by its name: every alias and rule the
  crate creates carries a firewall category `delonix-owner:<token>`
  (`delonix_networking::ownership::OwnerMark`). A same-named object without the mark is
  refused, one of ours edited on the appliance is reported as drifted, and a commit
  refuses when someone else's changes are staged, because the appliance's apply
  pushes the whole configuration.
- A failure crosses the `GatewayProvider` trait through `delonix_model::Error::from`,
  never `into_root`, which strips the dictionary number: measured on the zone
  provider, a `DX-5340` refusal arrived as a bare `5000` (comment above
  `impl GatewayProvider for OpnsenseGatewayProvider`).

### `delonix-provider-powerdns`

**Purpose.** A minimal client for the HTTP API of ONE PowerDNS authoritative server,
holding the credential the operator gave **the engine** in `providers.yaml`
(`type: powerdns`, ADR-0064 D6). A segment provider with a DNS role (Proxmox SDN's
`powerdns` plugin) writes a gateway's A and PTR records itself and leaves some behind,
and no node API removes them; this crate removes them through the DNS server's own
API. It only removes, never creates (crate doc).

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `Client::connect` | prove the server URL and the key | `crates/providers/delonix-provider-powerdns/src/lib.rs:Client` |
| `Client::remove_record` | remove ONE `(name, type, content)` record from its rrset, keeping the rest; `Removal::Absent` when it is not there | `crates/providers/delonix-provider-powerdns/src/lib.rs` |
| `Target` | server URL, key, `allow_plain_http`, and the TLS options (`insecure_tls`, `ca_cert_pem`) | `crates/providers/delonix-provider-powerdns/src/lib.rs:Target` |

**Talks to.** `delonix-model`; the server over HTTP(S). Used by
`bins/delonix/src/cmd/dns_cleanup.rs`.

**Notable external dependencies.** `reqwest`, `serde_json`, `tracing`.

**Tests.** Inline unit tests; `tests/mock.rs` against a mock server; `tests/live.rs`
against a real server, skipped when unconfigured.

**Start reading at.** The crate doc, then `Client::remove_record`.

**Gotchas.**

- PowerDNS answers «no such zone» and «wrong server id» with the same bare 404;
  `connect` proves the server id first so a later 404 means the zone.
- The API has no conditional write: between the read and the `PATCH`, another
  writer's change to the same rrset can be lost.
- PowerDNS's built-in webserver speaks no TLS, so `http://` must be allowed
  explicitly (`Target::allow_plain_http`).

### `delonix-provider-truenas`

**Purpose.** Provisioning on a TrueNAS SCALE appliance: dataset, quota, NFS share
and permissions, so a `kind: Volume` does not require them made by hand. It only
**creates** what lives on the NAS; mounting stays in `delonix-volume` through the
same path as a hand-made share.

**Key modules.** `lib.rs`, and `error` (the crate's typed errors).

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `Client::connect` | connect and pin a supported major version | `crates/providers/delonix-provider-truenas/src/lib.rs:Client` |
| `Client::ensure_dataset`, `set_permissions`, `ensure_nfs_share` | idempotent provisioning | `crates/providers/delonix-provider-truenas/src/lib.rs` |
| `Client::remove_nfs_share`, `remove_dataset` | teardown | `crates/providers/delonix-provider-truenas/src/lib.rs` |
| `validate_quota`, `validate_target_url`, `validate_dataset_name` | input checks before any request | `crates/providers/delonix-provider-truenas/src/lib.rs` |

**Talks to.** `delonix-model` only; the appliance over HTTPS. Used by
`bins/delonix/src/cmd/provision.rs`.

**Notable external dependencies.** `reqwest` (blocking, rustls), `serde`,
`serde_json`.

**Tests.** Inline unit tests; `crates/providers/delonix-provider-truenas/tests/live.rs`
against a real appliance, skipped when unconfigured.

**Start reading at.** Crate doc in `src/lib.rs` (four measured findings), then
`Client::connect`, then `ensure_dataset`.

**Gotchas.** Some calls return a job id that must be polled (`wait_job`). Numeric
properties can be `null`; "no quota" is not the number 0 (crate doc).

### `delonix-provider-btrfs`

**Purpose.** The `btrfs` storage-pool driver (crate doc, ADR-0067 D1, phase P2). A
pool is a btrfs filesystem the administrator mounted; a container volume is a
subvolume `<path>/<volume>` holding the owner stamp (`.delonix-volume.json`) and
`_data`. Everything runs in the engine's own process, unprivileged; the hard quota
(a qgroup limit) is applied only when the engine runs as root (`mode: in-process`),
otherwise a pool volume's size is a monitored quota, like a `dir` pool's.

**Main public API.** `BtrfsDriver` (`impl StoragePoolDriver`, `new(run, rmtree,
qgroups)`), `ID`, `is_subvolume`, `parse_show_devices` —
`crates/providers/delonix-provider-btrfs/src/lib.rs`.

**Talks to.** `delonix-storage` only (the driver port and the `Run` port through
which it runs `btrfs`). Registered by the CLI and by `delonix-storage-helper`.

**Notable external dependencies.** `serde`, `serde_json`, `libc`.

**Tests.** `src/tests.rs`, with the tool answers injected through `Run`.

**Start reading at.** The crate doc, then `impl StoragePoolDriver for BtrfsDriver`.

**Gotchas.** btrfs cannot be mounted inside a user namespace, so the pool is always
the administrator's mount; deleting a non-empty subvolume unprivileged needs the pool
mounted with `user_subvol_rm_allowed`, which `create-pool` does (crate doc).

### `delonix-provider-zfs`

**Purpose.** The `zfs` storage-pool driver (crate doc, ADR-0067 D1, phase P3). A pool
is a parent dataset the administrator declared; a container volume is a child
dataset with `refquota` as its hard quota, mounted under the helper's fixed root. The
owner stamp is a set of ZFS user properties on the dataset (`delonix.io:*`). Reading
a pool needs only a readable `/dev/zfs` and runs in the engine's process; making and
destroying a volume mounts and unmounts a filesystem, so it goes through the
privileged helper.

**Main public API.** `ZfsDriver` (`impl StoragePoolDriver`, `new(run, mount_root)`),
`ID`, `classify`, `parse_props`, `parse_usage`, `zpool_of` —
`crates/providers/delonix-provider-zfs/src/lib.rs`.

**Talks to.** `delonix-storage` only. Host tools `zfs` and `zpool`, in scripted mode
(`-H`, `-p`). Registered by the CLI and by `delonix-storage-helper`.

**Tests.** `src/tests.rs`.

**Start reading at.** The crate doc, then `classify`, then
`impl StoragePoolDriver for ZfsDriver`.

### `delonix-provider-lvm`

**Purpose.** The `lvm-thin` storage-pool driver (crate doc, ADR-0067 D1, phase P4). A
pool is a thin pool `<vg>/<thinPool>` the administrator declared; a container volume
is a thin logical volume `dlx-<volume>` with an ext4 filesystem, mounted under the
helper's fixed root, and the owner stamp is a set of LVM tags on the logical volume.
Everything goes through device-mapper, so every operation needs root: the engine
reaches this driver through the privileged helper (or as a root engine in
`mode: in-process`), never unprivileged.

**Main public API.** `LvmThinDriver` (`impl StoragePoolDriver`, `new(run,
mount_root)`), `ID`, `classify`, `parse_report`, `lv_name`, `stamp_tags`,
`stamped_for` — `crates/providers/delonix-provider-lvm/src/lib.rs`.

**Talks to.** `delonix-storage` only. Host tools `lvs`, `lvcreate` and their
siblings, read in `lvmreport(7)` JSON. Registered by the CLI and by
`delonix-storage-helper`.

**Notable external dependencies.** `serde_json`.

**Tests.** `src/tests.rs`.

**Start reading at.** The crate doc, then `classify`, then
`impl StoragePoolDriver for LvmThinDriver`.

**Gotchas.** A tool's answer is classified, never trusted by its exit status: an
unprivileged `lvs` prints a warning, lists nothing and exits 0 — «could not
determine», never «no pool» (ADR-0067 D3.5).

### `delonix-provider-ceph`

**Purpose.** Native Ceph support (crate doc, ADR-0081): four surfaces of one cluster,
each reached by running the native Ceph client tools through the storage `Run` port,
never by linking `librados`. **RADOS** is read by `cluster_health` (`ceph status`);
**RBD** hands out block volumes (`RbdDriver`, a block-shaped `StoragePoolDriver`,
driver id `ceph-rbd`); **CephFS** hands out filesystem volumes (`CephFsDriver`, driver
id `cephfs`); **RGW** (`Rgw`) administers tenant S3 identities and their buckets — it
is not a pool driver, because a bucket has no volume shape.

**Key modules.** `ceph` (`CephCtx`: the `ceph.conf` and cephx user a driver runs as —
never the key, which stays in the keyring), `rbd`, `cephfs`, `rgw`.

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `drivers` | the two pool drivers, ready to register | `crates/providers/delonix-provider-ceph/src/lib.rs:drivers` |
| `cluster_health` | the cluster's state and capacity, or `None` | `crates/providers/delonix-provider-ceph/src/lib.rs:cluster_health` |
| `RbdDriver`, `CephFsDriver` | the pool drivers | `crates/providers/delonix-provider-ceph/src/rbd.rs`, `crates/providers/delonix-provider-ceph/src/cephfs.rs` |
| `Rgw` | S3 identities and bucket administration | `crates/providers/delonix-provider-ceph/src/rgw.rs:Rgw` |

**Talks to.** `delonix-storage` only. Host tools: `ceph` (including `ceph fs` for CephFS
subvolumes), `rbd` and `radosgw-admin`. Registered by the CLI, `delonix-node-api-bin` and
`delonix-storage-helper`.

**Notable external dependencies.** `serde`, `serde_json`; `reqwest`, `ring`, `base64`
and `httpdate` for the one S3 call (a bucket is created by an S3 `PUT`, which
`radosgw-admin` cannot do — the `Cargo.toml` comment).

**Tests.** Inline unit tests; `tests/live.rs` drives a real cluster, every test
`#[ignore]`.

**Start reading at.** The crate doc in `src/lib.rs`, then `src/rbd.rs`.

## Interfaces

Interfaces expose the engine over a protocol. Each server runs as its own binary;
`delonix serve <x>` and `delonix mcp` `exec` it
(`bins/delonix/src/cmd/serve.rs:exec_server`).

### `delonix-cri`

**Purpose.** A Kubernetes CRI server (`runtime.v1` RuntimeService and ImageService
over gRPC on a unix socket), so a kubelet or `crictl` can use the engine as the
node runtime. It also serves the streaming endpoints for exec/attach/port-forward
(WebSocket and SPDY). It keeps its own sandbox and container records under
`<root>/cri/` and does **not** start containers in-process.

**Key modules**

| Module | Responsibility |
|---|---|
| `lib.rs` | generated `cri` stubs, `DelonixImage` (ImageService), `serve_blocking` |
| `runtime_svc` | RuntimeService: `version`, `status`, runtime config, dispatch to lifecycle |
| `runtime_svc/lifecycle` | pod sandboxes and containers |
| `streaming`, `spdy` | exec/attach/port-forward streaming servers |
| `cap_ceiling` | node-level upper bound on capabilities |
| `child_handle` | a spawned child handle safe against pid reuse |
| `lib.rs` (ports) | `ImageOps`, `ContainerOps`, `RuntimeOps`, `NetworkOps`, `WarmOps`: what the server asks of the composed engine; the executable in `bins/delonix-cri-bin` implements them |

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `serve_blocking` | run the gRPC server on a socket | `crates/interfaces/delonix-cri/src/lib.rs:serve_blocking` |
| `CapCeiling`, `CeilingMode` | capability ceiling config | `crates/interfaces/delonix-cri/src/cap_ceiling.rs` |
| `lifecycle::run_pod_sandbox`, `create_container`, `start_container` | the lifecycle entry points | `crates/interfaces/delonix-cri/src/runtime_svc/lifecycle.rs` |

**Talks to.**

- Clients: gRPC over a unix socket (`tonic`); stubs generated by `build.rs` from
  `crates/interfaces/delonix-cri/proto/api.proto`.
- Images, the container store, the Linux mechanism (`reconcile_status`, cgroup
  updates, the capability dictionary) and the SDN/CNI mechanism: through the
  port traits in `src/lib.rs` (`ImageOps`, `ContainerOps`, `RuntimeOps`,
  `NetworkOps`). The crate's normal dependencies name no adapter;
  `bins/delonix-cri-bin` mounts a `delonix_engine::Engine` and hands it in
  (ADR-0040 A5). The warm-plane pool is reached the same way, through `WarmOps`.
- Admission: `delonix_security::gate`, the same gate the CLI runs.
- Starting, stopping and removing: runs the `delonix` CLI
  (`delonix_host::dispatch::cli_bin`) with `DELONIX_ROOT` and `DELONIX_INTERNAL=1`.
  `start_container` writes the `RunOpts` as a JSON file and runs
  `delonix __apirun <file>`, under `nsenter --net=<netns>` when the sandbox has a
  CNI namespace (`delonix_detached_why_in`). The module doc gives the reason: the
  server is multi-threaded and `clone`/`fork` are not safe there.
- Pod network: the node's CNI chain through `NetworkOps`, or `delonix net netns
  attach` as a subprocess (rootless without CNI). The CRI keeps the networking
  policy (root/rootless branching, refusals, `CNI_ARGS`); only the mechanism
  crosses the port.

**Notable external dependencies.** `tonic`, `prost` (+ `tonic-build`), `tokio`,
`tokio-stream`, `axum` (WebSocket), `hyper`, `hyper-util`, `futures-util`,
`flate2`; dev-only `tower` for the gRPC round-trip test.

**Tests.** Inline unit tests; `crates/interfaces/delonix-cri/tests/grpc_status.rs`
does a real gRPC round trip over a unix socket.

**Start reading at.** The port traits in `src/lib.rs`, then `src/runtime_svc.rs`,
then `src/runtime_svc/lifecycle.rs` (`run_pod_sandbox`, `start_container`); the
executable is `bins/delonix-cri-bin/src/main.rs`.

**Gotchas.**

- stderr of a detached engine run goes to a **file**, never a pipe: the
  container inherits the descriptor and a pipe would never reach EOF
  (`delonix_detached_why` doc).
- The runtime config must answer `Cgroupfs` (`engine_cgroup_driver`); the proto's
  zero value is `SYSTEMD`, so a default brings back the pod-kill loop the comment
  measured (ADR 0038).
- Never re-run the server's own executable to run a command; `cli_bin` exists
  because doing so bound the socket again.

### `delonix-mgmt`

**Purpose.** The local management API: HTTP+JSON over a unix socket, accepted only
for the calling uid (`SO_PEERCRED`). Reads (volumes, containers, images, networks,
VMs) are library calls; container mutations run the `delonix` CLI so they take the
engine's real path. It also collects the dashboard summary and publishes
Prometheus gauges. Its crate doc says new local clients belong on the node contract
of ADR-0040/0041 rather than these routes.

**Key modules**

| Module | Responsibility |
|---|---|
| `lib.rs` | `serve_blocking`, the `axum` router, handlers, `run_cli` |
| `dashstats` | the scrape's half of the resource summary: the `VmView` port shared with `delonix-mcp`, the wall-clock ceiling (`collect_with_timeout`), the Prometheus publishers and the per-container network cache; the aggregation itself is `Engine::dash_summary` |

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `serve_blocking` | run the server | `crates/interfaces/delonix-mgmt/src/lib.rs:serve_blocking` |
| `dashstats::collect_with_timeout` | the summary under a wall-clock ceiling, for `/metrics` | `crates/interfaces/delonix-mgmt/src/dashstats.rs:collect_with_timeout` |

**Talks to.** The composed engine through the `EngineOps` port (`src/lib.rs`):
images, containers, volumes, networks and VMs reach this crate as that trait,
implemented in `bins/delonix-mgmt-bin/src/main.rs` and
`bins/delonix/src/cmd/engine_vms.rs` over a mounted `delonix_engine::Engine`.
Direct calls only to `delonix-model`, `delonix-node`, `delonix-compute`
(`Container`), `delonix-host` (`peer_cred`, `dispatch`) and `delonix-telemetry`.
Mutations: the `delonix` CLI as a subprocess (`run_cli`).

**Notable external dependencies.** `axum`, `tokio`, `hyper`, `hyper-util`,
`tower`.

**Tests.** Inline unit tests using `tower` against the router.

**Start reading at.** The router in `src/lib.rs` (`.route(` calls), then
`run_cli`, then `src/dashstats.rs`.

**Gotchas.** Arguments passed to the CLI are validated to reject a leading `-`
(`valid_arg`), otherwise an id could be parsed as a flag.

### `delonix-node-api`

**Purpose.** The node contract `delonix.node.v1` served as gRPC and HTTP/JSON from
the same `proto/` files (ADR-0040 D4, ADR-0042, ADR-0050 D5): on a local unix socket
(`0600`, every connection checked with `SO_PEERCRED` against the server's uid), or on
a TCP socket with mutual TLS (ADR-0096). The services registered on the socket are
listed in `src/service.rs` (`router`): `NodeService`, `NetworkService`,
`VolumeService`, `ContainerService`, `OperationService`, `VirtualMachineService`,
`StorageService`, `ImageService`, `PodService` and `StackService`. Mutations answer
an `Operation` persisted under the state root before the work starts (ADR-0042
step E). The crate doc in `src/lib.rs` describes what each service serves today and
which RPCs still answer `UNIMPLEMENTED`.

**Key modules**

| Module | Responsibility |
|---|---|
| `lib.rs` | `serve_blocking`, `serve`, the generated `proto::v1` (prost/tonic stubs and the pbjson proto3 JSON) |
| `service` | `NodeApi` (the service implementations) and `router` (every gRPC service and the REST routes on one `axum` router) |
| `transcode` | the REST encoding, generated by `build.rs` from the `google.api.http` annotations |
| `operations` | the `Operation` ledger under the state root |
| `networks`/`network_ops`, `volumes`/`volume_ops`, `vms`/`vm_ops`, `containers`/`container_*`, `pods`/`pod_ops`, `images`/`image_ops`, `stacks`, `storage` | the reads and the mutations of each service |
| `store`, `vms`, `net_ops`, `volume_store`, `image_repo`, `linux_lifecycle`, `run_resolver`, `provider_reports`, `storage_backend` | the port traits (`StorePort`, `VmPort`, `NetworkOps`, `VolumeStore`, `ImageRepo`, `LinuxLifecycle`, `RunResolver`, `ProviderReports`, `CephStorage`) the executable implements over the engine |
| `providers` | the providers of this node as the contract carries them |

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `serve_blocking` | run the server | `crates/interfaces/delonix-node-api/src/lib.rs:serve_blocking` |
| `router` | the router both transports share, used directly by the in-process tests | `crates/interfaces/delonix-node-api/src/service.rs:router` |

**Talks to.** Through its port traits, implemented in
`bins/delonix-node-api-bin/src/main.rs` over a mounted `delonix_engine::Engine` and
the adapters the executable names. Direct dependencies: `delonix-model`,
`delonix-compute`, `delonix-node` (allocator tuning), `delonix-host` (`peer_cred`,
`dispatch`), `delonix-security` (the admission `gate`), `delonix-storage` and
`delonix-pool-helper` (storage pools).

**Notable external dependencies.** `tonic`, `prost`, `pbjson`/`pbjson-types`,
`axum`, `hyper`, `tokio`; `tonic-build` and `pbjson-build` at build time (needs
`protoc`).

**Tests.** Inline unit tests; `tests/` drives the real server over the unix socket
with the generated client (`grpc_list_providers.rs`,
`grpc_virtual_machine_service.rs`, `grpc_watch_events.rs`), checks mutual TLS
(`tls_mtls.rs`), and holds live tests that run against a real host
(`live_container_lifecycle.rs`, `storage_live.rs`, …).

**Start reading at.** Crate doc in `src/lib.rs`, then `src/service.rs` (`router`),
then `src/operations.rs` and one service pair (`src/networks.rs`,
`src/network_ops.rs`).

**Gotchas.**

- The REST routes are not written by hand: `build.rs` generates the route table
  from the `google.api.http` annotations (`transcode`). A route of a service not yet
  served answers 501 (DX-6001); a path the contract does not have, 404 (DX-4001).
- Errors on the REST encoding are RFC 9457 `application/problem+json` documents
  carrying the same `DX-` codes the CLI exits with.

### `delonix-mcp`

**Purpose.** A Model Context Protocol server: a local AI control surface. Stdio
transport only; a child process of one client session, never a daemon. The single
principal is the local uid. Tool inputs are typed and schema-validated; outputs are
JSON text. It keeps a local audit log and an in-process task registry.

**Key modules**

| Module | Responsibility |
|---|---|
| `lib.rs` | `DelonixMcp` tools (`runtime.info`, `resource.list`, `container.restart`, `workload.usage`, …), `serve_stdio`, `doctor_checks` |
| `risk` | risk level per tool |
| `audit` | append-only `mcp/audit.log` |
| `tasks` | session-scoped task registry |

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `serve_stdio` | run the server | `crates/interfaces/delonix-mcp/src/lib.rs:serve_stdio` |
| `DelonixMcp` | the tool handler | `crates/interfaces/delonix-mcp/src/lib.rs:DelonixMcp` |
| `capabilities_table`, `doctor_checks` | `delonix mcp capabilities` / `doctor` | `crates/interfaces/delonix-mcp/src/lib.rs` |

**Talks to.** Reads go through the `EngineReads` and `VmView` port traits
(`src/lib.rs`), implemented in `bins/delonix-mcp-bin/src/main.rs` over a mounted
`delonix_engine::Engine`. Direct dependencies: `delonix-model`, `delonix-node`,
`delonix-compute`, `delonix-host`, and `delonix-mgmt` (`dashstats`). Mutations run the
`delonix` CLI (`run_cli_blocking`, via `delonix_host::dispatch::cli_bin`).

**Notable external dependencies.** `rmcp` (server, stdio transport), `schemars`,
`tokio`, `sha2` (argument hashes in the audit log).

**Tests.** Inline unit tests (`tempfile` dev-dependency).

**Start reading at.** Crate doc in `src/lib.rs`, the `#[tool(` handlers, then
`src/risk.rs`.

**Gotchas.** Same as the CRI: mutations go through `cli_bin`, never
`current_exe()` (that is the server itself).

## Assembly

The assembly layer holds the engine's composition root. It may depend on everything
below it — never on an interface or a binary — and is mounted by the binaries.

### `delonix-engine`

**Purpose.** The engine's single composition root (crate doc, ADR-0040 D1/A5). It
decides which adapter and which provider serve each port, and exposes one `Engine`
with a service per context. An interface receives the `Engine` already mounted, as
an implementation of its own port traits supplied by its binary, and never learns
what is underneath. The migration is incremental (R3a–e in the crate doc): the VM
backend registry is still seeded by `delonix-vm`, and more services move here slice
by slice.

**Main public API**

| Item | What it is | Where |
|---|---|---|
| `Engine::mount` | mount the engine over a `DELONIX_ROOT` | `crates/assembly/delonix-engine/src/lib.rs:Engine` |
| `Engine::vms`, `containers`, `volumes`, `networks`, `images` | the services: `VmService`, `ContainerService`, `VolumeService`, `NetworkService`, `ImageService` | `crates/assembly/delonix-engine/src/lib.rs` |
| `Engine::provider_reports`, `dash_summary`, `workload_series` | the cross-context reads the servers expose | `crates/assembly/delonix-engine/src/lib.rs` |

**Talks to.** `delonix-compute`, `delonix-model`, and the adapters `delonix-linux`,
`delonix-oci`, `delonix-scanner`, `delonix-sdn`, `delonix-state`, `delonix-telemetry`,
`delonix-vm` and `delonix-volume`, by direct call. Mounted by `delonix-bin`,
`delonix-cri-bin`, `delonix-mcp-bin`, `delonix-mgmt-bin` and `delonix-node-api-bin`.

**Notable external dependencies.** `serde_json`.

**Tests.** Inline unit tests.

**Start reading at.** The crate doc and `Engine` in `src/lib.rs`, then one service
(`VmService`), then the port implementations in a binary
(`bins/delonix-cri-bin/src/main.rs:EnginePorts`).

## Binaries

### `delonix-bin` (binary `delonix`)

**Purpose.** The CLI and the composition root. It parses commands (`clap`),
translates every entry point (flags, manifests, compose files, the Docker Engine
API slice, kind clusters) into engine calls, wires adapters to context ports, loads
manifests and applies each Kind, and prints (with the `po` translation catalog).
Hidden internal verbs (`netns pin`, `netns control`, `__apirun`, `__rmtree`,
`__ovlhold`, …) are intercepted in `main` before argument parsing so re-executed
processes land in the right code. It also hosts the Docker API slice and the L7
ingress proxy in-process.

**Key modules** (a selection; one module per command group in `src/cmd/`)

| Module | Responsibility |
|---|---|
| `main.rs` | internal-verb interception, `run`, backend and network registration |
| `cmd/container.rs` | `container` group; `cmd_run` composes the run use case |
| `cmd/manifest.rs` | manifest loading (`load`), lowering of `Stack`/`Workload` |
| `cmd/stack.rs` | `stack plan/apply/destroy`: plan, per-Kind apply, converge, prune, revisions |
| `cmd/vm.rs`, `cmd/vmimage.rs`, `cmd/vmfile.rs` | VMs, VM images, VMfile |
| `cmd/network.rs`, `cmd/firewall.rs`, `cmd/netns.rs` | networks, ingress/egress, holder commands |
| `cmd/image.rs`, `cmd/build.rs` | images and builds |
| `cmd/serve.rs`, `cmd/mcp.rs` | `exec` into the server binaries; `serve docker-api` in-process |
| `cmd/dockerapi.rs` | Docker Engine API slice; `run_from_spec_file` for `__apirun` |
| `cmd/policy.rs` | node runtime policy via `delonix-security` |
| `cmd/hosts.rs`, `cmd/hosts_file.rs` | `hosts sync` (not a stable group) and the per-state-root managed block of the host's `/etc/hosts`, shared with `hosts: [host]` on an `HTTPRoute` (ADR-0046, ADR-0048 phase 2); the recompute is `desired_hosts`/`sync_hosts_now` in `cmd/ingress_proxy.rs`, called from `rebuild()` |
| `cmd/vmbackends.rs`, `cmd/gatewayproviders.rs`, `cmd/network_zone_providers.rs` | register the configured remote providers (Proxmox VE as VM backend and SDN zone provider, OPNsense as gateway provider) |
| `cmd/system_container.rs` | `kind: SystemContainer` and the `systemcontainer` group (snapshots, `clone`, `move`): the composition root that turns the Proxmox configuration into a `SystemContainerProvider`, pulls the image with the engine's own pull, keeps a registry of locators, and reads what the container is back from the node on every plan (ADR-0058) |
| `cmd/provider.rs`, `cmd/providers_config.rs` | `provider ls/describe/matrix` against the capability catalog; the node's `providers.yaml` (ADR-0054): lookup, parsing, `provider config show/validate/schema` |
| `cmd/output.rs`, `cmd/po.rs` | tables/describe output, translation catalog |

**Main public API.** Not a library. The entry points a contributor meets first:
`bins/delonix/src/main.rs:run`,
`bins/delonix/src/cmd/container.rs:cmd_run`,
`bins/delonix/src/cmd/stack.rs:build_plan`.

**Talks to.** Most engine crates by direct call (see the table), and the composed
engine through `delonix-engine`; not `delonix-cri`, `delonix-mcp` or
`delonix-node-api`, whose servers it reaches by `exec`. Server binaries by `exec`. Host tools directly from some
commands: `ssh`/`scp` (cluster bootstrap), `virsh`, `qemu-img`, `virt-ls`/`virt-cat`
(VM images), `systemctl`/`loginctl`/`systemd-run` (boot units, cgroup scopes),
`tcpdump`, `ip`, `ss`, `kubectl`. Re-executes itself for namespace entry
(`reexec_into_netns`) and mapped-uid operations.

**Notable external dependencies.** `clap`, `clap_complete`; `hyper`,
`hyper-util`, `tokio`, `tokio-rustls`, `rustls-pemfile`, `rcgen` (the embedded L7
proxy; Cargo.toml comment: already in the tree via other crates); `ratatui` (the
interactive dashboard, confined to this binary); `serde_yaml` (manifests);
`schemars` (schema generation); `oci-spec` (runtime); `reqwest`.

**Tests.** Many inline `#[cfg(test)]` modules, including CLI-shape tests in
`main.rs` (help translations, stability classification, dead command references);
`bins/delonix/tests/architecture.rs` checks that the documented
architecture matches the code. `build.rs` embeds the project templates.

**Start reading at.** `src/main.rs` (`main`, then `run`), then
`src/cmd/container.rs:cmd_run`, then `src/cmd/stack.rs`.

**Gotchas.**

- Adding a command means updating every entry point that duplicates it, the `pt.po`
  catalog and the help tests; follow the feature checklist in
  [Contribution workflow](contributing-workflow.md).
- The engine binary's hidden verbs are matched on raw `argv` before `clap`;
  renaming a public command does not rename them.
- `main` installs a SIGPIPE handler before anything else (`install_sigpipe_handler`).
  A closed stdout or stderr (`delonix image ls | head`) still ends the process
  quietly, as with the default disposition; any other broken pipe — a registry that
  closes the upload socket — makes the write fail with `EPIPE`, so the caller's
  retry and error line run instead of the process dying with status 141 and no
  message. The handler applies to the whole binary, so an `EPIPE` on an internal
  pipe is now an error the code returns.

### `delonix-mgmt-bin` (binary `delonix-mgmt`)

**Purpose.** The executable of the local management API. Checks the dispatch
version, reads `--addr` / `DELONIX_API_ADDR` (default
`unix:///run/delonix-mgmt.sock`) and `DELONIX_ROOT` (default `/var/lib/delonix`),
then calls `delonix_mgmt::serve_blocking`.

**Talks to.** `delonix-mgmt` (it implements the `EngineOps` port over a mounted
`delonix_engine::Engine`), `delonix-host` (`dispatch`), `delonix-telemetry` (`init`).
Run by `delonix serve api`.

**Tests.** Inline unit tests in `src/main.rs`.

**Start reading at.** `bins/delonix-mgmt-bin/src/main.rs`.

### `delonix-node-api-bin` (binary `delonix-node-api`)

**Purpose.** The executable of the node API. Answers `--version` before anything
else, checks the dispatch version, reads `--addr` / `DELONIX_NODE_API_ADDR`
(default `unix:///run/delonix-node.sock`), then calls
`delonix_node_api::serve_blocking`.

**Talks to.** `delonix-node-api` (it implements the server's port traits over a
mounted `delonix_engine::Engine` and the adapters it names), `delonix-host`
(`dispatch`), `delonix-telemetry` (`init`). Run by `delonix serve node-api`.

**Tests.** Inline unit tests for the version flag and the address precedence;
`tests/socket_activation.rs`.

**Start reading at.** `bins/delonix-node-api-bin/src/main.rs`.

### `delonix-mcp-bin` (binary `delonix-mcp`)

**Purpose.** The executable of the MCP server. Verbs `serve [--transport stdio]`,
`doctor`, `capabilities`.

**Talks to.** `delonix-mcp` (`serve_stdio`, `doctor_checks`,
`capabilities_table`; it implements `EngineReads` and `VmView` over a mounted
`delonix_engine::Engine`), `delonix-host` (`dispatch`), `delonix-telemetry`.
Run by `delonix mcp <verb>`.

**Notable external dependencies.** `tokio`.

**Tests.** Inline unit tests in `src/main.rs`; `tests/version_flag.rs`.

**Start reading at.** `bins/delonix-mcp-bin/src/main.rs`.

### `delonix-cri-bin` (binary `delonix-cri`)

**Purpose.** The CRI server's executable; the kubelet speaks to its unix socket
(`--container-runtime-endpoint=unix:///run/delonix-cri.sock`). People reach it as
`delonix serve cri`, which `exec`s this binary. It is the layer allowed to name the
assembly (ADR-0040 A5): it mounts the `Engine` and hands the `delonix-cri` server its
ports, so the interface composes no adapter (crate doc). Flags beat environment
variables, which beat the defaults: `--addr`/`DELONIX_CRI_ADDR`,
`--cap-ceiling`/`DELONIX_CRI_CAP_CEILING`,
`--cap-ceiling-mode`/`DELONIX_CRI_CAP_CEILING_MODE`.

**Key modules.** `main.rs` (`EnginePorts`: `impl ImageOps`, `ContainerOps`,
`RuntimeOps`, `NetworkOps` over the engine and the adapters it names) and `warm.rs`
(the `WarmOps` port over `delonix-warm` and `delonix-sdn`, for the isolated native-SDN
path of a rootless pod member only).

**Talks to.** `delonix-cri`, `delonix-engine`, `delonix-linux`, `delonix-sdn`,
`delonix-warm`, `delonix-host` (`dispatch`) and `delonix-telemetry`.

**Tests.** Inline unit tests in `src/main.rs`; `tests/version_flag.rs`.

**Start reading at.** `bins/delonix-cri-bin/src/main.rs`.

### `delonix-storage-helper` (binary `delonix-storage-helper`)

**Purpose.** The privileged side of the storage pools (crate doc, ADR-0067 D3,
option A). Two ways to run it, and only two. With **no arguments** it serves ONE
connection: systemd's `delonix-storage-helper.socket` (`Accept=yes`) starts one
instance per connection with the connection on standard input; it reads one
request, asks the kernel who sent it (`SO_PEERCRED`), serves it within the
administrator's allowlist (`/etc/delonix/storage-pools.yaml`) and replies — it never
listens, never stays, and never takes a uid, a device, a path or a command from the
request. **`create-pool <name> [--wipe-devices]`** and **`destroy-pool <name>`** are
the administrator's, at a terminal, as root, and are never served over the socket.

**Talks to.** `delonix-pool-helper` (the protocol and `serve`), `delonix-storage`, the
pool drivers (`delonix-volume` for `dir`, and the btrfs, ZFS, LVM-thin and Ceph
providers) and `delonix-model`.

**Notable external dependencies.** `libc`, `serde_yaml` (the allowlist decoder it
hands the storage context).

**Tests.** `src/tests.rs`.

**Start reading at.** `bins/delonix-storage-helper/src/main.rs`.

### `delonix-machine` (binary `delonix-machine`, installed as `delonix` on macOS and Windows)

**Purpose.** The `delonix` client on **macOS** and **Windows** (ADR-0036, ADR-0148). The
engine is a Linux-kernel engine, so nothing is ported: this thin client boots a real
Linux guest on the host's own hypervisor (through
[`delonix-provider-vz`](#delonix-provider-vz)) and forwards engine commands into it,
passing the guest command's exit code, stdout and stderr through unchanged. It owns
the `delonix machine` verbs (`init`, `start`, `stop`, `rm`, `ls`, `status`, `ssh`,
`console`, …). It is a separate binary because `bins/delonix` cannot link on macOS at
all — it depends on `delonix-linux`, `delonix-sdn`, `nix`, `caps`, `seccompiler` and
`rtnetlink` — so the host side has to be its own composition root.

**Key modules.** One module per hypervisor, each with `dispatch` and `forward`:
`vz.rs` (macOS: the supervisor, and the verbs) and `wsl.rs` (Windows). `linux.rs` is
what any guest needs. For macOS only: `publish.rs` (the guest's listening ports on
the host's loopback, and the Docker API socket), `machine.rs` (where a machine's state lives, under the engine's
own state root), `provision.rs` (the base image, disk, seed and key, built once at
`init` with tools macOS ships), `guest.rs` (finding the guest's leased address and
running commands in it).

**Talks to.** `delonix-provider-vz`, `delonix-provider-wsl` and `delonix-model`.

**Notable external dependencies.** `clap`, `serde`, `serde_json`.

**Tests.** Inline unit tests in `src/main.rs`.

**Start reading at.** `bins/delonix-machine/src/main.rs`, then `docs/macos.md`.

**Gotchas.** `delonix container run` on macOS runs the container **in the guest**,
not on macOS: a script reads the same on both platforms, but the kernel doing the
work is the guest's.

## How a request crosses the crates

Three flows, each arrow traced to a call in the tree. Function names are the ones
you can grep for.

### 1. `delonix container run -d -p 8080:80 nginx`

Default network (`--net private`: rootless, the container gets its own network
namespace and its own `slirp4netns`), so the port is published by the container's
own `slirp4netns`, not by the holder. With `--net <custom>` the flow differs: the first
pass attaches through the holder and re-executes into the network namespace
(`attach_custom_network`, `reexec_into_netns`), and ports are published on the
holder by `HostNetwork::publish`.

> **Legend** — participants are crates (with the module or type that plays the part), the operator or kubelet, and host tools; solid arrows are calls or messages, labelled with the function; dashed arrows are replies; a self-arrow is work inside that participant; `loop`, `alt` and `opt` boxes are repetition, exclusive branches and optional steps.

The policy and the pure decisions run first; only then does the Linux adapter fork, clone and start the container's own `slirp4netns`.

```mermaid
sequenceDiagram
  actor Op as Operator
  participant CLI as delonix (cmd/container.rs)
  participant Pol as delonix-security
  participant Cmp as delonix-compute
  participant Img as delonix-oci (HostImages)
  participant RT as delonix-linux (HostWorkload)
  participant Net as delonix-sdn
  participant Slirp as slirp4netns (host tool)
  Op->>CLI: container run -d -p 8080:80 nginx
  CLI->>Pol: policy::enforce (admission::evaluate)
  CLI->>Cmp: preflight::check_run_opts(RunOpts)
  CLI->>Cmp: run::resolve_run(...)
  Cmp->>Img: WorkloadImages::resolve (resolve_or_pull)
  Cmp->>Img: WorkloadImages::prepare_rootfs
  CLI->>Cmp: run::build_record -> Container
  CLI->>Cmp: network::wire_network (no custom network)
  CLI->>Cmp: launch::start(Launch with slirp_ports)
  Cmp->>RT: WorkloadRuntime::supervise
  RT->>RT: supervise::run_supervised (fork), create_with, spawn (clone)
  RT->>Net: on_started hook: slirp_attach(pid, ports)
  Net->>Slirp: spawn with --api-socket, then slirp_add_hostfwd 8080 to 80
  RT->>RT: store.save(Container) after the init finished its mounts
  CLI-->>Op: container id
```

### 2. `delonix stack apply -f manifest.yaml`

> **Legend** — participants are crates (with the module or type that plays the part), the operator or kubelet, and host tools; solid arrows are calls or messages, labelled with the function; dashed arrows are replies; a self-arrow is work inside that participant; `loop`, `alt` and `opt` boxes are repetition, exclusive branches and optional steps.

Planning is one pure call into `delonix-stack`; everything that touches a resource stays in the CLI's per-Kind code and the adapters it calls.

```mermaid
sequenceDiagram
  actor Op as Operator
  participant Stk as delonix (cmd/stack.rs)
  participant Man as cmd/manifest.rs
  participant Rec as delonix-stack
  participant Kind as cmd per Kind (network.rs, volume.rs, container.rs, ...)
  participant Eng as adapters (delonix-sdn, delonix-volume, delonix-linux, ...)
  Op->>Stk: stack apply -f manifest.yaml
  Stk->>Man: manifest::load (lowers Stack and Workload documents)
  Stk->>Stk: build_plan: desired_of, actual_of
  Stk->>Rec: reconcile::plan(desired, actual, stack) -> Vec of Change
  Stk->>Stk: refuse_unallowed (replacements need --replace)
  loop run_layers, in Kind order (kinds constants)
    Stk->>Kind: KIND::apply(docs)
    Kind->>Eng: create or ensure (e.g. container::apply calls cmd_run)
  end
  Stk->>Kind: converge_and_stamp: live updates (e.g. container::converge) and ownership label
  opt --prune
    Stk->>Kind: prune -> destroy_one
  end
  Stk->>Rec: revision::record
```

### 3. kubelet → `delonix-cri` → engine

> **Legend** — participants are crates (with the module or type that plays the part), the operator or kubelet, and host tools; solid arrows are calls or messages, labelled with the function; dashed arrows are replies; a self-arrow is work inside that participant; `loop`, `alt` and `opt` boxes are repetition, exclusive branches and optional steps.

The CRI server pulls images and attaches networks in-process, through the ports `bins/delonix-cri-bin` implements over the mounted engine, but every container start crosses into a fresh `delonix` process.

```mermaid
sequenceDiagram
  participant K as kubelet
  participant CRI as delonix-cri (tonic server)
  participant Img as engine images (ImageOps)
  participant NetC as SDN / CNI (NetworkOps)
  participant CLI as delonix CLI (subprocess)
  participant Store as container store (ContainerOps)
  K->>CRI: PullImage (gRPC over unix socket)
  CRI->>Img: ImageOps::pull_image
  K->>CRI: RunPodSandbox
  alt root, or rootless with DELONIX_CNI=1
    CRI->>NetC: CNI chain (NetworkOps::cni_attach, named netns)
  else rootless without CNI
    CRI->>CLI: delonix net netns attach cri-id
  end
  CRI->>CRI: write sandbox record under root/cri/sandboxes
  K->>CRI: CreateContainer
  CRI->>CRI: write container record under root/cri/containers
  K->>CRI: StartContainer
  CRI->>CLI: [nsenter --net=netns] delonix __apirun spec.json
  CLI->>CLI: dockerapi::run_from_spec_file -> container::cmd_run
  K->>CRI: ContainerStatus
  CRI->>Store: load_reconciled (ContainerOps::update, RuntimeOps::reconcile_status)
```

---

**Next:** [System Design Interview — the Delonix Engine](system-design-interview.md) — the same engine argued from requirements, with the trade-offs and failure modes behind each design choice.
