# Guide — the node's security policy (`policy.json`)

What this node **refuses to run**, no matter who asks: the CLI, a `crictl` talking to the
socket, the Docker Engine API, or someone writing `delonix vm create` by hand.

The file lives at `$DELONIX_ROOT/policy.json` — rootless, the default state root is
`~/.local/share/delonix`, so `~/.local/share/delonix/policy.json`; as root,
`/var/lib/delonix/policy.json`. It can also be written declaratively with a
`kind: RuntimePolicy` (`policy.delonix.io/v1beta1`) and removed with
`delonix policy unset`.
None exists by default, and that is deliberate — **no file means no ceiling**, and
the engine behaves exactly as it always has.

## The three rules that govern this file

1. **No file, no ceiling.** A node that has never written a policy refuses nothing.
2. **A file that cannot be READ is an error, not an absent policy.** A truncated
   file, or one with a misspelled field (`denyPriviledged`), stops the command
   instead of passing through as "no opinion". Someone's intent is unknown, and
   running anyway is exactly the silent degradation this engine refuses everywhere.
3. **A field nobody ever sets never starts refusing things.** This is what lets
   the engine be updated without an entire fleet stopping overnight.

## The fields

### Container path

| Field | What it refuses |
|---|---|
| `denyPrivileged` | `container run --privileged` |
| `denyHostNetwork` | `--net host` — a container sharing the host's network namespace. The default is `--net private` (the container's own netns with its own slirp4netns uplink), which this field does not refuse |
| `denyLatestTag` | an image with no tag, or with `:latest`. No tag counts too: `alpine` and `alpine:latest` are the same thing, and a rule that only refused the explicit form could be worked around by dropping four characters. An `@sha256:…` passes — it's the strongest form there is |
| `allowedRegistries` | any registry outside the list. Takes **hosts** (`ghcr.io`), not references. The comparison is the whole string: `ghcr.io` does not accept `evil-ghcr.io` or `ghcr.io.evil.com` |
| `workloadSecurity: "baseline"` | what `--privileged` is made of, the Pod Security Standards *baseline* profile at the single admission point (CLI, manifest, compose, Docker API and CRI): capabilities beyond the baseline set, `--pid host`/`--ipc host`, `seccomp`/`apparmor=unconfined`, a bind mount of a host path, a `--device`, and a custom masked-path list that drops the default core. `--privileged` itself is refused too. Re-asking for the engine's default capabilities is not a request for more. `restricted` is refused by name (not implemented) |

### VM path

These fields are **new** and all off by default. Until they existed, the VM
path had no node policy at all.

