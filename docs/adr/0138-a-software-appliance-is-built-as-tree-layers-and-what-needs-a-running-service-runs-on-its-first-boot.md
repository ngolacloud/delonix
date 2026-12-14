# ADR-0138: A software appliance is built as tree layers, and what needs a running service runs on its first boot

- **Status:** Accepted (2026-12-14, by the owner). Nothing is built. **A1–A3 are answered**: the
  owner chose every recommendation on 2026-12-14 (see "Decided (2026-12-14)").
- **Date:** 2026-12-14
- **Deciders:** Walter Angolar (owner)
- **Relates to:**
  - ADR-0113. Its "P3 — closed" section left the six software appliances out and said that
    moving them "is a decision of its own, not this ADR's". This ADR is that decision.
  - ADR-0126. Layers built on the tree path are the layers published, and a pull fetches only
    the layers the client lacks. An appliance gets this only if it is built on the tree.
  - ADR-0110. `scripts/appliances/scratch-base.sh` is the `FROM scratch` + `BOOTSTRAP` floor
    every software appliance starts from.

## Context

The six software appliances are glpi, wazuh, monitoring, carbonio, freepbx and openstack. Each
one is built in four steps:
1. `scratch-base.sh` builds the floor. It is `FROM scratch`, so the tree path has built it since
   ADR-0113 P1.
2. `build-<name>.sh` boots that floor in QEMU, with `scripts/appliances/<name>-build.yaml` as the
   cloud-init seed.
3. The seed's `/root/build.sh` installs the software inside the running VM.
4. The disk the VM leaves behind is the image.

Nothing from step 2 onwards is cached. Changing the last line of a seed runs the whole install
again. Carbonio's build is allowed 5400 s.

No workflow builds these images. No file under `.github/workflows/` on `develop` names any of the
six (measured 2026-12-14). Each `images/<name>/README.md` says the builder scripts "are shared with
the CI workflow that publishes these images". That sentence is out of date.

### What each build does that needs a running service

Read from each `scripts/appliances/<name>-build.yaml` on `develop`, 2026-12-14:

| appliance | needs a running service at build | where its secrets come from today |
|---|---|---|
| **wazuh** | No. It installs the packages, then `systemctl disable --now` on all four services. | `wazuh-first-boot`, a oneshot unit, makes the CA, certificates and logins on each VM. Nothing is baked into the image. |
| **carbonio** | No. The image is "deliberately PRE-bootstrap": pinned packages, PostgreSQL 16 enabled but not configured, the video server disabled. | The operator runs `carbonio-prepare-db` and `carbonio-finish-install` on the VM. Both generate any password not given to them and save it 0600. Nothing is baked into the image. |
| **glpi** | Yes. MariaDB `enable --now`, the schema through `bin/console database:install`, the time zones through `mysql`, and an `INSERT` into `glpi_configs`. | Baked in at build. The database password is generated once per build ("Every clone of the image shares it"). The admin login is the documented `glpi` / `delonix-admin`. |
| **monitoring** | Yes. PostgreSQL, the Zabbix schema through `psql`, the `grafana_ro` role, and the Zabbix `Admin` password `UPDATE`. Zabbix is restarted and its API polled. | Baked in at build. The Zabbix and `grafana_ro` database passwords are generated once per build. Zabbix `Admin` and Grafana `admin` are the documented `delonix-admin`. |
| **freepbx** | Yes. The vendor's `sng_freepbx_debian_install.sh` is the build, and it needs MariaDB and Asterisk running. | `delonix-freepbx-first-boot` sets the admin password (from cloud-init `write_files`, or generated), the AMI secret and the private keys on each VM. |
| **openstack** | Yes. `kolla-ansible bootstrap-servers` installs Docker, and `kolla-ansible pull` pulls about 20 GiB of container images through it. | `passwords.yml` is never baked into the image. Each VM generates its own. |

