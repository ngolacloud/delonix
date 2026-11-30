==============
Delonix Engine
==============

.. image:: https://img.shields.io/github/v/release/ngolacloud/delonix?label=release
   :target: https://github.com/ngolacloud/delonix/releases/latest
   :alt: Latest release
.. image:: https://img.shields.io/github/actions/workflow/status/ngolacloud/delonix/ci.yml?branch=main&label=CI
   :target: https://github.com/ngolacloud/delonix/actions/workflows/ci.yml
   :alt: CI status
.. image:: https://img.shields.io/github/license/ngolacloud/delonix
   :target: https://github.com/ngolacloud/delonix/blob/main/LICENSE
   :alt: License

A **daemonless, rootless-first, kernel-native** container and microVM **engine**,
written in Rust — *the open-source engine at the foundation of the Delonix
platform.* It creates and manages Linux containers directly through namespaces,
cgroups v2 and nftables — no supervising daemon, not even a monitor per container
— plus declarative microVMs on Cloud Hypervisor or libvirt/KVM. It is homologous
to Docker/Podman, with **rootless operation as a first-class design goal** rather
than an afterthought, and it ships its own Kubernetes CRI so a ``kubelet`` can
talk to it with no containerd in between.

:Docs: https://ngolacloud.github.io/delonix/
:Contributor handbook: https://ngolacloud.github.io/delonix/handbook/ (English, Português de Angola, Français)
:Rust tutorial: https://angolardevops.github.io/delonix-rust-tutorial/ (Português de Angola — Rust, containers, OCI/CRI and a from-scratch rootless runtime)
:Repo: https://github.com/ngolacloud/delonix

----

What Delonix actually is
========================

An **execution engine** — not a low-level OCI *runtime* (that is ``runc``/``crun``)
and not a platform. It is the layer that creates, runs, networks, protects and
stores containers and microVMs on one node, and that *is* a Kubernetes node while
doing it. What normally means assembling Docker plus containerd plus a CNI plus a
hypervisor plus Terraform, done from one binary, with no daemon and no root.

**What it does, concretely**

- **Runs containers by talking straight to the kernel** — ``clone()``, namespaces,
  cgroups v2, ``pivot_root``, seccomp, capabilities. No residing process: every
  command is an ephemeral process that speaks to the kernel and exits, state is
  JSON under ``$DELONIX_ROOT``, and a detached container gets a short-lived
  supervisor (the same model as ``conmon``) — which is what makes its exit code
  knowable and runs its health probe without systemd.
- **Brings a rootless SDN of its own** — a holder network namespace, the
  ``delonix0`` bridge, one shared ``slirp4netns`` and nftables: port publishing by
  DNAT, a per-container L4 firewall, namespace isolation, a VXLAN/WireGuard
  overlay between nodes, internal DNS (``<name>.<namespace>.delonix.internal``), an
  L7 reverse proxy and an L4 service VIP with readiness. Because the dataplane does
  not belong to the process lifecycle, ports, volumes and networks swap **hot, with
  the PID unchanged** — the structural difference from Docker.
- **Runs declarative microVMs** — ``kind: VirtualMachine`` over a pluggable
  ``VmBackend``: Cloud Hypervisor, libvirt/KVM, or a remote Proxmox VE node. With
  per-instance cloud-init, system checkpoints, pause/resume, and its own golden
  images and appliances (``delonix vm image build``).
- **Is a Kubernetes node** — it serves its own CRI to a ``kubelet``, with no
  containerd in between, and ``delonix cluster kubeadm`` provisions the VMs,
  prepares the hosts over SSH, runs ``init``/``join``, puts HAProxy in front for
  HA and installs a pod-network profile (Cilium, Calico or Flannel).
- **Converges declarative infrastructure without a state file** — 34 Kinds across
  seven API groups, ``delonix stack plan``/``apply``/``destroy`` with a three-way
  diff against the ``delonix.io/last-applied`` stamp on the resource itself,
  ownership by label, hot convergence, ``delonix drift``, and a GitOps pull pass on
  a systemd timer.
- **Reaches third-party infrastructure through typed ports** — Proxmox VE (VMs,
  SDN, system containers, per-VM firewall), TrueNAS (datasets, quotas, exports),
  OPNsense (perimeter firewall), PowerDNS; and storage pools on btrfs, ZFS,
  LVM-thin and Ceph.
- **Speaks the ecosystem's protocols** — ``docker-compose.yml`` natively
  (``delonix compose up``), a published subset of the Docker Engine API
  (``delonix serve docker-api``), and a Model Context Protocol server
  (``delonix mcp serve``) for AI agents.

**The size of it**

.. list-table::
   :header-rows: 1
   :widths: 24 76

   * - Dimension
     - Measured in this tree
   * - Rust
     - **392 788** lines across 41 workspace members (35 library crates + 6
       binaries) — the layer-by-layer census is generated into
       `reports/architecture.md <reports/architecture.md>`_
   * - Tests
     - **4 360** ``#[test]`` / ``#[tokio::test]``
   * - CLI surface
     - **272 of 280** leaves executed *and asserted* by the E2E battery
       (``scripts/cli_exec_trace.tsv``, 2026-10-22)
   * - Decisions
     - **107** ADRs, **313** documentation pages
   * - CI
     - **21** jobs, running **23** of the repository's gate scripts
   * - Kubernetes
     - **79 of 103** upstream ``critest`` specs — see `Kubernetes CRI conformance`_

**Measured, not asserted.** The doctrine this repository runs on is that only the
*verified effect* counts — ``exit 0`` is not enough. The benchmarks measure the
bench before they measure the engine, and refuse to publish when the machine's
contention would contaminate the number. Every "supported" in the capability
catalogue has to cite the evidence that exists, or it stays ``partial``
(``delonix provider ls``). The gates are ratchets: they fail when the debt rises
**and** when it falls without the baseline falling in the same commit. And
``reports/`` carries dated measurements with what failed written out in full,
rather than a summary of what went well.

**And the honest verdict.** This is a ``0.2.x`` line, with one maintainer. The
``delonix-runtime`` line (v1.0.0 … v5.1.1) is frozen history and the Delonix line
opens at ``0.1.0`` — a new line, not a regression (see
`VERSIONING.md <VERSIONING.md>`_). **GO** for a single node without failover:
development, CI, edge, and a *Kubernetes node without Docker*, where the
daemonless/rootless model and the integrated CRI are a real advantage today.
**NO-GO** as a drop-in Docker/Podman replacement for high-criticality production —
not because of a benchmark, but because the operational guarantees are not proven
yet. Each gap is tracked with its way out in `Production readiness`_, and a good
part of the surface — the privileged and remote paths above all — is ``partial`` in
the engine's own capability matrix rather than claimed.

----

**Get started in one command** — the binary *and* every runtime dependency on
the host (Debian/Ubuntu, Fedora/RHEL, openSUSE, Arch):

.. code-block:: bash

   curl -fsSL https://github.com/ngolacloud/delonix/releases/latest/download/install.sh | bash

Then a container — rootless, no daemon, no root:

.. code-block:: bash

   delonix container run -d -p 8080:80 nginx && curl localhost:8080

Why it's different
==================

