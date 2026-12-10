//! `delonix network` — ls/create/rm/inspect.
//!
//! **Note (two stores in parallel, deliberate, not a bug):** `NetworkStore`
//! (`delonix_sdn::NetworkStore`) is the "rich" declarative registry (drivers
//! bridge/macvlan/ipvlan/overlay, VNI, WireGuard peers), persisted in
//! `<root>/networks/<name>`. `infra::{network_create_with,network_remove}`
//! (`delonix_sdn::infra`) is the PHYSICAL plane tied to the rootless holder netns
//! (real bridge + prefix), persisted separately in
//! `<ingress_dir>/networks/<name>.json` — it is what `container run --net <name>`
//! and `vm create --network <name>` actually use to attach. For the `bridge`
//! driver (the only one containers attach to today via `infra::
//! attach_container`), `network create` orchestrates both TOGETHER, with the
//! `NetworkStore` as the source of truth for the prefix (`infra::network_create_with`
//! exists precisely to align the two — see the comment there). The `overlay`
//! driver ALSO orchestrates both: besides the registry, it brings up the physical
//! plane in the holder (bridge + VXLAN uplink + WireGuard if encrypted — see
//! `realize_overlay`), because it is realizable without host privilege. Whereas
//! `macvlan`/`ipvlan` only stay in the `NetworkStore`: their physical plane needs
//! CAP_NET_ADMIN in the host init-netns, which the rootless model does not have —
//! `create` registers but WARNS loudly that the network was not realized
//! (Realized=False), instead of faking success.

use super::kinds as k;
use clap::Subcommand;
use clap_complete::engine::ArgValueCandidates;
use delonix_model::{Error, Result};
use delonix_sdn::{infra, Network, NetworkStore};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use super::manifest::{self, ManifestDoc};
use super::output;
use super::util::state_root;

/// `spec` for `kind: Network` — mirrors the fields of `NetworkCmd::Create`.
#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub(crate) struct NetworkSpec {
    #[serde(default = "default_driver")]
    driver: String,
    parent: Option<String>,
    subnet: Option<String>,
    #[serde(default)]
    gateway: String,
    vni: Option<u32>,
    #[serde(default)]
    peers: Vec<String>,
    /// Canonical `wgIp` (camelCase, uniform with the rest of the schema); `wg_ip`
    /// is still accepted (backward compat).
    #[serde(rename = "wgIp", alias = "wg_ip")]
    wg_ip: Option<String>,
    /// The network's IPv6 `/64` (ADR-0112): a prefix inside `fc00::/7`, such as
    /// `fd12:3456:789a:1::/64`. Omit it and the engine allocates one from the
    /// node's ULA `/48`. `bridge` and `overlay` only. Changing it recreates the
    /// network.
    subnet6: Option<String>,
}

fn default_driver() -> String {
    "bridge".to_string()
}

/// Names accepted in the `spec` of `kind: Network` (canonical + aliases), for the
/// unknown-fields warning.
pub(crate) const NETWORK_SPEC_FIELDS: &[&str] = &[
    "driver", "parent", "subnet", "gateway", "vni", "peers", "wgIp", "wg_ip", "provider", "subnet6",
];

/// Fields the reconciler compares for a `kind: Network`. Only `peers` converges
/// hot (`NetworkStore::add_overlay_peer`); everything else defines the L2/L3
/// plane that containers are already attached to, so it is a replace — and a
/// replace of a network detaches every container on it, which is precisely why
/// it is refused without `--replace`.
///
/// `gateway` IS compared, and only a DECLARED one ever appears on either side.
/// The earlier note here said it was left out because it is derived and the
/// manifest's field is empty by default — true while a declared gateway was
/// REFUSED, and false since it started changing the default route the workloads
/// get. Left out, it was a manifest field that alters the dataplane and is
/// invisible to `plan`: change it, re-apply, and the network already exists, so
/// nothing happens and the run reports success. Both sides normalise a gateway
/// equal to the derived one away ([`normalized_gateway`]), which is what keeps an
/// unchanged manifest at zero differences.
pub(crate) const RECONCILED_NETWORK_FIELDS: &[&str] = &[
    "driver", "parent", "subnet", "gateway", "vni", "peers", "labels", "subnet6",
];

/// A gateway worth recording: `None` when absent or equal to the one derived from
/// `subnet`, which declares nothing.
///
/// Both sides of the diff go through it. Without it, writing the derived address
/// explicitly in the manifest put a value on the desired side and nothing on the
/// actual one — drift proposed forever over a network nobody had changed.
/// The CIDR declared for the delonix network `name`, or `None` when the
/// registry has no entry for it.
///
/// Lives here, and not next to either caller, because BOTH `vm create` and
/// `cluster kubeadm` need it and neither should depend on the other.
///
/// This is the one hop that makes `--network <name>` mean something to the
/// libvirt backend: that provider cannot open this registry itself (a provider
/// may not depend on an adapter — `docs/discovery/61`), so the subnet is
/// resolved on this side and travels down in `VmConfig::network_subnet`.
/// Until it did, `cfg.network` had zero readers in that provider: the name was
/// accepted, recorded, shown by `vm ls`, and then dropped, so the VM landed on
/// libvirt's own `default` NAT network whatever was asked for.
///
/// Best-effort on purpose. A missing registry, an unreadable store or an
/// unknown name all yield `None`, and the backend then warns and leaves the
/// network to libvirt rather than failing the provision outright — the same
/// outcome as before, just no longer silent.
pub(crate) fn subnet_of(name: &str) -> Option<String> {
    NetworkStore::open(state_root())
        .ok()?
        .get(name)
        .ok()
        .map(|n| n.subnet)
}

fn normalized_gateway(gateway: &str, subnet: Option<&str>) -> Option<String> {
    if gateway.is_empty() {
        return None;
    }
    let derived = subnet
        .and_then(delonix_sdn::Cidr::parse)
        .and_then(|c| c.gateway());
    if derived.as_deref() == Some(gateway) {
        return None;
    }
    Some(gateway.to_string())
}

fn desired_network_fields(spec: &NetworkSpec) -> std::collections::BTreeMap<String, String> {
    let mut f = std::collections::BTreeMap::new();
    f.insert("driver".into(), spec.driver.clone());
    if let Some(p) = &spec.parent {
        f.insert("parent".into(), p.clone());
    }
    if let Some(s) = &spec.subnet {
        f.insert("subnet".into(), s.clone());
    }
    // Canonical, so two spellings of one prefix are not a difference; an
    // invalid one is compared as written and refused by the apply.
    if let Some(s6) = &spec.subnet6 {
        let canon = delonix_sdn::validate_subnet6(s6).unwrap_or_else(|_| s6.clone());
        f.insert("subnet6".into(), canon);
    }
    if let Some(g) = normalized_gateway(&spec.gateway, spec.subnet.as_deref()) {
        f.insert("gateway".into(), g);
    }
    if let Some(v) = spec.vni {
        f.insert("vni".into(), v.to_string());
    }
    if !spec.peers.is_empty() {
        let mut peers = spec.peers.clone();
        peers.sort();
        f.insert("peers".into(), peers.join(","));
    }
    f
}

/// `effective_gw` is the default route actually in force — read from the holder's
/// registry by the caller, because the `NetworkStore` only ever derives it (which
/// is the very reason `network inspect` could print one address while the
/// workloads routed via another).
fn actual_network_fields(
    n: &Network,
    effective_gw: Option<&str>,
) -> std::collections::BTreeMap<String, String> {
    let mut f = std::collections::BTreeMap::new();
    f.insert("driver".into(), n.driver.clone());
    if let Some(p) = &n.parent {
        f.insert("parent".into(), p.clone());
    }
    f.insert("subnet".into(), n.subnet.clone());
    if let Some(s6) = &n.subnet6 {
        f.insert("subnet6".into(), s6.clone());
    }
    if let Some(g) = effective_gw.and_then(|g| normalized_gateway(g, Some(&n.subnet))) {
        f.insert("gateway".into(), g);
    }
    if let Some(v) = n.vni {
        f.insert("vni".into(), v.to_string());
    }
    if !n.peers.is_empty() {
        let mut peers = n.peers.clone();
        peers.sort();
        f.insert("peers".into(), peers.join(","));
    }
    f
}

/// Destroys a network so the normal creation path can rebuild it. Every
/// container attached to it loses that attachment — hence the explicit
/// `--replace`, and why this skips the in-use refusal `network rm` has.
pub(crate) fn remove_for_replace(name: &str) -> Result<()> {
    let store = NetworkStore::open(state_root())?;
    remove_unchecked(&store, name)
}

/// The FDB destination of an overlay peer: its `wg_ip` when the overlay is
/// encrypted, otherwise the plain `node_ip`.
///
/// **Extracted because two places need the SAME answer.** The rule used to live
/// only inside `realize_overlay`; the removal path needs it too, and if the two
/// ever disagreed the engine would delete the wrong FDB entry — leaving the
/// removed peer receiving traffic while cutting off one that should stay.
fn peer_fdb_dst(parsed: &(String, Option<(String, String)>)) -> String {
    let (node_ip, wg) = parsed;
    wg.as_ref()
        .map(|(_pubkey, wgip)| wgip.clone())
        .unwrap_or_else(|| node_ip.clone())
}

/// The encrypted overlay's WireGuard interface, derived from the VNI (<= 15 chars).
/// Same reason as above: realize and remove must name the same device.
fn wg_iface_name(vni: u32) -> String {
    format!("wgo{vni:06x}")
}

/// Applies the hot part of a plan. Only an overlay's peer list converges
/// without recreating the network; everything else defines the plane containers
/// are already attached to.
pub(crate) fn converge(name: &str, diffs: &[super::reconcile::FieldDiff]) -> Result<()> {
    let store = NetworkStore::open(state_root())?;
    for d in diffs {
        match d.field.as_str() {
            "labels" => {
                store.set_metadata(
                    name,
                    &super::reconcile::labels_delta(d.from.as_deref(), d.to.as_deref()),
                    &[],
                )?;
            }
            "peers" => {
                let (removed, added) =
                    super::reconcile::list_delta(d.from.as_deref(), d.to.as_deref());
                for p in &added {
                    store.add_overlay_peer(name, p)?;
                }
                for p in &removed {
                    remove_peer_everywhere(&store, name, p)?;
                }
                // **The ADD side never touched the dataplane**, and it only
                // showed up once the remove side was wired: `add_overlay_peer`
                // writes the record and nothing else — the FDB is seeded by
                // `realize_overlay`, which runs in `create`. Measured: adding
                // peers via manifest left them in the record and OUT of the FDB,
                // so the overlay could not reach them while `network inspect`
                // swore it could.
                //
                // Re-seed with the FINAL list rather than only the `added`: `do_vxlan`
                // adds only what is missing (exact-token comparison), so it is
                // idempotent, and a complete list also restores whatever a holder
                // respawn carried off.
                if !added.is_empty() {
                    reseed_overlay_fdb(&store, name)?;
                }
            }
            other => {
                return Err(delonix_model::Error::Invalid(format!(
                    "network/{name}: '{other}' does not converge hot — bug in \
                     `reconcile::hot_fields`"
                )))
            }
        }
    }
    Ok(())
}

