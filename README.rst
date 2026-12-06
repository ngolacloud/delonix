=======
Delonix
=======

.. image:: https://img.shields.io/github/v/release/ngolacloud/delonix?label=release
   :target: https://github.com/ngolacloud/delonix/releases/latest
   :alt: Latest release
.. image:: https://img.shields.io/github/actions/workflow/status/ngolacloud/delonix/ci.yml?branch=main&label=CI
   :target: https://github.com/ngolacloud/delonix/actions/workflows/ci.yml
   :alt: CI status
.. image:: https://img.shields.io/github/license/ngolacloud/delonix
   :target: https://github.com/ngolacloud/delonix/blob/main/LICENSE
   :alt: License

A **daemonless, rootless-first, kernel-native** engine for Linux containers and
microVMs, written in Rust. One ``delonix`` binary creates containers straight
from namespaces, cgroups v2 and nftables, runs declarative microVMs on Cloud
Hypervisor or libvirt/KVM, converges infrastructure from manifests without a
state file, and serves its own Kubernetes CRI so a ``kubelet`` can use it with
no containerd in between.

:Documentation: https://ngolacloud.github.io/delonix/
:Contributor handbook: https://ngolacloud.github.io/delonix/handbook/
:Releases: https://github.com/ngolacloud/delonix/releases
:Repository: https://github.com/ngolacloud/delonix

.. contents:: **Contents**
   :depth: 1
   :local:

----

What Delonix is
===============

An **execution engine** for one node — not a low-level OCI runtime (that is
``runc``/``crun``) and not a platform. It is the layer that creates, runs,
networks, protects and stores containers and microVMs, and that *is* a
Kubernetes node while doing it.

- **Containers, straight to the kernel.** ``clone()``, namespaces, cgroups v2,
  ``pivot_root``, seccomp, capabilities. There is no resident daemon: every
  command is a short process that does its work and exits, state is JSON under
  ``$DELONIX_ROOT``, and each detached container gets its own small supervisor
  (the ``conmon`` model) that records its exit code and runs its health probe.
- **Rootless networking of its own.** By default each container gets a private
  network namespace with a ``slirp4netns`` uplink, like rootless Podman. User
  networks (``delonix network create``) add a bridge, internal DNS, a
  per-container L4 firewall, namespace isolation, a VXLAN/WireGuard overlay, an
  L7 reverse proxy and an L4 service VIP. Ports, volumes and networks can be
  changed **while the container runs, with the PID unchanged**.
- **Declarative microVMs** — ``kind: VirtualMachine`` over a pluggable backend:
  Cloud Hypervisor, libvirt/KVM, a remote Proxmox VE node, and Apple's
  Virtualization.framework on macOS. Cloud-init per instance, snapshots,
  pause/resume, and its own golden images.
- **A Kubernetes node.** It serves its own CRI to a ``kubelet``;
  ``delonix cluster create`` makes a local cluster with no Docker, and
  ``delonix cluster kubeadm`` provisions VMs and bootstraps a real one, with
  HAProxy in front for HA and a pod-network profile (Cilium, Calico, Flannel).
- **Infrastructure as code without a state file.** Manifests in seven API groups,
  ``plan``/``apply``/``destroy`` with a three-way diff against the
  ``delonix.io/last-applied`` stamp on the resource itself, hot convergence,
  ``delonix drift``, and an optional GitOps pull pass on a systemd timer.
- **Speaks the ecosystem's formats.** ``docker-compose.yml`` natively
  (``delonix compose up``), Docker-style root verbs (``delonix run``,
  ``delonix ps``…), a subset of the Docker Engine API, and a Model Context
  Protocol server for AI agents.

Is it for you?
--------------

This is the ``0.2.x`` line, maintained by one person. The verdict from a
measured GO/NO-GO review against Docker and Podman:

- **GO — a single node without failover**: development, CI, edge, and a
  *Kubernetes node without Docker*, where the daemonless/rootless model and
  the integrated CRI are a real advantage today.
- **NO-GO as a drop-in Docker/Podman replacement for high-criticality
  production** — the operational guarantees listed in `Production readiness`_
  are not proven yet.

The project was previously called ``delonix-runtime`` and its version line was
**re-based**: ``v1.0.0`` … ``v5.1.1`` are frozen history and the Delonix line
started at ``0.1.0``. ``0.2.1`` is newer than ``5.1.1``; see
`VERSIONING.md <VERSIONING.md>`_ and `MIGRATION.md <MIGRATION.md>`_.

Requirements
============

.. list-table::
   :header-rows: 1
   :widths: 30 70

   * - What
     - Why
   * - Linux, ``x86_64`` or ``aarch64``
     - The engine is built on Linux kernel primitives. On macOS see `On macOS`_.
   * - Debian/Ubuntu, Fedora/RHEL/Rocky/Alma, openSUSE/SLES or Arch family
     - The installer detects the family from ``/etc/os-release`` and uses its
       package manager.
   * - cgroup v2 (the unified hierarchy)
     - Resource limits, accounting and OOM detection.
   * - Unprivileged user namespaces and a ``/etc/subuid`` + ``/etc/subgid`` range
     - Rootless containers; the installer adds the range if it is missing.
   * - A systemd user session (``user@<uid>.service``)
     - Rootless resource limits need a delegated cgroup — see
       `Resource limits need a delegated cgroup`_.
   * - ``/dev/kvm`` (optional)
     - Only for microVMs.
   * - ``sudo`` (for installing)
     - The installer installs packages and writes kernel tuning; the engine
       itself then runs as your user.

