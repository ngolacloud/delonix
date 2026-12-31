# Delonix on macOS

Delonix is a Linux-kernel engine. Namespaces, cgroups v2, nftables and
`pivot_root` have no equivalent on XNU, so there is nothing to port — the
decision and its reasoning are ADR-0036. What runs on macOS is a **host-native
client** that boots a real Linux guest on Apple's Virtualization.framework and
forwards engine commands into it. `podman machine`, Colima and Lima all take
this shape, because it is the only one there is.

The consequence, stated plainly so nothing surprises you later:

> **`delonix container run` on macOS runs the container in the guest, not on
> macOS.** stdout, stderr and the exit code are the guest command's, passed back
> unchanged — so a script reads the same on both platforms — but the kernel
> doing the work is the guest's.

## Requirements

| | |
|---|---|
| macOS | 13 or later (measured on 15.5) |
| Hardware | Apple Silicon (measured on M4). Intel Macs are untested — see "Not yet measured" |
| Xcode | **not** required; the Command Line Tools SDK carries Virtualization.framework |
| Disk | ~3 GiB for the cached base image, plus whatever you give the guest |
| Guest kernel | 6.5+, with 16 KiB pages (Debian 13 / 6.12 — see below) |

## Install

```bash
curl -fsSL https://github.com/ngolacloud/delonix/releases/latest/download/install.sh | bash
```

It installs one signed file, `/usr/local/bin/delonix`, and asks for your password to
write there. `… | bash -s -- --user` installs it in `~/.local/bin` instead, without
root. It verifies the release's signature first and refuses an Intel Mac.
`--uninstall` removes the client and keeps the guests; delete those before it with
`delonix machine rm`. From a source checkout, `make build && make install` does the same.

Check the host before anything else. It changes nothing:

```bash
delonix machine doctor
```

Every row must read `ok`. `kern.hv_support: 0` means this Mac cannot virtualise
at all and nothing below will work.

## First run

```bash
delonix machine init
```

That one command fetches and verifies the pinned base image, creates the guest's
disk and key, boots it, moves it to a kernel with 16 KiB pages (one restart), and
installs the engine inside it at the version this client is. It prints what it is waiting for while it waits. Then:

```bash
delonix container run --rm alpine echo hello
```

No `machine exec`, no prefix: any command that is not `delonix machine …` is
forwarded into the guest.

Sizing defaults to half the host's CPUs and a quarter of its RAM, at least
2 vCPU / 2 GiB. Override it:

```bash
delonix machine init --cpus 4 --memory 8G --disk 100G
```

## Day to day

```bash
delonix machine ls                 # every guest on this host
delonix machine status             # one guest in detail, including its engine version
delonix machine stop               # asks the guest to shut down cleanly
delonix machine stop --force       # cuts the power
delonix machine start
delonix machine ssh                # a shell in the guest
delonix machine console -f         # the guest's serial console
delonix machine rm --force
```

`stop` without `--force` asks the guest to power down and waits for it. If it is
still shutting down when the wait runs out, the command says so and **keeps the
machine's record** — the record is the only thing that says what is still
exiting. Run `--force` if you do not want to wait.

More than one guest is fine; `--name` selects it and `default` is implied.

## Upgrading

```bash
delonix system upgrade --check     # what would change, changing nothing
delonix system upgrade
delonix system upgrade --rollback  # back to the version it replaced
```

An installation here is two things, the client on the Mac and the engine in each guest,
and `delonix version` is answered by the guest. This command takes both to the same
version; running `install.sh` again replaces only the client.

- Every **running** guest is upgraded. `--machine NAME` limits it to some, and
  `--client-only` to none. A stopped one is left as it is and named: start it and run the
  command again.
- Containers keep running. The guest's Docker API restarts, which drops its clients for a
  moment.
- The version is checked after it is installed. One that does not work is taken back, in
  the client and in the guest. A guest that failed does not undo the others: run the
  command again and only what is left is done.
- It upgrades the `delonix` you ran, wherever it is. It asks for your password when that
  is `/usr/local/bin`.
- A guest already running is held by the old client until `machine stop` and
  `machine start`.

## Ports, directories, amd64 and Docker clients

**Ports.** What a container publishes with `-p` answers on this Mac's `localhost`, ports
under 1024 included, and stops answering when the container goes. It is always loopback
only. `delonix machine ports` lists what is published and what could not be, and why.
TCP only.

**Directories.** Share one with `machine mount add HOST:GUEST[:rw]`, or your whole home at
creation with `machine init --share-home`. Shared at the same path, `-v` and relative paths
mean the same here as in the guest. `--share-home` is writable, so any container in the
guest can be given any file you can write.

**Limits.** `-m`, `--cpus` and a manifest's `resources` are enforced by the guest's kernel, out
of the guest's own CPUs and memory. A container that asks for none gets the engine's default
ceilings, as on Linux.

**amd64 images** run through QEMU, which the guest installs on its first start:

```bash
delonix container run --rm --platform linux/amd64 amd64/alpine uname -m
```