/// Re-seeds the VXLAN uplink's FDB from the registry's CURRENT peer list.
///
/// Uses the same `set_vxlan` the creation path uses, so there is one way to seed
/// an FDB and not two. The WireGuard side is deliberately NOT redone here: a new
/// peer's tunnel needs `ensure_node_key` and the interface, which is
/// `realize_overlay`'s job — and a converge that quietly re-ran all of it would
/// be recreating the network under the name of a field update.
fn reseed_overlay_fdb(store: &NetworkStore, name: &str) -> Result<()> {
    let net = store.get(name)?;
    let (Some(dev), Some(vni)) = (net.vxlan_dev(), net.vni) else {
        return Ok(());
    };
    let dsts: Vec<String> = net
        .peers
        .iter()
        .map(|p| peer_fdb_dst(&delonix_sdn::parse_overlay_peer(p)))
        .collect();
    // `bridge_addr`: the uplink's bridge is a normal holder bridge, and this token
    // only reaches `ensure_net_bridge` as its fallback address — never a route.
    let plan = infra::resolve_net(name)?;
    match infra::set_vxlan(&dev, vni, &plan.bridge, &plan.bridge_addr, &dsts) {
        Err(e) if holder_is_down(&e) => {
            // Nothing to seed into: the uplink lives in the holder's netns and
            // died with it. The registry is the whole truth until it comes back.
            Ok(())
        }
        r => r.map_err(Into::into),
    }
}

/// Retires an overlay peer from ALL THREE places it lives.
///
/// The gap this closes was triple, and only the first was documented: the
/// registry's `peers=` line, the VXLAN **FDB** entry that makes this node flood
/// to it, and — on an encrypted overlay — the **WireGuard peer**, which left a
/// node no longer in the mesh with a working crypto channel. That last one is
/// the security-relevant leftover.
///
/// **Dataplane before registry, deliberately.** If the FDB removal fails, the
/// registry still lists the peer and the next plan proposes the removal again.
/// The other order loses the only record of what still had to be undone.
///
/// A holder that is DOWN is the one failure treated as success, and it is not a
/// shortcut: the uplink and its FDB live in the holder's ephemeral netns, so if
/// the holder is gone the entry is gone with it — removing it from the registry
/// is then the whole truth. Said out loud rather than silently, because "peer
/// removed" and "peer removed from a network that is not running" are different
/// facts.
fn remove_peer_everywhere(store: &NetworkStore, name: &str, peer: &str) -> Result<()> {
    let net = store.get(name)?;
    let parsed = delonix_sdn::parse_overlay_peer(peer);
    // `vxlan_dev()` and not a second `format!`: the name is hex-encoded
    // (`dlxvx0042`, not `dlxvx66`), and a private copy of the formula would send
    // the deletion to a device that does not exist — reporting success while the
    // peer keeps receiving traffic. The same «one formula, one owner» rule the
    // bridge name already carries.
    if let (Some(dev), Some(vni)) = (net.vxlan_dev(), net.vni) {
        let dst = peer_fdb_dst(&parsed);
        if let Err(e) = infra::del_vxlan_peer(&dev, &dst) {
            if !holder_is_down(&e) {
                return Err(e.into());
            }
            println!(
                "{}",
                super::po::tf(
                    "network/{name}: peer {peer} removed from the registry (the overlay is not \
                     running, so its FDB entry is already gone)",
                    &[("name", name), ("peer", peer)],
                )
            );
            return store
                .remove_overlay_peer(name, peer)
                .map(|_| ())
                .map_err(Into::into);
        }
        // The tunnel only exists on an encrypted overlay, and only for a peer
        // that carried a key.
        if net.wg_ip.is_some() {
            if let Some((pubkey, _)) = &parsed.1 {
                if let Err(e) = infra::del_wg_peer(&wg_iface_name(vni), pubkey) {
                    if !holder_is_down(&e) {
                        return Err(e.into());
                    }
                }
            }
        }
    }
    store
        .remove_overlay_peer(name, peer)
        .map_err(delonix_model::Error::from)?;
    Ok(())
}

/// Is this the holder being unreachable, rather than the operation failing?
///
/// Matched on the error the control socket produces, because the two mean
/// opposite things here: one says the work is already done, the other says it
/// was not done and nobody noticed.
fn holder_is_down(e: &delonix_sdn::Error) -> bool {
    let s = e.to_string();
    s.contains("holder is down") || s.contains("control socket")
}

/// Records that this stack owns the network, and what it last applied.
pub(crate) fn stamp(
    name: &str,
    stack: &str,
    fields: &std::collections::BTreeMap<String, String>,
    protected: bool,
) -> Result<()> {
    let store = NetworkStore::open(state_root())?;
    // The document's own labels go on with the stamp: this is the one step
    // every applied network passes through, created or adopted.
    let mut labels = super::reconcile::labels_delta(
        None,
        fields
            .get(super::reconcile::LABELS_FIELD)
            .map(String::as_str),
    );
    labels.extend([
        (
            super::reconcile::STACK_LABEL.to_string(),
            Some(stack.to_string()),
        ),
        (
            super::reconcile::MANAGED_BY.to_string(),
            Some("delonix".to_string()),
        ),
    ]);
    if protected {
        labels.push((
            super::reconcile::PROTECT.to_string(),
            Some("true".to_string()),
        ));
    }
    // Previous annotations, so the generation counter sees the prior spec
    // (ADR-0090) — `set_metadata` merges a delta without returning the old state.
    let prev = store.get(name).map(|n| n.annotations).unwrap_or_default();
    let annotations = super::reconcile::stamp_annotation_delta(&prev, fields, k::NETWORK);
    store.set_metadata(name, &labels, &annotations)?;
    Ok(())
}

pub(crate) fn desired(doc: &ManifestDoc) -> Result<super::reconcile::Desired> {
    let spec: NetworkSpec = manifest::spec_of(doc)?;
    let mut fields = desired_network_fields(&spec);
    // `metadata.labels` of the document. Until this was a plan field they never
    // reached the record: the network carried the ownership stamp and nothing
    // the manifest had declared.
    if let Some(labels) = super::reconcile::user_labels_field(&doc.metadata.labels) {
        fields.insert(super::reconcile::LABELS_FIELD.into(), labels);
    }
    Ok(super::reconcile::Desired {
        kind: k::NETWORK.into(),
        name: doc.metadata.name.clone(),
        fields,
        converges: true,
        ownable: true,
    })
}

pub(crate) fn actual() -> Result<Vec<super::reconcile::Actual>> {
    let store = NetworkStore::open(state_root())?;
    Ok(store
        .list()?
        .into_iter()
        .map(|n| super::reconcile::Actual {
            kind: k::NETWORK.into(),
            name: n.name.clone(),
            fields: {
                let mut f = actual_network_fields(&n, effective_default_route(&n.name).as_deref());
                if let Some(labels) = super::reconcile::user_labels_field(&n.labels) {
                    f.insert(super::reconcile::LABELS_FIELD.into(), labels);
                }
                f
            },
            owner: n.labels.get(super::reconcile::STACK_LABEL).cloned(),
            last_applied: n
                .annotations
                .get(super::reconcile::LAST_APPLIED)
                .and_then(|raw| super::reconcile::decode_last_applied(raw)),
            protect: n.labels.contains_key(super::reconcile::PROTECT),
        })
        .collect())
}

