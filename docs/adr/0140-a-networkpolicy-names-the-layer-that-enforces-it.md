# ADR-0140: A `NetworkPolicy` names the layer that enforces it

- **Status:** Accepted (2026-12-14, by the owner). Nothing is built. **F1–F4 are answered**: the
  owner chose every recommendation on 2026-12-14 (see "Decided (2026-12-14)").
- **Date:** 2026-12-14
- **Deciders:** Walter Angolar (owner)
- **Relates to:**
  - ADR-0051. OPNsense is the first `GatewayProvider`. Per-workload filtering stays in the
    node's nftables, and the appliance answers the perimeter.
  - ADR-0059 D6. One typed policy IR, with one lowering per enforcement point: the holder's nft
    table (the reference), Proxmox per-VM, Proxmox VNet and the OPNsense filter.
  - ADR-0072. The perimeter filter stays on the gateway Kind (today `kind: Router`). Its fourth
    alternative, "a second spelling lowered at load", was left open for an ADR of its own. This
    is that ADR.
  - ADR-0052 and ADR-0058. `scope: vm` and `scope: systemcontainer` land on the node's own
    firewall, which today only a Proxmox node has.

## Context

The owner asked, on 2026-12-14, for the firewall layer to be chosen declaratively. The same
policy should be enforceable by the OPNsense appliance, or by the Linux host's own netfilter
(iptables or nftables), with the rules applied from a new Kind or from an existing one that fits.

Measured on `develop` (`b2c9df83`), 2026-12-14.

**What already exists:**

| what | Kind | enforced by | where |
|---|---|---|---|
| per-container rules, label selectors, default deny | `NetworkPolicy` (alias `FirewallPolicy`) | nftables, one `inet` table in the holder netns | `bins/delonix/src/cmd/firewall.rs` (`apply_fw_doc`), `crates/adapters/delonix-sdn/src/policy_nft.rs` |
| one incremental rule | `NetworkAccessRule` | the same nft table | `bins/delonix/src/cmd/network_access_rule.rs` |
| "A depends on B" | `Dependency` (sugar) | lowered into a `NetworkPolicy` at load | `crates/contexts/delonix-stack/src/domain/kinds.rs` |
| perimeter aliases, rules, policies, NAT | `Router` (once `NetworkGateway`) | the OPNsense API (`ensure_alias`, `ensure_rule`, `apply_filter`) | `bins/delonix/src/cmd/network_gateway.rs`, `crates/providers/delonix-provider-opnsense/` |
| a VM's or a system container's rules | `NetworkPolicy` with `scope: vm` / `systemcontainer` | the Proxmox node firewall | `crates/providers/delonix-provider-proxmox/src/vm_firewall.rs` |

**What is missing for the request:**

1. **A policy cannot say who enforces it.** The enforcer follows from the Kind and the
   `scope`. To move the same rules from the node to the appliance, the operator rewrites them
   into a `Router`'s `policies[]`. The rule shape is shared (`GatewayPolicyRuleSpec` is "the
   `NetworkPolicy` rule shape, plus `log` and `stateful`"), so they lower through one
   `PolicyIr`. Only where they are declared differs.
2. **A local VM has no firewall.** Cloud Hypervisor and libvirt refuse `scope: vm` with
   `unsupported_firewall` (`crates/contexts/delonix-compute/src/domain/vm_backend.rs:1029`).
   The host's nft could filter a VM's tap; nothing lowers to it.
3. **iptables is not an enforcement point.** It appears only in `network import-iptables`,
   which reads `iptables-save` and does not apply anything
   (`crates/foundation/delonix-net-rules/src/lib.rs`). On today's distributions `iptables` is
   `iptables-nft`, a front end that writes into nftables. A separate iptables lowering would
   be a second dialect for the same kernel hooks.
4. **ADR-0072's reason still holds.** A remote object belongs to the record that declared it
   (`OwnerMark`, immutable, per record). A `NetworkPolicy` that wrote to OPNsense under its own
   mark would duplicate every rule already declared on the `Router` and orphan the originals.

The OPNsense provider declares `FirewallPerWorkload`, `FirewallDefaultDeny`,
`FirewallSourceFiltering` and `FirewallEgressPolicy` as `UnsupportedByProvider`, with the
reason "per-workload rules are the node's". The provider's own capabilities have to settle
what an appliance-enforced policy may say.

## Decision

**`NetworkPolicy` gains one field, `enforcedBy`, and no new Kind is made.**

