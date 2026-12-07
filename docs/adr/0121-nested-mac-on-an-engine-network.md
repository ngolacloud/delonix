# ADR-0121: A VM on an engine network has no anti-spoofing opt-out, and a nested hypervisor needs one

- **Status:** Proposed (2026-12-07) — design only, no code in this document's PR. The gap is
  measured against the running engine, including the nftables counter that proves the drop, and
  ADR-0055's own rule («the opt-out exists where the filter does») is what this ADR says is unmet.
  Awaiting the owner's decision on D1, which is a deliberate weakening of L2 isolation and
  therefore not a decision an implementation may take by itself.
- **Date:** 2026-12-07
- **Deciders:** Walter Angolar
- **Relates to:** ADR-0055 (the same decision for the libvirt nwfilter — accepted, and the rule
  this ADR applies to a second filter), ADR-0050 (`vm.antispoof` in the capability catalog, which
  already reports the filter as `supported` on cloud-hypervisor), ADR-0058 (`kind:
  SystemContainer`, the workload that cannot reach the network today), ADR-0082 phase 4 (the v6
  pins of the same table), the `dlxspoof` bridge table (`crates/adapters/delonix-sdn/src/infra.rs`,
  `SPOOF_TABLE`), and ADR-0120 measurement 8, during which this was found.

## Context

Since 2026-10-02 the engine pins every workload port in one nftables table, `bridge dlxspoof`, at
`prerouting` priority `-300`. Per port it pins the MAC, the IPv4 source, the ARP sender pair and
the IPv6 sources. The reason is in the table's own doc comment, and it is not theoretical: before
it, a container with `NET_ADMIN` forged a source address and reached its neighbour 3/3, and by
forging the address of a member of another namespace it walked straight through namespace
isolation. A forged source MAC additionally poisons the bridge's forwarding table and steals the
frames meant for another workload. **Nothing in this ADR argues that the pin is wrong.**

The pin applies to VM taps too — «anti-spoofing for EVERY VM with a lease, the default namespace
included», because a guest kernel is not ours. For an ordinary guest that is exactly right: it has
one MAC and one address, and both are the ones the engine gave it.

A **nested hypervisor** is not an ordinary guest. Its own guests put their own MACs and their own
addresses on the same wire, through the same tap. This repository publishes such appliances itself
— the Proxmox VE images under `delonix-vm-appliances`, and the OpenStack one being built — so the
case is not hypothetical and not a user's unusual request: it is this project's own product.

ADR-0055 already decided this question for the other filter. A VM may opt out of the libvirt
`delonix-antispoof` nwfilter, explicitly, per VM, never by default, granted by the node policy and
not by the request. Its accepted status states the rule plainly:

> the opt-out exists where the filter does, and a backend without one refuses it rather than
> accepting and ignoring it

When ADR-0055 was accepted (2026-10-06) the cloud-hypervisor path had no filter, so refusing the
flag there was not a gap — it was the rule working. The premise changed four days earlier and the
decision was not revisited: the `dlxspoof` table now filters that path, and the capability catalog
says so.

## Measurements (against the running engine and `origin/develop`, 2026-12-07)

1. **The drop is real, and the counter proves which rule fires.** A `kind: SystemContainer` was
   applied to a Proxmox node that is itself a VM of this engine, asking for
   `network: { bridge: vmbr0, dhcp: true }`. It came up without an address. The chain, read in the
   holder's netns:

   ```
   table bridge dlxspoof, chain pre (hook prerouting priority -300):
     iifname @macports iifname . ether saddr != @macs counter packets 44 bytes 7800 drop
     …
     iifname @ports ip saddr 0.0.0.0 udp dport 67 accept        ← BELOW the MAC drop
   ```

   `@macs` holds exactly one MAC for the VM's tap (`vt00b33eb1 . 52:54:00:b3:3e:b1`). The nested
   container's own MAC is `bc:24:11:0f:18:59`, and it arrives on that same tap. Causal proof rather
   than inference: three `udhcpc` DISCOVERs from inside the container moved that counter from 41 to
   44 — exactly three.

2. **The engine reports it as a warning, not as success.** `stack apply` printed
   `systemcontainer/sc-proof: running on proxmox:pve:100, network: not ready: DHCP failed` and
   `warning: … is running without the address it asked for`. This is the «no silent failure»
   guardrail holding: the resource is honestly half-converged rather than reported ready. What the
   message does not say is that this node's own firewall dropped the frames, which is why the first
   diagnosis went looking inside the Proxmox guest.

3. **The DHCP exception cannot help a second MAC, by construction.** The table's doc comment says
   «DHCP from `0.0.0.0` and ARP probes from `0.0.0.0` stay allowed: a VM has no address until our
   DHCP server gives it one». True — for the pinned MAC. The accept sits below the MAC drop, so a
   frame from any other MAC never reaches it. The intent and the code agree; the nested case was
   simply not in scope.