#[derive(Subcommand)]
pub enum NetworkCmd {
    /// The LIVE state of this node's network, and what disagrees with it.
    ///
    /// Answers a different question than `system doctor`, and deliberately does
    /// not repeat it: the doctor asks whether this HOST can do the job
    /// (`br_netfilter`, cgroup delegation, subuid) — static capability, checked
    /// once. This asks whether the network that IS here right now is coherent:
    /// is the control plane answering, is every declared network actually
    /// realized, and does the address registry still match the workloads.
    ///
    /// Read-only. It reclaims nothing — see the note on orphan leases below.
    Diagnose {
        /// `table` (default) or `json` for a stable, scriptable shape.
        #[arg(short, long, value_enum, default_value_t = output::OutputFormat::Table)]
        output: output::OutputFormat,
    },
    /// 802.1Q VLAN on a physical NIC — **the one command here that needs root**.
    ///
    /// Dry-run by default: it prints the plan and changes nothing until
    /// `--apply`. Everything else in this engine is rootless; a VLAN interface
    /// on a host NIC needs CAP_NET_ADMIN in the host's netns, which no
    /// unprivileged user has (see ADR-0013 tier C).
    Vlan {
        /// Parent NIC on the host (e.g. `eth0`).
        parent: String,
        /// VLAN id, 1-4094.
        id: u16,
        /// Remove the VLAN interface instead of creating it.
        #[arg(long)]
        rm: bool,
        /// Actually run it (as root). Without this it is a dry-run.
        #[arg(long)]
        apply: bool,
    },
    /// Open a DIRECTED path from one network to another (ADR-0013 tier B).
    ///
    /// Networks are isolated from each other by default. A route says a packet
    /// MAY cross; it does not say it is allowed — the per-workload firewall
    /// still decides, and a namespace boundary still needs its own policy.
    Route {
        /// Source network (the side that may initiate). Omit BOTH to list every
        /// route this node declares.
        #[arg(add = ArgValueCandidates::new(super::complete::networks))]
        from: Option<String>,
        /// Destination network.
        #[arg(add = ArgValueCandidates::new(super::complete::networks))]
        to: Option<String>,
        /// Close the path instead of opening it.
        #[arg(long)]
        rm: bool,
        /// Output format: `table` (default) or `json` (ADR-0005). Applies to the
        /// listing and to the single route the command just acted on.
        #[arg(short = 'o', long = "output", value_enum, default_value_t)]
        output: output::OutputFormat,
    },
    /// Connect a RUNNING container to an additional network, hot.
    ///
    /// Multi-homing — the container keeps its primary network, this adds
    /// another. Moved here from `container update --net-connect` (Sprint 5 of
    /// the CLI restructuring): this is Docker's own verb and argument order
    /// (`docker network connect NETWORK CONTAINER`), for the one operation
    /// that is about a NETWORK's membership, not a container's ports/volumes/
    /// limits — `container update` keeps those, which Docker cannot do hot at
    /// all.
    Connect {
        #[arg(add = ArgValueCandidates::new(super::complete::networks))]
        network: String,
        #[arg(add = ArgValueCandidates::new(super::complete::containers))]
        container: String,
    },
    /// Disconnect a container from an additional network, hot.
    ///
    /// Refuses on the PRIMARY network — that one only goes away with the
    /// container itself.
    Disconnect {
        #[arg(add = ArgValueCandidates::new(super::complete::networks))]
        network: String,
        #[arg(add = ArgValueCandidates::new(super::complete::containers))]
        container: String,
    },
    /// List the networks.
    Ls {
        /// Output format: `table` (default) or `json` (ADR-0005).
        #[arg(short = 'o', long = "output", value_enum, default_value_t)]
        output: output::OutputFormat,
    },
    /// WireGuard identity of THIS node, for the encrypted overlay between nodes.
    ///
    /// The VXLAN overlay of `network create --driver overlay`. The private key
    /// stays 0600 in `<root>/wg/node.key`; the public one is what you hand out
    /// to the peers.
    Node {
        #[command(subcommand)]
        action: NodeCmd,
    },
    /// The IP lease registry — the `/16` anti-collision allocator.
    ///
    /// Visibility and reclaim for the leak `network diagnose` already
    /// reports (measured: 391 leases, 47 with a live container — 88%
    /// orphaned).
    Ipam {
        #[command(subcommand)]
        action: IpamCmd,
    },
    /// The address pool `kind: Service` VIPs are drawn from (ADR-0066 D2).
    ///
    /// There is no default pool: on a node without one, `type: VirtualIP` is
    /// refused. A pool is a private IPv4 prefix (RFC 1918 or 100.64.0.0/10)
    /// between /16 and /29 that nothing on this node uses — `set` refuses one
    /// that overlaps an engine network, a CNI or kind cluster range, a host
    /// address or route (a VPN included) or the holder's own subnets.
    #[command(name = "vip-pool")]
    VipPool {
        #[command(subcommand)]
        action: VipPoolCmd,
    },
    /// Create a network.
    Create {
        name: String,
        /// `bridge` (default, filtered by the firewall) | `macvlan` | `ipvlan` (NOT
        /// filtered, see warning) | `overlay` (inter-node VXLAN).
        #[arg(long, default_value = "bridge")]
        driver: String,
        /// Host parent NIC (required for macvlan/ipvlan).
        #[arg(long)]
        parent: Option<String>,
        /// Subnet (CIDR). For `bridge`, any private IPv4 range (RFC 1918) between /8 and /28 — e.g. `172.20.0.0/24`, `192.168.50.0/24` or `10.50.0.0/16`; required for macvlan/ipvlan, e.g. `192.168.1.0/24`. Omit it and a free one is picked from the default space.
        //
        // `bridge` honours an arbitrary private subnet (ADR-0013 tier A,
        // `validate_subnet` + `create_with_cidr`): the record is no longer a
        // single octet, so a network engineer's address plan is accepted
        // instead of only `10.<200-254>.0.0/16`. The overlap check (against the
        // reserved ingress/slirp prefixes and existing networks) runs in
        // `create_with_cidr`; omitting `--subnet` still auto-picks a free /16
        // from the default workload space.
        #[arg(long)]
        subnet: Option<String>,
        /// Gateway (macvlan/ipvlan).
        #[arg(long, default_value = "")]
        gateway: String,
        /// VXLAN Network Identifier (required for overlay).
        #[arg(long)]
        vni: Option<u32>,
        /// Peer node (`<ip>` or `<ip>=<wg_pubkey>=<wg_ip>`), repeatable (overlay).
        #[arg(long = "peer")]
        peers: Vec<String>,
        /// WireGuard tunnel IP of this node (encrypted overlay).
        #[arg(long)]
        wg_ip: Option<String>,
    },
    /// Detail of a network.
    Inspect {
        #[arg(add = ArgValueCandidates::new(super::complete::networks))]
        name: String,
        /// Output format: `table` (default, the historical text) or `json` (ADR-0005)
        #[arg(short = 'o', long = "output", value_enum, default_value_t)]
        output: super::output::OutputFormat,
    },
    /// Readable detail of one or more networks, `kubectl describe` style.
    ///
    /// For humans; use `inspect` for the usual compact view.
    Describe {
        #[arg(required = true, add = ArgValueCandidates::new(super::complete::networks))]
        names: Vec<String>,
    },
    /// Remove a network.
    Rm {
        #[arg(add = ArgValueCandidates::new(super::complete::networks))]
        name: String,
    },
    /// Remove every network that nothing is attached to.
    ///
    /// Docker's `network prune`. A network with a container (running OR
    /// stopped) or a VM still attached is KEPT and the reason printed — the
    /// same "refuse while in use" rule `volume prune` follows, because a prune
    /// that silently detached live workloads would be worse than one that
    /// skips. Unlike `volume prune` this destroys no data: a removed network
    /// can be recreated.
    Prune {
        /// Skip the confirmation prompt (REQUIRED when stdin is not a terminal).
        #[arg(short = 'f', long)]
        force: bool,
    },
    /// Exit 0 if the network exists, 1 if not (prints nothing).
    Exists {
        #[arg(add = ArgValueCandidates::new(super::complete::networks))]
        name: String,
    },
    /// Re-apply a network's dataplane from its stored record (`podman network reload`).
    ///
    /// A rootless holder that respawned loses the ephemeral dataplane it held — an overlay's VXLAN FDB and WireGuard peers, or the bridge record the holder reads on every attach. This re-realizes them from the `NetworkStore` WITHOUT recreating the network, so the containers already attached keep their addresses. macvlan/ipvlan are never realized in the rootless model, so there is nothing to reload and this says so rather than faking it.
    Reload {
        #[arg(add = ArgValueCandidates::new(super::complete::networks))]
        name: String,
    },
    /// Apply the `kind: Network` documents of a manifest (idempotent by name).
    Apply {
        #[arg(value_hint = clap::ValueHint::FilePath, short = 'f', long = "file")]
        file: Option<PathBuf>,
    },
}

pub fn run(action: NetworkCmd) -> Result<()> {
    let store = NetworkStore::open(state_root())?;
    match action {
        NetworkCmd::Connect { network, container } => {
            let cstore = delonix_state::Store::open(super::util::state_root().join("containers"))?;
            super::container::cmd_network_connect(&cstore, &container, &network)
        }
        NetworkCmd::Disconnect { network, container } => {
            let cstore = delonix_state::Store::open(super::util::state_root().join("containers"))?;
            super::container::cmd_network_disconnect(&cstore, &container, &network)
        }
        NetworkCmd::Vlan {
            parent,
            id,
            rm,
            apply,
        } => super::vlan::run(&parent, id, rm, apply),
        NetworkCmd::Route {
            from,
            to,
            rm,
            output,
        } => match (from, to) {
            // No arguments: the listing. Routes were persisted and enumerable
            // (`infra::route_list`) since they gained a record, and nothing
            // surfaced them — an operator could open an exemption to the
            // isolation between networks and then had no way to see it.
            (None, None) => super::netroute::cmd_ls(output),
            // One of the two: name the form instead of guessing which end was
            // meant. A route is a PAIR — that is its whole identity.
            (Some(_), None) | (None, Some(_)) => Err(Error::Invalid(
                super::po::t("a route is a PAIR: give both `<FROM> <TO>`, or neither to list")
                    .into(),
            )),
            (Some(from), Some(to)) => {
                delonix_sdn::infra::network_route(&from, &to, !rm)?;
                println!(
                    "{}",
                    super::po::tf(
                        if rm {
                            "route closed: {from} -> {to}"
                        } else {
                            "route open: {from} -> {to}"
                        },
                        &[("from", &from), ("to", &to)],
                    )
                );
                Ok(())
            }
        },
        NetworkCmd::Diagnose { output } => cmd_diagnose(&store, output),
        NetworkCmd::Ls { output } => cmd_ls(&store, output),
        NetworkCmd::Node { action } => cmd_node(action),
        NetworkCmd::Ipam { action } => cmd_ipam(action),
        NetworkCmd::VipPool { action } => cmd_vip_pool(action),
        NetworkCmd::Create {
            name,
            driver,
            parent,
            subnet,
            gateway,
            vni,
            peers,
            wg_ip,
        } => {
            let net = create_network(
                &store, &name, &driver, parent, subnet, &gateway, vni, peers, wg_ip, None,
            )?;
            println!("{}", net.name);
            Ok(())
        }
        NetworkCmd::Inspect { name, output } => cmd_inspect(&store, &name, output),
        NetworkCmd::Describe { names } => cmd_describe(&store, &names),
        NetworkCmd::Rm { name } => cmd_rm(&store, &name),
        NetworkCmd::Prune { force } => cmd_prune(&store, force),
        NetworkCmd::Exists { name } => cmd_exists(&store, &name),
        NetworkCmd::Reload { name } => cmd_reload(&store, &name),
        NetworkCmd::Apply { file } => {
            let path = manifest::resolve_path(file)?;
            let docs = manifest::load(&path)?;
            apply(&docs)
        }
    }
}

/// Apply the `kind: Network` documents (called by `network apply` and by
/// `stack apply`, which already has the documents loaded beforehand).
/// Dry-run: the spec with every `#[serde(default)]` materialized.
pub fn spec_with_defaults(doc: &ManifestDoc) -> Result<serde_yaml::Value> {
    let spec: NetworkSpec = manifest::spec_of(doc)?;
    serde_yaml::to_value(spec).map_err(|e| delonix_model::Error::Invalid(format!("dry-run: {e}")))
}

/// Refuses the AWS-VPC vocabulary (`terraform-aws-modules/vpc` names) that this
/// engine does not implement, naming what it DOES have.
///
/// A plain "unknown field" warning is right for a typo and wrong for these:
/// somebody writing `singleNatGateway` has a working mental model, it just
/// does not map onto a single-node rootless SDN — there are no availability
/// zones to spread NAT gateways across, and one network is one flat bridge,
/// not a set of routed subnets. Failing closed keeps the promise this repo
/// makes everywhere else: an option that is accepted is an option that works.
fn reject_vpc_vocabulary(doc: &ManifestDoc) -> Result<()> {
    const NOT_HERE: &[(&str, &str)] = &[
        (
            "vpcCidr",
            "use `subnet: <any private CIDR>` (e.g. 172.20.0.0/24) — a network IS the address space here",
        ),
        (
            "cidr",
            "use `subnet: <any private CIDR>` (e.g. 172.20.0.0/24) — a network IS the address space here",
        ),
        (
            "publicSubnets",
            "not implemented: a network is one flat bridge, and its egress already \
             goes out through the node's NAT",
        ),
        (
            "privateSubnets",
            "not implemented: there is no per-subnet routing policy yet — use a \
             separate network plus `kind: NetworkPolicy` to control who reaches whom",
        ),
        (
            "singleNatGateway",
            "meaningless on a single node: there are no availability zones to place \
             NAT gateways in, and egress already shares one NAT",
        ),
    ];
    let serde_yaml::Value::Mapping(map) = &doc.spec else {
        return Ok(());
    };
    for (field, why) in NOT_HERE {
        if map.contains_key(serde_yaml::Value::String((*field).to_string())) {
            return Err(delonix_model::Error::Invalid(super::po::tf(
                "Network '{name}': `{field}` — {why}",
                &[("name", &doc.metadata.name), ("field", field), ("why", why)],
            )));
        }
    }
    Ok(())
}

