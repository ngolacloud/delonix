# ADR-0146: An appliance VM gets its own admin login, and the engine says where it is

- **Status:** **Accepted** (2026-12-16, by the owner, with every recommendation). **L-a built
  2026-12-20** (D1: `delonix appliance` makes the password, keeps it in `<vm>-admin`, records
  `credentials:` and hands the file in through the seed; measured on glpi, see "L-a, as built").
  **L-b built 2026-12-21** (D2 for wazuh: the record points at `/root/wazuh-passwords.txt` and
  the summary prints the `vm ssh` command; measured, see "L-b, as built"). Carbonio is not
  declared, for the reason given there. **L-c built 2026-12-21** (D3: the summary's login line
  is the user and ADR-0048's `(vendor default — change it)`, checked by position; the
  four Proxmox images and TrueNAS declare theirs since 2026-12-21, measured; OPNsense does not,
  see "L-c, as built"). L-d is not built.
- **Date:** 2026-12-16
- **Deciders:** Walter Angolar (owner)
- **Number:** 0146, measured with 0144 and 0145 (see ADR-0145).
- **Relates to:**
  - ADR-0144 (`delonix appliance`). This ADR decides what that verb does about the login.
  - ADR-0145. This ADR defines the grammar of its `io.delonix.appliance.login` key.
  - ADR-0048 D4. `credentials:` keeps a reference to a `kind: Secret` and never the value.
    `vm ls --credentials` prints `(secret NAME)` unless `--reveal` is given, and a vendor default
    prints with `(vendor default — change it)`. This ADR adds no new display. It fills the field.
  - ADR-0138 A2. glpi and monitoring move their logins to a first-boot unit (phases M3, M4).
    Until then they bake one login into every copy of the image.

## Context

Each appliance sets its admin login differently today. Measured from `scripts/appliances/` on
`develop`, 2026-12-16:

| appliance | where the admin login comes from | can the creator give one? |
|---|---|---|
| freepbx | `delonix-freepbx-first-boot` reads `/etc/delonix/freepbx-admin-password`. Otherwise it generates one and writes `/root/freepbx-admin.txt` (0600). A password shorter than 12 characters is refused. | **yes**, through cloud-init `write_files` |
| wazuh | `wazuh-first-boot` runs the vendor's password tool and keeps its output in `/root/wazuh-passwords.txt` (0600), and the enrolment password in `/root/wazuh-agent-enrolment-password`. | no, it always generates |
| carbonio | The operator runs `carbonio-finish-install`. Any password not given is generated and saved under `/root/.carbonio-*-password`. | yes, but by hand on the VM |
| glpi | Baked at build: `glpi` / `delonix-admin`, and a database password that "every clone of the image shares" (`glpi-build.yaml`). | no |
| monitoring | Baked at build: Zabbix `Admin` and Grafana `admin` are `delonix-admin`, and the database passwords are per build (ADR-0138). | no |
| opnsense, truenas, proxmox-* | Set by the vendor installer at build, from `root-password` in `scripts/appliances/answer-*.toml`. `vm.rs` says the published images use `delonix-admin`, but the published OPNsense answered `root` / `opnsense` when measured on 2026-12-08. | no: no cloud-init |

So three kinds exist: a login the creator can hand in, one the appliance makes for itself on its
first boot, and one baked into every copy. A person running `delonix appliance` should not have to
know which kind they got.

## Decision

The `login` key of ADR-0145 says which kind an image is. Its grammar is
`user=<name>;password=<source>`, and there are three sources.

### D1 — `password=file:<path>`: the engine makes the password and hands it in

The image reads an admin password from `<path>` on its first boot, if the file is there.
`freepbx` already does this.

The verb then does the following:
1. It generates 24 random characters, or reads `--admin-password-file` if one is given. The
   password is never read from argv.
2. It stores the password as a `kind: Secret` named `<vm>-admin`.
3. It records `credentials: {user, password: {secret: <vm>-admin, key: password}}` on the VM.
4. It delivers the file through the cloud-init `write_files` of the seed it already builds, mode
   0600, owner root.

The secret never appears in the VM record, in `vm describe`, or in a process's argv.
`vm ls --credentials --reveal` prints it, as ADR-0048 already provides.

### D2 — `password=generated:<path>`: the appliance makes it, and the engine points at it