.. list-table::
   :header-rows: 1
   :widths: 22 26 26 26

   * -
     - Docker
     - Podman
     - Delonix
   * - Daemon
     - ``dockerd`` (root)
     - none (a ``conmon`` per container)
     - none — a short-lived supervisor per container (same model as ``conmon``),
       which is what makes a detached container's exit code knowable
   * - Rootless
     - opt-in
     - yes (a slirp/pasta per container)
     - default — one shared ``slirp4netns`` + an nftables ingress
   * - VMs
     - —
     - ``machine`` (for itself)
     - first-class declarative microVMs (Cloud Hypervisor / libvirt)
   * - Kubernetes
     - —
     - —
     - own CRI + ``kubeadm`` bootstrap from scratch (``delonix cluster``).
       Conformance is **measured and published**: 79/103 specs of the upstream
       ``critest`` — see `Kubernetes CRI conformance`_
   * - Health checks
     - continuous
     - continuous (needs systemd timers)
     - continuous, **without systemd** — the detached container's own supervisor
       runs the probe
   * - Custom seccomp profiles
     - yes
     - yes
     - yes (OCI JSON), and a profile it cannot fully express is **refused**,
       never silently downgraded
   * - Firewall
     - basic
     - basic
     - per-container L4 (``ingress``/``egress``) + declarative ``kind: NetworkPolicy``
   * - Observability
     - ``stats``
     - ``stats``
     - eBPF per-container flow accounting (``delonix net flow``)
   * - Resource limits, rootless
     - n/a (daemon is root)
     - needs a delegated cgroup
     - needs a delegated cgroup — see `Resource limits need a delegated cgroup`_

The problem it solves
=====================

Running the whole cloud-native unit — a container, a pod, a microVM, a Kubernetes
node, declarative infrastructure, a signed supply chain — usually means
assembling several tools, each with its own daemon, its own root, and its own
configuration surface. Podman already showed that containers and pods need
neither a daemon nor root; Delonix takes that same stance all the way up to the
node: the one rootless, daemonless binary that runs a container **is** a
Kubernetes node (it serves its own CRI) and **runs microVMs**.

- **Docker** carries the Kubernetes lineage but is bound to a root daemon, and
  stops at the container — a shared kernel.
- **Podman** is daemonless and rootless, but stops at the container and the pod.
- **Delonix** keeps Podman's stance — no daemon, rootless by default — and adds a
  conformant Kubernetes node and first-class microVMs, from the same binary.

The differentiator is **architecture, measured** — not a benchmark win:

- A **Kubernetes node without Docker**: ``delonix cluster`` bootstraps with
  ``kubeadm`` on Delonix's own CRI; conformance is reproducible at **79 of 103
  upstream ``critest`` specs** (v1.36.0). Most of the remaining specs need
  ``CAP_MAC_ADMIN`` in the *initial* user namespace, which Docker and Podman also
  fail rootless. See `Kubernetes CRI conformance`_.
- **microVM isolation** — a separate kernel — for workloads that need more than a
  namespace, declared the same way as a container.
- Container start in its default config is **91 ms**, against Docker's 208 ms and
  Podman's 268 ms (median of 10, one machine). The honest other side is in the
  same table: with isolated per-container networking the figure rises to ~216 ms
  (a tie with Docker) and ~344 ms when the network plane is built from cold — the
  *secure* path is the slower one, and it is the first item on the optimization
  list. See `docs/measured-comparison.md <docs/measured-comparison.md>`_.

What it is **not**: a young line (``0.2.x``), without Docker's or Podman's
ecosystem, registry reach, or years of production hardening. The pitch is not
"faster than Docker" or "better at everything" — it is the **integrated,
daemonless, rootless path from a container to a production Kubernetes node with
VM-grade isolation, without stitching half a dozen tools together**.

Install
=======

One command — installs the binary **and** everything the runtime needs on the
host (slirp4netns, uidmap/subuid ranges, nftables, VM backend), so a fresh
machine is fully functional with no manual steps. It is **runtime only** — no
toolchain, no editor. Works on Debian/Ubuntu, Fedora/RHEL, openSUSE and Arch
families (uses ``sudo`` for packages):

.. code-block:: bash

   curl -fsSL https://github.com/ngolacloud/delonix/releases/latest/download/install.sh | bash

The **VS Code extension** is a separate, optional installer (it needs no root
and is not a runtime dependency) — see `Manifests`_:

.. code-block:: bash

   curl -fsSL https://github.com/ngolacloud/delonix/releases/latest/download/install-vscode.sh | bash

The installer detects your hardware (CPU features, RAM, disk, GPU) and picks
the best binary for it — on x86-64, an ``x86-64-v3`` (AVX2) build on modern
CPUs and the generic ``x86-64`` everywhere else; on ``aarch64`` (arm64), the
single native build — and applies the kernel tuning that containers,
Kubernetes and VMs need (inotify limits, ip_forward, ``br_netfilter``,
``overlay``/``tun`` modules, ...).

Before installing anything it **verifies the release**: ``SHA256SUMS`` is
checked against its minisign signature with the public key embedded in the
installer (``minisign`` is installed if missing, and a missing tool or a bad
signature **aborts**), and every downloaded binary is then checked against
that ``SHA256SUMS``. The script itself, run as ``curl … | bash``, is not
covered by this — download it first and check it against the signed
``SHA256SUMS`` if that matters to you (see
`docs/SECURITY-RELEASES.md <docs/SECURITY-RELEASES.md>`_).

Flags (pass after ``bash -s --``):

- ``--no-vm`` skips the microVM stack; ``--no-tune`` skips kernel tuning.
- ``--vm-provider <libvirt|cloud-hypervisor>`` is the node's default VM
  provider (default ``libvirt``), written to ``/etc/delonix/providers.yaml``
  (``~/.config/delonix/`` with ``--user``) only when that file does not exist
  yet — an existing file, written by hand or by your provisioning, is never
  rewritten. A Proxmox VE node is added to that same file (ADR-0054).
- ``--no-gpu`` skips accelerator setup (the NVIDIA CDI spec, the ``render``
  group). It is on by default and does nothing on a host without a GPU.
- ``--no-delegate`` does not write the cgroup delegation drop-in for
  ``user@.service``. Without delegation ``-m``/``--cpus``/``--pids-limit``
  are inert; the installer already skips the drop-in when the distribution
  delegates ``cpu`` on its own.
- ``--no-binary`` configures dependencies and the host only, keeping the
  ``delonix`` already installed.
- ``--with-cri`` also installs ``delonix-cri`` (Kubernetes node).
- ``--low-ports`` allows publishing ports below 1024 (see below).
- ``--with-image-build`` installs what BUILDING VM images needs
  (libguestfs, a DHCP client for its appliance) and makes
  ``/boot/vmlinuz-*`` readable — that last step lowers a host security
  boundary, which is why it is opt-in and says how to revert it.
- ``--production`` raises the limits a busy node hits under load: conntrack
  table and hash size, ARP table, ephemeral ports, backlogs, pids, file
  descriptors, and ``LimitNOFILE``/``TasksMax`` on ``user@.service``
  (rootless containers are its children). Written to
  ``/etc/sysctl.d/99-delonix-production.conf`` and a drop-in.