pub fn apply(docs: &[ManifestDoc]) -> Result<()> {
    let store = NetworkStore::open(state_root())?;
    for doc in manifest::of_kind(docs, k::NETWORK) {
        let name = &doc.metadata.name;
        // Warn about typos BEFORE the early-continue (see container::apply): a
        // re-apply against an already existing network must also see the warning.
        // Before the generic warning: for these fields "unknown field, check
        // the spelling" is misleading — the spelling is right, the concept is
        // the one that does not exist here.
        reject_vpc_vocabulary(doc)?;
        let spec: NetworkSpec = manifest::spec_of(doc)?;
        if let Ok(existing) = store.get(name) {
            // "Ensure present" still means we do not renumber a live network —
            // but now that `subnet` is honoured, staying silent about a spec
            // that asks for a different one would be the same lie this change
            // exists to remove.
            if let Some(want) = spec.subnet.as_deref() {
                if want != existing.subnet {
                    eprintln!(
                        "{}",
                        super::po::tf(
                            "WARNING: network '{name}': the manifest asks for {want} but it \
                             exists as {have} — NOT renumbered (workloads are addressed on it). \
                             Remove and recreate it to change the subnet.",
                            &[("name", name), ("want", want), ("have", &existing.subnet)],
                        )
                    );
                }
            }
            // Same reason, one field over: a declared gateway is honoured at
            // CREATION and this path creates nothing. Silence here would make
            // editing `gateway` in a manifest a no-op reported as success — the
            // accept-and-drop this engine refuses to publish.
            let effective =
                effective_default_route(name).unwrap_or_else(|| existing.gateway.clone());
            let want = normalized_gateway(&spec.gateway, Some(&existing.subnet));
            let have = normalized_gateway(&effective, Some(&existing.subnet));
            if want != have {
                eprintln!(
                    "{}",
                    super::po::tf(
                        "WARNING: network '{name}': the manifest asks for gateway {want} but its \
                         workloads route via {have} — NOT changed (they are already attached). \
                         Remove and recreate it to change the gateway.",
                        &[
                            ("name", name),
                            ("want", want.as_deref().unwrap_or("<derived>")),
                            ("have", have.as_deref().unwrap_or("<derived>")),
                        ],
                    )
                );
            }
            println!(
                "network/{name}: {}",
                super::po::t("already exists, nothing to do")
            );
            continue;
        }
        create_network(
            &store,
            name,
            &spec.driver,
            spec.parent,
            spec.subnet,
            &spec.gateway,
            spec.vni,
            spec.peers,
            spec.wg_ip,
            spec.subnet6,
        )?;
        println!("network/{name}: {}", super::po::t("created"));
    }
    // The documents' own labels, for the path that does not stamp: `network
    // apply` outside a stack ensures the network and never reaches `stamp`,
    // so without this pass a label declared there was dropped. Additive — it
    // sets what is declared and removes nothing; removal is the plan's
    // (`converge`), which knows what was applied before.
    for doc in manifest::of_kind(docs, k::NETWORK) {
        let own = super::reconcile::user_labels_field(&doc.metadata.labels);
        let labels = super::reconcile::labels_delta(None, own.as_deref());
        if !labels.is_empty() && store.get(&doc.metadata.name).is_ok() {
            store.set_metadata(&doc.metadata.name, &labels, &[])?;
        }
    }
    Ok(())
}

/// `network ls -o json` row (ADR-0005): stable keys mirroring the table columns.
#[derive(serde::Serialize)]
struct NetworkLsRow {
    name: String,
    driver: String,
    bridge: String,
    subnet: String,
    /// Names of containers attached to this network (primary or extra) —
    /// `None` only when the container store itself could not be read, never
    /// a lying empty list in that case (see `containers_on_network`'s
    /// doc-comment: "no attached containers" and "could not tell" are not
    /// the same fact in a view an operator reads before an `network rm`).
    #[serde(skip_serializing_if = "Option::is_none")]
    used_by: Option<Vec<String>>,
}

/// One line of the report: a fact, its verdict, and what to do when it is bad.
#[derive(Serialize)]
struct Finding {
    check: &'static str,
    /// `ok` / `warn` / `down`. A string and not a bool because "the control
    /// plane is absent" and "no network is realized" are different answers, and
    /// a caller scripting this needs to tell them apart.
    status: &'static str,
    detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    fix: Option<String>,
}

/// `delonix network diagnose`.
///
/// The three questions, in the order a failure actually reaches the operator:
/// is the control plane answering, is every declared network realized, and does
/// the address registry still match the workloads.
fn cmd_diagnose(store: &NetworkStore, format: output::OutputFormat) -> Result<()> {
    let format = super::config::resolve_output(&super::util::state_root(), format);
    let mut f: Vec<Finding> = Vec::new();
    let st = infra::status();

    // 1. The control plane. `control_reachable` is a real connect, not a
    //    `path.exists()` — a socket FILE outlives the process that made it, and
    //    this engine has already paid for that mistake three times.
    let pin = st.holder_pid.is_some();
    f.push(match (pin, st.control_reachable) {
        (false, _) => Finding {
            check: "control plane",
            status: "down",
            detail: "no pin: the network namespace is not held by anything".into(),
            fix: Some("delonix net netns up".into()),
        },
        (true, false) => Finding {
            check: "control plane",
            status: "down",
            // The pin holding while the control plane is gone is the exact shape
            // the v0.42.0 split was built for: workloads keep their wires, but
            // nothing accepts attach/publish/DNS until the control plane is back.
            detail: format!(
                "pin {} alive, control socket NOT answering — running workloads keep \
                 their networking, but no new attach, publish or DNS will be served",
                st.holder_pid.unwrap_or(0)
            ),
            fix: Some("delonix net netns up".into()),
        },
        (true, true) => Finding {
            check: "control plane",
            status: "ok",
            detail: format!(
                "pin {}, control {}, slirp {}, refcount {}",
                st.holder_pid.unwrap_or(0),
                st.control_pid
                    .map(|p| p.to_string())
                    // A PRE-SPLIT holder serves the socket with no control
                    // pidfile at all, so «absent» here is not a fault.
                    .unwrap_or_else(|| "in the pin (pre-split)".into()),
                st.slirp_pid
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| "-".into()),
                st.refcount,
            ),
            fix: None,
        },
    });

    // 2. Declared vs REALIZED. The store is a declaration; `resolve_net` reads
    //    what the holder actually has. A network that only exists on paper
    //    answers `network ls` with a bridge and a subnet, and then refuses
    //    `container run --net <it>` with "does not exist".
    let nets = store.list().unwrap_or_default();
    let mut unrealized: Vec<String> = Vec::new();
    for n in &nets {
        if infra::resolve_net(&n.name).is_err() {
            unrealized.push(format!("{} ({})", n.name, n.driver));
        }
    }
    f.push(if nets.is_empty() {
        Finding {
            check: "networks",
            status: "ok",
            detail: "none declared".into(),
            fix: None,
        }
    } else if unrealized.is_empty() {
        Finding {
            check: "networks",
            status: "ok",
            detail: format!("{} declared, all realized", nets.len()),
            fix: None,
        }
    } else {
        Finding {
            check: "networks",
            status: "warn",
            detail: format!(
                "{} of {} declared but NOT realized here: {}",
                unrealized.len(),
                nets.len(),
                unrealized.join(", ")
            ),
            // Without a pin there is nothing to realize INTO, and saying
            // "recreate the network" then sends the operator down the wrong path.
            fix: Some(if pin {
                concat!(
                    "macvlan/ipvlan are never realized in rootless; for a bridge or ",
                    "overlay, `delonix network rm <name>` and declare it again",
                )
                .into()
            } else {
                "bring the infra up first: delonix net netns up".into()
            }),
        }
    });

    // 3. The address registry against its owners. A lease is held BEFORE the
    //    container has a record, so "no record" is not proof the lease is dead —
    //    which is precisely why this SHOWS and never reclaims.
    let leases = delonix_sdn::ipam::all_leases();
    let live: std::collections::HashSet<String> = super::util::open_stores()
        .ok()
        .and_then(|(_, s)| s.list().ok())
        .map(|cs| cs.into_iter().map(|c| c.id).collect())
        .unwrap_or_default();
    let ownerless = leases
        .iter()
        .filter(|(_, id, _)| !live.contains(id))
        .count();
    f.push(if leases.is_empty() {
        Finding {
            check: "address registry",
            status: "ok",
            detail: "no leases".into(),
            fix: None,
        }
    } else if ownerless == 0 {
        Finding {
            check: "address registry",
            status: "ok",
            detail: format!("{} leases, all owned", leases.len()),
            fix: None,
        }
    } else {
        Finding {
            check: "address registry",
            status: "warn",
            detail: format!(
                "{ownerless} of {} leases have no live container ({}%)",
                leases.len(),
                ownerless * 100 / leases.len().max(1),
            ),
            // The reaper (`network ipam prune`) exists and is safe to run — it
            // takes the allocator's lock and only reclaims a lease that stays
            // orphaned across a grace window, so it never hands a live
            // container's address to someone else. Naming the fix here, not
            // just leaving it visible, closes the leak this same finding used
            // to only describe.
            fix: Some(
                concat!(
                    "monotonic leak, not urgent: a /16 holds ~65k addresses. Run ",
                    "`delonix network ipam prune` to reclaim (or `--dry-run` to preview) — ",
                    "safe under load: it only takes a lease that stays orphaned across a ",
                    "grace window, the allocator's lock guards every write",
                )
                .into(),
            ),
        }
    });

    if format == output::OutputFormat::Json {
        return output::print_json(&f);
    }

    let mut t = output::Table::new(&["CHECK", "STATUS", "DETAIL"]);
    for x in &f {
        t.row(vec![
            x.check.to_string(),
            x.status.to_string(),
            x.detail.clone(),
        ]);
    }
    t.print();
    for x in f.iter().filter(|x| x.status != "ok") {
        if let Some(fix) = &x.fix {
            println!("  {}: {}", x.check, fix);
        }
    }
    // The host's static capabilities are the doctor's question, and naming it
    // beats repeating it: two commands checking `br_netfilter` are two answers
    // that start disagreeing.
    println!(
        "{}",
        super::po::t("host capabilities (br_netfilter, cgroup delegation): delonix system doctor")
    );
    Ok(())
}

fn cmd_ls(store: &NetworkStore, format: output::OutputFormat) -> Result<()> {
    let format = super::config::resolve_output(&super::util::state_root(), format);
    let nets = store.list()?;
    if format == output::OutputFormat::Json {
        let rows: Vec<NetworkLsRow> = nets
            .into_iter()
            .map(|n| {
                let used_by = network_user_names(&n.name);
                NetworkLsRow {
                    name: n.name,
                    driver: n.driver,
                    bridge: n.bridge,
                    subnet: n.subnet,
                    used_by,
                }
            })
            .collect();
        return output::print_json(&rows);
    }
    let mut t = output::Table::new(&["NAME", "DRIVER", "BRIDGE", "SUBNET", "USED BY"]);
    for n in nets {
        let used_by = match network_user_names(&n.name) {
            // The store could not be read — this is "I could not tell", never
            // the same cell as "-" (genuinely nobody uses it): the two answer
            // different questions, and collapsing them is exactly the
            // relato-desonesto class this repo's own doctrine rejects.
            None => "?".to_string(),
            Some(names) if names.is_empty() => "-".to_string(),
            Some(names) => names.join(", "),
        };
        t.row(vec![n.name, n.driver, n.bridge, n.subnet, used_by]);
    }
    t.print();
    Ok(())
}

