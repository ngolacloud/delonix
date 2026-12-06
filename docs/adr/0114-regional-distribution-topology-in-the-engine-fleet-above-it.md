# ADR-0114: Regional distribution — the engine carries the topology, a control plane above it carries the fleet; ADR-0010's named consumer has arrived

- **Status:** **Accepted** (2026-12-05) — D1 decided by the owner: **(a)**, the fleet lives one
  layer above the engine. ADR-0010 and guardrail #2 stand, unamended. Design only in itself:
  ADR-0115 and ADR-0116 are the two pieces it authorizes inside the engine and carry their own
  state, and ADR-0117 is what (a) obliges the engine to guarantee.
- **Date:** 2026-12-05
- **Deciders:** Walter Angolar (owner)
- **Relates to:** ADR-0010 (**Rejected** — "the remoteness belongs one layer up"; the only thing
  that ADR says would reopen it is "a consumer that is neither the PaaS nor a local agent, named
  concretely and with its own requirements. Not a hypothetical one" — this is that consumer).
  ADR-0096/0097/0098/0099/0100/0101 (Phase A, A1–A6: the node contract an external control plane
  already drives). ADR-0106/0107 (the external client that consumes it today, and the promise it
  pins to). ADR-0066 (the per-region VIP). ADR-0084 (the inter-node overlay). ADR-0064 (the DNS
  role). ADR-0046 D2 (two proxy instances — why the L7 plane is node-local by construction).
  ADR-0032 (`kind: Service` resolved by the holder's internal DNS). ADR-0021 and ADR-0049
  (guardrail #2, "no tenant, no fleet"; "No fleet. One host, one target set").
- **Supersedes nothing.** It asks the owner to decide whether ADR-0010's rejection still holds for
  this consumer, and records what each answer costs.

## Context

The ask, in the owner's words (2026-12-05): delonix should *"work in a distributed and regional
way — create a delonix cluster able to distribute requests to the region nearest whoever calls a
service running on delonix, and also distribute the k8s clusters per region"*.

Read against `main` @`2adc3f55` and `develop` @`a5122d2c`, the answer splits cleanly in two: **the
inside of a region is built and measured; nothing above or in front of it exists.**

### What a region already has

| Piece | State | Where it was read |
|---|---|---|
| Node contract reachable from another machine | built — mTLS, enrollment, authz + audit, `generation`/`observedGeneration`, `WatchEvents` | ADR-0096→0100 |
| Placement metadata on the node | built — labels, taints, cordon that *enforces*, enriched capacity, on BOTH writers over one record | ADR-0101; `crates/foundation/delonix-model/src/node_meta.rs` |
| Encrypted inter-node fabric | built — `net.overlay.vxlan` and `net.overlay.encrypted` are `supported` in the capability matrix with live evidence (2 real nodes, 0 % loss both ways, VXLAN decapsulating on the peer) | `docs/providers/capability-matrix.md:136-137`; ADR-0084 |
| L4 load balancer | built — `net.lb.l4` and `net.lb.health-check` `supported`: a VIP per `kind: Service`, nftables DNAT in the holder, a backend whose port stops accepting leaves the rotation | `docs/providers/capability-matrix.md:159-160`; `crates/adapters/delonix-sdn/src/provider_report.rs:201-206` |
| One Kubernetes cluster per region | built, with declared v1 limits — `delonix cluster` is keyed by name, state under `<root>/clusters/<name>`, so N regions are N applies; etcd `stacked` only, **sequential** across hosts, multi-control-plane HA needs an explicit `spec.controlPlaneEndpoint` | `bins/delonix/src/cmd/cluster.rs:1-11` |
| Programmable public DNS | built as a provider role — the PowerDNS client writes rrsets; zone DNS settings are declared by the engine and the records written by the node | ADR-0064; `crates/providers/delonix-provider-powerdns/src/lib.rs` |

Two of these are in better shape than their own ADRs say, and the record is corrected here rather
than left to rot: ADR-0066 still reads "Nothing implemented yet" and ADR-0084 still reads
"Proposed", while the capability matrix carries live evidence for both. **The matrix won; the ADRs
are stale.** (This ADR does not rewrite them — an Accepted ADR is never rewritten — but anybody
planning regional work off the ADR index would plan against a false baseline, and now will not.)

### What does not exist, measured

1. **No fleet registry.** There is nowhere that holds "the nodes and their regions". The node
   record is **node-local** by construction — one file per node at `<state_root>/node/node.json`
   (`node_meta::record_path`), and `crates/interfaces/delonix-node-api/src/node.rs:4-6` says every answer is
   *"computed at call time from the same functions the CLI uses … never from a second copy of
   their rules"*. More telling: the
   workspace **serves** `delonix.node.v1` and never **consumes** it. A grep for a client
   (`NodeServiceClient`, a `tonic` channel to another node) across `bins/` and `crates/` returns
   nothing but proto citations in doc comments. So the enrollment of ADR-0097 issues client
   certificates that **no client in this repository uses**, and the only delonix↔delonix links
   that exist are `ssh` (`cluster apply`) and the WireGuard dataplane.
2. **No topology-aware placement.** The labels exist; nothing reads them. ADR-0101 built the
   negative half (a cordoned node refuses a create) and deliberately left the positive half to a
   scheduler that does not live here. There is also no *vocabulary*: `region` is a free string in
   a free map, so two nodes can be labelled `luanda` and `Luanda` and nothing complains. ADR-0115
   closes exactly that.
3. **No global router.** The embedded L7 proxy resolves its backends to `ip:port` **inside one
   netns** — ADR-0046 D2 is explicit that this is why two proxy instances exist, one per netns.
   It is node-local by construction, not by omission. There is no anycast: BGP/EVPN appears in
   this tree only as a *client* of Proxmox's SDN (`crates/providers/delonix-provider-proxmox/src/sdn_routing.rs`),
   never as a native dataplane, and `announce: l2` — adding an address and announcing it with ARP — is
   *"refused until it is built"* (`bins/delonix/src/cmd/ippool.rs:8-12`), leaving `announce: local`
   (an address that must already be on an interface of that one host) as the only mode there is.
4. **No proximity measurement.** Nothing in the engine measures or represents distance from a
   caller. "Nearest region" needs a source of truth — GeoIP in the DNS, EDNS Client Subnet, or
   anycast plus the Internet's own routing — and none of the three has any representation here.

### Why this is a boundary question and not a feature question

Every one of the four gaps is a *fleet* concern, and this repository has refused fleet four times
in writing: ADR-0010 (Rejected: "a fleet control-plane — this is `delonix-paas`. Guardrail #2 says
a notion of tenant does not live here"), ADR-0021 ("No fleet. One host, one target set"), ADR-0025
(rejected the same shape for the AI surface), and ADR-0049, whose "Guardrails this touches"
section opens on *"#2 (no tenant, no fleet)"* and states that "the engine never picks a node". The
`delonix-adr` guardrail list in `docs/adr/README.md:1-7` carries it as non-negotiable:
*daemonless by design · no tenant/licence/billing*.

A fleet registry is shared state with a live writer, which is the daemonless guardrail; and
multi-region placement reaches for tenant sooner rather than later, which is guardrail #2. So this
cannot be built incrementally "inside the engine" without a decision — the architecture fitness
functions (`scripts/arch_fitness.py`) and the capability ratchet exist precisely to stop that drift
from happening quietly.

And ADR-0010 wrote down its own reopening condition. It has been met: ADR-0106 (2026-11-27) records
*"an external client that shows an operator the plan of a stack, waits for approval, then applies
it"* — a real consumer, outside the node, already driving the contract. Regional is that consumer's
next requirement, not a hypothetical.

## Decision

### D1 — Where the regional layer lives *(the owner's call; this ADR recommends (a))*

**(a) RECOMMENDED — the fleet stays one layer up.** The engine gains only the *vocabulary* of
topology (ADR-0115) and the ability to be a *client* of the contract it already serves
(ADR-0116). The registry, the scheduler and the global router live in the control plane, outside
this repository, consuming `delonix.node.v1` over mTLS exactly as ADR-0040 D4 and Phase A
designed.

- It keeps ADR-0010's rejection intact and keeps both guardrails intact.
- It is what A1–A6 was *for*: the contract was made remote, authenticated, authorized, audited,
  watchable and placement-aware for a consumer that does not live here.
- Cost: a separate artefact to build and operate, and the router is real work that nobody has
  started.

**(b) The fleet comes inside.** ADR-0010 and guardrail #2 receive a successor; the engine grows a
node registry, a placement decision and a routing plane.

- One artefact to install and operate — a genuine operational benefit, and the reason this option
  is recorded rather than dismissed.
- It breaks "daemonless": a fleet registry is shared state whose authority must outlive any single
  CLI invocation. The engine's whole shared-state story (JSON files reconciled at read time,
  `reconcile_status`) is built on *nobody* needing to be authoritative.
- It breaks guardrail #2 in practice, on a schedule nobody controls.

**D1 is decided: (a).** The owner took it on 2026-12-05, with the instruction to proceed on the
recommendation while thinking about *a working production system and no loss of tenant data*. Three
consequences follow immediately, and the third is the one that produced ADR-0117:

1. **ADR-0010 and guardrail #2 stand.** No fleet registry, no scheduler and no router enter this
   repository. The engine's job is to be a node that tells the truth about itself to whoever is
   above it, and `delonix-paas` (or any other consumer — ADR-0106's client is already one) carries
   the fleet.
2. **"Tenant" remains a word this engine does not know**, and that is not a dodge: under (a) the
   tenant boundary is the layer above's, so "no loss of tenant data" translates, *here*, into a
   property about volumes and records — the engine must never let a node's declared position
   diverge from where that node's data physically is.
3. **A region label stops being decoration the moment something above places work by it.** That is
   new, and it is a data-safety problem rather than a feature: see ADR-0117. ADR-0115 reserved and
   validated the vocabulary, but it validates a label's *shape* in isolation — it would happily
   accept a node moving from `region=luanda` to `region=benguela` while its volume data stays on
   the disk in Luanda. Under (b) that was tomorrow's problem. Under (a) it is today's, because the
   consumer that believes the label is no longer hypothetical.

### D2 — Whichever D1 is chosen, these two are additive and safe

They are worth building under (a) **and** under (b), because both options need them and neither
moves the boundary:

- **ADR-0115 — reserved, validated topology keys.** `topology.delonix.io/region` and
  `topology.delonix.io/zone` become a validated vocabulary on the node record, on both writers.
  Without this, every consumer of "which region is this node in" re-invents the parsing and they
  disagree. This is the one piece that is *strictly* worse to defer: the longer free strings are
  written, the more records there are to migrate.
- **ADR-0116 — the CLI becomes a client of `delonix.node.v1`.** The inverse of what is built. It
  resolves the absurdity named above (enrollment issues client certificates no client uses) and is
  the minimum for "a delonix cluster" to mean anything without `ssh`.

### D3 — The router, when it is built, is GeoDNS first and anycast never (for now)

Recorded so the next session does not re-derive it. For an on-premises platform the realistic
global router is **authoritative DNS answering per-client**, written through the PowerDNS provider
that already exists (ADR-0064), returning the VIP of the nearest region, with a health check that
removes a region in trouble from the answer set.

- It reuses two built things: the per-region VIP (ADR-0066) and the rrset writer.
- Its honest limits go in the design, not a footnote: DNS caching means failover is bounded below
  by TTL, and a resolver's location is not its client's unless EDNS Client Subnet is in play.
- **Anycast + BGP is the better answer and is not available.** It needs a native FRR/BGP dataplane,
  which this tree does not have in any form (only as a Proxmox *client*), plus addressing and peering
  that are an operator's facts, not the engine's. It is not a follow-up, it is a different project.

### D4 — Regional claims are proven on a bench before a scheduler is written

No regional decision is accepted on reasoning. The bench is three groups of VMs with **synthetic
latency between groups** (`netem` on the veth between them — the SDN already applies qdiscs to
interfaces, `crates/adapters/delonix-sdn/src/infra.rs:5154`, so the mechanism is proven), one
cluster per group, and one client per group recording which region answered. It must measure four
things, and `exit 0` counts for none of them:

1. **Choice** — a client in each group receives its own region's VIP, counted per answer.
2. **Failover** — with the local region down, the answer moves to the second-best, and the time to
   do so is a recorded number.
3. **Cost of being wrong** — the measured latency when routing picks the far region. This number is
   the feature's whole justification; without it the feature is a belief.
4. **Isolation** — one region's loss does not disturb the other regions' clusters.

Two harnesses already carry most of this: `scripts/prod-campaign-multinode.sh` (multi-node k8s on
VMs, with a load guard that refuses to run on a contended machine) and
`scripts/e2e_overlay_multinode.sh` (inter-node forwarding over the encrypted overlay, which
**refuses to fake two nodes in one box** and exits 3 — the right posture, and the reason its
one-box attempt is documented as 100 % loss instead of hidden). Only the latency axis is new.

## Consequences

- **The ADR index stops lying about two cells.** Anybody planning regional work now reads that the
  L4 LB and the inter-node overlay are built and measured, instead of planning around ADRs that say
  otherwise.
- **The four gaps are named, so nobody re-measures them.** The absent node-API client in particular
  is the kind of thing a session discovers at the cost of half a day.
- **Under (a), the engine's work is bounded and small** — two additive ADRs, neither of which needs
  a new process, a new privilege or a new daemon.
- **Under (b), the daemonless guardrail needs its own ADR with evidence**, as ADR-0066's context
  already requires of any new daemon: *"a new daemon needs its own ADR with evidence of what the
  alternative does not solve"*.
- **The bench will cost more than one machine.** Six VMs on one host is beyond what
  `prod-campaign-multinode.sh` already treats as contended — it aborts under load, for good
  reasons. Either two machines, or three regions of one VM each, accepting that the multi-node axis
  *inside* a region falls out of that proof.

## Open questions

1. ~~**D1 is open**~~ — **decided 2026-12-05: (a)**. R2 (registry + scheduler) and R3 (the router)
   are therefore **not work for this repository**; they belong to the layer above, and what this
   repository owes them is ADR-0117's invariant.
2. **Does a region get an identity of its own, or is it only a label value?** Still open for the
   *region*. Answered for the subdivision, by the owner on 2026-12-05: **a «site» is a zone**
   (`topology.delonix.io/zone`). There is no `site` key and there must not be one — the question
   was recorded so the first consumer would not invent a second spelling, and a second one was
   being written in parallel (`feat/site-recovery`, "the unit of recovery is the site"). The zone
   therefore has operational identity: it is the unit a recovery restores, not a rack inside a
   failure domain. ADR-0117's open question #3 closes on this.
3. **Does `cluster apply` stay sequential?** Three regions of three hosts is nine sequential SSH
   bootstraps. `cluster.rs:7-11` calls parallelism "a follow-up of performance, not correctness",
   which was true for one cluster and stops being true per region. Not decided here.
