# ADR-0144: `delonix appliance` boots a catalogued appliance, ready to use, in one command

- **Status:** **Accepted** (2026-12-16, by the owner, with every recommendation; A2 as amended by
  ADR-0147). Asked by the owner: "`delonix appliance` with `--image`/`--name` already brings up a
  VM appliance ready to use, an alias to bring up appliances". P0–P2 (ADR-0145 C0–C3: the
  measurement, the firmware key, the run contract on the 11 published tags) are done (2026-12-19),
  the verb itself since P3 (2026-12-19), the wait for the product since P4 (2026-12-20), and the
  declarative source of the disk since P6a (2026-12-20). P5 is done since 2026-12-21: L-a (the login handed
  in, 2026-12-20), L-b (a login the appliance made, pointed at) and L-c (a build default, flagged).
  ADR-0146's L-d goes with ADR-0138 M3/M4. P6b (the `--dry-run -o yaml` that prints the
  document) is done since 2026-12-21, so P6 is done and the plan has no open phase.
- **Date:** 2026-12-16
- **Deciders:** Walter Angolar (owner)
- **Number:** 0144, measured with 0145 and 0146 (see ADR-0145).
- **Depends on:**
  - ADR-0145. The image says how to run it, so the verb holds no table of products.
  - ADR-0146. The image says how its login is set, and the verb fills it in or points at it.
- **Relates to:** ADR-0130 (`vm create --publish`), ADR-0048 D4 (`credentials:` and
  `vm ls --credentials`), ADR-0138 (appliances built as tree layers, with first-boot units),
  ADR-0017 (cosign signatures on VM images).

## Context

The repository publishes 32 appliance tags in `ghcr.io/ngolacloud/delonix-vm-appliances`
(measured 2026-12-16). Today, to get a GLPI a person can log into, they must:

1. know the repository and the tag: `vm image ls-remote ghcr.io/ngolacloud/delonix-vm-appliances`;
2. pull it: `vm image pull ghcr.io/ngolacloud/delonix-vm-appliances:glpi-11.0.9-r1`;
3. create the VM. The image's own `default-vcpus` and `default-memory` already apply. The backend
   is right only by luck: OPNsense needs `--backend libvirt --net-mode nat`, and the manifest does
   not say so (ADR-0145 Context);
4. publish the web port: `--publish 8443:443`, after reading the README to learn it is 443;
5. wait. `--wait` returns when the guest answers on its address, not when GLPI answers. A
   first boot that makes certificates (wazuh) is still running at that point;
6. find the login, which is in the README, or `/root/...` on the VM, or a shared default
   (ADR-0146 Context).

Steps 3 to 6 each need something the person has to know about the product. None of it is in the
engine. All of it is a fact about the image.

## Decision

**`delonix appliance` is a thin verb over `vm create`. It resolves an appliance by its short
name, and then pulls, sizes, boots and waits for the product, not just the guest. It prints the
URL and the login.** It holds no knowledge of any product. Everything it knows, it reads from
the manifest (ADR-0145).

### D1 — the grammar

```
delonix appliance --image <product>[:<version>[-rN]] [--name <vm>] [vm create flags]
delonix appliance ls
```

- `--image glpi` resolves to a tag of the official repository (A2). A full reference
  (`ghcr.io/…:tag` or `@sha256:…`) is taken as is.
- `--name` defaults to the product (`glpi`).
- These `vm create` flags pass through unchanged: `--vcpus`, `--memory`, `--disk-size`,
  `--backend`, `--network`, `--namespace`, `--net-mode`, `--bridge`, `--ip`, `--publish`,
  `--ssh-key`, `--boot-timeout`, `--rm`. An explicit flag always beats the image's contract,
  which is the rule `vm create` already follows for `default-vcpus`.
- The VM it creates is a plain VM. `vm ls`, `vm stop`, `vm rm`, `vm console` and `vm ssh` manage
  it, and no `appliance rm` is added. The record keeps `appliance: <product>@<digest>`, and
  `vm describe` shows it.

### D2 — what one run does, in order