/// The DECLARED gateway of a bridge network, validated against the prefix the
/// store actually decided — or `None` when the caller declared none.
///
/// Pure on purpose (it takes the resulting `Network`, it does not create one), so
/// the cases that matter are testable as data: an address outside the prefix, the
/// network address, the broadcast, and the one that reads as declared but is not
/// (`--gateway` repeating the derived value, which asks for nothing).
fn declared_gateway(gateway: &str, subnet: &str) -> Result<Option<String>> {
    // The SAME rule the plan uses to decide whether a gateway was declared — a
    // second copy of it is how `create` and `plan` would start disagreeing about
    // what counts as a declared gateway.
    let Some(g) = normalized_gateway(gateway, Some(subnet)) else {
        return Ok(None);
    };
    let cidr = delonix_sdn::Cidr::parse(subnet).ok_or_else(|| {
        delonix_model::Error::Invalid(super::po::tf(
            "cannot validate --gateway against subnet {subnet}",
            &[("subnet", subnet)],
        ))
    })?;
    NetworkStore::validate_gateway(&cidr, &g)?;
    Ok(Some(g))
}

#[allow(clippy::too_many_arguments)]
/// Create a network in BOTH coordinated stores (declarative registry + the
/// holder's physical plane, with the SAME prefix). It is `pub(crate)` so the kind
/// mode can create the cluster network — using only `infra::network_create` would
/// leave the `NetworkStore` without a record and `run --net <x>` would refuse with
/// "no such container: network <x>".
pub(crate) fn create_network(
    store: &NetworkStore,
    name: &str,
    driver: &str,
    parent: Option<String>,
    subnet: Option<String>,
    gateway: &str,
    vni: Option<u32>,
    peers: Vec<String>,
    wg_ip: Option<String>,
    subnet6: Option<String>,
) -> Result<Network> {
    if subnet6.is_some() && !matches!(driver, "bridge" | "overlay") {
        return Err(delonix_model::Error::Invalid(super::po::tf(
            "subnet6 applies to bridge and overlay networks; a {driver} network's IPv6 is its LAN's",
            &[("driver", driver)],
        )));
    }
    match driver {
        "bridge" => {
            // An explicit subnet is HONOURED (or refused, naming what is
            // supported). Until this was wired, both `--subnet` and the
            // manifest's `spec.subnet` were accepted and dropped on the floor
            // for the only driver rootless actually realizes — the caller got
            // an octet derived from the network's name hash and was told
            // nothing. `create_with_base` had existed for this the whole time,
            // with a doc-comment saying so and zero callers.
            // The two writes, their order and the rollback live in
            // `delonix_sdn::netops::create_bridge`, shared with the node API.
            //
            // A DECLARED gateway is validated against the prefix, and never in
            // silence. It does not change who owns the bridge (the holder keeps
            // forwarding and masquerading); it changes the DEFAULT ROUTE this
            // network's containers receive, which then points at a border
            // appliance inside it. Decided once, for a network with and without
            // an explicit subnet: a `--gateway` with no `--subnet` used to reach
            // the record unvalidated, and the first `attach` died on an
            // `ip route add default via` to an address outside the network.
            let net = delonix_sdn::netops::create_bridge_with_subnet6(
                store,
                name,
                subnet.as_deref(),
                subnet6.as_deref(),
                |net| {
                    let declared =
                        declared_gateway(gateway, &net.subnet).map_err(delonix_sdn::Error::from)?;
                    if let Some(gw) = &declared {
                        super::output::warn(&super::po::tf(
                            "network '{name}': the default route of its workloads will point at \
                         {gw}, not at the engine ({have}). Nothing answers there until a \
                         workload on this network does — until then they have no way out.",
                            &[("name", name), ("gw", gw), ("have", &net.gateway)],
                        ));
                    }
                    Ok(declared)
                },
            )?;
            if delonix_sdn::infra::ipv6_enabled()
                && delonix_sdn::infra::network_has_ipv6(name) == Some(false)
            {
                super::output::warn(&super::po::tf(
                    "network '{name}' is IPv4-only: its IPv6 prefix would be the same as another network's (the IPv6 address is derived from the 2nd IPv4 octet). Pick a subnet with a different 2nd octet to have IPv6 on it",
                    &[("name", name)],
                ));
            }
            Ok(net)
        }
        "macvlan" | "ipvlan" => {
            let parent = parent.ok_or_else(|| {
                delonix_model::Error::Invalid(super::po::tf(
                    "--parent is required for driver {driver}",
                    &[("driver", driver)],
                ))
            })?;
            let subnet = subnet.ok_or_else(|| {
                delonix_model::Error::Invalid(super::po::tf(
                    "--subnet is required for driver {driver}",
                    &[("driver", driver)],
                ))
            })?;
            let net = store.create_lan(name, driver, &parent, &subnet, gateway)?;
            // HONESTY (not a silent no-op): macvlan/ipvlan put the container
            // DIRECTLY on the physical LAN of `parent` — that requires creating the
            // sub-interface in the host init-netns with CAP_NET_ADMIN, a privilege
            // that a rootless session (this engine's default model) does not have.
            // The declarative record is saved (intent preserved for a privileged
            // host), but the physical plane is NOT realized — say it loudly.
            eprintln!(
                "{}",
                super::po::tf(
                    "warning: network '{name}' (driver {driver}) registered but NOT realized — \
                     condition Realized=False reason=DriverNotImplemented. macvlan/ipvlan \
                     need privilege in the host's init-netns (CAP_NET_ADMIN), which the \
                     rootless model does not have; containers will NOT be able to attach to it. \
                     For rootless multi-node networking use driver 'overlay'.",
                    &[("name", name), ("driver", driver)],
                )
            );
            Ok(net)
        }
        "overlay" => {
            let vni = vni.ok_or_else(|| {
                delonix_model::Error::Invalid(
                    super::po::t("--vni is required for driver overlay").into(),
                )
            })?;
            let mut net =
                store.create_overlay(name, vni, &peers, wg_ip.as_deref(), subnet.as_deref())?;
            // Its IPv6 `/64`, recorded before the uplink exists (ADR-0112).
            match store.assign_subnet6(name, subnet6.as_deref()) {
                Ok(p) => net.subnet6 = Some(p),
                Err(e) => {
                    let _ = store.remove(name);
                    return Err(e.into());
                }
            }
            // Rootless physical plane (holder netns): bridge + VXLAN uplink + WG (if
            // encrypted). Unlike macvlan/ipvlan, the overlay IS realizable without
            // host privilege — it lives entirely in the holder netns.
            // Same treatment as `bridge` above, and for the same reason — NOT the
            // macvlan/ipvlan one. Those are warned-about because rootless genuinely
            // cannot realize them, so the record preserves intent for a privileged
            // host. The overlay CAN be realized here, so a record without an uplink
            // is the orphan the bridge arm exists to prevent: `network ls` shows it,
            // nothing attaches, and the retry hits `already exists` (exit 5).
            //
            // The message this replaces promised "reconciles on the next 'network
            // create'" and that promise was false — `create_overlay` is not
            // idempotent, so the second create conflicts instead of reconciling.
            // Measured: `--wg-ip` with no `wg` on the host exited 0 and printed the
            // network name, leaving a Realized=False record no command could fix.
            if let Err(e) = realize_overlay(&net) {
                let _ = store.remove(name);
                return Err(e);
            }
            Ok(net)
        }
        other => Err(delonix_model::Error::Invalid(super::po::tf(
            "unknown driver: '{other}' (use bridge|macvlan|ipvlan|overlay)",
            &[("other", other)],
        ))),
    }
}

/// **Realizes the physical plane of an overlay network** in the rootless holder
/// netns:
/// (1) holder bridge aligned to the prefix the `NetworkStore` decided;
/// (2) VXLAN uplink (`dlxvx<vni>`) mastering that bridge + FDB of the peers;
/// (3) WireGuard, IF the overlay is encrypted (`wg_ip` present) — encrypts the
///     VXLAN transport between nodes (the FDB then points to the `wg_ip` instead of
///     the `node_ip`).
///
/// Mirrors `delonix_sdn::Net::ensure_vxlan`/`ensure_overlay_wg` (the old
/// root/host-netns path), but driven through the holder's control socket — the only
/// one with CAP_NET_ADMIN in the infra netns. Idempotent. Requires the holder up
/// (`ensure_up`). It only makes sense to call when `net.driver == "overlay"`.
fn realize_overlay(net: &Network) -> Result<()> {
    const WG_PORT: u16 = 51820;
    let Some(vni) = net.vni else { return Ok(()) };
    let Some(dev) = net.vxlan_dev() else {
        return Ok(());
    };
    // ENCRYPTED overlay (this node's wg_ip present) REQUIRES `wg` on the host. Fail
    // BEFORE bringing up the VXLAN: otherwise the FDB would point to the peers'
    // wg_ip (only reachable through the tunnel) with no tunnel coming up → uplink
    // silently blackholed. An actionable error instead of an overlay that pretends
    // to be up.
    let encrypted = net.wg_ip.is_some();
    if encrypted && !delonix_sdn::wg::available() {
        return Err(delonix_model::Error::Invalid(
            super::po::t(
                "encrypted overlay (wg_ip) but 'wg' is unavailable on the host — install \
                 wireguard-tools + the kernel module, or remove wg_ip for plain (unencrypted) \
                 VXLAN transport",
            )
            .into(),
        ));
    }
    // Parse the peers ONCE (reused in the FDB and in the WG loop).
    let parsed: Vec<(String, Option<(String, String)>)> = net
        .peers
        .iter()
        .map(|p| delonix_sdn::parse_overlay_peer(p))
        .collect();
    // Holder up (without incrementing the ref-count — the uplink is persistent
    // infra, not a workload; it dies with `network rm` → `netdel`, not with a
    // release).
    infra::ensure_up()?;
    // The bridge/gateway come from the physical plane aligned to the NetworkStore
    // prefix.
    infra::network_create_with(&net.name, &net.prefix)?;
    let plan = infra::resolve_net(&net.name)?;
    let bridge = plan.bridge.clone();
    // FDB: `wg_ip` of each peer if encrypted, otherwise the plain `node_ip`.
    let dsts: Vec<String> = parsed.iter().map(peer_fdb_dst).collect();
    infra::set_vxlan(&dev, vni, &bridge, &plan.bridge_addr, &dsts)?;
    // WireGuard only in the ENCRYPTED overlay (availability was already ensured
    // above).
    if let Some(my_wg_ip) = net.wg_ip.as_deref() {
        let key = delonix_sdn::wg::ensure_node_key()?;
        let iface = wg_iface_name(vni);
        infra::set_wg_iface(&iface, &key.private, WG_PORT, &format!("{my_wg_ip}/24"))?;
        for (node_ip, wg) in &parsed {
            if let Some((pubkey, wgip)) = wg {
                infra::set_wg_peer(
                    &iface,
                    pubkey,
                    &format!("{node_ip}:{WG_PORT}"),
                    &[format!("{wgip}/32")],
                )?;
            }
        }
        // Forward this node's WireGuard port INTO the holder, so the peer can
        // reach our endpoint. The WG/VXLAN live in the rootless holder behind
        // slirp4netns; without this the overlay realizes but never forwards
        // (measured 100% loss between two real nodes — nothing answered on
        // 51820). Idempotent + node-wide (one WG iface per node). ADR-0084.
        infra::set_overlay_wg_hostfwd()?;
    }
    Ok(())
}