- ``--performance`` applies, without asking, the CPU performance mode
  (governor, EPP, power profile), transparent hugepages in ``madvise`` plus
  irqbalance, and a disk GC timer (``system prune --auto`` at 75% full,
  never touching volumes). Without it — and without ``--no-performance`` —
  the installer ASKS for each (Enter = yes); with no terminal the answer is
  no. The CPU and hugepage settings live in ``delonix-performance.service``,
  which restores the boot-time values on stop:
  ``systemctl disable --now delonix-performance`` reverts them.
- ``--insecure-skip-signature`` skips the signature check — only for
  debugging, or a release from before signing existed. You lose the only
  proof that the binary came from this project.
- ``--user`` installs to ``~/.local/bin``; ``--version vX.Y.Z`` pins a release.

Publishing port 80 or 443 (``-p 80:80``) needs ``--low-ports``:

.. code-block:: bash

   curl -fsSL .../install.sh | bash -s -- --low-ports

Without it, ``-p 80:80`` is refused — the host-side bind is done by
``slirp4netns`` as your unprivileged user, and the kernel reserves ports below
``net.ipv4.ip_unprivileged_port_start`` (1024 by default). Rootless Podman and
Docker hit the same wall. The flag is **opt-in** because it lowers that
threshold to 80 for the *whole host*: from then on any local program can bind
80-1023. On a workstation that is a fair trade; on a shared or production
machine, the alternative that lowers nothing is a root-owned proxy on port 80
(nginx/haproxy/systemd socket activation) forwarding to a high port. It writes
``/etc/sysctl.d/99-delonix-lowports.conf`` — delete it to revert.

Manual alternative (binaries only — you install the runtime deps yourself).
``delonix`` is one of four binaries: ``delonix mcp`` runs ``delonix-mcp``,
``delonix serve api`` runs ``delonix-mgmt`` and ``delonix serve cri`` runs
``delonix-cri``, each looked up next to ``delonix`` first and then on the
``PATH``, and a server from another release refuses to start. Without them
those three commands refuse; everything else works with ``delonix`` alone. Check the signature and the checksums before
installing — the public key is the ``MINISIGN_PUBKEY`` line of the release's
``install.sh`` (take it from a copy you already trust, not from the same
download you are verifying):

.. code-block:: bash

   BASE=https://github.com/ngolacloud/delonix/releases/latest/download
   ARCH=x86_64      # or aarch64
   cd "$(mktemp -d)"
   for f in SHA256SUMS SHA256SUMS.minisig \
            delonix-$ARCH-linux delonix-mcp-$ARCH-linux delonix-mgmt-$ARCH-linux; do
     curl -fsSLO "$BASE/$f"
   done
   minisign -Vm SHA256SUMS -P '<MINISIGN_PUBKEY from install.sh>'
   sha256sum -c SHA256SUMS --ignore-missing
   install -m 0755 delonix-$ARCH-linux      ~/.local/bin/delonix
   install -m 0755 delonix-mcp-$ARCH-linux  ~/.local/bin/delonix-mcp
   install -m 0755 delonix-mgmt-$ARCH-linux ~/.local/bin/delonix-mgmt
   echo 'source <(delonix completion shell bash)' >> ~/.bashrc

Add ``delonix-cri-$ARCH-linux`` the same way for a Kubernetes node.

On macOS
--------

Delonix is a Linux-kernel engine: namespaces, cgroups v2, nftables and
``pivot_root`` have no equivalent on XNU, so there is nothing to port
(``ADR-0036``). What runs on macOS is a host-native client that boots a Linux
guest on Apple's Virtualization.framework and forwards engine commands into it —
the shape ``podman machine``, Colima and Lima all take, because it is the only
one there is.

.. code-block:: console

   $ delonix machine doctor     # checks the host, changes nothing
   $ delonix machine init       # fetches, boots and provisions the guest
   $ delonix container run --rm alpine echo hello

Any command that is not ``delonix machine …`` is forwarded into the guest, and
its exit code comes back unchanged — so a script reads the same on both
platforms. The container runs on the guest's kernel, not on macOS.

Requires macOS 13+ (measured on 15.5, Apple M4) and the Command Line Tools;
Xcode is not needed. Full guide, including the code-signing entitlement the
hypervisor demands: `docs/macos.md <docs/macos.md>`_.

Quickstart
==========

.. code-block:: bash

   # a web service on host port 8080 — no root, no daemon
   delonix container run -d --name web -p 8080:80 nginx
   curl localhost:8080

   delonix container stats            # CPU / memory / PIDs (cgroup v2)
   delonix container logs -f web      # follow logs
   delonix container update web --publish-add 9090:80   # hot re-publish
   delonix container stop web         # the port closes by itself
   delonix container start web        # restart with the same state

Highlights
==========

- **No daemon.** Every command is an ephemeral process that speaks straight to
  the kernel (``clone()``, namespaces, cgroups v2, ``pivot_root``) and exits.
  State lives as JSON under ``$DELONIX_ROOT``; opportunistic reapers sweep
  orphans (a slirp with no target, a hostfwd with no container).
- **Rootless SDN.** A single holder network namespace + ``delonix0`` bridge +
  one shared ``slirp4netns``, with nftables DNAT for port publishing. Because a
  published port is *dataplane state, not container state*, ports and volumes can
  be swapped **hot**, without restarting the container.
- **Real pods.** ``kind: Pod`` and ``delonix pod`` run N containers as one unit,
  sharing the pod's network namespace (same IP, ``localhost`` between them), IPC
  and UTS — a Kubernetes-style pod, rootless (PID sharing is a follow-up).
- **Declarative microVMs.** ``kind: VirtualMachine`` on a pluggable ``VmBackend`` (Cloud
  Hypervisor or libvirt), with per-instance cloud-init and libvirt system
  checkpoints (``vm snapshot``/``restore``), and ``vm pause``/``unpause`` to
  suspend vCPUs with memory intact. A remote Proxmox VE node plugs in as a third
  backend (see `Remote providers`_), and ``delonix provider ls`` says what each
  backend can do on this host, with the evidence for every "supported".
- **Networks beyond the node.** ``kind: NetworkZone`` declares a zone and its
  vnets on Proxmox's own SDN, ``kind: NetworkGateway`` puts aliases and rules on
  a perimeter firewall (OPNsense, ADR-0051), and ``kind: IPPool`` is a ledger of
  host addresses that routes claim instead of binding to loopback.
- **An admission ceiling as code.** ``kind: RuntimePolicy`` (group
  ``security.delonix.io``) is the node's own limit — refuse ``--privileged``,
  host networking, ``:latest``, unlisted registries, device passthrough —
  checked by ``container run`` and ``vm create`` before anything is created.
  ``apply`` converges it like any Kind, but dropping it from the manifest does
  not remove it — only ``policy unset`` does.
- **One workload model.** ``kind: Workload`` (``spec.type: container | vm |
  pod | microvm``) is a single declarative object that lowers to ``Pod``,
  ``VirtualMachine`` or ``Container`` at load time,
  and ``delonix workload ls/describe/stop/rm`` manages containers **and** VMs
  from one imperative surface.
- **Structured output.** ``-o json`` on every list command emits stable,
  language-independent field names — ``delonix workload ls -o json | jq`` is the
  automation path.
