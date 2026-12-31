# Delonix on Windows

> **Measured on one real Windows**, x86-64 with WSL 3.0.5 (2026-12-27): creating,
> stopping, starting and deleting a machine, containers and their exit codes, limits,
> volumes, a shared Windows directory and a port on `localhost`. On ARM64 only the
> refusal without WSL was measured, because that host had none.
>
> **A network of your own needs v0.3.0 or newer.** The WSL kernel has no nftables
> `bridge` family, and v0.2.1 refuses to attach a container there.

Delonix is a Linux-kernel engine, so what runs on Windows is a host-native client that
drives a Linux guest (ADR-0036, ADR-0148). The guest is a WSL2 distribution of its own,
named `delonix-<name>`: Windows already owns the hypervisor and the kernel, and your
other distributions are not touched.

## Requirements

- Windows with WSL2 installed. `wsl --install --no-distribution` installs it.
- A WSL kernel of 6.5 or newer, which the engine's overlay mount needs (ADR-0037).
  `wsl --update` brings the current one.

## Install

In PowerShell, without an administrator:

```powershell
irm https://github.com/ngolacloud/delonix/releases/latest/download/install.ps1 | iex
```

It verifies the release's signature, installs `delonix.exe` in
`%LOCALAPPDATA%\Programs\delonix` and adds that directory to your PATH. To pass an
option, run the script as a block:

```powershell
& ([scriptblock]::Create((irm https://github.com/ngolacloud/delonix/releases/latest/download/install.ps1))) -Uninstall
```

`-Version v0.3.0` installs a named release. `-Uninstall` removes the client and keeps the
guests; `delonix machine rm` deletes those, and has to run before it.

`delonix.exe` carries no Authenticode signature. The installer checks the release's own
one; a copy downloaded with a browser instead may be stopped by SmartScreen.

To upgrade later, `delonix system upgrade` replaces the client and the engine in every
running guest; [the macOS page](macos.md#upgrading) describes it, and it is the same command
here. **It has not been run on a real Windows yet**: it compiles for x86-64 and ARM64.

Check the host first. It changes nothing:

```bash
delonix machine doctor
```

## First run

```bash
delonix machine init
```

It downloads a pinned Ubuntu WSL image, verifies it against a SHA-256 embedded in the
source, imports it as a new distribution and installs the engine inside it. Then:

```bash
delonix container run --rm alpine echo hello
```

## What differs from macOS

- **Directories.** WSL already mounts the Windows drives. `-v C:\src:/src` is translated
  to `/mnt/c/src`.
- **Ports.** WSL forwards `localhost` itself, so the client publishes nothing.
- **CPUs and memory** belong to WSL and are set in `.wslconfig`, for all distributions.
- **amd64 on an ARM Windows** runs through QEMU, as on macOS.
- **The Docker API is not served.** It would need a named pipe, which is not built.