``delonix system doctor`` checks all of this on a running host and says how to
fix each item; it changes nothing.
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

One command installs the binaries **and** every runtime dependency
(``slirp4netns``, ``uidmap``, nftables, the VM stack, kernel tuning, cgroup
delegation). It is runtime only — no toolchain:

.. code-block:: bash

   curl -fsSL https://github.com/ngolacloud/delonix/releases/latest/download/install.sh | bash

Check that it worked:

.. code-block:: bash

   delonix version          # version, commit and build date
   delonix system doctor    # host prerequisites, with the fix for each one missing

**What lands where.** The binaries go to ``/usr/local/bin`` (``~/.local/bin``
with ``--user``). State lives in ``~/.local/share/delonix`` for a rootless
user and ``/var/lib/delonix`` for root; configuration in ``~/.config/delonix``
or ``/etc/delonix``. ``delonix`` is the only command you type; it runs four
sibling servers when asked — ``delonix-cri`` (``serve cri``), ``delonix-mcp``
(``mcp``), ``delonix-mgmt`` (``serve api``) and ``delonix-node-api``
(``serve node-api``). All five must be the **same version**: a server from
another release refuses to start.

**Verified before installing.** The installer checks ``SHA256SUMS`` against its
minisign signature with the public key embedded in the installer, and every
binary against ``SHA256SUMS``; a missing tool or a bad signature aborts. The
script itself, piped into ``bash``, is not covered by that — download it and
check it first if that matters to you
(`docs/SECURITY-RELEASES.md <docs/SECURITY-RELEASES.md>`_). The installer also
picks the best build for the CPU (``x86-64-v3`` on modern x86 CPUs, generic
``x86-64`` otherwise, one native ``aarch64`` build).

Installer options
-----------------

Pass them after ``bash -s --``, for example
``curl -fsSL …/install.sh | bash -s -- --user --no-vm``.

.. list-table::
   :header-rows: 1
   :widths: 30 70

   * - Option
     - Effect
   * - ``--user``
     - Install the binaries to ``~/.local/bin`` instead of ``/usr/local/bin``.
   * - ``--version vX.Y.Z``
     - Install a specific release instead of the latest.
   * - ``--no-vm``
     - Skip the microVM stack (libvirt, QEMU, Cloud Hypervisor, cloud-init tools).
   * - ``--vm-provider libvirt|cloud-hypervisor``
     - Pin the node's default VM provider in ``providers.yaml``. Without it no
       default is written and the engine auto-detects per VM (Cloud Hypervisor
       when it can boot the image, otherwise libvirt). An existing file is
       never rewritten.
   * - ``--with-cri``
     - Also install ``delonix-cri`` (for a Kubernetes node).
   * - ``--low-ports``
     - Allow publishing ports below 1024 rootless — see `Ports below 1024`_.
   * - ``--with-image-build``
     - Install what *building* VM images needs (libguestfs) and make
       ``/boot/vmlinuz-*`` readable. That last step lowers a host security
       boundary, so it is opt-in and the installer says how to revert it.
   * - ``--production``
     - Raise the limits a busy node hits: conntrack, ARP table, ephemeral
       ports, backlogs, pids, file descriptors, and ``LimitNOFILE``/``TasksMax``
       on ``user@.service``.
   * - ``--performance`` / ``--no-performance``
     - Apply (or never offer) CPU performance mode, transparent hugepages in
       ``madvise`` with irqbalance, and a disk GC timer. Without either flag the
       installer asks for each (Enter = yes); with no terminal the answer is no.
       ``systemctl disable --now delonix-performance`` reverts the CPU settings.
   * - ``--no-tune``
     - Skip kernel tuning (inotify, ``ip_forward``, ``br_netfilter``, modules).
   * - ``--no-delegate``
     - Do not write the cgroup delegation drop-in for ``user@.service``.
   * - ``--no-gpu``
     - Skip accelerator setup (NVIDIA CDI spec, ``render`` group); it does
       nothing on a host without a GPU anyway.
   * - ``--no-binary``
     - Configure dependencies and the host only, keeping the installed binary.
   * - ``--insecure-skip-signature``
     - Skip the signature check. Only for debugging: you lose the proof that
       the binaries came from this project.
   * - ``--uninstall`` [``--purge``]
     - Remove the binaries and keep containers, images, volumes and secrets;
       with ``--purge`` remove the state and configuration too. Honours ``--user``.

Upgrade and uninstall
---------------------

Upgrading is running the installer again; it replaces **all** binaries so
their versions stay equal. Your state is kept. The procedure for a node with
running workloads, and how to roll back, is in
`docs/operations/upgrade-rollback.md <docs/operations/upgrade-rollback.md>`_.

