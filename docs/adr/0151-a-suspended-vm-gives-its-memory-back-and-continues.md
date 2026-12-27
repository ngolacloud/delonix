# ADR-0151: A suspended VM gives its memory back, and continues where it was

- **Status:** **Proposed** (2026-12-26), built for the libvirt backend and measured
  on a real guest under emulation (no KVM). Awaits review.
- **Date:** 2026-12-26
- **Deciders:** Walter Angolar (owner)
- **Relates to:** ADR-0129 and ADR-0150 (idle containers and pods give their memory back).

## Context

An idle VM had two ways to rest. `vm pause` frees the CPU and keeps every byte of memory. `vm stop`
frees both and loses what the guest was doing. A container that sleeps starts again in seconds and
is built for that; a VM is often a machine somebody left in the middle of something.

libvirt can save a guest's memory to a file and continue from it (`managedsave`). The Cloud
Hypervisor provider already said, next to its snapshots, that this is what its own `vm.snapshot` is
good for, under the name `vm suspend`.

## Decision

**D1. `vm suspend` saves the memory to disk and the VM holds neither RAM nor CPU. `vm start`
continues it.** There is no `vm resume`: `start` already means «bring this VM up», and a second verb
would leave a script having to know which of the two a VM needs. It is explicit: nothing suspends a
VM on its own.

**D2. The state is `Stopped` plus a mark, and the hypervisor owns the mark.** `suspended_unix` is in
the record, but `vm ls` asks libvirt whether it holds saved memory. The host may have saved the VM on
its own way down (`libvirt-guests`), and an operator may drop it with virsh. When libvirt cannot
answer, the record stands. Listings say `Suspended`.

**D3. The disk is frozen with the memory.** The guest still believes in the disk, size and devices it
left. Resize, device changes, cloud-init, ports, snapshot, restore, clone, template, move, migrate,
backup and restore over it are refused (`DX-5509`). `prune --stopped`, a throwaway VM's removal and
`destroy --if-stopped` leave it alone.

**D4. `vm stop` keeps it; `vm restart` and `vm destroy` discard it.** The boot unit runs `vm stop` on
every host shutdown, so a stop that dropped the memory would lose it exactly when it matters most.

**D5. It continues only if its memory fits,** by the same admission check a boot passes. A refusal
keeps the saved memory. No other workload is put to sleep for it: that is ADR-0150 D4, for a wake
caused by a client, and here somebody is at the terminal.

**D6. One backend for now.** Cloud Hypervisor and Proxmox answer `vm.suspend: not-implemented`, and
the command refuses by name. Both can do it (`vm.snapshot` with `--restore`; `todisk`), and neither
could be exercised here. Losing a guest's memory is not something to ship untried.

## Measured (2026-12-26, libvirt 11.3, QEMU 10.0 emulating x86-64, `qemu:///system`, one node)

A 256 MiB guest counted once a second and hashed 60 MiB of random memory each time.

- Suspend: 0.4 s; the VM's process (293 MiB resident) gone, 130 MiB written. Start: 0.7 s.
- The guest went from tick 3 to tick 4, hash unchanged, no second boot, same address. A published
  port answered before, refused while suspended, and answered again after.
- The same with libvirtd restarted in between, and with a VM saved by virsh and not by the engine.
- `vm stop` kept the memory; `vm restart` and `vm destroy` removed it.
- 20 MiB of disk for 215 MiB of memory: refused, VM still running. No RAM at the start: refused,
  memory kept.

Not measured: KVM, a large guest, a guest with the agent (its clock correction), a host reboot, and
`qemu:///session`.

## Consequences

- The address is kept. The guest does not ask for a new lease, so the lease floor of its boot has to
  be kept too: taken again at the wake, it would reject the VM's own address.
- The guest's clock stops. After the wake the engine asks its agent to correct it, and warns when
  there is none.
- The file is as large as the memory in use, is not encrypted, and sits where libvirt keeps its
  state, readable by its administrator only. A disk without room for it refuses before anything stops.
- Published ports close while it is suspended, and nothing wakes it: a socket in front of a VM, as
  containers and pods have, is not part of this.
- A VM with a passed-through device is refused. So is, by QEMU, one whose guest has a 9p share mounted.
- A boot unit runs `vm start`, so a suspended VM that has one continues when the host comes back.

## Alternatives considered

- **A new `Suspended` status.** Rejected: the enum is shared with containers, which never have it, and
  an older engine could not read the record at all.
- **`stop` discards, as for a running VM.** Rejected: see D4.
- **Suspend idle VMs from the reclaim pass.** Left out: with no wake on the first packet it would be
  a VM that stopped answering.
