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

Delonix is a container and microVM engine for Linux, written in Rust. A single
``delonix`` binary runs OCI containers and pods as an ordinary user, with no
central daemon; runs microVMs on Cloud Hypervisor; applies declarative
manifests with a ``plan``/``apply`` cycle; and starts a local Kubernetes
cluster without Docker. A companion binary, ``delonix-cri``, serves the
Kubernetes Container Runtime Interface.

:Documentation: https://ngolacloud.github.io/delonix/
:Releases: https://github.com/ngolacloud/delonix/releases
:License: Apache-2.0

.. contents:: **Contents**
   :depth: 1
   :local:

Project status
==============

Delonix is at version ``0.2`` and has a single maintainer. It has not been
used in production yet, and a minor release may still change commands, flags
and manifest fields (see `VERSIONING.md <VERSIONING.md>`_). It is a good fit
today for a development machine, CI and experiments on one host. Bug
reports and questions are welcome in the
`issue tracker <https://github.com/ngolacloud/delonix/issues>`_.

Requirements
============

- Linux on ``x86_64`` or ``aarch64``. Releases ship binaries for both. The rest
  of this list is about Linux; macOS and Windows have `their own section
  <macOS and Windows_>`_.
- A distribution in the Debian/Ubuntu, Fedora/RHEL, openSUSE or Arch family:
  the installer uses its package manager.
- cgroup v2, unprivileged user namespaces, and a ``/etc/subuid`` +
  ``/etc/subgid`` range for your user. The installer adds the range when it is
  missing.
- ``/dev/kvm``, only for microVMs.
- ``sudo``, only to install. The engine itself then runs as your user.

``delonix system doctor`` checks a host and prints the fix for each missing
item. It changes nothing.

Install
=======

On Linux, one command installs the signed binaries and the runtime dependencies:

.. code-block:: bash

   curl -fsSL https://github.com/ngolacloud/delonix/releases/latest/download/install.sh | bash

Check the result:

.. code-block:: bash

   delonix version
   delonix system doctor

The installer checks ``SHA256SUMS`` against its minisign signature, and each
binary against ``SHA256SUMS``, before it installs the binaries. Options go after
``bash -s --``, for example ``… | bash -s -- --user``:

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
     - Skip the microVM dependencies.
   * - ``--with-cri``
     - Also install ``delonix-cri``, for a Kubernetes node.
   * - ``--low-ports``
     - Allow publishing ports below 1024 without root (see
       `Ports below 1024`_).
   * - ``--uninstall`` [``--purge``]
     - Remove the binaries and keep the state. ``--purge`` also deletes
       ``/etc/delonix``, ``/var/lib/delonix`` and ``~/.local/share/delonix``,
       where your rootless containers, images and volumes live (with ``--user``,
       only ``~/.local/share/delonix``). A directory it could not remove is
       named, and the uninstall exits with an error.

The comment block at the top of ``install.sh`` documents every option.

macOS and Windows
-----------------

There the engine runs in a Linux guest, and ``delonix`` is a native client that
drives it. On a Mac with Apple Silicon and macOS 13 or newer, the same command
installs the client; only ``--user``, ``--version`` and ``--uninstall`` apply:

.. code-block:: bash

   curl -fsSL https://github.com/ngolacloud/delonix/releases/latest/download/install.sh | bash

On Windows (x86-64 or ARM64) with WSL2, in PowerShell, without an administrator:

.. code-block:: powershell

   irm https://github.com/ngolacloud/delonix/releases/latest/download/install.ps1 | iex

Both check the same signature as on Linux. Then create the guest, once:

.. code-block:: bash

   delonix machine doctor
   delonix machine init

See `docs/macos.md <docs/macos.md>`_ and `docs/windows.md <docs/windows.md>`_.

Verifying a download by hand
----------------------------

Take the public key from the ``MINISIGN_PUBKEY`` line of an ``install.sh`` you
already trust, not from the download you are checking:

.. code-block:: bash

   BASE=https://github.com/ngolacloud/delonix/releases/latest/download
   curl -fsSLO "$BASE/delonix-x86_64-linux"
   curl -fsSLO "$BASE/SHA256SUMS" && curl -fsSLO "$BASE/SHA256SUMS.minisig"
   minisign -Vm SHA256SUMS -P '<MINISIGN_PUBKEY from install.sh>'
   sha256sum -c SHA256SUMS --ignore-missing

From source
-----------