4. **Reordering the exception would not fix it, and would be worse.** Moving the DHCP accept above
   the MAC drop would let the nested container get a lease, after which every IP frame it sends
   would still hit `iifname @ports ether type ip counter drop`, because its address is not in
   `@src` and no prefix is in `@srcpfx`. The result would be a working lease and a dead network — a
   worse failure than the honest one in measurement 2, and a weakened MAC pin for every port on the
   node to buy it.

5. **`--allow-mac-spoofing` exists, names this exact case, and does not cover this path.** Its own
   help text reads «libvirt nat/bridge only: … (a nested hypervisor's guests on a bridge need it)»,
   and its example is literally
   `delonix vm create pve1 --disk proxmox-ve:9.2 --backend libvirt --net-mode nat
   --allow-mac-spoofing`. Measured, with the flag against the two other paths:

   | request | answer |
   |---|---|
   | `--backend cloud-hypervisor --allow-mac-spoofing` | `error[DX-1505] … the 'cloud-hypervisor' backend has none to opt out of — refusing rather than record an opt-out that changes nothing` **(the text as measured on 2026-12-07; D4 has since corrected it)** |
   | `--backend libvirt --allow-mac-spoofing` (no `--net-mode`, so `user`) | `error[DX-1505] … needs a NIC with a tap (--net-mode nat\|bridge): in 'user' mode there is no filter to opt out of` |
   | `--backend libvirt --net-mode nat --allow-mac-spoofing` | accepted (fails later, on the image) |

   Both refusals are ADR-0055's rule working: no silent acceptance, and the message says what to do
   instead. The **reason** in the first one is what is now false.

6. **The capability catalog contradicts that reason.** `delonix provider describe cloud-hypervisor`
   reports `vm.antispoof  supported  live:scripts/vm-native-ch-vm-partials.sh`. So the catalog
   states that the backend HAS the filter while the refusal states it has none to opt out of. One
   of the two is wrong about the same node, and measurement 1 says which: the filter is there and
   it drops frames. There is one capability key, `vm.antispoof`, and no key for the opt-out, so
   nothing in the catalog can express «filter yes, opt-out no» — which is exactly today's state.

7. **No manifest or flag can express the nested case on an engine network.** `vm create` has no
   `--allow-source`/`--no-source-check`; the container path has both, each gated by a node policy
   key (`allowedSourcePrefixes`, `allowSourceCheckOptOut`) and each logged on every use.
   `kind: SystemContainer` can ask for `dhcp: false`, which brings the interface up with no address
   — a static address written inside the guest is then dropped by the `@src` rule instead of the
   MAC rule. There is no spelling that works.

8. **The primitives already exist in the control plane.** `spoofbind <port> <ip> -` registers a
   port in `@ports` without a MAC pin (the legacy form, already tested:
   `assert!(ok("spoofbind vt01 10.200.254.42 -"))`), and `spoofallow <port> <cidrs>` replaces the
   authorised source prefixes of a port in `@srcpfx`. Both run inside the holder, on verbs the
   control plane already accepts and validates. **No new privilege boundary is involved**, so the
   GO/NO-GO spike guardrail is not triggered; what is involved is a deliberate loosening of a
   security property, which is a decision and not an implementation detail.

## Decision

### D1 — A VM NIC on an engine network may opt out of the MAC pin, explicitly and per VM

A new request on the VM path, `vm create --allow-mac-spoofing` **extended to engine networks**
rather than a second flag with a third name: the flag already means this, already says «a nested
hypervisor's guests on a bridge need it», and already persists and shows in `vm describe`. On an
engine network it would call `spoofbind <tap> <ip> -` instead of `spoofbind <tap> <ip> <mac>`,
leaving the port in `@ports` — so the IPv4, ARP and IPv6 source pins all still apply — and out of
`@macports`.

Rejecting the flag by backend stops being the rule; rejecting it by **absence of a filter** stays
the rule, which is what ADR-0055 actually says. The `libvirt` + `user`-mode refusal in measurement
5 is unchanged and correct.

### D2 — The MAC opt-out alone is not enough, and the ADR says so instead of shipping half of it

A nested guest needs its own MAC **and** its own source address to pass. D1 covers the MAC; the
address needs `spoofallow` with the prefix the nested guests use, so the VM path needs the
container path's `--allow-source <PREFIX>` too, with the same node-policy grant
(`allowedSourcePrefixes`) and the same event-log entry per use.

Shipping D1 without D2 would produce measurement 4's outcome by a different route: frames pass the
MAC rule and die on the source rule. The two are one feature.

### D3 — The node policy grants it, never the request

Both halves are gated exactly as the container's are: `allowSourceCheckOptOut` for D1,
`allowedSourcePrefixes` for D2, and every use written to the event log. This is ADR-0055's
sentence applied unchanged — «The node policy is what grants it, never the request» — and it is why
this ADR adds no new policy vocabulary: the two keys exist, they say what they need to say, and a
third name for the same grant on a different workload would be the asymmetry `policy lint` already
reports.

### D4 — The stale refusal message is a bug fix, not part of the decision

Whatever the owner decides about D1–D3, `error[DX-1505]`'s reason was false: the
cloud-hypervisor backend does have a filter, and the capability catalog says so. The message must
either name the filter it cannot opt out of yet («the engine's bridge anti-spoofing has no
per-VM opt-out»), or do what D1 asks. **The correction is worth making even if D1 is rejected**,
because an operator who read the old text concluded there is nothing filtering their VM's frames.

**Done (2026-12-07), on the owner's instruction to split it out.** The refusal now names the
filter the flag is about and leaves the other one standing:

> `--allow-mac-spoofing` opts out of the libvirt anti-spoofing filter (`delonix-antispoof`),
> which the `cloud-hypervisor` backend does not use — refusing rather than record an opt-out that
> changes nothing. It is NOT a statement that this VM's frames go unfiltered: on an engine network
> the SDN table pins one MAC per port, and that one has no opt-out yet (ADR-0121).
> Use `--backend libvirt`, or drop the flag

The behaviour does not change: the same request is still refused, with the same
`RequiresLibvirtBackend` variant and the same `DX-1505` code. Only the reason changes, and a test
pins it — the earlier test asserted the variant alone, which is how the reason was able to go stale
while the suite stayed green. D4 shipping **does not** accept this ADR: D1, D2 and D3 are still
open, and this document stays `Proposed`.

## Alternatives considered

- **Reorder the DHCP exception above the MAC drop.** Measured in 4: produces a lease and a dead
  network, and weakens the pin for every port to do it. Rejected on measurement.
- **A second MAC in `@macs` per port, learned from the first frame.** Learning from the wire is
  what the pin exists to stop; a cap on the number learned only sets a price on the attack. The
  nested case needs an unknown number of MACs anyway — one per nested guest.
- **Tell the operator to use `--backend libvirt --net-mode nat`.** It works today (measurement 5),
  and it is what the error says. But it moves the VM off the engine's network onto a libvirt one,
  so the nested guests are no longer on the network the manifest asked for, and the native backend
  — the default — stays unusable for the appliances this repo publishes.
- **Do nothing and document it.** The honest minimum, and what this ADR's own PR does. It leaves
  `kind: SystemContainer` with a provider it cannot give a network to, which is a Kind that does
  not work rather than a Kind with a limit.
- **A per-network switch instead of a per-VM one.** Rejected for the reason ADR-0055 gives for the
  per-VM shape: the blast radius of «this network does not check MACs» is every workload on it,
  and the operator asking for it wants one VM.

## Consequences

- An operator who grants both keys can run a nested hypervisor on the engine's own network, and
  the L2 isolation of that network is weaker for the VMs that got the grant. That is the cost, and
  it is the same cost ADR-0055 accepted for the libvirt filter.
- `vm describe` shows the grant, as it already does for the libvirt case, so the weakening is
  visible without reading nftables.
- Three leaves are needed before this can be called built: the opt-out port is absent from
  `@macports` and present in `@ports`; a nested MAC passes with the grant and is counted dropped
  without it; and the source prefix behaves the same way. The counter is the right instrument — it
  is what turned measurement 1 from a guess into a proof.
- `vm.antispoof` stays one capability key. If the opt-out needs to be discoverable per backend, that
  is a catalog change with its own measurement, and it is named here rather than smuggled in.

## Open questions for the owner

1. **Is D1 accepted at all?** It weakens an isolation property that was added because it was
   measured broken three ways. The case for it is that this project publishes the appliances that
   need it, and that the equivalent decision was already taken for the other filter.
2. **Does D2 ship with D1, or is the address side deferred?** This ADR says they are one feature
   (measurement 4 is the argument). A decision to ship D1 alone should say what the operator is
   supposed to do between the two.
3. ~~**Should D4 be split into its own PR now?**~~ **Answered by the owner, 2026-12-07: yes.**
   It was a one-message correction of a factual error and did not depend on D1–D3. Shipped; see D4.

## If accepted — the slice

1. ~~D4 first, alone: the refusal message stops contradicting the capability catalog.~~ **Done, 2026-12-07.**
2. `vm create --allow-mac-spoofing` on an engine network: `spoofbind <tap> <ip> -`, policy-gated,
   persisted, in `vm describe`, logged.
3. `vm create --allow-source <PREFIX>`: `spoofallow`, same gate, same persistence, same log.
4. The three leaves named in Consequences, each red before its change.
5. `kind: VirtualMachine` gains the two fields only after the flags are measured, so the manifest
   never offers something the backend has not been proved to do.
