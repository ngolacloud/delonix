# ADR-0109: vsock on macOS needs a server INSIDE the guest — and the measurement that was to decide it killed it instead

- **Status:** **Rejected** (2026-11-30) — the handshake this ADR existed to remove is **119 of
  125 ms per command**, and `ControlMaster` removes it with client configuration alone. That is
  the answer, not a deferral: vsock is **superseded by ssh multiplexing in the client**.
- **Date:** 2026-11-30
- **Deciders:** Walter Angolar (owner)
- **Relates to:** ADR-0036 phase 2 (the macOS launcher, which forwards over `ssh`), ADR-0067 P1
  (`delonix-storage-helper`: the `Accept=yes` socket-activation precedent this ADR would have
  copied), ADR-0040 P5 (socket activation for `delonix-node-api`), ADR-0042 (the node contract,
  the other candidate for such a channel)

> **The decision, in one line:** the cost was real and large — 95% of a command's time is ssh
> handshake — and that is precisely why vsock is not justified: the cheap alternative captures
> almost all of it, with no agent in the guest, no unit in the image, no compatibility path, and
> without spending «a new daemon needs an ADR».

## The measurement that decided, taken on a real guest

Taken on an Apple Silicon host with a live guest (`default`, Debian 13, 5 vCPU), ten runs each:

| path | per command | 10 runs |
|---|---:|---:|
| **A.** one `ssh` per command — what the launcher does today | **125 ms** | 1.25 s |
| **B.** `ControlMaster`, one reused connection | **6 ms** | 0.06 s |

So the handshake is **119 of 125 ms — 95%** of the per-command cost, and it disappears with
**client configuration**. Twenty times faster.

End to end on real commands (`rc=0` and real output confirmed — failures were not timed):

| command | today | handshake share | after multiplexing |
|---|---:|---:|---:|
| `delonix container ls` | 131 ms | ~119 ms (**91%**) | ~12 ms |
| `container run --rm alpine true` | 202 ms | ~119 ms (**59%**) | ~83 ms |

The engine itself does a `container ls` in about **12 ms**. Nine tenths of what the operator
waits for is the transport, not the work.

**This ADR's own criterion, applied:** it said «if a `delonix ps` spends 300 ms of which 200 are
handshake, vsock is worth the whole image change; if it spends 20 ms, it is noise». It spends
119 of 131. The cost cleared the bar — and the alternative cleared it cheaper.

### How the numbers were made trustworthy, because the first attempt was garbage

Recorded because it would have inverted the conclusion. The first run put the ssh arguments in a
variable and used it unquoted. **zsh does not word-split an unquoted variable** (bash does), so
`-i` received one giant filename, all ten ssh invocations failed instantly with `Host key
verification failed`, and the stopwatch read **11 ms** — which reads as «the handshake is noise»,
the exact opposite of the truth.

What caught it was requiring the probe to reach its target before timing it: `ssh … -- echo OK`
answering `rc=0` first. **A failed probe is fast**, and a timing harness that does not check the
exit status measures failure. The numbers above were taken in `bash` with arrays, after that
check. It is the same class this repository documents elsewhere — `capture()` returning `Ok` is
not the command having passed.

## Why the measurement rejects vsock instead of justifying it

**The host side was always the easy half.** Adding `VZVirtioSocketDevice` to the VM
configuration is contained work. The decision was always the other side: **vsock has no server.**
`ssh` has sshd, already in the golden, already solving authentication, stdin, tty, signals and
the exit code. Over vsock, all of that has to be built or delegated, which meant one of:

- **a resident agent in the guest** — spends `.ai/INVARIANTS.md`'s «**daemonless** (no resident
  process by default; a new daemon needs an ADR)» for the convenience of a transport, the weakest
  justification there is. `delonix-provider-cloud-hypervisor` already calls this exact mechanism
  «a different, unadopted mechanism»;
- **socket activation in a golden-image unit** — the blessed half of the principle, by the mould
  of `dist/delonix-storage-helper.socket` (`Accept=yes`, «nothing stays resident between»), but it
  makes this an **image** change, with its own validation and a mandatory fallback for a guest
  that lacks the unit.

`ControlMaster` needs **none** of that. It is one block of client configuration, it touches no
image, it adds no server, and it keeps the principle intact — for 95% of the same gain.

## What was measured about the state of the tree, and is kept so this is not reopened blind