/// `network reload` — re-realizes a network's dataplane from its stored record,
/// WITHOUT recreating the network (the attached workloads keep their addresses).
///
/// This is the recovery path a respawned holder needs: `realize_overlay` already
/// re-seeds an overlay's VXLAN FDB and WireGuard peers (it is idempotent, and its
/// own doc-comment names the holder-respawn case), and `infra::network_create_with`
/// re-aligns the bridge record the holder reads on every attach. macvlan/ipvlan
/// are never realized in the rootless model, so there is no dataplane to reload —
/// said out loud instead of a success that did nothing.
fn cmd_reload(store: &NetworkStore, name: &str) -> Result<()> {
    let net = store.get(name)?;
    match net.driver.as_str() {
        "overlay" => {
            realize_overlay(&net)?;
            println!(
                "network/{name}: {}",
                super::po::t("overlay dataplane re-applied (bridge, VXLAN FDB, WireGuard)")
            );
        }
        "bridge" => {
            infra::network_create_with(&net.name, &net.prefix)?;
            println!(
                "network/{name}: {}",
                super::po::t("bridge record re-aligned in the holder")
            );
        }
        other => {
            return Err(Error::Invalid(super::po::tf(
                "network '{name}' (driver {driver}) is not realized in the rootless model, so there \
                 is no dataplane to reload — macvlan/ipvlan need CAP_NET_ADMIN in the host init-netns",
                &[("name", name), ("driver", other)],
            )));
        }
    }
    Ok(())
}

/// The machine view of a network (`inspect -o json`).
///
/// `Network` is not `Serialize` — its record is `key=value` lines with several
/// writers — so this is a dedicated view struct, which is just as well: it makes
/// the published contract explicit instead of leaking whatever the on-disk shape
/// happens to be today. `cli-stability.md` already promised this output as
/// stable; only `container inspect` was actually emitting it.
#[derive(serde::Serialize)]
struct NetworkInspect<'a> {
    name: &'a str,
    driver: &'a str,
    bridge: &'a str,
    subnet: &'a str,
    gateway: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    vni: Option<u32>,
    peers: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    subnet6: Option<&'a str>,
}

/// The default route actually in force on a network — the holder's registry, which
/// is the authority, and not the `NetworkStore`, which only ever DERIVES it.
///
/// The same rule the bridge name already lives by: the physical plane decides and
/// the registry reports. Without this, `network inspect` printed the derived
/// address while every workload on the network routed via the declared one — the
/// same class of lie as a CLI naming a bridge device that does not exist on the
/// host, or `ingress ls` saying `allow` about a blocked port.
///
/// `None` when the network has no record here (nothing was ever realized): the
/// store's derived value is then all there is, and it is the honest answer.
fn effective_default_route(name: &str) -> Option<String> {
    infra::resolve_net(name).ok().map(|p| p.default_route)
}

fn cmd_inspect(
    store: &NetworkStore,
    name: &str,
    format: super::output::OutputFormat,
) -> Result<()> {
    let format = super::config::resolve_output(&super::util::state_root(), format);
    let n = store.get(name)?;
    let gw = effective_default_route(&n.name).unwrap_or_else(|| n.gateway.clone());
    if format == super::output::OutputFormat::Json {
        return super::output::print_json(&[NetworkInspect {
            name: &n.name,
            driver: &n.driver,
            bridge: &n.bridge,
            subnet: &n.subnet,
            gateway: &gw,
            parent: n.parent.as_deref(),
            vni: n.vni,
            peers: &n.peers,
            subnet6: n.subnet6.as_deref(),
        }]);
    }
    println!("{}:     {}", super::po::t("name"), n.name);
    println!("driver:   {}", n.driver);
    println!("bridge:   {}", n.bridge);
    println!("subnet:   {}", n.subnet);
    println!("gateway:  {gw}");
    if let Some(p) = &n.parent {
        println!("parent:   {p}");
    }
    if let Some(vni) = n.vni {
        println!("vni:      {vni}");
    }
    if !n.peers.is_empty() {
        println!("peers:    {}", n.peers.join(", "));
    }
    Ok(())
}

/// `network describe` — readable detail in `kubectl describe` style.
/// Complements `inspect` (the usual compact view, stable for scripts).
fn cmd_describe(store: &NetworkStore, names: &[String]) -> Result<()> {
    for (i, name) in names.iter().enumerate() {
        let n = store.get(name)?;
        if i > 0 {
            println!();
        }
        describe_one(&n);
    }
    Ok(())
}

/// Containers attached to this network, read from the `Store` — `network` (the
/// primary network of `run --net`) or `extra_networks` (those attached later).
///
/// Best-effort on purpose: an error opening/reading the store yields `None` —
/// the ONE filter both [`attached_containers`] (the detailed `describe` form)
/// and [`network_user_names`] (the bare-names `ls` form) share, so the two
/// views can never disagree about who counts as "attached".
fn containers_on_network(net: &str) -> Option<Vec<delonix_compute::Container>> {
    let store = delonix_state::Store::open(state_root().join("containers")).ok()?;
    let cs = store.list().ok()?;
    Some(
        cs.into_iter()
            .filter(|c| {
                c.network.as_deref() == Some(net)
                    || c.extra_networks.iter().any(|e| e.network == net)
            })
            .collect(),
    )
}

/// Containers attached to this network, formatted for `describe`
/// (`name (short-id) ip`).
///
/// Best-effort on purpose: `describe` omits the section instead of asserting
/// "<none>". The distinction matters — "there are no attached containers" and
/// "I couldn't tell" are not the same thing in a view used to decide whether a
/// network can be removed.
fn attached_containers(net: &str) -> Option<Vec<String>> {
    Some(
        containers_on_network(net)?
            .iter()
            .map(|c| {
                // The IP on the network in question, be it the primary or an extra.
                let ip = if c.network.as_deref() == Some(net) {
                    c.ip.clone()
                } else {
                    c.extra_networks
                        .iter()
                        .find(|e| e.network == net)
                        .map(|e| e.ip.clone())
                };
                format!(
                    "{} ({}) {}",
                    c.name,
                    super::container::short_id(&c.id),
                    ip.unwrap_or_else(|| "<no ip>".into())
                )
            })
            .collect(),
    )
}

/// Bare container names attached to this network — the compact form `ls`'s
/// `USED BY` column needs (the detailed `name (id) ip` form of
/// [`attached_containers`] would not fit a table cell alongside four other
/// columns).
fn network_user_names(net: &str) -> Option<Vec<String>> {
    Some(
        containers_on_network(net)?
            .iter()
            .map(|c| c.name.clone())
            .collect(),
    )
}

fn describe_one(n: &Network) {
    let mut d = output::Describe::new();
    d.field("Name", &n.name);
    d.field("Driver", &n.driver);
    d.field(
        "Bridge",
        if n.bridge.is_empty() {
            "<none>"
        } else {
            &n.bridge
        },
    );
    d.field("Subnet", &n.subnet);
    // The one in FORCE (see `effective_default_route`), not the one the store
    // derives — on a network with a declared gateway they are different addresses
    // and this is the field people read to decide where the traffic goes.
    let gw = effective_default_route(&n.name).unwrap_or_else(|| n.gateway.clone());
    d.field(k::GATEWAY, if gw.is_empty() { "<none>" } else { &gw });
    d.field("Prefix", &n.prefix);
    // The recorded IPv6 `/64` (ADR-0112 step 2): new workloads take their
    // address in it (step 3).
    d.field_opt("Subnet6", n.subnet6.as_deref());
    // Said, not inferred: a network without its own `/64` whose derived one is
    // another network's is IPv4-only (`v6_allowed_in`), and that is invisible
    // from the subnet alone.
    match delonix_sdn::infra::network_has_ipv6(&n.name) {
        Some(true) => {
            d.field("IPv6", "on");
        }
        Some(false) => {
            d.field(
                "IPv6",
                super::po::t(
                    "off (its IPv6 prefix belongs to another network, or IPv6 is off on the node)",
                ),
            );
        }
        None => {}
    }
    // Only on the physical-LAN drivers (macvlan/ipvlan).
    d.field_opt("Parent", n.parent.as_deref());
    // Only on the overlay driver.
    d.field_opt("VNI", n.vni.map(|v| v.to_string()));
    d.field_opt("WireGuard IP", n.wg_ip.as_deref());
    if !n.peers.is_empty() {
        d.list("Peers", &n.peers);
    }
    // The same block `container describe` prints: without it a label on this
    // record — the stack that owns it included — was visible nowhere.
    if n.labels.is_empty() {
        d.field("Labels", "<none>");
    } else {
        d.section("Labels");
        for (k, v) in &n.labels {
            d.item(format!("{k}={v}"));
        }
    }
    match attached_containers(&n.name) {
        Some(cs) => {
            d.list("Containers", &cs);
        }
        None => {
            d.field(
                "Containers",
                super::po::t("<unknown> (could not read the container store)"),
            );
        }
    }
    d.print();
}

/// `network rm`: refuses while anything is still attached, then removes.
///
/// **It removed a network out from under its containers.** Measured on v4.4.0+68:
/// `network rm` of a network with a running container answered `rc=0`, the bridge
/// went, and the container stayed "Up" with an address on a bridge that no longer
/// existed — and `network create` of the same name then handed that /16 out again.
/// Docker refuses this (`has active endpoints`); so does this, and it says what is
/// attached so the operator does not have to go and find it.
///
/// `stack --replace`/`destroy` go through [`remove_for_replace`] instead: there the
/// removal is explicit and the manifest owns what was attached.
pub(crate) fn cmd_rm(store: &NetworkStore, name: &str) -> Result<()> {
    if let Ok(net) = store.get(name) {
        let attached = network_dependents(name, &net.subnet)?;
        if !attached.is_empty() {
            return Err(Error::coded(
                5307,
                Error::Conflict(super::po::tf(
                    "network '{name}' is in use by {what} — remove or disconnect them first",
                    &[("name", name), ("what", &attached.join(", "))],
                )),
            ));
        }
    }
    remove_unchecked(store, name)
}

/// Everything recorded as attached to network `name`, as `container <name>` /
/// `vm <name>` labels.
///
/// **Fails closed.** A container or VM store that cannot be read is an error, not
/// an empty list: "I could not tell" must not turn into "nothing is attached" on
/// the one path that deletes the bridge.
fn network_dependents(name: &str, subnet: &str) -> Result<Vec<String>> {
    let root = state_root();
    let containers = delonix_state::Store::open(root.join("containers"))?.list()?;
    let vms: Vec<(String, String)> = delonix_vm::list(&root)?
        .into_iter()
        .map(|v| (v.name, v.network))
        .collect();
    Ok(delonix_sdn::netops::dependents_of(
        name,
        subnet,
        &containers,
        &vms,
    ))
}

