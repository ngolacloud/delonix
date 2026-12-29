//! Network use cases shared by every interface that creates or removes a
//! network — the CLI and the node API.
//!
//! One write path: the declarative record (`NetworkStore`) and the dataplane
//! record (`infra`) are two stores, and the order they are written in, the
//! rollback when the second fails and the check that refuses to remove a
//! network something is attached to are decided here, once.

use crate::{flock, infra, overlay, wg, Cidr, Error, Network, NetworkStore, Result};

/// The label a pod member carries with the address the pod's netns got. A
/// member has no `network` of its own — the pod's netns is what sits on the
/// bridge — so this is how a member is found attached to a network.
pub const POD_IP_LABEL: &str = "delonix.io/pod-ip";

/// Creates a `bridge` network: the declarative record, then the dataplane
/// record on the same prefix.
///
/// `subnet` is honoured (or refused, naming what is supported); `None` lets
/// the store allocate. `gateway` runs between the two writes, with the record
/// just created: it returns the declared gateway (`None` = the engine's own
/// address) or refuses it.
///
/// A failure of `gateway` or of the dataplane write removes the declarative
/// record again. Otherwise it would be orphaned: listed, impossible to attach
/// to, and a retry would answer "already exists".
pub fn create_bridge(
    store: &NetworkStore,
    name: &str,
    subnet: Option<&str>,
    gateway: impl FnOnce(&Network) -> Result<Option<String>>,
) -> Result<Network> {
    create_bridge_avoiding(store, name, subnet, None, &[], gateway)
}

/// [`create_bridge`] with the network's IPv6 `/64` given (`kind: Network`
/// `subnet6`); `None` allocates one from the node's `/48` (ADR-0112).
pub fn create_bridge_with_subnet6(
    store: &NetworkStore,
    name: &str,
    subnet: Option<&str>,
    subnet6: Option<&str>,
    gateway: impl FnOnce(&Network) -> Result<Option<String>>,
) -> Result<Network> {
    create_bridge_avoiding(store, name, subnet, subnet6, &[], gateway)
}

/// [`create_bridge`], with `avoid` handed to the allocator when no `subnet` is
/// given (see [`NetworkStore::create_avoiding`]). An explicit `subnet` is the
/// caller's choice and is not second-guessed here.
pub fn create_bridge_avoiding(
    store: &NetworkStore,
    name: &str,
    subnet: Option<&str>,
    subnet6: Option<&str>,
    avoid: &[crate::Cidr],
    gateway: impl FnOnce(&Network) -> Result<Option<String>>,
) -> Result<Network> {
    let mut net = match subnet {
        Some(s) => store.create_with_cidr(name, NetworkStore::validate_subnet(s)?)?,
        None => store.create_avoiding(name, avoid)?,
    };
    // Its IPv6 `/64` is recorded with it (ADR-0112 step 2), before anything is
    // realized, so a refused or impossible prefix leaves nothing behind.
    match store.assign_subnet6(name, subnet6) {
        Ok(p) => net.subnet6 = Some(p),
        Err(e) => {
            let _ = store.remove(name);
            return Err(e);
        }
    }
    let declared = match gateway(&net) {
        Ok(g) => g,
        Err(e) => {
            let _ = store.remove(name);
            return Err(e);
        }
    };
    if let Err(e) = infra::network_create_with_gateway(name, &net.prefix, declared.as_deref()) {
        let _ = store.remove(name);
        return Err(e);
    }
    Ok(net)
}

/// What a new overlay is asked to be.
#[derive(Debug, Default, Clone, Copy)]
pub struct NewOverlay<'a> {
    pub vni: u32,
    /// `<node_ip>`, or `<node_ip>=<wg_pubkey>=<wg_ip>`.
    pub peers: &'a [String],
    /// This node's address in the tunnel; its presence encrypts the network.
    pub wg_ip: Option<&'a str>,
    pub subnet: Option<&'a str>,
    pub subnet6: Option<&'a str>,
    /// The parts of the subnet this node hands out; needed with peers.
    pub node_ranges: &'a [String],
}