```yaml
kind: NetworkPolicy
metadata: { name: web-in }
spec:
  enforcedBy: node            # default: today's behaviour, unchanged
  # enforcedBy: router/edge   # the OPNsense behind `kind: Router` named `edge`
  scope: network
  target: dmz
  rules: [...]
```

- **`node`** (the default) is today's lowering to the holder's nft table. A document without
  the field means exactly what it means today.
- **`router/<name>`** is lowered **at load** into that `Router`'s `policies[]`, as
  `Dependency` folds into `NetworkPolicy`. The declaring record stays the `Router`, so its
  `OwnerMark` is untouched (ADR-0072's fourth alternative). A rule that needs a capability the
  provider lacks is refused by name at `plan`, with the capability from its catalog entry. The
  provider's `UnsupportedByProvider` firewall entries mean a per-container target cannot go to
  the appliance.
- **The node lowering stays nftables only.** `iptables` is not a third enforcement point.
  `network import-iptables` stays the way an existing iptables rule set is read into a
  `NetworkPolicy`.

## Decided (2026-12-14)

The owner's answers to the four questions below, each the recommended option:

1. **F1 — where the layer is chosen:** per policy, in `spec.enforcedBy`, default `node`. No new
   Kind and no default in `providers.yaml`.
2. **F2 — `Router.policies[]`:** it stays. Both spellings lower to the same `PolicyIr`, and
   `describe` lists a policy written in either place under the `Router`.
3. **F3 — iptables:** no iptables lowering. A host whose other software uses `iptables-legacy`
   is a coexistence check in `delonix system doctor`.
4. **F4 — a local VM's firewall:** in scope, as phase P3. `scope: vm` on Cloud Hypervisor and
   libvirt lowers to the host's nft on the VM's tap.

## Open questions for the owner (answered above)

### F1. Where the layer is chosen

- **Recommended:** per policy, `spec.enforcedBy`, default `node`. One document, one place to
  read who enforces it, and every existing document unchanged.
- Alternatives:
  - **A new Kind, `FirewallLayer`,** that binds a network (or a whole stack) to an enforcer.
    Policies stay as they are and inherit the layer. This is one more Kind, and a policy no
    longer says on its own face who enforces it.
  - **A default in `providers.yaml`** (`firewall: node | router/<name>`), overridable per
    policy. This makes the same stack mean different things on two hosts.

### F2. What happens to `Router.policies[]`

- **Recommended:** it stays, and both spellings lower to the same `PolicyIr`. A policy
  written in either place is listed under the `Router` by `describe`. Removing it would break
  every existing `Router` document.
- Alternative: deprecate `Router.policies[]` in favour of `enforcedBy`, with a warning and no
  removal date.

### F3. iptables

- **Recommended:** no iptables lowering. `iptables-nft` already writes into nftables, and a
  second dialect doubles the lowering and its tests for the same kernel hooks. A host whose
  other software uses `iptables-legacy` is a coexistence check for `delonix system doctor`, not a
  third enforcement point.
- Alternative: `enforcedBy: node-iptables`, a lowering to `iptables-restore`, for hosts the
  owner names where nftables is not wanted.

### F4. A local VM's firewall

- **Recommended:** in scope, as a separate phase. `scope: vm` on Cloud Hypervisor and libvirt
  lowers to the host's nft on the VM's tap, instead of `unsupported_firewall`. This is what
  lets `enforcedBy: node` mean the same for a container and for a VM.
- Alternative: out of scope. VMs keep the Proxmox node firewall or the appliance.

## Phases

| Phase | What | Done when |
|---|---|---|
| P1 | `enforcedBy` parsed, default `node`; `router/<name>` lowered at load into the `Router` | the e2e applies one policy to a live OPNsense and a second apply is a no-op; the `OwnerMark` on the appliance is the `Router`'s |
| P2 | `plan` refuses a rule the provider cannot enforce, naming the capability | one refusal per `UnsupportedByProvider` firewall capability, each with its own fixture |
| P3 | `scope: vm` on Cloud Hypervisor and libvirt, through the host's nft on the tap (F4) | a VM's ingress is denied and allowed by a policy, on both backends |

## Consequences

- An operator moves a policy between the node and the appliance by changing one field, not by
  rewriting rules into another Kind.
- The ownership rule of ADR-0059 D1.5 and ADR-0072 has no exception: the appliance's objects
  belong to the `Router`.
- A policy enforced by the appliance cannot target one container. That is the provider's
  declared limit, and `plan` states it instead of silently enforcing less.
