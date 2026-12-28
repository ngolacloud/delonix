# ADR-0153: The node API serves the serial console of a VM, one session at a time

- **Status:** **Proposed** (2026-12-27), built and tested against stand-ins for the hypervisor's
  side (a UNIX socket and a pseudo-terminal). On the real Cloud Hypervisor v53.0 (aarch64) a session
  read a guest kernel's boot, a second one was refused, and `take_over` ended the first. Not
  measured: typing into a guest's login, and libvirt's real console. Awaits the owner's decision.
- **Date:** 2026-12-27
- **Deciders:** Walter Angolar (owner)
- **Relates to:** ADR-0040 and ADR-0042 (the contract), ADR-0098 (authorization and audit),
  ADR-0044 (provider ports), ADR-0107 (Proposed; this change is additive under it).

## Context

`VirtualMachineService.Console` has been in `delonix.node.v1` since the start, as a bidirectional
stream, and answers `UNIMPLEMENTED`. `delonix vm console` does the work for a person at a terminal:
it bridges the tty to Cloud Hypervisor's console socket, or runs `virsh console --force`.

Neither half carries over as it is. `virsh console` needs a controlling terminal and has an escape
key, which a byte stream must not have. And `--force` takes the console from whoever holds it, which
is right for one operator recovering a dead session and wrong for a program serving several people.

## Decision

**D1. The provider says where the console is; the server moves the bytes.** `VmBackend` gains a
read-only `console`, answering a UNIX socket (Cloud Hypervisor: `<name>.console`) or a terminal
device (libvirt: what `virsh ttyconsole` names). A backend that does not implement it is refused by
name. `virsh console` is not run: no escape key, no banner, no child process.

**D2. Raw bytes, both ways.** The first frame is `open`, exactly once; every other one is `data`.
Nothing is added to the guest's input. A serial console keeps no history, so a client that attaches
after the boot sees nothing until the guest writes: sending a carriage return makes a getty print
its prompt again, and that is the client's to send.

**D3. One session per VM.** Two writers on one serial line mix their input. A second `open` is
`FAILED_PRECONDITION`, unless it sets `take_over` (new field), which ends the session that is there:
its stream closes with `ABORTED`. A client that vanished without closing its connection is why the
way out has to exist, and why it is explicit.

**D4. The session ends with either side.** When the guest's side closes (stop, power off) the stream
ends normally. When the client ends its request stream or drops the call, the console is released.
The change lock of a VM is not held: a stop must work while a console is open.

**D5. Refused before the stream starts:** a bad name (`INVALID_ARGUMENT`), a VM that is not there in
that namespace (`NOT_FOUND`), one that is not running, and one that captures its console to a file
(`FAILED_PRECONDITION`, both).

**D6. Opening a console is audited, and authorized as a write.** It is a way into the guest. The call
joins the operations ADR-0098 §5 records whether allowed or denied, and the server logs which VM was
opened and closed. What is typed is never logged. gRPC calls are not namespace-scoped by policy
(ADR-0098 §4), so a rule limited to a namespace does not grant `Console`.

## Consequences

- gRPC only: the REST encoding carries no bidirectional streams, and the contract maps none.
- Sessions are counted inside one server process. The CLI is outside that count: `vm console` typed
  during a session shares the libvirt terminal or displaces the Cloud Hypervisor connection.
- On libvirt the server opens the device itself, so it needs permission on it. Where QEMU runs as
  another user the open is refused by the kernel, and the answer says so.
- A guest image that logs in on its console by itself gives a shell to whoever may call `Console`.

## Left open

- Bringing the audit to `ContainerService.Exec`, the same kind of way in, which is not recorded when
  allowed.
- Idle timeout, and recording a session.
- The graphical console (VNC).

## Alternatives considered

- **Always take over, as the CLI does.** Rejected: opening a second tab would cut a colleague off.
- **Many readers, one writer.** Deferred: useful, but it needs a rule for who writes.
- **Run `virsh console` on a pseudo-terminal.** Rejected: its escape key and banners are in the
  stream, and it needs a child process per session.