- **IaC that converges, with no state file.** ``stack plan``/``apply``/
  ``destroy``, three-way diff against ``delonix.io/last-applied`` on the
  resource itself, ownership by label, hot convergence with the PID unchanged,
  and a fail-closed refusal for anything needing a recreate. The manifest schema
  is generated from the code and covered by the semver promise since v1.0.0 —
  what is stable and what is not is spelled out in
  `docs/cli-stability.md <docs/cli-stability.md>`_.
- **One command to start.** ``delonix init`` looks at the directory, says what it
  detected and why, and dispatches to ``stack init``/``vm init`` with the right
  template — or tells you to keep your ``docker-compose.yml``, which already runs
  natively under ``delonix compose up``.
- **Network storage.** A ``kind: Volume`` with an ``nfs:``/``cifs:``/``webdav:``
  block mounts a share from a NAS (TrueNAS/Synology/Samba/Nextcloud) as a named
  volume, k8s-PersistentVolume style. (``kind: Storage`` said the same thing a
  second way and was removed in v0.65.0; writing one is refused by name.)
- **Firewall as code.** A unified ``ingress``/``egress`` command surface and
  declarative ``kind: NetworkPolicy`` manifests (k8s shape,
  ``direction: ingress``/``egress``) that compile to nftables — plus a
  separate ``kind: Ingress`` for k8s-style L7 HTTP routing (host/path →
  backend service), not to be confused with the L4 firewall.
- **eBPF observability.** ``delonix net flow`` attaches tc/clsact classifiers to the
  SDN veths for live per-container traffic — activating only when it has the
  capability, degrading silently to veth counters otherwise.
- **Kubernetes, end to end.** A CRI server (``delonix-cri``) and
  ``delonix cluster kubeadm`` provision VMs and bootstrap a real cluster whose
  node runtime *is* Delonix. Conformance is measured, not asserted — see
  `Kubernetes CRI conformance`_.
- **Health checks without a daemon.** ``--health-cmd`` and friends, with the
  ``STATUS`` column showing ``Up 21 seconds (healthy)``. The probe is run by the
  detached container's **own supervisor** — no fleet-wide process, and no
  systemd timers (which rootless Podman needs for the same thing). ``run
  --wait`` blocks until the image's ``HEALTHCHECK`` passes, replacing the
  ``until curl …; do sleep; done`` everyone ends up writing badly.
- **Custom seccomp profiles.** ``--security-opt seccomp=<profile.json>`` in the
  OCI/runc format, and Kubernetes' ``localhostProfile`` through the CRI. Syscall
  names resolve **per architecture** rather than from a table of numbers, and a
  profile this engine cannot express exactly — argument-filtered rules, for
  instance — is refused rather than approximated into a weaker one.
- **One generic verb per question, across every Kind.** ``delonix get``,
  ``describe`` and ``delete`` take a Kind — ``pods``, ``pod`` and ``po`` are the
  same question — so the same three verbs answer for containers, VMs, volumes
  and networks alike, and ``delonix api-resources`` prints the registry they
  resolve through. The grouped form (``delonix container ps``) stays for what is
  specific to one Kind.

Kubernetes CRI conformance
==========================

``delonix-cri`` is measured against **cri-tools ``critest``**, the upstream
suite, and the number is published rather than claimed: *serves a kubelet* is an
assertion, *79 of 103 named specs* is a fact somebody else can check.

::

    Ran 103 of 122 Specs
    79 Passed | 24 Failed | 19 Skipped        # rootless, cgroup v2

Reproduce with ``tests/compat/cri-conformance.sh``. The full breakdown of what
fails and why — including what is **not** ours — is in
`docs/cri-conformance.md <docs/cri-conformance.md>`_.

Of the remaining failures, roughly half are not engine gaps: nine are AppArmor
specs, which need ``CAP_MAC_ADMIN`` in the *initial* user namespace (Docker and
containerd have exactly the same limit), and four are mount tests where the
suite itself cannot mount on the host without root.

One divergence is **deliberate** and will not change to win a spec: a container
with no seccomp profile declared runs under the engine's built-in allowlist, not
unconfined. That is stricter than the specification asks for.

There is also a Docker Engine API compatibility layer, whose coverage is
published the same way — ``delonix serve docker-api --matrix`` prints the routes
that exist and the ones that deliberately do not, with the reason for each.

.. _Production readiness:

Production readiness — where it fits, and where it does not yet
===============================================================

The honest verdict, from a measured GO/NO-GO review against Docker and Podman:

- **GO, single-node, without failover** — development, CI, edge, and a
  *Kubernetes node without Docker*. Here the daemonless/rootless model and the
  integrated CRI are a real advantage today.
- **NO-GO as a drop-in Docker/Podman replacement for high-criticality
  production** — not because of a benchmark, but because the operational
  guarantees below are not proven yet. Said plainly so nobody is surprised in an
  outage.

This is a ``0.2.x`` line. The gaps are tracked, each with the way out:

.. list-table::
   :header-rows: 1
   :widths: 30 44 26

   * - Gap (today)
     - How we solve it
     - Status
   * - **Upgrade / rollback not tested** — no proven hot-patch of a live
       container's supervisor across an engine upgrade.
     - A versioned supervisor hand-off + an upgrade/rollback suite in CI
       (``G3`` of the readiness gate) that restarts the engine under running
       workloads and asserts PIDs and exit codes survive.
     - planned
   * - **No HA / multi-node failover proven** — VM HA needs an external
       component; cold VM migration is NO-GO.
     - Either prove multi-node failover with an SLO, or scope failover **out**
       by ADR and say so (``G4``). Single-node stays fully supported.
     - planned
   * - **No external security guarantee** — audits so far are internal; the
       supply chain is young (1 maintainer, no SLA).
     - External pentest, SHA-pinned releases, a CVE feed, and the rootful /
       SELinux path signed off (``G1``). The release gate (``G2``) is already
       in place as of v0.1.1.
     - in progress
   * - **Scale / density not measured** — behaviour under hundreds of packed
       containers is not characterised.
     - ``scripts/bench_density.sh`` exists; publish density numbers with SLOs
       (``G5``) the same way the latency bench is published.
     - harness ready
   * - **Secure networking is the slow path** — with isolated per-container
       networking the cold network plane costs ~344 ms (vs 91 ms on the ``host``
       default), because rootless rebuilds veth/IPAM/slirp from scratch.
     - Keep the plane warm (pool the holder / IPAM) so an idle node does not pay
       bring-up on every run. First item on the optimisation list.
     - planned
   * - **No forced TTY** — ``-t`` is refused when the caller has no terminal
       (CI, a pipe, cron), unlike ``docker run -t`` / ``podman run -t``.
     - Wire the existing console-mode pty machinery into ``run``. The engine
       already has it; it is a plumbing task.
     - planned
   * - **``vm create`` cannot size the disk** — no ``--disk-size``; the overlay
       inherits the golden image's root size.
     - Add ``--disk-size`` (``qemu-img resize`` + cloud-init ``growpart``). No
       new privilege boundary involved.
     - planned
   * - **No clean automated validation environment** — GitHub runners lack
       ``userns`` (the chaos suite skips); the self-hosted lab has 0 runners.
     - Register a ``userns``-capable self-hosted runner provisioned by
       ``install.sh`` so e2e/chaos validate on every release, not by hand.
     - planned
   * - **Ecosystem and registry reach** — a young line without Docker's or
       Podman's catalogue, integrations, or years of hardening.
     - Time plus the Docker Engine API compatibility layer (already partial) so
       existing tooling points at Delonix unchanged.
     - ongoing

