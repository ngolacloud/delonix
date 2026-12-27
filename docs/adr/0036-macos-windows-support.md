# ADR-0036: macOS/Windows support is a guest-VM launcher, not a port — and only the Windows half is buildable without a real Mac

- **Status:** Accepted (2026-11-19, by the owner) — the decision (a guest-VM
  launcher, not a port) is taken. **Phase 2 (macOS/Virtualization.framework) is
  GO and implemented** as of 2026-11-30: its GO/NO-GO spike was run on real
  Apple Silicon hardware, the binding was chosen and proven, and the launcher
  ships in `crates/providers/delonix-provider-vz` + `bins/delonix-machine`.
  **Phase 1 (Windows/WSL2) is built as of 2026-12-25 (ADR-0148) and was first
  measured on a real Windows on 2026-12-27.** The launcher
  reaches `main` by RELEASE and is never ported there (2026-12-01). See the
  three "Decision update" sections at the end; the 2026-11-30 one corrects two
  claims in the body of this ADR.
- **Date:** 2026-09-06 (proposed), 2026-11-19 (accepted)
- **Deciders:** Walter (owner)
- **Related:** ADR-0006 (`type: microvm`, the existing VM-as-workload precedent this reuses),
  ADR-0008 (Proxmox backend — the phased "registry now, backend blocked on a real host" pattern
  this ADR copies), the "Imagens de appliance"/"Imagem VM dourada" sections of `AGENTS.md` (the
  `delonix-vm-base` images this design runs unmodified), the "Regra de ouro" section of `AGENTS.md`
  (engine crates stay dependency-clean and daemonless — this ADR explains why a guest VM does not
  violate that).

## Context

Requested last, deliberately, and in its own ADR — the queue this session worked through put
every other improvement ahead of it. That ordering turns out to be correct for a reason beyond
"do the easy things first": every other item extended a machine this engine already runs on.
This one asks whether the engine can run somewhere it structurally cannot.

**Confirmed by exhaustive `git grep` against `origin/main`, not assumed**: zero
`#[cfg(target_os = ...)]` in the tree, zero `#[cfg(windows)]`/`#[cfg(macos)]`, zero
platform-specific Cargo dependencies, zero prior ADR mentioning either platform. This is not a
partially-started, abandoned effort — it is a clean question, asked for the first time.

**Why "port the engine" is not on the table.** Every load-bearing primitive in
`delonix-runtime`/`delonix-net`/`delonix-cri` is a Linux kernel interface with no equivalent on
the other two kernels:

- `clone(2)`/`unshare(2)` with `CLONE_NEWUSER|NEWPID|NEWNET|NEWNS|NEWUTS|NEWIPC` — Linux
  namespaces. macOS (XNU) and Windows (NT) have no namespace model shaped like this; Windows has
  *Windows Containers* (job objects + a completely different isolation model, no relation to
  runc-style namespaces), and macOS has no container primitive at all below the VM layer.
- cgroups v2 — Linux-only resource control. This engine's entire limits story
  (`memory.max`/`cpu.max`/the rootless-delegation machinery in "Delegação de cgroup" above) has no
  target on the other two kernels.
- nftables — Linux-only. Every firewall/NAT/DNAT primitive in `delonix-net` (`fwcont`, `fwdeny`,
  `@dlxall`, the isolation sets) is `table ip` nft syntax with no port to `pf` (macOS) or Windows
  Filtering Platform without rewriting the entire dataplane from scratch.
- `pivot_root(2)` — Linux-only.
- Rootless as this engine defines it (subuid/subgid ranges, a user namespace mapping a real uid to
  a fake root) is a Linux user-namespace concept end to end.
- The VM backends are no better off: Cloud Hypervisor needs KVM (Linux-only); libvirt/QEMU can run
  on macOS/Windows but not through the KVM accelerator this engine assumes throughout
  (`delonix_vm::CloudHypervisorBackend`, `LibvirtBackend`'s `qemu:///session` usage).

Porting this would not be "add a few `#[cfg]` blocks" — it would be a second engine, sharing
nothing load-bearing with the first, for the platforms that need it. Nobody has asked for that,
and nothing in this repo's guardrails (`AGENTS.md`'s "Regra de ouro") makes that trade worth
proposing.