The image generates its own login on the VM (wazuh, carbonio). The engine does not read it out
of the guest. It records `credentials: {user, note: "on the VM: <path>"}`, and the summary prints
the command that shows it:
`delonix vm ssh <vm> -- sudo cat <path>`. `CredentialsSpec`
(`crates/contexts/delonix-compute/src/domain/credentials.rs`) already has `password` optional and a
`note`, so this needs no new field.

### D3 — `password=build-default:<value-or-unknown>`: every copy shares it, and the engine says so

The appliance cannot take a login from outside (glpi and monitoring until ADR-0138 M3/M4, and
OPNsense, TrueNAS and Proxmox, which have no cloud-init). The summary prints the login with
`(vendor default — change it)`, which is ADR-0048's existing rule, on a line of its own. A
default is never printed as if it were this VM's own login.

### D4 — an image with no `login` key

The summary prints `login: not declared by this image`. The engine never invents a login. This is
ADR-0048 rule 3.

## Decided (2026-12-16)

The owner accepted every recommendation below:
- **L1:** one path, `/etc/delonix/admin-password`.
- **L2:** the engine points at a password the appliance generated, and does not copy it.
- **L3:** wazuh keeps generating its own.

## Open questions for the owner (answered above)

### L1. One path in the guest, or one per product

- **Recommended:** one path, `/etc/delonix/admin-password`, for every image that takes D1.
  `delonix-freepbx-first-boot` reads it first and keeps reading its old path, so an image already
  published goes on working.
- Alternative: each product keeps its own path, and the `login` key names it. This needs no change
  to freepbx, but every new first-boot unit picks a path of its own.

### L2. D2's secrets: point at them, or copy them into the engine

- **Recommended:** point at them (D2 as written). The password lives in one place, the one the
  appliance wrote, and the engine never holds a secret it did not make.
- Alternative: after `ready`, copy the file into a `kind: Secret` over `vm ssh`. Then
  `vm ls --credentials --reveal` works the same for every appliance. The cost is two copies of
  one secret, and the one in the engine goes stale when someone changes the password in the
  product.

### L3. wazuh: take a given password, or keep generating

- **Recommended:** keep generating (D2). The vendor's tool changes the indexer users, the API users
  and the keystores together, and `wazuh-first-boot` already works around two of its defects
  (see the comment above its password step). Feeding it a given password changes code that was
  measured to work.
- Alternative: a given password for the dashboard `admin` only, through D1. This gives the same
  experience as freepbx, at the cost of changing a working first-boot unit.

## Phases

| Phase | What | Done when |
|---|---|---|
| L-a | D1 for freepbx: the verb writes the file, the `kind: Secret` and `credentials:` | two VMs from one image have different web admin passwords, and each logs in with the one `vm ls --credentials --reveal` prints for it |
| L-b | D2 for wazuh and carbonio | the summary prints the `vm ssh` command, and that command prints a password that logs in |
| L-c | D3 for the build-default appliances | the summary's login line carries `(vendor default — change it)`, checked by its position on the line, not by a substring |
| L-d | glpi and monitoring move from D3 to D1, together with ADR-0138 M3 and M4 | as L-a, for each of them |

## L-a, as built (2026-12-20)

**What the verb does.** For an image whose `login` is `password=file:<path>`, and only when the
VM is about to be created (a VM that exists keeps the login its own first boot set):

1. 24 characters of `[A-Za-z0-9]` from `/dev/urandom` (rejection sampling, so no letter is
   likelier than another), or the file `--admin-password-file` names. A given password keeps
   everything but one trailing newline, and is refused below 12 characters, above 256, with a
   control character or with a second line. The 12 is not product knowledge: every image that
   takes a password today (glpi, monitoring, freepbx) refuses fewer on its first boot, inside the
   guest, where the person running the verb never reads the log.
2. `kind: Secret` `<vm>-admin`, keys `password` and `appliance_vm=<vm>`. The second key is how a
   re-create after `vm rm` tells its own leftover secret (replaced) from a person's secret that
   happens to have the name (refused, with `--name` and `secret rm` as the two ways out). The
   refusal comes before the pull, so a taken name costs no download.
