//! The node's one WireGuard tunnel, under every encrypted overlay (ADR-0154).
//!
//! What the tunnel must be is computed from ALL the network records each time
//! ([`tunnel`], [`members`]) and then applied whole. There is no «add a peer»
//! that could drift from «remove a peer»: a peer is in the tunnel because some
//! network names it, and leaves with the last one that does.
//!
//! Everything here is pure. [`crate::wg::sync`] applies a [`Tunnel`] in the
//! holder, and `dlxinput` admits what [`members`] says.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use crate::{parse_overlay_peer, Cidr, Error, Network, Result, DRIVER_OVERLAY};

/// The interface. The `wgo` prefix is what the firewall rules match on; the
/// per-network interfaces of before were `wgo<vni in 6 hex digits>`.
pub const TUNNEL_IFACE: &str = "wgo0";

/// Another node, as the tunnel knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TunnelPeer {
    pub endpoint: SocketAddr,
    /// Its tunnel addresses, each with OUR address towards it: the source of
    /// what we send there, which the other side checks.
    pub addrs: BTreeMap<Ipv4Addr, Ipv4Addr>,
}

/// The whole state of [`TUNNEL_IFACE`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tunnel {
    pub addrs: BTreeSet<Ipv4Addr>,
    /// By public key.
    pub peers: BTreeMap<String, TunnelPeer>,
}

/// A parsed peer entry of an ENCRYPTED network.
struct Keyed {
    node_ip: IpAddr,
    key: String,
    tunnel_ip: Ipv4Addr,
}

fn refuse(net: &Network, why: String) -> Error {
    Error::InvalidOverlayPeer(format!("network '{}': {why}", net.name))
}

fn keyed(net: &Network, entry: &str) -> Result<Keyed> {
    let (node, wg) = parse_overlay_peer(entry);
    let node_ip = node
        .parse()
        .map_err(|_| refuse(net, format!("peer '{node}' is not an IP address")))?;
    // In an encrypted network a peer without a key would be sent its traffic in
    // the clear, on the real network.
    let Some((key, tunnel_ip)) = wg else {
        return Err(refuse(
            net,
            format!(
                "peer '{node}' has no key, and the network is encrypted: write it as \
                 <ip>=<wg_pubkey>=<wg_ip>"
            ),
        ));
    };
    if !crate::wg::valid_wg_key(&key) {
        return Err(refuse(
            net,
            format!("the key of peer '{node}' is not a WireGuard public key"),
        ));
    }
    let tunnel_ip = tunnel_ip.parse().map_err(|_| {
        refuse(
            net,
            format!("the tunnel address of peer '{node}' is not IPv4: '{tunnel_ip}'"),
        )
    })?;
    Ok(Keyed {
        node_ip,
        key,
        tunnel_ip,
    })
}

/// The networks the tunnel carries, with this node's address in each.
fn encrypted(networks: &[Network]) -> impl Iterator<Item = (&Network, &str)> {
    networks
        .iter()
        .filter(|n| n.driver == DRIVER_OVERLAY)
        .filter_map(|n| Some((n, n.wg_ip.as_deref()?)))
}