Rosetta is not used: it is reported not to run on a kernel with 16 KiB pages (ADR-0148).
`--amd64 off` leaves QEMU out.

**Docker clients.** `machine init --docker-api`, or `machine set --docker-api true` and a
restart, serves the engine's Docker API on a socket; `machine status` prints the
`DOCKER_HOST` to export. `docker run` (with `-d`, `-i`, `-t` and `--rm`), `attach`, `ps`,
`logs`, `exec` and `rm` were measured. `docker run` in the foreground needs an engine newer than
v0.2.1 in the guest. `docker compose up` (5.8.1) fails: the API does not serve networks yet.

`delonix machine set` also changes `--cpus` and `--memory`. It applies on the next start.

**VMs.** On an M3 or later with macOS 15 or later, `delonix vm` works in the guest, with
Cloud Hypervisor. `machine doctor` says whether this Mac can. A VM takes its memory from the
guest, and 2 GiB of that stay reserved for the guest itself, so give the machine enough:

```bash
delonix machine set --memory 8G    # applies on the next start
delonix vm create v1 --disk debian-13-genericcloud-arm64.qcow2 --ssh-key @key.pub --wait
```

A machine created before this has no `/dev/kvm` until it is stopped and started with the new
client, and no Cloud Hypervisor until the installer runs in it again:

```bash
delonix machine stop && delonix machine start
delonix machine ssh
curl -fsSL https://github.com/ngolacloud/delonix/releases/latest/download/install.sh | bash -s -- --user --low-ports --no-performance
```

## The entitlement, and why signing matters

Virtualization.framework refuses any process without the
`com.apple.security.virtualization` entitlement. Measured on macOS 15.5 / M4:
unsigned, the guest configuration is refused at validation with `VZErrorDomain
Code=2` naming the entitlement; with an **ad-hoc** signature carrying it, the
same configuration validates and the machine starts.

So an **ad-hoc signature is enough** — no Apple Developer account, no
provisioning profile, no notarisation. The published client is already
signed, and `make install` signs the one you build.

What `make install` does here, since it differs from Linux: it installs exactly
two binaries — `delonix` (the client, under the name you type) and
`delonix-machine` beside it — into `~/.local/bin`, and writes the usual
`~/.config/delonix/env.sh`. The ad-hoc signature is embedded in the Mach-O, so
it survives the copy; `delonix machine doctor` from the installed path confirms
it. It installs **no shell completions and no man pages**, and that is deliberate
rather than missing: the client owns `machine …` and forwards everything else
into the guest, so asking it for `completion` would ask the GUEST's engine and
install that CLI's completions under this binary's name.
If you build by hand, or copy the binary somewhere, sign it again — a signature
does not survive the binary being rewritten:

```bash
printf '%s' '<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>com.apple.security.virtualization</key><true/></dict></plist>' > /tmp/dlx.plist
```

```bash
codesign --force --sign - --entitlements /tmp/dlx.plist "$(command -v delonix)"
```

`delonix machine start` checks for the entitlement **before** it spawns anything
and prints that exact command when it is missing, rather than letting a detached
process fail into a log file.

## How it is put together

- **`crates/providers/delonix-provider-vz`** — the hypervisor driver. A
  PROVIDER with **no** workspace dependency — deliberately not even
  `delonix-model`: it speaks its own failure vocabulary and the composition root
  classifies it (ADR-0043 D4) — with the
  `objc2`/`objc2-virtualization` bindings in a `cfg(target_os = "macos")`
  dependency table, so a Linux build never resolves them and every engine crate
  stays dependency-clean.
- **`bins/delonix-machine`** — the host client, installed as `delonix`. It owns
  `machine …` and forwards everything else.
- **The guest** is a pinned, dated Debian 13 `genericcloud` **arm64 raw** image.
  Raw because Virtualization.framework attaches nothing else, and macOS ships no
  `qemu-img` to convert a qcow2. It is verified against a SHA-512 **embedded in
  the source**, not fetched beside the download: a checksum that arrives with
  the bytes proves transfer, one that arrives with the code proves origin.

  Debian **13**, not 12, for a measured reason. The engine mounts a container's
  overlay through the new mount API with overlayfs's incremental `lowerdir+`
  (ADR-0037), which landed in **Linux 6.5**. Debian 12 ships 6.1, and a
  container there dies with `failed to prepare the rootfs: EINVAL` while the
  kernel logs `overlayfs: unrecognized mount option "lowerdir+="` — a message
  that names neither the kernel nor the option. `machine init` refuses a
  guest below 6.5 by name, and `machine start` warns about one that already
  exists.
- **The guest's kernel** is Debian's `linux-image-arm64-16k`, and the only one left
  installed. The image's own uses 4 KiB pages, and on an M5 Pro such guests stopped
  answering: one logged corrupted kernel memory and hard lockups while macOS was
  compressing the VM's memory. A guest created by an older client keeps its old kernel;
  `machine rm` and `machine init` replace it, and **delete its containers, images and
  volumes**. The evidence, and what it does not prove, is in ADR-0148.
