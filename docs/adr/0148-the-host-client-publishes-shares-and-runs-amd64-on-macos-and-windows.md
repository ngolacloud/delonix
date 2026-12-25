# ADR-0148: The host client gives macOS and Windows a guest that publishes ports, shares directories and runs amd64

- **Status:** **Accepted** (2026-12-25, by the owner), D1 to D6. macOS is built and measured on real
  hardware. **Windows is built and has never run on a real Windows**, so it is not «supported».
- **Date:** 2026-12-25
- **Deciders:** Walter Angolar (owner)
- **Relates to:** ADR-0036 (a guest-VM launcher, not a port), ADR-0111 (directory sharing),
  ADR-0109 (why ssh and not vsock), ADR-0037 (the 6.5 kernel floor).

## Context

The owner asked for what Docker Desktop offers on both systems: a VM nobody has to think about.
ADR-0036 had the VM on macOS and nothing on Windows, and on macOS the VM still showed. Measured on
an Apple M5 Pro (macOS 26.5, 24 GB) with the client of v0.2.1: `-p` was refused on the Mac's own
`localhost`, `-v` found no Mac directory, an amd64 image ended in `Exec format error`, Ctrl-C ended
the ssh and left the container running, and no Docker client could connect.

The same measurement found something worse: **a new guest could stop answering by itself.** Three
did. One had its kernel console attached, and logged a jump to address 0, page tables and RSS
counters with impossible values, and then a hard lockup on one CPU after another. macOS was holding
about 1.3 GB of that VM compressed. An independent investigation reports the same symptoms on an
M3 Pro (<https://github.com/onexay/msl/issues/42>): under host memory pressure, guests with 4 KiB
pages crashed in 8 runs of 8, and guests with 16 KiB pages survived 2 of 2.

## Decision

**D1. Both hosts get a native client and a Linux guest.** macOS keeps Virtualization.framework
(`delonix-provider-vz`). Windows uses a dedicated WSL2 distribution (`delonix-provider-wsl`), through
`wsl.exe`. Neither ports the engine.

**D2. A new macOS guest runs a 16 KiB-page kernel, and amd64 images run through QEMU.** The first
`start` installs Debian's `linux-image-arm64-16k` before anything else, restarts the guest on it and
removes every other kernel, so no later update can bring 4 KiB pages back. Rosetta is left out: it
is reported not to run on such a kernel, and a guest that stays up matters more than faster
emulation. Guests that already exist are not changed; re-creating one is the way to move it.

**D3. The guest's listening TCP ports are published on the host's loopback**, by a thread of the
supervisor over one ssh connection. Never on another address, whatever the guest bound. A port the
host already uses is reported by `machine ports`, not silently dropped.

**D4. `--share-home` is opt-in.** It shares the home directory, writable, at the same path. Docker
Desktop does this by default; ADR-0111 chose read-only shares, because what the guest can write every
container in it can be given.

**D5. `--docker-api` is opt-in**, and serves the engine's Docker API on a socket in the machine's
own directory.

**D6. `machine set`** changes CPUs, memory, amd64 and the Docker API of an existing guest, on its next
start.

## What was measured

On the hardware above, with a guest created from nothing by this client: arm64 and amd64 containers,
exit codes, `-it`, Ctrl-C, `-v` with an absolute and a relative path, `localhost:18080`,
`localhost:80`, a port withdrawn with its container, and `docker version`, `ps`, `run -d`, `logs`,
`exec` and `rm`. The published-port checks ran nginx with `--security-opt seccomp=unconfined`,
because the v0.2.1 engine's filter refuses `sendfile` on arm64.

Two defects older than this work were found and fixed:

- A share whose path was long got a tag over the 36 bytes the framework accepts, and the guest could
  neither boot nor, being stopped, have the share removed.
- After `rm` and `init` under one name, the client looked for the guest at the deleted one's address.
  A guest up in 2.5 s took 40 s to be found; it now takes about 7 s from `start` to ready.

## What this does not claim

- **That 16 KiB pages fix the lockup here.** No kernel error was seen with them, over short runs and
  without memory pressure, which was not provoked on a machine in use. The evidence is the report
  cited above.
- **Software that assumes 4 KiB pages** may fail in the guest. Only the images named here were run.
- **Windows.** It compiles, passes clippy for x86-64 and ARM64 and is tested against a fake
  `wsl.exe`. The Docker API is not served there: it needs a named pipe.
- **`docker run` in the foreground.** The engine's Docker API had no `attach` when this was
  accepted. It has one since, in the engine and not in this client.
- **UDP ports, starting at login and Intel Macs.**

## Consequences

- The first `start` costs one more download and one restart. Measured once, 4 min 21 s in total, most
  of it package downloads.
- The guest's kernel is Debian's general one rather than its smaller cloud one.
- A new job, `host-client`, compiles and tests the client on macOS and Windows runners. It boots no
  guest, and it has not run yet.
