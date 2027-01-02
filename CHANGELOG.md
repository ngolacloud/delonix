# Changelog

All notable changes to **Delonix**. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
the policy in [VERSIONING.md](VERSIONING.md).

The prose notes for each release live in `docs/releases/v<version>.md`; this
file is the categorized summary.

---

## [Unreleased]

### Added

- **More of what a `docker` script uses** (#1803):
  - `rmi`, `volume rm` and `secret rm` take several names;
  - `save IMAGE > FILE`, several images in one archive, and `load < FILE`;
  - `build` takes several `-t`, no `-t`, the file on stdin (`build -`) and `RUN <<EOF`, and names a `--build-arg` that
    no `ARG` declares;
  - `compose stop`, `start`, `restart`, `exec`, `run`, `build` and `pull`, and `compose up SERVICE`;
  - `pull -q`, `volume ls -q`, and `--dry-run` on `image prune` and `volume prune`.

- **More of what a `kubectl` script uses** (#1803): `apply -f -`, `get KIND NAME -o json`, `get clusters -o json`, and
  `get`, `describe` and `delete` for `networkaccessrules`, `httproutes` and `nodes`.

### Changed

- `compose` creates the project's default network only for a service that uses it (#1803).
- `images` shows when an image was built, not when it was pulled, and `history` shows what created each layer (#1803).

### Fixed

- **Networks, pods and VMs work for a normal user on Debian** (#1833), whose PATH has no `sbin`. The engine looks for
  `nft`, `ip` and `tc` there too, and names the package of one that is missing.
- **`cluster --name X apply -k` of an overlay takes the base it names** (#1829), without `kubectl` on the host.
  `cluster --name X kustomize DIR` works too.
- **`appliance ls` and `vm image ls-remote` read the registry several tags at a time** (#1805), and say why a row has
  only dashes.
- **A container leaves its network sooner** (#1805): 8 commands on the node instead of 25. `run --rm` on a network went
  from 589 to 380 ms on the same machine.
- On macOS, `machine init --name X` suggests a command that runs in that machine.

---

## [0.4.0] - 2026-12-31 — plugins, `system upgrade`, and the faults found testing v0.3.0

A **minor** cut from `develop`. It breaks eleven contracts, each listed below with
its migration. The prose notes, with what was **not** measured, are in
[docs/releases/v0.4.0.md](docs/releases/v0.4.0.md).

### BREAKING

- **A stack applied through the node API has the name in the request** (ADR-0106 D7). Every stack without a
  `kind: Stack` was called `manifests`, so `ApplyStack` with `prune`, and `DestroyStack`, deleted what other
  stacks had applied, volumes and their data included. **v0.3.0 has this defect.** An empty, invalid or reserved name is now
  `INVALID_ARGUMENT`, and so is one that differs from the manifest's `kind: Stack`. **Migrating:** send each
  stack's own name. It takes over the resources its manifest names; one that no manifest names any more is
  not pruned, and has to be removed by name.
- **An overlay shared between nodes needs `--node-range`, the part of the subnet
  this node hands out** (ADR-0154, second step). Two nodes used to give one
  address to two workloads. Containers, VMs and `--ip` now stay inside the node's
  ranges, and a VM there leases its address and gets its MAC from it.
  **Migrating:** add `--node-range` (`nodeRanges` in `kind: Network`) to a create
  with `--peer`, a different one on each node. An existing overlay keeps working,
  and `network reload` warns that it has no range.
- **`run` refuses options it used to drop** (#1759, #1755): a capability, signal, sysctl, device, log driver or
  DNS server that does not exist, `--cpus` above what the host has, and `--memory` below 6 MiB.
  **Migrating:** remove the option, or name a value the host has.
- **`container cp` places directories as Docker does** (#1758). Copying `dir` onto a directory that exists
  creates `dir` inside it. **Migrating:** write `dir/.` to copy only its contents.
- **`cluster kube play` refuses a field the engine does not do** (#1779). **Migrating:** remove the field, or set
  `DELONIX_MANIFEST_LENIENT=1`.
- **`delete` of a name that does not exist exits 4** for services, snapshots, IP pools, storage pools, network
  gateways and zones, and system containers (#1795). It exited 0.
- **`vm stop` and `vm restart` wait for the guest to shut down**, up to 30 s (#1707). **Migrating:** `--time 0` cuts
  the power at once, as before.
- **`cluster create` removes its nodes when it fails** (#1768). **Migrating:** `--retain` keeps them.
- **`apply` of a changed Pod asks for `--replace Pod/<name>`** (#1791). It answered 0 and changed nothing.
  **Migrating:** pass the flag, or add `Replace` to `spec.safety.allow` of a GitOps source.
- **`cluster upgrade --to` needs the patch version** (#1787): `1.37.0`, not `1.37`.
- **`emptyDir` with `medium: Memory` is refused when more than one container mounts it** (#1762). Without
  `medium`, a shared one is on disk and no longer in memory.

### Added

- **`delonix vm` works in a `delonix machine` guest on macOS** (#1751), on an Apple M3 or later
  with macOS 15 or later. The guest gets a `/dev/kvm`, and `machine init` and `system upgrade`
  install Cloud Hypervisor in it. `machine doctor` says whether this Mac can.
- **`delonix system upgrade`** (ADR-0119 D1). Takes Delonix to a published release and
  back (`--rollback`), on Linux, macOS and Windows. It verifies the signature of the
  release, checks the new version after installing it and takes it back if it does not work. On macOS
  and Windows it upgrades the client **and** the engine in every running guest: `install.sh` there
  replaces only the client, and `delonix version` went on answering with the guest's old number.
- **Plugins: a third party can teach the engine a Kind** (ADR-0159).
  `delonix plugin install <name>` installs a signed document that declares Kinds
  outside `delonix.io`; `stack validate`, `api-resources` and `explain` then know
  them, and a misspelt field is refused. `plugin index add <name> <location>
  --key <pem>` says whose plugins this node trusts.
  Nothing of a plugin is executed, and `apply`, `plan` and every other command
  that acts refuse a file with such a Kind before touching anything.
  A Kind may have several versions in one plugin; `explain --api-version` chooses.
  An index can be a private OCI registry: `plugin push` publishes there, and
  `plugin install` offers the GitHub login of `gh` for the download, without
  storing it. The `official` index is known without `index add`.
  `docs/plugins.md` shows how to write one, and `examples/plugin/` is one to copy.
- **`ReloadNetwork` on the node API** (`POST …/networks/{name}:reload`), the
  `delonix network reload` a control plane could not ask for (#1701).
- **`grace_period` on `StopVirtualMachine`, `--time` on `vm stop` and
  `vm restart`** (#1707): how long the guest has to shut down. Zero cuts the power
  at once.

### Changed

- **A container has its own cgroup namespace, and sees its limits** (#1756). `/sys/fs/cgroup` was empty, so a
  runtime that sizes itself from `memory.max` or `cpu.max` took the host's. It is read-only, and writable with
  `--privileged`. `--cgroupns host` keeps the previous view.
- **An empty named volume starts with what the image has at its mount point** (#1757), as in Docker. A volume
  that holds anything, a bind mount and a network share are never written.
- **`cluster create` removes what it made when it fails** (#1768). `--retain` keeps the nodes.
- **A Kind outside `delonix.io` is refused naming the missing plugin**, where it
  was «not a Kind this engine knows».
- **`delonix plugin` is a real command.** It was a hidden word that refused
  `docker plugin`, which is still not implemented.
- **Each node of an overlay is the gateway, the DHCP server and the IPv6 router of its own workloads
  only** (ADR-0154, third step). Those answers used to cross between nodes, and a workload could send
  its traffic out through another one. As a result a node no longer reaches the workloads of another
  from its own gateway address, only from a workload.
- **The MTU of an encrypted overlay is 1370**, so a full frame is one packet of the tunnel and not two.
  Containers get it when attached, VMs by DHCP. Run `delonix network reload <name>` on each node after
  the upgrade: it sets the containers that are running too.

### Security

- **The node's WireGuard private key is no longer printed in an error.** The network
  control plane answered a line it did not know with the whole line, and the one
  that sets up the tunnel carries the key. It happened when a client and a running
  control plane were of different versions; it now names the verb only.

### Fixed

- **The nodes of a kind-mode cluster have limits** (#1770). They ran with none, so one pod could take all the memory
  of the host. They are now under the ceiling that every rootless container shares, and each has the engine's own as
  its limit, not the quarter of the memory an ordinary container gets, where a control-plane does not start. A
  cluster from before gets them on its next `start`.
- **`run` writes a `start` event, `net l4guard set 0 0` is refused, and a taken host port answers 5** (#1806), with
  other small findings: `volume create --parent` of a missing volume answers 4, `node-enroll` accepts `https://`,
  `system virt` knows a Mac's guest, `search --limit 0` and `app new -t list` are refused, `dashboard` shows no
  uptime for a stopped container, and the help of `--quota` says that it does not stop the writes.
- **`stop` sends the signal the image declares, and `build` keeps `LABEL`, `VOLUME`, `STOPSIGNAL` and the options of
  `HEALTHCHECK`** (#1792), its base's included. Every `stop` of a stock nginx cut the requests in progress.
  `HEALTHCHECK NONE` turns off the base's. `MAINTAINER`, `SHELL` and `ONBUILD` now say that they are ignored.
- **`tag`, `build -t`, `commit`, `import`, `push` and `pull` refuse a name that is not an image reference** (#1797),
  before any work. `import` refuses a file that is not a whole tar.
- **`cluster --name X get …`, `drain` and `uncordon` work without `kubectl` on the host** (#1771), through the one in
  the kind-mode node. `cluster network status` no longer calls a cluster it could not ask one without a pod network,
  and a cluster that does not exist answers 4. On macOS and Windows, `cluster create` prints how to use the
  computer's own `kubectl`.
- **`image login` asks the registry before it saves** (#1803). A wrong password answered «saved» and showed up at
  the next pull. It is now refused and nothing is written, and so is a registry that cannot be reached.
- **`oci-runtime create` refuses an id in use and an id with a slash** (#1804). The first replaced the record of a
  container that may be running; the second wrote one that no command could find again.
- **A changed Pod is planned** (#1791). An edit to a member's `command`, `env`, `resources` or volumes, or to
  any other field of the spec, planned «unchanged», `apply` answered 0 and a GitOps source said «in sync» while
  the old process kept running. It is now a replace that names the field (`containers.web.env`), so `apply` asks
  for `--replace Pod/<name>` and a GitOps source for `Replace` in `spec.safety.allow`. A Pod created by an
  earlier version has nothing to compare with: the plan says so, and never asks to recreate it.
- **A run option that names nothing is refused** (#1759). A capability, log driver, signal, sysctl, device or DNS
  server that does not exist, a relative `--workdir`, an invalid `--hostname`, an `--env` with no name and a
  `--memory-swap` under `--memory` were dropped, and the container ran with exit 0. **`--cpus` above what the
  host has is refused too**, as Docker does; a manifest that relied on it has to name a number the host has.
- **`container cp` follows Docker's rules** (#1758). A directory copied into one that exists goes inside it (use
  `dir/.` for its contents); it used to spread its files over the destination. A file can be copied into a
  directory, a missing parent is refused, and `-` reads or writes a tar stream.
- **`run --platform` no longer takes the tag from this host's image** (#1760). The other architecture is kept as
  `<image>+linux-<arch>` and reused. A local image of another architecture now gives a warning.
- **`vm create` on the name of a template is refused** (#1766); it started the template and lost the mark.
  `vm clone` pauses a running VM while its disk is copied, and `vm template` says it shuts the VM down.
- **`cluster prune` leaves a cluster that is being created** (#1769), in containers or in VMs.
- **A `kind` node boots in seconds again, and its log goes on after the start** (#1778). The console of a detached
  privileged container was lost the first time its init closed it, and every unit of systemd then waited for it.
- **An HA `kind` cluster reads `ready`** (#1784): its load balancer was counted as a node. `cluster ls` shows the
  port of its API, and `cluster load` no longer tries to import into the load balancer.
- **`cluster create` refuses a cluster the inotify limit cannot hold** (#1782), with the `sysctl` to run, before it
  creates anything. A new `delonix machine` guest has the limit raised.
- **`cluster kube play` refuses a field the engine does not do** (#1779), such as `livenessProbe` or `hostNetwork`,
  instead of running the pod without it. It reads stdin with `-`, says when it ignores `replicas`, and a play
  that fails leaves no pod network behind. `DELONIX_MANIFEST_LENIENT=1` keeps the old behaviour.
- **`install.sh --help` prints the usage** (#1772), piped too. It printed the 549 lines of comments of the script.
- **`container diff` says `C` for what the image already has** (#1788). `vm init` and `cluster init` print commands
  that work, and `cluster init` refuses a name no cluster can have. The node preflight reports in English.
- **A network whose egress is `deny` or an allowlist still answers on its published ports** (#1789).
- **`net egress net <network> allow` opens the network after `egress host` was used** (#1790). `egress host --rm`
  takes a name off the list, and `show` prints the policy in force.
- **`delete` answers 4 for a name that does not exist**, for services, snapshots, IP pools and addresses, storage
  pools, network gateways and zones, and system containers (#1795). It said «removed».
  `describe runtimepolicies` answers 4 on a node with no policy.
- **A Secret or a Config takes `tls.crt`, `config.json` and any other key Kubernetes takes** (#1798). A key that is
  not a variable name is delivered as a file only.
- **`manifest validate` and `stack validate` fail for a field `apply` refuses** (#1799).
- **`net capture -w` takes a relative path, and the capture belongs to who asked for it** (#1800).
- **`net capture --duration` keeps the packets of its last second** (#1815); one second gave an empty file.
- **`rm -f` of a running `--rm` container answers 0** (#1801).
- **`container export`, `commit` and `build` write a file with several names once** (#1793). A 1.8 MiB busybox became
  436 MiB.
- **`volume export` reads the files of a database** (#1794), keeps the owners the container sees, and leaves no
  partial archive when it fails. `volume import` restores those owners.
- **`container commit` works after the tag of the image is removed or moved** (#1796).
- **Every member of a pod with `shareProcessNamespace: true` comes back** when its restart policy says so (#1763).
  `pod ls` says `Paused`, and `manifest validate` refuses the pods `pod create` refuses.
  `pod logs` takes `--tail`, `--since` and `-t`, `pod rm` several pods, and `-c` is `--container`.
- **`vm ssh` reaches a Cloud Hypervisor VM on Debian 13** (#1765). ssh refused the host's own configuration file.
- **`machine init` refuses a size, an account name or a shared directory that cannot work** (#1748), before it
  creates or downloads anything. An `init` that fails leaves nothing behind.
- **More than ten concurrent commands on macOS print no ssh errors** (#1750), on a machine created by this version.
- **`vm create` refuses a memory, vCPU count, key or restart policy that names nothing** (#1767); it booted a
  different VM. `--rm` with `--restart-policy` is refused, and a network mode picks libvirt or is refused.
  `vm stop` prints no internal errors when it succeeds, and `vm reach` prints an address a VM can use.
- **A rootless container and a `build` can remove a directory that comes from the image** (#1777). It failed with
  «I/O error» halfway, so `pip install --upgrade` broke a build. A directory a layer replaces no longer shows the
  files of the layers below.
- **Ctrl-C on the command that started the network no longer takes it from every container** (#1780).
- **`cluster restore` works with etcd 3.6, and a restore that fails leaves the cluster running** (#1786). It
  stopped etcd first and put nothing back. The snapshot leaves the node's `/tmp` in every case.
- **`cluster backup` finds the etcd release, and the one of the node's architecture** (#1785).
- **`cluster upgrade` completes** (#1787): no `--cri-socket`, and the drain uses the node's own name. A downgrade,
  a jump of more than one minor, and a worker ahead of the control plane are refused before the node changes.
- **`cluster kubeadm` puts its VMs where this host can reach them** (#1783): libvirt where auto-detection would
  pick Cloud Hypervisor, or a refusal before anything is created. It used to wait five minutes for an SSH that
  could not come.
- **`vm migrate` asks the target before it stops the VM, and starts it again when the migration fails** (#1781).
  A rootless target no longer refuses the VM for want of a delegated cgroup.
- **A foreground `run` no longer blocks other names** (#1754). It held the lock on its name until it ended, and
  about one name in 256 then failed after 30 seconds.
- **`exec` in a paused container is refused** (exit 3) and names `unpause`; it used to hang (#1752).
- **A memory limit nothing can run under is refused** (#1755): below 6 MiB on `run`, `create` and `update`, and,
  on `update`, below what the processes already hold. The kernel used to kill the container and the command
  answered 0.
- **A signal sent to a foreground `run` reaches the container** (#1753), on macOS too, so `--rm` still removes it.
  The third `SIGINT` or `SIGTERM` kills it.
- **`cluster create` works on a host that does not forward IPv4**, and a `kubeadm init` that fails says why
  (#1768).
- **Containers of a pod share an `emptyDir`** (#1762). Each had one of its own. A shared one is on disk;
  `medium: Memory` is refused when more than one container mounts it.
- **`vm` works on arm64** (#1764): the installer brings Cloud Hypervisor and its firmware, and the libvirt
  backend writes an arm64 domain. The official images are amd64 only, which is now said before the download.
- **On macOS, `cp`, `export`, `save` and `load` with a path the guest does not see are refused** (exit 69),
  naming `machine mount add` (#1749). `cp` answered 0 and left the file in the guest.
- **A libvirt VM starts on Debian 13** (#1736). QEMU runs as the user who calls the engine, and Debian closes
  `/var/lib/libvirt/qemu` to other users. The VM now runs with the group of that directory, still with the
  user's uid. Where no group opens it, the VM is refused before it is defined, with the command that does.
- **A published TCP port takes a burst of connections** (#1742). slirp4netns opens each port with room for one
  waiting connection, so with dozens at once some stalled for a second or more. The engine now raises that to
  `net.core.somaxconn` after every publish, and says so when the kernel refuses. A container already running
  gets it on its next restart. A server whose own queue is shorter than the burst still drops connections.
- `PlanStack` reports an unchanged resource as `NO_OP`; it said `UNSPECIFIED`. Each change now carries its
  reason.
- **Stopping a VM asks its guest to shut down first** (#1707). `vm stop` and
  `vm restart` cut the power, on every backend, and the boot units did it to every
  VM at each planned restart of a host: services in the guest did not stop, and
  what was not on disk was lost. The guest now has 30 s (60 s in a boot unit)
  before its power is cut, and the command, or the operation's
  `progress_message`, says when that happened. A guest that ignores its power
  button makes the stop take that long; `--time 0` is the old behaviour. **Run
  `delonix system boot enable` again** to write the new units.
- **The node API reads its certificate, key, client CA and CRL for each new
  connection** (#1706). It read them once, at start, and a control plane's open
  `WatchEvents` stream kept it from ever restarting, so a revoked client went on
  being accepted. A set of files that does not load leaves the one in force and is
  logged. Connections already open are left alone.
- **A workload that starts on an overlay brings the overlay's uplink and tunnel
  back** (#1701). They die with the node's network infra, and starting a VM or a
  container after a reboot restored only the local bridge: it got its address and
  reached no other node, with no error. If the overlay cannot be brought up, the
  start fails and says why.

---

## [0.3.0] - 2026-12-27 — one `delonix` command on Linux, macOS and Windows

A **minor** cut from `develop`. It breaks sixteen contracts, each listed below
with its migration, and adds the macOS and Windows clients. The prose notes,
with what was **not** measured, are in
[docs/releases/v0.3.0.md](docs/releases/v0.3.0.md).

### BREAKING

- **A `kind: Volume` is kept, with its data, by `stack destroy` and
  `apply --prune`** (ADR-0123 D4, #1366). `reclaimPolicy` defaults to `Retain`,
  and a volume applied before the field existed counts as `Retain` too. Both
  commands name what they keep. **Migrating:** write `reclaimPolicy: Delete` for
  a volume that should go with its stack, or run `delonix volume rm <name>`.

- **`--replace all` no longer authorises destroying data no manifest can
  rebuild** (ADR-0120, #1229/#1249): a `Volume`, a `VirtualMachine`, a
  `SystemContainer`, or a `Snapshot` pointed at another target. **Migrating:**
  name it, `--replace Volume/data`.

- **A written `kind: Pod` restarts `Always` by default** (ADR-0123, #1352), as in
  Kubernetes; it was `no`. A `kind: Container` keeps `no`. **Migrating:** a Pod
  that runs once writes `restartPolicy: Never`.

- **`cluster start` and `cluster stop` take the cluster with `--name`** (#1264).
  The positional form is refused, and the error prints the command to type.
  `cluster start` also waits for the cluster to be ready; `--no-wait` returns at
  once.

- **`kind: RuntimePolicy` can no longer lower the node's ceiling** (#1300). A
  document that relaxes a field in force is refused with DX-7803, and so is any
  apply over a `policy.json` that cannot be read, which used to be overwritten.
  **Migrating:** `delonix policy unset`, then apply the new document.

- **`vm create --allow-mac-spoofing` on libvirt needs the node policy to grant
  it** (ADR-0121, #1296), as containers already did. **Migrating:** set
  `allowSourceCheckOptOut: true` in the node's `RuntimePolicy`.

- **A node's region and zone labels are checked** (ADR-0114/0117, #1183/#1191).
  An invalid value is refused with DX-1001, and changing the region or zone of a
  node that still holds local volume data is refused with DX-5004, which says how
  to move the data first.

- **A `serve node-enroll` token names the identity it enrolls** (#1113):
  `--token worker-7=s3cret`. The authority does not start with a bare token.

- **`install.sh` installs what running the engine needs, and nothing else**
  (#1177). libvirt, the host tuning and the GPU tools are no longer installed by
  default. **Migrating:** ask for them by flag (`install.sh --help`), or use
  `scripts/install-dev.sh` on a machine that builds the engine.

- **`delonix init` generates a project that comes up from `compose.yaml`**
  (#1116), and no longer writes a `Delonixfile`, a `delonix-manifest.yaml` or a
  `delonix-tunnel.yaml`. Projects already generated are not touched.

- **`run` without `-i` no longer hands the operator's stdin to the
  container.** `-i` was accepted and ignored, and a foreground run always
  inherited stdin: `echo x | delonix run img cat` printed `x`, where docker
  and podman print nothing, and in a `while read` loop the first `run` ate the
  rest of the loop's input (measured in `reports/e2e-grupos-2026-12-08.md`,
  finding `semantics-stdin-without-i`). Without `-i` the process now reads
  `/dev/null`; `-i` keeps the operator's stdin and `-t` keeps its pty.
  **Migrating:** a script that pipes data into `run` adds `-i`.

- **`build` no longer runs `RUN` steps on the host's network by default.**
  `--network` gains a `default` value and it becomes the default: every `RUN`
  gets a network namespace of its own with the same NAT uplink `run` gives by
  default (slirp4netns started with `--disable-host-loopback` when rootless,
  veth and bridge when rootful). A `RUN` still fetches packages, but it no
  longer reaches what listens only on the host's loopback. The old default let
  a Dockerfile from anyone read local databases, dashboards and APIs on
  `127.0.0.1` (measured in `reports/e2e-grupos-2026-12-08.md`, finding
  `security-build-host-network`); `docker build` and `run` already isolated
  them. `kind: Image` builds change the same way. **Migrating:** a build that
  needs a service on the host's loopback, such as a local package proxy, passes
  `--network host`. Layers cached by older builds are still reused; a build with
  `--network host` keys its cache apart, as `--network none` already did.

- **`net tunnel describe` and `net tunnel rm` of a tunnel that does not exist
  exit `4`, not `1`** (#1089, ported to the published line in #1090). The
  absence came back as `Error::Invalid`, so the shell saw **1** (*invalid
  argument*) where the classified contract says **4** (*does not exist*) — and
  that number is what a reconciler reads to tell "create it, because it is
  missing" from "stop, because it failed". The operator's line changed with it:
  `invalid argument: no such tunnel: lab` became
  ``no such tunnel "lab" (see `delonix get gateways`)``. The change is permitted
  because `net` is on the NOT stable list of
  [docs/cli-stability.md](docs/cli-stability.md), whose own
  exit-code section says those groups "may answer `1` where a stable command
  already answers `4`". **Migrating:** a script testing `[ $? -eq 1 ]` for "this
  tunnel does not exist" becomes `[ $? -eq 4 ]`; one testing `[ $? -ne 0 ]` for
  "it failed" is unaffected. The two verbs shared one duplicated closure and now
  share one function, so they cannot drift apart on either count.

- **A `DELONIX_SCAN_ON_PULL` threshold refuses an image the scan has no
  data for.** With nothing in the advisories database for the image's release
  (an Ubuntu image when only Debian and Alpine were synced), an unknown
  release, or a frozen feed, the scan found "0 vulnerabilities" and `high`
  let the image through: a gate passing on a scan that could not look. It is
  now refused and removed, and the message says why. At a terminal the pull
  asks first, "Use it anyway, accepting the risk? [y/N]", and only an explicit
  yes admits it, with a warning. Where nobody can answer (CI, the Docker API)
  the image is admitted only if `DELONIX_SCAN_ACCEPT_UNCOVERED` names it: a
  repo (`ubuntu`), one tag (`ubuntu:24.04`), a prefix (`ghcr.io/org/*`) or
  `*`. `warn` and `require-sbom` are unchanged.
  **Migrating:** sync the feed for the release (`delonix image scan
  --update`), or list the images you accept in
  `DELONIX_SCAN_ACCEPT_UNCOVERED`.

- **Through the node API, a container or pod outside `default` mounts only the volumes of its own
  namespace** (ADR-0155 D5). `CreateContainer` and `CreatePod` answer `NOT_FOUND` to any other name;
  before, they took it from `default` or created it there. The CLI is unchanged. **Migrating:** create
  the volume in the workload's namespace (`CreateVolume`, or `delonix volume create --namespace`).

- **A name in `default` no longer stops another namespace from using its own** (ADR-0155 D4). With the
  same volume name in both, a workload mounts its namespace's one; it was refused with DX-1208.

### Added

- **`cloud_init.user_data` and `cloud_init.user` in `CreateVirtualMachine`** (ADR-0157): what the guest
  runs at its first boot, and the account of its keys. The node keeps the data in memory only, never on
  disk; the guest keeps a copy on its own disk. A node with no `tmpfs` on `/dev/shm` refuses it (`DX-6516`).

- **`vcpus_max` and `memory_max_bytes` in the node API (ADR-0152).** A VM created through the contract
  can declare how far it grows while it runs, and `UpdateVirtualMachine` can change that across a
  restart. Until now such a VM restarted for every growth.

- **Volumes of a namespace** (ADR-0155): `CreateVolume` in any namespace, local or in a storage pool,
  `delonix volume create --namespace`, and `delonix volume snapshot … --namespace`. Two namespaces can
  have a volume with the same name.
- `delonix system snapshot create --volumes` carries their data. Such an archive has format 2, which an
  older engine refuses before restoring anything; every other archive stays at format 1.

- **The macOS and Windows clients are published and installable.** A release now
  carries `delonix-aarch64-macos`, `delonix-x86_64-windows.exe` and
  `delonix-aarch64-windows.exe` inside the signed `SHA256SUMS`. `install.sh`
  installs the first on a Mac, and the new `install.ps1` installs the others.
  Until now a release had Linux binaries only, and a client had to be built from
  source.

- **`GetVirtualMachineStats` in the node API** (ADR-0156): CPU, memory, network and disk of a VM, as
  counters since it started. A value nobody measured is absent and named in `unmeasured`. A libvirt VM
  reports the memory its guest uses once it has been started again after the upgrade.

- **Delonix runs on macOS and Windows** (ADR-0036, ADR-0111, ADR-0148). A native
  `delonix` keeps a Linux guest and forwards the engine's commands to it with
  their exit codes: Virtualization.framework on macOS, WSL2 on Windows.
  `delonix machine` manages the guest. See [docs/macos.md](docs/macos.md) and
  [docs/windows.md](docs/windows.md).
- **VM images built from packages** (ADR-0103, ADR-0110): `FROM scratch` with
  `BOOTSTRAP` for Debian, Ubuntu, Fedora and Rocky, plus `SLIM`, `KERNEL`,
  `INITRD`, `BOOT direct` and `BUDGET`. `Vmfile` is the new name; `VMfile` is
  still read.
- **VM images in layers** (ADR-0126): `vm image build --layered` and
  `push --layered`; a pull fetches only the layers it lacks. `vm image pull
  --verify` refuses an unsigned image.
- **`vm create --publish`** forwards host ports to a VM on Cloud Hypervisor and
  libvirt (ADR-0130).
- **`delonix appliance`** brings a published product up in one command
  (ADR-0144).
- **`delonix app`** and `kind: Environment` deploy an application to a cluster,
  to this node or to a VM (ADR-0127).
- **`kind: Pipeline`** and `delonix pipeline` build, scan, admit and publish on
  the node (ADR-0137).
- **`kind: Telemetry`** and `delonix telemetry` say where logs, metrics and
  traces come from and go to, and `probe` proves they arrive (ADR-0124).
- **`kind: ComputePlacement`** decides where a workload may run (ADR-0141).
- **A Pod closer to Kubernetes** (ADR-0123): `replicas`, `initContainers`,
  `readinessProbe`, `strategy`, `nodeSelector`, `tolerations`, `ulimit`,
  AppArmor, SELinux and seccomp. `manifest convert --to k8s` translates a file.
- **`system finops`** measures what workloads use, says what they should have
  been given and can reclaim it (ADR-0129).
- **IPv6 prefixes per network** and an address for each workload (ADR-0112).
- **`system support-bundle`** writes a redacted, offline support file (ADR-0119).
- **`image scan`** reports whether a CVE is exploited and its fix, and
  `-o json` prints the report.
- **A VMfile stage can be a container: `FROM --container <image> AS <name>`
  (ADR-0113, phase P2).** It is built as `delonix build` builds a stage, with
  `RUN`, `COPY`, `ENV`, `USER` and the new `WORKDIR`, and a later stage takes
  what it made with `COPY --from=<name>`: compile in a container, ship only the
  binary in the VM. The container is removed when the stage ends. The VM's own
  lines are refused inside it, and it cannot be the last stage.

- **`--cpus elastic`: a container can use the cores nobody else is using.** It
  raises the container's ceiling to the engine's whole budget
  (`DELONIX_RESERVE_PCT`, 85% of the host); under contention the kernel divides
  the cores by `cpu.weight`, so it falls back to a share on its own. It works in
  `container run`, `container update` and as `cpu: elastic` in a manifest or a
  compose file. `DELONIX_DEFAULT_CPUS=elastic` makes it the node's answer for
  every workload that declares no CPU. **The default does not change**: without
  either, an undeclared workload still gets the lesser of one core and a quarter
  of the budget.

- **A VM hands the RAM it freed back to the host while it runs**, on Cloud
  Hypervisor and libvirt, through virtio *free page reporting*. Nothing is taken
  from the guest and its size does not change. It is on for VMs created or booted
  from now on; `DELONIX_VM_FREE_PAGE_REPORTING=off` turns it off, and a VM with a
  passed-through device or hugepages never gets it. Admission still counts the
  RAM a VM declares, not what it uses.

- **`system finops --install-timer --reclaim --apply`: idle workloads can hibernate on their own.**
  The timer that meters also carries the reclaim plan out after each sample. Opt-in: without the
  two flags it only meters, and installing it again without them turns this off.

- **`pod activate`: a whole pod sleeps when idle and wakes on any of its ports (ADR-0150).**
  `--install-units` puts a socket in front of every tcp port the pod publishes. `system finops
  --reclaim --apply` then stops the pod once every member is idle, and the first packet starts all
  of them. `pod ls` says `Asleep`.

- **A wake that finds its memory taken makes room instead of failing.** `container activate` and
  `pod activate` first put other idle workloads that opted in to sleep, then wait up to `--timeout`,
  then fail and say how much is missing. A workload that is working is never stopped for another.

- **`vm suspend`: a VM gives its RAM and CPU back and continues where it was (ADR-0151, libvirt).**
  The guest's memory goes to disk and `vm start` continues it, programs still running and with the
  same address. `vm ls` says `Suspended`. Meanwhile `vm stop` leaves it alone, `vm restart` discards
  the memory and boots, and whatever would change or copy the disk is refused (`DX-5509`).

- **The node API changes the size of a VM: `UpdateVirtualMachine` (ADR-0152).** vCPUs, memory and the
  boot disk, named by a field mask. What fits the ceilings the VM was created with is added to the
  running guest; anything else is refused unless the request says `allow_restart`. The disk only
  grows. RPCs that change the same VM now run one at a time. Run on libvirt under emulation, never
  against a guest that boots.

- **The node API serves the serial console of a VM: `Console` (ADR-0153).** Raw bytes both ways over
  gRPC, for libvirt and Cloud Hypervisor. One session per VM: a second one is refused unless it asks
  to take over. Opening a console is audited. Not yet run against a real guest.

### Changed

- **`backup create vm` carries the current disk and no longer the snapshots** of a
  Cloud Hypervisor VM, and names the ones it leaves out (#1697). Each snapshot is
  now a copy of the VM's own disk, so on ext4 it takes that much space; Btrfs and
  XFS share the blocks.
- **A TLS certificate the L7 proxy cannot load fails the `apply`** (#1694). It
  used to be accepted, and the proxy died.
- **A node carries several encrypted overlay networks, over one WireGuard tunnel (ADR-0154, first
  step).** Each network had its own interface on the same port, so the second could not come up. A
  peer now reaches only the networks that name it, and changing the peers of a network changes the
  tunnel too. Refused at create: a subnet or VNI another network of the node uses, and, on a rootless
  node, a peer without a key, which used to be accepted and never received anything. The frames on
  the wire are the same, so nodes can be upgraded one at a time.

- **`system finops` calls a workload idle only when it is idle now.** The verdict is the quiet hour
  that ends with the newest sample, where it used to be the longest stretch in the ledger, so a
  workload that has just woken is not put back to sleep. It also needs the workload's GPU to be
  quiet (NVIDIA is read; any other accelerator cannot be, and counts as busy), and it never stops a
  workload with a client connected or with samples older than 15 minutes.

- **`container prune`, `pod prune` and `system prune` keep what an activation socket will start
  again.** They removed a workload the engine itself had put to sleep.

- **A pod starts again when the node's network holder is gone,** as after a reboot. It failed with
  «ingress infra is down».

- **Activation units no longer take the node's network down.** When the first start after a reboot
  came from a socket, the holder it created was killed as soon as the proxy left. Units already
  installed need `--uninstall-units` and `--install-units` once.

- **`container rm` removes the activation units of what it removes.** They kept holding the port.

- **`vm image build --from-scratch` runs the golden recipe on the tree path
  (ADR-0113, phase P3, first slice).** Each operation of the recipe is one
  more cached layer after the floor's, the disk is made once, and no
  `virt-customize` runs the recipe. With `--offline` its commands run in a
  network namespace with nothing in it. A warm rebuild of the Debian base
  takes 78 s. The five official goldens built this way match the published
  ones file by file. The files the recipe copies in are root's, where the
  published images had the GitHub runner's uid 1001.
- **`BOOT firmware` installs grub's packages in the tree** and only runs
  `grub-install` in the appliance, which no longer gets a network. Every
  `FROM scratch` image changes this way. `vm-image.yml` no longer builds passt
  for a `--from-scratch` build. It prepares the runner for the tree instead,
  and gains a `publish` input to build and probe without pushing.

- **`vm image build` builds a `FROM scratch` stage as a tree of cached
  layers (ADR-0113, phase P1).** `BOOTSTRAP` runs in a chroot of the
  release's container image, every other line in a chroot of the tree, one
  rootless `delonix build` layer per line, and the tree becomes the disk with
  `mkfs.ext4 -d` at the end. A rebuild reuses every line that did not change,
  and two recipes with the same `BOOTSTRAP` share it. An appliance boots only
  for grub (`BOOT firmware`) and the rpm family's SELinux relabel. New
  `--no-cache` runs every line again. Rootless, the user needs a subordinate
  id range. Two differences from the old in-guest path: a `COPY` lands owned
  by root, not by the invoking user's uid, and a stray regular file at
  `/dev/null` no longer ships in rpm images.

### Fixed

- A volume namespace that is not a valid name is refused (DX-1222), and asking for one that does not
  exist no longer creates its directory.
- The warning of `delonix backup create` about volumes it leaves out named a command that does not
  exist.
- **A Ceph storage pool can be declared.** The allowlist asked every `ceph-rbd` and `cephfs` pool for
  LVM's `vg` and `thinPool`, so none was accepted. They take `cephPool`, `cephFs`, `cephUser` and
  `cephConf`, and those are refused on other drivers.
- **A volume in an LVM pool is created again with LVM 2.03.31** (Debian 13), which says «not found» in
  its JSON report and not on stderr. The engine read that as a failure and created nothing.
- A name taken in a `dir` or `btrfs` pool is refused naming the volume that holds it; it always blamed
  another engine state root.

- **The node API reaches a VM outside `default`.** `CreateVirtualMachine` put it in its namespace,
  and get, start, stop, pause, resume, snapshots and delete then answered `NOT_FOUND`; a create with
  labels failed and left the VM running. A network used only by such a VM no longer reads as unused.
  A `request_id` used for one namespace is refused for another.
- **A container that just exited no longer reads as crashed for a moment.** Its
  process was collected before its exit code was recorded, and a read in between
  answered exit 137 for a container that had exited 0. A kubelet polling then saw
  a failure that did not happen.

- **A container that runs out of memory as it starts is reported as `OOMKilled`.** The kernel could
  kill it before the engine read the counter it compares with, and the death was recorded as a plain
  error: `reason: Error` for a kubelet, and no cause in `container inspect`.

- **The kubelet of a rootless kind node can read its image filesystem.** With the
  `fuse-overlayfs` snapshotter, containerd announced an `imageFs` directory that did not exist, so
  the kubelet's eviction manager and image GC failed on every pass and `/stats/summary` answered
  500. The node now has that path, leading to where the snapshotter keeps its layers (#1334). Disk
  pressure still evicts nothing in kind mode, by design: the thresholds are upstream kind's `0%`,
  because the disk is the host's. A cluster created before this keeps the defect until it is
  created again.

- **`kubectl attach` reaches the live stdio of a pod container.** On a node
  served by `delonix-cri` it printed the log file, each line with its timestamp
  and stream tag, and dropped what `-i` sent. A container created with `stdin`
  now reads it, and `stdinOnce` closes it with the first client. It was the one
  spec of the full `critest` suite that failed. Containers already running keep
  the old behaviour until they are recreated.

- **A restarted container answers its neighbours at once** (#1700). It came back
  with the same address and another MAC, and peers kept sending to the old one:
  measured, 19 s after a `restart`, now 67 ms. The MAC is derived from the
  address, so it is predictable.
- **Networks work on a kernel without the nftables `bridge` family** (#1699),
  such as the WSL2 one, with the source-address check still enforced.
- **A Cloud Hypervisor VM with a snapshot starts again** (#1697).
- **`stack destroy` followed by `apply`, and a second `init --up`, no longer fail
  or report drift that is not there** (#1694).
- **A Kubernetes pod gets the devices it asked for.** `ContainerConfig.devices` and `CDI_devices`
  were received by the CRI and read by nobody, so a pod scheduled for a GPU ran without it and
  nothing said so. What the engine cannot give now fails the create with the reason: a missing node,
  a block device (a `volumeMode: Block` volume), read-only permissions, or a CDI name no spec
  declares. Under `workloadSecurity: baseline` raw device paths are refused, as they are for `run`:
  use the device plugin's CDI strategy.

- **`docker run` works in the foreground against `serve docker-api`**, with `-i`, `-t` and
  `--rm`, and so do `docker attach` and `docker start -a`. `POST /containers/{id}/attach` was
  refused, and `POST /containers/{id}/wait` sent its headers only at the end, while the client
  waits for them before it starts the container. `exec -t` now has a real terminal.
- **The terminal inside a container has the operator's size from its first instruction, and
  follows a resize.** `run -t` and `exec -t` set it after the command had started, so
  `stty size` could read `0 0`, and a later resize was never passed on. The API gains
  `/containers/{id}/resize` and `/exec/{id}/resize`.
- **`POST /containers/create` no longer starts the container.** The client's own `start` then
  ran a command that had already ended a second time: `docker run -d alpine sh -c 'echo ran'`
  logged `ran` twice.
- **A container list filter in the Go client's form is applied.** `{"label":{"k=v":true}}` was
  read as no filter, so `docker compose down` got every container on the machine and removed them
  all. A filter that cannot be read now matches nothing.
- **`create --restart` and a health check given to `create` reach the record**; both were lost.

- **A built VM image no longer carries the build host's resolver configuration or
  `virt-customize`'s log.**
  - `/etc/.resolv.conf.systemd-resolved.bak`: when the floor installs systemd-resolved, its
    postinst saved the `resolv.conf` the bootstrapper had copied from the build host. Every image
    from that floor carried that host's nameserver and search domain; the published Debian base
    has the GitHub runner's. The tree's finish now removes it.
  - `/tmp/builder.log`: `virt-customize` writes the output of every command it runs in the guest
    there, and the recipe's own cleanup of `/tmp` runs before the last one. On the tree path it
    held grub's install output; on the cloud-image path, the whole recipe's output. The last
    command in the guest now removes it, after the SELinux relabel.

  The images already published keep both files until they are built again.

- **A command still running when the binary is upgraded under it no longer
  re-executes a path that is gone.** `install-system` replacing
  `/usr/local/bin/delonix` during a long `delonix cluster create` left the
  command's own path as `/usr/local/bin/delonix (deleted)`, the name the
  kernel gives a replaced executable, and the second pass of `--net
  <network>` handed that to `ip netns exec`: `exec of "/usr/local/bin/delonix
  (deleted)" failed: No such file or directory`, and the kind node did not
  start. Every re-exec of the running binary, and every path written into a
  systemd unit (`boot`, `gitops`, `backup`, `system regulate`), now goes
  through `delonix_node::own_exe()`, which names the installed binary again.
  `scripts/arch_fitness.py` refuses a new raw `current_exe()` call.

- **`cluster ls` no longer shows a dead `cluster create` as `starting` forever.**
  A create that dies between booting its nodes and `kubeadm init` leaves a node
  container running with no Kubernetes in it, and `cluster ls` read that as
  `starting`, the state that means "wait": a half-created HA cluster sat there
  for 12 hours (measured 2026-12-14). The probe inside the control-plane now
  also reports a node without `/etc/kubernetes/admin.conf`, and `create` keeps
  a `create.pid` in the cluster's directory while it runs. A node without
  `admin.conf` and no live create is **`incomplete`**: `cluster ls` prints that
  state and one line under the table with the `cluster destroy` that removes
  it, and `cluster start` fails at once instead of waiting out its timeout.
  `cluster destroy` also ends with `(1 node)` or `(3 nodes)` and no longer with
  `node(s)`.
- **A rootless user without a subordinate range starts containers again.** When the
  `newuidmap`/`newgidmap` helpers were installed, every container asked them for a range of
  ids, whether or not `/etc/subuid` and `/etc/subgid` had a line for this account. Without
  one, the range came from the fallback base 100000 and `newuidmap` refused it, so no
  container started, a plain `alpine` included:
  `newuidmap: uid range [1-65536) -> [100000-165535) not allowed`. The range is now asked for
  only when both files grant one, as the image `USER` check already did. Otherwise the
  container gets the single-uid map and runs as root inside, which is what the warning for an
  image `USER` already said. Under that map the init no longer prints
  `setgroups([]) failed — are the gids inside the mapped range?` on every start: the kernel
  refuses `setgroups()` there by design (`/proc/<pid>/setgroups` is `deny`). Measured in a VM
  with a user whose lines were removed.

- **An image's owners layer is no longer stacked under an id map it was not built in
  (ADR-0125).** The layer's files are owned by host ids, and its key did not say which map
  produced them.
  - On a host with a single id, a layer was built anyway with every file root. After the user
    got a subordinate range, containers stacked it again: `/data` of `redis:7.4-alpine` was
    `0:0` and redis could not write to it.
  - The other way round, a layer built with a range was stacked under a single id, where its
    owners are nobody: `/data` was `65534` and the container's root could not write to it.

  The id map is now part of the key. A single-id map builds no layer and keeps the init's pass,
  as ADR-0125 D4 says. A finished layer no longer keeps the kernel's `work/` scratch, which
  stopped a plain removal of the layer half-way.

- **`vm image pull` and `vm image push` redraw their progress in place, one line
  per layer.** The single aggregate bar carried the whole reference in its label
  (`[vm pull] ghcr.io/ngolacloud/delonix-vm-base:debian-trixie …`, 118 columns),
  so on an ordinary terminal it wrapped, and `\r\x1b[K` only cleared the last
  row: every repaint left the wrapped row behind, and a 172 MiB pull stacked 88
  lines on a 100-column terminal. Its ETA was also invented (it assumed two
  seconds had always elapsed). Both commands, and the official base a `FROM`
  pulls, now draw the container pull's block: one line per layer of the VM
  artifact (the qcow2, and the kernel and initrd of a direct-boot image), cut to
  the terminal's width, showing `already exists` for a layer the destination
  already holds (the file on a pull, the registry on a push, which is then not
  sent again), the resumed offset when a pull continues a partial download, and
  `push complete` for an uploaded layer. Outside a terminal nothing is drawn, as
  before. The container `image push` bar keeps its single line, without the ETA
  and cut to the terminal's width.

- **A new rootless container no longer copies its image's owned files before it starts
  (ADR-0125).** The init gave each entry the image hands to a non-root owner back with one
  `lchown`, and on the overlay each one copied the entry up into the container's write layer.
  For `rabbitmq:4.0-management-alpine` that is 1554 files, 41 MB, per new container: about
  2 s on a calm disk, and 925 s before the entrypoint ran on a saturated one (a `compose up`
  gave up at 434 s). The owners are now one read-only layer per image, built once (67 s on
  the same saturated disk) and stacked by every container of that image (7.2 s), with the
  write layer down to 3 files. `system df` shows it as `image owners`, and `system prune`
  removes it with the image's layers. `delonix-cri` and `delonix-node-api` keep the old pass.

- **`system prune` reclaims unpacked layers.** To tell which layers a stopped container
  still needs, the prune read `overlay-lowers` inside every entry of `containers/`. That includes
  the registry's own files beside the container directories (`<id>.json`, `.<id>.lock`,
  `.names-NNN.lock`). Reading `<file>/overlay-lowers` failed with ENOTDIR, which was taken as
  "the lists cannot be read", so every layer was kept. A store always has those files, so no
  prune ever removed an unpacked layer. Measured in a VM: with no image and no container left,
  `system prune --all` reported nothing to remove with 28 layer entries on disk. Non-directory
  entries are now skipped, and an entry that cannot be read at all still keeps every layer.

- **Five low-severity findings of the e2e group battery of 2026-12-08
  (net, VM, fleet).**
  - `run --network N --ip <address outside the subnet>` printed the subnet
    garbled (`10.250.7.0/24.0.0/16`): the message appended `.0.0/16` to a
    prefix that was already a CIDR. It now reads `(10.250.7.0/24)`, and an
    address that is inside the subnet but reserved (its gateway, network or
    broadcast address) is named for what it is instead of «does not belong».
  - `inspect` listed `/proc/sysrq-trigger` under `readonly_paths`, but every
    container masks it with a `/dev/null` bind and the read-only pass skips
    masked paths. The default lists now say what is applied: it is listed as
    masked, and the protection itself is unchanged.
  - `vm image pull delonix-vm-base:ubuntu-24.04` — the name `vm image ls`
    prints — was looked up as the tag `delonix-vm-base-ubuntu-24.04` and
    refused. The last segment of an official repository now names that
    repository, so the listed name resolves to
    `ghcr.io/ngolacloud/delonix-vm-base:ubuntu-24.04`.
  - The SDN's Router Advertisements offered a default IPv6 route on a host
    with none, so a VM's outbound v6 went into a black hole (`curl -6` hung).
    The router lifetime is now 0 while the host has no usable default v6
    route; the prefix is still announced, so SLAAC and east-west v6 are
    unchanged.
  - `node-enroll --cn admin` with an `n1=…` token issued CN=n1 and printed
    `enrolled as CN=admin`. A `--cn` that differs from the token's identity
    is now refused before a key is generated or the token spent, as
    `serve node-enroll` refuses a `--cn` that disagrees with its CA.

- **Container exit codes follow Docker/Podman in three places, and the
  no-delegation warning stops repeating itself.** Found by the e2e group
  battery of 2026-12-08 (Low table):
  - `start` of a container that is already running answers 0, prints its id
    and says on stderr that there was nothing to start; it answered 1
    (DX-1000 «already running»). A paused container is still refused, as in
    Docker, and the Docker API still answers 304 for a running one.
  - A mistyped flag before the operand of `run`/`create`/`exec`
    (`run --no-such-flag IMG`) is a usage error, rc 2 with clap's
    `error:`/`Usage:` report, like an unknown flag on any other command; it
    answered 1, the class of a failed piece of work.
  - A command that exists but cannot be executed (`run IMG /etc`, a file
    without the execute bit) exits 126; only a missing one exits 127. Every
    `execvp` failure used to be 127, in `run` and in `exec`.
  - The seven-line warning about running rootless without cgroup delegation
    is printed in full the first time on each boot (a marker under the state
    root records the boot id), and as one line naming `system info` and
    `system doctor` on every later `run`/`start`/`restart`; it used to print
    all seven lines every time.

- **`image provenance` of an image with no provenance exits 4, and
  `image attestations`/`image sign` of a local-only image say so.** The
  first answered DX-1000 «invalid argument» (exit 1) about a perfectly valid
  argument; it is now «no such provenance cached for …» (exit 4), the class a
  script branches on. The other two asked the registry and repeated its
  «no such image … it does not exist, or it is private» about an image
  `image exists` had just confirmed. When the registry does not have it and
  the local store does, they now say that the image is only local, that
  attestations and signatures live in a registry, and to push it first
  (same exit 4 and DX number). Found by the e2e group battery of 2026-12-08
  (`semantics-provenance-class`, `semantics-attestations-local`).

- **`pod start` starts the stopped members of a pod that is partly up.**
  It called `start` on every member in order, and `start` refuses a running
  container, so with the first member up and another stopped it failed with
  «already running» (rc 1) and never reached the stopped one. It now leaves
  the running members alone, starts the others, and answers 0, as podman
  does; a pod already fully up answers 0 too and names what was running. A
  member that should start and does not still fails the command. Found by the
  e2e group battery of 2026-12-08 (finding `semantics-pod-start-partial`).

- **`plan` refuses what `apply` refuses before its first write.** `plan` did
  not run the apply's graph check, and the graph check did not know the
  container name rule `run` enforces, so a `kind: Container` named
  `../../x` was listed as `+ Container/../../x` («1 to create», rc 0) and the
  apply then failed on it. The check now refuses such a name with the run's
  own message, and `plan`, `apply` and `stack validate` share it: the plan
  exits 1 naming the refusal, and the apply refuses before creating anything
  else in the stack. Found by the e2e group battery of 2026-12-08 (finding
  `semantics-plan-vs-apply`).

- **`vm image build` refuses before downloading when a tool it needs is
  missing.** Without libguestfs the golden-recipe build fetched the ~600 MB
  cloud image and only then failed with DX-1000 («could not find the root
  partition of the base image» — `virt-filesystems` had not run at all), and
  a VMfile build pulled its base before `virt-customize` was found missing.
  Both paths now work out which host tools they will run (from the recipe,
  for a VMfile) and refuse with rc 69 before the first byte, naming every
  missing tool and each install command once. Tools the build can go on
  without (`virt-sparsify`, `virt-cat` without a `BUDGET`) are not asked
  for. Found by the e2e group battery of 2026-12-08 (finding 8).

- **`run` goes through the pull admission.** Its pull-on-miss fetched the
  image straight from the registry, past `DELONIX_SCAN_ON_PULL` and
  `DELONIX_TRUST_POLICY`: with `DELONIX_SCAN_ON_PULL=high`, `delonix run
  ubuntu:24.04` pulled and ran an image `image pull` refused, and an invalid
  value (`bogus`), which `image pull` refuses, was not even read. `run` now
  admits what it pulls the way `image pull` does.

- **The node API's container run and the CRI `PullImage` go through the pull
  admission too.** Both fetched images past `DELONIX_SCAN_ON_PULL` and
  `DELONIX_TRUST_POLICY`, because the gate lived in the CLI binary and those
  servers are binaries of their own: a pod's image pulled by the kubelet was
  never scanned nor checked for its signature. The decisions moved to
  `delonix_scanner::admission`, which the CLI, `delonix-node-api-bin` and
  `delonix-cri-bin` now share. A server never asks: an image the scan has no
  data for is refused unless `DELONIX_SCAN_ACCEPT_UNCOVERED` names it, and the
  pod reports `ErrImagePull` with the reason. Each server reads the variables
  from its own environment.

- **A trust policy that cannot be applied refuses and takes the image back.**
  A `trust.json` that is not JSON, a matching rule with no `key`, or a key
  that cannot be read stopped the pull, but the image the pull had stored
  stayed, and the next `run` of it started with no pull and no check. Those
  refusals now remove it like the others.

- **An image an admission gate refused is gone from the store.** A pull
  records the image under its tag and pinned by digest, and the refusal only
  removed the tag: the image stayed in `image ls` as `ubuntu@sha256:…`, and
  `run ubuntu@sha256:…` started it with no pull and no gate (measured on
  `ubuntu:24.04`). A refusal for an invalid `DELONIX_SCAN_ON_PULL` value
  removed nothing at all. Every refusal (trust, SBOM, scan failure,
  severity, no data, invalid value) now takes the image back, digest pin
  included; a tag that was there before the pull stays.

- **A failed `system boot enable` no longer leaves units behind.** When
  `systemctl daemon-reload` or `systemctl enable` refused, the unit files the
  run had just written stayed in the unit directory, unlinked, and the stale
  units of an earlier run had already been swept. The run now puts the
  directory back as it found it: a unit it created is removed (and disabled
  first, if systemd had enabled it), a unit it rewrote gets its old text back,
  and the sweep of stale units only runs once systemd took the new set. Found
  by the e2e group battery of 2026-12-08 (finding 7).

- **A compose `healthcheck` in exec form runs without a shell.** A
  `test: [CMD, prog, …]` was shell-quoted into a command line and run with
  `/bin/sh -c`, so on a distroless image, which ships no shell, every probe
  exited 127 and the service read `unhealthy` while it answered. Every
  project made by `init -t rust` showed it. The argv is now kept and run as
  written, as `depends_on: service_healthy` and an image's own `HEALTHCHECK`
  already did; `CMD-SHELL` and the plain-string form still go through the
  shell.

- **The `rust` template's image no longer downloads every crate again for
  each new project.** Both cargo `RUN`s of its `Dockerfile.prod` mount the
  cargo registry as a build cache, so the crates fetched once stay on the
  host for the next project and the next change to `Cargo.toml`. On a
  120 KB/s link the first `init -t rust --up` spent 6m09s of its 6m44s build
  waiting on those downloads, with cargo at 3% CPU; with the mount, a second
  new project's dependency step took 1m02s against the first one's 6m29s
  (183 MB of crates kept).

- **`serve node-enroll` works with a CA made by `node-ca init --cn`.** The
  authority took the CA's common name only from its own `--cn`, whose default
  is `delonix-node-ca`, so with any other CN and no `--cn` it signed its
  server certificate with the wrong issuer and every `node-enroll` failed. It
  now reads the CN from `--ca-cert`, and refuses a `--cn` that does not match
  it. `node-enroll` also names the cause of a failed request (a certificate
  that does not chain to `--ca` was reported as «error sending request»).

- **`container inspect` says whether the kernel enforces the container's
  limits.** Without cgroup delegation `run` warns once that memory, cpu and
  pids are NOT enforced and goes on, but the record keeps the requested
  values, so `inspect` showed `memory_max: "1686M"` and `cpus: "0.85"` for a
  process the kernel caps at nothing. Each container in `inspect` now carries
  `limits_enforced`: `true` when its process runs in a cgroup leaf of its
  own, `false` when it stayed in the caller's cgroup, `null` when it is not
  running. The requested values stay, so a start in a delegated session
  still applies them.

- **`rm -f` and `volume rm -f` of a name that does not exist exit 0.** They
  exited 4 (*does not exist*), where docker and podman exit 0, so a cleanup
  under `set -e` stopped on the first thing already gone. With `-f` an absent
  name is now skipped silently; without `-f` it is still exit 4, and an
  ambiguous name or any other failure still fails.

- **`delonix logs` shows the rotated file too.** The log shim rotates at
  1 MiB, renaming `log` to `log.1`, and `logs` (and the node API's
  `container logs`) read only `log`: with 200 000 lines retained on disk,
  `logs` showed the last 34 332, starting mid-line. Both now read `log.1`
  first and then `log`, so the output is everything the engine kept, in
  order. `--follow` still follows `log` from where the backlog ended.

- **`delonix --version` names the commit the binary was built from after a
  `git pull`.** The build script re-ran only when `.git/HEAD` changed, and on
  a branch that file names the branch and stays the same when the branch
  moves: a binary built from `78cb6dc5` after a fast-forward answered
  `commit: 90f8ad886`. It now watches the branch's own ref, asked of git with
  `--git-path`, which also finds the right files inside a git worktree, where
  `../../.git/HEAD` does not exist and made every build re-run the script.

- **A container's name resolves only on the networks it is on, to its address
  there.** The network DNS server held a single address per container and knew
  nothing about networks. A client on one network resolved a container that is
  only on another network in the same namespace, to an address it cannot
  reach, which published every network's inventory to the others. A container
  `network connect`ed to a second network resolved, from that network, to its
  address on the first one, which was unreachable too. A client now gets the
  peer's address on a network the two share, and NXDOMAIN when there is none,
  unless a `kind: Dependency` opened the peer to it. VMs, whose records list no
  networks, keep the previous answer.

- **A short name that does not exist now reads as "no such name" inside a
  container, not as "try again".** The host's systemd-resolved answers
  SERVFAIL for every single-label name by default, the network DNS server
  passed that on, and `getaddrinfo()` read it as a temporary failure
  (EAI_AGAIN), while the same lookup on the host said the name does not
  exist. A single-label name is still forwarded first, so one the upstream
  resolves (a LAN router's `nas`) keeps working; only an upstream SERVFAIL for
  a name with no dot becomes NXDOMAIN. With the upstream resolver itself down,
  such a name now reads "does not exist" instead of "try again".

- **A renamed container answers to its new name at once, in DNS and in
  `system events`.** The network DNS server kept the index it built before a
  `container rename` for up to 2 s, so a lookup straight after the rename
  missed the new name (a bare name it does not know goes upstream, which
  answers SERVFAIL) while the old one still resolved: 9 and 10 renames out of
  10, measured on two runs. The index is now rebuilt as soon as any container
  record changes. The supervisor's `die` event also carried the name the
  container had when it started; it now reads the record's current name.

- **`build` no longer runs every `RUN` on a single CPU core.** The build's work
  container took a workload's default ceiling, `min(1 core, a quarter of the
  slice)`, so on a 22-thread host each `RUN` had one core while `nproc` inside
  still answered 22, and `cargo` started 22 jobs on it. Measured on the `rust`
  template: the final `cargo build --release` took 126 s against 25 s for the
  same crate on the host. The work container now gets the engine's whole slice
  (`DELONIX_RESERVE_PCT`% of the host), as its memory ceiling already was. The
  `rust` template's image builds in 74 s instead of 357 s; `compose up` and
  `kind: Image` builds go through the same path.

- **The build cache keeps what a step changed, not a copy of the whole
  rootfs** (ADR-0122). Every `RUN` and `COPY` used to store the stage's full
  rootfs, and every hit copied it back: on ext4, 1.24 GB per step of the `rust`
  template, even for a `COPY` of one file. An entry is now a tar of the files
  the step added or changed plus the list of paths it removed, and a hit
  replays it in place. On the `rust` template: a cold build 266 s → 93 s, a
  rebuild where every step hits 142 s → 75 s (about 10 s on a settled host), a
  rebuild after a one-line edit 231 s → 59 s, and 435 MiB of cache instead of
  12 GiB. Old entries are no longer read and expire through `system prune`.

- **Every other `prune` speaks the same way as `system prune`.** `container`,
  `image`, `volume`, `pod`, `network`, `vm`, `cluster` and `builder prune`
  printed `removed: 0 image(s), 0 blob(s) …` lines, comma-joined name lists
  and `entr(y/ies)`. Each now asks with one name per line (the first ten, then
  `… and N more`) in a sentence that agrees with its count, answers with one
  aligned line per kind that went, and ends with `Freed <size>` when it
  measures one, or `Nothing to remove.`. `network prune` used to print nothing
  at all after removing; `pod prune` asked to continue before saying it had
  nothing to take; `builder prune` listed every entry's hash, which names no
  step anybody can recognise.

- **A rootless build no longer copies a stage's base or a cache hit at all**
  (ADR-0122, phase 2). Each step runs on an overlay of the stage's layers, the
  base image's own included, and what it wrote becomes the cache entry by a
  rename; a hit just stacks that entry. On the `rust` template a rebuild where
  every step hits takes 1.2 s instead of 4.7 s, and a hit on a 567 MB layer
  went from 0.5–22 s to nothing. Each `RUN` that runs now starts a container
  of its own, 0.2–0.3 s on a quiet host.

- **`system prune` says what it removed in one aligned line per kind.** It
  printed one line of thirteen counters, most of them zero, each noun with a
  `(s)`, plus separate `net:` and `state:` lines. It now lists only what went,
  folds the rest into one `nothing in: …` line and ends with the space freed.
  The confirmation lists the containers one per line, and `--dry-run` shows
  both halves of the plan the same way.

- **`build` and `init` draw one line per phase instead of one per file or
  instruction.** On a terminal, each build stage is one live line
  (`build [2/4] RUN …`) that closes with the stage's time. The `RUN` output is
  folded and shown under a step that fails. The `○` list printed before the
  build is gone. Off a terminal, or with `DELONIX_VERBOSE=1`, each instruction
  keeps its own line and its output. `init -t <template>` prints the files it
  wrote as one count, then the lockfile, formatting and git as their own
  lines; `DELONIX_VERBOSE=1` still lists every file. The `Cargo.lock` of a new
  project is resolved offline first (about 1 s instead of 3.5 to 10 s) and
  online only when that fails.

- **A network's containers no longer lose their gateway, DNS included, for up
  to a minute after another container on it restarts.** A Linux bridge whose
  address was never set takes the lowest MAC among its ports, so a container
  joining with a lower-MAC veth moved the bridge to that MAC, and a container
  that looked up its gateway meanwhile cached it. When the joining container
  restarted or was removed, the bridge moved back, and every container holding
  that cache sent to a MAC nobody had until its ARP entry expired: 9 to 45 s of
  silence, measured in four sequences out of four. Each network bridge,
  `delonix0` and the rootful uplink bridge now keep the MAC they have, and a
  bridge created by an older holder is pinned the next time a container
  attaches to it.

- **A container that serves static files no longer answers with an empty body on
  arm64** (#1094, ported to the published line in #1095). On any arm64 host —
  Apple Silicon, Graviton, Ampere, Raspberry Pi — nginx, Apache, Go's
  `http.ServeFile` and Java's `transferTo` all returned HTTP 200 with the right
  `Content-Length` and **zero bytes of body**, silently; nginx's own log said
  `sendfile() failed (1: Operation not permitted)`. `sendfile` and `fadvise64`
  sat in the `#[cfg(target_arch = "x86_64")]` extension of `allowed_syscalls()`,
  the one for legacy syscalls that exist only there — but both exist on aarch64
  as well (71 and 223, against 40 and 221 on x86_64), and absent means denied,
  which with this engine's default action is EPERM. The other 31 entries of that
  block were checked one by one against the aarch64 table: these two were the
  only ones excluded by mistake.
- **Four errors stopped stuttering `no such no such …`** (#1089/#1090).
  `Error::NotFound`'s Display is `no such {0}`, so the payload is the **noun**,
  and a payload carrying its own "no such" renders it twice: `netroute describe`
  now reads `no such route "net-a->net-b"`, `objectstorage inspect`/`rm` reads
  `no such object store 'photos'`, and `cluster network status` reads `no such
  cached kubeconfig for cluster "lab"`. `Error::NotRunning`'s text is left
  intact on purpose: `cmd/dockerapi.rs` rebuilds that error from its prefix, so
  that string is wire text for the Docker API.
- **A release no longer ends with a red job after publishing** (#1063). `main`
  became protected (PR with squash, required checks, no force-push), and GitHub
  refuses the GitHub Actions app as a ruleset exception — so `release.yml`'s last
  step, a direct `git push origin main` with the `GITHUB_TOKEN`, would fail on an
  already-published release. It now regenerates the appendix and the handbook
  facts on a `release-docs/<tag>` branch and leaves the link to open the PR in
  the job summary; it does not open the PR itself, because one opened with that
  token does not trigger CI and the required checks would never appear.

### Internal

- The script gates choose their Python interpreter **by what it can run, not by
  how new it is** (#1085/#1087, ported to the published line in #1108). `main`
  ran the eleven gates with a literal `python3`: on a machine with several
  Pythons that is whichever one comes first on `PATH`, not the one the
  dependencies were installed into — measured on macOS, where `make gates` died
  at the second gate with `ModuleNotFoundError: No module named 'tomllib'` while
  3.13 sat beside it. The search asks two questions, because one does not decide
  it: new enough for `tomllib` (3.11) **and** able to run every gate (the
  handbook-site one imports `markdown`). `make doctor` asks the same question, so
  the two cannot disagree, and `PYTHON=` still overrides.
- `README.rst` moved from the `0.1.x` line to `0.2.x` (#1073/#1074), and the
  `v0.2.1` appendix and handbook facts landed in `docs/RELEASES.md` (#1065).

---

## [0.2.1] - 2026-11-27 — a `depends_on` that names nothing is an error, not a panic

Patch on top of `0.2.0`, cut from `main` (the released line) over the **9
commits** that landed there since the tag: five user-facing fixes, and the rest
test isolation and release tooling. Nothing from `develop` that is not already a
fix of the released line comes here. Prose notes:
[docs/releases/v0.2.1.md](docs/releases/v0.2.1.md).

### Fixed

- **A compose `depends_on` that names an undeclared service is a clear error,
  not a panic** (#1060). `compose config`/`up` died with `no entry found for
  key` (exit 101) whenever the missing name sorted before the service naming it
  (`db` < `web`). `load_compose` now validates every edge after `extends:`, so
  `config`, `up`, `down`, `ps` and `logs` all refuse the file with the same
  message: `service 'web' depends_on undefined service 'db'`,
  `service 'a' depends_on itself`, or `depends_on cycle: a -> b -> a` (the path,
  where it used to say `circular depends_on involving: a, b`). Same for the
  short and the long (`condition:`) forms.
- **A cluster's node network never lands on the pod or service subnet** (#1054).
  The `dlx-<name>` network (kind mode, and `cluster kubeadm` without
  `--network`) was picked by name hash in 10.201–10.254, which contains
  kubeadm's default podSubnet 10.244.0.0/16: about one name in 55 fell there,
  and the API then hung from the host. The allocator now avoids the cluster's
  ranges; an existing network on top of one is refused with DX-1704 before
  anything is created, and kind mode checks its CIDRs against the engine's
  other networks, as `cluster kubeadm` already did.
- **`run -d --rm` removes the container when it exits** (#1051). The supervised
  path returned before the `--rm` branch, so the container stayed listed as
  `Exited` with its record and directory. `stop`/`kill` of a `-d --rm`
  container now succeed instead of exiting 4, and `--rm` with a `--restart`
  policy other than `no` is refused, as in Docker.
- **`stack init -t django --up` becomes healthy** (#1050). The launcher puts
  `/app` on `sys.path` before the in-process migrate; `os.chdir` alone did not,
  and the container restarted on `ModuleNotFoundError: No module named 'config'`.
- **The docs stop teaching `vm build`** (#1043), retired in #772: 32 files now
  say `vm image build`, and `docs_cli_gate` covers those folders.

### Internal

- `delonix-sdn` tests that resolved the ambient root without the test lock
  wrote into another test's temporary root; resolving it unpinned now fails
  every run (#1046).
- The scaffold unit tests no longer run the host's package manager against the
  network (#1055).
- The release gate ignores the check-runs of the run that is asking, which
  read as red when the dispatch sat on the tag's commit (`e126a878`), and the
  generated `docs/RELEASES.md` header is in English (#1043).

## [0.2.0] - 2026-11-22 — the container network is isolated by default, and the node is operable from outside

First **minor** of the Delonix line: 102 commits since `0.1.2`. Under the
pre-1.0 policy a minor may break contracts; this one breaks exactly one, below.
Prose notes: [docs/releases/v0.2.0.md](docs/releases/v0.2.0.md).

### BREAKING

- **A bare `run` no longer shares the host's network namespace.** It gets its
  own, with an outbound uplink: `slirp4netns` when rootless, a shared `dlxnat0`
  bridge (`10.88.0.0/16`) with NAT egress when rootful. `--net host` opts back
  into sharing; `--net none`, `--net <network>` and pods are unchanged, and `-p`
  still adds host port forwards. A container created before this release keeps
  the host netns — `start` reconstructs the mode from the record.
- **And a `kind: Container` with no `network:` means the same thing**, which it
  did not when the change above first landed: the declarative default stayed
  `host` while `run`'s became `private`, so one field meant opposite things
  depending on which door read it. Measured: a hand-made `container run -d`
  against a manifest declaring it planned `network: private → host`, a REPLACE —
  destroy and recreate a container that was already running — so adoption was
  impossible without `--replace`. The declarative default is now `private`
  (`docs/schema/v1/delonix.json` carries it). **A manifest that does not name a
  network changes behaviour**: declare `network: host` to keep sharing. A `Pod`
  is unchanged. One welcome consequence: a `GitOpsSource` may now declare a
  container without naming a network — the guard exists to keep a repo off the
  HOST's network, and an unnamed one is no longer on it.

### Added

- **Node contract over TCP with mutual TLS** (ADR-0096), plus fleet operability
  A2–A6 (ADR-0099): enrollment, authorization, generation, watch and scheduling.
- **SPIFFE node identity** (ADR-0102, phase H0): the X.509-SVID chain, key and
  trust bundle as rustls material, so an external authority can be the issuer.
  Foundation only — no resident process, no rotation loop. `AttestWorkload` RPC.
- **Warm plane** (ADR-0095): pre-loaded runners behind an isolated path, with
  per-image CRI warming and asynchronous refill, after a per-phase profile of
  the cold start found `pre_spawn` dominant.
- **OCI runtime root conformance**: the 5-set capability model, seccomp and the
  stdio plumbing the validation suite reads — 19 → 32 passing assertions.
- **CNCF compatibility campaign foundation**: `tests/interop` and a generated
  `docs/compatibility` matrix.
- **`exec` parity**: `-d/--detach`, `--env-file`, and a `--privileged` scoped to
  the call.
- **Docker-style help**, grouped by command and by flag (#1020).
- **`vm logs`** with `--capture-serial`; **`vm create --distro`**; distroless by
  default with a labelled fallback.
- **TCP `/metrics` listener** for the management API (`DELONIX_MGMT_METRICS_ADDR`).

### Fixed

- `exec -u` loads the supplementary groups from `/etc/group`; `exec -w` on a
  missing directory aborts with rc 126 instead of landing the process in `/`.
- The positional split keeps container flags written after the image, and a
  mistyped flag is no longer consumed as the image or container name — which
  used to send a typo to a public registry.
- `--wait` recognizes the CLI's own probe (`--health-cmd`/`http`/`tcp`);
  `--pid host` starts rootless; `--pod` joins the pod's netns by name.
- `RemoveImage` is idempotent (CRI-F1) and `exec setgroups` tolerates EPERM
  (CRI-F2).
- Egress uses the `inet` family and a per-architecture BPF (#438); the cgroup
  leaf is removed under `--cgroup-parent` (#812); a repeated container name in
  another namespace is a conflict, not "already exists" (#824).
- **A `slirp4netns` with no published ports is no longer un-reapable.** The
  api-socket was passed only when there were ports, and it is not merely how
  ports are published — it is the only ownership token the process carries, so
  one of ours whose supervisor died could never be claimed, and the refusal was
  right (`slirp4netns` is not our binary; rootless Podman spawns it with the
  same argv). It leaked one process per container: measured, a chaos run left 19
  on a clean host while `net netns down` answered "torn down". The socket is now
  unconditional, `net netns down` reaps and says how many, and the `rm` of a
  port-less container reaps its own instead of waiting for the next teardown
  (#1035, #1036). With the bare `run` now getting a netns of its own, every
  container has such a slirp — which is what made this worth the release.
- **A `TMPDIR` long enough to overflow `sun_path` refuses `-p` instead of losing
  the publish in silence.** With a 134-byte socket path, `run -d -p 43225:80`
  answered rc 0, `container port` printed the mapping and `ss` showed nothing
  listening: the publishing loop sits behind `if let Some(sock)`, a guard that
  was safe only while "no socket" meant "no ports". It now refuses before
  starting anything, naming the length, the limit and the remedy; with nothing
  to publish the same path still starts, warning that the slirp carries no
  ownership token.

### Security / Hardened

- `CapInh`/`CapAmb` asserted, `recv_fd` hardened, and the children's credentials
  and `dup2` tightened (P3-1/P3-2).
- The anti-spoof `forget`+`add` became a single `nft` transaction (P3-3).
- The `--gpus dri` glob delivers device nodes only — `by-path` is a directory,
  and it used to be replaced by an empty regular file.

### Dependencies

- `url` 2.5.9 closes **RUSTSEC-2026-0592**; three `deny.toml` ignores that
  matched no crate were removed, each having met the exit condition its own
  comment described.

### Docs

- The gate drift on `develop` was paid rather than absorbed: 119 lines
  translated in three reports, and two counters corrected where they measured
  the sentence describing the rule instead of code.
- A `.mailmap` joins the owner's six identities into one, and a versioned
  `commit-msg` hook refuses AI attribution trailers.

## [0.1.2] - 2026-11-18 — zero-vuln supply-chain, VFIO/platform hardening and CLI parity

Patch on top of `0.1.1`: **additive** on the CLI/API/JSON/schema surface. The
exceptions are **deliberate security hardenings** (VFIO passthrough and the
platform base) that now **reject** what used to be permissive — more
restrictive, never less secure.

### Added

- **Docker/Podman CLI parity:** docker-style per-layer `pull` progress (#1009);
  log capture on *foreground* runs (#1008); forced TTY on `run` and `--disk-size`
  on `vm create` (#1007); *preflight* warning for `EXPOSE` < 1024 in rootless
  `--net host` (#1011, #1014).
- **Kernel-native axis (KRN-0001..0006):** nativization base and backlog (#1013).
- **Reproducible `init`:** lockfile on `init`, per-stack-class e2e and secret
  generation for the WordPress template (#1019).

### Security / Hardened

- **VFIO passthrough (V3-V5):** device allowlist, **non-silent** failures and a
  raw-XML *gate* on passthrough (#1016).
- **NgolaCloud platform base (W1-W4):** hardening + VM/storage audit (#1015).

### Dependencies

- **Dependency review (phases 1-3):** `cargo audit` **8 vulnerabilities →
  0**. `serde_yaml` → `serde_norway`; `ratatui` 0.29 → 0.30 (removes the
  *unsound* `lru` and `paste`); removal of unmaintained crates from the tree;
  maintenance within the *caret*. Zero observable behavior change.

### Docs

- **"Production readiness"** section in the README and on the site's *landing*
  page (#1018).
- Live re-measurement after the dependency review: no regression in startup,
  density or recovery (`reports/production-readiness-2026-11-18/`).

---

## [0.1.1] - 2026-11-12 — parity, live catalog, rootful CRI and supply-chain

Patch on top of `0.1.0`: everything **additive**, **without breaking any
contract** of CLI/API/JSON/schema. Prose notes in [docs/releases/v0.1.1.md](docs/releases/v0.1.1.md).

### Added

- **Docker/Podman CLI parity:** `volume export/import/mount/unmount` +
  `exists/prune`; `network reload/prune/exists`; `container export/mount/unmount/
  clone/checkpoint/restore`; `image build/diff/tree/search/import/history/untag`;
  `pod ps/exists/prune/kill/pause/unpause/stats/top/inspect`; root shortcuts
  `search/import/export/history/untag` and `buildx/builder/bake/checkpoint` shims.
- **Live Kinds catalog (ADR-0086):** `kind: Config` (the plaintext sibling of
  `Secret`), `kind: IPAddress` (reservation from an `IPPool`), `kind: Snapshot`
  (convergent snapshot of `VM`/`Volume`); catalog v1 and v2 on top of the
  restructured engine.
- **Supply-chain:** in-toto attestations (**SLSA v1** provenance + SPDX **SBOM**)
  published through the **OCI 1.1 Referrers API** with a `sha256-<hex>` tag
  fallback; `scan --policy`/`--compare-to` and CI gating; policy-based trust on
  signature admission.
- **Kubernetes interoperability:** `cluster kube play` and `kube generate`.
- **Compose:** `${VAR}` interpolation (with `.env` and braces).

### Changed

- **Rootful CRI conformance:** `rshared` propagation (ADR-0093), per-pod PID
  namespace anchored by `pause` (ADR-0092) and shared-PID on the root-CNI,
  `localhost/…` AppArmor normalization and seccomp with explicit opt-in.
- `perf(linux)`: `ldconfig` is skipped on **musl/scratch** rootfs (no
  `ld.so.cache`).

### Fixed

- **`boot.rs`: valid systemd `Restart=`** — the Delonix policy
  (`unless-stopped`/`always` → `always`, `on-failure[:N]` → `on-failure`) is no
  longer written as an invalid specifier that systemd ignored.
- **`cluster create`: load-aware node wait** — a live node gets an extension
  under contention; a dead node fails immediately (no longer aborts the cluster
  over one slow node).
- **OCI:** whiteout confined to the layer directory via shared `scoped_resolve`
  (symlink escape), own scratch per concurrent unpack.
- **linux/CRI:** cgroup applied before the workload (non-userns); VM
  `move_namespace` writes the record before moving the overlay; the CRI *Streamer*
  tolerates Mutex *poisoning*; OOM/cgroup, `clone3` and `cmsghdr` hardening.

---

## [0.1.0] - 2026-10-28

First release of Delonix.

### Added
- `CHANGELOG.md` and [VERSIONING.md](VERSIONING.md), the pre-1.0 compatibility
  policy.
- The `rust` template (axum/tokio) in `delonix init`.
