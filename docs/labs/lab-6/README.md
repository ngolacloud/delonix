# Lab 6 — Your own VM image, with a Vmfile

> **Identifier:** `lab-6` · **Level:** advanced · **Journey:** first contact

## Concrete objective

Build a **custom-tailored qcow2 image** from a `Vmfile` (the older spelling `VMfile` is still accepted) — just as you build a
container image — and boot a VM **from it**:
`vm image init` (scaffold) → `vm image build` (bakes the base with libguestfs) →
`vm image ls` → `vm create --disk`. The proof is functional — it reads from
`vm image ls -o json` and `vm ls -o json`, not a loose exit code.

## Prerequisite knowledge

Lab 5 (microVM: lifecycle) and some notion of container images (a `Dockerfile`
is the parallel of the `Vmfile`).

## Tested version and environment

**Not yet re-measured on `0.2.1`.** The run on 2026-12-03 (`delonix 0.2.1`, commit `1bc8da9d`, Zorin OS 18.1, kernel 7.0, rootless, isolated state root) stopped in `prepare.sh` at the kernel-image check below: the host's running kernel image was installed at `0600`. Until it passes again, the last validated run is the one on the `delonix-runtime` 5.1.1 line (2026-10-24: `init → build → create → Running+IP → destroy`, `EXIT=0`).

## Minimum resources

**libguestfs-tools** on the host (`virt-customize`). The build downloads the
base `FROM ubuntu:24.04` (a few hundred MiB) and produces a sparse qcow2; the
per-VM overlay is small. Expect **minutes** on the first run.

## Required privileges and access

No `sudo` for this host's rootless path. The build uses libguestfs in
user mode.

## Estimated duration

~3–10 minutes on the first run (dominated by the base download and
`virt-customize`); booting the VM takes seconds.

## Requirements this lab checks first

- **`virt-customize`** (libguestfs) on the `PATH`.
- **The running kernel's image readable by your user.** libguestfs builds its
  appliance from the host's kernel, and Debian/Ubuntu install
  `/boot/vmlinuz-*` readable by root only — every kernel update brings the new
  one back at `0600`. `prepare.sh` refuses to start with the exact remedy
  instead of letting the build die later with `supermin exited with error
  status 1`. The remedy (`sudo chmod 0644 /boot/vmlinuz-$(uname -r)`, or
  `install.sh --with-image-build`) lowers a host security boundary: any local
  user can then read the kernel image.

## Correction this lab brought

The `vm image init` scaffold and its "Next:" hint used to print
`vm create dev --disk-image …`, a flag that does not exist; the real flag is
**`--disk`**. Fixed in the binary; the harness always used `--disk`.

## Preparation files

No external files. The harness generates the build context (scaffold `Vmfile`) and
a lab-only SSH key. Everything lives in this folder:

| File | Phase |
|---|---|
| `prepare.sh` | ensures binary + libguestfs + lab key; `vm image init`; points `SSHKEY` at the lab key; destroys leftovers |
| `run.sh`     | shows the `Vmfile` → `vm image build` → `vm image ls` → `vm create --disk` → waits for Running+IP |
| `verify.sh`  | asserts: image in the store, VM boots from the image, teardown with no orphans, image survives destroy |
| `cleanup.sh` | `vm destroy` + `vm image rm` + removes context and key (idempotent) |
| `lab.sh`     | orchestrator `prepare → run → verify → cleanup` |

## How to run

```bash
# with delonix on the PATH (normal install):
bash docs/labs/lab-6/lab.sh

# pointing at a specific binary (e.g. a local build):
DELONIX=/path/to/delonix bash docs/labs/lab-6/lab.sh
```

> Note: `verify` destroys the VM at step C (it is the teardown assertion), but
> the **built image stays in the store**. Run `./lab.sh --no-clean` to keep
> it and boot another VM from it.

## Steps (what `run.sh` does) and why

1. Shows the scaffold `Vmfile` — `FROM ubuntu:24.04`, `SIZE 20G`, offline `RUN`s,
   `USER`/`SSHKEY`, `VCPUS`/`MEMORY`. Builds **as is**.
2. `vm image build -t my-base:1.0 .` — bakes the base with libguestfs. The scaffold's
   `RUN`s are **offline**; only the `FROM` base is downloaded. (A `RUN` with
   `apt-get install` needs `--network`.)
3. `vm image ls` — your image has entered the VM image store.
4. `vm create lab6vm --disk my-base:1.0` — a per-VM overlay from **your**
   image.
5. Waits for `Running` with IPv4 (cloud-init/DHCP takes time) — read from `vm ls -o json`.

## Checkpoints / success assertions (what `verify.sh` requires)

- **A** — the `my-base:1.0` image appears in `vm image ls -o json` (the build
  produced the disk).
- **B** — the VM boots `Running` with IPv4 **from your image** (retry;
  distinguishes "never Running" from "Running without IP").
- **C** — `vm destroy` removes the VM and **leaves no orphans** (`describe vm` no longer
  resolves), and the **image survives** the destroy (the overlay was per-VM).

## Cleanup

`cleanup.sh` runs `vm destroy` on the VM (if it exists), `vm image rm` on the
built image, and removes the build context and the lab key. It does **not**
touch the VM images of other labs.

## Lesson learned

Building a VM image is like building a container image: a `Vmfile` with a
`FROM`, a `SIZE`, `RUN`s and a `USER`, and a `build` that bakes it. The image is a
complete bootable disk that lives in the store and serves as a base for as many VMs as you want
— each `vm create --disk` from it takes its own overlay.

## Next lab

**Lab 7 — Kubernetes without Docker** (a local cluster whose node runtime is
Delonix).
