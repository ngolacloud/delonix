# ADR-0109: vsock on macOS needs a server INSIDE the guest, and that is the decision — not the host-side device

- **Status:** Proposed (2026-11-30) — design only, **nothing implemented**; and the decision is
  blocked on a measurement this session's host cannot take (§«The measurement that is missing»).
- **Date:** 2026-11-30
- **Deciders:** Walter Angolar (owner)
- **Relates to:** ADR-0036 phase 2 (the macOS launcher, which is what forwards over `ssh` today),
  ADR-0067 P1 (`delonix-storage-helper`: the precedent of `Accept=yes` socket activation with
  nothing resident between requests), ADR-0040 P5 (socket activation for `delonix-node-api`),
  ADR-0042 (the node contract, the other candidate to speak over this channel)

> **The decision, in one line:** vsock replaces `ssh` as the host↔guest transport **only if** the
> guest gains a server, and the only way to gain one without spending the daemonless principle is
> **socket activation** in a golden-image unit — so this is not a Rust change, it is a change to
> the transport AND to the image, and its gain has to be measured before it is built.

## Context (measured, not deduced)

**How a command reaches the guest today.** `delonix machine` forwards everything that is not
`machine …` into the guest: `forward_raw` resolves the address and calls `guest::run_in_guest`,
which is literally a `Command::new("ssh")` with the caller's arguments as one already-quoted word.
The **server is sshd**, and sshd is already in the golden — there are 16 mentions of ssh on the
path that builds the image.

**What the native provider already uses, and what it does not.** Sweep of
`crates/providers/delonix-provider-vz/src/` for Virtualization.framework features: **EFI** (12),
**MemoryBalloon** (3), **VirtioNet** (2), **VirtioConsole** (2), **VZNATNetworkDeviceAttachment**
(2). `VZVirtioSocketDevice` does **not** appear.

**And there is no vsock anywhere in the repository.** Zero occurrences of `vsock`/`AF_VSOCK`/
`VZVirtioSocket` in code, in `dist/` and in `scripts/` — except four comments in the Cloud
Hypervisor provider, which describe a vsock-based agent as «a different, unadopted mechanism».
Zero systemd units with vsock in `dist/`.

## The crux: the host side is the easy half

Adding a `VZVirtioSocketDevice` to the VM configuration is contained work, local to the provider.
What makes this an architecture decision is the other side: **vsock has no server.** `ssh` has
sshd, which is already there and already solves authentication, stdin, tty, signals and the exit
code. Over vsock none of that exists — it would have to be built or delegated.

Three paths, and none of them is neutral:

### (a) A resident agent in the guest — rejected

It is what most projects do, and it is what this engine forbids by default: `.ai/INVARIANTS.md`
says «**daemonless** (no resident process by default; a new daemon needs an ADR)». A daemon in the
guest **for the convenience of a transport** is the weakest possible justification for spending
that principle, and `delonix-provider-cloud-hypervisor` already classifies this exact mechanism as
unadopted.

### (b) Socket activation in a golden-image unit — the candidate

This is the half of the principle the invariant itself blesses: «What needs to persist belongs to
systemd (unit, timer, socket activation)». And **there is precedent in this repository**, not an
analogy: `dist/delonix-storage-helper.socket` runs with `Accept=yes` and says in a comment «One
process per connection: nothing stays resident between». The same mould applied to a
`ListenStream` on AF_VSOCK gives a server with no resident process.

The cost, stated: the unit and the socket become part of the **golden**, so this stops being a Rust
change and becomes an image change — with its own validation, and with an older guest having no
channel at all (`machine` must fall back to `ssh`, not fail).

**To verify before accepting:** that the golden's systemd accepts `ListenStream=vsock:…` at that
version, and which CID the guest sees under the Virtualization.framework. Neither was confirmed
here — this session's host has no guest at all (`delonix machine ls` answers «no machines on this
host»).

### (c) vsock carrying the node contract, not a shell — the cleanest and the narrowest