3. `credentials:` on the VM record, the reference only (`appliance_login.rs`).
4. The file, through the seed `vm create --user-data` builds. The document is the engine's own
   seed (`build_user_data_with_files`, the same function as the engine's), so the account, the
   SSH keys and the console's autologin are what they always were, plus one line.

A create that fails removes the secret again, and the user-data document, which holds the
password in clear, is removed whatever happens.

**One departure from the text of D1: the file is written from `bootcmd`, not `write_files`.** A
`write_files` list in user-data replaces the one an image bakes in `/etc/cloud/cloud.cfg.d`
whole, the trap measured on 2026-12-15 for `runcmd` (the engine's seed claims `bootcmd` and
nothing else for that reason). `bootcmd` runs on every boot, so the line writes the file only
when its stamp under `/var/lib/delonix/seed-files/` is absent: a first-boot unit that deletes the
file after reading it does not get it back on the next boot. The password stays inside one
single-quoted word handed to `printf`, a shell builtin, so it is never the argv of a process.

**Measured on 2026-12-20**, two VMs from the published glpi build
(`sha256:1bd210e08008…`), with `login: user=glpi;password=file:/etc/delonix/admin-password` added
to the local copy of its contract (the published tag does not carry the key yet):

- `vm ls --credentials` printed `glpi  (secret p5a-one-admin)` and `glpi  (secret
  p5a-two-admin)`; `--reveal` gave two different 24-character passwords; `vm describe` printed
  neither.
- In the guest, `/etc/delonix/admin-password` was `root:root`, mode 600, 25 bytes, and its
  sha256 was the secret's. `cloud-init.log` ran `config-bootcmd` with SUCCESS, and the stamp was
  there.
- `glpi-first-boot` logged `admin password set (given at creation)` and deleted the file.
- **The web login**, through GLPI's own form with its CSRF token, run inside each guest against
  `127.0.0.1` with the password on stdin. On each of the two VMs, its own revealed password gave
  `302` to `/front/central.php` and the other VM's password gave `400`; a made-up one gave `400`,
  and the right one again gave `302`, so the `400` is the refusal and not a second request going
  wrong.
- **Two things this measurement found that are not this phase's.** The host was saturated
  (`/proc/pressure/io` full avg300 22.5 %, load 19–26 on 22 cores), and the first try of one VM
  hit `glpi-first-boot`'s own `TimeoutStartSec=1800` with 13.5 s of CPU used; re-created half an
  hour later it finished in about 5 minutes. The first boot is bounded by the disk, and 1800 s is
  not enough on a busy one. And `glpi-first-boot.service` and
  `monitoring-first-boot.service` name their databases in `After=` but not `cloud-init.service`,
  unlike freepbx's unit. This list first said that nothing orders them; **that was wrong, measured
  2026-12-21.** Both images are Ubuntu 24.04, whose `cloud-init.service` declares
  `Before=sysinit.target`, and every ordinary service starts after `sysinit.target`. On a glpi VM
  with `cloud-init.service` held back 40 s, the published unit still started 2.4 s after it
  finished.

**What L-a did not do.** The Context table above is out of date for glpi and monitoring: since
ADR-0147 T3 and T4 both read `/etc/delonix/admin-password` (they are D1 images, and the glpi recipe
now declares `login`). freepbx is not a published appliance, and `delonix-freepbx-first-boot`
still reads only `/etc/delonix/freepbx-admin-password`, so L1's "reads the new path first" is
not built. No published tag carries `login` until `scripts/appliances/publish-contract.py` is run
again, which is the owner's act, as it was for ADR-0145 C3.

## L-b, as built (2026-12-21)

**What the verb does.** For an image whose `login` is `password=generated:<path>`, and only when
the VM is about to be created (as for D1):

1. After `vm create` returns, it records `credentials: {user, note: "on the VM: <path>"}` on the
   VM (`appliance_login::pointer`). No password, and no `kind: Secret`: the engine holds nothing it
   did not make (L2), so nothing goes stale when someone changes the password in the product.
2. The summary's login line is the user, then where the password is, then the command that
   prints it, in that order:
   `admin  (made on the VM, in /root/wazuh-passwords.txt)  delonix vm ssh siem -- sudo cat /root/wazuh-passwords.txt`.
   The line is the same whether the record holds the note or not, because the image says where
   the file is either way. A path with a character a shell would read is quoted twice, once for
   the shell the line is pasted into and once for the guest's, since `vm ssh` hands what follows
   `--` to the guest joined by spaces. A test runs the line through `sh` twice and gets the path
   back as one word.

`images/wazuh/vm.yaml` declares `login: "user=admin;password=generated:/root/wazuh-passwords.txt"`.
As with glpi, no published tag carries the key until `publish-contract.py` is run again.

**Measured on 2026-12-21**, the published wazuh build (`sha256:a47c77873238…`), with that `login`
added to the local copy of its contract, on cloud-hypervisor:

- `vm ls --credentials -o json` gave `user: admin`, `password: null` and
  `note: "on the VM: /root/wazuh-passwords.txt"`. No secret was created.
- The summary printed the line above, with this VM's name.
- That command, pasted as printed, exited 0 and printed the vendor tool's output: 49 lines, one
  of them `The password for user admin is …`.
- **The login.** Run inside the guest against `127.0.0.1`, with the password on stdin: the
  indexer (`:9200`, basic auth) and the dashboard's own `/auth/login` both gave `200`. The same
  password with one character added gave `401` on both, and the printed one again gave `200`, so
  the `401` is the refusal and not a second request going wrong.

**Carbonio is not declared.** Its image carries no password at all. `/root/.carbonio-admin-password`
is written by `carbonio-finish-install`, which the operator runs by hand with the machine's FQDN
(`images/carbonio/README.md`). Until then the file does not exist, and the command the summary
would print fails. Its admin user, `zextras@<domain>`, is also a fact of that run and not of the
image. D2 is true of carbonio only after a step the engine does not take, so the image keeps no
`login` key and the summary says `login: not declared by this image` (D4). Declaring it belongs
with whatever makes carbonio's install part of the first boot.

**Two things this measurement found that are not this phase's** (both in the `/sprint` plan):
- A re-run of `delonix appliance` on a VM that exists builds a new publish plan. The VM's own
  `127.0.0.1:8445` is held (by the VM itself), so the plan takes `8446`, waits on a port nothing
  publishes, and ends in DX-8503 every time. Measured three times with `--ready-timeout 40`, while
  `curl` got `302` on `8445`. This is the same family as the plan's item 68 (a VM's own port
  refused as someone else's).
- The ready check's `reqwest` client takes `HTTPS_PROXY` from the environment, and its target is
  always `127.0.0.1`. Seen once: with `HTTPS_PROXY` pointing nowhere, the check to the right port
  never settled while `curl` got `302` from it. Not measured against a control.

## L-c, as built (2026-12-21)

**What the verb does.** For an image whose `login` is `password=build-default:<value-or-unknown>`,
the summary's login line is the user, two spaces, and `(vendor default — change it)`, and nothing
after it: `root  (vendor default — change it)`. The flag is the same catalogue entry
`vm ls --credentials` prints (ADR-0048), so the two never say it in two ways, and it stands where
a password would stand, so the default is never read as this VM's own login. The default itself is
not printed, with or without `unknown`: an unchanged default is the live password, and ADR-0048
shows one only under `--reveal`. Nothing is recorded on the VM: there is no secret, and the image
already says what the login is.

The test checks the line by position (prefix the user, then two spaces, then the flag as the
suffix, and nothing left over), not by a substring, and checks that the value never appears.

**What L-c did not do.**
- **OPNsense declares no login yet.** Its published image answers only on its own static LAN
  address and only on libvirt, so its login was not measured against the digest ADR-0145 C3
  republished. The recipe stays without the key, and the summary says `login: not declared by this
  image` (D4), which is true.
- The other five were measured on 2026-12-21 against their published digests, by calling the
  product's own API twice: the declared login is accepted, and the same user with another password
  gets 401. `root` / `delonix-admin` on Proxmox VE 9.2, Backup Server 4.2, Mail Gateway 9.1 and
  Datacenter Manager 1.1 (`/api2/json/access/ticket`, realm `pam`), and `truenas_admin` /
  `delonix-admin` on TrueNAS SCALE 25.10.5 (`/api/v2.0/system/info`). Their recipes now carry
  `login: "user=…;password=build-default:…"`. **A published tag carries the key only after
  `publish-contract.py` runs again for it.**
- Not measured live: the line is a pure function, and the summary prints what it returns (the
  L-b measurement shows that path on a real VM).
- Read in the code, not measured: `vm ls --credentials` looks a VM's vendor default up by the
  image's name (`credentials::vm_default`), and `delonix appliance` stores its pull as
  `<product>-<digest>` (`opnsense-1a2b3c4d5e6f`), which no entry of that table matches. So a VM
  the verb made shows no vendor default there, while the summary does. This is in the `/sprint`
  plan.

## Consequences

- An appliance that can take a login gets one per VM, and its creator never has to log into the
  guest to learn it.
- An appliance that cannot take one says so where the person reads the URL. A shared default is
  no longer silent.
- The engine holds a secret only when it made the secret, so it never holds a stale copy of one
  the appliance rotated.
- glpi and monitoring keep a shared login until ADR-0138 M3 and M4 are built. This ADR does not
  move that work forward. It makes the gap visible.
