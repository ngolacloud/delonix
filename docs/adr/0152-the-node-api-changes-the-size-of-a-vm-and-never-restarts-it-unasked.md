# ADR-0152: The node API changes the size of a VM, and never restarts it unasked

- **Status:** **Proposed** (2026-12-27), built, tested against fake hypervisors, and run once on
  libvirt under emulation with an empty disk for a guest. No guest that boots was resized, and
  nothing ran with KVM, on Cloud Hypervisor or on Proxmox. Awaits the owner's decision.
- **Date:** 2026-12-27
- **Deciders:** Walter Angolar (owner)
- **Relates to:** ADR-0040 and ADR-0042 (the contract, operations, etags), ADR-0068 (hotplug, its
  ceilings and «partial»), ADR-0098 (authorization and audit), ADR-0106 and ADR-0107 (Proposed; this
  change is additive under either).

## Context

The engine resizes a VM in two ways: `vm resize` on a stopped one, `vm update` live, up to the
ceilings declared at create. `delonix.node.v1` had neither, so a program holding only the socket
could create a VM and never change it.

The two commands leave one decision to the person typing: whether to stop the guest. A program has
to know that **before** anything happens.

## Decision

**D1. One RPC, `UpdateVirtualMachine`, answering an `Operation`.** `PATCH
/v1/namespaces/{namespace}/virtualmachines/{name}`. `update_mask` is required and its paths are
relative to the resource, as in `UpdateContainer`: `spec.vcpus`, `spec.memory_bytes`,
`spec.disk_bytes`. Another field of the spec is `UNIMPLEMENTED` by name; an unknown one is
`INVALID_ARGUMENT`. Values are absolute, and a value the VM already has is not a change.

**D2. Live when it can be, a restart only with permission.** Growth inside the declared ceiling is
added to the running guest, on a backend that declares that hotplug. Anything else (a decrease, no
headroom, any disk growth) needs the guest to stop: without `allow_restart` that is
`FAILED_PRECONDITION` (DX-5505) listing each reason. `allow_restart` permits a restart and never
causes one. A stopped VM is changed and stays stopped. A paused or suspended one is refused.

**D3. Everything that can be refused is refused before the operation exists.** That covers a stale
etag (`FAILED_PRECONDITION`, 412 over REST), a disk that would shrink, a capability the backend
lacks (by name), a ceiling passed, a size the VM's own boot definition overrides (`libvirtXml`, a
CPU topology), and growth the host clearly has no memory for. That last one is an estimate; the boot
checks again. A stopped VM is judged for memory when it next starts. To judge the disk while the
guest runs, backends gain a read-only `boot_disk_bytes`; the local ones read the qcow2 header.

**D4. A failure half-way says what the VM is now.** If the reshape or the boot fails after the stop,
the VM goes back to its previous vCPUs and memory and is started again, and the operation is
`FAILED` with the cause and the state left. Neither going back nor a restart that asks for no more
memory is refused for host memory: the guest was running at that size a moment before. A disk that
already grew stays grown, and that is said. A VM that does not come back is reported STOPPED.

**D5. «Partial» is a failed operation, DX-8504.** ADR-0068 D4 forbids reporting it as success, and
the contract has no third outcome. The record holds what the hypervisor assigned. On Cloud
Hypervisor every live vCPU addition ends this way, because nothing there can confirm the guest uses
it. The same size asked again is «already so» (D1) and succeeds: that answers for the record, not
for the guest.

**D6. One change per VM at a time.** Every RPC that changes a VM takes a `flock` under
`<root>/locks/vm`, waits 30 s for the one before it, then answers `UNAVAILABLE` (503 on REST). The etag is
compared under the lock, so of two updates from one version exactly one is made. A retry with the
same `request_id` gets the same operation, even one still running. The lock covers the wait for the
guest to confirm a live addition (60 s a field), so a stop sent then may have to be sent again.

## Measured (2026-12-27, libvirt 10.0, QEMU 8.2 emulating x86-64, `qemu:///system`, one node)

The served binary over its unix socket. That host has no KVM and refused the memory lock, so the
domain was rewritten to `type='qemu'` without its `<memtune>` before libvirt saw it.

- The qcow2 header is readable while the VM runs, with the file owned by `libvirt-qemu`, mode 0644, and
  the server running as root. A server of another user was not tried.
- Refused with the VM still running: no mask, a disk growth without `allow_restart`, a stale etag (412).
- Disk 1 to 2 GiB and memory 256 to 384 MiB in one request: 3.5 s, one new QEMU, both read back.
  The same `Idempotency-Key` again: the same operation, 30 ms.
- Live, 1 to 2 vCPUs and 384 to 512 MiB: assigned in the same QEMU, and `FAILED` with `DX-8504` after
  60 s each, since no guest was there to confirm. A stop sent meanwhile was refused after 30 s.
- A start made to fail once: the VM was running again with the vCPUs it had. The server killed after
  the stop: `Interrupted`, the VM stopped, and a later start brought it up.

Two defects came out of it and are fixed: the refusal of a busy VM was a 500 on REST, and asking about
a namespace that does not exist created its directory.

## Consequences

- `CreateVirtualMachine` writes labels before `wait_until_reachable`, not after, so the lock is not
  held through the wait. A VM that times out keeps its labels.
- A process that dies mid-restart leaves the operation `Interrupted` and may leave the VM stopped.
  Nothing starts it again: the caller reads the phase and decides.
- The CLI does not take the lock. A `vm stop` typed during an update can still race it, as it already
  could race `vm update`.
- The disk size is not in the VM record, so growing the disk of a stopped VM does not change its etag,
  and `GetVirtualMachine` still reports `disk_bytes: 0`.
- Sizes round up: memory to a MiB, the disk to a GiB. The same request sent again is no change.

## Left open

- Networks and data disks in the same RPC.
- Whether the CLI should take the lock of D6.

## Alternatives considered

- **Two RPCs, one cold and one live.** Rejected: the caller would need the ceilings and the backend's
  capabilities to choose, and would learn the answer from a refusal.
- **Restart whenever needed and report it.** Rejected: the caller learns of the downtime afterwards.
- **An optimistic etag check with no lock.** Rejected: the engine's verbs write the whole record at the
  end, so two that both passed the check still lose one write.

## Addendum (2026-12-28): the ceilings are on the contract

Approved by the owner. `VirtualMachineSpec` gains `vcpus_max` and `memory_max_bytes`, additive, and
0 means no headroom.

- **Create** takes them. One below the size the VM boots with is `INVALID_ARGUMENT`. One above it makes
  live growth a requirement, so a provider without it refuses the create by name.
- **Update** serves `spec.vcpus_max` and `spec.memory_max_bytes`, where 0 removes the ceiling. A ceiling
  is fixed at boot (ADR-0068 D3), so on a running VM this needs `allow_restart`. A failed restart
  takes it back with the rest.
- **Get** reports them. A VM created before this has none, and one update gives it some.

Run on libvirt under emulation, as in «Measured»: a VM created over the socket with `vcpus_max: 3` took
its second vCPU in the same QEMU, and a memory ceiling given with one restart is in the domain's
`<maxMemory>`. Not run with KVM, nor with a guest that boots.