.. code-block:: bash

   curl -fsSL https://github.com/ngolacloud/delonix/releases/latest/download/install.sh | bash -s -- --uninstall           # keep state
   curl -fsSL https://github.com/ngolacloud/delonix/releases/latest/download/install.sh | bash -s -- --uninstall --purge   # remove everything

Manual install
--------------

Binaries only — you install the runtime dependencies yourself. Verify the
signature and the checksums first; take the public key from the
``MINISIGN_PUBKEY`` line of an ``install.sh`` you already trust, not from the
download you are verifying:

.. code-block:: bash

   BASE=https://github.com/ngolacloud/delonix/releases/latest/download
   ARCH=x86_64      # or aarch64
   cd "$(mktemp -d)"
   for b in delonix delonix-cri delonix-mcp delonix-mgmt delonix-node-api; do
     curl -fsSLO "$BASE/$b-$ARCH-linux"
   done
   curl -fsSLO "$BASE/SHA256SUMS" && curl -fsSLO "$BASE/SHA256SUMS.minisig"
   minisign -Vm SHA256SUMS -P '<MINISIGN_PUBKEY from install.sh>'
   sha256sum -c SHA256SUMS --ignore-missing   # only the files downloaded above
   for b in delonix delonix-cri delonix-mcp delonix-mgmt delonix-node-api; do
     install -m 0755 "$b-$ARCH-linux" ~/.local/bin/$b
   done
   echo 'source <(delonix completion shell bash)' >> ~/.bashrc

From source
-----------

.. code-block:: bash

   git clone https://github.com/ngolacloud/delonix.git && cd delonix
   make bootstrap   # once per machine: pinned toolchain, C/C++, protoc
   make build       # the five binaries, release profile
   make install     # into ~/.local/bin

The contributor handbook explains the toolchain and the gates:
`docs/dev/build-and-test.md <docs/dev/build-and-test.md>`_.

On macOS
--------

Namespaces, cgroups v2, nftables and ``pivot_root`` have no equivalent on
macOS, so the engine is not ported (ADR-0036). What runs there is a native
client that boots a Linux guest on Apple's Virtualization.framework and
forwards every command into it, passing the exit code back unchanged. No macOS
binary is published yet: build it from a checkout (``make install``). Requires
macOS 13+ and the Command Line Tools. Full guide, including the code-signing
entitlement the hypervisor demands: `docs/macos.md <docs/macos.md>`_.

.. code-block:: console

   $ delonix machine doctor     # checks the host, changes nothing
   $ delonix machine init       # fetches, boots and provisions the guest
   $ delonix container run --rm alpine echo hello

First steps
===========

Each step below was run on the current line before being written here. The
`hands-on labs`_ walk through the same ground with assertions you can re-run.

**1. A container** — rootless, no daemon:

.. code-block:: bash

   delonix run -d --name web -p 8080:80 nginx:alpine
   curl localhost:8080
   delonix ps                    # STATUS shows how long it has been up
   delonix logs web
   delonix exec web nginx -v
   delonix rm -f web

``-p 8080:80`` binds to ``127.0.0.1`` only. Name an address to widen it:
``-p 0.0.0.0:8080:80``. Every root verb is the same command as its grouped
form (``delonix container run`` = ``delonix run``).

**2. Change it while it runs** — the dataplane is not tied to the process:

.. code-block:: bash

   delonix run -d --name web -p 8080:80 nginx:alpine
   delonix container update web --publish-add 9090:80     # PID unchanged
   curl localhost:9090
   delonix rm -f web

**3. A declarative stack** — a user network and a pod on it, planned before
it is applied:

.. code-block:: bash

   cat > stack.yaml <<'EOF'
   apiVersion: networking.delonix.io/v1beta1
   kind: Network
   metadata: { name: shop }
   ---
   apiVersion: compute.delonix.io/v1beta1
   kind: Pod
   metadata: { name: web }
   spec:
     network: shop
     containers:
       - name: web
         image: nginx:alpine
         ports: [{ containerPort: 80, hostPort: 8080 }]
   EOF
   delonix plan -f stack.yaml      # what would change, and why
   delonix apply -f stack.yaml     # converge
   delonix get pods
   delonix plan -f stack.yaml      # nothing left to do
   delonix stack destroy -f stack.yaml

**4. A microVM** (needs ``/dev/kvm``):

.. code-block:: bash

   delonix vm image pull ghcr.io/angolardevops/delonix-vm-base:ubuntu-24.04   # ~575 MiB
   delonix vm create dev --disk delonix-vm-base:ubuntu-24.04 \
       --ssh-key @$HOME/.ssh/id_ed25519.pub --wait
   delonix vm ls                 # STATUS and IP
   delonix vm ssh dev
   delonix vm destroy dev -f

``--ssh-key`` takes the key itself or ``@<file>``; without the ``@`` the path
string would be injected as the key. The golden images carry no password on
any account — see `Golden VM images ship no password`_.

**5. A local Kubernetes cluster**, no Docker involved:

.. code-block:: bash

   delonix cluster create --name dev       # one control-plane, kind mode
   kubectl get nodes                       # the kubeconfig context is installed
   delonix delete clusters dev