/// What the tunnel must be for `networks`, or why they cannot share one.
pub fn tunnel(networks: &[Network]) -> Result<Tunnel> {
    let mut t = Tunnel::default();
    // Who holds each tunnel address of another node.
    let mut holders: BTreeMap<Ipv4Addr, String> = BTreeMap::new();
    for (net, ours) in encrypted(networks) {
        let ours: Ipv4Addr = ours
            .parse()
            .map_err(|_| refuse(net, format!("wg_ip '{ours}' is not an IPv4 address")))?;
        t.addrs.insert(ours);
        for entry in &net.peers {
            let p = keyed(net, entry)?;
            let endpoint = SocketAddr::new(p.node_ip, crate::infra::OVERLAY_WG_PORT);
            let known = t.peers.entry(p.key.clone()).or_insert(TunnelPeer {
                endpoint,
                addrs: BTreeMap::new(),
            });
            if known.endpoint != endpoint {
                return Err(refuse(
                    net,
                    format!(
                        "peer '{}' has the key of the node at {} — one key is one node",
                        p.node_ip,
                        known.endpoint.ip()
                    ),
                ));
            }
            let from = *known.addrs.entry(p.tunnel_ip).or_insert(ours);
            if from != ours {
                return Err(refuse(
                    net,
                    format!(
                        "peer tunnel address {} is reached from {from} in another network and \
                         from {ours} here — use one wg_ip for this node in both",
                        p.tunnel_ip
                    ),
                ));
            }
            let holder = holders.entry(p.tunnel_ip).or_insert(p.key.clone());
            if *holder != p.key {
                return Err(refuse(
                    net,
                    format!("tunnel address {} belongs to two keys", p.tunnel_ip),
                ));
            }
        }
    }
    if let Some(ip) = holders.keys().find(|ip| t.addrs.contains(ip)) {
        return Err(Error::InvalidOverlayPeer(format!(
            "tunnel address {ip} is this node's own and also a peer's"
        )));
    }
    Ok(t)
}

/// Who may send into each VNI: the tunnel addresses of the peers its network
/// names (ADR-0154 D2). An entry that does not parse admits nobody.
pub fn members(networks: &[Network]) -> BTreeMap<u32, BTreeSet<Ipv4Addr>> {
    let mut out: BTreeMap<u32, BTreeSet<Ipv4Addr>> = BTreeMap::new();
    for (net, _) in encrypted(networks) {
        let Some(vni) = net.vni else { continue };
        for p in net.peers.iter().filter_map(|e| keyed(net, e).ok()) {
            out.entry(vni).or_default().insert(p.tunnel_ip);
        }
    }
    out
}

/// The MTU of an encrypted overlay (ADR-0154 D6): what fits in one packet of the
/// tunnel (1420) after the 50 bytes of VXLAN. Any larger and every full frame
/// becomes two.
pub const ENCRYPTED_MTU: u32 = 1370;

/// The bridges with an MTU of their own.
pub fn mtus(networks: &[Network]) -> BTreeMap<String, u32> {
    encrypted(networks)
        .map(|(net, _)| (net.bridge.clone(), ENCRYPTED_MTU))
        .collect()
}

/// The FDB destination of a peer: its tunnel address when it has a key,
/// otherwise the node's own. Seeding and removing an entry must agree on it.
pub fn fdb_dst(entry: &str) -> String {
    let (node_ip, wg) = parse_overlay_peer(entry);
    wg.map_or(node_ip, |(_, tunnel_ip)| tunnel_ip)
}

/// Refuses the peers of `net` that could not work beside `others`.
pub fn check_peers(net: &Network, others: &[Network], rootless: bool) -> Result<()> {
    if net.wg_ip.is_none() {
        for entry in &net.peers {
            let (node, wg) = parse_overlay_peer(entry);
            if wg.is_some() {
                return Err(refuse(
                    net,
                    format!("peer '{node}' has a key and this node has no wg_ip in the network"),
                ));
            }
            if node.parse::<IpAddr>().is_err() {
                return Err(refuse(net, format!("peer '{node}' is not an IP address")));
            }
            // Only the WireGuard port is forwarded into a rootless node
            // (ADR-0084): this one would be created and stay silent.
            if rootless {
                return Err(refuse(
                    net,
                    format!(
                        "peer '{node}' has no key, and a rootless node only receives overlay \
                         traffic through WireGuard: give this node a wg_ip and write the peer \
                         as <ip>=<wg_pubkey>=<wg_ip>"
                    ),
                ));
            }
        }
    }
    let mut all: Vec<Network> = others
        .iter()
        .filter(|n| n.name != net.name)
        .cloned()
        .collect();
    all.push(net.clone());
    tunnel(&all).map(|_| ())
}