1. **Resolve.** It reads the manifest, and only the manifest. If the registry cannot be reached,
   an image already in the store whose `product` matches is used, and the summary says so.
2. **Preflight, before any download.** It refuses when the store's free disk is less than the
   download, and names both numbers. It warns when `MemAvailable` is less than the image's
   memory. It refuses a backend that cannot boot the image's `firmware`, and refuses a host port
   that is already held. All of this is read from the manifest, so a 10 GiB download is never the
   way a person learns that it does not fit.
3. **Pull,** if the digest is not in the store. The pull is by digest, so a tag that moves during
   the run cannot change what is booted.
4. **Create,** through the same handler as `vm create`, with the contract's defaults and the
   login seed of ADR-0146 D1.
5. **Wait for `ready`** (ADR-0145 D2), up to `ready-timeout`, or `--ready-timeout` if given.
   - The spinner says which step it is on: `booting`, then `waiting for web`.
   - A timeout exits 124 with DX-8503, as `vm create --wait` already does, and leaves the VM
     running.
   - An image with no `ready` key gets `vm create --wait`, and the summary says the product
     itself was not checked.

   **The rule for "ready" (decided in P4).** ADR-0145's C0 measurements left this open —
   "P4 needs a rule for stability" — and they also decide what the rule has to be. Each of the
   three below answers one measured failure, and each is a constant of its own in
   `appliance_ready.rs` so that a future measurement can move it with its reason:

   | rule | value | the measurement it answers |
   |---|---|---|
   | the answer must HOLD | 3 answers in a row, 2 s apart, any failure resetting the run to zero | wazuh answered 302 on 443 at 217 s and seconds later was not listening — its first boot was still restarting the dashboard (ADR-0145 C0, point 5) |
   | a `tcp:` check is never an answer | reported as *unprovable*, with the reason | the forwarder accepts on the host side whether or not the guest listens: 443, 80 and 22 all "connected" on an OPNsense still in its firmware (point 3) |
   | the default budget is the worst case, not the typical one | 900 s when the contract declares no `ready-timeout` | time to ready varies by a factor of 5 or 6 on one host (glpi 63–343 s, wazuh 133–840 s over four runs each) — so a budget written from one run is wrong (point 4) |

   A check the contract declares but this host cannot prove is NOT silently downgraded to a
   success: the summary names which of the two it was, because "not checked" alone tells a
   person nothing they can act on, while "this run published no host port for the port its
   check names" tells them to pass `--publish`.
6. **Summary.** It prints the URL, the login (ADR-0146) and the next commands. Every line is a
   fact measured in this run. A field with nothing to say is left out, not printed as `-`. The
   output below is illustrative:

```
$ delonix appliance --image glpi --name itsm
✓ glpi 11.0.9-r2   ghcr.io/ngolacloud/delonix-vm-appliances@sha256:3f1c…   1.9 GiB pulled
✓ itsm             cloud-hypervisor · 2 vCPU · 4G · ready in 1m42s

  url      https://127.0.0.1:8443/
  login    glpi  (secret itsm-admin)    delonix vm ls --credentials --reveal
  console  delonix vm console itsm
```

### D3 — `--dry-run` and re-runs

- `--dry-run` prints the resolved digest, the preflight's numbers and the `vm create` line the run
  would amount to. It pulls nothing and creates nothing.
- **A re-run is safe.**
  - The same `--name` with the same product starts the VM if it is stopped, waits for `ready` and
    prints the summary again. This is `vm create`'s "create (or auto-recover)".
    The ports are the ones the VM's record publishes, never planned again: until 2026-12-21 the
    plan found the VM's own port held, moved to the next one and waited there until DX-8503, with
    the product up. Measured on glpi published at 8081: the re-run is `ready in 4.4s`, and 16.8s
    from stopped, where the previous binary asked at 8080 and gave up.
  - The same `--name` with a different image is refused, and the message names both.

### D4 — `appliance ls`

It lists one row per product of the official repository: the newest tag, its title, cloud-init
yes or no, vCPU and memory, firmware, whether `ready` is declared, and whether the image is
already in the store. It is read from the manifests. The products are never listed in the
binary's code.

## Decided (2026-12-16)

