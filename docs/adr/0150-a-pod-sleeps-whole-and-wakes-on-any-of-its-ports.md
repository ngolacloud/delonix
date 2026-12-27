# ADR-0150: A pod sleeps whole, and wakes on any of its ports

- **Status:** **Proposed** (2026-12-26), built and measured rootless. The rule for a wake that finds
  its memory taken (D4) was decided by the owner on that date; the rest awaits review.
- **Date:** 2026-12-26
- **Deciders:** Walter Angolar (owner)
- **Relates to:** ADR-0129 (F5: an idle container is stopped and a socket starts it again), which
  this extends to pods.

## Context

ADR-0129 gives the memory of an idle container back to the node and starts it again on the first
packet. It covers a container that publishes exactly one tcp port. A pod had neither half: its
members share one network namespace and publish several ports, so arming one member would have put
that member to sleep alone and left the others answering for a service that no longer worked.

A second question was open for containers too. A sleeping workload has given its memory back, and the
node is free to lend it. When a client wakes it, the memory may be gone.

## Decision

**D1. The pod is the unit.** It is put to sleep only when EVERY running member has passed the test a
container passes: idle over the window, not working now, no client connected. One that does not
keeps all of them up, and the report says so (`pod-member`). Members stop last declared first, so the
one holding the shared namespaces goes last. A member that had already finished is not a reason to
keep the pod up, and is not started again by the wake.

**D2. Every published port wakes it.** `pod activate <pod> --install-units` writes one socket and one
proxy per published tcp port, all calling `delonix pod activate <pod>`. Each member keeps, per port,
the public endpoint, the publish spec as it was and the private one in its place, so
`--uninstall-units` puts back exactly what was there. Refused before anything is written: a udp port,
a pod that publishes nothing, a spec that names no address, a publishing member with no
readinessProbe, a paused pod. `container activate --install-units` on a member is refused and names
the pod verb.

**D3. Asleep is a state of its own.** The record keeps how much anonymous and shared memory the
member held when it went to sleep. That mark means «stopped by the engine and expected back»:
`pod ls` says `Asleep`, and only a start that succeeded clears it. `prune` leaves alone whatever a
socket will start again, containers included, and its network with it.

**D4. A wake with no memory makes room, then waits, then fails.** The need is what was MEASURED at
D3; a declared ceiling is not a need. What is free is the smaller of the engine's budget and the
host's `MemAvailable`. When it is short:

1. other workloads the reclaim pass would stop right now are put to sleep, largest first and as few
   as possible, and none if all of them together would not be enough;
2. the wake waits, up to `--timeout`;
3. it fails, and says how much is needed and how much is free.

**A workload that is working is never stopped for another one.** This applies to
`container activate` too.

**D5. One lock per node** covers a hibernation, and a wake from its memory check to its start. It is a
POSIX record lock: starting a container forks a supervisor, which would inherit an `flock`.

**D6. The units say `KillMode=process`.** The first start after a reboot brings the node's network
holder up inside the activation unit. With systemd's default, the proxy leaving killed the holder,
and every container on the node lost its network. Measured, then fixed, for both verbs.

## Measured (2026-12-26, rootless, systemd 257, arm64, one node)

- Two ports hit at once on a sleeping two-port pod: both 200, in 2.1 and 2.2 s. The probe interval is
  1 s and is most of it.
- The same with the network holder killed, as after a reboot: 200 in 2.3 s.
- A client connected: the pod is kept up. Without it, `system finops --reclaim --apply` put the pod to
  sleep as one entry. The hour of idle samples was forged; the rest was real.
- 100 MB short, with an idle 300 MB pod beside it: that pod went to sleep and the client got its 200
  in 13.2 s. Ten of those are the grace period of a process that ignores SIGTERM.
- Short with nobody idle: exit 1 at the deadline, and the working pod untouched.

## Consequences

- What a member kept in memory is lost, as in any stop.
- Only the published ports wake a pod. Traffic that reaches it by its address, a Service or an
  Ingress does not.
- After a failed wake systemd tries again while the client's connection is queued, so a client that
  waits is served when room appears. Five failures inside ten seconds stop the socket (systemd's
  start limit), and it then needs `systemctl reset-failed`. That was already so for containers.
- The memory check is not a reservation. Two wakes in a row can both see memory the first has not
  touched yet.
- vRAM is not counted. That needs the accelerator inventory, which does not exist yet.
- Not measured: rootful, and more than one node.

## Alternatives considered

- **Start anyway and let the kernel sort it out.** Rejected: the OOM killer would choose, possibly a
  workload that is working.
- **Reserve the memory of whatever sleeps.** Rejected: then sleeping gives nothing back.
- **Priorities between workloads.** Rejected by the owner for now: stopping a working one is what this
  must never do.
- **Arm only some of the ports.** Rejected: the others would refuse connections whenever it sleeps.
