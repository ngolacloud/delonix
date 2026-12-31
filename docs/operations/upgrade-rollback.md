# Runbook — upgrading and rolling back the Delonix engine

> **Scope:** replacing the engine binary (`delonix`) on a node with LIVE load,
> and rolling back, without losing containers or state. The behaviour described here is **measured**, not claimed —
> the executable proof is `scripts/e2e_upgrade_rollback.sh` (17 assertions,
> green on 2026-11-02). What is still unproven is stated in [Limits](#limits).

## The mental model: daemonless

Delonix has no central daemon. A `delonix run -d` leaves a **supervisor**
process alive, launched from the binary **of that instant**, and every
subsequent CLI invocation talks to it via state on disk and control sockets.
Direct consequences for an upgrade:

- A running supervisor keeps running the code it was **born** with, even after
  the binary on disk changes. The new file is a new inode; the old process
  stays attached to the old inode, still mapped into memory.
- There is no "restart the daemon" to upgrade. What changes is (1) the binary
  on disk and (2) the CLI that from then on manages the old containers.

## The command

`delonix system upgrade` performs everything below: it verifies the release, swaps
`delonix` and the servers installed beside it by rename, checks the new version on this
node, restarts the network control plane, and puts the old files back if the check fails.

```sh
delonix system upgrade --check      # what would change
delonix system upgrade              # the newest release; --to v0.4.0 for a given one
delonix system upgrade --rollback   # back to the version it replaced
```

- "Works" means: it starts and says the version asked for, it lists at least as many
  containers and VMs as the old one did, and `system doctor --strict` passes if it
  passed before.
- The replaced files stay in `.delonix-previous`, beside the installed ones. Only the last
  upgrade can be undone. v0.3.0 and older do not have this command: after going to one of
  them, copy the files of `.delonix-previous` back by hand.
- It asks for `sudo` only for the file operations, when the directory needs it. Do not run
  the whole command with `sudo` on a rootless node: it would look at root's containers and
  not at yours.
- `delonix-cri` is replaced and its service is **not** restarted without `--restart-cri`.
  A server that still runs the old version is named at the end, with its pid.
- With no internet, `--from-dir` takes a directory with the release's files, and verifies
  them the same way.
- It changes no package and no host setting. A release that needs a new one says so in its
  notes, and `install.sh` applies it.

The rest of this page is what it does, by hand.

## Upgrade procedure (with live load)

**Golden rule: replace the binary by an atomic RENAME, never by `cp` on top.**
Measured: a `cp` on top of an ELF mapped by a live supervisor fails with
**`ETXTBSY` (Text file busy)** — the kernel refuses to rewrite an executable in
use. A rename swaps the name for a new inode and does not touch the old inode,
so it never hits `ETXTBSY` and live supervisors survive.

Package managers do this on their own: `dpkg`, `rpm` and `install(1)` install
via rename. The trap is only a **manual** upgrade with `cp`/`cat >`.

**Upgrade all five binaries together, to the same version.** A release ships
`delonix`, `delonix-cri`, `delonix-mcp`, `delonix-mgmt` and `delonix-node-api`, and
`delonix serve cri|api|node-api` and `delonix mcp` `exec` the sibling binary with the
expected version: a server of another release **refuses to start** ("this
delonix-cri is version X but delonix is Y — install the delonix-cri of the same
release next to delonix", `check_version` in `crates/adapters/delonix-host/src/dispatch.rs`).
Swap each one by rename, as below, and roll them back together too.
`install.sh` warns when it finds a sibling binary of a different version on the
`PATH`.

```sh
# 1. Put the new binary NEXT TO the current one, on the SAME filesystem
#    (rename is only atomic within a filesystem).
install -m 0755 delonix-new /usr/local/bin/.delonix.new     # or cp to a .tmp alongside

# 2. Swap atomically. Live containers are NOT touched.
mv -f /usr/local/bin/.delonix.new /usr/local/bin/delonix

#    Repeat 1-2 for delonix-cri, delonix-mcp, delonix-mgmt and delonix-node-api.

# 3. From here on, every CLI invocation is the new version. Confirm and reconcile.
delonix --version
delonix ps                 # containers born under the old version are still Up
```

What survives the swap, measured:

| Fact | Result |
|---|---|
| Live `-d` container | stays `Up`, **same id** (not recreated) |
| `exec`/`logs` via the new CLI over an old container | work |
| `stop` → `start` via the new CLI | reconciles; the writable layer (state) persists |
| Previously created networks | survive |

### The network control plane, and the CRI

Two long-lived processes are not supervisors and need one more step:

- **The rootless network control plane** (`delonix netns control`) keeps the
  old code — DNS, DHCP, the VIP prober, the control verbs — until it restarts.
  Commands that reach the network warn once (`the network control plane still
  runs the binary that was replaced`). `delonix net netns up` restarts it inside
  the surviving pin: the namespaces, every veth and the nft ruleset stay where
  they are, so **no workload loses its network**.

  ```sh
  delonix net netns up       # restarts an outdated control plane in place
  ```

- **`delonix-cri`** as a systemd unit is a separate binary: `install.sh` only
  replaces it with `--with-cri`, and nothing restarts the unit. On a kubelet
  node, upgrade it explicitly and restart it:

  ```sh
  sudo systemctl restart delonix-cri
  ```

## Rollback

Symmetric: rename the old binary back. The supervisors remain the same
processes (they never died), so the binary rollback is instant and the old CLI
resumes management with intact state.

```sh
mv -f /usr/local/bin/delonix.v-previous /usr/local/bin/delonix
# ...and the same for each sibling server binary, so all five match again
delonix --version
delonix ps                 # everything still Up, state preserved
```

Always keep the previous version of each binary alongside before an upgrade:

```sh
for b in delonix delonix-cri delonix-mcp delonix-mgmt delonix-node-api; do
  [ -e /usr/local/bin/$b ] && cp -a /usr/local/bin/$b /usr/local/bin/$b.v-previous
done
```

## Validating on a node before trusting it

```sh
# Mechanism (one version only): survival + management + reconciliation + rollback.
scripts/e2e_upgrade_rollback.sh

# CROSS-version compatibility (when there is an earlier tag):
scripts/e2e_upgrade_rollback.sh --old /path/to/delonix-vN
```

The on-disk state format between versions is covered, separately, by
`scripts/e2e_state_upgrade.sh`.

## Limits

What is **proven** (mechanism): replacing the binary by rename with live load,
container survival, management by the new binary, reconciliation via
stop/start, and rollback.

What **remains** to be proven, and should not be claimed until then:

- **Code compatibility across different versions** — the new binary READING
  state/sockets written by an old version. The harness already accepts `--old
  <previous-tag>` and starts measuring this with nothing else needed; what is
  missing is a compiled earlier tag to point at.
- **Hot-patching a live supervisor** — does NOT exist. A supervisor runs the
  code it was born with until it is recreated. A security fix in the
  supervision path only reaches an existing container when it is recreated
  (stop + start recreates the process from the current binary). Plan a
  critical node's upgrade as "rename the binary (containers survive) +
  phased recreation of whichever need the new supervisor code".
- **Rollback mid-`apply`** — a `kind:` apply that fails partway has no
  transactional rollback today. Until
  it exists, treat a failed `apply` as state to reconcile manually, not to
  undo.