fn remove_unchecked(store: &NetworkStore, name: &str) -> Result<()> {
    delonix_sdn::netops::remove(store, name)?;
    println!("{name}");
    Ok(())
}

/// `network prune`: remove every network nothing is attached to.
///
/// Mirrors `volume prune`'s shape — classify, keep the in-use ones out loud,
/// then confirm before sweeping. A network is KEPT (never force-removed) while
/// a container or a VM is still on it, using the SAME [`network_dependents`]
/// check `network rm` refuses on; that check fails closed, so an unreadable
/// container/VM store aborts the whole prune rather than sweeping a network
/// whose users it could not see. No data is destroyed here (unlike `volume
/// prune`), so the confirmation only guards against removing a network an
/// operator still wants — a recreatable change.
fn cmd_prune(store: &NetworkStore, force: bool) -> Result<()> {
    let nets = store.list()?;
    let mut take: Vec<String> = Vec::new();
    for n in &nets {
        let attached = network_dependents(&n.name, &n.subnet)?;
        if attached.is_empty() {
            take.push(n.name.clone());
        } else {
            println!(
                "{}",
                super::po::tf(
                    "kept {name}: in use by {what}",
                    &[("name", &n.name), ("what", &attached.join(", "))],
                )
            );
        }
    }
    if take.is_empty() {
        println!("{}", super::po::t("no unused network to remove"));
        return Ok(());
    }
    if !super::prune::confirm(
        force,
        super::po::t(
            "`network prune` removes every network nothing is attached to — pass --force to \
             confirm when not on a terminal",
        ),
        Some(super::prune::listed(
            &super::prune::by_count(
                take.len(),
                super::po::t("1 network will be removed:"),
                super::po::tf(
                    "{n} networks will be removed:",
                    &[("n", &take.len().to_string())],
                ),
            ),
            &take,
        )),
        super::po::t("Continue? [y/N]"),
    )? {
        return Ok(());
    }
    for name in &take {
        remove_unchecked(store, name)?;
    }
    let mut tally = super::output::Tally::done();
    tally.add(super::po::t("networks"), take.len() as u64);
    super::prune::print_freed(&tally, None);
    Ok(())
}

/// `network exists` — Podman's quiet existence probe: nothing on stdout, exit 0
/// when the network is there and exit 1 when it is not.
///
/// It goes through the SAME `NetworkStore::get` that `rm`/`inspect` use, so
/// "exists" means exactly what those two mean by it. The exit is 1 (not the 4
/// a bare `NotFound` would map to) and silent on purpose: Podman's `exists` is
/// a plain yes/no in `$?`, with no message on either path — returning the
/// error variant would both print a line and classify it as `NOT_FOUND`.
fn cmd_exists(store: &NetworkStore, name: &str) -> Result<()> {
    if store.get(name).is_err() {
        std::process::exit(1);
    }
    Ok(())
}

/// Subcommands of `network ipam` — the `id -> ip` lease registry.
#[derive(clap::Subcommand)]
pub enum IpamCmd {
    /// List every lease this node holds, with its owner (or `<orphaned>`).
    ///
    /// Read-only — same guarantee as `network diagnose`'s address-registry
    /// check: no lock taken, nothing reclaimed. `network ipam prune` is the
    /// only command that reclaims.
    Ls {
        /// Only leases whose prefix belongs to this network (by name).
        #[arg(add = ArgValueCandidates::new(super::complete::networks))]
        network: Option<String>,
        /// Output format: `table` (default) or `json` (ADR-0005).
        #[arg(short = 'o', long = "output", value_enum, default_value_t)]
        output: output::OutputFormat,
    },
    /// Reclaim leases with no live container.
    ///
    /// The fix `network diagnose`'s address-registry finding points at. Safe
    /// under load, same shape as `system prune`: a lease first seen orphaned
    /// is only a CANDIDATE, and is reclaimed on a LATER run that still finds
    /// it orphaned past the grace window — never on the pass that first
    /// notices it, so a container mid-creation never loses the address it
    /// just allocated. Runs under the allocator's own lock.
    Prune {
        /// Preview what would be reclaimed, without touching the registry.
        #[arg(long)]
        dry_run: bool,
    },
}

/// Subcommands of `network vip-pool`.
#[derive(clap::Subcommand)]
pub enum VipPoolCmd {
    /// Set the node's VIP pool (replaces the previous one).
    ///
    /// One or more comma-separated prefixes, e.g. `10.90.0.0/16`. Refused
    /// when a prefix is not private IPv4 between /16 and /29, when two of them
    /// overlap, or when one overlaps an address range this node uses — the
    /// refusal names the source.
    Set {
        /// One prefix, or several separated by commas.
        cidrs: String,
    },
    /// Remove the node's VIP pool.
    ///
    /// Services that already hold a VIP keep it; a new `type: VirtualIP` is
    /// refused until a pool is set again.
    Clear,
    /// Print the pool in force and where it comes from.
    ///
    /// `DELONIX_SERVICE_VIP_CIDR` overrides the node's file for one process.
    Show {
        /// Output format: `table` (default) or `json` (ADR-0005).
        #[arg(short = 'o', long = "output", value_enum, default_value_t)]
        output: output::OutputFormat,
    },
}

/// `network vip-pool set|clear|show`.
fn cmd_vip_pool(action: VipPoolCmd) -> Result<()> {
    use delonix_sdn::service_lb as lb;
    match action {
        VipPoolCmd::Set { cidrs } => {
            let pools = lb::parse_pool_list(&cidrs).map_err(delonix_sdn::Error::VipPoolInvalid)?;
            if pools.is_empty() {
                return Err(delonix_sdn::Error::VipPoolInvalid(
                    "no prefix given; use `network vip-pool clear` to remove the pool".into(),
                )
                .into());
            }
            lb::check_pools_against(&pools, &lb::collect_sources())?;
            lb::write_pool_file(&pools)?;
            // The guard in the holder reads the file: let it reject the new pool
            // now instead of on its next round.
            let _ = lb::sync();
            println!(
                "{}",
                super::po::tf(
                    "VIP pool set: {pools}",
                    &[(
                        "pools",
                        &pools
                            .iter()
                            .map(|c| c.to_string_cidr())
                            .collect::<Vec<_>>()
                            .join(", "),
                    )],
                )
            );
            Ok(())
        }
        VipPoolCmd::Clear => {
            lb::clear_pool_file()?;
            let _ = lb::sync();
            println!("{}", super::po::t("VIP pool cleared"));
            Ok(())
        }
        VipPoolCmd::Show { output } => {
            let (pools, source) = lb::configured_pools()?;
            let cidrs: Vec<String> = pools.iter().map(|c| c.to_string_cidr()).collect();
            let source = match source {
                lb::PoolSource::Env => lb::VIP_POOL_ENV.to_string(),
                lb::PoolSource::File => lb::pool_file().display().to_string(),
                lb::PoolSource::None => "none".to_string(),
            };
            if output == output::OutputFormat::Json {
                println!(
                    "{}",
                    serde_json::json!({ "pools": cidrs, "source": source })
                );
                return Ok(());
            }
            if cidrs.is_empty() {
                println!(
                    "{}",
                    super::po::t("no VIP pool configured — set one with `delonix network vip-pool set <cidr>`")
                );
            } else {
                println!("{}", cidrs.join(", "));
                println!(
                    "{}",
                    super::po::tf("source: {source}", &[("source", &source)])
                );
            }
            Ok(())
        }
    }
}

/// `network ipam ls`/`network ipam prune`.
fn cmd_ipam(action: IpamCmd) -> Result<()> {
    match action {
        IpamCmd::Ls { network, output } => cmd_ipam_ls(network, output),
        IpamCmd::Prune { dry_run } => cmd_ipam_prune(dry_run),
    }
}

/// Lease owners (`id -> label`) — the one set `ls`/`prune`/`system prune`
/// share (`prune::lease_owners`), so the listing and the reaper never disagree.
fn live_lease_owners() -> Result<std::collections::HashMap<String, String>> {
    let (_, store) = super::util::open_stores()?;
    super::prune::lease_owners(&store)
}

/// Resolves a network NAME to the `/16` prefix its leases are filed under
/// (`ipam::registry_key`) — the same key `all_leases` returns, so filtering
/// by name and by prefix never disagree.
fn ipam_prefix_of_network(store: &NetworkStore, network: &str) -> Result<String> {
    let n = store.get(network)?;
    Ok(delonix_sdn::ipam::registry_key(&n.prefix))
}

fn cmd_ipam_ls(network: Option<String>, output: output::OutputFormat) -> Result<()> {
    let owners = live_lease_owners()?;
    let filter_prefix = match &network {
        None => None,
        Some(name) => {
            let store = NetworkStore::open(state_root())?;
            Some(ipam_prefix_of_network(&store, name)?)
        }
    };
    let leases: Vec<_> = delonix_sdn::ipam::all_leases()
        .into_iter()
        .filter(|(prefix, _, _)| filter_prefix.as_deref().is_none_or(|p| p == prefix))
        .collect();

    #[derive(serde::Serialize)]
    struct Row {
        prefix: String,
        id: String,
        ip: String,
        owner: String,
    }
    let rows: Vec<Row> = leases
        .into_iter()
        .map(|(prefix, id, ip)| {
            let owner = owners
                .get(&id)
                .cloned()
                .unwrap_or_else(|| "<orphaned>".to_string());
            Row {
                prefix,
                id,
                ip,
                owner,
            }
        })
        .collect();

    if output == output::OutputFormat::Json {
        return output::print_json(&rows);
    }
    let mut t = output::Table::new(&["PREFIX", "ID", "IP", "OWNER"]);
    for r in &rows {
        t.row(vec![
            r.prefix.clone(),
            super::container::short_id(&r.id).to_string(),
            r.ip.clone(),
            r.owner.clone(),
        ]);
    }
    t.print();
    Ok(())
}

fn cmd_ipam_prune(dry_run: bool) -> Result<()> {
    let live: std::collections::HashSet<String> = live_lease_owners()?.into_keys().collect();
    if dry_run {
        let candidates: Vec<_> = delonix_sdn::ipam::all_leases()
            .into_iter()
            .filter(|(_, id, _)| !live.contains(id))
            .collect();
        if candidates.is_empty() {
            println!(
                "{}",
                super::po::t("no orphaned leases (or none past the grace window yet)")
            );
            return Ok(());
        }
        println!(
            "{}",
            super::po::tf(
                "{n} lease(s) would be considered for reclaim on a later run (a fresh \
                 sighting always waits out the grace window first):",
                &[("n", &candidates.len().to_string())],
            )
        );
        for (prefix, id, ip) in &candidates {
            println!("  {prefix}/{} {ip}", super::container::short_id(id));
        }
        return Ok(());
    }
    let freed = delonix_sdn::ipam::reap_orphan_leases(&live);
    println!(
        "{}",
        super::po::tf(
            "reclaimed {n} orphaned lease(s)",
            &[("n", &freed.to_string())],
        )
    );
    Ok(())
}

