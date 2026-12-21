# ADR-0130: A VM publishes a port on the host, the way a container does

- **Status:** Accepted (2026-12-14, by the owner) — the three open questions answered with the
  recommendation. **Measured 2026-12-15: «nothing built» is stale** — nine commits on `develop`
  carry this ADR, among them P1 (`9516840c3` #1448), P2c (`fc450d821` #1469), `vm update
  --publish-add/--publish-rm` (`5305f6c42` #1472) and `stack apply` over an existing VM's
  `spec.ports` (`9f30858b8` #1483). P3, `app deploy` with `target: vm` (ADR-0127 F4b), is built
  since 2026-12-15: D4 as written below, every phase of this ADR delivered.
- **Date:** 2026-12-14
- **Deciders:** Walter Angolar (owner)
- **Relates to:**
  - ADR-0127 D5: `app deploy -e <env>` with `target: vm` boots the image the project's `vm.yaml`
    builds and publishes it (owner decision of 2026-12-13: the native image, not the engine
    inside the VM). This ADR is what that target needs and does not have.
  - ADR-0046: `VirtualMachine.spec.expose`, which publishes an HTTP service of a VM by host NAME
    through the ingress proxy.
  - ADR-0055, ADR-0121: the VM's network modes and its MAC pin on an engine network.

## Context

Measured on `origin/develop` on 2026-12-14:

- **`vm create` has no way to publish a port.** Its flags carry the disk, the network
  (`--network`, `--net-mode user|nat|bridge` on libvirt, `--bridge`, `--ip`), and no
  `--publish`. The `kind: VirtualMachine` spec has no `ports` either: its fields are `expose`,
  `disk`, `network`, `netMode` and the rest of the machine, and nothing that maps a guest port to
  a host one.
- **`expose` (ADR-0046) is by host name.** It lowers to a `kind: HTTPRoute` that the ingress proxy
  matches on the `Host` header. A tunnel to the proxy reaches it with the tunnel's own public
  host, so a route for `app.example.pt` answers none of it.
- **A tunnel reaches `localhost:<port>` and nothing else.** The upstream is written as
  `localhost:{port}` for all three providers (`pinggy`'s `0:localhost:<port>`, `ngrok`'s
  `https://localhost:<port>`, `cloudflare`'s `<scheme>://localhost:<port>`).
- **A libvirt VM in user mode has no reachable address.** `vm create` says so itself: «user-mode
  network: this VM will have no reachable IP». That is the mode an unprivileged user falls back
  to.

So nothing on this node can carry a request from a tunnel to a port inside a VM, and the
`target: vm` of ADR-0127 has no way to be published.

## Decision

### D1 — `vm create --publish [hostIp:]hostPort:guestPort[/tcp|udp]`, and `ports` in the Kind

The same spelling as `container run -p`, repeatable, on the flag and in
`kind: VirtualMachine` as `spec.ports: ["127.0.0.1:8080:8000"]`. The host IP defaults to
`127.0.0.1`: a VM's service is published to this machine, and reaching it from elsewhere is a
choice the operator writes (`0.0.0.0:…`) or a tunnel makes.

A change to the ports of an existing VM — `vm update --publish-add`/`--publish-rm`, the spelling
its `--nic-add`/`--nic-rm` already use, or a new `spec.ports` applied —
is recorded at once and takes effect at the VM's next boot, as `vm resize` does: in the libvirt
user mode a forward is part of the domain definition, and the same rule holds for every mode so
the operator does not have to know which one the VM runs. `vm describe` shows a pending change as
pending until the VM boots with it.

### D2 — One mechanism per network mode, chosen by the engine

| network mode | how the host port reaches the guest |
|---|---|
| an engine network (cloud-hypervisor) | the path a container's `-p` already takes to an address on the same network |
| libvirt `nat` | a relay of the engine's own on the host (`delonix vm-port-forward`, one process per VM) that listens on the published address and connects to the VM's address, read from libvirt's leases when a connection arrives; started before the domain, ended by `vm stop` |
| libvirt `bridge` | refused: the engine never learns a bridged guest's address (the bridge's DHCP is the LAN's, and `--ip` exists only in `nat`) |
| libvirt `user` | the user-mode network's own host forward (libvirt's `<portForward>`, which exists only on its `passt` backend — the SLIRP backend has none), set when the VM is defined |

The operator writes the same `--publish` whatever the mode.

The `nat` row first read «a DNAT on the host to the VM's address». Measured on the reference host
(2026-12-14) before building it: a rootless engine cannot write the host's nftables (`nft` →
`Operation not permitted (you must be root)`); the VM's `virbr0` is in the host network namespace,
not the holder's where the cloud-hypervisor path puts its DNAT; and even as root a DNAT that
serves `127.0.0.1` (answer 1) needs `net.ipv4.conf.*.route_localnet=1`, a host-wide sysctl the
engine has no business turning on. The host does route to `virbr0`, so a process on it reaches
the guest — the shape of the `ingress-proxy` the engine already runs on the host, and of the
`passt` libvirt runs per VM in user mode.

### D3 — Recorded, shown, refused by name

The published ports are part of the VM's record: `vm describe` and `vm ls` show them, `vm stop`
keeps them, `vm destroy` releases them. A host port already taken is refused by name before the
VM is created, as `container run -p` refuses it.

**The VM's own port is not a conflict** (2026-12-21). A port that the VM being applied is
forwarding right now is busy because of that VM, so `stack apply` of an unchanged document, and
`vm create` run again, go through. Until then both were refused, and the message blamed the VM's own
forwarder ("in use by slirp4netns — not a delonix container or VM"), so a document with `ports:`
could be applied only once. "Its own" is narrow: the same name in the same namespace, up, and
booted with that port. The port of a stopped VM, taken meanwhile by another process, is still
refused, and so is a port that only the next boot will publish.

### D4 — `app deploy` with `target: vm`

With D1–D3, ADR-0127's VM target:

1. builds the `vm.yaml` image when `vm image ls` does not hold it;
2. creates (or starts) the VM `<name>` from it, with `--publish 127.0.0.1:<port>:<port>` for the
   port the application listens on — the `containerPort` of its own Pod in `stack.yaml`, the
   same port the native service binds;
3. opens the tunnel to `localhost:<port>`, as the local target does.

## Alternatives considered

- **A tunnel to the VM's address** (`net tunnel expose --to <ip>:<port>`). It does not work in
  the libvirt user mode, which has no reachable address, and it would give tunnels a second
  meaning of «where» beside the one `expose`, routes and containers already share. Rejected in
  favour of one mechanism that also serves anything else on the host.
- **`expose` with a catch-all host.** It keeps a VM HTTP-only, behind the ingress proxy, and a
  database or a TCP service could not be published. Rejected.
- **The engine inside the VM, the Stack applied there** (the letter of ADR-0127 D5). The owner
  chose the native image on 2026-12-13.

## The owner's answers (2026-12-14)

1. **The default host IP is `127.0.0.1`.** Anything wider is written (`0.0.0.0:…`) or made by a
   tunnel.
2. **A port change on an existing VM takes effect at the next boot** (D1, last paragraph).
3. **Each mechanism is proved in a throwaway VM**, never by booting VMs on the shared
   development node. The proof boots, measures and destroys its own VM.

## Phases

| # | Delivers | Needs |
|---|---|---|
| P1 | D1 and D3: the flag, the `ports` field, the record, the refusals | this ADR |
| P2 | D2: the three mechanisms, each proved in a throwaway VM (answer 3) | P1 |
| P3 | D4: `app deploy` with `target: vm` (ADR-0127 F4b) | P2, ADR-0127 F4a |
