# Delonixfile and VMfile

**Before you read:** [Clone, build and test](build-and-test.md) (a binary and an isolated state root) and [OCI images, content-addressed storage and overlayfs](cloud-native-primer.md#44-oci-images-content-addressed-storage-and-overlayfs) in the Cloud native primer.

Delonix has two build files, and they look alike on purpose: anyone who has written a Dockerfile
can read both. What they build is different.

- A **Delonixfile** builds an **OCI container image** (layers of a filesystem). It is a Dockerfile
  grammar with a few Delonix instructions on top, built by `delonix build`.
- A **VMfile** builds a **bootable qcow2 disk** for a VM. It borrows the Dockerfile *shape*, but the
  mechanism is `qemu-img` + `virt-customize` on a whole disk, built by `delonix vm image build`.

This page describes what the parsers in this repository actually accept — not what Docker accepts.
Every rule below points at the code that enforces it. After it you can write both files, predict
what each parser accepts or refuses, and find where to change a grammar.

> Examples marked *parse-checked* were run against a binary built from this tree, with
> `DELONIX_ROOT`, `DELONIX_NET_RUNTIME_DIR` and `TMPDIR` pointed at a scratch directory, up to the
> point where the build would start pulling images or downloading base disks. Full builds were
> **not executed in this review** (they need registry/network access and, for VMs, libguestfs and
> several GB of RAM and disk).

---

## Part 1 — Delonixfile

### Where the code lives

| Concern | File | Symbol |
|---|---|---|
| Grammar (parser) | `crates/adapters/delonix-oci/src/build.rs` | `parse_dockerfile_with_args`, `parse_run_flags`, `parse_secret_mount`, `resolve_target_stage` |
| Build orchestration | `bins/delonix/src/cmd/build.rs` | `run`, `build_from_spec`, `build_one_stage`, `default_build_file` |
| Image commit | `crates/adapters/delonix-oci/src/build.rs` | `ImageStore::commit_flat_rootfs` (rootless), `commit_upper` + `build_image` (root) |
| Project templates | `bins/delonix/templates/<name>/Dockerfile` | rendered by `delonix init` / `stack init`; built by `compose up` from the template's `compose.yaml` |

### File lookup

`delonix build [CONTEXT]` without `-f` calls `default_build_file` (`cmd/build.rs`): it uses
`<context>/Delonixfile` if it exists, otherwise `<context>/Dockerfile`. **The grammar is the same
for both names** — the Delonix instructions below are accepted in a file called `Dockerfile` too.
`Delonixfile` is just the name that is discovered first. `-t/--tag` is required.

```bash
delonix build -t myapp:dev .                 # Delonixfile, else Dockerfile
delonix build -t myapp:dev -f build/Other .  # explicit file
```

### Instructions the parser accepts

`parse_dockerfile_with_args` is **fail-closed**: an instruction it does not know is an error with
the line number, and any instruction except `ARG` before the first `FROM` is an error. Lines ending
in `\` are joined; lines starting with `#` are comments. Instruction names are case-insensitive.

| Instruction | What happens | Notes |
|---|---|---|
| `ARG NAME[=default]` | Declares a build variable; `${NAME}`/`$NAME` is substituted in every later line | Allowed before `FROM` (to parameterize it). `--build-arg NAME=VALUE` overrides only a declared `ARG`. Simplification: args live in **one** scope for the whole file, not per stage. No `${NAME:-default}` forms (`substitute_vars`). |
| `FROM <image> [AS <name>]` | Opens a stage | A later stage may also say `FROM <earlier-stage>` (see multi-stage). |
| `RUN <shell>` | Runs in a working container via `exec` | Only `--mount=type=secret,...`/`--mount=type=cache,...` are accepted as a flag (below). |
| `COPY [--from=<stage>] [--chmod=<octal>] [--chown=<user>[:<group>]] [--link] <src> <dst>` | Writes into the stage's rootfs on disk | Confined to the context/rootfs (`safe_join`, `confine_to`): `..`, absolute escapes and symlinks that leave the base are refused. |
| `ADD` | **Same as `COPY`** | No URL download, no automatic archive extraction. |
| `ENV K=V [K2="v 2" …]` or `ENV K V` | Affects later `RUN`s; final stage's `ENV` goes into the image config | Values are expanded against earlier `ENV`s (`expand_env_value`). |
| `WORKDIR <dir>` | Working dir of later `RUN`s; final value goes into the image config | |
| `USER <name\|uid[:gid]>` | Recorded in the image config | Empty → inherits the base image's. |
| `CMD`, `ENTRYPOINT` | Recorded in the image config | Exec (JSON) and shell forms. |
| `HEALTHCHECK [opts] CMD <cmd>` / `HEALTHCHECK NONE` | The part after `CMD` is stored as the image's health command | The options (`--interval`, `--timeout`, `--start-period`, `--start-interval`, `--retries`) are recorded too. `NONE` turns off the base's. Used by `delonix container healthcheck <id>` and by compose's `depends_on: condition: service_healthy`. |
| `LABEL`, `EXPOSE`, `VOLUME`, `STOPSIGNAL` | Recorded in the image config, over what the base declares | `stop` sends the image's `STOPSIGNAL` unless the run gave `--stop-signal`. A `VOLUME` creates no volume by itself. |
| `MAINTAINER`, `SHELL`, `ONBUILD` | **Ignored, with a warning** | |

**Delonix extensions** (parsed into `Dockerfile` fields in the same file):

| Instruction | Parsed into | Effect in this tree |
|---|---|---|
| `SCAN fail-on=<sev>` | `scan_fail_on` (default `high` if no `fail-on=`) | **Parsed but not enforced by `delonix build`** — no caller reads the field. Gate images explicitly with `delonix image scan --fail-on <sev> <image>`. |
| `CPUS <n>` | `cpus` | Written to the image config (non-standard `Cpus` key); inherited from the base if absent. No run-time consumer was found in this review. |
| `MEMORY <n>` | `memory` | Same as `CPUS` (`Memory` key). |
| `SECURITY <opt>...` | `security` | Same as `CPUS` (`Security` key). |

Treat `CPUS`/`MEMORY`/`SECURITY` as *recorded intent*; set real limits at run time
(`container run -m/--cpus`, or `resources` in a manifest). If you wire them up, update this table.

Parser behaviour worth knowing (read in the code, not a design promise):

- `COPY a b c /dst/` copies **every** source. A multi-source `COPY` whose destination does not end
  in `/` is refused (`DX-1407`) rather than dropping the middle sources silently.
- `COPY`/`ADD` read `--from=`, `--chmod=`, `--chown=` and `--link` as **leading** flags. `--chmod`
  (base 8) and `--chown` apply to what the copy writes, and a `--chown` name resolves in the
  **target** rootfs, not on the builder's host. `--link` is accepted as a no-op. A `--…` token
  after the first path is a path, not a flag; any other leading flag (`--parents`, `--exclude=`)
  is refused with an error naming it.
- `RUN --network=…`, `RUN --security=…` and any other `RUN --<flag>` are refused.

### Multi-stage, `COPY --from` and `--target`

Each stage (the final one included) gets its **own working container and rootfs**
(`build_one_stage`). The working container (`sleep infinity` over the stage's rootfs) is created
by `ensure_container` through the same `WorkloadRuntime` that `container run` and `start` use
(`container::with_host_workload`), so a build cannot drift from a container's spawn specification. Intermediate stages stay on disk until the whole build ends, so:

- `COPY --from=<name-or-index> <src> <dst>` reads straight out of that stage's rootfs
  (`resolve_copy_source`, `copy_into_rootfs`).
- `FROM <earlier-stage>` clones that stage's rootfs with `cp -a --reflink=auto`
  (`clone_rootfs`) — `cp -a` so symlinks such as `/bin -> usr/bin` stay symlinks.
- `--target <name-or-index>` (`resolve_target_stage`) stops at that stage and packages it; later
  stages are not built. An unknown name is refused and the error lists the stages that exist.
  With `--target` on an intermediate stage, `CMD`/`ENTRYPOINT`/`USER`/`ENV`/`WORKDIR`/`HEALTHCHECK`
  come from **that** stage, not from the file's final stage.

Two root-mode (overlay) restrictions, both refused up front with a clear message: the final stage
cannot be `FROM <earlier-stage>` (the OCI commit needs a real base image for lineage), and
`--target` on an intermediate stage is refused. Rootless has neither restriction.

### Build secrets

```bash
delonix build -t app:dev --secret id=npmrc,src=$HOME/.npmrc .
```

```dockerfile
RUN --mount=type=secret,id=npmrc,target=/root/.npmrc npm ci
```

- `--secret id=<name>,src=<path>` is repeatable; a malformed entry or a missing `src` file is a hard
  error (`parse_build_secrets`).
- In the file: `--mount=type=secret,id=<name>[,target=<path>][,required=true|false]`. `target`
  defaults to `/run/secrets/<id>`; `required` defaults to `false` (a missing optional secret is
  skipped, like Docker).
- The secret is bind-mounted live (`mount_run_secrets`) inside the working container's mount
  namespace only for that one `RUN`, then unmounted — the host-side view of the rootfs that the
  commit and the layer cache read never contains it. The secret material is also not hashed into
  the cache key.

### Cache mounts

```dockerfile
RUN --mount=type=cache,target=/root/.cache/pip pip install -r requirements.txt
```

- `--mount=type=cache,target=<path>[,id=<name>]`. `target` is required; `id` defaults to `target`
  itself (Docker's own rule), so two `RUN`s that mount the same `target` without naming an `id`
  share the same persistent directory.
- Unlike a secret, this directory is **read-write** and **persists across builds** (and across
  different Dockerfiles): it lives at `<DELONIX_ROOT>/build-cache/mounts/<sha256(id)>` — hashed,
  never the raw `id`/`target` string, since an omitted `id` defaults to an arbitrary
  Dockerfile-controlled path (`cache_mount_dir`). No GC/TTL yet, same honestly-stated gap as the
  layer cache below.
- A layer-cache **hit** on the instruction skips the `RUN` entirely, so it never touches the cache
  mount's directory either — only a miss does (`mount_run_caches`).
- `sharing=`/`ro` (Docker's own extra fields) are **refused**, not silently accepted-and-ignored:
  there is no cross-process locking between concurrent `delonix build`s sharing a cache id yet, and
  every cache mount here is read-write.
- `type=ssh` and `type=bind` are still **refused** (`parse_mount_flag`) — not yet implemented.

### `--platform` and binfmt

`--platform linux/<arch>` (`parse_platform`: only `linux/` is accepted) resolves the base image
for that architecture and stamps the arch into the result. **Running** a foreign-arch `RUN` needs
the host's own `binfmt_misc` + `qemu-user-static` registration, which Delonix does not manage.
`build_from_spec` checks `/proc/sys/fs/binfmt_misc/qemu-<arch>` before building and refuses with
the interpreter name if it is missing or disabled.

### Rootless vs root, and the layer cache

| | Rootless (normal path) | Root |
|---|---|---|
| Tree of a stage | a stack of read-only layers, one per step, seen through an overlay | one overlay, mounted on the host |
| Commit | `commit_flat_rootfs_from_tar` — one squashed layer on top of the base's layers | `commit_upper` (tar of the upperdir) + `build_image` |
| Layer cache | **yes** | **never** |

Rootless, a stage is a stack of read-only directories: the base image's extracted layers, then one
directory per `RUN`/`COPY` that ran ([ADR-0122](../adr/0122-build-cache-records-what-a-step-changed.md),
phase 2). Each such step runs on an overlay of the stack with an empty upper, so the upper holds
only what the step wrote, removals included (overlayfs's whiteouts and opaque directories), and
becomes the next layer. A `RUN` gets a work container of its own, whose init mounts the overlay; a
`COPY` runs in a child that mounts it in a mount namespace of its own (`__ovlrun`). The cache
(`<DELONIX_ROOT>/build-cache/<hash>/diff`, `--no-cache` to bypass) is a rolling hash chain, one link
per instruction: the upper of a step that ran is renamed into it, and a hit puts the entry on the
stack, so nothing is copied on either side. `ENV`/`USER`/`WORKDIR` fold into the chain without an
entry. A `COPY` link hashes the **bytes** being copied, so a changed file invalidates everything
after it. The overlays are mounted `volatile` and nothing is synced when one goes away (measured:
12.9 s for 2.6 GB of writes otherwise). Entries unused for 7 days go with `system prune`
(`--build-cache` for all of them). The packaging still reads the whole stack once, to write the
image's one squashed layer.

Because every `RUN` executes in a real container, the host prerequisites of
[Preparing your environment](environment.md) (user namespaces, subuid/subgid, AppArmor on
Ubuntu) apply to builds too.

### Worked example: a template

`delonix init -t <template> [DIR]` (or `delonix stack init --template <template>`) renders
`bins/delonix/templates/<template>/`, replacing `__NAME__`, `__PORT__` and
`__TEMPLATE_VERSION__` (the `version=` default in `template.meta`, or `-v/--template-version`).
In an empty directory it writes the full project; in a non-empty one it only adds the build/CI glue
(Dockerfile, compose.yaml, CI files). The templates ship no Delonixfile: a `Dockerfile` is read by
the same grammar, and the stack comes up from `compose.yaml` with either engine. Generated in a scratch directory from `httpd` (*run*):

```bash
$ delonix init -t httpd web
using -t httpd → app new -t httpd --name web -d web
  created: web/.dockerignore
  ...
  created: web/Dockerfile
  ...
  created: web/compose.yaml
  ...
application 'web' registered on this node → /…/web
```

```dockerfile
# Apache httpd 2.4: static site + reverse-proxy-ready, HTTPS on.
# The image compose.yaml builds — `delonix compose up` and `docker compose up
# -d --build` alike; on its own: `docker build -t web:dev .`
FROM httpd:2.4-alpine
COPY conf/delonix.conf /usr/local/apache2/conf/extra/delonix.conf
RUN sed -i -e 's/^Listen 80$/Listen 8080/' ... && httpd -t && ...
COPY public /usr/local/apache2/htdocs
EXPOSE 8080 8443
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 CMD wget -qO- http://127.0.0.1:8080/healthz || exit 1
CMD ["httpd-foreground"]
```

The generated `compose.yaml` resolves with `delonix compose config` (*run*). `--up` would run
`delonix compose up` (which builds the Dockerfile) and wait for health — not executed here.

A multi-stage file using most of the grammar, *parse-checked* (the `--target nosuch` error proves
the file parsed and lists its stages, before any pull):

```dockerfile
ARG GO_VERSION=1.23
FROM golang:${GO_VERSION}-alpine AS builder
WORKDIR /src
COPY go.mod ./
RUN --mount=type=secret,id=netrc,target=/root/.netrc go mod download
COPY . .
RUN CGO_ENABLED=0 go build -o /out/app ./cmd/app

FROM alpine:3.20
COPY --from=builder /out/app /usr/local/bin/app
USER 65534
HEALTHCHECK CMD wget -qO- http://127.0.0.1:8080/healthz || exit 1
CMD ["/usr/local/bin/app"]
```

```text
$ delonix build -t demo:dev --target nosuch .
error invalid argument: no stage named 'nosuch' in this Dockerfile — known stages: builder
$ delonix build -t d -f Dockerfile.ssh .          # RUN --mount=type=ssh,...
error invalid argument: RUN --mount=type=ssh: only type=secret and type=cache are supported (ssh/bind not yet)
$ delonix build -t d --platform windows/amd64 .
error invalid argument: --platform 'windows/amd64': only 'linux/<arch>' is supported (this engine does not run another OS)
```

### The repository's own `Delonixfile` is not built by `delonix`

The `Delonixfile` at the repository root packages the `delonix` CLI into a container image. It is
built with **Docker or Podman** (`docker build -f Delonixfile …`, or `make image`), not with
`delonix build`. It only uses `type=cache` mounts (parsed) and the `# syntax=` directive (a
comment to this parser, since any line starting with `#` is one) — but building it with
`delonix build` has never been tried: it compiles this entire Rust workspace inside the working
container, which is a different order of magnitude from the templates below and outside the scope
this feature was validated against. Do not use it as an example of the Delonix grammar; use the
templates.

---

## Part 2 — VMfile

### Where the code lives

| Concern | File | Symbol |
|---|---|---|
| Grammar, scaffold, builder | `bins/delonix/src/cmd/vmfile.rs` | `parse`, `find_vmfile`, `classify_base`, `resolve_base`, `stage_ops`, `build`, `measure_and_check`, `finalize`, `scaffold` |
| `SLIM`/`INSTALL`/`REMOVE`/`AUTOSTART`/`BUDGET` | `bins/delonix/src/cmd/vmfile_slim.rs` | `parse_slim`, `slim_ops`, `install_op`, `remove_ops`, `autostart_ops`, `AUTOSTART_PLUMBING`, `footprint_op`, `check_budget` |
| CLI entry, golden recipe | `bins/delonix/src/cmd/vmimage.rs` | `VmImageCmd::Build`, `VmImageStore`, `VmImage`, `customize_args`, `tool_failure_hint` |
| Declarative build | `bins/delonix/src/cmd/vm.rs` | `VmBuildSpec` (`spec.build` of `kind: VirtualMachine`) |

### Scaffold

```bash
delonix vm image init [NAME] [-d DIR] [--force]
```

Writes `Vmfile` and `cloud-init/user-data.yaml` (*run* in a scratch directory). Over an existing
recipe it refuses, and `--force` overwrites that recipe under the spelling it already has. The scaffold is
meant to be a working recipe, and the `parseia_o_scaffold_que_escrevemos` test keeps it parseable.
The "Next:" hint it prints is `vm image build -t <name>:1.0 <dir>` then `vm create dev --disk <name>:1.0`
See the `CLOUDINIT` note below about the
file name of the scaffold's `user-data.yaml`.

### Building

```bash
delonix vm image build [-f vm.yaml|VMfile] [-t <tag>] [--target <image>] [--network] [--no-compress] [CONTEXT]
```

Which recipe runs is
decided like `docker build` decides between files: an explicit `-f` wins (a `.yaml`/`.yml` is read
as a `vm.yaml`, anything else as a `VMfile`); with no `-f`, a `vm.yaml` in the context beats a
`Vmfile` or `VMfile`, which beats the built-in golden recipe (see [Building microVMs](microvm-setup.md)). The
golden-recipe flags (`--k8s-version`, `--extra-package`, `--extra-run`, `--offline`, `--no-k8s`,
`--cri-bin`, `--delonix-bin`) are **refused** with a `vm.yaml` or a `VMfile`, and `--network` is
refused without one of them.

### `vm.yaml`: the compose-style front end

A `VMfile` is to a VM image what a `Dockerfile` is to a container image. A `vm.yaml` is what a
`compose.yaml` is to it: it names the images of a folder and carries the parameters that make the
qcow2 complete — `size`, `packages.install`, `users`, `services`, `files`, `env`, `cloud_init`,
`run`, what to **remove** (`remove.packages/paths/users/services`, applied after everything else so
it can prune what a package or a `run:` pulled in) and `cleanup` (package cache, logs, history,
`/tmp`, `machine-id`).

It is a front end only (`cmd/vmspec.rs`). Each image compiles to a builder that already exists —
a synthesised `VMfile` (`profile: custom`, the default), the golden recipe (`profile: rootless|k8s`)
or an existing file (`build.file`) — so there is no second build engine. Rules worth knowing:

- **Strict**: an unknown key is an error, and so is a field the chosen route cannot honour (a
  `hostname:` with `profile: k8s` is refused by name, not ignored).
- **`${TAG}` / `${VAR:-default}`** are expanded on the parsed values (a `${TAG}` in a comment is not
  evaluated). `-t` is the tag of the result **and** `${TAG}`.
- **Relative paths are relative to the `vm.yaml`'s own folder**, whatever the context says.
- **`packages` needs `network: true`**: a build that reaches the internet gives a different image on
  a different day, so it is opt-in and the refusal says so.
- `remove.paths` must be absolute, without `..`, and never a top-level system directory.
- **A small image** ([ADR-0103](../adr/0103-vmfile-kernel-initrd-direct-boot.md)): `slim`,
  `autostart`, `budget`, `kernel`, `initrd` and `boot` are the Vmfile's `SLIM`, `AUTOSTART`,
  `BUDGET`, `KERNEL`, `INITRD` and `BOOT` (see [Declaring a small image](#declaring-a-small-image)).
  They mean the same **by construction**: each field is written as its instruction's argument and
  read by that instruction's own parser (`cmd/vmspec_small.rs`), so a refusal reads the same in
  both, and every value must be one word, so a YAML value cannot carry a second flag. The kernel
  goes in after `packages` (so `run:` sees it), the initrd right after it. `kernel.package` needs
  `network: true`; `kernel.file` (relative to the `vm.yaml`'s folder, confined to it) does not,
  and implies `boot: {mode: direct}`. A unit in `autostart.units` and in `services.disable` or
  `remove.services` is refused. `cleanup:` still owns the identity reset. A route that does not
  compile to a Vmfile (`build:`, `appliance:`, `profile: rootless|k8s`) refuses these fields by
  name.

  ```yaml
  images:
    samba:
      distro: debian
      release: trixie
      network: true
      slim: {docs: false, recommends: false, locales: [pt, en]}
      packages: {install: [samba]}
      kernel: {package: linux-image-cloud-amd64, purge_others: true}  # or: {file: ./bzImage}
      initrd: {modules: [virtio_pci, virtio_blk, virtio_scsi, ext4]}
      remove: {services: [nmbd, samba-ad-dc]}
      autostart: {only: true, units: [smbd, ssh, systemd-timesyncd, fstrim.timer]}
      budget: 1G
      boot: {mode: direct, cmdline: "console=ttyS0 quiet", purge_bootloader: true}
  ```
- **From scratch** ([ADR-0110](../adr/0110-vmfile-root-filesystem-from-scratch.md)): `bootstrap:`
  is the Vmfile's `FROM scratch` + `BOOTSTRAP` (see [Building from scratch](#building-from-scratch-from-scratch--bootstrap)).
  - `distro` + `release` still name the release. `bootstrap:` changes how the image is made:
    from packages into an empty disk, not from that release's cloud image.
  - It is `true`, or `{include: [pkg, …]}` for packages added to the floor in the same
    transaction. `false` is the same as leaving the field out.
  - It means the same by construction, like the small-image fields: it is written as
    `BOOTSTRAP <distro>:<release> --include=…` and read by `vmfile_bootstrap::parse_bootstrap`.
  - The checks are the Vmfile's own (`vmfile::check_scratch`), with the same words: `size`, a
    `kernel` and `boot: {mode: direct}` are required, and only a release with a proven boot is
    accepted.
  - It needs `network: true` (or `--network`).
  - It is refused beside `from:`, and by name on `build:`, `appliance:` and
    `profile: rootless|k8s`.

  ```yaml
  images:
    samba:
      distro: debian
      release: trixie
      network: true
      size: 4G
      slim: {docs: false, recommends: false, locales: [pt, en]}
      bootstrap: {include: [samba]}            # or: bootstrap: true
      kernel: {package: linux-image-cloud-amd64}
      initrd: {modules: [virtio_pci, virtio_blk, virtio_scsi, ext4]}
      boot: {mode: direct}
  ```

**Appliances** (`appliance:`). Some images cannot be described as edits to a cloud image: the
vendor's installer has to run (Proxmox from its ISO, OpenStack pulling ~20 GiB of containers).
For those the recipe names a **builder**, not a path: `appliance: {builder: proxmox, args: [pve,
"9.2-1"]}` runs `scripts/appliances/build-proxmox.sh` (found in the `vm.yaml`'s folder or any
folder above it) with an isolated `OUT_DIR` next to the image store, takes the one `*.qcow2` it
leaves (a `.raw.qcow2` is ignored), and registers it with `image vm import` semantics —
`--appliance` unless `cloud_init: true`. Because the name is validated (`[a-z0-9-]`) and resolved
inside `scripts/appliances/`, a `vm.yaml` cannot make the host run a file of its choosing; `args`
and `env` are validated too (no leading `-`, no `PATH`/`LD_*`/`BASH_ENV`…). The fields a builder
decides itself (`packages`, `users`, `hostname`, `network`, `profile`…) are refused by name.

**Run contract** (`contract:`, ADR-0145 D2). Any route may declare what the image is and how it is
run: `product` (required, `[a-z0-9-]`), `version`, `title`, `ports` (`web=443/tcp,api=55000/tcp`,
the first one is the URL), `ready` (`https:web:/`, `http:web:/login` or `tcp:api`, naming a
declared tcp port), `ready_timeout` (`900s`), `login` (ADR-0146's
`user=<name>;password=file:|generated:|build-default:…`), `management` (`dhcp` or
`static:<address>/<prefix>`) and `min_disk` (`40G`). Each key is checked when the recipe is read,
and a bad one is refused with its name and value. The build records the contract on the image.
`vm image push` writes it as `io.delonix.appliance.<key>` annotations (`ready-timeout`,
`min-disk`), `vm image pull` reads them back, and `vm image describe` shows them under
`Appliance:`. On a pull, a key that does not parse is dropped and the rest is kept. Without a valid
`product`, nothing is kept: an image with no `io.delonix.appliance.*` key is not an appliance. The
key is `contract:` and not `appliance.run:`, because `appliance:` already names the builder and
`run:` holds the build's commands. A key is written to a recipe only together with the run that
measured it (ADR-0145 D3).

  ```yaml
  images:
    glpi:
      tag: "glpi-11.0.9"
      build: {file: Vmfile}
      contract:
        product: glpi
        version: "11.0.9"
        ports: web=80/tcp
        ready: "http:web:/"
        management: dhcp
  ```

The per-distro folders under `images/` (`images/ubuntu/` first) each carry a `vm.yaml`, the
cloud-init file, the artefacts and a README.

### Instructions

`parse` is fail-closed: an unknown instruction is an error naming the supported set. Only `FROM`
may come first. `\` continuations are joined; a `#` starts a comment only at the start of a line
(so `RUN sed 's/#x/y/'` is not mangled).

| Instruction | Scope | Effect (`stage_ops` → `virt-customize`) |
|---|---|---|
| `FROM <ref> [AS <name>]` | opens a stage | See *What `FROM` accepts*. `as` is case-insensitive. `FROM scratch` starts from an empty disk (see *Building from scratch*). |
| `FROM --container <image> AS <name>` | opens a container stage | A container, built as `delonix build` builds a stage, that a later stage copies files out of with `COPY --from=<name>`. Needs `AS`, and is never the last stage. See *Container stages*. |
| `RUN <shell>` | step | `--run-command` inside the guest; **offline** unless `--network`. |
| `COPY <src> <dst>` | step | Copy-in from the build context; `src` confined to the context (`build::safe_join`). Exactly two arguments. |
| `COPY --from=<stage> <src> <dst>` | step | From a VM stage: `virt-copy-out` from that stage's disk to a host staging dir, then copy-in. From a container stage: copied out of its tree when that stage ended, then copy-in. The stage must be **named and declared earlier** — checked at parse time. |
| `ENV KEY=value` | step | Appends `KEY=value` to `/etc/environment` (a VM has no image config). One pair per line; the key and value are passed to a shell **unquoted**, so avoid spaces and shell metacharacters. |
| `USER <name>` | step | `useradd -m -s /bin/bash <name>` if the account does not exist. |
| `PASSWORD <user>:<password>` | step | Sets that account's password. It is baked into every copy of the image. |
| `ROOTPASSWORD <password>` | step | Sets root's password. Same caveat. |
| `SSHKEY <user> <path-or-key>` | step | Appends to `/home/<user>/.ssh/authorized_keys` (`~/` is expanded). The value must be a readable file or a key starting with `ssh-`/`ecdsa-`. The account must exist (create it with `USER` first). |
| `CLOUDINIT <path>` | step | Copies that file (context-confined) into `/etc/cloud/cloud.cfg.d/`, **keeping its file name**. cloud-init only loads files ending in `.cfg` from that directory, so name it e.g. `99-myimage.cfg` — the scaffold's `user-data.yaml` name is not picked up as written (not executed in this review; from the code path and cloud-init's documented behaviour). `vm create` still adds its own per-instance NoCloud seed on top. |
| `SIZE <n>G` | stage property | `qemu-img resize` **before** any step runs — growing after a `RUN` filled the disk would be too late, which is why it is not a step. |
| `HOSTNAME <name>` | stage property | Writes `/etc/hostname` (first op of the stage). |
| `VCPUS <n>` | image | Recorded as `default_vcpus`. |
| `MEMORY <n>` | image | Recorded as `default_memory`. |
| `HYPERVISOR <backend>` | image | Validated and canonicalized by `delonix_vm::valid_backend_name` (`ch` → `cloud-hypervisor`); recorded as `default_backend`. |
| `LABEL k=v` | image | **Parsed but not recorded** in the image metadata in this tree. |
| `SLIM --docs=off --recommends=off --locales=<l,…>` | stage property | Tells the package manager what never to install, then removes what the base already carried. Must come **before every step** of its stage (after `FROM`/`SIZE`/`HOSTNAME` is fine); once per stage. See *Declaring a small image*. |
| `INSTALL <pkg>…` | step | `apt-get install` or `dnf install`, chosen **inside the guest** by what it has (neither → the step fails). Needs `--network`, refused before any disk work otherwise. The package cache and indexes are removed at the end of a stage that installed anything. |
| `REMOVE --packages=<a,b> --paths=</x> --services=<u>` | step | Positional. Packages: `apt-get purge` + `autoremove --purge`, or `dnf remove`. Services: disabled **and masked**. Paths: `rm -rf`, with the same protected list as `vm.yaml`'s `remove.paths`. Flags may repeat. |
| `AUTOSTART [--only] <unit>…` | stage property | `systemctl enable` (fail-closed: a unit the image does not have fails the build). A name without a type is a `.service`; `.socket`/`.timer`/`.path` are accepted, other types are refused. Lines accumulate; applied **at the end of the stage**. With `--only`, every other enabled unit is disabled, except the engine's plumbing. A unit in both `AUTOSTART` and `REMOVE --services` of a stage is a parse error. |
| `KERNEL <package> [--purge-others]` | step | The kernel the image boots ([ADR-0103](../adr/0103-vmfile-kernel-initrd-direct-boot.md)). Installed like `INSTALL` (needs `--network`); its version is read from the files the package owns — a metapackage is followed to the `linux-image-<version>` it depends on — never from `uname -r`, which inside `virt-customize` is the appliance's. `--purge-others` removes every other kernel image and module package and checks the chosen one survived. Recorded in `/etc/delonix-kernel-version`. At most one per stage. |
| `KERNEL --file=<path> [--purge-others]` | step | A kernel built outside the image (a microVM kernel with virtio built in), read from the build context — confined to it like `COPY` — and checked **before any disk work**: a bzImage, or an x86-64 ELF `vmlinux` with a PVH entry note; anything else (a compressed `vmlinux.gz`, an arm64 `Image`) is refused by name. Its version is read from its own header. It is never installed in the guest and needs no `--network`. It implies `BOOT direct` (`BOOT firmware` is refused), boots with **no initrd** (`INITRD` in the same stage is refused: the drivers must be built in), and the root is named `root=PARTUUID=<gpt guid>`, which the kernel resolves on its own — `root=UUID=` needs an initrd (measured: «Cannot open root device»). So the root must be a GPT partition: LVM or MBR is refused. `--purge-others` purges every packaged kernel, since the image boots none of them. Final stage only. Such a kernel has no modules, so what it needs must be built in: virtio-blk, virtio-net, the root's filesystem, and **VFAT** — `vm create` gives a VM booted with no initrd a VFAT NoCloud seed (`seed.img`) instead of the ISO 9660 one, because microVM kernels build in VFAT far more often than `isofs` (Cloud Hypervisor's published kernel has `vfat` and no `isofs`; with an ISO seed cloud-init fell back to `DataSourceNone`). Measured with that kernel on Debian trixie: 187 ms kernel + 3.0 s userspace, on Cloud Hypervisor and libvirt. |
| `INITRD --modules=<a,b>` | step | Rebuilds the image kernel's initrd with exactly those drivers: initramfs-tools `MODULES=list`, or dracut `--no-hostonly --drivers`. Never host-only (the host is the appliance). After `KERNEL` when the stage has one; at most one per stage. List the root filesystem's module too (`ext4`, `xfs`, `btrfs`). Measured on Debian trixie's cloud kernel 6.12.118: 18.6 MiB (`MODULES=most`) → 10.7 MiB, same boot; what remains is mostly initramfs-tools' userspace (udev's `hwdb.bin` alone is 12.4 MiB uncompressed), not modules. That kernel cannot drop the initrd: `virtio_blk` is a module, and without one the kernel waits for its root forever. |
| `BOOT firmware\|direct [--purge-bootloader] [--cmdline=<…>]` | image | `firmware` (the default) boots through the bootloader inside the disk. `direct` copies the image's kernel and initrd out of the final disk into the store, beside the qcow2 (`<name>.vmlinuz`, `<name>.initrd`, each with its sha256 in `VmImage.boot`), holds the kernel packages in the guest (a kernel upgraded inside the VM would never be booted), and records the command line: `root=UUID=<uuid> ro` read from the disk, then `--cmdline` (default `console=ttyS0`; a `root=` there is refused). `vm create` and a `VirtualMachine` manifest boot them when given neither `--kernel` nor `--firmware`, after checking both sha256; `vm push` publishes the kernel and initrd as two more layers of the same artifact (`application/vnd.delonix.vmimage.v1.kernel`/`.initrd`, after the qcow2) with the boot in the annotations, after checking both sha256; `vm pull` brings them back from that one manifest and refuses an artifact whose declared boot is partial or whose layers do not match it. An image with no initrd (`KERNEL --file=`) publishes and records only the kernel, and an initrd layer its annotations do not name is refused. grub stays in the disk unless the recipe adds `--purge-bootloader` (`direct` only): grub and shim are purged (only they: what apt or rpm would take besides them is refused by name, which is what makes it safe to remove Debian's Protected `grub-efi-amd64-signed`), `/boot/grub` goes, the ESP's `fstab` line goes, and the build zeroes and deletes the ESP and BIOS boot partitions (the root keeps its number and GUID). The image then boots only directly: a `vm create --firmware` or an older client that pulls the qcow2 alone has nothing to boot. Once per file. |
| `BOOTSTRAP <distro>:<release> [--include=<pkg,…>]` | stage property | Only in a `FROM scratch` stage, before every step: fills the empty disk with the engine's floor plus `--include`, under the stage's `SLIM`. Releases accepted: `debian:trixie`, `ubuntu:24.04`, `debian:bookworm`, `ubuntu:26.04`, `fedora:44-1.7`, `rocky:9`, `rocky:10` (each booted with the floor). Needs `--network`. See *Building from scratch*. |
| `BUDGET <n>K\|M\|G` | image | Fails the build when the final root filesystem uses more than that (binary units). See *Declaring a small image*. |
| `WORKDIR <dir>` | container stage only | The working directory of the `RUN`s and `COPY`s after it, as in a Dockerfile. In a VM stage it is refused: there, `RUN cd <dir> && …`. |

There is no `CMD`/`ENTRYPOINT`: a VM boots an init. `CLOUDINIT` is the closest equivalent.

### File name

A build with no `-f` looks for `Vmfile` and `VMfile` in the context (`vmfile::find_vmfile`) — the
same format under two spellings; `vm image init` writes `Vmfile`. **Both in one directory is an
error**, not a precedence rule: on a case-sensitive filesystem they are two recipes and the build
will not guess which one the author is reading. Two names for the same file (a case-insensitive
filesystem, a hard link) are one recipe. `-f` takes any name, and `spec.build` of a
`VirtualMachine` and `build:` of a `vm.yaml` follow the same lookup when they name no file.

### Declaring a small image

A distro cloud image starts with everything its publisher thought someone might want. Removing
after the fact is the expensive way to shrink it; these directives make the image what was
**declared**, and measure it:

1. **`SLIM`** writes the package manager's own rules before anything is installed:
   - `--docs=off`: dpkg `path-exclude` for `/usr/share/{doc,man,info,groff,lintian}` (the
     `copyright` files stay), dnf `tsflags=nodocs`;
   - `--recommends=off`: apt `Install-Recommends`/`Install-Suggests "false"`, dnf
     `install_weak_deps=False`;
   - `--locales=pt,en`: dpkg excludes `/usr/share/locale/*` except those languages (and their
     regional variants), rpm `%_install_langs`.

   Then it removes the same files from what the base already carried, once.
2. **`INSTALL`** goes through those rules. **`REMOVE`** prunes what still came in.
3. **`AUTOSTART --only`** runs after every step — a package's postinst enables its own services,
   so only then is the list final — and disables (does not mask) every other enabled
   `.service`/`.socket`/`.timer`/`.path`. It keeps:
   - the units the recipe lists;
   - what those units asked for — anything in a kept unit's `.wants/` or `.requires/`
     (`sshd-keygen.service` lives in `ssh.service.wants/`);
   - `vmfile_slim::AUTOSTART_PLUMBING`: D-Bus, the network stack (networkd/resolved, ifupdown,
     NetworkManager), cloud-init, the getty templates and `qemu-guest-agent` — what the engine
     needs to configure, reach, log into and shut down the VM — plus `apparmor.service` and
     SELinux's relabel mark, so confinement is never switched off by a line that lists services.

   What it disabled is written to `/usr/share/delonix/autostart-disabled.txt` and printed by the
   build (`virt-customize` hides a command's own output, so an `echo` would never reach the log).
4. **The final image is measured.** Whenever the last stage is customized (or has a `BUDGET`),
   the same `virt-customize` run writes `/usr/share/delonix/footprint.tsv`: the root filesystem's
   used space (`du -x /`), every package's installed size as dpkg/rpm declare it, and what
   `AUTOSTART --only` disabled. The build prints the total, the five largest packages and that
   list. With `BUDGET`, a root filesystem over the
   number fails the build and names the 15 largest packages; a measurement that cannot be read
   also fails it, because an unmeasured image did not meet its budget.

5. **The kernel is recorded.** The measurement also writes the kernel the image boots and its
   initrd's size (`kernel 6.12.118+deb13-cloud-amd64, initrd 10.7 MiB` in the build log), and
   `kernel_version` in the image's metadata comes from the image itself for every Vmfile build.
   A `KERNEL --file=` kernel is the image's even though the guest does not hold it: the build
   prints `kernel <version> (KERNEL --file), no initrd`, and records that version.
6. **The final stage resets the image's identity** — `/etc/machine-id` emptied, SSH host keys
   removed — whenever it was customized, as `vm.yaml`'s `cleanup:` does (a `vm.yaml` keeps its
   own `cleanup:`, so `machine_id: false` still means false). Found on the first real build: a
   postinst of `INSTALL` had generated a machine-id, which every clone would have shared. Empty
   rather than `uninitialized`: the latter makes the clone's first boot a systemd first boot,
   which presets units and would re-enable what `AUTOSTART --only` disabled. Host keys come from
   cloud-init and the seed `vm create` attaches.

What `BUDGET` measures is the **root filesystem a VM sees**, before compression — not the qcow2
file, which `finalize` compresses afterwards, and not a separate `/boot`.

### Building from scratch (`FROM scratch` + `BOOTSTRAP`)

[ADR-0110](../adr/0110-vmfile-root-filesystem-from-scratch.md). Instead of taking a cloud image
down, a stage can start from an empty disk and receive only what is declared:

```dockerfile
FROM scratch
SIZE 4G
SLIM --docs=off --recommends=off --locales=pt,en
BOOTSTRAP debian:trixie
KERNEL linux-image-cloud-amd64
INITRD --modules=virtio_pci,virtio_blk,virtio_scsi,ext4
BOOT direct
INSTALL samba
```

**What it requires.** The parser refuses the recipe otherwise, naming what is missing:
- `FROM scratch` is the final stage.
- `BOOTSTRAP` comes before every step.
- `SIZE` is given.
- There is a `KERNEL`: a package, or `--file=`. The floor installs no kernel.
- There is a `BOOT`:
  - `BOOT direct`: the disk never gets a bootloader, and the kernel and initrd are extracted
    beside it.
  - `BOOT firmware`: the disk is laid out for a bootloader, and the stage ends with grub for
    BIOS and UEFI (see *A bootloader in a scratch image* below). The official images use it,
    so Proxmox and OpenStack, which import the qcow2 and boot it by firmware, can still
    boot them.

The build also needs `--network`, and refuses without it before any disk work.

**A bootloader in a scratch image** (`BOOT firmware`, `vmfile_kernel::bootloader_op`):
- **The disk** is GPT with three partitions:
  - a 1 MiB BIOS boot partition, for grub's core image;
  - a 64 MiB ESP, vfat, `PARTLABEL=esp`;
  - the root, ext4, found by its UUID as with `BOOT direct`.
- **The last step**, after every other one, so the kernel and the initrd are already in `/boot`:
  1. Mount the ESP on `/boot/efi`, and put it in `/etc/fstab` by `PARTLABEL` with `nofail`.
  2. Write `/etc/default/grub`: a serial and a VGA console, a one-second menu, no os-prober, and
     no BLS on rpm.
  3. Install grub: `grub-pc-bin` + `grub-efi-amd64-bin` on apt, `grub2-pc` +
     `grub2-efi-x64-modules` on rpm.
  4. Run `grub-install` for BIOS on the disk, and for UEFI `--removable`
     (`EFI/BOOT/BOOTX64.EFI`, found with no NVRAM entry).
  5. Generate `grub.cfg`, and drop the package lists the step fetched.
- **The image is recorded with no direct boot**, like the official images today. `vm create`
  boots it through firmware: SeaBIOS on libvirt, and `CLOUDHV.fd` (UEFI) on Cloud Hypervisor.
- **Cost**, measured against the same floor with `BOOT direct`: 36–68 MiB of root filesystem,
  11–14 packages, and 17–33 MiB of qcow2. `/boot` holds 31–53 MiB, because the kernel and the
  initrd stay in it.

**How it is built** (ADR-0113: `cmd/vmfile_tree.rs`, `cmd/vmfile_bootstrap.rs`):

The stage's root filesystem is built as a directory tree, one cached layer per line of the
recipe, and becomes a disk only at the end. The layers are those of the rootless
`delonix build` (ADR-0122): a cache hit stacks a directory and copies nothing. An entry stays
until `vm image build --no-cache` (Docker's rule). A build as root runs the same path without
the cache. Rootless, the user needs a subordinate id range (`/etc/subuid`, `/etc/subgid`):
the package managers hand their downloads to an account of the image.

1. The release's **container image** (`Release::container`, for example
   `docker.io/library/debian:trixie`) is the **builder**. Its first layer of our own installs
   what the bootstrap needs and the image lacks: `mmdebstrap` and `systemd` (apt), `systemd`
   (rpm). Nothing of the builder ships.
2. The bootstrap runs in a chroot of the builder, with the stage's tree mounted on
   `/mnt/delonix-target`:
   - It refuses the target unless it is empty.
   - It bootstraps the floor plus `--include` with the stage's `SLIM` rules.
     - apt family: `mmdebstrap` with `vmfile_slim::dpkg_rules`, the same list `SLIM` writes into
       a cloud image. Recommends follow `SLIM --recommends`.
     - rpm family: `dnf --installroot --use-host-config --releasever=<n>`. The builder is the
       same release, so its own repositories and keys install the target. `SLIM` becomes
       `tsflags=nodocs`, `install_weak_deps=False` and rpm's `%_install_langs`, which is also
       copied into the image for later `INSTALL`s. Fedora's presets leave `NetworkManager`,
       `systemd-resolved`, `systemd-timesyncd` and `sshd` off, so they are enabled, and
       `/etc/resolv.conf` points at resolved's stub.
   - It writes what a cloud image builder would have written: `/etc/fstab` (the root by UUID,
     `x-systemd.growfs`), `/etc/hosts`, an empty machine-id, a hostname, and cloud-init's
     `manage_etc_hosts`. The UUID is a placeholder here, because this layer is cached; each
     build writes its own over it at the end.
   - **The floor check** fails the build if any of `systemctl`, `sshd`, `cloud-init`,
     `resize2fs`, `growpart` or `update-initramfs` is missing, or the fstab root line is. On
     the rpm family `update-initramfs` is `dracut`, and the check also requires `dnf`,
     `setfiles` (the build's last SELinux relabel), `dbus-broker` and `NetworkManager`; on
     Rocky also `hostname`, which EL's cloud-init runs.
3. Every other line runs in a chroot of the tree, as one layer each: `KERNEL`, `INITRD`,
   `INSTALL`, `COPY`, `RUN`, `AUTOSTART`, and so on. They are the same operations the disk
   path hands to `virt-customize` (`vmfile::stage_op_groups`). The chroot has a pid namespace
   of its own, a fresh `/dev` with only the harmless nodes, `/proc`, the host's `/sys`, a tmpfs
   on `/run`, and the host's `resolv.conf` swapped in and back. A line is keyed by what it runs
   and, for `COPY`, by the bytes it copies. A line with a password is never keyed: it and every
   line after it run every time.
4. The tail, never cached: the identity reset and the footprint (or, when an appliance runs
   anyway, there), the build's own filesystem UUID in `/etc/fstab`, `/dev` as a bootstrapper
   run as root leaves it (apt family), and, on the rpm family, the five device nodes dracut
   could not create in a user namespace, as a cpio put in front of each initramfs.
5. **The tree becomes a disk**: a GPT disk of `SIZE` (one partition, or BIOS boot + ESP + root
   with `BOOT firmware`), its root made by `mkfs.ext4 -d` in the build's user namespace, where
   the files the tree gives to root are root's again. `debugfs` writes what an unprivileged
   namespace cannot create: the root directory's mode (`0555` on the rpm family) and the static
   device nodes.
6. Only what needs a disk or a kernel of its own runs in an appliance afterwards: grub
   (`BOOT firmware`) and the rpm family's SELinux relabel, with the identity reset and the
   footprint after them. Then the kernel and initrd extraction and `BUDGET`, as on any stage.

**The floor** (`FLOOR_PACKAGES`):
- `systemd-sysv`, `udev`, `libpam-systemd`;
- `systemd-resolved`, `netplan.io`, `systemd-timesyncd`;
- `openssh-server`, `sudo`, `cloud-init`;
- `e2fsprogs`, `cloud-guest-utils`;
- `initramfs-tools`, `zstd`;
- `apparmor`, `vim-tiny`;
- `lsb-release`: cloud-init's apt module reads the release codename from `lsb_release`, and
  without it writes `Suites: UNAVAILABLE` into the apt sources (`SLIM --recommends=off` is why a
  floor did not get it the way a cloud image does).

After mmdebstrap, the step enables `systemd-networkd` (Ubuntu 26.04's `netplan-configure.service`
no longer does), and sets `LANG=C.UTF-8` in `/etc/default/locale` and `locale: C.UTF-8` for
cloud-init, whose `locale` module otherwise failed the first boot of bookworm and Ubuntu 26.04.

Each rpm release has its own floor (`RpmFloor`): its packages, its floor check, the services
the step enables, how dnf uses the builder's repositories, and who writes `/etc/resolv.conf`.

**The Fedora floor** (`FEDORA_PACKAGES`), installed with `dnf --use-host-config`:
- `systemd`, `systemd-udev` (which carries `systemd-timesyncd` on Fedora), `dbus-broker`,
  `dbus-common`;
- `systemd-resolved`, `NetworkManager`;
- `openssh-server`, `sudo`, `cloud-init`;
- `e2fsprogs`, `cloud-utils-growpart`;
- `dracut`, `zstd`;
- `selinux-policy-targeted`, `policycoreutils`, `vim-minimal`;
- `dnf5`, `fedora-release-cloud`.

**The EL floor** (`EL_PACKAGES`), one floor for Rocky 9 and Rocky 10, installed with dnf 4, which
takes the builder's configuration for an empty install root with no flag:
- the Fedora floor's jobs with EL9's packages: `chrony` instead of `systemd-timesyncd`, no
  `systemd-resolved` (NetworkManager writes `/etc/resolv.conf`), `dnf` and `rocky-release`;
- `hostname`: EL's cloud-init sets the name with it, and Rocky 9's first boot without it failed
  cloud-init's network stage.

The ADR says why each one is there. Spike S1 explains the two Fedora surprises:
- The system bus is only a weak dependency there, so `SLIM --recommends=off` dropped it.
- The network stack had to be NetworkManager, not networkd or netplan.

**Measured.** The samba recipe built from scratch has a 381.2 MiB root filesystem, 227 packages
and a 162.6 MiB qcow2. Built from the cloud image it has 416.8 MiB, 301 packages and
183.4 MiB. Ubuntu 24.04 with only the floor and a kernel: 292.1 MiB, 200 packages, 133.1 MiB. Fedora 44
the same way (`KERNEL kernel-core`): 416.7 MiB, 213 packages, 218.1 MiB, against the Fedora 44
cloud image's 971.3 MiB and 427 packages. Rocky 9: 432.3 MiB, 229 packages, 197.3 MiB, against
the Rocky 9 cloud image's 937.7 MiB and 436 packages. Debian bookworm: 422.2 MiB, 217 packages,
144.9 MiB, against its cloud image's 677.5 MiB and 324. Ubuntu 26.04: 469.4 MiB, 205 packages,
270.7 MiB, against its cloud image's 1.86 GiB and 679. Rocky 10: 410.5 MiB, 211 packages,
193.0 MiB, against the Rocky 10.3 cloud image's 803.2 MiB and 443 packages.

`VmImage.distro` records the bootstrapped release (`debian/trixie`).

**The layers, exported** (ADR-0126 D-P1, `vm image build --layered`): a `FROM scratch` last
stage, or a last stage `FROM` a layered image, also writes its tree's layers beside the disk, in
`<store>/<name>.layers/`, for `vm image push --layered <name> <destination>`:

- **On a layered base** (`FROM <image>` whose layers are in the store, ADR-0126 D1, the owner's
  decision of 2026-12-18), the stage runs in the tree path on the base's own layers, not on a
  copy of its disk (`TreeStart::Base` in `vmfile_tree.rs`).
  - The base's layers are applied once into the bottom cache entry, keyed by their `diff_id`s.
  - At export that entry is not packed again: the base's blobs are linked from its `.layers`
    directory under the digests it was published with, and the recipe's layers follow.
  - From the base's config come the boot mode, the cmdline, the size when the stage sets no
    `SIZE`, and the release (by the distro it records). The finish replaces the base's
    filesystem UUID with the new disk's. grub's packages are not installed again, but grub is
    written on the new disk although the recipe says no `BOOT` (`final_stage_tail_with`): the
    base's `grub.cfg` names the base's UUID, and a disk that kept it never found its root.
  - It is refused when the base is a single disk, boots directly, or has a release this engine
    does not bootstrap. `FROM ubuntu:24.04` pulls the official base through `vm image pull`'s
    dispatch, so a layered base keeps its layers.
  - `vm image push --layered` to another repository on the registry the base was pulled from
    mounts the base's blobs from it (`layered_mount_source` in `vmimage.rs`: the store's
    image, pulled from the same host, that shares the most layers). Without it the base's
    bytes went over the network again on every appliance's first push.

- One gzip'd OCI layer per layer of the tree, bottom first, named by digest, with `layers.json`
  (digest, `diff_id`, size) and `config.json`, the v2 config: boot mode, filesystem, size, UUID,
  root mode, the device nodes `DISK_SH` writes, the package family and whether the pull must
  relabel.
- An upper is packed by `delonix_oci::upper_layer`. overlayfs's whiteout (a `0:0` character
  device) becomes `.wh.<name>`, an opaque directory gets `.wh..wh..opq`, and other attributes
  (`security.capability`) travel as PAX records. An upper with `*.overlay.redirect` or
  `metacopy` is refused, because its content lives in a lower layer. The same upper packs to the
  same bytes: entries in name order, a gzip header with no time and no name.
- A cache entry is packed once and kept in the entry (`layer.tar.gz`, `layer.json`), then
  hard-linked into the image's directory. Rootless, the packing runs in the build's user
  namespace (`__ovlrun layer`), where the subordinate owners read as the ids the image means.
- The tail (identity reset, kernel hold, footprint) goes into the finish layer even when the
  appliance runs it again on the disk: the layers must say what the disk says.
- grub is written by the appliance, into a disk. For `BOOT firmware` the build then reads it
  back out of that disk (`vmimage_bootarea.rs`, ADR-0126 D1). The boot area becomes a blob of
  its own, `bootarea.raw.gz`: the MBR's boot code (bytes 0–439, not the partition table) and
  sectors 2048–135167, which hold the BIOS boot partition and the ESP of `DISK_SH`'s layout.
  grub's files in the root filesystem become one more layer: `/boot/grub` or `/boot/grub2`,
  `/etc/default/grub`, `/etc/fstab` and the `/boot/efi` mount point. `debugfs` copies them out
  with their owners, modes and times, and reads the root partition in place (`?offset=`). The
  config names the area (`delonix.boot_area`: digest, size and the layout), and the same disk
  gives the same blob, since its gzip header carries no time.
- `push --layered` sends the layers and the config. A layer the registry already holds is
  answered by `HEAD` and not sent. The manifest goes up by its digest, and the tag names an OCI
  index whose one entry is that manifest, for the platform the config names (ADR-0126 D4). A
  binary that asks only for a manifest, such as 0.2.1, is refused the tag. Without the index
  it would store a layer as a disk. The digest printed is the index's. It needs a destination: the official repositories keep the
  single-disk format until `vm image pull` reads layers (D4, D-P2).
- Measured on 2026-12-18 against a local `registry:2` with an Ubuntu 24.04 recipe (`BOOT
  firmware`, one `RUN`): 8 layers, 7 of them cache entries. The first push uploaded the config and
  the 8 layers. The second sent nothing: 9 `HEAD`s and the manifest. The same recipe with one
  more `RUN` has 9 layers, 5 shared, and its push uploaded the config and its own 4 layers:
  7.6 MiB of 333.6 MiB.


**The layers, pulled** (ADR-0126 D-P2, `vm image pull`): the manifest decides the format. A
v2 config is a layered image, which is assembled on this host. Anything else is the single disk,
pulled as before, pinned to the digest of the manifest just read. The layered pull lives in
`vmimage_layered.rs`:

- The tag names an OCI index over the manifest (ADR-0126 D4), which `delonix` 0.2.1 is
  refused. A tag that names the manifest directly is read too. `delonix_oci::registry::open_artifact`
  asks for either. Through an index it reads the `linux/<arch>` manifest entry, or the only
  entry when that entry names no platform, by its digest, and checks the digest and the size
  the index gives. An index with no entry for this host is refused. The session names the
  index's digest, which is what the tag names and what a signature covers.

- Before any layer moves, it reads the config and checks every value that reaches a command
  line or a script: size, UUID, root mode, boot, family, device nodes, cmdline and `diff_id`s.
  It then refuses a host without the tools the assembly runs, with rc 69: e2fsprogs, sfdisk and
  qemu-img; `mkfs.vfat` for `BOOT firmware`; libguestfs for the rpm relabel, and for grub only
  when a firmware image carries no boot area. A rootless user with no subordinate id range is
  refused too. The config's boot area and the manifest's are the same blob, or the pull stops.
- A layer another image of the store holds (`<name>.layers/<hex>.tar.gz`, by name and size) is
  linked from there and announced as already there. So is a kernel or initrd another image
  boots (`*.vmlinuz`, `*.initrd`, by size). The download checks every digest either way.
  Pulling the manifest digest an image already has fetches nothing and assembles nothing.
- The layers are applied over one tree by `delonix_oci::flat_layer`. A whiteout removes, an
  opaque marker removes what the layers below left, and owners, modes, times and extended
  attributes are kept. Each uncompressed tar is hashed as it streams and checked against its
  `diff_id`. Rootless, this runs in the build's user namespace (`__ovlrun unpack`).
- The tree becomes the disk with the build's own `DISK_SH`: the same layout, the UUID and root
  mode from the config, and the device nodes written by `debugfs`. The boot area is then
  written over the disk, the MBR's boot code at byte 0 and the rest at sector 2048. A length
  other than its layout's is refused before a byte is written. The appliance runs only for the
  relabel, and for grub when the image has no boot area. The layers stay in `<name>.layers/` for the next
  image on the same base. An interrupted pull resumes from `<name>.layers.pull/`, which
  `vm image rm` also removes.
- Measured on 2026-12-18 against a local `registry:2`, with Debian trixie `BOOT direct` and a
  second image that adds one `INSTALL`:
  - The first image, on an empty root: 5 layers, assembled in 1 min 14 s (46.5 s applying,
    15.4 s for the disk).
  - The second image: 6 layers, 3 shared. Its pull fetched the config and its own 3 layers,
    36 686 980 bytes of the 339 282 250 its tree holds. The kernel and the initrd came from the
    first image.
  - Pulling the first image into the store that had built it fetched only the config.
  - The pulled disk booted on cloud-hypervisor and on libvirt with ADR-0110's checks:
    cloud-init done, 0 failed units, an address, the root grown to 7.8G, and a fresh machine-id.
    Its files are those of the disk the build made: 31 449 entries with the same owners, modes,
    sizes and link targets, and `/usr` (24 065 files) has the same content hash.
  - `BOOT firmware` (Debian trixie) and Rocky 9 (`BOOT direct`, relabelled in the pull) were
    proven the same way. Their pulled disks booted on both backends with the same checks: the
    firmware one through grub, and the Rocky one SELinux Enforcing with 0 AVC and nothing
    unlabeled.
  - The boot area, measured the same day with Debian trixie `BOOT firmware`: a 169 513-byte blob
    and a 4.9 MB layer of grub's files, on top of the image's 6 layers. The pull ran with a
    `virt-customize` on `PATH` that fails if called, and it was never called: 1 min 55 s, with
    no step inside a guest. The pulled disk's MBR boot code and sectors 2048–135167 are the
    built disk's, byte for byte. It booted on cloud-hypervisor through EFI and on libvirt
    through BIOS, with the same checks.
  - Rocky 9 `BOOT firmware`: a 194 946-byte boot area and `/boot/grub2` in the layer on top.
    The appliance ran for the relabel only (2 steps, 33.4 s). The pulled disk booted through EFI
    on cloud-hypervisor and through BIOS on libvirt, SELinux Enforcing with 0 AVC and nothing
    unlabeled.
  - A binary older than this change (0.2.1) **does not refuse** a layered tag. It stores the
    first layer as the qcow2 and returns rc 0 (D4).
In a `vm.yaml` the same build is `bootstrap:` beside `distro` + `release` (see *`vm.yaml`: the
compose-style front end*).

### What `FROM` accepts

`classify_base` is pure and decides the kind of reference. `scratch` is not a reference: the
parser treats it before `classify_base` (see *Building from scratch*).

1. **A named earlier stage** — wins over everything (`resolve_base`).
2. **`ubuntu:<rel>`, `debian:<rel>`, `rocky:<rel>`, `fedora:<rel>`** — first the project's own
   base image for that distro/release (local copy, then the official registry —
   `vmimage::official_distro_base`); if there is none, the distro's own cloud image, downloaded and
   verified against the publisher's checksum file (`vmimage::download_base`).
3. **`http://` / `https://` URL** — downloaded; verified against `<url>.sha256` when the publisher
   offers one, otherwise trusted on TLS alone and the build says so.
4. **Anything else** — a VM image already in the local store (`delonix vm image ls`). Any other
   `name:tag` is treated as a local tag, not as an unknown distro.

### Container stages (`FROM --container`)

[ADR-0113](../adr/0113-vmfile-rootfs-built-in-cached-container-layers.md) P2: compile in a
container, ship only the result in the VM.

```
FROM --container docker.io/library/golang:1.23-alpine AS build
WORKDIR /src
COPY . .
ENV CGO_ENABLED=0
RUN go build -o /out/hello .

FROM scratch
SIZE 4G
BOOTSTRAP debian:trixie
KERNEL linux-image-cloud-amd64
COPY --from=build /out/hello /usr/local/bin/hello
BOOT direct
```

- `FROM ubuntu:24.04` already means a VM disk in a VMfile, so a container stage says so with
  `--container`.
- The stage takes `RUN`, `COPY`, `ENV`, `USER` and `WORKDIR`, with a Dockerfile's meaning. The
  VM's lines (`INSTALL`, `KERNEL`, `SIZE`, `HOSTNAME`, `SLIM`, …) are refused in it, and so is a
  `COPY --from` (one container stage per artefact, for now).
- `vm image build` builds it with `delonix build`'s own stage builder (`build::with_container_stage`):
  - the same work container and progress lines;
  - the same layer cache (rootless) and `--no-cache`;
  - `--network` gives its `RUN`s the default build network; without it they get loopback only.
- When the stage ends, every `<src>` a later stage names in `COPY --from=<name>` is copied out of
  the stage's tree onto the host (`ContainerStage::copy_out`), and the container is removed.
- The `COPY --from` is then an ordinary copy of a host path:
  - in a `FROM scratch` stage it is a cached layer, keyed by the bytes copied;
  - in a stage from a cloud image it is a copy-in.
- The parser refuses a container stage as the last stage, one without `AS`, two stages with the
  same name, and `FROM <container stage>`: a VM stage starts from a disk.
- In root mode the stage is an overlay mounted on the host, and the copy reads it in place. That
  path has not been run live; the rootless one has.

### What a stage is, and where the result lands

A stage is a **whole disk**, not a layer (`build`):

1. The base is **flattened** into `<work>/<stage>.qcow2` with `qemu-img convert` (no backing file,
   so the artefact never depends on the base still being present).
2. `SIZE` is applied, then all steps run in one `virt-customize` call (`--no-network` unless
   `--network`). `vmimage::customize_args` always appends an SELinux relabel as the last command
   (and turns off libguestfs's own deferred relabel), so SELinux guests do not boot with unlabeled
   files.
3. Named stages are kept for `COPY --from`; unnamed ones are not addressable. Only the **last**
   stage becomes an image.
4. Unless `--no-compress`: `virt-sparsify --in-place` (best effort), then
   `qemu-img convert -c -o compression_type=zstd`. zstd because the image becomes the read-only
   backing file of every VM created from it, so decompression speed is a runtime property.
5. The qcow2 is moved to `VmImageStore::qcow2_path(tag)` under `<DELONIX_ROOT>/vm-images/`, and a
   `VmImage` metadata record is saved next to it.

Recorded metadata: `digest` and `size`; `default_vcpus`/`default_memory`/`default_backend` from the
file; `cloud_init: true`; `built_by: "delonix <version>"`; `distro`, the release and `kernel_version`
**inherited** only when the final `FROM` is a local image, or a `<distro>:<release>` built on the
official base `delonix-vm-base:<distro>-<release>` (`official_base_meta`: an appliance `FROM
ubuntu:24.04` records `ubuntu` and `24.04`, and its push annotates them). A URL, or a build that fell
back to the distro's cloud image, gives nothing to inherit, and the code refuses to guess.

`vm create` applies the recorded defaults only where the caller did not decide: `--vcpus`/`--memory`
flags win over `VCPUS`/`MEMORY`; for the backend, `--backend` > the image's `HYPERVISOR` >
`DELONIX_VM_BACKEND` > the node's `defaultProvider` (providers file, which `vm default-backend --set`
writes) > the legacy per-root default > auto-detection (`resolve_vm_defaults` in `cmd/vm.rs`, and
`delonix_vm::standing_backend_choice`).

The image's firmware comes after that order (ADR-0145 D1, `backend_for_image_firmware` in
`cmd/vm.rs`). A pulled image whose manifest says `io.delonix.vmimage.firmware: bios` has a disk that
boots only through BIOS, and Cloud Hypervisor boots only through UEFI. When no backend is named, it
goes to libvirt, whose SeaBIOS boots it. When `cloud-hypervisor` is named, by `--backend`, a
manifest's `provider`, `DELONIX_VM_BACKEND` or the standing default, `vm create` and `stack apply`
refuse it by name before anything is created. Before this, the result was a VM in `Running` whose
firmware looped on `BdsDxe: No bootable option or device was found` (OPNsense, measured
2026-12-19). `uefi`, and an image without the key, change nothing. `vm image describe` shows the
value as `Firmware`, and `vm push` writes it back as the same annotation.

**Offline by default, and why.** A `RUN` that reaches the internet produces a different image
depending on when it ran. `--network` is opt-in because the most common thing a VMfile wants is to
install a package. With `--network`, libguestfs's appliance gets its network from `passt`, which has
host traps documented in [Building microVMs](microvm-setup.md#6-troubleshooting).

**Scratch space.** The work directory is created under `std::env::temp_dir()`
(`delonix-vmfile-<pid>`), i.e. `$TMPDIR` or `/tmp`, and holds one full flattened disk per stage. Point
`TMPDIR` at a filesystem with room — `/tmp` is often a small tmpfs and is emptied on reboot. A build
that fails leaves that directory behind (observed during this review); remove it by hand.

### Declarative build

`kind: VirtualMachine` can build its own disk with `spec.build` (`VmBuildSpec`): `context` (relative
to the **manifest's** directory), `file` (default `<context>/Vmfile` or `<context>/VMfile`), `tag` (default
`<metadata.name>:latest`), `compress`, `network`. `apply` calls the same `vmfile::build`. `disk` and
`build` are mutually exclusive.

### Worked example (parse-checked)

```dockerfile
FROM my-base:1.0 AS builder
RUN make -C /src

FROM my-base:1.0
SIZE 20G
HOSTNAME web
COPY --from=builder /src/app /usr/local/bin/app
ENV APP_ENV=production
USER app
VCPUS 2
MEMORY 2G
HYPERVISOR ch
LABEL org.opencontainers.image.title=web
```

With no image called `my-base:1.0` in the scratch store, the file parses and the build stops at
base resolution — before any disk work:

```text
$ delonix vm image build -t web:1.0 .
[1/2] builder: FROM my-base:1.0
error invalid argument: FROM my-base:1.0: no such local VM image, and it is not a URL nor a known cloud image (ubuntu:/debian:/rocky:) — see `delonix vm ls`
```

And the parser's refusals:

```text
VMfile:2: unknown instruction 'CMD' — supported: FROM RUN COPY ENV USER PASSWORD ROOTPASSWORD CLOUDINIT SSHKEY SIZE HOSTNAME VCPUS MEMORY HYPERVISOR LABEL SLIM INSTALL REMOVE AUTOSTART BUDGET KERNEL INITRD BOOT
VMfile:2: no earlier stage named 'nope'
VMfile:2: invalid argument: unknown VM backend: 'vmware' (use 'cloud-hypervisor', 'libvirt')
--offline belong to the built-in golden recipe and mean nothing with a VMfile — the VMfile describes all of that itself
```

A full build (`virt-customize`, downloads, compression) was **not executed in this review**.

---

## Comparison

| | Dockerfile (Docker/BuildKit) | Delonixfile (`delonix build`) | VMfile (`delonix vm image build`) |
|---|---|---|---|
| Output | OCI image | OCI image (pushable, pullable by Docker) | bootable qcow2 + `VmImage` metadata |
| Unit of a stage | filesystem layers | a working container + rootfs | a whole flattened disk |
| `FROM` | image | image or earlier stage | distro:release, URL, local VM image, earlier stage, `scratch`, or `--container <image>` |
| `RUN` executes in | build container | working container via `exec` (rootless userns) | guest, via `virt-customize` (offline by default) |
| `COPY --from` | yes | yes (name or index) | yes (named, earlier stages only; `virt-copy-out` from a VM stage, a tree copy from a container stage) |
| `COPY` flags `--chown/--chmod` | yes | no | no |
| `ADD` URL / archive extraction | yes | no (`ADD` = `COPY`) | no `ADD` |
| `RUN --mount` | secret, ssh, cache, bind, tmpfs | `type=secret`/`type=cache` only | none |
| `--target` | yes | yes | no |
| `--platform` | yes | `linux/<arch>`, host binfmt required | no (images stay amd64 — [ADR-0018](../adr/0018-vm-images-stay-amd64.md)) |
| Layer cache | yes | rootless only, per-step diffs, 7-day expiry | rootless only: one layer per line of a `FROM scratch` stage, and a container stage's own; none for a stage from a cloud image |
| `CMD`/`ENTRYPOINT`/`USER`/`ENV` | image config | image config | no `CMD`; `USER` creates an account; `ENV` → `/etc/environment` |
| Resource hints | — | `CPUS`/`MEMORY`/`SECURITY` recorded, not applied | `VCPUS`/`MEMORY`/`HYPERVISOR` applied by `vm create` as defaults |
| Vulnerability gate | — | `SCAN` parsed, not enforced (use `image scan --fail-on`) | — |
| Accounts / keys / passwords | — | — | `USER`, `SSHKEY`, `PASSWORD`, `ROOTPASSWORD` |
| Disk size | — | — | `SIZE` (before any step) |
| Size control | — | — | `SLIM` before any step, `REMOVE`, `AUTOSTART --only`, `BUDGET` on the measured root filesystem |
| Unknown instruction | error | error | error |

## If you change a grammar

- Keep both parsers **fail-closed**: an unknown instruction is an error, never a skipped line.
- A new instruction lands with a unit test in the parser's `mod tests`, a row in this page, and — if
  the scaffold uses it — the scaffold test still passing.
- A new VMfile instruction goes into `vmfile::INSTRUCTIONS` (the refusal message is built from it)
  and into both editor grammars — `editors/vim/syntax/vmfile.vim` and
  `editors/vscode/syntaxes/vmfile.tmLanguage.json`. `editor_grammars_know_exactly_the_instructions`
  fails until all three agree. The grammars mirror the parser: one logical line per instruction
  (`\` continuations), `RUN` highlighted as shell, flags and their values, sizes, and any other
  first word marked as an error, because the parser refuses it.
- If an instruction is parsed but not yet wired to an effect (as `SCAN`, `CPUS`/`MEMORY`/`SECURITY`
  and VMfile `LABEL` are today), say so here; a field the user writes and the engine ignores must be
  documented as such or removed.
- The Delonixfile parser lives in a library crate (`delonix-oci`), so it must not print; the
  VMfile parser is in the CLI binary. See [Crates](crates.md).

---

**Next:** [Building microVMs](microvm-setup.md) — the host prerequisites, backends, images and day-2 verbs for booting and testing microVMs.