/// Creates an `overlay` network: refused before anything is realized when it
/// cannot live beside the node's other networks ([`overlay::check_new`]), and
/// leaving nothing behind when it cannot be realized.
pub fn create_overlay(store: &NetworkStore, name: &str, new: NewOverlay<'_>) -> Result<Network> {
    let mut net = store.create_overlay(name, new.vni, new.peers, new.wg_ip, new.subnet)?;
    net.node_ranges = new.node_ranges.to_vec();
    let recorded = store
        .set_node_ranges(name, new.node_ranges)
        .and_then(|_| store.list())
        .and_then(|all| overlay::check_new(&net, &all, delonix_node::is_rootless()))
        // Its IPv6 `/64`, recorded before the uplink exists (ADR-0112).
        .and_then(|()| store.assign_subnet6(name, new.subnet6));
    match recorded {
        Ok(p) => net.subnet6 = Some(p),
        Err(e) => {
            // The record only: a refused VNI is another network's device.
            let _ = store.remove(name);
            return Err(e);
        }
    }
    if let Err(e) = realize_overlay(store, &net) {
        let _ = remove(store, name);
        return Err(e);
    }
    Ok(net)
}

/// Builds the physical plane of an overlay in the infra netns: the bridge, the
/// VXLAN uplink with its peers and, when it is encrypted, the node's tunnel.
/// Idempotent; it is also what `network reload` runs after a holder respawn.
pub fn realize_overlay(store: &NetworkStore, net: &Network) -> Result<()> {
    let (Some(vni), Some(dev)) = (net.vni, net.vxlan_dev()) else {
        return Ok(());
    };
    // Before the VXLAN: its peers would point into a tunnel that never comes up.
    if net.wg_ip.is_some() && !wg::available() {
        return Err(Error::InvalidOverlayPeer(
            "encrypted overlay (wg_ip) but 'wg' is unavailable on the host — install \
             wireguard-tools + the kernel module"
                .into(),
        ));
    }
    // Without a ref: the uplink is persistent infra, not a workload.
    infra::ensure_up()?;
    infra::network_create_with(&net.name, &net.prefix)?;
    seed_uplink(net, vni, &dev)?;
    match net.wg_ip {
        Some(_) => sync_tunnel(store),
        None => Ok(()),
    }
}

/// Brings the dataplane of network `name` back to its record (`network reload`,
/// `ReloadNetwork`).
pub fn reload(store: &NetworkStore, name: &str) -> Result<Network> {
    let net = store.get(name)?;
    match net.driver.as_str() {
        "overlay" => realize_overlay(store, &net)?,
        "bridge" => {
            infra::network_create_with(&net.name, &net.prefix)?;
        }
        other => {
            return Err(Error::UnknownDriver(format!(
                "network '{name}' (driver {other}) is not realized in the rootless model, so \
                 there is no dataplane to reload — macvlan/ipvlan need CAP_NET_ADMIN in the \
                 host init-netns"
            )))
        }
    }
    Ok(net)
}

/// Before a workload joins network `name`: when it is an overlay, its uplink
/// and tunnel are built again. They live in the holder's netns, so a node that
/// restarted has lost them while the record stayed, and joining only restores
/// the bridge — a workload that starts, gets its address and reaches nobody.
///
/// Every other network, and one with no record, is left to the attach.
pub fn ensure_uplink(name: &str) -> Result<()> {
    let root = infra::base_root();
    // Opening the store creates its directory; a read must not.
    if !root.join("networks").is_dir() {
        return Ok(());
    }
    let store = NetworkStore::open(&root)?;
    match store.get(name) {
        Ok(net) if net.driver == "overlay" => realize_overlay(&store, &net),
        Ok(_) => Ok(()),
        Err(e) if e.is_not_found() => Ok(()),
        Err(e) => Err(e),
    }
}