None of these are hidden behind the latency numbers: the measured bench
(`docs/measured-comparison.md <docs/measured-comparison.md>`_) spells out the places
Delonix is slower, and this table spells out the places it is not production-ready
yet. The pitch is the integrated, daemonless, rootless path from a container to a
Kubernetes node with VM-grade isolation — not "ready to replace Docker in a bank
tomorrow".

Resource limits need a delegated cgroup
=======================================

``-m`` / ``--cpus`` / ``--pids-limit`` only take effect when the process that
starts the container owns a **delegated cgroup**. From an ordinary SSH session
they are silently inert — and that is a cgroup v2 rule, not a limitation of this
engine: ``rootless Podman has exactly the same requirement``.

Measured on a clean Ubuntu 24.04 VM over plain SSH, with ``-m 128M --cpus 0.5``::

    cgroup: /user.slice/user-1000.slice/session-40.scope   (shared with sshd)
    memory.max=max   cpu.max=max   pids.max=max

The reason is that an SSH session scope is a **sibling** of
``user@<uid>.service``, not a child, and moving a process between them needs
write access to their common ancestor ``user-<uid>.slice``, which belongs to
root. Namespace and seccomp isolation are unaffected — only the resource
ceilings.

``delonix system setup`` diagnoses it. It gives **two** remedies, in this
order, because most answers online jump straight to the second one and it is
usually not the one you need:

**1. A delegated scope.** No root, no reboot, works in the shell you are
typing in. Try this first — on a distro that already delegates ``cpu`` (Ubuntu
24.04 ships ``Delegate=pids memory cpu`` on ``user@.service``) it is the whole
fix, and editing ``/etc`` would only restate what is already there::

    systemd-run --user --scope -p Delegate=yes -- delonix container run -d -m 512M myapp

…or, for anything long-lived, from a systemd **user** unit, which already gets a
delegated cgroup::

    [Service]
    Delegate=yes
    ExecStart=/usr/local/bin/delonix container run ...

**2. A drop-in on** ``user@.service`` (``sudo delonix system setup --delegate``).
Needs root and survives reboots. Worth writing when step 1 still reports
``cpu`` missing, or when you need ``--cpuset``, ``--io-weight`` or the
``--device-*`` limits: ``container run`` refuses those (exit 69) while the
container's cgroup lacks ``cpuset``/``io``, and a scope cannot bring a
controller ``user@.service`` itself lacks. Under ``sudo`` the command reports
on *your* ``user@<uid>.service``, writes the drop-in and runs
``daemon-reload`` — then restart the user manager, which ends your sessions::

    sudo systemctl restart user@$(id -u).service

``daemon-reload`` alone is a false green: ``user@.service`` lists the
controllers while a new scope is still born without them. Logging out is not
enough either when the user lingers or has another session open. And an SSH
``session-N.scope`` is a **sibling** of ``user@.service`` and inherits nothing
from it, so you still enter a scope afterwards.

Verify it took effect — this is the check worth putting in your provisioning::

    systemd-run --user --scope -p Delegate=yes -- \
      delonix container run -d --name t -m 128M alpine sleep 60
    # memory.max must read 134217728, not "max"

With delegation in place the engine applies the whole set: the per-container
``memory.max`` / ``cpu.max`` / ``pids.max``, ``memory.swap.max=0`` (so a limit
bounds real memory and not just the resident set), ``memory.oom.group=1`` (so an
OOM kills the container, not one process inside it), **and** an aggregate ceiling
on the parent sized from the host — the thing that stops N containers, none of
which carry ``-m``, from summing to more than the machine has.

Golden VM images ship no password
=================================

The golden VM images (``delonix vm image pull`` / ``delonix vm image build``) ship
**no password on any account**: ``root`` and the ``delonix`` user are locked
(``passwd -l``), and ``delonix`` has passwordless ``sudo``. A password written
in a public build recipe is not a secret, so none is baked into the published
artefact.

Every supported way in authenticates with keys: cloud-init injects your
``--ssh-key`` on first boot, and ``delonix cluster kubeadm`` generates and uses
its own. SSH password login is also disabled (``PasswordAuthentication no``,
``PermitRootLogin prohibit-password``).

If you need the serial console (``delonix vm console <name>``) to accept a login
— the case where a VM never got its network — that is your choice, made for
your image or your VM, never a default:

.. code-block:: bash

   # at build time, only for the image you build
   delonix vm image build --root-password '<your password>' ...

   # or per VM, in the cloud-init user-data you pass with --user-data
   #   chpasswd: { expire: false, users: [{name: root, password: <...>, type: text}] }

Command groups
==============

The CLI is grouped semantically; every group has ``--help`` and most accept a
per-Kind manifest via ``apply -f``. Every list command also takes ``-o json``
for stable, language-independent output (ADR-0005). Full, always-current
reference (embeds the real ``--help``) at
https://ngolacloud.github.io/delonix/cheatsheet.html.

Since v2.0.0 the surface has two halves that mean the same thing. The
**imperative** groups below are the ones you type by hand (``container ps``,
``volume ls``); the **generic verbs** — ``get`` · ``describe`` · ``delete`` ·
``apply`` · ``plan`` · ``diff`` · ``drift`` · ``wait`` · ``explain`` ·
``api-resources`` —
address the same resources by Kind and plural (``get volumes``,
``describe networks lab``), which is what a script or a `kubectl`-shaped habit
wants. ``delonix api-resources`` prints the whole catalogue: plural,
shortnames, apiVersion, and the FORM of each Kind (``primary``, ``sugar → X``,
``sunset → X``).