The tree path runs a step in a chroot (`CHROOT_SH`, `bins/delonix/src/cmd/vmfile_tree.rs`). The
chroot has `/dev`, `/proc`, `/sys` and a tmpfs `/run`, but no init. A step that needs a database
to answer cannot run there.

The repo already has the pattern for that case. Wazuh and freepbx put the packages in the image
and do the per-machine work in a oneshot unit on first boot. Carbonio keeps to the same line, but
leaves the last step to the operator.

## Decision

**A software appliance whose install does not depend on a vendor installer is built on the tree
path.** That means:
- Its packages, files and configuration are cached layers, one per recipe line, on top of the
  floor. ADR-0113 and ADR-0126 then apply to it unchanged.
- Whatever needs a running service runs in a oneshot unit on the VM's first boot. This covers
  creating a database, importing a schema, and setting a login.
- That unit is idempotent and makes each VM's secrets on that VM, as `wazuh-first-boot` does.
- An admin password given through cloud-init `write_files` is used, otherwise one is generated
  and saved 0600 under `/root`. This is what `delonix-freepbx-first-boot` does.

**An appliance whose build is the vendor's installer, or a container pull, keeps today's
builder.** This is the line ADR-0113 drew for OPNsense, Proxmox and TrueNAS: replacing the vendor's
installer with our own assembly makes a different product.

Which appliance falls on which side, where glpi's and monitoring's service steps run, and what CI
does with the result were A1–A3. They are answered below.

## Decided (2026-12-14)

The owner's answers to the three questions below, each the recommended option:

1. **A1 — which appliances move:** wazuh, carbonio, glpi and monitoring, one PR each, in that
   order. freepbx and openstack keep today's builder.
2. **A2 — where glpi's and monitoring's service steps run:** on first boot, in a oneshot unit
   that follows `wazuh-first-boot`. Each VM gets its own database passwords. The admin password
   is taken from cloud-init `write_files` when it is given, as `delonix-freepbx-first-boot` does,
   or generated and saved 0600 under `/root`. For these two appliances this replaces the rule of
   one documented `delonix-admin` login. `verify-glpi.sh` and `verify-monitoring.sh` prove the
   first boot, as `verify-wazuh.sh` already does.
3. **A3 — what CI does:** a workflow builds each moved appliance on the GitHub runner with
   `publish=false` and runs its `verify-<name>.sh`. Publishing to ghcr is a later decision of its
   own. The same PR corrects the out-of-date README sentence about a publishing workflow.
   Carbonio joins only after its 50 GiB disk ceiling is measured against the runner's free disk.

## Open questions for the owner (answered above)

### A1. Which appliances move to the tree path

- **Recommended:** wazuh, carbonio, glpi and monitoring, one PR each, in that order. freepbx and
  openstack keep today's builder.
  - wazuh and carbonio already do nothing at build that needs a service. For them the move
    changes how the image is built and nothing about how it behaves. They go first.
  - glpi and monitoring change behaviour, see A2.
  - freepbx's build is the vendor's installer. openstack's is a 20 GiB container pull through
    Docker. Neither has a package layer worth caching on its own.
- Alternatives:
  - only wazuh and carbonio: no appliance changes behaviour, and glpi and monitoring stay as they
    are;
  - none: the six stay as ADR-0113 left them.

### A2. Where glpi's and monitoring's service steps run

- **Recommended:** on first boot, in a oneshot unit, following `wazuh-first-boot`.
  - Each VM gets its own database passwords.
  - Each VM gets an admin password that was given through cloud-init, or generated and saved
    0600.
  - This replaces, for these two appliances, the rule written in `glpi-build.yaml`: "one
    documented, changeable credential -- glpi / delonix-admin". wazuh, carbonio and freepbx
    already do not follow that rule.
  - Cost: the first boot is slower by the schema import (not measured). A failure moves from the
    build to the place where the VM runs. `verify-glpi.sh` and `verify-monitoring.sh` must then
    prove the first boot, as `verify-wazuh.sh` already does.