fn seed_uplink(net: &Network, vni: u32, dev: &str) -> Result<()> {
    let plan = infra::resolve_net(&net.name)?;
    let dsts: Vec<String> = net.peers.iter().map(|p| overlay::fdb_dst(p)).collect();
    infra::set_vxlan(dev, vni, &plan.bridge, &plan.bridge_addr, &dsts)
}

/// Brings the node's tunnel, and who it admits, to what ALL the records say
/// (ADR-0154 D1, D2). With no holder there is nothing to bring: both live in
/// its netns, and died with it.
fn sync_tunnel(store: &NetworkStore) -> Result<()> {
    // Read and applied under one lock: of two changes at once, the last to
    // apply must be the one that saw both.
    let path = store.root().join("tunnel.lock");
    let _lock = flock::ExclusiveLock::acquire(&path).ok_or_else(|| {
        flock::ExclusiveLock::unavailable(
            &path,
            "the tunnel could be left without the peers of another change",
        )
    })?;
    let want = overlay::tunnel(&store.list()?)?;
    if !holder_is_up() {
        return Ok(());
    }
    infra::ensure_unconditional_guards_current()?;
    if want.addrs.is_empty() {
        return infra::sync_tunnel("-", &want);
    }
    infra::sync_tunnel(&wg::ensure_node_key()?.private, &want)?;
    // The peers reach this node's WireGuard through the slirp (ADR-0084).
    infra::set_overlay_wg_hostfwd()
}

fn holder_is_up() -> bool {
    infra::status().holder_pid.is_some()
}

/// Changes the peers of an existing overlay, everywhere they live: the uplink's
/// FDB, the record, the tunnel and the firewall. A peer is matched by its node
/// address, so one that comes back with another key replaces the old.
///
/// `Ok(false)` when the holder is down and only the record changed.
pub fn change_overlay_peers(
    store: &NetworkStore,
    name: &str,
    removed: &[String],
    added: &[String],
) -> Result<bool> {
    let before = store.get(name)?;
    let node = |p: &str| crate::parse_overlay_peer(p).0;
    let mut after = before.clone();
    after
        .peers
        .retain(|p| !removed.iter().chain(added).any(|c| node(c) == node(p)));
    after.peers.extend(added.iter().cloned());
    if !added.is_empty() {
        overlay::check_peers(&after, &store.list()?, delonix_node::is_rootless())?;
        // The first peer makes it a shared network. One that was shared before
        // ranges existed keeps working, and `network reload` says so.
        if before.peers.is_empty() {
            overlay::check_ranges(&after)?;
        }
    }
    let up = holder_is_up();
    // Out of the FDB before out of the record: if this fails, the record still
    // lists the peer and the next plan proposes the removal again.
    if let (true, Some(dev)) = (up, before.vxlan_dev()) {
        let keep: Vec<String> = after.peers.iter().map(|p| overlay::fdb_dst(p)).collect();
        for dst in before.peers.iter().map(|p| overlay::fdb_dst(p)) {
            if !keep.contains(&dst) {
                infra::del_vxlan_peer(&dev, &dst)?;
            }
        }
    }
    store.rewrite_peers_line(name, &after.peers)?;
    if !up {
        return Ok(false);
    }
    let applied = match (after.vni, after.vxlan_dev()) {
        (Some(vni), Some(dev)) if !added.is_empty() => seed_uplink(&after, vni, &dev),
        _ => Ok(()),
    }
    .and_then(|()| match after.wg_ip {
        Some(_) => sync_tunnel(store),
        None => Ok(()),
    });
    if let Err(e) = applied {
        // The tunnel is computed from the record, so the record goes back: a
        // peer that is still in the tunnel must not look removed.
        let _ = store.rewrite_peers_line(name, &before.peers);
        return Err(e);
    }
    Ok(true)
}