.. list-table::
   :header-rows: 1
   :widths: 16 84

   * - Group
     - What it does
   * - ``init``
     - Starts the RIGHT project for this directory: detects, says what it detected and why, and dispatches to ``stack init``/``vm init``.
   * - ``container``
     - Lifecycle: run, ps, start, stop, rm, exec, logs, inspect, stats, update, apply.
   * - ``pod``
     - Real multi-container pods (``kind: Pod``): create, logs, exec, cp, attach, port-forward — N containers sharing netns/IPC/UTS as one unit. Listing and removal go through ``get pods``/``delete pods``.
   * - ``vm``
     - Declarative microVMs: create, ls, start, stop, pause/unpause, destroy, console, ssh, apply, snapshot (create/ls/rm/restore), migrate.
   * - ``systemcontainer``
     - One-off operations on a system container (``kind: SystemContainer``, ADR-0058):
       ``snapshot create|ls|rm|restore``, ``clone``, ``move``; ``backup create systemcontainer`` archives on the provider
   * - ``workload``
     - Unified compute layer over containers **and** VMs (ADR-0002): ls, describe, stop, rm — creation stays declarative via ``kind: Workload``.
   * - ``image``
     - OCI images: pull, ls, remove, export, scan, sign, verify. ``vm image <cmd>`` for golden VM images (build/import/push/convert).
   * - ``build``
     - Build an image from a Dockerfile or Delonixfile (no daemon, no BuildKit).
   * - ``oci-runtime``
     - runc-compatible runtime CLI (ADR-0080): ``create``/``start``/``state``/``kill``/``delete`` a container from an OCI bundle, driving the engine's own init behind the runc contract — so it can sit where ``runc``/``crun`` do.
   * - ``run`` · ``create`` · ``ps`` · ``start`` · ``stop`` · ``restart`` · ``rm`` · ``exec`` · ``logs`` · ``kill`` · ``attach`` · ``stats`` · ``pull`` · ``images`` · ``rmi`` · ``tag`` · ``save`` · ``load`` · ``push`` · ``cp`` · ``port`` · ``login`` · ``logout`` · ``info`` · ``events`` · ``pause`` · ``unpause`` · ``commit`` · ``top`` · ``rename`` · ``history`` · ``untag`` · ``export`` · ``import`` · ``search``
     - Docker/Podman root aliases: each is the SAME flag struct and handler as the ``container <verb>`` / ``image <verb>`` / ``system <verb>`` it shortcuts, so you change only the executable name. ``cp``/``port``/``login``/``logout``/``info``/``events`` landed in the CLI-parity review; ``pause``/``unpause``/``commit``/``top``/``rename``, the image ``history``/``untag``/``search``, ``export`` (``container export``) and ``import`` (``image import``) in later waves. ``wait`` is polymorphic (container ids vs manifest ``-f``) — see the stability doc.
   * - ``volume``
     - Named volumes, bind mounts, network shares and per-tenant slices: create (including ``--driver nfs|cifs|smb|webdav --opt key=value`` and ``--parent``), ls, describe, inspect, snapshot, prune, rm.
   * - ``bucket``
     - S3-compatible object stores (``kind: ObjectStorage``): ls, inspect, rm. ``cephRgw`` provisions a tenant S3 identity on the node's Ceph Object Gateway (keys land in a generated Secret); ``external`` references an S3 you already run.
   * - ``secret``
     - Encrypted-at-rest secret vault — the producer of ``run --secret``: create, set, unset, ls, inspect, rotate, rotate-key, apply.
   * - ``policy``
     - The node's admission ceiling (``kind: RuntimePolicy``): ``unset`` is the only verb — the ceiling is read via ``get runtimepolicies``/``describe runtimepolicy`` and raised/tightened via ``stack apply``, never lowered by ``destroy``/``--prune``.
   * - ``network``
     - User bridge/overlay networks: create, ls, inspect, describe, connect/disconnect (a running container, hot), route, ipam (the lease registry: ``ls``, ``prune``), diagnose, vlan, node, apply.
   * - ``net``
     - Low-level network/infra, grouped: ``netns`` (rootless ingress infra), ``flow`` (live per-container traffic via eBPF), ``ingress``/``egress`` (L4 firewall), ``l4guard`` (ingress-wide DDoS guard), ``capture`` (tcpdump on a container's SDN interface), ``httproute`` (embedded L7/HTTP(S) reverse-proxy with hot reload and ``run --expose`` auto-registration), ``tunnel`` (expose a port publicly via pinggy/ngrok/cloudflare).
   * - ``stack``
     - The IaC cycle over a whole manifest: ``plan`` (what would change, and why), ``apply`` (converges hot; refuses a recreate without ``--replace``), ``destroy``, ``prune``, ``wait``, ``validate``, ``history``, ``rollback``, ``init``.
   * - ``manifest``
     - Work on a manifest without touching the host: ``render`` (defaults filled in), ``schema`` (JSON Schema generated from the Rust types, ADR-0007), ``validate``.
   * - ``compose``
     - Native ``docker-compose.yml`` support (up/down/ps/logs/config) — no Docker involved.
   * - ``cluster``
     - Kubernetes from scratch: ``kubeadm`` bootstrap over SSH, full VM provisioning (with automatic HA/HAProxy for multi-control-plane), day-2 (``drain``/``uncordon``/``upgrade``/``health``), and manifest generation from a running container/pod (``cluster kube generate``).
   * - ``backup``
     - Archives of ONE resource (container/pod/vm/stack): create, ls, inspect, restore, schedule, remove. The archive carries the record and the volume DATA — never the rootfs, which is re-derived from the image.
   * - ``gitops``
     - Pull sources (ADR-0021): a ``kind: GitOpsSource`` names a git repository, a ref and a path, and an opt-in systemd timer runs ONE pass and exits — fetch, verify, plan, apply. ``reconcile`` runs a pass now, ``status`` names the commit each source saw and the one applied, ``suspend``/``resume`` stop the passes without a commit. A commit the guard or the safety policy refuses leaves the running stack untouched.
   * - ``serve``
     - Serve a protocol endpoint, grouped: ``cri`` (Kubernetes ``runtime.v1``), ``api`` (management API, HTTP+JSON, plus Prometheus ``/metrics``), ``docker-api`` (a slice of the Docker Engine API, full container lifecycle), ``node-api`` (the ``delonix.node.v1`` contract, gRPC + HTTP/JSON) and ``node-enroll`` (the enrollment authority, ADR-0097).
   * - ``node-ca``
     - The node CA that signs the fleet members' certificates (ADR-0097, not stable): ``init`` writes the trust anchor every server gets as ``serve node-api --tls-client-ca`` and the key that stays with the enrollment authority; ``revoke`` lists a serial in the CRL that ``--tls-client-crl`` consults.
   * - ``node-enroll``
     - Enrolls this host as a fleet member (not stable): generates the key pair locally, sends a CSR and spends a one-time token at the authority — pinned to the node CA, which is what stops a man-in-the-middle from harvesting the token — for the short client certificate the node API (ADR-0096) accepts.
   * - ``mcp``
     - Model Context Protocol server — a LOCAL, tenancy-free AI control surface: ``serve``, ``capabilities`` (the tool risk table), ``doctor``.
   * - ``hosts``
     - The service names of exposed containers in the operator's ``/etc/hosts`` (ADR-0048, not stable): ``sync`` publishes ``<name>.<ns>.svc.delonix.internal`` in a delimited block and keeps it current (needs root; without it the command refuses and prints the block), ``--print`` shows it, ``--off`` removes it.
   * - ``system``
     - The engine itself: events, info, features, doctor, resources, metrics, df, prune (GC), ``snapshot create``/``snapshot restore`` of the whole node, boot (systemd persistence across reboots), namespace, monitor, thermal, regulate, virt, setup.
   * - ``dashboard``
     - Interactive htop-style TUI — RAM/network/disk KPIs, per-container uptime, ``--json`` for scripts/Grafana; ``--scope container|vm|network|volume|image`` focuses it on one resource group.
   * - ``config``
     - A small, local preference (e.g. ``output``) — never a remote context: get, set, unset.
   * - ``completion`` · ``man`` · ``version``
     - Dynamic autocompletion for bash/zsh/fish/elvish/powershell; roff manual pages generated from this binary; the version string.
   * - ``get`` · ``describe`` · ``delete``
     - The generic form of the per-group ``ls``/``describe``/``rm``, addressed by Kind and plural: ``get volumes``, ``describe networks lab``, ``delete secrets db-pass``.
   * - ``apply`` · ``plan`` · ``diff`` · ``drift`` · ``wait``
     - The declarative verbs over a manifest, without naming a stack: converge it, see what would change, compare declared vs last-applied vs observed for one resource, report what the MACHINE changed since the last apply (``drift``, manifest optional), block until ready.
   * - ``compatibility`` · ``migrate``
     - What this engine covers of another tool's surface, and what an existing file would cost to move: ``compatibility docker``/``compose`` print the three-state matrix (served, refused with a reason, missing) and ``migrate assess -f docker-compose.yml`` scores a file you already have, key by key. Both read-only.
   * - ``provider``
     - What each provider (``libvirt``, ``cloud-hypervisor``, ``proxmox``, ``linux``) can do, measured on THIS host against a versioned capability catalog (ADR-0050): ``ls`` counts capabilities per state (supported with evidence, partial, unsupported by the provider, needs an external component, not implemented, unavailable on this host), ``describe <id>`` gives the reason for each, ``matrix`` prints the declared matrix that ``docs/providers/capability-matrix.md`` is generated from.
   * - ``explain`` · ``api-resources``
     - The field reference for a Kind (``kubectl explain`` style, read from the generated schema) and the catalogue of every Kind this engine serves.

Remote providers
----------------

The local VM backends (libvirt, Cloud Hypervisor) need no configuration. A
remote one does — an endpoint, a node and a credential — and it is read from
the environment when ``delonix`` starts. Nothing is contacted until a command
selects it, and a misconfigured target prints a warning instead of stopping
unrelated commands.

For **Proxmox VE** (one node, ADR-0008), keep the credential in the vault
rather than in the shell history:

.. code-block:: bash

   read -rs PVE_TOKEN_SECRET && export PVE_TOKEN_SECRET   # never in argv
   delonix secret create pve-api --from-literal tokenId='root@pam!delonix' \
                                 --from-env tokenSecret=PVE_TOKEN_SECRET
   export DELONIX_PROXMOX_URL=https://pve.example:8006
   export DELONIX_PROXMOX_NODE=pve                # the name GET /nodes reports
   export DELONIX_PROXMOX_SECRET=pve-api          # tokenId+tokenSecret, or username+password
   export DELONIX_PROXMOX_CA_FILE=/etc/ssl/pve-ca.pem   # node signed by an internal CA
   delonix provider ls                            # proxmox: NotConfigured -> NotProbed
   delonix vm create web --backend proxmox --disk local-lvm:8

``provider ls`` never contacts the node — the first VM operation is what
authenticates. ``DELONIX_PROXMOX_TOKEN_ID`` with ``DELONIX_PROXMOX_TOKEN``
(or ``DELONIX_PROXMOX_TOKEN_FILE``, a ``chmod 600`` file), and
``DELONIX_PROXMOX_USER`` with ``DELONIX_PROXMOX_PASSWORD``, are accepted too;
``DELONIX_PROXMOX_BRIDGE`` and ``DELONIX_PROXMOX_VLAN`` set how the node is
cabled. ``DELONIX_PROXMOX_INSECURE_TLS=1`` switches certificate verification
off — another machine answering in the node's name then receives the
credential, so prefer the CA file. The same variables register the Proxmox
SDN behind ``kind: NetworkZone``. An **OPNsense** appliance (``kind:
NetworkGateway``, ADR-0051) is registered the same way through
``DELONIX_OPNSENSE_URL`` and ``DELONIX_OPNSENSE_CREDENTIAL`` (a secret with
``key`` and ``secret``). The full list, with what reads each variable, is in
`docs/dev/environment-variables.md <docs/dev/environment-variables.md>`_.

Languages
=========

The CLI speaks **English by default**. ``--l18n=pt`` (or ``DELONIX_L18N=pt``)
switches everything — including ``--help`` — to Portuguese, served from a
standard gettext catalog embedded in the binary
(`data/pt.po <bins/delonix/data/pt.po>`_). Adding a language is
adding a ``.po`` file; no code changes. Containers started without ``--name``
get readable names drawn from Angolan kings, queens and places
(``njinga-benguela-07``) — the project's naming identity.

Manifests
=========

The declarative face, Kubernetes-style: a multi-document YAML applied in
dependency order by ``delonix stack apply``. **The list of Kinds is not written
here** — it is printed by the engine, which is the only copy that cannot go
stale:

.. code-block:: console

   $ delonix api-resources
   NAME              SHORTNAMES   APIVERSION                      KIND            ...
   pods              po           compute.delonix.io/v1alpha1     Pod             ...
   virtualmachines   vm           compute.delonix.io/v1alpha1     VirtualMachine  ...
   networks          net          networking.delonix.io/v1alpha1  Network         ...

Each Kind lives in the group of its domain — ``compute``, ``networking``,
``gateway``, ``storage``, ``artifact``, ``core``, ``infrastructure`` and
``security`` (the node's own admission ceiling, ``RuntimePolicy``), all
``<group>.delonix.io/v1alpha1``; ``api-resources`` is the count, since any
number written here goes stale with the next Kind. ``apiVersion:
delonix.io/v1`` is still accepted everywhere — a Kind takes **its own group or
the legacy one**, and nothing else.

Four of them are not destinations: ``Workload`` and ``Dependency`` are sugar
that lowers at load time, ``Ingress`` is the k8s spelling of an ``HTTPRoute``,
and ``Container`` is on its way out in favour of ``Pod``. The ``FORM`` column
says which is which, so a manifest never has to guess.

``Storage``, ``ShareVolume`` and ``Egress`` were **removed** in v0.65.0 — each
was a second way to say something a surviving Kind already said. Writing one now
is refused by name, with the replacement spelled out.

**It converges** (since v0.47.0): ``stack plan`` shows what would change and
why, ``stack apply`` reconfigures ports, volumes, networks, memory and CPU
**hot, with the PID unchanged**, and refuses — naming the field — anything that
would need a recreate, unless you pass ``--replace``. There is **no state
file**: the last applied spec lives on the resource itself
(``delonix.io/last-applied``) and ownership is the ``delonix.io/stack`` label,
so a resource created by hand is adopted and one belonging to another stack is
never touched. ``stack destroy`` removes what the stack owns, in reverse order.
``--detailed-exitcode`` returns 0/2/1 like ``terraform plan``, which makes a
drift gate in CI one command; a plan holding a resource another stack owns
returns 5, the conflict the apply would refuse it with.

The schema is **generated from the code** (``delonix manifest schema``,
``delonix explain Pod.containers``) and published, so an editor gives you
completion and type checking from one comment at the top of the file. It catches
a typo in a field name, a ``kind`` the engine does not know, and an
``apiVersion`` that is not that Kind's group — the editor and ``stack apply``
cannot disagree, because they read the same file.

There is a **VS Code extension** that wires this up and adds a template per
Kind: `angolardevops/delonix-vscode
<https://github.com/angolardevops/delonix-vscode>`_. It works in VS Code and in
the forks that share its extension CLI (VSCodium, Cursor, Windsurf, Antigravity).
It has its **own installer** — the runtime ``install.sh`` no longer touches
editors, because installing an engine should not depend on one being present:

.. code-block:: bash

   curl -fsSL https://github.com/ngolacloud/delonix/releases/latest/download/install-vscode.sh | bash

See also `the stability promise <docs/cli-stability.md>`_, `the resource
structure <docs/estrutura.md>`_ and `the GitOps guide <docs/gitops.md>`_.

``kind: Pod`` is a real multi-container pod: N
containers sharing the pod's netns (same IP, ``localhost`` between them), IPC
and UTS — managed as a unit with ``delonix pod``.

``kind: Workload`` (``spec.type: container | vm | pod | microvm``) is a single
declarative object for both compute types: it lowers to the matching Kind at
load time (``type: microvm`` pins the Cloud Hypervisor backend), so one schema
covers everything. The imperative day-2 side is ``delonix workload
ls/describe/stop/rm``, which routes by name across containers and VMs.

.. code-block:: yaml

   apiVersion: networking.delonix.io/v1alpha1
   kind: Network
   metadata: { name: backend }
   ---
   apiVersion: compute.delonix.io/v1alpha1
   kind: Pod
   metadata: { name: db }
   spec:
     network: backend
     containers:
       - name: db
         image: postgres:16-alpine
         ports:
           - { containerPort: 5432, hostPort: 5432 }
         volumeMounts:
           - { name: data, mountPath: /var/lib/postgresql/data }
     volumes:
       - { name: data, persistentVolumeClaim: { claimName: data } }
   ---
   apiVersion: networking.delonix.io/v1alpha1
   kind: NetworkPolicy           # L4 firewall, k8s-NetworkPolicy style
   metadata: { name: db-in }
   spec:
     target: db
     direction: ingress
     defaultPolicy: deny
     rules:
       - { proto: tcp, port: "5432", from: 10.219.0.0/16 }

Architecture
============

The main crates of the workspace, in five layers (ADR-0040) — the directory a crate lives in
is its layer, and ``scripts/arch_fitness.py`` fails when the two disagree — one ``delonix``
command, no residing process:

.. list-table::
   :header-rows: 1
   :widths: 26 74

   * - Crate
     - Responsibility
   * - **Foundation — pure, no mechanism**
     -
   * - ``delonix-model``
     - The shared model: the error type and the ``DX-CDNN`` code dictionary, ``Status``, firewall rules, the secret model, typestate, generated names, exit classes.
   * - ``delonix-net-rules``
     - Pure network rules with zero dependencies: CIDRs, bridge names, IPAM inside a prefix, rate parsing.
   * - **Contexts — use cases and ports**
     -
   * - ``delonix-compute``
     - Containers, pods and VMs: the one run specification, the ``Container``/``Vm`` records, the compute ports.
   * - ``delonix-stack``
     - Manifests: the Kind table, the three-way reconciler, conditions and revisions.
   * - ``delonix-node``
     - The node: the event log, host checks, local-socket peer credentials, the dispatch contract, host/process queries.
   * - ``delonix-security``
     - Security decisions: policy, the single admission point for containers and VMs, events, score, redaction.
   * - **Adapters — one technology each**
     -
   * - ``delonix-linux``
     - The container runtime on the Linux kernel: namespaces, cgroups v2, mounts, capabilities, seccomp, exec, reconcile.
   * - ``delonix-sdn``
     - Rootless SDN: holder netns + bridge + single slirp, nft DNAT/firewall, internal DNS, DHCP, WireGuard overlay, CNI client.
   * - ``delonix-oci``
     - OCI images: pull (digest-verified), CAS, layers, build, export, buildpacks, signatures, internal registry.
   * - ``delonix-state``
     - Persisted state: ``Store``/``JsonStore`` behind ``flock``, atomic writes, the encrypted secret vault.
   * - ``delonix-vm``
     - Declarative microVMs (``VmBackend``: Cloud Hypervisor / libvirt), cloud-init.
   * - ``delonix-volume``
     - Named volumes, bind mounts, quotas, network drivers (NFS/CIFS/WebDAV).
   * - ``delonix-scanner``
     - SBOM + CVE scanning (``image scan`` and scan-on-pull enforcement).
   * - ``delonix-telemetry``
     - Structured logging, OpenTelemetry spans and the shared Prometheus registry.
   * - **Providers — remote management APIs**
     -
   * - ``delonix-provider-proxmox``
     - A ``VmBackend`` against one Proxmox VE node's API.
   * - ``delonix-provider-truenas``
     - Dataset, quota and share provisioning on a TrueNAS appliance.
   * - ``delonix-provider-opnsense``
     - A ``GatewayProvider`` against an OPNsense appliance's REST API (``kind: NetworkGateway``, ADR-0051).
   * - ``delonix-provider-powerdns``
     - A minimal PowerDNS API client with the engine's own credential: removes the gateway records a Proxmox node leaves behind (ADR-0064 D6).
   * - **Interfaces and binaries**
     -
   * - ``delonix-cri``
     - CRI ``runtime.v1`` server — the kubelet talks to Delonix (``delonix-cri`` binary).
   * - ``delonix-mgmt``
     - Local management API (HTTP+JSON over a unix socket); ``delonix-mgmt`` binary, run by ``delonix serve api``.
   * - ``delonix-mcp``
     - Model Context Protocol server; ``delonix-mcp`` binary, run by ``delonix mcp``.
   * - ``delonix-node-api``
     - The node contract ``delonix.node.v1`` (gRPC + HTTP/JSON on a unix socket, ADR-0040 P5); ``delonix-node-api`` binary, run by ``delonix serve node-api``. Serves ``ListProviders`` today.
   * - ``delonix-bin`` / ``delonix-mcp-bin`` / ``delonix-mgmt-bin`` / ``delonix-node-api-bin``
     - The ``delonix`` CLI — the one door; it runs the servers as sibling binaries.

The table above is the backbone, not the full census: the authoritative list of
the 41 workspace members is ``[workspace] members`` in
`Cargo.toml <Cargo.toml>`_, and each crate's directory is its layer. See the
`architecture page
<https://ngolacloud.github.io/delonix/arquitectura.html>`_ and the
`C4 model <https://ngolacloud.github.io/delonix/c4.html>`_ for the
full picture.

Appendix — features by release
==============================

The complete, always-current changelog lives in
`docs/RELEASES.md <docs/RELEASES.md>`_ — one section per release, newest
first, **regenerated automatically by the release pipeline** on every
published tag (source of truth: ``docs/releases/<tag>.md``, the same notes
published on GitHub Releases).

Community
=========

`CONTRIBUTING.md <CONTRIBUTING.md>`_ for how to send a change (and the
`contributor handbook <https://ngolacloud.github.io/delonix/handbook/>`_
for everything behind it — environment, build, architecture, crates, conventions),
the `Rust tutorial <https://angolardevops.github.io/delonix-rust-tutorial/>`_ (Português de Angola)
if you are new to Rust or to how containers work underneath,
`GOVERNANCE.md <GOVERNANCE.md>`_ for how decisions get made and by whom,
`MAINTAINERS.md <MAINTAINERS.md>`_ for who that is today,
`CODE_OF_CONDUCT.md <CODE_OF_CONDUCT.md>`_ for how we expect people to treat
each other, and `SECURITY.md <SECURITY.md>`_ for reporting a vulnerability
privately instead of in a public issue.

License
=======

Apache-2.0. See `LICENSE <LICENSE>`_.