- `crates/providers/delonix-provider-vz/src/` uses **EFI** (12), **MemoryBalloon** (3),
  **VirtioNet** (2), **VirtioConsole** (2), **VZNATNetworkDeviceAttachment** (2).
  `VZVirtioSocketDevice` does **not** appear.
- **Zero** occurrences of `vsock`/`AF_VSOCK`/`VZVirtioSocket` in code, in `dist/` and in
  `scripts/` — except four comments in the Cloud Hypervisor provider. Zero systemd units with
  vsock.
- `guest::run_in_guest` is literally a `Command::new("ssh")`; the server is sshd, and there are
  16 mentions of ssh on the path that builds the golden.

Anyone reopening vsock has to beat 6 ms per command, not 125.

## Conditions for the implementation that supersedes this, all measured

The multiplexing is **not** in this ADR and is not implemented here (§«Not done here»). These are
the three things measured while deciding, written down so whoever builds it does not rediscover
them:

1. **`ControlPath` has a 104-byte ceiling** in macOS's `sun_path`.
   `~/.local/share/delonix/machines/<name>/ssh.sock` is about 60 bytes with the name `default`,
   but a long machine name bursts it — and the failure mode is an ssh that fails for a reason
   that never names the length. This repository already pays for that trap: `grpc_status.rs` and
   `cgroup_parent.rs` deliberately write into literal `/tmp` because of it.
2. **A control socket outlives the guest.** After a `machine stop`/`start`, the old master points
   at a guest that is gone and `ControlMaster=auto` reuses it. `stop` has to delete it. Same class
   as «a socket file is not a listening process», which this engine already paid for in
   `wait_for_control_sock`.
3. **`ControlPersist` leaves a background ssh alive.** It is not a daemon of ours — it is a client
   connection of ssh's own standard mechanism — but it is said here rather than left to be
   discovered, and the value is a choice: a long `ControlPersist` keeps a connection open to a
   guest the user believes they stopped.

## What none of this solves, so the ADR is not read as the wrong answer

The request that prompted it was «optimised and performant, taking advantage of the native macOS
features, and the container starts as if it were running natively like on Linux baremetal».
Multiplexing reaches **one** part — per-command latency — and none of the rest:

- **File I/O** between the Mac and a container is **virtiofs** (`VZVirtioFileSystemDevice`,
  absent), and it is what weighs most in a development workflow.
- **x86_64 binaries** in an arm64 guest are **Rosetta** (`VZLinuxRosettaDirectoryShare`, absent).
- **Networking parity** and **nested virtualisation** are already declared as not measured in
  `docs/macos.md`.

And the half that is already true: a container **already runs as on Linux baremetal** in the sense
that matters — the guest is real Linux and the engine runs there with native namespaces, cgroups
and nftables, no emulation in the container's path. Measured: **zero** Docker dependency in
`bins/delonix-machine` and `delonix-provider-vz`.

## Alternatives considered

- **`ControlMaster`/`ControlPersist`** — measured at 6 ms against 125. **This is what supersedes
  this ADR.**
- **A static binary injected and invoked over virtio-console.** Trades sshd for a channel that
  already exists, but the console is an unframed stream: a protocol would have to be invented, and
  inventing a protocol to replace sshd is the road to reimplementing badly what already works.
- **vsock carrying the node contract instead of a shell** (`delonix-node-api` listening on vsock
  as well). Architecturally the cleanest, and **not** rejected by these numbers — it is simply a
  different question: it speeds up what is already contract and cannot cover `machine exec`, which
  runs arbitrary CLI with the caller's stdin and tty. If it is ever wanted, it is its own ADR, and
  its justification has to be the contract, not latency.
- **Do nothing.** No longer legitimate: 119 ms of 131 is a real cost with a cheap fix.

## Consequences

- vsock is closed with a number beside it, which is what stops the question being reopened on
  intuition.
- The launcher gets its gain from client configuration: no unit in the golden, no compatibility
  path, no resident process, and the daemonless principle unspent.
- The three conditions above become the implementation's acceptance criteria.

## Not done here, and why

**No code, and deliberately not the multiplexing either.** It lives in
`guest::ssh_args`/`run_in_guest`, and there are two pull requests in flight in that exact file —
#1091 (`fix/machine-liveness-and-ssh`, which changes how the `ssh` exit code is read in `forward`)
and #1092 (`fix/machine-first-boot`). AGENTS.md is explicit that two writers do not touch the same
files. It is built after #1091 lands, by whoever owns that file.