/// Refuses a new overlay that cannot live beside `others` (ADR-0154 D7).
pub fn check_new(net: &Network, others: &[Network], rootless: bool) -> Result<()> {
    for o in others.iter().filter(|o| o.name != net.name) {
        if o.vni.is_some() && o.vni == net.vni {
            return Err(Error::InvalidVni(format!(
                "VNI {} is already network '{}'",
                net.vni.unwrap_or_default(),
                o.name
            )));
        }
        if let (Some(a), Some(b)) = (Cidr::parse(&net.subnet), Cidr::parse(&o.subnet)) {
            if a.overlaps(&b) {
                return Err(Error::SubnetOverlap(format!(
                    "subnet {} overlaps network '{}' ({})",
                    net.subnet, o.name, o.subnet
                )));
            }
        }
    }
    check_ranges(net)?;
    check_peers(net, others, rootless)
}

/// Refuses node ranges that cannot keep this node's addresses apart from the
/// other nodes' (ADR-0154 D3). That the ranges of two NODES differ is for the
/// caller: one node cannot see the other's.
pub fn check_ranges(net: &Network) -> Result<()> {
    let no = |why: String| Error::SubnetNotSupported(format!("network '{}': {why}", net.name));
    if net.node_ranges.is_empty() {
        return match net.peers.is_empty() {
            true => Ok(()),
            false => Err(no(format!(
                "it has peers and no node range, so two nodes could give one address to two \
                 workloads: give each node its own part of {}",
                net.subnet
            ))),
        };
    }
    let subnet = Cidr::parse(&net.subnet).ok_or_else(|| no("its subnet is not a prefix".into()))?;
    let mut seen: Vec<Cidr> = Vec::new();
    for text in &net.node_ranges {
        let r = Cidr::parse(text)
            .filter(|r| r.to_string_cidr() == *text)
            .ok_or_else(|| {
                no(format!(
                    "node range '{text}' is not a prefix like 10.201.64.0/18"
                ))
            })?;
        if !(subnet.contains(r.base) && subnet.contains(r.last())) {
            return Err(no(format!(
                "node range {text} is outside the subnet {}",
                net.subnet
            )));
        }
        if r.len > 28 {
            return Err(no(format!("node range {text} is smaller than a /28")));
        }
        if let Some(o) = seen.iter().find(|o| o.overlaps(&r)) {
            return Err(Error::SubnetOverlap(format!(
                "network '{}': node ranges {text} and {} overlap",
                net.name,
                o.to_string_cidr()
            )));
        }
        seen.push(r);
    }
    Ok(())
}

const NOTHING: &str = "-";

impl Tunnel {
    /// Two tokens for the holder's control line: the addresses and the peers
    /// (`<key>@<endpoint>@<peer addr>><our addr>,…;…`). None of the separators
    /// is in the alphabet of what they separate.
    pub fn encode(&self) -> (String, String) {
        let join = |v: Vec<String>, sep: &str| match v.is_empty() {
            true => NOTHING.to_string(),
            false => v.join(sep),
        };
        let addrs = self.addrs.iter().map(ToString::to_string).collect();
        let peers = self.peers.iter().map(|(key, p)| {
            let pairs: Vec<String> = p.addrs.iter().map(|(a, o)| format!("{a}>{o}")).collect();
            format!("{key}@{}@{}", p.endpoint, pairs.join(","))
        });
        (join(addrs, ","), join(peers.collect(), ";"))
    }

