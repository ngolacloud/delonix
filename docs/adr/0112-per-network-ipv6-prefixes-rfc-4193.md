# ADR-0112 — Per-network IPv6 prefixes (RFC 4193), allocated and recorded

**Status:** Accepted (2026-12-03, by the owner). Steps 1 and 2 are built (see
«Step 1» and «Step 2»). Steps 3 and 4 are not built.
**Relates to:** ADR-0065 (IPv6 dataplane), ADR-0082 (dual-stack IPv6, phase 4),
the 2026-12-02 production review (medium N7).

## Context

Since ADR-0082 phase 4 every container gets an IPv6 unique local address
(ULA), and the engine **derives** it from the IPv4 address instead of
allocating it:

```
v6_of(a.b.c.d)   = fd00:<b>::<c>:<d>        (decimal octets written as hex groups)
bridge prefix    = fd00:<b>::/64            (the 2nd octet of the gateway)
```

The firewall (`@fwmap6` and the per-container v6 chain), the namespace sets
(`@dlxall6`, `@dlxns6…`), the anti-spoof (`@src6`), DNS AAAA answers and the
address `do_attach` puts on `eth0` all recompute it with the same function.
That is what made phase 4 cheap: no v6 IPAM, no v6 state.

It is also wrong, because the first IPv4 octet and the network boundary are
thrown away. Measured on the code:

- Two networks with the same 2nd octet share a `/64`: `172.20.0.0/24` and
  `10.20.5.0/24` are both `fd00:20::/64`. Two bridges then carry the same
  connected prefix in the holder, so IPv6 to one of them is routed to the
  other.
- `10.20.5.9` and `172.20.5.9` get the **same** ULA. The firewall's stale-entry
  sweep then repoints the other container's `@fwmap6` entry at this
  container's chain (it inherits the wrong firewall), and a detach removes the
  shared ULA from every v6 namespace set (the other container escapes v6
  namespace isolation).
- A `10.0.x.x` network gets `fd00::/64`, the slirp's own IPv6 network.
- A network shorter than `/16` spans several groups, while its bridge carries
  only the gateway's `/64`.

The allowed subnet space (RFC 1918, `/8`–`/28`, any 2nd octet) makes these
collisions reachable by ordinary choices, not just adversarial ones.

### What the industry does

- **RFC 4193:** a site picks a `/48` ULA prefix `fdXX:XXXX:XXXX::/48` with a
  40-bit pseudo-random Global ID, and numbers each segment `/64` inside it
  with a 16-bit subnet ID.
- **Podman (netavark):** each network gets a random ULA `/64` when created, and
  the prefix is stored in the network's configuration.
- **Docker:** `--ipv6` networks take a `/64` from `default-address-pools` or an
  explicit `--subnet`, and host addresses come from IPAM.
- **Kubernetes:** pod and service CIDRs are given by the operator, and the CNI's
  IPAM allocates the addresses.

None of them derive an IPv6 address from an IPv4 address.

## Decision

### Step 1 — one network per group, the others IPv4-only (built, 2026-12-03)

Until step 2 exists, the engine never hands out the same IPv6 twice and never
puts the same `/64` on two bridges:

- **Group `0` never has IPv6.** `fd00::/64` is the slirp's own network.
- **The infra network (`delonix0`, `10.200.0.0/16`) always holds its group.**
- **A network created into a held group is recorded `ipv6: false`** in its
  `NetDef`. The decision is made once, at creation, so a network created later
  can never take IPv6 away from one that already has it.
- **Among records from before this decision, the first by name holds the
  group.** Legacy collisions are a closed set, so the rule is stable.

`v6_allowed_in` is the pure rule and `v6_for` is the one door. Every site that
assigns or filters a container's IPv6 goes through it:
- the attach and the extra-network attach;
- the namespace sets;
- the anti-spoof pin;
- the firewall's v6 body;
- the bridge's v6 gateway;
- `container_ip6`.

Only the detach cleanup still calls `v6_of` directly, so an address handed out
before can always be taken back.

`network create` warns when the new network is IPv4-only, and `network
describe` shows an `IPv6:` line.