`delonix-node-api` already serves the node contract (gRPC **and** HTTP/JSON) on a local unix
socket, and ADR-0040 P5 already plans socket activation. Making that server listen on vsock as
well is the architecturally correct design: a typed contract instead of a remote `exec`, and the
server already exists.

**But it does not cover the request.** `machine exec`/`machine ssh` run **arbitrary CLI commands**,
with the caller's stdin and tty, and the node contract does not expose «run this command» — by
design, and rightly. So (c) speeds up the operations that are already API and leaves `exec` where
it is. It complements (b); it does not replace it.

## The measurement that is missing, and it is what decides

**What does the `ssh` handshake cost, per command?** It is this ADR's entire justification. If a
`delonix ps` over the current path spends 300 ms of which 200 are handshake, vsock is worth the
whole image change; if it spends 20 ms, it is noise and this ADR should be rejected.

It was not taken, and that is said instead of presumed: **this host has no guest** (`delonix
machine ls` → «no machines on this host»), and creating one is heavy work that does not belong to
this session. The number this ADR needs, on a Mac with a running guest:

```
# the fixed cost, with no work at all on the guest side
hyperfine --warmup 3 'delonix machine exec --name default -- true'
# the same command with real work, to see the fraction
hyperfine --warmup 3 'delonix machine exec --name default -- delonix container ps'
# and the handshake on its own, to separate ssh from the rest
hyperfine --warmup 3 'ssh -F <the machine config> delonix@<ip> true'
```

## What vsock does NOT solve, said so this ADR is not read as the wrong answer

The request that prompted this was «optimised and performant, taking advantage of the native
macOS features, and the container starts as if it were running natively like on Linux baremetal».
vsock reaches **one** part of that — per-command latency — and none of the rest:

- **File I/O** between the Mac and a container is **virtiofs** (`VZVirtioFileSystemDevice`, also
  absent), and it is what weighs most in a development workflow.
- **x86_64 binaries** in an arm64 guest are **Rosetta** (`VZLinuxRosettaDirectoryShare`, absent).
- **Networking parity** and **nested virtualisation** are already declared as not measured in
  `docs/macos.md`.

And the half of the request that is already true: a container **already runs as on Linux
baremetal** in the sense that matters — the guest is real Linux and the engine runs there with
native namespaces, cgroups and nftables, with no emulation layer in the container's path.
Measured: **zero** Docker dependency in `bins/delonix-machine` and `delonix-provider-vz` (the only
two occurrences of the word are a doc-comment about `cmd/dockerapi.rs`).

## Alternatives considered

- **Keep `ssh` and shrink the handshake** (`ControlMaster`/`ControlPersist`, one multiplexed
  connection reused between commands). **This is the serious alternative**, and it is cheap: it is
  client configuration, it does not touch the golden, it needs no new server and it does not spend
  the daemonless principle. If the measurement shows the handshake is the cost, this should be
  tried BEFORE vsock — and it may close the matter on its own.
- **A static binary injected and invoked over virtio-console.** It trades sshd for a channel that
  already exists (the provider already uses VirtioConsole), but the console is an unframed stream:
  a protocol would have to be invented, and inventing a protocol to replace sshd is the road to
  reimplementing badly what already works.
- **Do nothing.** Legitimate while the number does not exist. It is the current state.

## Consequences

- If **(b)**: `machine` gains a transport with no resident process, and the golden gains a unit —
  with a mandatory compatibility path for guests that do not have it.
- If **(c)**: the operations that are already contract speed up without touching the golden, and
  `exec` stays on `ssh`. It is the lowest-risk step and can be done first.
- If **ControlMaster**: a possibly equal gain at nearly zero cost, and this ADR becomes Rejected
  with the number beside it — which is the best possible outcome for it.

## Not done here, and why

**No code.** Beyond the decision being blocked on the measurement, there are **two pull requests
in flight in the exact files** this would touch — #1091 (`fix/machine-liveness-and-ssh`, which
changes how the `ssh` exit code is read in `forward`) and #1092 (`fix/machine-first-boot`), both in
`bins/delonix-machine`. AGENTS.md is explicit that two writers do not touch the same files, and
`forward` is precisely the function vsock would replace.