| Field | What it refuses |
|---|---|
| `denyDevicePassthrough` | `vm create --device` (VFIO PCI passthrough). **It's the VM equivalent of `--privileged`, and then some**: a passed-through device gives the guest DMA to the host's hardware, which is a wider hole than any capability a privileged container gets |
| `denyLatestVmImage` | a VM disk image with no tag or with `:latest`. Deliberately separate from `denyLatestTag` — a `vm image build` tags what it produces as `<name>:latest` by default, and merging the two would have refused a normal build for anyone who updated |
| `allowedImageUrlHosts` | a `vm create --url-img` from a host outside the list. Without a `.sha256` published alongside it, that download is trusted **on TLS alone** — and TLS proves you reached the host you named, not that the host deserved to be named |
| `allowedPassthroughDevices` | an exception list for `denyDevicePassthrough`: the PCI devices (canonical BDFs, `DDDD:BB:SS.F`) a VM may still be given while passthrough is denied — one SR-IOV VF or accelerator meant for guests, while the host's own NIC, GPU and disk controller stay refused. A **grant**: empty = no exception |
| `denyLibvirtXmlOverlay` | a VM created with raw libvirt domain XML injected verbatim (a `kind: VirtualMachine`'s `libvirtXml`/`libvirtXmlOverlay`) — the one unvalidated path around the typed fields above |

### Anti-spoofing grants

Every container, and every VM with a lease on an engine network, is pinned to its own source
address and MAC. These two fields are **grants**, the inverse of the ceilings: without them,
nothing is granted, and `mode: "warn"` does not grant. A refused request is DX-7801 (exit 77),
before anything is built, and lands in the event log.

| Field | What it allows |
|---|---|
| `allowedSourcePrefixes` | the prefixes a container may be authorised to use as source besides its own address (`container run --allow-source <a.b.c.d/len>`), for a container that routes. A requested prefix must be canonical and fit inside one of these |
| `allowSourceCheckOptOut` | lets a container switch the source check off (`--no-source-check`). Exceptional: such a workload can forge any address on its bridge. Every use is written to the event log |
| VMs (ADR-0121) | the same two keys: `allowSourceCheckOptOut` grants `vm create --allow-mac-spoofing` (the libvirt nwfilter, or on cloud-hypervisor the engine network's MAC pin, whose source check stays), and `allowedSourcePrefixes` bounds `vm create --allow-source <PREFIX>` (cloud-hypervisor only). A `kind: VirtualMachine` asks the same with `allowMacSpoofing` and `allowedSources`, under the same gate. Both are for a nested hypervisor whose own guests share the VM's NIC. Events: `vm/source-mac-pin-off`, `vm/source-prefixes-allowed` |

### Network path — egress to private address space

The one field that does **not** decide at admission: it is enforced by the
network plane (the holder), packet by packet, for every workload connected to
one of the engine's networks.

| Field | What it does |
|---|---|
| `denyPrivateEgress` | refuses NEW connections from a workload — on an engine network, or with its own uplink (the default `--net private`) — toward private space: `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16` (RFC 1918), and `100.64.0.0/10` (CGNAT). That's where the node's LAN, the host's management APIs, and its neighbors live — without this, a workload that reaches the uplink reaches everything the host reaches. Link-local and loopback are always denied (`fwguard`) |
| `allowedEgressPrefixes` | the private destinations that stay reachable with the guard on (a resolver, a gateway, a registry the node depends on). Canonical `a.b.c.d/len` prefixes. It's a **grant**: empty = none, and only the node's policy grants it — the workload cannot reopen it on its own |

- **A workload's own network, and any network routed to it (`kind: NetworkRoute`),
  are never touched.** It's not an exception list: that traffic leaves the holder
  through a bridge, never through the uplink, and the guard only watches the
  uplink. Isolation between networks remains `@netpair`'s.
- **Replies pass through.** A LAN client that reached a published port gets the
  reply; only the NEW connection is refused.
- **Neither a network `allowlist:` nor a workload `egress allow` reopens this**:
  the chain (`fwprivate`, priority -15) runs before `fwdeny` (-10), and a `drop`
  between base chains is final.
- `mode: "warn"` counts and lets through (the rule's counter shows how much would
  have been refused).
- **A container with its own uplink gets the guard in its own netns.** The
  default `--net private` (and `-p` without `--net <network>`) does not go
  through the holder's uplink, so before the container's uplink comes up the
  engine installs an `inet dlxegress` table on that netns's `output` hook: the
  same ranges, the same grants, the same `warn`/fail-closed reading, with the
  slirp's own network (its resolver and gateway) left open — and, on a rootful
  node, port 53 to the host's private resolvers. Until 0.2.1 these containers
  reached private space with the guard on (measured 2026-12-03).
- **`--net host` has nowhere to put it.** It shares the host's netns, which is
  why lint `POLICY-EGRESS-HOST-NET-OPEN` asks for `denyHostNetwork: true`
  alongside the guard.
- **A workload with `NET_ADMIN` can remove the table from its own netns**
  (`--cap-add NET_ADMIN`, `--privileged`). `workloadSecurity: baseline` refuses
  both, which is what lint `POLICY-EGRESS-GUARD-REMOVABLE` asks for.
- Takes effect on a `RuntimePolicy`'s `apply`, on `policy unset`, and on the next
  `container run` after a hand edit of `policy.json`. A guard record the holder
  cannot read **fails closed**: every range refused, no grant.

### Mode

| Field | Effect |
|---|---|
| `mode: "enforce"` | refuses. It's the default, and the behavior that always existed |
| `mode: "warn"` | lets through and says what would have been refused. For rolling out a rule across a fleet before it bites |

## Full example

```json
{
  "denyPrivileged": true,
  "denyHostNetwork": true,
  "denyLatestTag": true,
  "allowedRegistries": ["ghcr.io"],
  "workloadSecurity": "baseline",

  "denyDevicePassthrough": true,
  "allowedPassthroughDevices": ["0000:65:00.1"],
  "denyLatestVmImage": true,
  "allowedImageUrlHosts": ["cloud.debian.org"],
  "denyLibvirtXmlOverlay": true,

  "denyPrivateEgress": true,
  "allowedEgressPrefixes": ["192.168.50.10/32"]
}
```

## The warnings the node gives you about yourself

When you locked half the house and left the other half open, the node tells
you — by name, with a stable identifier, and **on the path where you can act**
(a warning about VMs on every `container run` is noise you learn to ignore):

```
warning: runtime policy [POLICY-VM-PASSTHROUGH-OPEN] this node refuses
`--privileged` containers but allows `vm create --device` (VFIO PCI passthrough)…
```

| Identifier | What it's telling you |
|---|---|
| `POLICY-VM-PASSTHROUGH-OPEN` | you refuse privileged containers and allow VFIO passthrough |
| `POLICY-VM-LATEST-OPEN` | you refuse `:latest` in containers and not in VM images |
| `POLICY-VM-URL-OPEN` | you restrict registries and `--url-img` still goes to any host |
| `POLICY-SILENT` | the file exists and refuses nothing — almost always a mistake |
| `POLICY-REGISTRY-NOT-A-HOST` | you put a reference (`ghcr.io/org/app`) where a host is expected |
| `POLICY-EGRESS-HOST-NET-OPEN` | you refuse private egress but allow `--net host`, which shares the host's network and has no guard |
| `POLICY-EGRESS-GUARD-REMOVABLE` | you refuse private egress without `workloadSecurity: baseline`, so a container granted `NET_ADMIN` or `--privileged` could remove the guard from its own netns |
| `POLICY-EGRESS-GRANT-UNUSED` | you granted destinations in `allowedEgressPrefixes` without `denyPrivateEgress` — the grant changes nothing |
| `POLICY-PRIVILEGE-EQUIVALENTS-OPEN` | you refuse `--privileged` but admit what it is made of (`--cap-add ALL`, host namespaces, unconfined profiles, host paths) — set `workloadSecurity: "baseline"` |
| `POLICY-PASSTHROUGH-GRANT-UNUSED` | you listed `allowedPassthroughDevices` without `denyDevicePassthrough` — the exception list changes nothing |

They appear **once per command** (this engine has no daemon: every command is a
process that is born, works, and dies). To silence them, once you've read them
and decided: `DELONIX_POLICY_LINT=0`.

## The trail

Every refusal leaves a line in `$DELONIX_ROOT/events.jsonl`, with `kind: "security"` and
a stable rule identifier:

```
delonix system events | grep security
{"ts":…,"kind":"security","action":"ADM-DEVICE-PASSTHROUGH","name":"db-01","detail":"0000:01:00.0"}
```

The identifiers (`ADM-PRIVILEGED`, `ADM-HOST-NETWORK`, `ADM-LATEST-TAG`,
`ADM-REGISTRY`, `ADM-DEVICE-PASSTHROUGH`, `ADM-LATEST-VM-IMAGE`, `ADM-IMAGE-URL-HOST`,
`ADM-LIBVIRT-XML-OVERLAY`, and the `workloadSecurity: baseline` refusals
`ADM-BASELINE-CAPABILITIES`, `ADM-BASELINE-HOST-NAMESPACE`,
`ADM-BASELINE-UNCONFINED`, `ADM-BASELINE-HOST-PATH`, `ADM-BASELINE-DEVICE`,
`ADM-BASELINE-UNMASKED`) are stable: the message's wording may change, the
identifier does not. Alert on them, not on the text. The log also records the
admissions that ran unconstrained: `ADM-NO-RUNTIME-POLICY` (no policy on this
node), `ADM-WORKLOAD-POLICY-SILENT` (a policy that refuses nothing) and
`ADM-NO-CAP-CEILING` (a CRI with no capability ceiling).

**This log is operational signal, not proof.** It is *best-effort* by design — a
logging error never fails the operation that triggered it —, it detects nothing
about its own failures, and anyone with write access to the state root can edit
it. A tamper-proof trail is not part of this engine; it belongs to whoever
consumes it. Calling this proof when it is a warning would be false
advertising.

## What this policy does NOT do

Written so no one confuses the name with the scope:

- **It watches nothing at runtime.** It decides at admission, and nothing else —
  with ONE exception, stated above: `denyPrivateEgress` is a dataplane rule, and
  what it does is refuse packets, not observe them. There are no
  eBPF sensors, no file-integrity monitoring, no malware detection, no
  ransomware behavioral scoring, and no network anomaly detection. All of those
  are resident processes, and this engine is *daemonless* by design — opening
  that door is matter for its own ADR, with a spike measuring what such a
  sensor can observe **in rootless**, where this engine normally runs.
- **It does not act.** It does not freeze, isolate, quarantine, roll back, or restore.
- **It knows nothing about tenants.** There is no `tenant`, `project`, or
  `environment` anywhere, and there is a test that fails the build if anyone
  adds one. That belongs to whoever consumes the engine, by recorded decision (ADR-0010, ADR-0025).
- **It does not replace cluster admission.** It complements it. This is the
  **local** answer, and it holds even with a misconfigured Pod Security policy
  and with a `crictl` talking directly to the socket — because a policy that
  only lives in one cluster's admission chain runs in another process, on
  another machine, that this node cannot see or verify.

See [ADR-0026](adr/0026-security-runtime-decision-crate.md) for why each of
these boundaries exists.
