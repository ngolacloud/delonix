# ADR-0111: A host directory reaches the macOS guest through virtiofs, and the guest mounts it itself

- **Status:** **Accepted** (2026-12-04, by the owner), with both open questions
  answered as recommended: **P1+P2 land together** (P1 alone cannot serve a machine
  that already exists) and **read-only is the default**, read-write opt-in per mount.
  **P1+P2 are built and merged** (#1152, squash `0ba40ef3`), measured on real
  hardware; the preconditions were measured before any code (see *Measurements*), and
  *What the build found* corrects one claim in the Decision below. **P3 (Rosetta) is
  not decided here** and needs its own ADR.
- **Date:** 2026-12-03 (accepted 2026-12-04)
- **Deciders:** Walter Angolar (owner)
- **Relates to:**
  - ADR-0036, and its three *Decision update* sections. Phase 2 is built: this extends
    it with a device, it does not revisit the launcher decision.
  - `docs/macos.md`, which declares the two gaps this does **not** close (no
    LAN-routable container address, no nested `delonix vm` without `/dev/kvm`).

## Context

`delonix machine` boots a Linux guest on Virtualization.framework and forwards engine
commands into it. Today nothing of the host's filesystem reaches the guest: a container
that needs source code, a dataset or a build tree has no path to it, so the Mac user
copies files in over `ssh` or rebuilds an image for every edit. On Linux the same
workload is a `-v /host/path:/in/container` away.

Virtualization.framework answers this with virtiofs:
`VZVirtioFileSystemDeviceConfiguration`, a tag, and a share that is one directory or
several. The guest then mounts the tag like any filesystem.

**Nothing of it exists in the tree today** — zero occurrences of `virtiofs`,
`FileSystemDevice`, `DirectoryShare`, `SharedDirectory` or `Rosetta` across
`crates/providers/delonix-provider-vz` and `bins/delonix-machine`.

## Measurements

Taken on this hardware on 2026-12-03, before any design, because two of them could
have ended the question:

| question | answer | how |
|---|---|---|
| does the guest kernel know virtiofs? | **yes**, built in | `nodev virtiofs` in `/proc/filesystems`; `modinfo virtiofs` is empty, which is what builtin looks like |
| is the API available on this Mac? | **yes** | macOS **15.5** (`sw_vers`), against an API that wants 12.0+ |
| does the binding expose the types? | **yes**, behind cargo features | `objc2-virtualization` 0.3.2: `VZVirtioFileSystemDeviceConfiguration`, `VZSharedDirectory`, `VZSingleDirectoryShare`, `VZMultipleDirectoryShare`, `VZDirectoryShare`, `VZDirectorySharingDeviceConfiguration` |
| is there a tag rule to invent? | **no** | the framework ships `validateTag_error`, and `VZMultipleDirectoryShare` ships `validateName_error` and `canonicalizedNameFromName` |

The last row decides a design point on its own: tag and share-name rules are the
framework's to enforce. A hand-written validator here would be a second opinion that
diverges the first time Apple changes one.

## Decision

1. **A mount is persisted state, not a boot-time argument.** It lives in the machine's
   `Config` as a `mounts` field with `#[serde(default)]`, so records written before this
   stay valid. This is not a style choice: *state needed to RECONSTRUCT the resource must
   be persisted, not merely used at creation* is a rule this repository has paid for five
   separate times (`-v` not persisted, `-p` on a custom network, extra networks,
   `Container.pod`, a published port's bind address). A mount that exists only for the
   boot that declared it is the sixth.

2. **The provider attaches whatever the spec carries, and validates nothing of its own.**
   `GuestSpec` gains the mounts; `boot_blocking` builds one
   `VZVirtioFileSystemDeviceConfiguration` per mount and calls
   `validateTag_error` before use, surfacing the framework's own refusal.

3. **The guest mounts itself, through a systemd mount unit written when the mount is
   declared** — not through the cloud-init seed, and not by the client mounting on every
   start. The reason is measured rather than aesthetic: the seed is attached **only on
   first boot** (re-attaching it would re-run one-time provisioning, which is why
   `GuestSpec.seed` is an `Option`), so a seed-based design can only ever serve a machine
   being created. **The second half of this item — "a unit also means the client does no
   guest-side work after setup" — is wrong, and the build is what showed it; see *What the
   build found*.** On the hardware this was written on, the `default` machine had been up
   **14h33** with two containers serving; an answer that requires recreating it to gain a
   mount is the wrong answer. A unit also means the client does no guest-side work after
   setup, unlike a mount-on-start loop.

4. **A read-only share is the default**, and read-write is opt-in per mount
   (`:rw`). A host directory handed to a guest is handed to every container in it;
   defaulting to writable would make the safe case the one you have to remember.

## What this does NOT decide

- **Rosetta** (`VZLinuxRosettaDirectoryShare`) is a different capability that happens to
  use the same device class — x86-64 binaries inside an arm64 guest. It is named here only
  so the next reader does not think this slice covered it.
- **`machine mount add`/`rm` on a running guest.** Hot attachment is not something
  `VZVirtualMachineConfiguration` supports after `initWithConfiguration`, so a declared
  mount takes effect on the next `machine start`. Saying otherwise would promise a
  hot-plug the framework does not have.
- **The two gaps `docs/macos.md` declares.** A shared directory does not give a container
  a LAN-routable address, and does not make nested `delonix vm` possible.

## Consequences

- A new cargo feature set on `objc2-virtualization`, which is already a dependency: no new
  crate, no new supply-chain surface.
- The client gains guest-side setup it did not have for mounts, in the one place
  (`provision.rs`) that already does guest-side work over `ssh`.
- `machine status` gains a line per mount. A mount that is declared and not mounted in the
  guest must READ as that, never as absent: the same distinction `Usage { bytes, unreadable }`
  makes for a directory nobody could measure.

## Recommended slicing

**P1** — `Config.mounts`, `GuestSpec` carrying them, the provider attaching and validating,
`machine init --mount <host>:<guest>[:ro|:rw]` (repeatable), the unit written at provision
time, and `machine status` showing them. **P2** — `machine mount add|ls|rm` for a machine
that already exists, writing the unit over `ssh`, taking effect on the next start.
**P3** — Rosetta, as its own decision.

P1 alone is useless on the hardware this was written for, because the `default` machine
already exists. So P1 and P2 land together or the feature does not ship.

## What the build found (2026-12-03)

P1 and P2 were built and measured the same day the decision was written. Three of the
four findings are things this ADR could not have known, and the first one contradicts it.

**1. `init --mount` had nobody to write the unit, so the client DOES guest-side work on
every start.** The Decision says a unit "means the client does no guest-side work after
setup". That is false for a mount declared at `init`: the mount is persisted *before the
guest exists*, so there is no earlier moment at which a unit could have been written.
Measured on the first throwaway guest — the devices were attached and nothing was mounted:

```
/sys/fs/virtiofs/4/tag = dlx-srv-ro     dmesg: virtiofs virtio4: virtio_fs_setup_dax: ...
/sys/fs/virtiofs/5/tag = dlx-srv-rw     findmnt | grep virtiofs  ->  (empty)
```

So the units are written on every `start`, batched into ONE guest call. The cost is one
`ssh` per start instead of none; the gain is that `init --mount` works at all, and that a
unit deleted inside the guest is repaired rather than silently absent.

**2. `enable --now` cannot work in `mount add`, and must be used in `start`.** The
virtiofs device exists only after a boot that attaches it, and
`VZVirtualMachineConfiguration` takes no device after `initWithConfiguration:` — which
this ADR already said, without drawing the consequence. So `add` leaves the unit
`enabled` and `inactive` and says it takes effect on the next start; `start` uses `--now`,
because there the device is present.

**3. The unit NAME is asked of systemd, for the same reason the tag is asked of the
framework.** `systemd-escape --suffix=mount --path` is the authority on how a path becomes
a unit name; its rules are not a one-liner, and a copy here would diverge the first time
systemd revised one.

**4. Read-only is enforced at two layers, and they give different messages.** Without the
unit's `ro` option the refusal comes from the host-side `readOnly:` flag
(`Operation not permitted`); with it, from the guest kernel
(`Read-only file system`). Both were measured separately, so a future change that drops
one still leaves the other.

### What the validation could and could not prove here

The cycle was measured on a throwaway guest created from scratch with two `init`-time
mounts and removed afterwards: after a restart both were mounted by the code with the
right options, a host file read byte-for-byte in the guest, a `touch` on the read-only
share refused, a guest write visible on the host, `mount add` on a running guest, all
three mounted after the next restart, and `mount rm` leaving the host directory intact.

What a macOS host cannot prove is the rest of the workspace: it does not compile here, so
Linux CI is the judge for it. The verification gap that cost a red CI round is worth
recording, because the command that closes it DOES run here — the first attempt checked
only the host target, and so never compiled the crate's own
`cfg(not(target_os = "macos"))` code:

```
cargo clippy -p delonix-provider-vz -p delonix-machine --all-targets \
  --target x86_64-unknown-linux-gnu
```

`cargo test --target` is the part that genuinely does not work: it fails at the linker,
because there is no Linux linker on a Mac. Compiling the other target is verifiable;
running it is not.