## What every real prior-art project actually does (verified, not assumed)

Docker Desktop, Podman (`podman machine`), Colima and Lima all solve "run a Linux container
engine from macOS" the same way, because there is only one way: **run a real Linux kernel in a
VM on the host, and put the engine inside that VM.** The native macOS/Windows binary is a thin
client — it does not run containers itself, it drives the VM and/or forwards a socket into it.
This is public, well-documented behavior of all four projects, not a novel insight; the question
this ADR answers is not *whether* to do that, but how to do it with what this engine already has
instead of building a second stack.

## Decision (proposed)

**Ship a `delonix machine` launcher — a new, host-native, macOS/Windows-only surface — that boots
the SAME `delonix-vm-base` image already published to `ghcr.io/angolardevops/delonix-vm-appliances`
(see the "Imagens de appliance"/imagem dourada sections of `AGENTS.md`), and give the user a
generic pass-through to run any real `delonix` command inside it.** No new guest image, no new
Linux-side code, no new RPC protocol for 245 CLI commands — the guest runs the unmodified engine
this repo already ships, and the host launcher's job is narrow:

```
delonix machine init [--memory 4G --cpus 2]   # provision the guest, once
delonix machine start / stop / rm / list
delonix machine ssh                            # a real shell inside the guest
delonix machine exec -- <any delonix command>  # e.g. `delonix machine exec -- container run -d nginx`
```

**This is not a new architectural precedent for this engine — it is the existing `type: microvm`
workload pattern (ADR-0006), pointed at the engine's own binary instead of a tenant's.** A
`delonix machine` guest is exactly a `kind: Vm` created from a published image; the launcher is a
thin, host-native wrapper around "boot this VM, then reach it," which is the same shape as `vm
create` + `vm console`/`vm ssh` already have on Linux. It does not violate the daemonless
guardrail: the guest VM is not a new persistent Linux-side daemon this repo runs everywhere — it
is the substrate a non-Linux HOST needs to run the engine at all, no different in kind from a
Proxmox/libvirt hypervisor being the substrate any `kind: Vm` already needs.

### The two platforms are NOT equally hard, and the ADR says so instead of averaging them

- **Windows: buildable soon, low new-code cost.** Windows 10 (2004+)/11 already ships **WSL2** — a
  real Linux kernel under a lightweight, Microsoft-maintained Hyper-V VM, present on the host with
  no new hypervisor integration required from this project. `delonix machine init` on Windows is
  `wsl --import delonix <install-dir> <rootfs-from-the-published-image>`; `exec`/`ssh` are
  `wsl -d delonix -- delonix ...`. The engineering surface is a thin Rust wrapper shelling out to
  `wsl.exe`, not a hypervisor client.
- **macOS: the hard half, genuinely blocked on hardware this session cannot reach.** There is no
  WSL2 equivalent — Apple's **Virtualization.framework** (the same one Podman/OrbStack use, macOS
  11+, no HyperKit needed since Big Sur) has to be driven from Rust, either through a community
  binding or a small native Swift/Objective-C helper this project would have to write and
  maintain. That is new, real engineering, and this ADR does not pretend otherwise by naming an
  unverified crate as a fact — a spike has to pick and prove the binding before any code ships.

**No hypervisor-facing code is written in this PR, on either platform.** This sandbox is Linux —
it cannot compile, run, or validate a single line of WSL2- or Virtualization.framework-facing
Rust, and this repo's own rule against affirming what wasn't measured applies exactly here: an
untestable claim of "it works" would be worth nothing. What ships here is the decision and the
phasing; the code is Phase 1/Phase 2 work, gated the way ADR-0008 gated the Proxmox backend on a
real host.

## Alternatives considered

