# ADR-0154: One tunnel per node, and a range of addresses for each

- **Status:** **Accepted** (2026-12-27, by the owner). Nothing is built yet: see «Order of work». The
  shared tunnel, the membership filter and the packet split were measured in a spike (below).
- **Date:** 2026-12-27
- **Deciders:** Walter Angolar (owner)
- **Relates to:** ADR-0084 (the WireGuard port reaches the holder), ADR-0013 (topologies),
  ADR-0055 (anti-spoof), ADR-0112 (IPv6 prefixes), ADR-0040 (the node contract).

## Context

An encrypted overlay joins networks of several nodes (ADR-0084), and was proven with one network,
two nodes and one container on each. A control plane needs more: many networks per node, and many
workloads placed without anybody choosing their addresses. Reading the code for that shows:

1. **One encrypted overlay per node.** Each network gets its own WireGuard interface (`wgo<vni>`),
   all on port 51820 in one network namespace. The second fails to come up. ADR-0084 says there is
   one interface per node; the code makes one per network.
2. **Two nodes can give one address to two workloads.** The registry of leases is a file on each
   node. A container's address starts from a hash of its id. A VM's comes from its MAC, which comes
   from its name, over 240 values: the same VM name on two nodes is the same address AND the same
   MAC. On one node a collision is refused; between nodes nobody sees it.
3. **Every node answers for the gateway, and serves DHCP, on the shared segment.** Each bridge has
   `.0.1`, and no rule at the uplink keeps a node's ARP and DHCP to itself. (Read, not reproduced.)
4. **A full-size packet crosses the tunnel as two.** The VXLAN device has an MTU of 1500 over a
   tunnel of 1420.
5. **Two overlays of one node may take the same subnet**, which one routing table cannot serve.
6. **An overlay without keys is silent between rootless nodes.** Only 51820 is forwarded into the
   holder (ADR-0084), so plain VXLAN never arrives. The create reports success. (Read.)

## Decision

**D1. One WireGuard interface per node, `wgo0`, carrying every encrypted overlay.** The VNI already
tells the networks apart. The interface has this node's tunnel address of each network, and one peer
per node key, allowed the tunnel addresses that peer has in any network. Both are computed from all
the network records each time, so adding or removing a network or a peer is the same operation, and a
peer leaves the tunnel when the last network naming it does. Refused: one key with two node
addresses, one tunnel address claimed by two keys, and one peer reached from two different addresses
of this node, because the source address is what the other side admits by.

**D2. A peer reaches only the networks that name it.** A shared tunnel alone would let any peer send
into any VNI. The holder accepts VXLAN only for a known pair (tunnel address of the peer, VNI) and
drops the rest. WireGuard already guarantees the source address, so the pair cannot be forged.

**D3. An overlay with peers has a `node_range`: the part of the subnet this node hands out.** The
IPAM, the VM addresses and explicit addresses all stay inside it. The caller gives each node a
different range; one node cannot verify that, and only a control plane sees them all. Minimum `/28`.
Creating an overlay with peers and no range is refused, and so is giving the first peer to one without.
Ranges can change later as long as no address in use is left outside; a network created without them
is recreated, because its VMs have computed addresses.

**D4. In a node range, a VM's address is allocated, not computed.** The engine
takes a free lease before the guest exists and holds it until the VM is removed, stopped included.
The MAC is `52:55` and the four bytes of the address, so both are unique wherever the ranges are, and
the DHCP server reads the address out of the MAC with no table to consult. A VM on any other network
keeps the address and MAC its name gives it. A backend that is not on the engine's dataplane (libvirt)
is refused on a network with ranges: its VM would be on a local network of the same name.

**D5. ARP for the gateway, DHCP and router advertisements do not cross the uplink**, in either
direction. Each node serves its own workloads. On a kernel without the nftables `bridge` family only
the way in is filtered, which is enough between nodes of this version. A kernel that takes neither
form is refused the overlay.

**D6. The MTU of an encrypted overlay is 1370**, the tunnel's 1420 less the 50 bytes of VXLAN, on
the uplink, the bridge, the workloads' interfaces and in the DHCP answer and the router
advertisement. `network reload` gives it to the containers that are running. A running VM learns it
when it starts again or asks for its address again.

**D7. Refused at create:** an overlay whose subnet overlaps another network of the node or whose VNI
is already used there; a peer without a key in an encrypted network, whose traffic would leave in the
clear; and, on a rootless node, any peer without a key.

**What stays the same:** port, key and frames on the wire, so nodes can be upgraded one at a time.
An existing overlay keeps working without a range, and `network reload` says what it is exposed to.

## Measured

Two containers as nodes, Linux 7.0.14 (aarch64), nftables 1.0.6, 2026-12-27:

| What | Result |
| --- | --- |
| Second WireGuard interface on port 51820, same namespace | `Address already in use` |
| VNIs 100 and 200 over one tunnel | 0 % loss on both |
| The same, with the peer admitted to VNI 100 only | 0 % on 100, 100 % on 200, dropped by the rule |
| A 1500-byte packet over the MTU of today | 2 tunnel packets |

Not measured: the engine itself, real VMs, more than two nodes, and throughput. All of a node's
overlay traffic crosses one `slirp4netns`; what that carries has to be known before anyone depends
on it.

## Consequences

- `delonix network create --driver overlay --peer …` needs `--node-range`: a break for that command
  and for `scripts/e2e_overlay_multinode.sh`.
- A range too small for a node refuses workloads while other nodes have room. Ranges can be added
  later, so the record holds a list from the start.
- Who hands out ranges, tunnel addresses and VNIs, and who tells the nodes about each other, is the
  caller. The engine does not discover nodes.
- Overlay networks stay `10.<200-254>.0.0/16` for now, so a node has at most 55 of them.

## Order of work

1. The shared tunnel, the filter and the refusals (D1, D2, D7). **Built (2026-12-27)** and proven by
   `scripts/e2e_overlay_two_networks.sh`: two rootless nodes in containers, two networks, a peer
   added and removed, and a node still on the old interface. Not proven: separate machines, VMs.
2. Ranges, VM addresses and MACs (D3, D4). **Built (2026-12-27)** and covered by the same script, the
   DHCP answer included. Not proven: a real VM on it.
3. The uplink filter and the MTU (D5, D6). **Built (2026-12-28)** and covered by the same script. Not
   proven: a real VM. The `netdev` form was checked by itself on a real kernel, not under the engine.
4. Only then the node API: `CreateNetwork` with the overlay topology, the node's public key, and
   changing the peers of a network that exists. A separate ADR.

Each of 1 to 3 is proven on two nodes, with two networks, before the next.

## Alternatives considered

- **One port per network.** Rejected: a port to forward and to open in the firewall for each, on
  every node, and as many tunnels as networks between the same two machines.
- **One range per node decided by the engine**, from a hash of the node. Rejected: it moves the
  collision from the workload to the node, where it costs more.
- **A lease service shared by the nodes.** Rejected: a node could not start a workload while the
  others are out of reach.
- **Detecting duplicates by ARP before use.** Rejected as the guarantee: it misses a node that is
  unreachable at that moment.