/// Subcommands of `network node` — the WireGuard identity of the local node.
#[derive(clap::Subcommand)]
pub enum NodeCmd {
    /// Generate the node key and print the public one. Idempotent.
    ///
    /// Generated only if it does not exist yet, and printed with the context
    /// of what to do with it.
    Init,
    /// Print only the public key (for composing in scripts).
    Key,
}

/// `network node` — `ensure_node_key` is idempotent: generates on the first time,
/// then reads the one that already exists.
fn cmd_node(action: NodeCmd) -> Result<()> {
    let key = delonix_sdn::wg::ensure_node_key()?;
    match action {
        NodeCmd::Init => {
            println!(
                "{}",
                super::po::t("node initialized — public key (hand it to the overlay peers):")
            );
            println!("  {}", key.public);
            println!(
                "{}",
                super::po::t("private key protected 0600 at <root>/wg/node.key")
            );
        }
        // Just the key, no noise: this usually goes into another command.
        NodeCmd::Key => println!("{}", key.public),
    }
    Ok(())
}

/// Makes sure the network a Kubernetes cluster's NODES sit on exists, never on
/// the cluster's own `ranges` (`(label, cidr)`: its pod and service CIDRs).
/// Returns whether it was created now. See `netops::ensure_node_network`; an
/// existing one that overlaps is refused here with DX-1704.
pub(crate) fn ensure_cluster_node_network(
    store: &NetworkStore,
    name: &str,
    ranges: &[(&str, &str)],
) -> Result<bool> {
    match delonix_sdn::netops::ensure_node_network(store, name, ranges)? {
        delonix_sdn::netops::NodeNetwork::Created(_) => Ok(true),
        delonix_sdn::netops::NodeNetwork::Existing(_) => Ok(false),
        delonix_sdn::netops::NodeNetwork::Overlaps {
            subnet,
            label,
            range,
        } => Err(Error::coded(
            1704,
            Error::Invalid(super::po::tf(
                "network '{net}' ({subnet}), where the cluster's nodes would sit, overlaps \
                 the cluster's {label} {range}. Inside each node that range is routed to the \
                 pods, so the API answers from inside the node and hangs from the host. \
                 Nothing was created; remove the network (`delonix network rm {net}`) and \
                 retry, or choose another {label}",
                &[
                    ("net", name),
                    ("subnet", &subnet),
                    ("label", &label),
                    ("range", &range),
                ],
            )),
        )),
    }
}

#[cfg(test)]
mod dependents_tests {
    use delonix_compute::{Container, ExtraNet};
    use delonix_sdn::netops::dependents_of;

    fn c(name: &str) -> Container {
        Container::new(
            format!("id-{name}"),
            name.into(),
            "img".into(),
            vec!["sh".into()],
            "64M".into(),
        )
    }

    /// Every way a workload is attached counts: primary network, extra network,
    /// pod member (by the pod's address) and VM. The one that is on ANOTHER
    /// network, and the pod member whose pod is elsewhere, do not.
    #[test]
    fn a_network_in_use_names_everything_attached_to_it() {
        let mut primary = c("web");
        primary.network = Some("blue".into());
        let mut extra = c("db");
        extra.network = Some("red".into());
        extra.extra_networks.push(ExtraNet {
            network: "blue".into(),
            ip: "10.250.3.4".into(),
            idx: 1,
        });
        let mut member = c("pod-a-c0");
        member.pod = Some("pod-a".into());
        member
            .labels
            .insert(super::super::pod::POD_IP_LABEL.into(), "10.250.9.9".into());
        let mut elsewhere = c("pod-b-c0");
        elsewhere.pod = Some("pod-b".into());
        elsewhere
            .labels
            .insert(super::super::pod::POD_IP_LABEL.into(), "10.200.9.9".into());
        let mut other = c("cache");
        other.network = Some("red".into());
        let vms = vec![
            ("v1".to_string(), "blue".to_string()),
            ("v2".to_string(), "red".to_string()),
        ];
        let got = dependents_of(
            "blue",
            "10.250.0.0/16",
            &[primary, extra, member, elsewhere, other],
            &vms,
        );
        assert_eq!(
            got,
            [
                "container web",
                "container db",
                "container pod-a-c0",
                "vm v1"
            ]
        );
        assert!(dependents_of("green", "10.251.0.0/16", &[], &vms).is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::NetworkSpec;

    #[test]
    fn networkspec_accepts_legacy_wg_ip_and_canonical_wgip() {
        let legacy: NetworkSpec =
            serde_yaml::from_str("driver: overlay\nwg_ip: 10.9.0.1\n").unwrap();
        assert_eq!(legacy.wg_ip.as_deref(), Some("10.9.0.1"));
        let canon: NetworkSpec = serde_yaml::from_str("driver: overlay\nwgIp: 10.9.0.1\n").unwrap();
        assert_eq!(canon.wg_ip.as_deref(), Some("10.9.0.1"));
    }

    /// Same guard as the sibling Kinds: the documented list is the constant's
    /// real consumer, so a field cannot start being compared in silence.
    #[test]
    fn the_compared_fields_are_the_documented_ones() {
        let spec: super::NetworkSpec = serde_yaml::from_str(
            "driver: overlay\nsubnet: 10.42.0.0/16\nvni: 42\npeers: [10.0.0.7]\n",
        )
        .unwrap();
        let f = super::desired_network_fields(&spec);
        for k in f.keys() {
            assert!(
                super::RECONCILED_NETWORK_FIELDS.contains(&k.as_str()),
                "{k} is compared but undocumented"
            );
        }
        // A manifest that declares no gateway never puts the field anywhere —
        // and that, not the absence of a comparison, is what keeps a normal
        // network at zero differences. The previous version of this assertion
        // claimed the field is NEVER compared, which pinned into a test the very
        // bug of `spec.gateway` being accepted and invisible to the plan.
        assert!(!f.contains_key("gateway"));
    }

    /// **A gateway equal to the derived one declares nothing** — on both sides.
    ///
    /// If only one side normalized, writing the derived address by hand in the
    /// manifest put a value on the desired side and nothing on the actual one:
    /// drift proposed forever over a network nobody had touched.
    #[test]
    fn a_gateway_equal_to_the_derived_one_is_not_a_declaration() {
        let sub = Some("10.42.0.0/16");
        assert_eq!(super::normalized_gateway("", sub), None);
        assert_eq!(super::normalized_gateway("10.42.0.1", sub), None);
        assert_eq!(
            super::normalized_gateway("10.42.0.254", sub).as_deref(),
            Some("10.42.0.254")
        );
        // `/22` — the derived address is no longer `.0.1`, and this is where a
        // fixed two-octet formula would give the wrong answer.
        assert_eq!(
            super::normalized_gateway("172.20.4.1", Some("172.20.4.0/22")),
            None
        );
    }

    /// **`--gateway` is validated WITH and WITHOUT `--subnet`.**
    ///
    /// The validation lived inside the `Some(subnet)` arm of the `match` while the
    /// value was consumed outside it: `network create x --gateway 8.8.8.8` (with no
    /// `--subnet`) wrote it to the record without a single check, `create` reported
    /// success, and the first `attach` died on an `ip route add default via` to an
    /// address that is not on the network.
    #[test]
    fn the_declared_gateway_is_always_validated_against_the_prefix() {
        let sub = "10.42.0.0/16";
        // Outside the prefix — the case that slipped through without `--subnet`.
        assert!(super::declared_gateway("8.8.8.8", sub).is_err());
        // Network and broadcast addresses: they exist, and neither answers.
        assert!(super::declared_gateway("10.42.0.0", sub).is_err());
        assert!(super::declared_gateway("10.42.255.255", sub).is_err());
        assert!(super::declared_gateway("not-an-ip", sub).is_err());
        // Inside the prefix, and different from the derived one: a declaration.
        assert_eq!(
            super::declared_gateway("10.42.0.254", sub)
                .unwrap()
                .as_deref(),
            Some("10.42.0.254")
        );
        // Equal to the derived one, or absent: declares nothing, and is no error.
        assert_eq!(super::declared_gateway("10.42.0.1", sub).unwrap(), None);
        assert_eq!(super::declared_gateway("", sub).unwrap(), None);
    }

    /// The ROUND-TRIP every convergent Kind must satisfy: an unchanged manifest
    /// yields ZERO differences, with and without a declared gateway.
    #[test]
    fn an_unchanged_manifest_has_no_gateway_drift() {
        for (yaml, effective) in [
            ("driver: bridge\nsubnet: 10.42.0.0/16\n", "10.42.0.1"),
            (
                "driver: bridge\nsubnet: 10.42.0.0/16\ngateway: 10.42.0.254\n",
                "10.42.0.254",
            ),
        ] {
            let spec: super::NetworkSpec = serde_yaml::from_str(yaml).unwrap();
            let want = super::normalized_gateway(&spec.gateway, spec.subnet.as_deref());
            let have = super::normalized_gateway(effective, Some("10.42.0.0/16"));
            assert_eq!(want, have, "unchanged manifest proposed drift: {yaml}");
        }
    }

    /// **The FDB destination must be the SAME in realize and in removal.**
    ///
    /// The rule ("`wg_ip` if the overlay is encrypted, otherwise the `node_ip`")
    /// used to live only inside `realize_overlay`. Duplicating it on the removal
    /// path is how the two come to disagree — and the symptom would be the worst
    /// possible: the WRONG entry gets deleted, the removed peer keeps receiving
    /// traffic and one that should stay stops receiving it. Hence it is a function,
    /// and this test exercises it with both forms a peer can take.
    #[test]
    fn the_fdb_dst_is_the_same_for_both_peer_forms() {
        // Encrypted: sends the `wg_ip`, which is the address INSIDE the tunnel.
        let encrypted = (
            "10.0.0.7".to_string(),
            Some(("key".to_string(), "10.9.0.7".to_string())),
        );
        assert_eq!(super::peer_fdb_dst(&encrypted), "10.9.0.7");
        // Plain: sends the `node_ip`, the node's real address.
        let plain = ("10.0.0.8".to_string(), None);
        assert_eq!(super::peer_fdb_dst(&plain), "10.0.0.8");
        // And what the function returns is what `parse_overlay_peer` produces from
        // the registry string — the link that closes the add→remove cycle.
        let from_registry = delonix_sdn::parse_overlay_peer("10.0.0.7=key=10.9.0.7");
        assert_eq!(super::peer_fdb_dst(&from_registry), "10.9.0.7");
    }

    /// The VXLAN device name has ONE formula, and it is hex.
    ///
    /// I wrote `format!("dlxvx{vni}")` (decimal) in the first version of the
    /// removal, and `Network::vxlan_dev()` produces `dlxvx002a` for VNI 42. The
    /// deletion would have gone to a nonexistent device and reported success — the
    /// peer still receiving traffic with the registry saying it had left.
    #[test]
    fn the_vxlan_device_name_is_the_engines() {
        let tmp = tempfile::tempdir().unwrap();
        let store = delonix_sdn::NetworkStore::open(tmp.path()).unwrap();
        let net = store.create_overlay("m", 42, &[], None, None).unwrap();
        assert_eq!(net.vxlan_dev().as_deref(), Some("dlxvx002a"));
        assert_ne!(net.vxlan_dev().as_deref(), Some("dlxvx42"));
    }
}