.. code-block:: bash

   git clone https://github.com/ngolacloud/delonix.git && cd delonix
   make doctor      # checks the build environment, changes nothing
   make build       # the release binaries, into target/release
   make install     # into ~/.local/bin

``make help`` lists every target. The contributor handbook explains the
toolchain and how to prepare a machine:
`docs/dev/build-and-test.md <docs/dev/build-and-test.md>`_.

Quick start
===========

Every command in this section was run against the latest release before it
was written here.

**A container**, as your own user:

.. code-block:: bash

   delonix run -d --name web -p 8080:80 nginx:alpine
   curl localhost:8080
   delonix ps
   delonix logs web
   delonix exec web nginx -v
   delonix rm -f web

``-p 8080:80`` binds to ``127.0.0.1``. Name an address to listen elsewhere:
``-p 0.0.0.0:8080:80``. The short verbs (``run``, ``ps``, ``logs``…) are the
same commands as their grouped form (``delonix container run``).

**Change a running container.** Ports can be added without restarting it; the
process keeps its PID:

.. code-block:: bash

   delonix run -d --name web -p 8080:80 nginx:alpine
   delonix container update web --publish-add 9090:80
   curl localhost:9090
   delonix rm -f web

**A declarative stack.** A network and a pod on it, previewed before it is
applied:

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
   delonix plan -f stack.yaml       # what would change
   delonix apply -f stack.yaml      # make it so
   delonix get pods
   delonix plan -f stack.yaml       # now reports nothing to change
   delonix stack destroy -f stack.yaml

``delonix plan --detailed-exitcode`` exits ``0`` when there is nothing to
change and ``2`` when there is, so a drift check in CI is one command.

**A microVM** (needs ``/dev/kvm``):

.. code-block:: bash

   delonix vm image pull ghcr.io/ngolacloud/delonix-vm-base:ubuntu-24.04 --name ubuntu
   delonix vm create dev --disk ubuntu --ssh-key @$HOME/.ssh/id_ed25519.pub --wait
   delonix vm ls
   delonix vm ssh dev
   delonix vm destroy dev -f

``--ssh-key`` takes the key itself, or ``@<file>``. ``--wait`` returns when the
VM answers on the network; the SSH server inside can take a little longer to
start.

**A local Kubernetes cluster**, without Docker:

.. code-block:: bash

   delonix cluster create --name dev
   kubectl get nodes
   delonix delete clusters dev

The nodes are ``kindest/node`` containers run by the engine and bootstrapped
with ``kubeadm``. ``cluster create`` adds a ``delonix-dev`` context to your
kubeconfig and makes it the current one.

**Compose and build.** ``delonix compose up -d``, ``ps`` and ``down`` read a
``docker-compose.yml``, and ``delonix build -t <name> .`` builds an image from
a ``Dockerfile``, with no daemon involved.

How it works
============

**No central daemon.** Each ``delonix`` command does its work and exits. A
detached container keeps a small supervisor process of its own, which records
the exit code and runs the health check (``--health-cmd``, or the image's
``HEALTHCHECK``). Rootless networking keeps a shared network holder process
for your user.

**Rootless networking.** By default each container gets its own network
namespace with a ``slirp4netns`` uplink. ``delonix network create`` makes a
user network: containers that join it reach each other by name.

**Manifests.** A multi-document YAML in the Kubernetes shape, applied in
dependency order. There is no state file to keep next to it: the resources a
stack owns carry the ``delonix.io/stack`` label. The engine prints the Kinds
it serves:

.. code-block:: console

   $ delonix api-resources
   NAME       SHORTNAMES   APIVERSION                      KIND      NAMESPACED   DOMAIN     FORM
   networks   net          networking.delonix.io/v1beta1   Network   false        net-conn   primary
   pods       po           compute.delonix.io/v1beta1      Pod       true         compute    primary
   …

``delonix explain Pod`` prints the field reference of a Kind, and
``delonix manifest schema`` the JSON Schema of every manifest, generated from
the code.

**Scriptable output.** List commands accept ``-o json``. Errors use classed
exit codes: ``4`` means the resource does not exist, ``5`` a conflict (for
example, a name already in use), ``69`` that the host cannot provide what was
asked. ``run`` and ``exec`` return the workload's own exit code.

Command groups
==============

``delonix --help`` prints this map, and ``delonix <command> --help`` documents
each command with examples. The
`documentation site <https://ngolacloud.github.io/delonix/>`_ carries the same
help for every command, the Kinds and their fields, and a cheatsheet.

