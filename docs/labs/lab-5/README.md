# Lab 5 — A real microVM

> **Identifier:** `lab-5` · **Level:** intermediate · **Journey:** first contact

## Concrete objective

Prove the **complete lifecycle** of a microVM with the same CLI as
containers: create from a local image, reach `Running` with an IP, take
a **system checkpoint** (memory + disk) with the VM **running**, roll
back with `restore`, and tear down with `vm destroy` **leaving no orphans**. The proof
is functional — it reads from `vm ls -o json`, not a loose exit code.

## Prerequisite knowledge

Linux terminal and a notion of VMs. Labs 1–4 (containers) help but are not
required.

## Tested version and environment

`delonix 0.2.1` built from `develop` at `1bc8da9d` plus this documentation change (help text only), Zorin OS 18.1, kernel 7.0, cgroup v2 with `cpu memory pids` delegated to `user@.service`, rootless, in an isolated state root (`DELONIX_ROOT` and `DELONIX_NET_RUNTIME_DIR`), on a host under load (load average between 20 and 35, from other builds). Validated on **2026-12-03**, libvirt 10.0: `create → Running+IP → snapshot while running → restore → destroy` (`EXIT=0`), with no domain left in `qemu:///system` or `qemu:///session`. Run without `--backend libvirt` on a host with Cloud Hypervisor, step 3 is refused — which is why the lab pins libvirt (see below).

## Minimum resources

A **local cloud-init VM image**. The harness picks one from
`vm image ls -o json` (the small `delonix-vm-base:*` first, then
`delonix-vm-k8s:*`) so it downloads nothing; if there is none it stops and
prints the command to get one:

```bash
delonix vm image pull ghcr.io/angolardevops/delonix-vm-base:ubuntu-24.04   # ~575 MiB
```

The per-VM overlay is around 350 MiB. libvirt with `/dev/kvm`.

## Required privileges and access

No `sudo` for this host's rootless libvirt path.

## Estimated duration

~10–20 seconds with the image cached (dominated by boot and DHCP).

## Documentation correction this lab brought

The old Lab 5 text had **two errors** that the live test exposed and that are
now fixed here:

- teardown is **`vm destroy <name>`**, not `delonix delete vms <name>` (the
  latter errors with `DX-4000 no such resource kind 'vms'`);
- a snapshot of a **stopped** VM does **not** fail — it is **disk-only** (supported). What
  `vm stop` *undefines* is the **running domain**; disk, record, and snapshots
  persist.

## Preparation files

No external files. The harness lives in this folder:

| File | Phase |
|---|---|
| `prepare.sh` | ensures binary + local VM image; destroys leftovers |
| `run.sh`     | `create` → waits for Running+IP → `snapshot create` (while running) → `restore` |
| `verify.sh`  | asserts the lifecycle and teardown with no orphans |
| `cleanup.sh` | idempotent `vm destroy` (verify already destroys it at step D) |
| `lab.sh`     | orchestrator `prepare → run → verify → cleanup` |

## How to run

```bash
# with delonix on the PATH (normal install):
bash docs/labs/lab-5/lab.sh

# pointing at a specific binary (e.g. a local build):
DELONIX=/path/to/delonix bash docs/labs/lab-5/lab.sh
```

> Note: `verify` destroys the VM at step D (it is the teardown assertion). To
> explore the VM (`vm console`/`vm ssh`), run only `prepare.sh` + `run.sh` and stop
> before `verify`.

## Steps (what `run.sh` does) and why

1. `vm create lab5vm --disk <image> --backend libvirt` — a per-VM overlay from
   the local image. **Pinned to libvirt** because step 3 needs a checkpoint of a
   *running* VM: libvirt captures memory and disk live, while Cloud Hypervisor —
   which auto-detection prefers when it can boot the image — only snapshots a
   stopped VM and refuses with a message that says so.
2. Waits for `Running` with IPv4 (cloud-init/DHCP takes time) — read from `vm ls -o json`.
3. `vm snapshot create lab5vm clean` **with the VM running** → checkpoint of
   **memory + disk**.
4. `vm snapshot restore lab5vm clean` — rolls back to the checkpoint.

## Checkpoints / success assertions (what `verify.sh` requires)

- **A** — the VM is **`Running`** with a valid **IPv4** (retry; distinguishes "never
  Running" from "Running without IP").
- **B** — the `clean` snapshot appears in `vm snapshot ls` (live checkpoint).
- **C** — after `restore`, the VM returns to `Running` with an IP.
- **D** — `vm destroy` removes everything and **leaves no orphans**: `describe vm` no longer
  resolves (`DX-4501`) and the VM drops out of `vm ls`. Fails loudly if anything is left
  behind.

## Cleanup

`cleanup.sh` runs `vm destroy` on the VM if it still exists (idempotent — `verify` already
destroys it at step D). It does **not** remove the local VM images (other labs
reuse them).

## Lesson learned

A microVM has the same lifecycle as a container, through the same CLI, with one
significant difference: a snapshot taken while the VM is running is a **system checkpoint**
(memory + disk), not just the disk. And the correct teardown — `vm destroy` — takes
disk, snapshots, and record in one go, leaving no orphans.

## Next lab

**Lab 6 — Your own VM image, with a VMfile** (build a custom-tailored
qcow2).