    /// The inverse. `None` for anything [`Self::encode`] would not write: this
    /// is what stands between a control line and `ip`/`wg`.
    pub fn decode(addrs: &str, peers: &str) -> Option<Tunnel> {
        let mut t = Tunnel::default();
        for a in addrs.split(',').filter(|_| addrs != NOTHING) {
            t.addrs.insert(a.parse().ok()?);
        }
        for p in peers.split(';').filter(|_| peers != NOTHING) {
            let mut f = p.split('@');
            let (key, endpoint, pairs) = (f.next()?, f.next()?, f.next()?);
            if f.next().is_some() || !crate::wg::valid_wg_key(key) {
                return None;
            }
            let mut addrs = BTreeMap::new();
            for pair in pairs.split(',') {
                let (peer, ours) = pair.split_once('>')?;
                let ours = ours.parse().ok()?;
                if !t.addrs.contains(&ours) {
                    return None;
                }
                addrs.insert(peer.parse().ok()?, ours);
            }
            let endpoint = endpoint.parse().ok()?;
            t.peers
                .insert(key.to_string(), TunnelPeer { endpoint, addrs });
        }
        Some(t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KA: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    const KB: &str = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=";

    fn net(name: &str, vni: u32, subnet: &str, wg_ip: Option<&str>, peers: &[String]) -> Network {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::NetworkStore::open(dir.path()).unwrap();
        store
            .create_overlay(name, vni, peers, wg_ip, Some(subnet))
            .unwrap()
    }
    fn peer(node: &str, key: &str, ip: &str) -> String {
        format!("{node}={key}={ip}")
    }
    fn blue(peers: &[String]) -> Network {
        net("blue", 100, "10.201.0.0/16", Some("10.99.0.1"), peers)
    }
    fn red(wg_ip: &str, peers: &[String]) -> Network {
        net("red", 200, "10.202.0.0/16", Some(wg_ip), peers)
    }
    fn ip(s: &str) -> Ipv4Addr {
        s.parse().unwrap()
    }

    #[test]
    fn two_networks_share_one_tunnel_and_one_peer_per_node() {
        let a = peer("192.168.1.2", KA, "10.99.0.2");
        let b = peer("192.168.1.3", KB, "10.99.0.3");
        let nets = [blue(&[a.clone(), b]), red("10.99.0.1", &[a])];
        let t = tunnel(&nets).unwrap();
        assert_eq!(t.addrs, BTreeSet::from([ip("10.99.0.1")]));
        assert_eq!(t.peers.len(), 2);
        assert_eq!(t.peers[KA].endpoint.to_string(), "192.168.1.2:51820");
        // The node named by both networks may speak in both; the other in one.
        let m = members(&nets);
        assert_eq!(m[&100], BTreeSet::from([ip("10.99.0.2"), ip("10.99.0.3")]));
        assert_eq!(m[&200], BTreeSet::from([ip("10.99.0.2")]));
        assert_eq!(mtus(&nets)[&nets[0].bridge], 1370);
        assert!(mtus(&[net("open", 7, "10.203.0.0/16", None, &[])]).is_empty());
        // Without the first network, its private peer is gone from the tunnel.
        assert!(!tunnel(&nets[1..]).unwrap().peers.contains_key(KB));
    }

    #[test]
    fn what_cannot_share_a_tunnel_is_refused_with_the_reason() {
        let a = peer("192.168.1.2", KA, "10.99.0.2");
        for (other, why) in [
            (
                red("10.99.0.1", &[peer("192.168.1.9", KA, "10.99.0.2")]),
                "one key is one node",
            ),
            (
                red("10.99.0.1", &[peer("192.168.1.3", KB, "10.99.0.2")]),
                "two keys",
            ),
            (red("10.98.0.1", std::slice::from_ref(&a)), "one wg_ip"),
            (
                red("10.99.0.1", &[peer("192.168.1.3", KB, "10.99.0.1")]),
                "this node's own",
            ),
        ] {
            let e = tunnel(&[blue(std::slice::from_ref(&a)), other])
                .unwrap_err()
                .to_string();
            assert!(e.contains(why), "{why}: {e}");
        }
    }

    #[test]
    fn a_peer_that_would_be_silent_or_in_the_clear_is_refused() {
        let plain = "192.168.1.2".to_string();
        let e = check_peers(&blue(std::slice::from_ref(&plain)), &[], false).unwrap_err();
        assert!(e.to_string().contains("no key"), "{e}");

        let open = net("open", 7, "10.203.0.0/16", None, &[plain]);
        assert!(check_peers(&open, &[], true).is_err(), "rootless");
        check_peers(&open, &[], false).unwrap();
        // No peers yet: nothing to be silent about.
        check_peers(&net("solo", 8, "10.204.0.0/16", None, &[]), &[], true).unwrap();

        let keyed = [peer("192.168.1.2", KA, "10.99.0.2")];
        let half = net("half", 9, "10.205.0.0/16", None, &keyed);
        assert!(check_peers(&half, &[], false).is_err());
        assert!(check_peers(&blue(&["not-an-ip".into()]), &[], false).is_err());
    }

    #[test]
    fn a_shared_overlay_needs_a_range_of_its_own_subnet() {
        let shared = blue(&[peer("192.168.1.2", KA, "10.99.0.2")]);
        let with = |r: &[&str]| {
            let mut n = shared.clone();
            n.node_ranges = r.iter().map(|r| r.to_string()).collect();
            check_ranges(&n)
        };
        with(&["10.201.0.0/18"]).unwrap();
        with(&["10.201.64.0/28", "10.201.128.0/20"]).unwrap();
        check_ranges(&blue(&[])).unwrap();
        for (bad, why) in [
            (&[][..], "no node range"),
            (&["10.201.64.0"], "not a prefix"),
            // Host bits: it would silently mean another range.
            (&["10.201.64.9/18"], "not a prefix"),
            (&["10.202.0.0/18"], "outside"),
            (&["10.0.0.0/8"], "outside"),
            (&["10.201.64.0/29"], "smaller"),
            (&["10.201.0.0/17", "10.201.64.0/18"], "overlap"),
        ] {
            let e = with(bad).unwrap_err().to_string();
            assert!(e.contains(why), "{bad:?}: {e}");
        }
    }

    #[test]
    fn a_new_overlay_needs_its_own_vni_and_subnet() {
        let have = [blue(&[])];
        let same_vni = net("x", 100, "10.206.0.0/16", None, &[]);
        assert!(matches!(
            check_new(&same_vni, &have, true),
            Err(Error::InvalidVni(_))
        ));
        let same_subnet = net("x", 101, "10.201.0.0/16", None, &[]);
        assert!(matches!(
            check_new(&same_subnet, &have, true),
            Err(Error::SubnetOverlap(_))
        ));
        check_new(&net("x", 101, "10.206.0.0/16", None, &[]), &have, true).unwrap();
    }

    #[test]
    fn a_tunnel_survives_the_control_line_and_nothing_else_does() {
        let t = tunnel(&[
            blue(&[peer("192.168.1.2", KA, "10.99.0.2")]),
            red("10.98.0.1", &[peer("fd00::3", KB, "10.98.0.3")]),
        ])
        .unwrap();
        let (a, p) = t.encode();
        assert!(!a.contains(char::is_whitespace) && !p.contains(char::is_whitespace));
        assert_eq!(Tunnel::decode(&a, &p), Some(t));
        assert_eq!(Tunnel::decode("-", "-"), Some(Tunnel::default()));
        for (a, p) in [
            ("", "-"),
            ("-x", "-"),
            ("10.99.0.1", ""),
            ("10.99.0.1", "-k@1.2.3.4:1@10.99.0.2>10.99.0.1"),
            // A source address the interface does not have.
            ("10.99.0.1", &format!("{KA}@1.2.3.4:1@10.99.0.2>10.0.0.9")),
            ("10.99.0.1", &format!("{KA}@host:1@10.99.0.2>10.99.0.1")),
            (
                "10.99.0.1",
                &format!("{KA}@1.2.3.4:1@10.99.0.2>10.99.0.1@z"),
            ),
        ] {
            assert_eq!(Tunnel::decode(a, p), None, "{a} {p}");
        }
    }

    #[test]
    fn the_fdb_points_into_the_tunnel_only_when_there_is_one() {
        assert_eq!(fdb_dst("10.0.0.7"), "10.0.0.7");
        assert_eq!(fdb_dst(&peer("10.0.0.7", KA, "10.9.0.7")), "10.9.0.7");
    }
}