/// Changes the parts of the subnet this node hands out. Refused when an address
/// already given would be left outside, and on a network that has none: the VMs
/// it holds have addresses computed from their names, not leased.
pub fn change_node_ranges(store: &NetworkStore, name: &str, ranges: &[String]) -> Result<()> {
    let mut net = store.get(name)?;
    if net.node_ranges.is_empty() || ranges.is_empty() {
        return Err(Error::SubnetNotSupported(format!(
            "network '{name}': node ranges can be changed, and neither added to a network \
             created without them nor taken away — recreate it"
        )));
    }
    net.node_ranges = ranges.to_vec();
    overlay::check_ranges(&net)?;
    let parsed: Vec<Cidr> = ranges.iter().filter_map(|r| Cidr::parse(r)).collect();
    if let Some((owner, ip)) = crate::ipam::lease_outside(&net.prefix, &parsed) {
        return Err(Error::IpInUse(format!(
            "network '{name}': {ip} belongs to '{owner}' and is outside the new node ranges"
        )));
    }
    store.set_node_ranges(name, ranges).map(|_| ())
}

/// What [`ensure_node_network`] found or made.
#[derive(Debug)]
pub enum NodeNetwork {
    /// Allocated now, outside the ranges it was given.
    Created(Network),
    /// Already there, and clear of them.
    Existing(Network),
    /// Already there, ON one of them — left untouched, for the caller to refuse.
    Overlaps {
        subnet: String,
        label: String,
        range: String,
    },
}

/// The network a Kubernetes cluster's NODES sit on: created outside `ranges`
/// (`(label, cidr)`, the cluster's pod and service CIDRs), or, when it already
/// exists, checked against them.
///
/// Inside every node the pod CIDR is routed to the CNI, so a node network on it
/// sends the replies of anything addressed on that network to the pods: the API
/// answered from inside the node and hung from the host. Reported on a live
/// cluster whose nodes the allocator had put on `10.244.0.0/16` — the default
/// pod CIDR, and one of the 54 `/16`s it draws from.
pub fn ensure_node_network(
    store: &NetworkStore,
    name: &str,
    ranges: &[(&str, &str)],
) -> Result<NodeNetwork> {
    let parsed: Vec<(&str, &str, crate::Cidr)> = ranges
        .iter()
        .filter_map(|(l, r)| crate::Cidr::parse(r).map(|c| (*l, *r, c)))
        .collect();
    if let Ok(net) = store.get(name) {
        let ours = crate::Cidr::parse(&net.subnet);
        if let Some((label, range, _)) = parsed
            .iter()
            .find(|(_, _, c)| ours.is_some_and(|o| o.overlaps(c)))
        {
            return Ok(NodeNetwork::Overlaps {
                subnet: net.subnet,
                label: label.to_string(),
                range: range.to_string(),
            });
        }
        return Ok(NodeNetwork::Existing(net));
    }
    let avoid: Vec<crate::Cidr> = parsed.iter().map(|(_, _, c)| *c).collect();
    create_bridge_avoiding(store, name, None, None, &avoid, |_| Ok(None)).map(NodeNetwork::Created)
}

/// Who, among these records, is on network `name` — as `container <name>` /
/// `vm <name>` labels. `vms` is `(vm name, its network)`.
///
/// A pod member is attached when the address under [`POD_IP_LABEL`] is inside
/// `subnet`.
pub fn dependents_of(
    name: &str,
    subnet: &str,
    containers: &[delonix_compute::Container],
    vms: &[(String, String)],
) -> Vec<String> {
    let cidr = Cidr::parse(subnet);
    let in_subnet = |ip: &str| {
        cidr.as_ref()
            .zip(Cidr::parse_addr(ip))
            .is_some_and(|(c, a)| c.contains(a))
    };
    let mut out: Vec<String> = containers
        .iter()
        .filter(|c| {
            c.network.as_deref() == Some(name)
                || c.extra_networks.iter().any(|e| e.network == name)
                || (c.pod.is_some() && c.labels.get(POD_IP_LABEL).is_some_and(|ip| in_subnet(ip)))
        })
        .map(|c| format!("container {}", c.name))
        .collect();
    out.extend(
        vms.iter()
            .filter(|(_, net)| net == name)
            .map(|(vm, _)| format!("vm {vm}")),
    );
    out
}