It needs ``cpu`` delegated to your cgroup (see
`Resource limits need a delegated cgroup`_) and pulls the ``kindest/node``
image on first use.

What next: ``delonix init`` looks at a directory, says what it detected and
generates a project for it; ``delonix <group> --help`` documents every group
with examples; the `cheatsheet <https://ngolacloud.github.io/delonix/cheatsheet.html>`_
lists the common tasks.

Hands-on labs
=============

Six self-checking labs live in `docs/labs <docs/labs/>`_. Each is four
idempotent phases — ``prepare.sh``, ``run.sh``, ``verify.sh`` (asserts the
*functional* result: an HTTP 200, a value read from the kernel's cgroup, a
blocked connection) and ``cleanup.sh`` (removes only what the lab created, and
fails naming what was left if the engine could not remove it — on a host whose
disk is busy a container can take minutes to finish exiting) — behind one
``lab.sh``. Every lab passed on ``delonix 0.2.1`` before this
README was published; the date and environment are in each lab's README.
This is a ``0.2.x`` line. The gaps are tracked, each with the way out:

.. list-table::
   :header-rows: 1
   :widths: 8 42 50

   * - Lab
     - Topic
     - Needs
   * - `1 <docs/labs/lab-1/README.md>`_
     - First service: run, observe, logs, exec, remove
     - nothing beyond the install
   * - `2 <docs/labs/lab-2/README.md>`_
     - Resource limits that actually stick
     - the ``memory`` controller delegated (see below)
   * - `3 <docs/labs/lab-3/README.md>`_
     - Two applications that talk by name, and a policy that closes the door
     - nothing beyond the install
   * - `4 <docs/labs/lab-4/README.md>`_
     - From a Dockerfile to an image, without a daemon
     - network for the base image
   * - `5 <docs/labs/lab-5/README.md>`_
     - A real microVM: boot, snapshot, restore, destroy
     - ``/dev/kvm``, libvirt, a VM image
   * - `6 <docs/labs/lab-6/README.md>`_
     - Your own VM image, from a VMfile
     - ``/dev/kvm``, libvirt, ``virt-customize``

.. code-block:: bash

   bash docs/labs/lab-1/lab.sh              # with delonix on the PATH
   DELONIX=/path/to/delonix bash docs/labs/lab-1/lab.sh

Concepts in one page
====================

**Network modes.** ``--net private`` (the default): the container's own
network namespace with a ``slirp4netns`` uplink. ``--net host``: share the
host's namespace. ``--net none``: no connectivity. ``--net container:<name>``:
share another container's namespace. ``--net <network>``: join a user network
(bridge, internal DNS ``<name>.<namespace>.svc.delonix.internal``, firewall,
isolation). The full guide is `docs/guia-rede.md <docs/guia-rede.md>`_.

**Pods.** ``delonix pod`` and ``kind: Pod`` run N containers as one unit
sharing the network, IPC and UTS namespaces (same IP, ``localhost`` between
them), and the PID namespace with ``shareProcessNamespace``.

**Health checks without systemd.** ``--health-cmd`` and the image's
``HEALTHCHECK`` are probed by the container's own supervisor; ``STATUS`` shows
``(healthy)``, and ``run --wait`` blocks until the check passes.

**Security.** A built-in seccomp allowlist by default, custom profiles in the
OCI format (``--security-opt seccomp=<profile.json>``, refused rather than
weakened when a rule cannot be expressed), capability sets, masked paths, and
``kind: RuntimePolicy`` — the node's admission ceiling, checked before a
container or VM is created.

**One set of verbs for every Kind.** ``delonix get``, ``describe`` and
``delete`` take a Kind (``get pods``, ``describe networks lab``);
``delonix api-resources`` prints the catalogue. ``-o json`` on every list
command gives stable field names for scripts.

**Exit codes are classed.** ``4`` = does not exist, ``5`` = conflict,
``69`` = the host cannot provide what was asked, ``77`` = permission denied —
so a script can tell "create it" from "it failed" without parsing a message
that may be translated. ``run`` and ``exec`` return the workload's own code.

Command groups
==============

Every group has ``--help`` with examples, and most accept a manifest of their
Kind with ``apply -f``. The always-current reference, which embeds the real
``--help``, is the `documentation site <https://ngolacloud.github.io/delonix/>`_.

The surface has two halves that mean the same thing: the **grouped** commands
you type by hand (``container ps``, ``volume ls``), and the **generic verbs**
(``get``, ``describe``, ``delete``, ``apply``, ``plan``, ``diff``,
``drift``, ``wait``, ``explain``, ``api-resources``) that address the same
resources by Kind, which is what a script or a ``kubectl`` habit wants.

