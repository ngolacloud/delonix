# ADR-0082 — Dual-stack IPv6 (phased plan)

**Status:** **Accepted** (2026-12-16, by the owner). **Date:** 2026-11-01.
**Measured 2026-12-15:** «Phase 1 — design» is **stale**: phases 3–4 are on `develop` (`2bc00caf2`), and
phase 4 is what made v6 **default-on** — `infra.rs:4222` calls the old refusal «the
`DELONIX_DISABLE_IPV6=1` opt-out». **That reverses ADR-0065's D8**, an owner decision of
2026-10-02 that IPv6 would be opt-in per network and that «the default changes only in a major,
after the gates». **Settled by this Accept, 2026-12-16:** the owner accepted this ADR *as it
was built*, which accepts phase 4, so v6 default-on is the decided state and **ADR-0065's D8 is
superseded** by it. The reversal lived in the code and in no decision until then; it is now
written in both documents — see «Addendum — D8 of ADR-0065 is superseded» below, and the dated
addendum ADR-0065 carries. The switch D8 named (`DELONIX_ENABLE_IPV6`) is gone; the opt-out
`DELONIX_DISABLE_IPV6=1` is what ships.
**Relates to:** the former deliberate refusal in `delonix-sdn/src/infra.rs`. Of the three symbols
this line used to name, `ipv6_sdn_enabled` no longer exists; `disable_ipv6_argv` and
`ingress_v6_refusal_ruleset` do, and now serve the opt-out.

## Context

Today IPv6 is **deliberately disabled**, in two layers: (1) `disable_ipv6`
(sysctl) in each container netns; (2) `table ip6 <ingress> forward drop` in the
holder. `DELONIX_ENABLE_IPV6=1` is an **unsafe and noisy** escape hatch.

The reason is a **security invariant**, not missing work: **the whole
firewall is `table ip` (IPv4 only)** — `ingress`, `egress`, `policy deny`,
namespace isolation, `kind: Dependency`, and the L4 guard are all IPv4. A
v6 address (a ULA derivable from v4) would bypass **all** of these policies.

### Finding that fixes the phasing (2026-11-01)

There is no shortcut to "turn on just one slice":
- **Not even host-mode via slirp is safe to enable in isolation**: **egress**
  policy is also `table ip` (v4), so v6 egress (even via slirp NAT)
  **would bypass `egress: deny`** — exfiltration over v6.
- The **v6 firewall needs v6 addresses** to write its rules (`ip6 saddr/
  daddr`), and those addresses come from IPAM (today v4 only).

**INVARIANT (non-negotiable):** no v6 path (ingress OR egress, host-
mode OR bridge) is enabled before the dual-family firewall covers v6. The
default stays v6-OFF in every phase until Phase 4.

## Decision — target and phases

**Target** (already named by the code itself): migrate the firewall from `table ip` to
**`table inet`** (dual-family v4+v6), with **v6 IPAM (ULA `fd00::/8`)** and **v6
sets** alongside the `ipv4_addr` ones. Execute in phases, each with its own commit and
tests, and **v6 is only really enabled in Phase 4**, with live proof.

| Phase | Scope | Files | Proof | Enables v6? |
|---|---|---|---|---|
| **1 — Design** (this one) | Invariant + plan + `table inet` target | `docs/adr/0082` | review | no |
| **2 — v6 IPAM (ULA)** | Deterministic derivation of a ULA per `(network,id)`, alongside the v4 `derive_ip_in`; dual-stack record per network | `delonix-sdn/src/{lib.rs,ipam.rs}` | unit (stable ULA, no collision, within the /64) — **inert** (nothing consumes it yet) | no |
| **3 — Dual-family firewall** | `table ip`→`table inet`; every rule gains the `ip6 saddr/daddr` pair; `ipv6_addr` sets alongside `ipv4_addr`; egress+ingress+policy+namespace+Dependency cover v6; remove `ingress_v6_refusal` (replaced by real filtering) | `delonix-sdn/src/{policy_nft.rs,infra.rs}` | unit (dual ruleset renders golden verdicts for v4 **and** v6); v4 byte-identical to current (no regression) | no (v6 sets empty until phase 4) |
| **4 — Datapath + enable** | Stop `disable_ipv6` when the network is dual-stack; assign the ULA in the netns; v6 gateway/RA on the bridge; slirp `--enable-ipv6` (host-mode); opt-in per network (`network create --ipv6`) | `delonix-sdn/src/{infra.rs,lib.rs}`, `bins/.../cmd/{network.rs,container.rs}` | **live**: a container on a dual-stack network gets v4+v6, `egress: deny` blocks v6, namespace isolation holds for v6 | **YES** |
| **5 — Contracts** | v6 `--ip`, v6 port publishing, internal AAAA DNS, `provider matrix` `net.ipv6`→supported (with evidence) | `delonix-sdn`, `delonix-node-api`, docs | live + capability gate | yes |

## Consequences

- Through Phase 4, observable behavior **does not change** (v6 OFF); Phases 2–3
  are inert, tested foundation → zero security regression risk.
- The `net.ipv6` capability **only** turns `supported` in Phase 4/5, with live proof
  that egress/ingress/isolation hold for v6 — never before (otherwise it would be
  today's unsafe escape hatch with another name).
- `DELONIX_ENABLE_IPV6=1` (the unsafe escape hatch) is **removed** once Phase 4
  delivers filtered v6.
- Cost: Phase 3 (`table inet`) touches the firewall's hot path — it requires the
  v4 output to stay byte-identical (the `policy_nft` golden tests are the guard).

## Why no more was done in this session

Phase 1 is design, for integrity's sake: enabling v6 in any slice before Phase 3/4
would reintroduce exactly the hole the current refusal closes (v6 with no egress
policy). The first safe code is Phase 2 (v6 IPAM, inert). "IPv6 supported" is not
faked with a partial, unfiltered change.

## Addendum — D8 of ADR-0065 is superseded (2026-12-16)

The owner accepted this ADR **as it was built**, and what was built includes phase 4. That
settles a contradiction this document carried since 2026-12-15 without being able to resolve it
itself.

**What the contradiction was.** ADR-0065's **D8**, an owner decision of 2026-10-02, reads «IPv6
is opt-in per network, now» and «the default changes only in a major, after the gates». Phase 4
of this ADR shipped the opposite: `crates/adapters/delonix-sdn/src/infra.rs:4222` describes the
remaining refusal as «the `DELONIX_DISABLE_IPV6=1` **opt-out**», and the switch D8 named,
`DELONIX_ENABLE_IPV6`, no longer exists. Neither ADR cited the other, so the reversal lived in
the code and in no decision — which is the one shape this repository treats as a defect in
itself, whatever the merits of the behaviour.

**What is decided.** v6 default-on is the decided state, by this Accept. **D8 of ADR-0065 is
superseded** by phase 4 of this ADR. D8 is not rewritten: ADR-0065 is an accepted decision and
takes a dated addendum, which it now carries, pointing here.

**What this does NOT claim.** It does not claim the six gates D10 of ADR-0065 lists are green —
they are not all measured, and D8's reasoning about *when* a default should change stands as
reasoning. The owner chose to accept the state the engine is already in rather than unship it;
that is a decision about this repository's record catching up with its code, and it is recorded
as such. Phase 5 (v6 `--ip`, v6 port publishing, internal AAAA DNS, `net.ipv6` → supported) is
untouched by this addendum and stays unbuilt.