/// Removes network `name`: the dataplane record with its bridge, the VXLAN
/// uplink of an overlay, and only then the declarative record. Does NOT
/// check what is attached — the caller decides that with [`dependents_of`].
///
/// The uplink's name is read BEFORE anything else: it is derived from the
/// `vni`, which only the store record carries, and the next step erases it.
///
/// Deliberately the DATAPLANE runs first and the declarative record last —
/// the reverse of [`create_bridge`]'s order, and for a matching reason:
/// `infra::network_remove`/`infra::vxlan_remove` are best-effort (they log
/// and return rather than propagate a `netdef_lock()` contention or a dead
/// holder), so there is no signal here to roll back ON. What used to happen
/// erasing the store record FIRST was that a dataplane failure left the
/// physical `NetDef` on disk — read by `network_get`, and by the
/// prefix-conflict check a later `network create` runs — with NOTHING in
/// `NetworkStore` pointing at it any more: the network vanished from
/// `network ls` while a resource with its prefix kept blocking a new one,
/// unreachable by any command. Removing the store record LAST means a
/// dataplane failure simply leaves the network visible (and its name/prefix
/// still taken, honestly) for an operator to retry or investigate, instead
/// of a silently orphaned, invisible one.
pub fn remove(store: &NetworkStore, name: &str) -> Result<()> {
    let net = store.get(name).ok();
    if let Some(dev) = net.as_ref().and_then(Network::vxlan_dev) {
        infra::vxlan_remove(&dev);
    }
    infra::network_remove(name);
    store.remove(name)?;
    // Last: the peers only this network named leave the tunnel because no
    // record names them any more.
    if net.is_some_and(|n| n.wg_ip.is_some()) {
        if let Err(e) = sync_tunnel(store) {
            tracing::warn!("network '{name}' is gone and its peers may still have a tunnel: {e}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod node_network_tests {
    use super::{ensure_node_network, NodeNetwork};
    use crate::NetworkStore;

    const RANGES: &[(&str, &str)] = &[
        ("pod subnet", "10.244.0.0/16"),
        ("service subnet", "10.96.0.0/12"),
    ];

    #[test]
    fn an_existing_node_network_on_a_cluster_range_is_reported_and_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let store = NetworkStore::open(root.path()).unwrap();
        // What an older binary left: the record only, on the pod CIDR.
        let cidr = NetworkStore::validate_subnet("10.244.0.0/16").unwrap();
        store.create_with_cidr("dlx-old", cidr).unwrap();
        match ensure_node_network(&store, "dlx-old", RANGES).unwrap() {
            NodeNetwork::Overlaps {
                subnet,
                label,
                range,
            } => {
                assert_eq!(
                    (subnet.as_str(), label.as_str()),
                    ("10.244.0.0/16", "pod subnet")
                );
                assert_eq!(range, "10.244.0.0/16");
            }
            other => panic!("expected an overlap, got {other:?}"),
        }
        assert_eq!(store.get("dlx-old").unwrap().subnet, "10.244.0.0/16");

        let clear = NetworkStore::validate_subnet("10.230.0.0/16").unwrap();
        store.create_with_cidr("dlx-ok", clear).unwrap();
        assert!(matches!(
            ensure_node_network(&store, "dlx-ok", RANGES).unwrap(),
            NodeNetwork::Existing(_)
        ));
    }
}

#[cfg(test)]
mod overlay_tests {
    use super::*;

    const KA: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    const KB: &str = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=";

    /// A node whose holder is not running, with one encrypted overlay.
    fn node(root: &std::path::Path) -> NetworkStore {
        let store = NetworkStore::open(root).unwrap();
        store
            .create_overlay(
                "blue",
                100,
                &[format!("192.168.1.2={KA}=10.99.0.2")],
                Some("10.99.0.1"),
                Some("10.201.0.0/16"),
            )
            .unwrap();
        store
    }

    #[test]
    fn a_refused_overlay_leaves_no_record_and_the_others_alone() {
        let root = tempfile::tempdir().unwrap();
        let mut env = crate::testenv::lock();
        env.set("DELONIX_ROOT", root.path());
        let store = node(root.path());
        let ok = NewOverlay {
            vni: 200,
            wg_ip: Some("10.99.0.1"),
            subnet: Some("10.202.0.0/16"),
            ..NewOverlay::default()
        };
        let stolen = [format!("192.168.1.9={KA}=10.99.0.9")];
        let known = [format!("192.168.1.2={KA}=10.99.0.2")];
        let range = ["10.202.0.0/18".to_string()];
        for bad in [
            NewOverlay { vni: 100, ..ok },
            NewOverlay {
                subnet: Some("10.201.0.0/16"),
                ..ok
            },
            NewOverlay {
                peers: &stolen,
                node_ranges: &range,
                ..ok
            },
            // Shared, and no part of its own.
            NewOverlay {
                peers: &known,
                ..ok
            },
        ] {
            assert!(create_overlay(&store, "red", bad).is_err(), "{bad:?}");
            assert!(store.get("red").is_err(), "a record was left: {bad:?}");
        }
        assert_eq!(store.get("blue").unwrap().vni, Some(100));
    }

    #[test]
    fn peers_change_in_the_record_when_the_holder_is_down() {
        let root = tempfile::tempdir().unwrap();
        let mut env = crate::testenv::lock();
        env.set("DELONIX_ROOT", root.path());
        let store = node(root.path());
        // The same node with a new key replaces the old entry, it is not both.
        let old = store.get("blue").unwrap().peers;
        let new = format!("192.168.1.2={KB}=10.99.0.2");
        let up = change_overlay_peers(&store, "blue", &old, std::slice::from_ref(&new)).unwrap();
        assert!(!up);
        assert_eq!(store.get("blue").unwrap().peers, std::slice::from_ref(&new));

        let clash = format!("192.168.1.3={KB}=10.99.0.3");
        assert!(change_overlay_peers(&store, "blue", &[], &[clash]).is_err());
        assert_eq!(store.get("blue").unwrap().peers, std::slice::from_ref(&new));

        change_overlay_peers(&store, "blue", &[new], &[]).unwrap();
        assert!(store.get("blue").unwrap().peers.is_empty());
    }

    /// `blue`, shared with one node, where this one hands out `ranges`.
    fn shared(root: &std::path::Path, ranges: &[&str]) -> NetworkStore {
        let store = node(root);
        let ranges: Vec<String> = ranges.iter().map(|r| r.to_string()).collect();
        store.set_node_ranges("blue", &ranges).unwrap();
        store
    }

    #[test]
    fn two_nodes_never_give_one_address_twice() {
        let mut env = crate::testenv::lock();
        let mut seen = std::collections::HashSet::new();
        for range in ["10.201.0.0/28", "10.201.0.16/28"] {
            let root = tempfile::tempdir().unwrap();
            env.set("DELONIX_ROOT", root.path());
            shared(root.path(), &[range]);
            let r = Cidr::parse(range).unwrap();
            // The network address and the gateway are nobody's to give.
            let room = if r.base & 0xff == 0 { 14 } else { 16 };
            for i in 0..room {
                // The same names on both nodes, containers and VMs.
                let ip = if i % 2 == 0 {
                    crate::ipam::allocate("10.201", &format!("c{i}")).unwrap()
                } else {
                    let mac = infra::vm_guest_mac(&format!("v{i}"), "blue", false);
                    crate::vm_dhcp_lease_ip("10.201", &mac.unwrap().unwrap()).unwrap()
                };
                assert!(r.contains(Cidr::parse_addr(&ip).unwrap()), "{ip}");
                assert!(seen.insert(ip.clone()), "{ip} given twice");
            }
            let full = crate::ipam::allocate("10.201", "one-more").unwrap_err();
            assert!(full.to_string().contains("another range"), "{full}");
        }
    }

    #[test]
    fn a_chosen_address_stays_in_the_range_of_the_node() {
        let root = tempfile::tempdir().unwrap();
        let mut env = crate::testenv::lock();
        env.set("DELONIX_ROOT", root.path());
        shared(root.path(), &["10.201.64.0/18"]);
        crate::ipam::reserve("10.201", "c1", "10.201.64.9").unwrap();
        let e = crate::ipam::reserve("10.201", "c2", "10.201.0.9").unwrap_err();
        assert!(e.to_string().contains("another node"), "{e}");
        // A VM whose MAC is not the engine's would get an address of the pool,
        // which here is another node's.
        assert!(crate::ipam::reserve_vm_dhcp("10.201", "vm-x", "10.201.254.20").is_err());
    }

    #[test]
    fn a_vm_keeps_its_mac_until_it_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let mut env = crate::testenv::lock();
        env.set("DELONIX_ROOT", root.path());
        shared(root.path(), &["10.201.64.0/18"]);
        let mac = |extra| infra::vm_guest_mac("web", "blue", extra).unwrap().unwrap();
        let first = mac(false);
        assert_eq!(mac(false), first);
        let (nic1, nic2) = (mac(true), mac(true));
        assert!(nic1 != nic2 && nic1 != first && nic2 != first);

        // One NIC goes, then the VM with the rest; a VM named alike stays.
        let other = infra::vm_guest_mac("web2", "blue", false).unwrap();
        infra::vm_forget(&delonix_compute::ports::extra_nic_owner("web", &nic1));
        assert_eq!(crate::ipam::all_leases().len(), 3);
        infra::vm_forget("web");
        assert_eq!(crate::ipam::all_leases().len(), 1);
        assert_eq!(infra::vm_guest_mac("web2", "blue", false).unwrap(), other);
    }

    #[test]
    fn a_network_of_this_node_alone_names_no_mac() {
        let root = tempfile::tempdir().unwrap();
        let mut env = crate::testenv::lock();
        env.set("DELONIX_ROOT", root.path());
        node(root.path());
        for net in ["blue", "ingress", "nowhere"] {
            assert_eq!(
                infra::vm_guest_mac("web", net, false).unwrap(),
                None,
                "{net}"
            );
        }
        assert!(crate::ipam::all_leases().is_empty());
    }

    #[test]
    fn ranges_change_only_around_the_addresses_in_use() {
        let root = tempfile::tempdir().unwrap();
        let mut env = crate::testenv::lock();
        env.set("DELONIX_ROOT", root.path());
        let store = shared(root.path(), &["10.201.64.0/28"]);
        let ip = crate::ipam::allocate("10.201", "c1").unwrap();
        let change = |r: &[&str]| {
            let r: Vec<String> = r.iter().map(|r| r.to_string()).collect();
            change_node_ranges(&store, "blue", &r)
        };
        change(&["10.201.64.0/28", "10.201.65.0/24"]).unwrap();
        let e = change(&["10.201.65.0/24"]).unwrap_err().to_string();
        assert!(e.contains(&ip), "{e}");
        assert!(change(&[]).is_err());
        assert_eq!(store.get("blue").unwrap().node_ranges.len(), 2);
        // The record keeps what it had beside them.
        assert_eq!(store.get("blue").unwrap().peers.len(), 1);
    }
}