- **The guest's disk** is attached with the cached mode. Left to Virtualization.framework,
  first boots failed under host load with ext4 errors, on 4 KiB and on 16 KiB kernels
  (ADR-0148, addendum). A guest created by an older client gets the cached mode on its next
  start; nothing has to be re-created.
- **The engine inside** is the published `delonix-aarch64-linux` build, installed
  by the release's own `install.sh`, which verifies its own signatures. The
  guest's engine is pinned to the client's version: a client talking to a
  different engine is how a capability appears to exist on one side and not the
  other.
- **State** lives under the same root a rootless Linux install uses —
  `$DELONIX_ROOT`, default `~/.local/share/delonix` — one guest per directory
  under `machines/`, with the base image cached once in `machine-images/`.

### Reaching the guest

The guest sits on the host's shared NAT, so its address is **leased, not
configured**. macOS records those leases in `/var/db/dhcpd_leases`, keyed by
hardware address — which is why each machine's MAC is generated once at `init`
and persisted, instead of randomised per boot.

One trap worth knowing if you ever read that file yourself: it does **not**
zero-pad. A guest whose MAC is `52:54:00:12:34:56` is recorded as
`52:54:0:12:34:56`, so a literal string comparison finds nothing and the symptom
is "the guest booted and the host says it has no address".

### The supervisor process

On Linux a VM backend shells out to a VMM binary. On macOS the hypervisor **is a
framework**, held in-process, so the guest's lifetime is a process's lifetime.
`machine start` therefore spawns a detached supervisor (`delonix machine __vmm`,
hidden) in its own session, which holds the guest and exits when it powers down.
This is the role the Cloud Hypervisor VMM process already plays on Linux, and it
is why `Ctrl-C` in the terminal that ran `start` does not take the guest with it.

## When something goes wrong

The guest's **serial console** is the only thing that explains a guest that
boots and never answers:

```bash
delonix machine console --name default
```

What you get there, measured on the pinned Debian 13 guest: the **first** boot
shows the guest's own login prompt (`Debian GNU/Linux 13 default hvc0`), because
that image puts a getty on the virtio console by itself. The **kernel** log
appears from the **second** boot onward — the `console=hvc0` the seed adds is
applied by `update-grub`, which necessarily runs after the kernel it configures
has already booted. Measured across one stop/start: 128 bytes, then 27 kB with
76 kernel and systemd lines.

`vmm.log` next to it is the supervisor's own output, which is a different thing:
the console is the guest talking, `vmm.log` is the host refusing. `machine start`
quotes the tail of `vmm.log` when the supervisor dies before the guest comes up,
rather than waiting out the full timeout and reporting nothing.

Exit codes are the engine's own classes, so a script reads the same numbers here
as on Linux: `3` not running, `4` does not exist, `5` conflict, `69` this host
cannot, `77` permission denied (a refusal by the node's runtime policy is one
case of it, `DX-7802`).

## What a Mac cannot check about itself

`make ci` here covers only what this platform builds — `delonix-machine` and
`delonix-provider-vz` — because the engine crates do not link on macOS at all.
Two consequences, both of which have already bitten:

- **The tests in `bins/delonix` never run here.** That includes
  `tests/architecture.rs`, which asserts that `ARCHITECTURE.md` and `AGENTS.md`
  name every crate on disk and state the real crate count. Adding a crate on a
  Mac therefore passes locally and fails on Linux CI. If you add one, update
  both documents and the counts in the same change.
- **The site in `docs/` cannot be regenerated here.** `docs/gen.py` embeds the
  **real** `--help` of `target/release/delonix`, which on macOS is this client
  and not the engine — it fails closed rather than writing wrong pages, which is
  the right behaviour and still leaves you unable to regenerate. Editing a
  markdown file that feeds the site means its generated page has to be produced
  where a Linux engine binary exists. Which files those are is not a list worth
  copying here — it would go stale; `docs/gen.py`'s own `md_page`/`c4_page`
  calls are the authority.

## Not yet measured

Named rather than implied, because an untested claim is worth nothing:

- **CI.** Nothing here is validated on a GitHub-hosted macOS runner; whether one
  can run a third-party VM at all is an open question. This path is measured on
  real hardware and not in CI.
- **Intel Macs.** Only Apple Silicon was exercised. The framework exists on
  x86_64 macOS 11+, but that host needs an x86_64 guest and that was not tried.
- **Windows.** Built and never run on a real one: see `docs/windows.md`.
- **Networking parity.** A container in the guest is reached through published
  ports on `localhost`. There is no host↔guest dataplane giving a
  container a routable address on the Mac's own LAN.
- **VMs on an M1, an M2, or macOS 14 and older.** `delonix vm …` needs a
  `/dev/kvm` in the guest, and Virtualization.framework gives one from an M3 and
  macOS 15 on. `delonix machine doctor` says which case this Mac is.