- **Port the isolation primitives themselves** (namespaces→Windows job objects, nftables→WFP/`pf`,
  cgroups→Job Object resource limits/macOS `sandbox-exec`). Rejected: this is not a compatibility
  shim, it is rewriting the two riskiest, most security-sensitive subsystems in the codebase
  (`delonix-runtime`'s `spawn()`, already flagged elsewhere in `AGENTS.md` as a ~405-line function
  needing care, and the entire `delonix-net` dataplane) for kernels with different security models
  end to end. The "GO/NO-GO spike before any new privilege boundary" guardrail would require
  proving this safe on TWO new kernels before writing a single container primitive — a
  multi-quarter security-research project, not a CLI feature.
- **A remote-only client, no local guest** (native `delonix` CLI on macOS/Windows that only ever
  talks to a Linux engine running elsewhere over the network). Rejected as the DEFAULT: it solves
  "control a remote node," which `delonix serve api`/`serve docker-api` already do over a unix
  socket (reachable through SSH port-forwarding today, with no code changes) — it does not solve
  "run Delonix on my laptop," which is what "macOS/Windows support" means to everyone who has
  asked for it in the prior art. `machine ssh`/`exec` already give a remote-control story for free
  once the local guest exists; a *pure* remote client with no local guest is a smaller, already
  half-solved problem this ADR doesn't need to re-decide.