- Alternatives:
  - **A final pass in a VM at build time**, like the SELinux relabel pass ADR-0113 kept. The
    packages are cached, the image behaves exactly as today, and the shared database passwords
    and `delonix-admin` stay. The build still needs KVM and a VM with the appliance's RAM.
  - **The database on first boot, `delonix-admin` kept.** Each VM gets its own database
    passwords, and the documented login stays as it is today.

### A3. What CI does with the moved appliances

- **Recommended:** a workflow builds each moved appliance on the GitHub runner with
  `publish=false` and runs its `verify-<name>.sh`.
  - Publishing to ghcr is a later decision of its own.
  - The out-of-date README sentence is corrected in the same PR.
  - Carbonio's 50 GiB disk ceiling must be measured against the runner's free disk before it
    joins.
- Alternatives:
  - build by hand as today (`vm image build -f images/<name>/vm.yaml`). No CI cost, and no proof
    that the image still builds;
  - build and publish to ghcr in the same workflow as the goldens.

## What must be measured before the first PR

- **Package scripts in the chroot.** Some maintainer scripts start or restart a service. Under
  systemd in a chroot, `systemctl start` is expected to be ignored, but this has not been checked
  for these packages: the Wazuh indexer and dashboard, the pinned zextras packages, MariaDB and
  Grafana. Each one should install in the chroot with rc 0 and leave its unit enabled or
  disabled exactly as today's image does.
- **The same image.** For wazuh and carbonio, three things are compared with today's build: the
  package list (`dpkg-query`, already written to `/usr/share/delonix-packages.tsv`), the units
  that are enabled, and the owners and modes under `/etc` and `/opt`. These follow ADR-0113 S2's
  method.
- **First boot.** For glpi and monitoring, the time from `running` to the web login answering,
  measured on Cloud Hypervisor and on libvirt.

## Phases

| Phase | What | Done when |
|---|---|---|
| M0 | the measurements above, on wazuh | the chroot install has rc 0, and the packages and enabled units match today's image |
| M1 | wazuh on the tree path | builds from `scratch-base` + layers, `verify-wazuh.sh` passes on both backends, and a warm rebuild that changes the last line is timed |
| M2 | carbonio on the tree path | as M1, plus `carbonio-prepare-db` and `carbonio-finish-install` complete on a booted VM |
| M3 | glpi | its first-boot unit makes the database and the login, then installs and activates GRC Manager, switches on NIS2 and DL 125/2025, and imports and switches on the Lei n.º 9/26 framework; `verify-glpi.sh` proves two VMs from one image have different database passwords |
| M4 | monitoring | as M3, for Zabbix, `grafana_ro` and Grafana |
| M5 | CI (A3) | the workflow builds and verifies M1–M4 on the runner |

## Consequences

- A warm rebuild of a moved appliance costs only the steps that changed, plus making the disk,
  instead of a full install in a VM.
- The build no longer boots the appliance with its own RAM. `scratch-base.sh` ends with
  `BOOT firmware`, so one VM pass is left: the short appliance pass, with no network, that
  ADR-0113 P3 kept for `grub-install` and `grub-mkconfig`. For example, wazuh's 6 GiB of RAM is
  then needed to run the image, not to build it.
- A moved appliance is published and pulled by layer (ADR-0126). Layers are shared only after an
  identical prefix, so an appliance shares its floor with another image only if both have the
  same `BOOTSTRAP` line.
- A plugin in an appliance follows the same split. Its files are a layer. Its tables, and any
  login it needs, are made by the first-boot unit. The glpi image has carried one since r2
  (#1454): the GRC Manager plugin (`grcmanager`, pinned release ZIP). Since r3 (#1458) it also
  imports Angola's Lei n.º 9/26 as a custom framework. Today all of it runs at build:
  `plugin:install` / `plugin:activate`, the framework selection through `config:set`, and the
  CSV import into the plugin's tables. On the tree path, the unzip and the CSV are a layer. The
  rest writes to the database, so it moves into glpi's first-boot unit, after the schema (M3).
- freepbx and openstack keep a build that needs KVM, a VM with their RAM, and no cache.