.. list-table::
   :header-rows: 1
   :widths: 16 84

   * - Group
     - What it does
   * - ``init``
     - Starts the right project for this directory: detects what is there, says why, and dispatches to ``stack init``/``vm init`` with a template.
   * - ``app``
     - A generated project, deployed: ``app deploy`` builds the production image, loads it into a cluster whose control-plane actually answers (or creates one), installs the project's own Helm chart and holds a tunnel open on the public URL it prints.
   * - ``container``
     - Container lifecycle: run, ps, start, stop, restart, rm, exec, logs, inspect, stats, update (hot), cp, commit, port, pause/unpause, apply.
   * - ``pod``
     - Multi-container pods (``kind: Pod``): create, ps, inspect, start, stop, restart, kill, rm, logs, exec, cp, attach, top, stats, pause/unpause, port-forward, prune, exists.
   * - ``vm``
     - Declarative microVMs: create, ls, start, stop, restart, pause/unpause, destroy, console, ssh, resize, update, clone, migrate, ``snapshot create|ls|rm|restore``, and ``vm image`` for VM images (pull, build, import, push, convert).
   * - ``systemcontainer``
     - One-off operations on a Proxmox system container (``kind: SystemContainer``): ``snapshot create|ls|rm|restore``, ``clone``, ``move``.
   * - ``workload``
     - One view over containers **and** VMs: ls, describe, stop, rm. Creation is declarative (``kind: Workload``).
   * - ``image``
     - OCI images: pull, ls, rm, tag, history, export, save/load, scan, sign, verify, sbom.
   * - ``build``
     - Build an image from a Dockerfile or Delonixfile, multi-stage, with secrets and a per-instruction cache — no daemon, no BuildKit.
   * - ``builder``
     - The build cache, and only it: ``prune`` reclaims the entries no build has used for 7 days (``--all``, or ``--filter until=<duration>``, for a limit of your own) plus the debris of builds interrupted mid-write. No image, container or volume is ever touched.
   * - ``oci-runtime``
     - A runc-compatible CLI (``create``/``start``/``state``/``kill``/``delete``) over an OCI bundle, so the engine can sit where ``runc``/``crun`` do.
   * - ``run`` · ``create`` · ``ps`` · ``start`` · ``stop`` · ``restart`` · ``rm`` · ``exec`` · ``logs`` · ``kill`` · ``attach`` · ``stats`` · ``pull`` · ``images`` · ``rmi`` · ``tag`` · ``save`` · ``load`` · ``push`` · ``cp`` · ``port`` · ``login`` · ``logout`` · ``info`` · ``events`` · ``pause`` · ``unpause`` · ``commit`` · ``top`` · ``rename`` · ``history`` · ``untag`` · ``export`` · ``import`` · ``search``
     - Docker/Podman-style root verbs. Each is the same command as the ``container``/``image``/``system`` verb it shortens, so only the executable name changes. ``wait`` takes container ids or a manifest (``-f``).
   * - ``volume``
     - Named volumes, bind mounts, network shares and per-tenant slices: create (``--driver local|nfs|cifs|smb|webdav --opt key=value``, ``--parent``), ls, describe, inspect, snapshot, prune, rm.
   * - ``bucket``
     - S3-compatible object stores (``kind: Bucket``): ls, inspect, rm — a tenant identity on a Ceph Object Gateway, or an external S3 you already run.
   * - ``secret``
     - The encrypted-at-rest secret vault behind ``run --secret``: create, set, unset, ls, inspect, rotate, rotate-key, apply.
   * - ``policy``
     - The node's admission ceiling (``kind: RuntimePolicy``): ``unset`` removes it; it is read with ``get runtimepolicies`` and changed with ``apply``.
   * - ``network``
     - User networks (bridge, overlay): create, ls, inspect, describe, connect/disconnect a running container, route, ipam, vip-pool, diagnose, prune, rm, apply.
   * - ``net``
     - Low-level network plumbing: ``netns`` (the rootless network holder), ``flow`` (per-container traffic via eBPF), ``ingress``/``egress`` (L4 firewall), ``l4guard``, ``capture`` (tcpdump on a container's interface), ``httproute`` (L7 reverse proxy), ``tunnel`` (expose a port publicly).
   * - ``stack``
     - The IaC cycle over a whole manifest: plan, apply (hot; refuses a recreate without ``--replace``), destroy, prune, wait, validate, history, rollback, init.
   * - ``manifest``
     - Work on a manifest without touching the host: render (defaults filled in), schema (generated from the Rust types), validate, convert (to the current ``apiVersion`` values).
   * - ``compose``
     - Native ``docker-compose.yml``: up, down, ps, logs, config — no Docker involved.
   * - ``cluster``
     - Kubernetes: ``create`` (local, kind mode), ``kubeadm`` (VMs + bootstrap, HA with HAProxy), ``apply`` (existing hosts over SSH), day-2 (``drain``, ``uncordon``, ``upgrade``, ``health``), ``load`` (images into the nodes), ``network`` (pod-network profiles) and ``kube generate``/``kube play``.
   * - ``backup``
     - Archives of one resource (container, pod, VM, stack): create, ls, inspect, restore, schedule, remove. The archive carries the record and the volume data, never the rootfs.
   * - ``gitops``
     - Pull sources (``kind: GitOpsSource``): a systemd timer runs one pass and exits — fetch, verify, plan, apply. ``reconcile``, ``status``, ``suspend``, ``resume``.
   * - ``serve``
     - Protocol endpoints: ``cri`` (Kubernetes ``runtime.v1``), ``api`` (local management API and Prometheus metrics), ``docker-api`` (a subset of the Docker Engine API), ``node-api`` (the ``delonix.node.v1`` contract, gRPC and HTTP/JSON), ``node-enroll`` (the enrollment authority).
   * - ``node-ca``
     - The node CA that signs fleet members' certificates: ``init``, ``revoke``. Not stable yet.
   * - ``node-enroll``
     - Enroll this host as a fleet member with a one-time token. Not stable yet.
   * - ``node-api``
     - Read a REMOTE node over the contract this engine already serves: ``info``, ``health``, ``capacity``, ``providers``. Needs ``--server`` and the client certificate ``node-enroll`` wrote; reads only — a remote mutation is refused by name. Not stable yet.
   * - ``mcp``
     - Model Context Protocol server — a local AI control surface: ``serve``, ``capabilities`` (the tool risk table), ``doctor``.
   * - ``hosts``
     - Publish the service names of exposed containers in ``/etc/hosts``: ``sync`` (``--print``, ``--off``). Not stable yet.
   * - ``system``
     - The engine itself: info, doctor, setup, features, events, df, prune, resources, metrics, monitor, ``snapshot create|restore`` of the whole node, ``boot`` (start containers after a reboot), namespace, thermal, regulate, virt.
   * - ``dashboard``
     - An htop-style TUI with RAM, network and disk usage; ``--scope container|vm|network|volume|image`` and ``--json``.
   * - ``config``
     - A small local preference (for example ``output``): get, set, unset.
   * - ``completion`` · ``man`` · ``version``
     - Shell completion (bash, zsh, fish, elvish, powershell), man pages generated from the binary, and the version.
   * - ``get`` · ``describe`` · ``delete``
     - The generic form of the per-group list, show and remove, addressed by Kind: ``get volumes``, ``describe networks lab``, ``delete secrets db-pass``.
   * - ``apply`` · ``plan`` · ``diff`` · ``drift`` · ``wait``
     - Declarative verbs over a manifest: converge, preview, compare declared/last-applied/observed for one resource, report what the *machine* changed since the last apply, block until ready.
   * - ``compatibility`` · ``migrate``
     - ``compatibility docker``/``compose`` print what is served, refused (with the reason) or missing; ``migrate assess -f docker-compose.yml`` scores a file you already have.
   * - ``provider``
     - What each provider (libvirt, cloud-hypervisor, proxmox, linux, …) can do on **this** host, measured against a versioned capability catalogue: ``ls``, ``describe``, ``matrix``.
   * - ``explain`` · ``api-resources``
     - The field reference of a Kind (``kubectl explain`` style) and the catalogue of every Kind.

Providers
---------

The local VM backends need no configuration. Remote providers (a Proxmox VE
node, and others) are declared in the node's provider file — the first of
``$DELONIX_PROVIDERS_CONFIG``, ``~/.config/delonix/providers.yaml`` and
``/etc/delonix/providers.yaml`` that exists (ADR-0054). The installer writes
one for the local backends; a Proxmox node is added like this, with the secret
kept in a file only its owner can read:

.. code-block:: yaml

   apiVersion: config.delonix.io/v1
   providers:
     - type: cloud-hypervisor
     - type: libvirt
     - type: proxmox
       url: https://pve.example:8006
       node: pve
       auth: { tokenId: 'delonix@pve!engine', tokenSecretFile: /etc/delonix/proxmox.token }

``delonix provider ls`` then shows each provider and its state without
contacting the node; the first VM operation authenticates. Environment
variables (``DELONIX_PROXMOX_*``, ``DELONIX_OPNSENSE_*``) remain accepted; the
full list is in
`docs/dev/environment-variables.md <docs/dev/environment-variables.md>`_.

Languages
=========

The CLI speaks **English by default**. ``--l18n=pt`` (or ``DELONIX_L18N=pt``)
switches everything — including ``--help`` — to Portuguese, from a gettext
catalogue embedded in the binary
(`bins/delonix/data/pt.po <bins/delonix/data/pt.po>`_). That is the only
translation of the CLI today; adding another language needs a catalogue and a
change in the code that selects it. Containers started without ``--name`` get
readable names drawn from Angolan kings, queens and places
(``njinga-benguela-07``).

Manifests
=========

A multi-document YAML in the Kubernetes shape, applied in dependency order. The
list of Kinds is printed by the engine — the only copy that cannot go stale:

.. code-block:: console

   $ delonix api-resources
   NAME              SHORTNAMES   APIVERSION                      KIND             ...   FORM
   pods              po           compute.delonix.io/v1beta1      Pod              ...   primary
   virtualmachines   vm           compute.delonix.io/v1beta1      VirtualMachine   ...   primary
   networks          net          networking.delonix.io/v1beta1   Network          ...   primary

Each Kind lives in the group of its domain — ``core``, ``compute``,
``networking``, ``storage``, ``policy`` and ``cluster``, all
``<group>.delonix.io/v1beta1`` — plus ``proxmox.delonix.io/v1alpha1`` for
``SystemContainer``. A manifest written for the earlier ``v1alpha1`` groups still
loads, converted, with a deprecation warning (``delonix manifest convert``
rewrites the file); the legacy ``apiVersion: delonix.io/v1`` is still accepted
as is. The ``FORM`` column says which Kinds are destinations and which are
shorthand: ``Workload``, ``Application``, ``Job`` and ``Dependency`` lower to
another Kind at load time, ``Ingress`` is the Kubernetes spelling of an
``HTTPRoute``, and ``Container`` and ``NetworkZone`` are being retired in
favour of ``Application`` and ``Network``.

**It converges.** ``plan`` shows what would change and why; ``apply``
reconfigures ports, volumes, networks, memory and CPU **hot, with the PID
unchanged**, and refuses — naming the field — anything that needs a recreate
unless you pass ``--replace``. There is no state file: the last applied spec is
stored on the resource (``delonix.io/last-applied``) and ownership is the
``delonix.io/stack`` label, so a resource created by hand is adopted and one
belonging to another stack is never touched. ``--detailed-exitcode`` returns
0/2/1 like ``terraform plan``, so a drift gate in CI is one command.

**The schema is generated from the code** (``delonix manifest schema``,
``delonix explain Pod.containers``), so an editor and ``apply`` cannot
disagree. A `VS Code extension <https://github.com/angolardevops/delonix-vscode>`_
wires it up and adds a template per Kind; it has its own installer:

.. code-block:: bash

   curl -fsSL https://github.com/ngolacloud/delonix/releases/latest/download/install-vscode.sh | bash

Working examples for every group are in `examples/ <examples/>`_; see also
`the stability promise <docs/cli-stability.md>`_, `the resource structure
<docs/estrutura.md>`_ and `the GitOps guide <docs/gitops.md>`_.

Operating notes
===============

Resource limits need a delegated cgroup
---------------------------------------

``-m``, ``--cpus`` and ``--pids-limit`` take effect only when the process that
starts the container owns a **delegated cgroup**. That is a cgroup v2 rule —
rootless Podman has the same requirement. From a plain SSH session the
process lives in ``session-N.scope``, a sibling of ``user@<uid>.service``, and
cannot move into a cgroup it may limit. ``delonix system setup`` diagnoses it
and gives two remedies, in this order:

**1. A delegated scope** — no root, works in the current shell, and is the
whole fix on a distribution that already delegates ``cpu`` (Ubuntu 24.04 does):

.. code-block:: bash

   systemd-run --user --scope -p Delegate=yes -- delonix run -d -m 512M --name app nginx:alpine

A systemd **user** unit with ``Delegate=yes`` gets the same for long-lived
workloads.

**2. A drop-in on** ``user@.service`` (``sudo delonix system setup --delegate``)
when step 1 still reports ``cpu`` missing, or when you need ``--cpuset``,
``--io-weight`` or the ``--device-*`` limits, which are refused (exit 69) while
the cgroup lacks ``cpuset``/``io``. Then restart the user manager — this ends
your sessions; ``daemon-reload`` alone is not enough:

.. code-block:: bash

   sudo systemctl restart user@$(id -u).service

Check it — this is the line worth putting in your provisioning:

.. code-block:: bash

   systemd-run --user --scope -p Delegate=yes -- delonix run -d --name t -m 128M alpine sleep 60
   cat /sys/fs/cgroup$(awk -F: '/^0::/{print $3}' /proc/$(delonix container inspect t | python3 -c 'import sys,json;print(json.load(sys.stdin)[0]["pid"])')/cgroup)/memory.max
   # 134217728, not "max"

With delegation the engine applies ``memory.max``, ``cpu.max``, ``pids.max``,
``memory.swap.max=0`` (a limit bounds real memory), ``memory.oom.group=1`` (an
OOM kills the container, not one process in it), and an aggregate ceiling
sized from the host so N containers without ``-m`` cannot exceed the machine.

Ports below 1024
----------------

Rootless, the host side of a published port is bound by your unprivileged
user, and the kernel reserves ports below
``net.ipv4.ip_unprivileged_port_start`` (1024 by default), so ``-p 80:80`` is
refused with the remedy. The installer's ``--low-ports`` lowers that threshold
to 80 for the **whole host** (any local program can then bind 80–1023) and
writes ``/etc/sysctl.d/99-delonix-lowports.conf`` — delete it to revert. On a
shared machine, a root-owned proxy on 80 forwarding to a high port lowers
nothing.

Golden VM images ship no password
---------------------------------

The VM images built and published by this project carry **no password on any
account**: ``root`` and ``delonix`` are locked, ``delonix`` has passwordless
``sudo``, and SSH password login is disabled. Every supported way in uses keys:
``vm create --ssh-key`` injects yours through cloud-init, and
``cluster kubeadm`` generates its own. If you need the serial console
(``delonix vm console``) to accept a login, set a password yourself — at build
time with ``delonix vm image build --root-password``, or per VM in the
cloud-init ``--user-data``.

Kubernetes CRI conformance
==========================

``delonix-cri`` is measured with the upstream ``critest`` suite (cri-tools
v1.36.0) and the result is published with its evidence:

.. list-table::
   :header-rows: 1
   :widths: 40 20 40

   * - Configuration
     - Result
     - Report
   * - Rootful with CNI, in a VM (``0.1.2``, 2026-11-19)
     - 100 of 103 specs; the two real defects found were fixed and re-verified
     - `reports/cri-conformance-0.1.2 <reports/cri-conformance-0.1.2/report.md>`_
   * - Rootless (2026-10-24)
     - 84 of 104 specs
     - `reports/cri-conformance-2026-10-24 <reports/cri-conformance-2026-10-24/>`_

In rootless mode some failures are not engine gaps: the AppArmor specs need
``CAP_MAC_ADMIN`` in the initial user namespace and some mount specs need the
suite to mount on the host, limits Docker and containerd share. One divergence
is deliberate: a container with no seccomp profile runs under the engine's
built-in allowlist, not unconfined. Reproduce with
``tests/compat/cri-conformance.sh``; the full breakdown is in
`docs/cri-conformance.md <docs/cri-conformance.md>`_.

Production readiness
====================

This is a ``0.2.x`` line. What is not proven yet, and the way out of each:

.. list-table::
   :header-rows: 1
   :widths: 32 48 20

   * - Gap
     - How it gets closed
     - Status
   * - **Upgrade and rollback across versions** under running workloads.
     - A harness and a runbook exist (`docs/operations/upgrade-rollback.md
       <docs/operations/upgrade-rollback.md>`_); compatibility between two
       different releases is not proven yet.
     - in progress
   * - **Multi-node failover.** VM HA needs an external component; live VM
       migration is NO-GO (ADR-0031).
     - Prove failover on real nodes with an SLO, or scope it out by ADR. The
       two-node overlay harness exists and has not run on two real nodes.
     - planned
   * - **External security assurance.** Audits so far are internal; one
       maintainer, no SLA.
     - External pentest, a CVE feed, and the rootful/SELinux path signed off.
       Signed releases with SBOM and provenance are already in place.
     - in progress
   * - **Scale and density** with hundreds of containers.
     - ``scripts/bench_density.sh`` exists; publish density numbers with SLOs.
     - harness ready
   * - **The default network costs a per-container slirp.** ``--net private``
       pays the same uplink start-up rootless Podman does; ``--net host`` is
       the fast path.
     - Keep the network plane warm (a pre-loaded runner pool, ADR-0095).
     - in progress
   * - **Ecosystem reach** — a young line without Docker's or Podman's
       catalogue, integrations and years of hardening.
     - Time, plus the Docker Engine API layer so existing tools can point at
       Delonix unchanged.
     - ongoing

The measured comparison with Docker and Podman, including where Delonix is
slower, is in `docs/measured-comparison.md <docs/measured-comparison.md>`_.

Architecture
============

The workspace is organised in layers (ADR-0040): **foundation** (the pure
model), **contexts** (use cases and ports: compute, stack, node, security,
networking, storage), **adapters** (one technology each: the Linux runtime,
the rootless SDN, OCI images, state, volumes, telemetry), **providers**
(libvirt, Cloud Hypervisor, Proxmox, Virtualization.framework, TrueNAS,
OPNsense, PowerDNS, btrfs, ZFS, LVM-thin, Ceph), **interfaces** (the CRI, the
management API, MCP, the node API), the **assembly** that wires them, and the
**binaries**. The directory a crate lives in is its layer, and
``scripts/arch_fitness.py`` fails the build when a dependency points the wrong
way. The current census of crates and lines is generated into
`reports/architecture.md <reports/architecture.md>`_; the narrative is in
`ARCHITECTURE.md <ARCHITECTURE.md>`_ and the contributor handbook's
`architecture page <docs/dev/architecture.md>`_.

Documentation map
=================

.. list-table::
   :header-rows: 1
   :widths: 30 70

   * - Where
     - What
   * - `Documentation site <https://ngolacloud.github.io/delonix/>`_
     - Every command with its real ``--help`` and examples, the Kinds, the
       cheatsheet, the glossary, the labs.
   * - `Contributor handbook <https://ngolacloud.github.io/delonix/handbook/>`_
     - Environment, build, architecture, crates, conventions — in English,
       Português de Angola, Français and 中文.
   * - `docs/labs <docs/labs/>`_
     - The self-checking labs.
   * - `docs/adr <docs/adr/>`_
     - Architecture decisions, one file per decision.
   * - `CHANGELOG.md <CHANGELOG.md>`_, `docs/releases <docs/releases/>`_
     - What changed in each release.
   * - `VERSIONING.md <VERSIONING.md>`_, `MIGRATION.md <MIGRATION.md>`_
     - The version lines and moving from ``delonix-runtime`` 5.x.
   * - `Rust tutorial <https://angolardevops.github.io/delonix-rust-tutorial/>`_
     - Rust, containers, OCI/CRI and a from-scratch rootless runtime (Português
       de Angola).

Community
=========

`CONTRIBUTING.md <CONTRIBUTING.md>`_ for how to send a change,
`GOVERNANCE.md <GOVERNANCE.md>`_ for how decisions are made,
`MAINTAINERS.md <MAINTAINERS.md>`_ for who makes them,
`CODE_OF_CONDUCT.md <CODE_OF_CONDUCT.md>`_ for how we treat each other, and
`SECURITY.md <SECURITY.md>`_ for reporting a vulnerability privately.

License
=======

Apache-2.0. See `LICENSE <LICENSE>`_.
