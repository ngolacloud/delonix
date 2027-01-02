# CLI stability promise

> **How this page relates to [VERSIONING.md](../VERSIONING.md).** Delonix is on
> the `0.x` line (current: 0.4.0). Until `1.0.0`, a **minor** release MAY break a
> CLI, API, JSON or schema contract, and every such break is recorded as
> `BREAKING` in the [CHANGELOG](../CHANGELOG.md); a **patch** never does. This
> page lists what the project already treats as stable and tries hard not to
> break even within `0.x`, and **it becomes the strict SemVer contract from
> `1.0.0`**.

An engine without a contract does not get automated. Whoever writes a `Makefile`, a CI
step or a deploy script needs to know what can break on an upgrade — and the
answer "it's 0.x, anything can break" is true and useless: it guarantees that nobody
depends on anything, which is the same as nobody adopting it.

This page lists what is committed to and what is not within `0.x`,
which is what most projects at that stage are missing. From `1.0.0` it is
the project's SemVer contract.

## Stable — kept stable within 0.x, contractual from 1.0.0

**The container lifecycle verbs**, with the names and the semantics that
Docker and Podman give them:

```
container run  create  ps  stop  start  restart  kill  rm  exec  logs  attach  stats
                wait   inspect   port   rename   pause   unpause
image     pull  ls  remove (rm)  tag  save  load  push   build (delonix build)
root      run  create  ps  start  stop  restart  kill  rm  exec  logs  attach  stats
          pull  images  rmi  tag  save  load  push            (aliases of the above)
          cp  port  login  logout  info  events              (aliases of the above)
          wait                                        (polymorphic — see below)
```

Specifically, what is guaranteed:

