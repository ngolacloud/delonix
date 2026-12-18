# Monitoring (Zabbix + Grafana + Prometheus + Loki + NetFlow) — build a qcow2 image

This folder builds a pre-wired monitoring stack on Ubuntu 24.04: Zabbix 7.0 LTS,
Grafana, Prometheus, Alertmanager, the blackbox and node exporters, Loki with
Alloy, a NetFlow/sFlow collector (goflow2) and a WireGuard hub, with the data
sources and a starter dashboard already connected. It is **a cloud image with
software installed**: it still runs cloud-init, so
`vm create --ssh-key/--hostname/--user-data` work.

```
images/monitoring/
├── vm.yaml                         the recipe's front end: the tag, and that the build needs network
├── Vmfile                          the recipe: FROM ubuntu:24.04, then monitoring-install and the files below
├── monitoring-install              what the build runs: packages, binaries, configuration, dashboards; pins at its top
├── monitoring-first-boot           what runs once on each VM: database, passwords, admin logins, data sources
├── monitoring-first-boot.service   its systemd unit (oneshot, once per VM)
├── after-first-boot.conf           zabbix-server, nginx and Grafana wait for the first boot, and stay down if it failed
├── monitoring-vpn                  the WireGuard hub's helper (`monitoring-vpn add/ls/rm`)
├── 90-delonix                      sudoers: no password for the `delonix` user
└── README.md                       this file
```

## How it is built (ADR-0147 D3)

The Vmfile starts `FROM ubuntu:24.04`, which is the published
`delonix-vm-base:ubuntu-24.04`: taken from your image store, or pulled once from
`ghcr.io/ngolacloud/delonix-vm-base`. No floor is built for this image, and
nothing runs during the build: `monitoring-install` installs and configures, and
enables the services without starting them.

The image carries **no database and no password**. `monitoring-first-boot` makes
them on each VM, the first time it boots (ADR-0138 A2):
- the Zabbix database, its schema and its password, and `grafana_ro`, the
  read-only role Grafana's direct database connection uses, with its own password;
- the frontend's `zabbix.conf.php`, so the setup wizard never shows;
- one admin password for Zabbix (`Admin`) and Grafana (`admin`): the one written
  to `/etc/delonix/admin-password` through cloud-init (today with
  `vm create --user-data`; the appliance verb of ADR-0144 will do it for you,
  ADR-0146), which is then deleted, or else one generated on the VM and kept in
  `/root/monitoring-admin.txt` (0600);
- Grafana's `secret_key`, which encrypts the data sources' passwords, and the
  data sources themselves.

So two VMs from this image never share a login or a database password. Zabbix,
nginx and Grafana start only after the first boot has succeeded.

## 1. What you need

- `delonix` with network for the build (the packages and the release assets)
- room for the base (172 MiB) and the image (1.29 GiB) in your image store, plus the
  build's own scratch space (not measured)
- `qemu-system-x86_64` with **KVM** and `cloud-localds`, to run the verifier

## 2. Build it

From the repository root:

```bash
delonix vm image build -f images/monitoring/vm.yaml
```

Measured on 2026-12-17: 36 min 51 s with the base already in the store, on a
host running two other image builds; 33 min 16 s are the 30 steps inside the
guest (mostly the packages and the release archives). The result is 1.29 GiB,
against 1.68 GiB for the image the old builder made; the root filesystem is
3.60 GiB, 341 packages.

## 3. Check the result

```bash
delonix vm image ls
delonix vm image describe monitoring-7.0
```

## 4. Prove it serves something

Booting is not serving. The verifier boots the image twice over (one VM given a
password, one not, booted a second time) and proves the logins, every data
source and the starter dashboard:

```bash
./scripts/appliances/verify-monitoring.sh "$(delonix vm image describe monitoring-7.0 | awk '/^Path:/{print $2}')"
```

## 5. Boot a VM from it

```bash
delonix vm create mon --disk monitoring-7.0 --wait
delonix vm ssh mon -- sudo cat /root/monitoring-admin.txt
```

The VM takes the image's recorded 2 vCPU and 4 GiB unless you pass `--vcpus` or
`--memory`. Its first boot creates the database, imports the Zabbix schema and
sets the passwords; Zabbix, nginx and Grafana wait for it, so the pages answer
only once it is done. Zabbix is at `http://<vm-ip>/` and Grafana at
`http://<vm-ip>:3000/`. Ports and product notes are in
[`scripts/appliances/README.md`](../../scripts/appliances/README.md).

## 6. Publish it

```bash
delonix vm image push monitoring-7.0 ghcr.io/ngolacloud/delonix-vm-appliances:monitoring-7.0
```

The tag is the Zabbix series, with no build number (ADR-0147 D1). A rebuild
replaces the tag, and the digest names the build.

## Troubleshooting

- **Zabbix or Grafana does not answer** — the first boot may still be running,
  or it failed: `systemctl status monitoring-first-boot` and
  `/var/log/monitoring-first-boot.log`. A failed first boot runs again from the
  start at the next boot.
- **`No space left on device`** — see the disk figure in section 1.