.. list-table::
   :header-rows: 1
   :widths: 80 20

   * - Commands
     - Area
   * - ``container`` · ``run`` · ``create`` · ``ps`` · ``start`` · ``stop`` · ``restart`` · ``rm`` · ``exec`` · ``logs`` · ``kill`` · ``attach`` · ``stats`` · ``cp`` · ``port`` · ``pause`` · ``unpause`` · ``top`` · ``rename`` · ``pod`` · ``oci-runtime`` · ``vm`` · ``appliance`` · ``systemcontainer`` · ``workload``
     - Workloads
   * - ``pull`` · ``images`` · ``rmi`` · ``tag`` · ``save`` · ``load`` · ``push`` · ``commit`` · ``history`` · ``untag`` · ``export`` · ``import`` · ``search`` · ``login`` · ``logout`` · ``image`` · ``build`` · ``secret`` · ``builder``
     - Artifacts
   * - ``volume`` · ``bucket``
     - Storage
   * - ``network`` · ``net`` · ``hosts``
     - Networking
   * - ``app`` · ``cluster``
     - Clusters
   * - ``explain`` · ``api-resources`` · ``apply`` · ``plan`` · ``wait`` · ``manifest`` · ``diff`` · ``drift`` · ``migrate`` · ``stack`` · ``compose`` · ``gitops`` · ``pipeline`` · ``telemetry``
     - Declarative
   * - ``get`` · ``describe`` · ``delete``
     - Resources
   * - ``compatibility`` · ``serve`` · ``mcp``
     - Serve
   * - ``init`` · ``version`` · ``policy`` · ``plugin`` · ``config`` · ``system`` · ``backup`` · ``provider`` · ``dashboard`` · ``completion`` · ``man``
     - Engine
   * - ``info`` · ``events``
     - System
   * - ``node-ca`` · ``node-enroll`` · ``node-api``
     - Advanced

Languages
=========

The CLI speaks English. ``--l18n=pt`` (or ``DELONIX_L18N=pt``) switches its
messages to Portuguese.

Operating notes
===============

Resource limits need a delegated cgroup
---------------------------------------

``-m``, ``--cpus`` and ``--pids-limit`` take effect only when the process that
starts the container owns a delegated cgroup, as with rootless Podman. A plain SSH
session does not, and there ``delonix run -m …`` refuses with exit code ``69``
rather than start a container without the limit. Start it in a delegated
scope:

.. code-block:: bash

   systemd-run --user --scope -p Delegate=yes -- delonix run -d -m 512M --name app nginx:alpine

``delonix system setup`` explains the state of the current session and the two
ways to fix it, one of them a system-wide drop-in
(``sudo delonix system setup --delegate``). Without ``--delegate`` it changes
nothing.

Ports below 1024
----------------

Rootless, the host side of a published port is bound by your user, and the
kernel reserves ports below ``net.ipv4.ip_unprivileged_port_start`` (1024 by
default), so ``-p 80:80`` is refused. The installer's ``--low-ports`` lowers
that threshold for the whole host and writes
``/etc/sysctl.d/99-delonix-lowports.conf``; delete that file to revert it.

VM images ship no password
--------------------------

The VM images this project builds have no password on any account: ``root``
and ``delonix`` are locked, and SSH password login is disabled. Log in with the
key you pass to ``vm create --ssh-key``.

Documentation
=============

.. list-table::
   :header-rows: 1
   :widths: 30 70

   * - Where
     - What
   * - `Documentation site <https://ngolacloud.github.io/delonix/>`_
     - Every command with its help and examples, the Kinds, the cheatsheet,
       the glossary.
   * - `Contributor handbook <https://ngolacloud.github.io/delonix/handbook/>`_
     - Building, testing, the architecture and the crates.
   * - `examples/ <examples/>`_
     - Example manifests, by API group.
   * - `CHANGELOG.md <CHANGELOG.md>`_
     - What changed in each release.

Community
=========

`CONTRIBUTING.md <CONTRIBUTING.md>`_ explains how to send a change,
`GOVERNANCE.md <GOVERNANCE.md>`_ how decisions are made,
`MAINTAINERS.md <MAINTAINERS.md>`_ who makes them, and
`CODE_OF_CONDUCT.md <CODE_OF_CONDUCT.md>`_ how we treat each other. Report a
vulnerability privately as described in `SECURITY.md <SECURITY.md>`_.

License
=======

Apache-2.0. See `LICENSE <LICENSE>`_.