* **The command name and the order of positional arguments.**
* **The short and long flags listed above and their meanings** — on
  `run`: `-d`, `-i`, `-t`, `-p`, `-v`, `-e`, `--name`, `--rm`, `--net`
  (alias `--network`), `--pull`, `--platform`, `--umask`, `--cgroupns`, `--cidfile`, `--shm-size`, `--restart`,
  `--memory`, `--memory-reservation`, `--memory-swap`, `--pids-limit`, `--cpus`,
  `--cpu-shares`, `--blkio-weight`, `--oom-score-adj`,
  `--entrypoint`, `-w`, `-u`, `--cpuset` (alias `--cpuset-cpus`), `--ipc`,
  `--pid`, `--uts`, `--stop-signal`, `--stop-timeout`, `--init`,
  `--volumes-from`, `--mount`, `--label`, `--label-file`, `--annotation`,
  `-P` (alias `--publish-all`), `--no-healthcheck`, `--add-host`, `--wait`,
  `--health-*`; on `exec`:
  `-i`, `-t`, `-e`, `-w`, `-u`. (A test in
  `main.rs` checks both lists against the real `clap` tree, instead of
  relying on reading it.) **`-i`/`-t` on `run`/`create` behave as in docker**
  — a foreground `run`, being *daemonless*, inherits the operator's stdout
  and stderr, and with `-i` its stdin too, so the interactive shell,
  `test -t 0` and the exit code match `docker run -it`. Without `-i` the
  process's stdin is `/dev/null`: `echo x | run … cat` prints nothing.
  `exec` follows the same rule: without `-i` (and without `-t`) the command
  reads `/dev/null`, so `echo x | exec <c> cat` prints nothing and
  `echo x | exec -i <c> cat` prints `x`.
  `-t` also changes behaviour: a foreground `run -t` synthesizes a pty (the same
  `setup_console` machinery as PID 1's console), connects it to the
  process's stdio (`setsid` + `TIOCSCTTY` + `dup2`) and pumps from the
  master to the operator's stdio in raw mode. So `isatty(1)` is true
  inside the container **even when the operator's stdout is a pipe** —
  `echo x | run -t … sh -c 'test -t 1'` passes. (Without `-t` nothing
  changes: inherited stdout/stderr, no pty.)
* **The exit codes** — see the "Exit codes" section below.
* **The JSON output of `inspect`** — fields may be ADDED, never removed
  nor have their type changed.
* **The top-level (`root`) verbs are aliases of the group ones** — `delonix run` IS
  `delonix container run`: same flag struct, same handler, same exit
  codes, by construction (there is no second contract to break). They inherit the promise
  above; what is NOT YET promised is full flag and behaviour parity
  with a reference version of Docker/Podman — that measurement is work in
  progress, outside this set.

> **Why the top-level verbs exist.** The familiarity of someone coming from
> Docker/Podman is worth more than the purity of a CLI without synonyms, and the
> stated goal is to swap the executable and keep the flow. Each top-level verb is a
> full `clap` subcommand that carries the SAME argument struct and dispatches to the
> SAME handler as the group — there is no second code path to diverge, and `--help`
> is the same module for module. That is why they fall under the stability promise
> above, and not under a separate one: what `delonix container run` promises,
> `delonix run` promises along the same line. This covers `run`, `create`, `ps`,
> `start`, `stop`, `restart`, `rm`, `exec`, `logs`, `pull`, the container verbs
> `kill`, `attach`, `stats`, and the image ones `images` (alias of `image ls`),
> `rmi` (alias of `image rm`), `tag`, `save`, `load`, `push`.

> **More root aliases.** Through the SAME mechanism (`clap` subcommand, SAME
> handler, verbatim docs): `cp` and `port` (alias of
> `container cp`/`container port`), `login` and `logout` (alias of `image
> login`/`logout`), and `info` and `events` (alias of `system info`/`system
> events`). An operator who writes `docker cp`, `docker login`, `docker info`
> or `docker events` only has to swap the executable. `inspect` and `diff` are NOT at the
> root — see the resolution policy right below.
>
> Five more container verbs have a root form through
> the same mechanism (`clap` alias, SAME handler): `pause`, `unpause`,
> `commit`, `top` and `rename` (alias of `container pause`/`unpause`/`commit`/
> `top`/`rename`). `docker pause`, `docker commit`, `docker top` and `docker
> rename` just swap the executable. `update` is NOT at the root: `docker update`
> is about resource LIMITS, whereas Delonix's `container update` is about
> live reconfiguration (ports/volumes/bandwidth) — distinct
> semantics, so it stays only in group form. Two more image verbs have one too,
> `history` (alias of `image history`, like `docker history`) and `untag`
> (alias of `image untag`, like `podman untag`).
>
> **Generic command names: a resolution policy, never a guess.** Three names
> in the table collide with meanings this engine already had or that would be
> ambiguous; they are resolved by a written rule, not by guesswork:
>
> * **`wait` is a single verb with two forms, chosen by GRAMMAR.** One or
>   more container positional operands ⇒ the `docker wait` form (blocks
>   until each one exits and prints the exit code — the SAME handler as
>   `container wait`). Zero operands ⇒ the manifest form (`delonix wait -f
>   <file>`, the one this engine already had). The two grammars are disjoint;
>   mixing them — a container operand alongside `-f`/`--timeout` — is
>   REFUSED out loud, never resolved silently. The container form
>   inherits the `container` group's promise; the manifest one is still classified
>   with the rest of the manifest surface (NOT stable).
> * **`inspect` and `diff` are TYPE-SCOPED.** There is no generic `delonix
>   inspect <name>` that decides on its own whether the name is a container or an
>   image: `container inspect` resolves only containers (the JSON of `docker
>   inspect`), `image describe` only images, `container diff` only containers, and
>   `delonix diff`/`delonix wait -f` at the root are of the MANIFEST. It is the same
>   rule that keeps separate operations with different effects (removing a resource vs
>   cleaning up unused ones): a generic resolver that guessed the Kind is
>   exactly what this CLI refuses to do.

> **The image's `USER` is the default user (ADR-0062).** `container run` of an
> image that declares `USER` runs as that user, as in Docker
> and Podman. `--user 0` (or `user: "0"` in a manifest) is the
> explicit way to stay root. An image without `USER` runs as uid 0. And a container with a
> non-root user does not own its rootfs nor re-claim host bind
> mounts: it writes only where the image gives it ownership, in an empty named
> volume, or wherever the host's permissions allow.

> **`image ls` is the canonical name**, like the other "list"-type leaves
> (`network ls`, `volume ls`, `vm ls`, `secret ls`, `stack ls`, …), following
> the Docker/Podman pattern this same document already cites for the container
> verbs. `image remove` is canonical, with `rm` as its alias. **`image list` is accepted as a visible alias of
> `image ls`** (`delonix image --help` shows `ls … [alias: list]`), so both
> spellings work.

## Exit codes

> With `--detailed-exitcode`, a
> `stack plan` whose plan has a `Conflict` — a resource with the `delonix.io/stack` stamp
> of another stack — answers `5` (`DX-5601`), the same as `stack apply` would
> refuse with, and outranks `2`, even though a conflict is not a
> change. A gate written as "`0` passes, `2` is drift, the
> rest is error" is correct as written, and one that tests `[ $? -eq 0 ]` sees
> red exactly where `apply` would fail. Without the flag, `plan`
> answers `0`.

> `stack plan` (and `plan`) plans with `apply`'s flags, `--prune` included.
> Without `--prune`, a resource this stack owns that the manifest no longer declares
> is still listed (`-`), but as **kept**: `changed: false` in `-o json` and outside
> `--detailed-exitcode` — otherwise a drift gate without pruning would answer `2`
> forever, because the accompanying `apply` never removes it. With `--prune` the
> removal is a change (`2`). `action` is still `delete`, and `planDigest` does not change.

> `stack apply --dry-run` (and
> `delonix apply --dry-run`, the same path) prints the manifest with
> defaults to stdout, and also runs everything `apply` runs before the first write
> and exits as it would — a plan that `apply` refuses does not pass the preview:
>
> * `5` (`DX-5601`) with a resource another stack stamped;
> * `5` (`DX-5390`) with a `--plan-digest` that is no longer the plan;
> * `1` (`DX-1000`) with a Replace or a Reboot without `--replace` or `--reboot`,
>   with a typo in those flags, or with a value that does not have the
>   `<Kind>/<name>` shape, a name or `all`;
> * `77` (`DX-7000`) when the state root cannot be read and prepared.
>
> No resource is created nor changed and no revision is recorded. But the root
> is not left untouched: the stores create their directories and the tunnels'
> keyring key, as `stack validate` does. Whoever only wants the manifest, without
> the machine, has `delonix manifest render`, which answers `0`.

| code | meaning |
|---|---|
| `0` | success |
| `1` | failure without its own class (the usual default) |
| `2` | invalid usage (the `clap` one) — and, in `stack plan --detailed-exitcode`, "there are changes" |
| `3` | the resource exists but **is not running** |
| `4` | that resource **does not exist** |
| `5` | **conflict** — the name is already taken; and, in `stack plan --detailed-exitcode` and `stack apply --dry-run`, a plan with a resource another stack stamped (`DX-5601`) |
| `69` | **a capability this host does not have** — a tool not installed, a backend unavailable |
| `74` | **the filesystem said no** — disk full, impossible path |
| `77` | **permission denied** — the fix is a permission, then retry |
| `124` | **the deadline ran out** — `stack wait --timeout`, and whatever else gets a deadline |

`3` and `4` are not made-up numbers: they are the LSB status codes that
`systemctl` still speaks (`3` = the program is not running, `4` = no such
unit). `5` has no convention behind it — it is the next free number, below
the range the shell uses (`126`/`127`, and `128+N` for signals).

**`74` and `77` give I/O failures a class of their own**, and a script with
`*) exit 1` still falls into the same branch. `77` is
carved out of `74` by the error's `kind`, because that is how it arrives: measured
against a state root with no write bit, `volumes create` and `secret create`
both come back as permission denied. It is the most actionable failure there
is — fix the permission and retry — so it does not share a number with
a full disk.

**`69` and `124`.** `69` is `sysexits.h`'s `EX_UNAVAILABLE`; `124` is
what `timeout(1)` returns when the deadline passes, and is therefore already at the
fingertips of whoever wraps a command in one. They exist because they have **real
producers**, not to fill out a table: a `stack wait` that runs out of
time must not answer the same number as a broken apply, in the command whose
whole function is to be read by CI, and a missing `wg`/`virt-customize`/`ngrok`
must not be indistinguishable from a typo in a flag. A reconciler's
next two calls are opposite: wait longer, or stop and
install something.

```bash
delonix stack wait -f delonix-manifest.yaml --timeout 120
case $? in
  0)   ;;                     # everything up
  124) exit 0 ;;              # still coming up — the next pipeline run retries
  69)  echo "this node is missing a tool" >&2; exit 1 ;;
  *)   exit 1 ;;              # anything else: stop
esac
```

### The dictionary number: `DX-CDNN`

The exit code and the `DX_*` say the **class**. The `DX-CDNN` number says **which failure**
(ADR-0043): the thousand is the class, the hundred the domain, the last two digits the failure, and `00` the
class itself. The CLI prints it on the error line — `error[DX-4501] no such VM: dev` — and
`delonix explain DX-4501` says what it means and what to do (`--json` for scripts). The
full dictionary is in `delonix explain codes` and on the
[Codes dictionary](codigos.html) page, generated from the same table.

**A number never changes meaning nor is reused**: one can be added, and a failure
that ceases to exist has its number retired. The accompanying message may be rewritten and is
translated; the number is the contract. While a spot in the engine does not yet have its own entry,
it answers with its class's generic entry (`DX-4000`, `DX-1000`, …).

### The textual identity: `DX_*`

The number serves whoever reads `$?`. Whoever reads **text** — an HTTP client, a `-o
json` consumer, a logging pipeline — has the `DX_*` code, which is the same
classification spelled differently:

| `DX_*` | code | when |
|---|---|---|
| `DX_NOT_FOUND` | `4` | that resource does not exist |
| `DX_NOT_RUNNING` | `3` | exists, but is not running |
| `DX_CONFLICT` | `5` | the name is already taken |
| `DX_UNAVAILABLE` | `69` | a capability this host does not have |
| `DX_TIMEOUT` | `124` | the deadline ran out |
| `DX_IO` | `74` | the filesystem said no — disk full, impossible path |
| `DX_PERMISSION_DENIED` | `77` | permission denied — an `Error::PermissionDenied`, or an I/O error whose kind is permission denied |
| `DX_INVALID_ARGUMENT` · `DX_REGISTRY` · `DX_SYSCALL_FAILED` · `DX_INVALID_STATE` | `1` | failures without their own number |

**These names are a contract**: a code may be ADDED; an existing one
never changes spelling or meaning.

The relation is **asymmetric on purpose**. A `DX_*` always maps to ONE
number — if it mapped to two, `$?` and the text would contradict each other for the same
failure. But `1` carries SEVERAL codes, because it is the "no own class" bucket and
the text can afford to be finer-grained: each NUMBER is a promise that has to
hold for the rest of `0.x`, while `DX_REGISTRY` next to
`DX_INVALID_ARGUMENT` costs nothing. There is a test requiring both halves of this
rule, including that the bucket stays a bucket.

The code goes out in the **management API** (`delonix serve api`), as a field
of the error body — `{"error": "...", "code": "DX_NOT_FOUND"}` — next to the
`error` field: the ADR-0005 rule (adding yes, removing or
changing type no) holds here as it holds in `-o json`.

**What still has no code of its own, and it is honest to say so:** *temporary failure*
was considered and left out — there is today no error variant that produces it (the
retry that exists happens inside the engine and never reaches the caller). Publishing
a number that nothing builds is a number that can never come back.

What this solves is concrete: without a class, a reconciler — the `Makefile`, the CI step, the
bash loop driving this CLI — cannot tell "create, because it's missing"
from "stop, because it failed" without reading the error MESSAGE. And the message is
translated (`--l18n=pt`), so a script doing `grep 'no such'` works on the
machine where it was written and stops classifying on a node with a different locale.

```bash
delonix container inspect web >/dev/null 2>&1
case $? in
  0) ;;                       # it's there
  4) delonix container run -d --name web nginx ;;   # missing — create it
  3) delonix container start web ;;                 # exists, stopped — start it
  *) exit 1 ;;                # anything else: stop, don't guess
esac
```

**The exit code of a `run`/`exec` is still that of the WORKLOAD, not of the engine.**
A foreground `run` returns the container process's code, `exec` the
command's, and `healthcheck` exits `1` when unhealthy. The consequence to remember: a container that exits `4` exits `4`,
so **the `$?` of a `run`/`exec` is never read as one of the classes above** — that
number was chosen by the workload, not by the engine.

**What is left out**, and it is honest to say so: a host precondition still to
be satisfied (a session without cgroup delegation, for instance) has no code
of its own — the engine warns and continues, so there is no failure to classify. And
the groups still not stable (see the list further below) may answer `1` where
a stable command already answers `4`: `workload describe` of a name that does not
exist is the known case.

## Stable in content, not in format

**The `ls`/`ps` tables.** The columns may change width, order or
gain siblings — they are made for humans and are measured by actual content. A script
that does `awk '{print $3}'` on them breaks, and that does not count as a contract
break.

**For automation there is `-o json`**, and it is the stable one: a JSON array per
resource, fields may be ADDED but not removed nor have their type changed
(ADR-0005). Verified working (2026-09-25, `delonix-runtime` 4.4) in `container ps`,
`image ls`, `volume ls`, `network ls`, `vm ls`, `secret ls`, `workload ls` and in the
generic `get <plural>` verb (`get pods`, `get volumes`, …), which is the listing
path of Kinds without their own `ls`. Pods are listed by `pod ps` (alias `pod ls`)
or `get pods`, and the `storage` group merged into `volume`. Also `inspect` and `-q`/`--quiet`. **Measured
exception:** `backup ls` does not yet accept `-o json`.

## The manifest schema — stable, and the most important one

> The declarative format is what people put into
> git and review in a PR. A `delonix-manifest.yaml` only gets versioned if it is known
> not to break on its own.

For Kinds with a typed spec — **`Container`, `Pod`, `Volume`, `Network`** —
it is guaranteed, within `0.x`:

* **A field is never removed, nor changes type, nor changes meaning.**
* **A new field is always optional** and has a default that preserves the
  previous behaviour. A manifest written today still does the same thing
  tomorrow.
* **An old name that gets renamed is still accepted as an alias** (as
  with `restart`→`restartPolicy`, `options`→`mountOptions`,
  `wg_ip`→`wgIp`).
* **Each Kind has a canonical `apiVersion` in its domain group**, at
  `<group>.delonix.io/v1beta1` — `core`, `compute`, `networking`, `storage`,
  `policy` and `cluster` — plus `proxmox.delonix.io/v1alpha1` for
  `SystemContainer`. `delonix api-resources` says which one each Kind has. The
  earlier `v1alpha1` groups still load, converted to the canonical form with a
  deprecation warning; the legacy `delonix.io/v1` loads unchanged, with no
  warning about its `apiVersion`. A Kind only accepts **its own group** (or the
  legacy spelling).

The truth is not this text, it is the schema: **`delonix manifest schema`** emits it
from the code itself (ADR-0007), and the same file is published at
[`schema/v1/delonix.json`](schema/v1/delonix.json). A repository test
fails if the published one stops matching the generated one, precisely so this page cannot
lie.

What the schema REFUSES, and it is worth knowing because it is what shows up
underlined in the editor: an unknown field (a typo), **a `kind` the engine does not
know** — a typo in the name, or a removed Kind — and **an `apiVersion` that is not
the group for that Kind**. A validator that disagrees with the engine is
worse than none, because the green check is what people follow.

Point the editor and write manifests with completion and validation:

```yaml
# yaml-language-server: $schema=https://ngolacloud.github.io/delonix/schema/v1/delonix.json
apiVersion: compute.delonix.io/v1beta1
kind: Pod
metadata: { name: web }
spec:
  containers:
    - name: web
      image: nginx:1.27
```

There is also a VS Code extension that brings this already wired, plus a template per
Kind: [`angolardevops/delonix-vscode`](https://github.com/angolardevops/delonix-vscode).
It points to the SAME file published above — fetched live, not embedded —
so the editor and `stack apply` cannot disagree.

To know what changed between two versions, there is no hand-written page —
that would be the second source of truth ADR-0007 abolished. There is a command:

```bash
scripts/schema-diff.sh v0.2.0          # from that tag to the current tree
scripts/schema-diff.sh v0.3.0 v0.4.0   # between two tags
```

It compares field by field (name and type), not the raw JSON, and exits **1** when there
are differences — it serves directly as a CI gate. A field removed or with its
type changed is flagged as a **contract break**, which is what this section
promises will not happen.

**All Kinds have a generated schema:** `delonix explain <Kind>` answers for every Kind that
`delonix api-resources` lists (37 Kinds at 0.4.0), with the
canonical names (`VirtualMachine`, `KubernetesCluster`, `NetworkPolicy`, `Gateway`,
`Router`, `Bucket`; the old names `Vm`/`Cluster`/`FirewallPolicy`/`Tunnel`/
`NetworkGateway`/`ObjectStorage` still resolve as an alias). If
a future Kind arrives without a schema, `delonix explain` refuses it, saying which Kinds
have one, instead of omitting it.

> **Merged Kinds.** The replacement for `Egress` is a `NetworkPolicy` with
> `direction: egress`, for `Storage` a `kind: Volume` with an `nfs:`/`cifs:`/`webdav:`
> block, and for `ShareVolume` a `kind: Volume` with a `share:` block. Those three
> names are **refused** at load, with a message naming the replacement. `Dependency` exists: it is sugar that reduces
> to a `NetworkPolicy` on load.

## The node's providers file — `config.delonix.io/v1`

`providers.yaml` (ADR-0054) says which providers a node has, how the engine reaches
each one, and which one serves a request that names none. It also accepts an
OPNsense appliance (`type: opnsense`, ADR-0059) and the
`networkDefaults` block, which says which provider answers each network role
(`segment`, `gateway`; `nat`, `ipam` and `dns` are refused until someone
serves them exists). It also accepts `type: powerdns` (ADR-0064 D6): the
credential of the ENGINE ITSELF for a PowerDNS server (`url`, `controllers`, `auth.keyFile`,
`allowPlainHttp`), used only to remove the gateway records the Proxmox
node writes and never removes. `defaultProvider` is still only the compute one. It is looked for in
this order, and **the first file that exists wins, without merging**:
`DELONIX_PROVIDERS_CONFIG`, `$XDG_CONFIG_HOME/delonix/providers.yaml` (or
`~/.config/…`), `/etc/delonix/providers.yaml`.

It is a published format, with the same promise as the manifest schema within
`0.x`: **a key is never removed nor changes meaning, a new key is
always optional, and `apiVersion: config.delonix.io/v1` only changes with a `v2`**
that does not ship without `v1` continuing to be read.

The truth is the schema, generated from the types the engine reads:
**`delonix provider config schema`**, published at
[`schema/v1/providers.json`](schema/v1/providers.json), with the same test
failing if the published one stops matching the generated one. The schema refuses an
unknown key, another version, a provider type that does not exist, and a secret
written in the file itself (`tokenSecret`, `password`, `secret` — only by
reference: `tokenSecretFile`, `passwordFile`, `secretFile`, `secretRef`).

The schema says whether the file is **well written**; `delonix provider config
validate` says whether it **works**: a
`defaultProvider` or a `networkDefaults` without an entry in the file, a token
file or secret readable by other users, a CA that does not exist. Neither of the two contacts a node.

```yaml
# yaml-language-server: $schema=https://ngolacloud.github.io/delonix/schema/v1/providers.json
apiVersion: config.delonix.io/v1
defaultProvider: libvirt
providers:
  - type: libvirt
  - type: opnsense
    url: https://fw.example
    auth: { keyFile: /etc/delonix/opnsense.key, secretFile: /etc/delonix/opnsense.secret }
networkDefaults:
  gateway: opnsense
```

## NOT stable — may change in any version

* **`serve cri`, `serve api`, `serve node-api`, `serve node-enroll`, `serve docker-api`** — protocol surfaces
  under construction. `docker-api` publishes its coverage at
  `delonix serve docker-api --matrix`, and that table is what says what exists
  today, not this promise. The **management API** (`serve api`) is local (unix
  socket, only the same uid) and has no published contract: do not build automation
  on it — the CLI exists for that, with `-o json`. Its routes are
  **frozen** (fixes only) while the local node contract that replaces it
  is built (ADR-0040 and ADR-0041, both *Accepted* on 2026-10-06); a promise for that
  contract only enters this page once its first wave closes. `serve node-enroll` is the
  enrollment authority (ADR-0097): it trades a one-time token for a short client
  certificate.
  The routes that changed the network **without the container's record** —
  `/v1/net/firewall/:ip`, `/v1/net/egress[/:bridge]`, `/v1/net/attach-extra…` and
  `DELETE /v1/net/attach/:id/:ip` — answer **`501` with
  `DX-6302`**: the next reapply would undo what they wrote, and they only covered the
  primary IP of a container with multiple networks. The path is the CLI (`net ingress`,
  `net egress`, `network connect`/`disconnect`), which goes through the record.
* **The `delonix` executable name belongs to this engine.** The control plane does
  not produce a binary with that name (ADR 0038 of the control plane); a `delonix`
  installed by this project is always the CLI described on this page.
* **`compatibility`** — `compatibility docker` (the same table as `serve
  docker-api --matrix`, as a top-level verb and with `-o json`) and
  `compatibility compose` (the Compose Specification, key by key: served, refused
  with a reason, missing). `cri`/`oci` are not covered — the CRI number lives in
  [cri-conformance.md](cri-conformance.md). No promise on fields yet — the format
  may change shape to accommodate new surfaces.
* **`provider`** — `ls`/`describe`/`matrix`: what each provider (libvirt,
  cloud-hypervisor, proxmox, linux, opnsense) declares against the capability
  catalog (ADR-0050; catalog 1.5.0 at 0.4.0), measured on the host. The types are
  `compute`, `network`, `storage`, `image` and `gateway`; a `gateway` answers the
  network rows. The capability NAMES (`vm.snapshot.memory`,
  `net.namespace-isolation`, …) and the six states are what a script reads, and
  they follow the catalog version (`catalog_version` in the JSON): a new entry bumps
  the minor, renaming or removing one bumps the major. The table columns and the
  JSON shape beyond those fields may still change.
* **`machine` (macOS only)** — the host-native launcher's surface
  (`machine init|start|stop|rm|ls|status|ssh|exec|console|doctor`, ADR-0036)
  is new and still settling, and it exists on **no other platform**: on
  Linux `delonix machine` is a hidden refusal, because
  this engine genuinely has no machine manager there. What is already a promise
  is the **pass-through**: any command that is not `machine …` is forwarded to
  the engine in the guest and its exit code comes back unchanged, so the engine's
  own classed codes mean the same on macOS as on Linux. See `docs/macos.md`.
* **`app`** (`delonix app deploy`) — the youngest
  surface in the CLI: it builds a project `delonix init` generated, installs
  its chart into a cluster and holds a tunnel open on a public URL. It
  orchestrates commands that are themselves not stable (`cluster`,
  `net tunnel`) plus Helm, so its flags will move; nothing about it is
  promised yet.
* **`cluster`, `vm`, `pod`, `workload`, `net`, `systemcontainer`** —
  the surface is still settling. (The `kind: Pod` *schema* is stable, see
  above; what is not stable is the `delonix pod` command group.)
  > **There are no `storage`/`sharevolume` groups.** Their surface lives
  > in `delonix volume`.
* **`volume`, `network`, `secret`** — only the `-o json` output and (for `Volume`/
  `Network`) the manifest schema have a promise (see the two sections
  above); the rest of the imperative surface (`create`/`rm`/`inspect` and their
  flags) has never had its own promise reviewed. `volume` in particular
  absorbed `storage`/`sharevolume` and is still settling.
* **`apply`, `plan`, `wait`, `stack`, `manifest`, `get`, `describe`,
  `delete`, `diff`, `drift`** — the native reconciliation cycle (IaC). The
  SCHEMA of the manifests these commands consume is already stable (section
  above); the VERBS and flags of these commands themselves (`--detailed-exitcode`,
  `--prune`, `--replace`, …) have never had their own review, and the most
  recent Kind (`Service`) is still gaining wiring in some of these paths.
* **`migrate`** — `migrate assess` reads a compose file you already have and says
  what this engine serves, refuses and does not implement. It is a REPORT (it does not create, does not
  pull, does not run), and the table behind it is `compatibility compose`'s —
  a dated measurement, which moves as the engine gains keys.
* **`compose`** — native `docker-compose.yml` support. `profiles`, top-level
  `configs`/`secrets` and multi-file (`-f a -f b`) are served; the YAML
  `include:` directive is the remaining refused key (use `-f a -f b`).
  `compose run` publishes no port and joins the service's first network only.
  `delonix compatibility compose` prints the full key-by-key coverage.
* **`system`, `dashboard`, `completion`, `init`, `man`, `config`,
  `explain`, `api-resources`, `version`** — utilities/introspection, no
  promise declared.
* **`hosts`** — `hosts sync` publishes in `/etc/hosts` the service names of
  exposed containers (ADR-0048); new surface, no promise yet.
* **`mcp`** — the Model Context Protocol server (ADR-0025), new surface. The
  `stdio` transport is the supported one (one AI client child process per
  session, never a daemon); a local HTTP transport, should it come to exist, would be
  loopback-only with a local token, as `serve api` is already local-only and without a
  published contract — do not build automation on it yet.
* **`plugin`** — `delonix plugin install|push|ls|rm` and `plugin index add|ls|rm`
  (ADR-0159). New surface, no promise yet, for the commands or for the plugin and
  index formats, which carry a `formatVersion` and refuse any other. It was a
  hidden word that refused `docker plugin`; that one is not implemented.
* **`policy`** — `delonix policy unset`, the only imperative verb of
  `kind: RuntimePolicy`. New surface, no declared promise — the
  `policy.json` it removes is read by `container run`/
  `vm create`; `kind: RuntimePolicy` (`stack apply`) is its declarative form, and
  this verb removes it. Reading goes through `delonix get runtimepolicies`/
  `delonix describe runtimepolicy <name>`, the generic verbs, which inherit
  the promise (or lack thereof) of those verbs and not one of their own for this group.
* **`backup`** — NOT stable while the
  archives gain verbs. The **archive format** is a different thing and has its
  own guard: `backup.json` carries a version number and a reader that does not
  recognise it REFUSES instead of guessing a layout it never saw.

  The verbs: `delonix backup create <kind> <name>`;
  `delonix backup restore <archive>` — without a positional `<kind>`, which the archive
  already records (it can still be asserted with `--kind` so a mismatch is
  refused); and `delonix backup schedule`, which installs the timer **and**
  takes the first archive.

  **`system snapshot create`/`system snapshot restore`** is a different scope —
  the whole state root of a node — and not a second door for this group. It uses
  the same vocabulary as `vm snapshot`/`volume snapshot` (a point-in-time
  capture), only at node scale.
* **`gitops`** (`reconcile`/`status`/`suspend`/`resume`, ADR-0021) — new group,
  NOT stable. Acts on a `kind: GitOpsSource` that already exists;
  the source is declared with `stack apply`, like any other Kind. The record and the
  state of each pass in `$DELONIX_ROOT/gitops/` are internal state (read
  with `gitops status -o json`, never from disk).
* **`pipeline`** (`run`, `status`, `suspend`, `resume`, ADR-0137 F2/F3) — new
  group, NOT stable. Acts on a `kind: Pipeline` that already exists; the
  pipeline is declared with `stack apply`, which arms its
  `delonix-pipeline-<ns>.<name>.timer`. The run records under
  `$DELONIX_ROOT/pipelines/<ns>.<name>/runs/`, the `suspended` marker beside
  them and the step cache entries in `build-cache/` are internal state (read
  with `pipeline status -o json`, never from disk) — their shape may change
  while F4 (the release record) is built.
* **`appliance`** (`ls`, and the verb itself, ADR-0144 D1–D5) — new group, NOT
  stable until the wait for `ready` has been measured on both backends. It resolves a product to
  the one tag its repository publishes (ADR-0147 D1), preflights the host,
  pulls BY DIGEST and boots it through `vm create`. What IS a contract: the
  grammar (`--image <product>[:<version>|@sha256:…]`), that an explicit flag
  always beats the image's own default, that only the first declared port is
  published and only on `127.0.0.1` (A3), that the VM it creates is a plain VM
  managed by `vm ls`/`vm stop`/`vm rm`, and the `delonix.io/appliance`
  annotation (`<product>@<digest>`) a re-run is judged by. What is NOT: the
  summary's wording and layout, the name the pulled image is registered under
  in the store, and the host port a privileged guest port lands on when the
  first candidate is taken. The product's own `ready` check IS waited for
  (ADR-0144 D2.5): what is a contract there is that a run which prints no note
  waited for the product itself, that a timeout is DX-8503 and exit 124 with
  the VM left running, and that a check this host cannot prove is reported as
  such and never as a success. What is NOT: the number of answers the run
  requires, the gap between them and the 900 s default budget — all three are
  measurements (ADR-0145 C0), and a better measurement is allowed to move
  them.
* **`telemetry`** (`config`, `send`, `up`, `status`, `probe`, `down`, `stack`, ADR-0124 D2) — new group,
  NOT stable. It renders a `kind: Telemetry` document into the configuration of
  one OpenTelemetry Collector (`config`), writes it under
  `$DELONIX_ROOT/telemetry/` and runs the collector on it as the container
  `otel` (`up`, idempotent), says whether it is serving and whether the file
  still matches the document (`status`), and stops it (`down`). `status` also
  reports, per destination, what the collector has sent, failed, queued and has
  in flight, read from the collector's own metrics page, which `up` publishes on
  `127.0.0.1:8888` — that port, the file, the `source.json` beside it and the
  container's name are internal state, read with `telemetry status -o json` and
  never from disk or from the port directly. `probe` sends a canary with a
  unique `delonix.canary` attribute through the running collector — one record
  per signal the document carries, posted to the OTLP/HTTP port `up` publishes
  on `127.0.0.1:4318` — and then READS THE CANARY BACK out of the destination,
  from inside the collector's netns, reporting one of four outcomes per
  destination: read back, not read back, could not ask, or no read-back measured
  for that destination kind yet. A control id that was never sent is looked for
  in the same answer. Only `loki` and `prometheus` have a measured read-back
  query; the other seven destination kinds say so by name rather than guess a
  URL, so expect that list to grow. `send` writes the `kind: Telemetry` document a one-liner means
  (`--from <stack>`, `--engine`, `--to <kind>=<endpoint>`) under
  `$DELONIX_ROOT/telemetry/documents/<name>.yaml` and then does what `up` does;
  `--dry-run` prints the document and changes nothing. The document it writes is
  the whole contract: the directory it lands in is internal state like the rest,
  read with `telemetry status`, but what is IN the file is the published
  `kind: Telemetry` shape and nothing else — a shortcut that emitted its own
  dialect would be a second surface to break. The rendered collector file's shape
  may still change. `stack up|down|status` (ADR-0124 D7) runs the DESTINATIONS
  themselves on a node that had none: it creates the network
  `delonix-telemetry`, starts `loki` and `prometheus` from pinned digests, waits
  until each answers its own readiness path, and then does what `send` does. The
  container names are part of the contract and not an implementation detail —
  the engine's DNS derives `loki.delonix.internal` from them, which is how the
  document can name the destinations — so a container of that name which is not
  the stack's stops `up` by name rather than being replaced. Everything under
  `$DELONIX_ROOT/telemetry/stack/` is internal state, read with
  `telemetry stack status`; `down` leaves it in place, because what was
  collected is the reason the stack existed. Grafana comes up with them, LAST
  and by default (D7), with the Prometheus and Loki data sources provisioned at
  the fixed uids `delonix-prometheus` and `delonix-loki` — fixed because a
  dashboard refers to a data source by uid, so generated ones would make every
  dashboard unportable between two `stack up`s. Those uids and the data source
  names are therefore part of this contract; the provisioning file's path under
  `$DELONIX_ROOT` is not. `--with graylog` (D7) adds three more — graylog,
  opensearch and mongo — and is an OPT-IN for the reason the decision gives: it
  reserves about 2.5 GiB that the default stack does not. Without the flag,
  `stack up` starts exactly the three services named here.
* **`oci-runtime`** (`create`/`start`/`state`/`kill`/`delete`, ADR-0080) — the
  `runc`-compatible CLI: the engine's own init behind the runc contract,
  so it can take the place of `runc`/`crun`. New and EXPERIMENTAL surface — the
  contract it imitates is runc's, not a promise of its own by this engine, and
  the verbs/states may still change while conformance settles.
* **Everything starting with `net netns`** — internal plumbing exposed for
  debugging convenience.
* **The state file format** in `$DELONIX_ROOT`. Read via `inspect`,
  never from disk.
* **`stack history`**, **`stack rollback`** and the content of `$DELONIX_ROOT/stacks/` (ADR-0019). It is a
  record of what was applied, and the design explicitly promises that **nothing
  reads it to decide what exists**: deleting that folder does not change what `plan`, the
  `apply`, `prune` or `destroy` do — only history is lost, and there is a gate in
  the E2E battery requiring it. Automation that depends on the presence of a revision is
  betting against that promise.

## Deliberate divergence — `docker run` flags this engine does NOT bring

This table is documentation, not a stability promise: it lists the
`docker run` flags delonix does **not** implement on purpose, because they make no
sense in a *daemonless*, *rootless* engine built on **cgroup v2**. Each
line gives the reason in one sentence and, where one exists, the equivalent path in this
engine. The absence is a design decision, not a gap to fill — asking for
any of them should be refused clearly, never accepted silently.

| `docker run` flag | Why it is N/A here | Delonix equivalent |
| --- | --- | --- |
| `--cpuset-mems` | The `cpuset` controller is not delegated to cgroup v2 in rootless mode (the host does not hand over the NUMA memory nodes). | No direct equivalent; `delonix run --cpuset` covers the part (CPUs) that rootless does hand over. |
| `--memory-swappiness` | cgroup v1 only; v2 has no per-cgroup `memory.swappiness`. | No equivalent; the total memory+swap is gauged with `delonix run --memory-swap`. |
| `--oom-kill-disable` | cgroup v1 only (`memory.oom_control`); v2 removed that knob. | No equivalent; priority before the OOM-killer is done with `delonix run --oom-score-adj`. |
| `--isolation` | Windows/Hyper-V specific; this engine is Linux only. | No equivalent. |
| `--runtime` | Delonix **is** the OCI runtime (`delonix oci-runtime`), it does not delegate to another one (`runc`/`crun`). | No equivalent — the engine itself is the target. |
| `--storage-opt` | Storage is the engine's own overlay, not a per-container configurable driver. | No equivalent; managed volumes live in `delonix volume`. |
| `--volume-driver` | There are no external volume driver *plugins* in the daemonless model. | No equivalent; `delonix volume` is what manages volumes. |
| `--use-api-socket` | There is no daemon nor API socket to mount inside the container. | No equivalent — the model is daemonless. |
| `--link` | Legacy, deprecated upstream (Docker itself discourages it). | `delonix network connect` and network aliases (`delonix run --network-alias`). |
| `--sig-proxy` | Always on: a foreground `run` hands `SIGHUP`, `SIGINT`, `SIGQUIT`, `SIGTERM`, `SIGUSR1` and `SIGUSR2` to the container and keeps waiting; the third `SIGINT`/`SIGTERM` kills it. There is no switch to turn it off. | No equivalent — it is the default behaviour. |

## How a break is made, when it has to happen

A break is a **clean cut, no aliases** — the
old form fails with "unrecognized subcommand", never silently.

The rule is: **fail loud**. A compatibility alias that
changes behaviour is worse than an error.

A clean cut requires grepping
for callers across the ENTIRE workspace, not just in the documentation: an
INTERNAL caller (`delonix-cri` invokes the `delonix` CLI) can be left out of
date — see [cri-conformance.md](cri-conformance.md).

## Discovering commands via TAB

In Fish, run `delonix completion shell fish | source` to enable completion
in the current session. After `delonix ` or `delonix container `, press TAB to see
`ps` and `ls` with the same description. In `delonix image `, both `remove` and `rm`
should appear. The shell controls the column layout. In Bash, completion
is registered with `source <(delonix completion shell bash)`.