- **Reuse an existing VM-manager wholesale (Lima on macOS, WSL's own UI on Windows) instead of a
  `delonix machine` subcommand.** Rejected as the shipped default: it would make "install Delonix
  on a Mac" mean "install Delonix, then separately learn and configure Lima" — worse first-run
  experience than `podman machine init` offers today, which is the bar this engine is measured
  against throughout `AGENTS.md`'s own Docker/Podman comparison table. Nothing here stops a user
  from running the published `delonix-vm-base` image under Lima by hand; the built-in launcher is
  what makes it a supported path instead of a workaround.
- **One shared Rust crate abstracting "boot a guest and exec into it" for both platforms up
  front.** Rejected for v1: the two backends have almost nothing in common yet (`wsl.exe`
  shell-out vs. a framework binding) — abstracting before there are two real implementations to
  compare would be guessing at the seam, the same mistake ADR-0002 (`ComputeDriver`) explicitly
  avoided by waiting for a second real consumer before extracting a trait.

## Consequences

- A new crate, `delonix-machine`, compiled **only** for `target_os = "windows"` and
  `target_os = "macos"` (`[target.'cfg(...)'.dependencies]` in its own `Cargo.toml`) — the existing
  Linux engine crates gain zero new dependencies and zero new `#[cfg]` branches; `cargo tree -e
  normal` on every Linux crate stays exactly as clean as the "Regra de ouro" section already
  requires.
- `delonix-runtime-bin`'s `Cmd` enum gains a `Machine` variant compiled only on those two targets,
  so a Linux build of the CLI (the only build this repo can currently test) is entirely unaffected
  — `delonix machine` does not exist as a command on Linux, and does not need to.
- The published `delonix-vm-base` images need **zero changes** — they already have `delonix`
  installed and boot fast (7.8s measured for `ubuntu-24.04` under Cloud Hypervisor, per the
  "Imagem VM dourada" section). WSL2 import needs the rootfs in the tar-based format `wsl --import`
  expects, which is a packaging step, not an image rebuild.
- CI cannot validate either platform today — `.github/workflows/ci.yml` runs on `ubuntu-*` runners
  only. Phase 1 (Windows) adds a `windows-latest` job that can at least confirm the crate compiles
  and `wsl --import`/`exec` round-trip against a real (GitHub-hosted) WSL2, which is the honest
  bar: a compiled-but-never-run binary is not "supported." Phase 2 (macOS) needs the equivalent on
  a `macos-latest` runner — GitHub-hosted macOS runners do **not** support nested virtualization
  for third-party VMs as of this writing, so validating Virtualization.framework in CI is an open
  question the Phase 2 spike has to answer, not something this ADR can assume works.

## Not done here, and why

- **Implementation, on either platform.** This ADR is the design; Phase 1 (Windows/WSL2) and
  Phase 2 (macOS/Virtualization.framework) are separate, later commits, each gated the way
  ADR-0008 gated its Proxmox backend: **Phase 1 (Windows) is GO once someone with a real Windows
  10/11 machine can validate the `wsl --import`/`exec` round-trip** — no exotic hardware needed,
  just a host this sandbox doesn't have. **Phase 2 (macOS) needs its own spike, on a real Mac,
  before any code ships**, to pick and prove a Virtualization.framework binding — naming one now
  without testing it would be exactly the kind of asserted-not-measured claim this repo's own
  doctrine exists to catch.
- **A GUI.** Docker Desktop's UI is a large, separate product decision; this ADR is scoped to the
  CLI parity every other platform already has.
- **Networking parity with the Linux SDN from outside the guest** (e.g., a container inside the
  `delonix machine` guest getting a routable IP on the host's LAN). The guest is reached by
  `ssh`/`exec` and published ports the same way any `kind: Vm` is reached today — no new
  host↔guest dataplane is proposed here.
- **Apple Silicon vs. Intel Mac, or ARM vs. x86 Windows, as separate concerns.** Virtualization.
  framework and WSL2 both already handle the host-architecture question themselves; this ADR
  doesn't need to re-decide it, only note that the Phase 2 spike should confirm the published
  guest image has (or gains) an `arm64` build — today's `delonix-vm-base` images are x86_64-only
  (see ADR-0018), which is itself a real, separate gap this ADR surfaces but does not fix.

## Decision update (2026-11-19) — accepted, Phase 1 greenlit

The owner accepted this ADR and greenlit **Phase 1 (Windows/WSL2)** for
implementation. The decision in "Decision (proposed)" above is unchanged — this
update only moves it from Proposed to Accepted and records the phasing and the
one naming conflict the implementation must resolve.

- **Why now.** The native-VMM-first default was just validated live on Linux
  (`vm create` without `--backend` boots on Cloud Hypervisor, directly on
  `/dev/kvm`), and the installer stopped pinning `defaultProvider` so the engine
  auto-detects. With the Linux local-VMM story settled, the next gap is "run
  Delonix on a non-Linux laptop", which this ADR answers.
- **Phase 1 scope (Windows/WSL2), as approved.** A new `delonix-machine` crate
  compiled ONLY for `target_os = "windows"` (and later `"macos"`), a `Machine`
  variant on the CLI `Cmd` enum compiled only on those targets, and a thin Rust
  wrapper shelling out to `wsl.exe`: `init` (`wsl --import` of the published
  `delonix-vm-base` rootfs), `start`/`stop`/`rm`/`list`, `ssh`, and
  `exec -- <any delonix command>`. Zero new dependencies and zero new `#[cfg]`
  branches on any Linux crate (the dependency-clean, daemonless engine invariant
  stays intact), and
  the published image needs zero changes beyond the tar packaging `wsl --import`
  expects.
- **Naming conflict to resolve before code ships.** The CLI already uses
  `delonix machine` for IaC-stack drift ("what the MACHINE changed since the last
  apply"). The launcher cannot silently reuse that verb. Phase 1 must pick a
  non-colliding surface — e.g. `delonix wsl …` on Windows, or a different noun —
  and the issue tracks this as the first open design question, not an
  afterthought.
- **Phase 2 (macOS) stays gated.** No `Virtualization.framework` binding is
  chosen or written here; a spike on real Mac hardware picks and proves the
  binding (community crate vs. a small Swift/ObjC helper) and answers whether
  GitHub-hosted `macos-latest` runners can validate it (nested virtualization for
  third-party VMs is an open question). Until that spike returns GO, Phase 2
  remains accepted-in-principle only.
- **Honest CI bar.** Phase 1 adds a `windows-latest` job that compiles the crate
  and round-trips `wsl --import`/`exec` against a real (GitHub-hosted) WSL2 — a
  compiled-but-never-run binary is not "supported".

Tracking issue: Phase 1 Windows/WSL2 implementation (see the repo's issues).

## Decision update (2026-11-30) — Phase 2 spike on real Mac hardware: **GO**

The spike this ADR gated Phase 2 on has been run, on the hardware it named as
missing. Everything below is measured on that host, with the control measurement
beside it where one exists; nothing here is inferred from documentation.

**The host.** Apple **M4**, macOS **15.5** (build 24F74), `arm64`, 10 cores,
16 GiB, `kern.hv_support: 1`. Command Line Tools only — **no full Xcode**.

### The binding question is answered, and the answer is ad-hoc signing

The risk this ADR named was "a spike has to pick and prove the binding before
any code ships". Two facts settle it:

1. **Virtualization.framework is in the Command Line Tools SDK**, with Swift
   interfaces and a `.tbd` to link against. No Xcode install is a prerequisite.
2. **The entitlement is the gate, and an ad-hoc signature satisfies it.**
   Measured both ways on the same binary:

   | signature | result |
   |---|---|
   | unsigned (control) | refused at `validateWithError`: `VZErrorDomain Code=2 — The process doesn't have the "com.apple.security.virtualization" entitlement.` |
   | `codesign --force --sign - --entitlements …` | configuration validates, `VZVirtualMachine` instantiates |

   So **no Apple Developer account, no provisioning profile and no
   notarisation** are involved. That was the open cost in this ADR's framing and
   it is zero. It is also a real constraint on the design, not a footnote: the
   process that calls the framework must carry the entitlement, which is why the
   supervisor is the signed artefact and why `machine start` checks for the
   entitlement before spawning it instead of letting a detached process fail
   into a log.

**The binding chosen is Rust-native** (`objc2` 0.6 + `objc2-virtualization`
0.3.2, from the objc2 project's generated framework bindings), by the owner's
decision on 2026-11-30, over the Swift-helper and `vfkit` options this ADR
listed. It compiles and drives the framework with the same control/signed pair
above. The crate is `crates/providers/delonix-provider-vz`, a PROVIDER whose
only workspace dependency is `delonix-model` (FOUNDATION), with the bindings in
a `cfg(target_os = "macos")` dependency table — so a Linux build never resolves
or fetches them and **every engine crate stays dependency-clean**, as this ADR
promised.

### Two things this ADR got wrong, corrected here

- **The `Cmd`-variant design is not implementable.** This ADR says
  `delonix-runtime-bin`'s command enum gains a `Machine` variant compiled only on
  macOS/Windows. It cannot: `bins/delonix` depends on `delonix-linux`,
  `delonix-sdn`, `nix` (`mount`/`sched`), `caps`, `seccompiler` and `rtnetlink`,
  so the binary does not link on macOS whatever is `cfg`-ed out of its enum. The
  host side is its own composition root, `bins/delonix-machine`, **installed as
  `delonix`** so the command people type is unchanged.
- **The naming conflict is not with IaC drift.** This ADR's update of 2026-11-19
  says `delonix machine` is taken by "IaC-stack drift"; drift is `delonix drift`.
  `machine` is in fact a **hidden refusal shim** (`docker_api_shim`), one of the
  Docker/Podman verbs this daemonless engine declines. That resolves the conflict
  cleanly instead of forcing a new noun: on Linux the refusal stays true, and on
  macOS the same verb is the real launcher.

### The guest-image gap this ADR surfaced is not a blocker on Apple Silicon

This ADR notes that `delonix-vm-base` is x86_64-only (ADR-0018) and flags it as a
real gap for Phase 2. Measured: the release **already publishes native arm64
Linux binaries** — `delonix-aarch64-linux` (38 MiB, HTTP 200 at v0.2.1), built on
a real `aarch64` runner by `release.yml`'s `build-arm64` job — and
`scripts/install.sh` already resolves `aarch64`. So the guest needs no new image
pipeline: a stock arm64 Linux guest installs the published engine.

What the guest image must satisfy instead is two constraints this ADR did not
know about, both found by running it.

**Virtualization.framework attaches raw disks only**, and macOS ships no
`qemu-img` to convert one. Debian publishes `genericcloud` **raw** arm64 images,
verified against a SHA-512 **embedded in the source** rather than fetched beside
the download — a checksum that travels with the bytes proves transfer, one that
travels with the code proves origin, the same distinction the release
verification already makes about its signing key.

**And the guest kernel must be 6.5 or newer**, which is an engine requirement
nothing had written down. The container overlay is mounted through the new mount
API with overlayfs's incremental `lowerdir+` (ADR-0037); that option landed in
6.5. Measured on a Debian 12 arm64 guest (kernel 6.1): the engine installed and
answered `delonix 0.2.1`, the image pulled correctly for `linux/arm64`, and
`container run` then failed with `failed to prepare the rootfs: EINVAL` while
the guest's kernel log read `overlayfs: unrecognized mount option
"lowerdir+=…"`. The pinned base is therefore Debian **13** (kernel 6.12), and
the launcher checks the version up front so the floor is named rather than
rediscovered as an `EINVAL`. **This is worth propagating beyond macOS:** the
engine's own README and `scripts/install.sh` state no kernel floor, so a Linux
host on 6.1 meets every documented prerequisite and still cannot start a
container.

### What remains unmeasured, named rather than assumed

- **CI.** This ADR asks whether a GitHub-hosted `macos-latest` runner can
  validate Virtualization.framework. Still open and still not assumed: nothing
  here was run in CI. The honest bar this ADR set — "a compiled-but-never-run
  binary is not supported" — is met on this hardware and not in CI.
- **Intel Macs.** Only Apple Silicon was measured. The framework exists on
  x86_64 macOS 11+, but an Intel host needs an x86_64 guest and that path was
  not exercised.
- **Phase 1 (Windows/WSL2)** is untouched by this work.
- **Networking parity** is unchanged from this ADR's "Not done here": the guest
  is reached over the host's shared NAT and published ports, with no
  host↔guest dataplane.

## Decision update (2026-12-01) — the client reaches `main` by RELEASE, not by port

**Owner's decision, asked and answered directly**: the macOS client is not ported
to `main`. It arrives there with a release, like any other feature of the
published line.

It is recorded because the question was asked, and because the shape of the tree
invites it again. The trap is a count that reads like drift: `main`'s `Makefile`
has **zero** references to `delonix-machine` against `develop`'s **five**, which
looks exactly like a port someone forgot. It is not.

**What `main` actually lacks, measured against `origin/main` and not deduced**:
`bins/delonix-machine` (absent), `crates/providers/delonix-provider-vz` (absent),
`dist/macos-virtualization.entitlements` (absent), and no workspace member naming
either — `main`'s `Cargo.toml` lists its members explicitly, so each would have to
be added by hand.

**So the Makefile stanza cannot travel alone, and carrying it is worse than
leaving it.** What makes `make install` pick up the client on `develop` is a
`UNAME_S`/Darwin block that sets `PACKAGES := delonix-machine`; on `main` that
points `cargo build -p delonix-machine` at a package that does not exist, so
`make build` on macOS would fail with «package not found» and `make install`
would look for a binary nothing produced. Today it fails honestly, on the Linux
crates that genuinely cannot link there. The same block also brings
`CHECK_SCOPE := -p delonix-machine -p delonix-provider-vz` and a `macos-sign`
target needing the missing entitlements file.

**The real port is this ADR's Phase 2 in its entirety** — about **3,300** lines
across eight source files (`delonix-machine` 2,855, `delonix-provider-vz` 444),
plus the entitlements file, `docs/macos.md`, this ADR and ADR-0109, plus the
workspace entries and the Makefile block.

**And it is a different category from the gate fix that DID get ported** (the
interpreter discovery, `#1108`): that one repaired something **broken** on the
published line — `make gates` died at `tomllib` on `main` — which is what a
`fix/` branch to `main` is for. This is **absent**, not broken, because the
feature is absent. Absence on the published line is what a release closes.

## Addendum (2026-12-25) — phase 1 is built, and not proven

ADR-0148 builds the Windows half in `crates/providers/delonix-provider-wsl` and
`bins/delonix-machine/src/wsl.rs`. It compiles for x86-64 and ARM64 and is tested against a
fake `wsl.exe`. The bar this ADR set still stands: a compiled binary that never ran is not
«supported», and phase 1 closes when someone runs it on a real Windows.