**Fails closed on a live node.** A legacy network that loses its group under the
first-by-name rule keeps the ULA already on its containers' interfaces until
they restart. Its v6 traffic then stops working: the address is no longer
pinned in `@src6`, so the anti-spoof drops it. It never bypasses the
firewall.

### Step 2 — a node `/48`, a `/64` per network, recorded (built, 2026-12-03)

- On first use the node generates a ULA `/48` as RFC 4193 §3.2 asks: `fd`
  followed by a 40-bit pseudo-random Global ID, taken from the kernel's CSPRNG
  (the RFC's SHA-1 recipe exists for hosts without one). It is stored in
  `<root>/ula-prefix`, created exclusively and never rewritten. A file that does
  not hold a valid `/48` is an error (DX-1362), never silently replaced. It lives
  at the state root and not under `ingress/` because `system snapshot` leaves the
  holder's runtime out; losing it means renumbering, so the snapshot carries it.
- Each bridge or overlay network gets a 16-bit subnet ID, allocated (not hashed)
  under the registry lock, and stored in its `NetworkStore` record as
  `subnet6=fdXX:XXXX:XXXX:SSSS::/64`. That record is the network's source of
  truth and travels in the snapshot; the holder's `NetDef` does not.
  `kind: Network` gains an optional `subnet6` for an operator who wants to
  choose. It must be a `/64` inside `fc00::/7` and is refused if it overlaps
  another network's.
- The infra network gets subnet ID `0` of the node prefix.
- `--subnet` stays IPv4. A network created without `subnet6` gets the next
  free ID. A different `subnet6` on an existing network, or one another network
  holds, is refused (DX-5309), and so is `subnet6` on a macvlan/ipvlan network.
  `subnet6` is a cold field: changing it plans a `Replace`.
- Networks created before step 2 are backfilled by `net netns up`.
- `network describe` and `network inspect -o json` show the `/64`. Addresses do
  not come from it yet; that is step 3.

### Step 3 — host addresses from the IPAM

The IPv6 address becomes an IPAM lease, under the same `IpamLock` as the IPv4
one, held by the same owner key (container id, `pod-<name>`, sandbox id) and
released at the same moment. The interface ID is allocated sequentially from
`::10`, as IPv4 skips the gateway. It is not derived from the MAC, because
SLAAC stays off: the anti-spoof and the firewall pin one static address, as
today.

`v6_for(ip)` becomes `lease6_of(owner)`, and every site listed in step 1 reads
the recorded lease instead of recomputing it. The container record keeps the
address (`Container.ip6`), as it keeps `ip`.

### Step 4 — migration: renumber on restart

- **No live renumbering.** A running container keeps its derived ULA, and the
  firewall, sets and pin keep using it, until the container is started again.
  `start` then attaches with a step-3 lease. Changing a running container's
  address would cut its established v6 connections and break every peer that
  cached it.
- **During the transition** a network may have containers on both schemes. Its
  bridge carries both the old `fd00:<b>::1/64` (only while a container still
  holds an address in it) and the new `/64`. The bridge drops the old prefix
  when its last old-scheme container detaches.
- **`net netns up`** does not renumber either. It reports how many containers
  still use the derived scheme and the command that moves them
  (`container restart`).
- **A pod** renumbers as a unit when its netns is recreated.

## Consequences

- The IPv6 address of a container is no longer predictable from its IPv4.
  Scripts that compute it by hand break; `container inspect`, DNS AAAA and
  `container_ip6` keep answering with the real address.
- Step 1 makes some networks IPv4-only today. That is visible: a warning at
  creation and the `IPv6:` line in `describe`. The fix for an operator who
  needs IPv6 there is a subnet with another 2nd octet, until step 2.
- One more record: the node `/48`, which `system snapshot` must carry.
- What steps 2–4 cost: a v6 lease beside every v4 lease, and a migration window
  in which a bridge carries two prefixes.

## Not decided here

- Global (non-ULA) IPv6 for workloads, and prefix delegation from the host.
- NAT66 versus routed IPv6 on the uplink. Today the slirp masquerades.
- IPv6 for VMs on a libvirt network. That network is not the engine's SDN.