The owner accepted every recommendation below:
- **A1:** the owner's spelling, with `ls` as the only subcommand.
- **A3:** only the UI port is published, on `127.0.0.1`.
- **A4:** `pull:` on `kind: VirtualMachine`, later (P6).
- **A5:** the summary prints the signature state, and `--verify` refuses an unsigned image.

**A2 is amended by ADR-0147.** Each product has one tag, so `--image glpi` resolves to that tag.
`--image glpi:11.0.9` must match it, and `--image glpi@sha256:…` pins one build. The VM records the
digest, as before.

## Open questions for the owner (answered above)

### A1. The spelling

- **Recommended:** the owner's spelling, `delonix appliance --image glpi --name itsm`, with `ls` as
  its only subcommand (clap's `args_conflicts_with_subcommands`). Everything else stays under
  `vm`.
- Alternatives:
  - `delonix appliance run --image glpi --name itsm`, which reads like `container run`. It costs
    one more word on the command this ADR exists to shorten.
  - `delonix vm create itsm --appliance glpi`, with no new top-level verb. It does not shorten
    anything: the gain is that the appliance becomes the subject.

### A2. Which version `--image glpi` means

- **Recommended:** the newest tag for that product: the highest version, then the highest `-rN`.
  It is resolved to a digest, and that digest is recorded on the VM. `--image glpi:11.0.9` pins
  the version, and `--image glpi:11.0.9-r1` pins one build.
- Alternative: always require a version. This is reproducible from the command line alone, but it
  loses the one-word form the owner asked for.

### A3. How the host reaches the product

The host reaches a guest's own address differently by backend and network mode. `--publish`
(ADR-0130) is the one form built and proved on all three of its mechanisms.

- **Recommended:** publish only the first port in `ports` (the UI), on `127.0.0.1`, on the same
  port number if it is ≥ 1024 and free, and otherwise on a free one. The URL printed is the host
  one. The other ports are listed with the `vm update --publish-add` line that publishes them.
  - `--publish` given: exactly those are published.
  - `--no-publish`: nothing is published, and the URL is the guest's address.
  - Binding anywhere but `127.0.0.1` stays an explicit `--publish 0.0.0.0:…`, as ADR-0130 decided.
- Alternative: publish every declared port. For wazuh, that is three agent and API ports on
  loopback, where the agents that need them cannot reach them anyway.

### A4. A declarative twin

- **Recommended:** later, and as a source of the disk, not as a new Kind. `kind: VirtualMachine`
  gains `pull:` next to `disk:` and `build:`, a third answer to "where does the disk come from",
  in the same shape as `kind: Image`. `--dry-run -o yaml` then prints the document the run is
  equal to. It is phase P6, after the imperative path has been measured.
- Alternative: no declarative form. A document keeps naming a disk already pulled.

### A5. Signatures

ADR-0017 signs the Kubernetes golden image. Whether any appliance tag is signed is not measured.
ADR-0138 A3 leaves the publication of appliances to a later decision.

- **Recommended:** the summary prints the signature state: `signed by <key>`, or `unsigned`. Until
  the appliances are signed by CI, nothing is refused for it. `--verify <key>` refuses an unsigned
  appliance, as `vm image pull --verify` already does.
- Alternative: refuse unsigned appliances from day one. Nothing published today would then run.

## Plan

Each row is one PR to `develop`. Each PR carries its own manual entry, `pt.po` lines and CLI
baseline, because the docs gates check commands, not paths.

| Phase | ADR | What | Done when |
|---|---|---|---|
| P0 | 0145 C0 | measure every published appliance: firmware, the backends it boots on, ports, time to ready, management address, signature | the table is in ADR-0145, each cell measured or marked *not measured* — **done 2026-12-19** (ADR-0145, "Measured 2026-12-19 (C0)") |
| P1 | 0145 C1 | `firmware` in the image keys, and `vm create` obeys it | the pulled OPNsense lands on libvirt by itself, and `--backend cloud-hypervisor` is refused by name — **done 2026-12-19** (ADR-0145 C1) |
| P2 | 0145 C2–C3 | the `appliance.*` keys, and new revision tags with the measured contract | `vm image describe` of each new tag shows its contract, and the old digests are unchanged — C2 and C3 **done 2026-12-19** (the 11 tags republished with their contract, the old digests deleted, by the owner's choice of ADR-0147) |
| P3 | 0144 D1–D4 | the verb without `ready`: resolve, preflight, pull, create, summary, `ls`, `--dry-run`, re-run | `delonix appliance --image glpi` gives a running VM and a URL. A store without room is refused before the download starts — **done 2026-12-19** ("Measured 2026-12-19 (P3)" below) |
| P4 | 0144 D2.5 | the wait for `ready` | wazuh's summary arrives only after the dashboard answers, and a `ready-timeout` too short gives exit 124 with the VM still running — **done 2026-12-20** ("Measured 2026-12-20 (P4)" below), measured on glpi (both backends) and on wazuh, which is the product the stability rule was written for: 178 s to ready over `https`, `rc=0` |
| P5 | 0146 L-a…L-c | the login: freepbx given, wazuh and carbonio pointed at, build defaults flagged | per ADR-0146's phases — **L-a done 2026-12-20** (D1, measured on glpi; see ADR-0146 "L-a, as built"); **L-b done 2026-12-21** (D2 for wazuh: the printed `vm ssh` command gave the `admin` password, which logged in to the indexer and the dashboard; carbonio left undeclared, see ADR-0146 "L-b, as built"); **L-c done 2026-12-21** (D3: the line carries `(vendor default — change it)`, checked by position; no image declares a build default until its login is measured) — **P5 done 2026-12-21** |
| P6a | 0144 A4 | `pull:` on `kind: VirtualMachine` | a document with `pull:` boots the pulled image, and `stack plan` names that disk before anything is fetched — **done 2026-12-20** ("Measured 2026-12-20 (P6a)" below) |
| P6b | 0144 A4 | `delonix appliance --dry-run -o yaml`, the document the run is equal to | `stack apply` of that output gives the same VM — **done 2026-12-21** ("Measured 2026-12-21 (P6b)" below) |

P1 is worth shipping alone. It fixes a default that does not boot, whatever happens to the verb.

## Consequences

- One command and one word give a product, not a guest: `delonix appliance --image wazuh`.
  Everything that made the six steps above hard is now read from the image.
- No product's name is in the engine. A new appliance, or a new revision of one, reaches every
  installed `delonix` through a push.
- `delonix appliance` adds a top-level group. `docs/cli-stability.md` lists it as unstable until
  P4 has been measured on both backends.
- The verb is only as honest as the contract it reads. ADR-0145 D3 and C4 are what keep the
  contract true, and without them `ready` would be a claim the engine repeats without checking.
- The VM is a plain VM. There is no second lifecycle to learn, to document, or to keep in step.

## Measured 2026-12-21 (P6b)

`delonix appliance --image <product> --dry-run -o yaml` prints the `kind: VirtualMachine` the run is
equal to, on stdout and alone there, so it can be piped or saved. It is built from the same
`vm create` the run makes, and that struct is taken apart with no `..`: a new `vm create` flag does
not compile until somebody has said what it is in a document.

**A run does not always have an equal document, and the verb says so instead of printing a
different VM.** Decided in this slice:

| what the run has | in the document |
|---|---|
| the resolved digest | `pull: …@sha256:…`; when the registry did not answer, `disk:` with the store's name, and a note that another node does not have it |
| `--verify`, `--admin-password-file`, `--disk-size`, `--rm` | refused, naming every one that was given and why. No field was added to the Kind to carry them |
| the login the run hands in (ADR-0146 D1) | nothing: a document holds no password. A note at its head and on stderr says the VM will make its own on its first boot |
| a login the appliance makes (ADR-0146 D2) | `credentials:` with the user and where the password is |
| the waits (`--boot-timeout`, `--ready-timeout`, `--no-wait-ready`) | nothing: they belong to the run, not to the VM |
| what the run left to the image (vCPU, network) | left out, so the image still decides |

**Measured live**, on this host, against the published glpi tag: `stack validate` and `stack plan`
rc=0 on the document as printed, `stack apply` rc=0 in 3m31s (the image was pulled again, because
the pinned reference is a new name in the store). Next to it, `delonix appliance --image glpi`
created a second VM, and the two records were compared field by field. What differs is identity
(name, addresses, host port, paths, times), what `stack apply` stamps on everything it owns, and
the store's name for the same digest.

**The product answers in both.** With the two VMs making their first boot side by side, the one
from the document gave 200 on its published port within 3m30s of its creation, and the one from the
verb was `ready in 3m07s`. That is the measurement P6a was missing: its declarative VM never
answered in 15 minutes. It did not happen again here, and its cause is still not known.

Two defects that only the live run showed, both fixed here:

- the first document said `network: ingress`, which is the default, and `stack validate` refused
  it: it looks a NAMED network up among the declared and the stored ones, and `ingress` is
  neither. The default is now left out (and since 2026-12-21 `validate` takes `ingress` on a VM,
  so a document written by hand may say it);
- the VM made from the document did not carry `delonix.io/appliance`, so `delonix appliance` over
  that name refused it as another product. The document carries the mark and `stack apply` records
  it.

Applying the same document twice was still refused at this point, as P6a recorded. That was fixed
the same day: a port the VM itself forwards is no longer a conflict (ADR-0130 D3).

## Measured 2026-12-20 (P6a)

`kind: VirtualMachine` now answers "where does this disk come from" three ways, and exactly one per
document: `disk:` names an image that exists, `build:` produces it from a VMfile, and `pull:`
fetches it from an OCI registry — the reference as a string, which is the shape `kind: Image`
already has (A4).

What the slice had to get right, and how it is held:

| | |
|---|---|
| The plan must not pull | `stack plan` has to name the disk the apply WILL boot, and a plan that fetched two gigabytes to find out would not be a plan. The store name a pull lands under is derived in ONE place (`vmimage::local_name_for`) and used by both sides, so they cannot disagree: `ghcr.io/ngolacloud/delonix-vm-appliances:glpi-11.0.9` → `delonix-vm-appliances:glpi-11.0.9`. Proved by a test that reads the plan's `disk` field against an EMPTY store and then asserts the store is still empty; and by mutation — `local_name_for` returning the whole reference fails it with `left: "ghcr.io/…"`, `right: "delonix-vm-appliances:…"` |
| Exactly one source, and the refusal names the right fields | With two sources there was one way to collide and the message could name the pair in advance (`disk` and `build`). With three there are four ways, and that message would name the wrong fields three times out of four. The arithmetic is now a pure function over the eight combinations, and the refusal lists the fields that ARE set. The message is checked by POSITION — the sentence's subject, before the dash — because every field name also appears after it, in the line explaining what each one does: a `contains("build")` over the whole message passes on a document that never mentioned `build` (the pre-existing test asserted `contains("both")`, which passes on a message naming only one field; it now names both) |
| An apply of an unchanged document fetches nothing | The pull is skipped when the derived name is already in the store, and it checks the qcow2 and not the record: a pull that wrote its metadata and lost the blob leaves a name that resolves and a VM that cannot boot. A tag that MOVED in the registry is therefore not re-fetched — the document pins a digest when that matters, which is what `delonix appliance` already records on the VM |

The English of the collision message was wrong on its first draft: it said "are both set" about up
to three fields. It says "are set together".

**Measured live**, on this host, against the published glpi tag:

| what | measured |
|---|---|
| a document with `pull:` and nothing in the store | `stack apply` rc=0 in **17m25s**: pull 17m20s (48 layers applied in 9m25s, then 5m50s turning the tree into a disk), and `vm ls` shows `p6pull` **Running** on `delonix-vm-appliances_glpi-11.0.9` — the name `local_name_for` derives — with `127.0.0.1:8099→80/tcp` published |
| a second document from the SAME reference | rc=0 in **7,5s**, with no `pulling` line at all. That is the skip, measured: 17m20s against 7,5s for the same reference |
| the guest boots that disk | the overlay grows (190 MiB written in the first minutes) and `cloud-hypervisor` is alive on its socket |
| a first attempt | the pull died mid-blob with `DX-9401 registry error` from ghcr.io, and NOTHING was created — fail-closed. The retry resumed and finished |

Two things measured here that are NOT this slice's, and are recorded rather than fixed:

- **An `apply` of the same document twice is refused when the VM publishes a port.** The second
  `stack apply -f` of the very document the first one applied fails with
  `DX-1000 … port 8099/tcp is already in use on the host by slirp4netns — not a delonix container
  or VM`. It is held by the forwarder of the VM that document owns, and the message says it is not
  a delonix VM when it is exactly that. Nothing in this slice touches the port check (ADR-0130);
  the slice only made it easy to hit, because a `pull:` document is the first one that is worth
  applying twice.
- **The published port did not answer within 15 minutes**, host side (`127.0.0.1:8099`) or guest
  side (`10.200.254.114:80`), on a VM the engine reports as `Running` and whose overlay keeps
  growing. The forwarder itself is up — `ss -tlnp` shows `slirp4netns` listening on 8099 — so the
  host-to-forwarder half exists and what is missing is the guest serving on 80. That forwarder
  surviving is itself a measurement another finding asked for: this `apply` ran inside a
  `systemd-run --user` unit, and the published port was still held minutes later — where two VMs
  created from inside a tool call that then ended had no listener on the host at all. Measured with
  `delonix appliance` in P4, the same product answered in 1m33s. **The cause is not measured**:
  the two paths differ in how the port is published (`--publish` against `ports:`) and possibly in
  the seed, and naming one of those as the reason without measuring it is the kind of guess this
  ADR exists to stop.

**Not in this slice, and why it is a phase of its own (P6b):** the `--dry-run -o yaml` that prints
the document a run is equal to. The verb's own `--verify <key>` has no declarative form — a path to
a key file is per-machine state, the very thing `kind: Image`'s `pullSecret` exists to avoid — so a
document cannot yet be the equal of every run, and saying it could is the kind of claim this ADR
was written against.

## Measured 2026-12-20 (P4)

The wait for the product itself is built. Everything below was run from this host with the debug
binary, against the published tags, and every number is from a run and not from a table.

### The summary stops saying "not checked"

```
$ delonix appliance --image glpi --name p4glpi
glpi 11.0.9 already in the store
p4glpi   2 vCPU · 4G · ready in 1m33s

  url      http://127.0.0.1:8080/
  console  delonix vm console p4glpi
  ssh      delonix vm update p4glpi --publish-add 22:22
```

`rc=0` in 105 s of wall clock, of which 93 s were the product. The note P3 had to print is GONE,
and it is gone because the product answered three times in a row and not because the line was
deleted — the four cases that still print it are the four the summary names by reason.

### Both backends

```
p4glpi   2 vCPU · 4G · ready in 1m33s              # cloud-hypervisor (the default), rc=0, 105 s
p4lv     libvirt · 2 vCPU · 4G · ready in 2m43s    # --backend libvirt,        rc=0, 240 s
```

The same image, the same contract, 93 s against 163 s to ready. Which is inside the factor of 5
or 6 C0 measured on this host for glpi alone (63–343 s), so the gap is not evidence about the
backends — it is evidence that a single number for `ready-timeout` could not have been right.

### A timeout too short is exit 124, and the VM is left running

```
$ delonix appliance --image glpi --name p4curto --ready-timeout 10
error[DX-8503] timed out: vm 'p4curto' is running, but http://127.0.0.1:8081/ never answered
  within the ready timeout — `delonix vm console p4curto` to watch the first boot
rc=124
$ delonix vm ls
p4curto  glpi-1bd210e08008  cloud-hypervisor  2  4G  Running  10.200.254.205  Up 19 seconds  127.0.0.1:8081→80/tcp
```

Which is the contract D2.5 asks for: the VM is the one thing the person needs to look at, so a
budget that was too short for this host does not take it away from them.

### wazuh, the product this phase's rule was written for

```
$ delonix appliance --image wazuh --name p4wazuh
wazuh 4.14.11 3.92 GiB pulled
p4wazuh   4 vCPU · 8G · ready in 2m58s

  url      https://127.0.0.1:8445/
  console  delonix vm console p4wazuh
  api      delonix vm update p4wazuh --publish-add 55000:55000
  enrol    delonix vm update p4wazuh --publish-add 1515:1515
  ssh      delonix vm update p4wazuh --publish-add 22:22
```

`rc=0`. 178 s to ready, inside the 133–840 s C0 measured for it, and the summary arrived only
after the dashboard answered three times over — which is what the phase was asked for.

Two things only this run could prove. It is **`https`**, so the self-signed certificate a first
boot generates for itself is exercised for real: the check asks whether the product answers, never
whether its certificate is trusted, and over a forwarder this run created to `127.0.0.1`. And
wazuh declares four ports, of which the run publishes one, so the other three are listed as
`vm update --publish-add` lines rather than silently dropped.

The run took 3706 s end to end, of which the product was 178 s: 3.92 GiB pulled with four resumed
blobs, then 10m15s applying 45 layers. Worth recording because it is the number a person actually
waits through on a first pull, and none of it is the `ready` wait this phase added.

### The contract keys, measured across all eleven published tags

| | count | which |
|---|---|---|
| declare `ready` | **8 of 11** | all but carbonio, openstack and opnsense |
| declare `ready-timeout` | **0 of 11** | so every published appliance gets the 900 s default |
| use `http`/`https` | **8 of 8** | not one published tag uses `tcp:` |
| name the FIRST declared port | **8 of 8** | which is the one port `publish_plan` publishes (A3) |

The last two rows are worth stating plainly, because they bound what this phase proved at
runtime. The `tcp:` path and the "no host path" path are the two the summary reports as
unprovable, and **no published image exercises either**: they are proved by the unit tests of
`appliance_ready.rs`, not by a run. They exist because ADR-0145 C0 measured the trap, and the
day a recipe declares `ready: tcp:api` is the day the engine would otherwise have started
reporting a forwarder's own answer as a product's.

## Measured 2026-12-19 (P3)

The verb is built, without the wait for `ready`. Everything below was run against the published
repository and this host, with the binary rebuilt at each step.

### The catalogue is the repository's tag list, and no product is named in the code

`delonix appliance ls` printed **eleven rows**, which is exactly the eleven tags ADR-0147 D4 left
in `ghcr.io/ngolacloud/delonix-vm-appliances`, each with the title, cloud-init, default vCPU and
memory, firmware, whether `ready` is declared, the download size, and whether the digest is
already in the store (`proxmox-ve` was, the other ten were not). The products are read through
`vm image pull`'s own reader (`apply_pulled_annotations`), so `appliance ls` cannot drift from
what a pull would have recorded.

### `--image <product>` resolves to the one tag, and a shared prefix resolves to nothing

The four products whose names begin `proxmox-` are what makes this a measurement rather than a
claim. `--image proxmox` is refused — *"no appliance called 'proxmox' — this repository
publishes: …"*, exit **1**, listing all eleven — while `--image proxmox-ve` resolves to
`proxmox-ve-9.2`. A resolver matching on a prefix would have booted one of the four for a name no
product has. `--image glpi:10.0.0` is refused by naming the tag that does exist
(`glpi-11.0.9`), exit **1**.

### The refusal this phase exists for, with nothing downloaded

In a store on a 200 MiB tmpfs (a user namespace, `DELONIX_ROOT` pointed at it), both
`--image glpi` and `--image glpi --dry-run` exited **1** with

> the image store has 200.0 MiB free and the download is 755.7 MiB

and `du -sb` on that store read **0 bytes before and 0 bytes after**. The refusal is not a
property of `--dry-run`: the real path refuses at the same point, which is what "before the
download starts" has to mean.

### `--dry-run`, and the backend a BIOS image lands on

```
$ delonix appliance --image glpi --dry-run
ghcr.io/ngolacloud/delonix-vm-appliances@sha256:1bd210e08008…
download  755.7 MiB
store     9.22 GiB free
memory    11.91 GiB available

delonix vm create glpi --disk <the pulled image> --memory 4G --publish 127.0.0.1:8080:80/tcp --wait --boot-timeout 120

$ delonix appliance --image opnsense --dry-run
…
delonix vm create opnsense --disk <the pulled image> --memory 2G --backend libvirt --wait --boot-timeout 120
```

`--backend libvirt` on the second line is nobody's flag: opnsense is the one published image whose
manifest says `firmware: bios`, and ADR-0145 D1's decision is applied **in the preflight**, not
only in `vm create`. `vm create` sees that key once the image is in the store, so on its own it
refuses a 645 MiB download's worth of minutes too late.

### The product booted, and the URL answered

```
$ delonix appliance --image glpi --name p3glpi --boot-timeout 300
glpi 11.0.9 755.7 MiB pulled
p3glpi   2 vCPU · 4G

  url      http://127.0.0.1:8080/
  console  delonix vm console p3glpi
  ssh      delonix vm update p3glpi --publish-add 22:22

note: the guest answered, but the product itself was not checked — waiting for
the image's own ready check is not built yet
```

`curl http://127.0.0.1:8080/` answered **HTTP 200**. `vm ls` showed it `Running` on
cloud-hypervisor with `127.0.0.1:8080→80/tcp` published, and `describe vm p3glpi` showed
`Appliance: glpi@sha256:1bd210e08008…` under its disk. The glpi contract declares
`ports: web=80/tcp,ssh=22/tcp`, so 80 was published (as 8080, since 80 is privileged) and 22 was
left with the line that publishes it — on a loopback, an ssh port nobody asked for is noise.

**The re-run (D3) is safe and cheap.** The same command again took **6.1 s**, pulled nothing,
recreated nothing, and printed the same summary. The same `--name` with `--image wazuh` was
refused in under a second — *"VM 'p3glpi' is a glpi, not a wazuh"* — which is **before** the
3.92 GiB that image would have cost.

### Three defects this slice found in itself, by being run

None of these came from the tests. Each came from using the verb, and each now has one.

1. **The summary said the opposite of the contract it had just read.** The note printed *"this
   image declares no ready check"* for glpi, which declares `ready: http:web:/`. A verb whose
   whole claim is that it reads the manifest was misreporting the manifest. There are now two
   sentences, one per case, and a test that fails if an image declaring a check is told it
   declares none.
2. **A re-run reported a 755.7 MiB download for an image already in the store.** The store's
   record of a LAYERED image (ADR-0126 D4) keeps the manifest's digest, and a single-layer one
   keeps the sha256 of the qcow2 — the first layer's. Comparing only the layer's never matched,
   so the real path would have fetched the whole image again on every re-run. Both digests are
   compared now (`in_store`), with a test for each record shape.
3. **`vm describe` did not show the appliance**, which D1 requires in so many words. It now
   prints `Appliance: <product>@<digest>` under the disk, which is where the disk came from.

### Two things this slice does not pretend

- **The product is not waited for.** `--wait` is `vm create`'s: it returns when the guest
  answers. The summary says so in words — *"the guest answered, but the product itself was not
  checked"* — until P4 lands. Saying "ready" about a first boot still making certificates is the
  failure this ADR was written against.
- **The login is printed, never filled in.** The summary says where the password is
  (`file:`/`generated:` name a path inside the guest) and names a `build-default` as a default
  **without printing its value**. Filling it in is ADR-0146 (P5); its L-a (2026-12-20) does it
  for `file:`, and the line then names the secret and `vm ls --credentials --reveal`.

### A defect this slice found in the phase before it

`docs/cli-stability.md` still said `--with graylog` *"is NOT built"* after the ADR-0124 F5c that
built it was merged (#1645, two hours earlier). Corrected here, in the same file this phase had to
touch anyway: a stability document that denies a shipped flag is worse than one that omits it.

### What P3 leaves for P4

The `ready` wait itself, on both backends, and with it the removal of the "not checked" note. The
contract keys it needs (`ready`, `ready-timeout`) are already read, validated and carried on the
record — eight of the eleven products declare a `ready` (measured in P4; this line first said
seven, and the three without one are carbonio, openstack and opnsense).
