# ADR-0156: The node API reports what a VM uses, and names what it could not measure

- **Status:** **Accepted** (2026-12-28, by the owner), built and tested. The RPC was
  called against a Linux guest on libvirt 10.0, emulated without KVM: disk counts and memory in use
  matched the guest's own. On the real Cloud Hypervisor v53.0 (aarch64) the RPC answered with its
  counters, and a reboot of the VM took the disk ones back to zero under the same `start_time`. They
  were not compared with a guest's own: none got past its kernel there.
- **Date:** 2026-12-28
- **Deciders:** Walter Angolar (owner)
- **Relates to:** ADR-0042 (the contract; unknown is never zero), ADR-0044 (provider ports),
  ADR-0098 (authorization), ADR-0107 (Proposed; this change is additive under it).

## Context

`ContainerService.Stats` exists; a VM has nothing like it. The engine already reads CPU, memory and
network of a VM for its own `/metrics`, which has no namespace and no authorization when it is served
over TCP, and which counts no disk operations. A program that shows, bills or scales VMs needs those
numbers through the contract.

## Decision

**D1. One RPC, `GetVirtualMachineStats`,** a read: `GET …/virtualmachines/{name}/stats`. One sample
of cumulative counters. The engine keeps no history; a rate is the caller's, from two samples.

**D2. A value that was not measured is absent, and its name is in `unmeasured`.** Every value is
`optional`, so a real zero and a missing one differ in both encodings. In `ContainerStats` they do
not: its missing values read as zero to a client that ignores the list.

**D3. The hypervisor counts, not an agent in the guest.** The provider port gains `counters`:

| | Cloud Hypervisor | libvirt |
| --- | --- | --- |
| Disk and network | `vm.counters` on its API socket | `virsh domstats` |
| CPU, resident memory, start time | the VMM process in `/proc` | the same, found by the domain's UUID |
| Memory in use inside the guest | never | the balloon's statistics, when the guest has the driver |

Another provider answers nothing, and everything is in `unmeasured`.

**D4. Three memories, because they are three things.** `memory_assigned_bytes` is what the VM was
given. `memory_resident_bytes` is what it holds on this node now. `memory_used_bytes` is what the
guest says it uses. None stands in for another.

**D5. A total that misses one device is not measured.** If one of two interfaces has no counter, the
sum would be a wrong number that looks right.

**D6. A stopped VM is not an error.** It answers what it was given, and everything else in
`unmeasured`, as a stopped container does.

## Consequences

- CPU includes the work the VMM does for the guest, disk and network emulation included. It is what
  the VM costs the node, and can pass 100 % of its vCPUs.
- **Any counter that goes down is a reset**, also with the same `start_time`: Cloud Hypervisor starts
  counting again when the guest reboots, and a removed disk leaves with its count. `start_time` can
  move by a second when the clock of the node is adjusted.
- What a passed-through device moves is not seen by the hypervisor, and is not counted.
- libvirt VMs get `<stats period='10'/>` in their balloon the next time they start.

## Left open

- Why the guest is slow (steal, pressure), latencies, and one entry per disk and per interface.
- Memory in use on Cloud Hypervisor: it needs something inside the guest, and a channel to it.
- `ContainerStats` still answers zeros for what it does not measure.

## Alternatives considered

- **The names of the draft in the other repository, with plain integers.** Rejected for D2.
- **A list for many VMs at once.** Later, if one call per VM proves too slow: on libvirt each one
  runs `virsh` a few times.
