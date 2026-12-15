//! The destination-and-headroom evaluator of `kind: ComputePlacement` — ADR-0141
//! **F2**, decisions **D3** and **D6**.
//!
//! Everything here is pure: it takes facts that were already read and returns a
//! verdict. The reads themselves live in [`super::compute_placement`], and the
//! separation is the point — the arithmetic of D6 is the half a reviewer has to
//! be able to check against the ADR's worked example without a cluster, and a
//! function that shells out to `kubectl` cannot be checked that way.
//!
//! What F2 does **not** do, and says so rather than approximating:
//!
//! - **Latency is F3.** No probe runs here and no round trip is read. D5 says
//!   evidence that is expired, insufficient or off-path *prevents selection by
//!   latency* and never degrades to a guess; in F2 there is no evidence at all,
//!   so the three latency strategies rank nothing and the decision says which
//!   phase owes it. `MostHeadroom` is the one strategy F2 can answer in full,
//!   because D6 is the whole of its ordering.
//! - **The external catalogue is F4.** `suggest.externalOffers` is carried into
//!   the record untouched.
//!
//! The vocabulary of D6, once, because three words in it are easy to swap:
//!
//! - **allocatable** is what the node reports it can give out, not its capacity.
//! - **requested** is the sum of the *effective requests* of the Pods already
//!   assigned to that node and still active — not their usage, which D6's last
//!   bullet calls complementary and never the basis.
//! - **residual fraction** is, for one resource, what is left after this
//!   request over what was allocatable. A node is eligible only when every
//!   requested resource still has a non-negative residual, which is D6's «one
//!   node must hold the whole Pod»; the node's score is the **smallest**
//!   residual fraction across them, because the first resource to run out is
//!   the one that decides.

use std::collections::{BTreeMap, BTreeSet};

/// The version of the JSON this module emits. A consumer that reads the
/// evidence has to be able to tell F2's shape from F3's: F3 adds measured
/// latency beside the margins, and a document with no `latency` key would
/// otherwise be indistinguishable from one whose probes all failed.
pub(crate) const EVIDENCE_VERSION: u32 = 1;

/// What is being placed, in the units D6 subtracts in.
///
/// CPU in millicores and memory in bytes because those are the units
/// Kubernetes' own `allocatable` reduces to, and mixing `1` and `1000m` in one
/// comparison is the arithmetic error this type exists to make unrepresentable.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Ask {
    /// Every resource this request needs, by its Kubernetes name: `cpu` in
    /// millicores, `memory` and `ephemeral-storage` in bytes, `pods` as a
    /// count, and any extended resource (`nvidia.com/gpu`) as its own count.
    pub(crate) requests: BTreeMap<String, i64>,
    /// `spec.nodeSelector` of the target, which a node has to match exactly.
    pub(crate) node_selector: BTreeMap<String, String>,
    /// The taint keys this request tolerates. A node carrying a `NoSchedule`
    /// taint outside this set is not eligible.
    pub(crate) tolerates: BTreeSet<String>,
    /// A constraint that was present in the target and could not be read well
    /// enough to evaluate. D6: anything mandatory that cannot be evaluated
    /// reliably is **indeterminate** and removes the destination from automatic
    /// choice rather than being assumed satisfiable.
    pub(crate) indeterminate: Vec<String>,
}

/// One taint, as a node reports it.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub(crate) struct Taint {
    pub(crate) key: String,
    pub(crate) effect: String,
}

/// One node of one destination, as it was read.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub(crate) struct NodeFacts {
    pub(crate) name: String,
    pub(crate) ready: bool,
    /// `spec.unschedulable` inverted: a cordoned node is not a destination for
    /// anything new, and D6 counts only `Ready` and schedulable nodes.
    pub(crate) schedulable: bool,
    /// `status.allocatable`, in this module's units.
    pub(crate) allocatable: BTreeMap<String, i64>,
    /// The effective requests of the Pods already assigned and still active.
    pub(crate) requested: BTreeMap<String, i64>,
    pub(crate) taints: Vec<Taint>,
    pub(crate) labels: BTreeMap<String, String>,
}

/// The namespace's residual quota (D6: it «applies as well»).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub(crate) struct QuotaFacts {
    /// The namespace this quota governs, so that the record names it.
    pub(crate) namespace: String,
    /// `status.hard`, by the resource name the quota spells it with.
    pub(crate) hard: BTreeMap<String, i64>,
    /// `status.used`, by the same names.
    pub(crate) used: BTreeMap<String, i64>,
}

/// Whether the operator's authorization was confirmed, refused, or could not be
/// established. The third state is not the second: D3 removes a destination the
/// operator never named, and the gate of F2 requires that *insufficient RBAC* on
/// one that WAS named excludes with a reason instead of disappearing.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase", tag = "state", content = "detail")]
pub(crate) enum Authz {
    Allowed,
    Refused(String),
    Indeterminate(String),
}

/// One destination, as it was read this invocation.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DestinationFacts {
    /// Every name the operator used for this destination. More than one when
    /// two kubeconfig contexts proved to be the same cluster: D3 collapses
    /// aliases **by verified identity, never by name**, and keeping both names
    /// is what lets the record say which request was answered.
    pub(crate) names: Vec<String>,
    /// The verified identity two names were collapsed on, when there is one.
    pub(crate) identity: Option<String>,
    /// The namespace the context selects, which is what the quota and the
    /// per-namespace authorization are about.
    pub(crate) namespace: String,
    pub(crate) cluster_authz: Authz,
    pub(crate) namespace_authz: Authz,
    /// When these figures were true. D4 in miniature: the record states the
    /// moment, it does not claim the figures are true now.
    pub(crate) taken_unix: u64,
    pub(crate) nodes: Vec<NodeFacts>,
    pub(crate) quota: Option<QuotaFacts>,
    /// A read that failed outright, with what failed.
    pub(crate) read_error: Option<String>,
}

/// Why one node could not hold this request.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", tag = "reason", content = "detail")]
pub(crate) enum NodeVerdict {
    /// Eligible, with its score: the smallest residual fraction across the
    /// requested resources, as a fraction of allocatable, after subtracting this
    /// request and the operational margin.
    Eligible {
        score: f64,
        /// Which resource produced that smallest fraction, so the table can say
        /// what would run out first.
        binding: String,
    },
    NotReady,
    Cordoned,
    /// A `NoSchedule`/`NoExecute` taint this request does not tolerate.
    Tainted(String),
    /// `nodeSelector` asked for a label this node does not carry with that
    /// value.
    LabelMismatch(String),
    /// The node does not report a resource the request names at all — an
    /// extended resource on a node without the device plugin, typically.
    ResourceAbsent(String),
    /// Reports it, and not enough of it.
    Insufficient {
        resource: String,
        /// What was left after the already-assigned requests and the margin.
        available: i64,
        wanted: i64,
    },
}

/// Why a destination was, or was not, a candidate.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", tag = "verdict", content = "detail")]
pub(crate) enum DestinationVerdict {
    Eligible {
        score: f64,
        binding: String,
        best_node: String,
        eligible_nodes: usize,
    },
    /// Named and refused, with the sentence the refusal came with.
    Excluded(String),
    /// Named, and something mandatory could not be evaluated. D6 removes it
    /// from AUTOMATIC choice; it is still reported, because «we could not tell»
    /// is an answer an operator can act on and «absent» is not.
    Indeterminate(String),
}

impl DestinationVerdict {
    fn score(&self) -> Option<(f64, usize)> {
        match self {
            DestinationVerdict::Eligible {
                score,
                eligible_nodes,
                ..
            } => Some((*score, *eligible_nodes)),
            _ => None,
        }
    }
}

/// One row of the answer.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DestinationRow {
    pub(crate) names: Vec<String>,
    pub(crate) identity: Option<String>,
    pub(crate) namespace: String,
    pub(crate) taken_unix: u64,
    pub(crate) verdict: DestinationVerdict,
    /// Every node, with its own verdict, so that «excluded for fragmentation»
    /// can be checked rather than believed.
    pub(crate) nodes: BTreeMap<String, NodeVerdict>,
}

/// What F2 can conclude.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", tag = "outcome", content = "detail")]
pub(crate) enum Outcome {
    /// One destination won on headroom alone, which only `MostHeadroom` asks
    /// for.
    Chosen(String),
    /// Candidates were found and the strategy orders by a round trip nobody has
    /// measured yet. Not a failure and not a choice: D5 forbids the guess, and
    /// naming the phase that owes the figure is the honest third answer.
    RankingNeedsLatency {
        strategy: String,
        candidates: Vec<String>,
    },
    /// Every destination was excluded, each with its reason in the rows.
    NoEligibleDestination,
    /// There were eligible destinations, and one of them could not be evaluated
    /// reliably, so automatic choice is withheld rather than taken among the
    /// rest. `requireBestOffer` is what makes this a refusal instead of a
    /// substitution.
    WithheldForIndeterminate(Vec<String>),
}

/// The whole evidence document, versioned (D3's «in a table and in versioned
/// JSON»).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Evidence {
    pub(crate) evidence_version: u32,
    pub(crate) taken_unix: u64,
    pub(crate) strategy: String,
    /// The margin D6 names, as it was configured. Printed even when it is zero,
    /// because «no margin was applied» and «a margin was applied» must not read
    /// the same.
    pub(crate) operational_margin_percent: f64,
    pub(crate) inventory_max_age_seconds: u64,
    pub(crate) ask: Ask,
    pub(crate) outcome: Outcome,
    pub(crate) destinations: Vec<DestinationRow>,
}

/// What the request configured for the arithmetic of D6.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Headroom {
    pub(crate) operational_margin_percent: f64,
    pub(crate) inventory_max_age_seconds: u64,
}

/// The resources that are counted against a node, in the order the table shows
/// them. `pods` is here because D6 lists Pod capacity among the mandatory
/// checks, and it is the one resource whose unit is a count of objects.
fn ordered_resources(ask: &Ask) -> Vec<String> {
    let mut first: Vec<String> = ["cpu", "memory", "pods"]
        .iter()
        .filter(|r| ask.requests.contains_key(**r))
        .map(|r| (*r).to_string())
        .collect();
    let mut rest: Vec<String> = ask
        .requests
        .keys()
        .filter(|r| !first.contains(r))
        .cloned()
        .collect();
    rest.sort();
    first.append(&mut rest);
    first
}

/// One node against one request (D6).
fn judge_node(node: &NodeFacts, ask: &Ask, margin_percent: f64) -> NodeVerdict {
    if !node.ready {
        return NodeVerdict::NotReady;
    }
    if !node.schedulable {
        return NodeVerdict::Cordoned;
    }
    for t in &node.taints {
        // `PreferNoSchedule` is a preference and never a bar; the other two are.
        if t.effect != "PreferNoSchedule" && !ask.tolerates.contains(&t.key) {
            return NodeVerdict::Tainted(format!("{}:{}", t.key, t.effect));
        }
    }
    for (k, v) in &ask.node_selector {
        if node.labels.get(k).map(String::as_str) != Some(v.as_str()) {
            return NodeVerdict::LabelMismatch(format!("{k}={v}"));
        }
    }

    let mut worst: Option<(f64, String)> = None;
    for resource in ordered_resources(ask) {
        let wanted = ask.requests.get(&resource).copied().unwrap_or(0);
        if wanted <= 0 {
            continue;
        }
        let Some(&allocatable) = node.allocatable.get(&resource) else {
            return NodeVerdict::ResourceAbsent(resource);
        };
        if allocatable <= 0 {
            return NodeVerdict::ResourceAbsent(resource);
        }
        let used = node.requested.get(&resource).copied().unwrap_or(0);
        // The margin is held back from `allocatable`, not from what is left:
        // taken off the remainder it would shrink as the node fills, which is
        // the opposite of what an operational margin is for.
        let margin = (allocatable as f64 * margin_percent / 100.0).ceil() as i64;
        let available = allocatable - used - margin;
        if available < wanted {
            return NodeVerdict::Insufficient {
                resource,
                available,
                wanted,
            };
        }
        let fraction = (available - wanted) as f64 / allocatable as f64;
        if worst.as_ref().is_none_or(|(w, _)| fraction < *w) {
            worst = Some((fraction, resource));
        }
    }
    match worst {
        // A request for nothing is not a request. Returning `Eligible` with a
        // score of 1.0 would make an empty ask win every ranking.
        None => NodeVerdict::ResourceAbsent("no resource was requested".into()),
        Some((score, binding)) => NodeVerdict::Eligible { score, binding },
    }
}

/// What a namespace quota does to this request.
enum QuotaBar {
    /// It does not hold the request, and says by how much.
    Refused(String),
    /// It governs something this phase cannot evaluate, so eligibility is not
    /// claimed. D6: a mandatory constraint that cannot be evaluated reliably is
    /// indeterminate, never assumed satisfiable.
    Unevaluable(String),
}

/// Whether the namespace's quota still holds the whole request (D6).
fn quota_bar(quota: &QuotaFacts, ask: &Ask) -> Option<QuotaBar> {
    for (resource, wanted) in &ask.requests {
        // A quota spells CPU as `requests.cpu` and memory as `requests.memory`;
        // `pods` it spells bare. Both spellings are checked, because a quota
        // that uses the other one must not read as no quota at all.
        for key in [format!("requests.{resource}"), resource.clone()] {
            let Some(&hard) = quota.hard.get(&key) else {
                continue;
            };
            let used = quota.used.get(&key).copied().unwrap_or(0);
            if hard - used < *wanted {
                return Some(QuotaBar::Refused(format!(
                    "the quota of namespace '{}' leaves {} of '{}' and this request needs {}",
                    quota.namespace,
                    hard - used,
                    key,
                    wanted
                )));
            }
        }
        // A `limits.*` quota bars admission too, and it is compared against the
        // Pod's LIMITS, which this phase does not carry as a figure of its own:
        // the ask falls back from `requests` to `limits` and keeps one number.
        // Comparing a request against a limits quota would be right only while
        // the two are equal, so the honest answer is that it was not evaluated.
        let limits_key = format!("limits.{resource}");
        if quota.hard.contains_key(&limits_key) {
            return Some(QuotaBar::Unevaluable(format!(
                "namespace '{}' carries a '{limits_key}' quota, which is compared against the \
                 target's limits; ADR-0141 F2 reads one figure per resource and does not \
                 evaluate it",
                quota.namespace
            )));
        }
    }
    None
}

/// The answer of F2 over destinations that were already read.
pub(crate) fn evaluate(
    now_unix: u64,
    strategy: &str,
    uses_latency: bool,
    require_best_offer: bool,
    ask: &Ask,
    headroom: Headroom,
    facts: &[DestinationFacts],
) -> Evidence {
    let mut rows: Vec<DestinationRow> = Vec::new();

    for d in facts {
        let mut nodes: BTreeMap<String, NodeVerdict> = BTreeMap::new();
        let verdict = destination_verdict(now_unix, ask, headroom, d, &mut nodes);
        rows.push(DestinationRow {
            names: d.names.clone(),
            identity: d.identity.clone(),
            namespace: d.namespace.clone(),
            taken_unix: d.taken_unix,
            verdict,
            nodes,
        });
    }

    // Ordering: the largest margin first, tie-broken by the number of eligible
    // nodes and then by the stable identifier — D6's three criteria, and the
    // ADR's rule that every ordering ends on a stable identifier.
    let mut ranked: Vec<&DestinationRow> = rows
        .iter()
        .filter(|r| r.verdict.score().is_some())
        .collect();
    ranked.sort_by(|a, b| {
        let (sa, na) = a.verdict.score().unwrap_or((0.0, 0));
        let (sb, nb) = b.verdict.score().unwrap_or((0.0, 0));
        sb.partial_cmp(&sa)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(nb.cmp(&na))
            .then(a.names.cmp(&b.names))
    });

    let indeterminate: Vec<String> = rows
        .iter()
        .filter(|r| matches!(r.verdict, DestinationVerdict::Indeterminate(_)))
        .flat_map(|r| r.names.clone())
        .collect();

    let outcome = if ranked.is_empty() {
        Outcome::NoEligibleDestination
    } else if require_best_offer && !indeterminate.is_empty() {
        Outcome::WithheldForIndeterminate(indeterminate)
    } else if uses_latency {
        Outcome::RankingNeedsLatency {
            strategy: strategy.to_string(),
            candidates: ranked.iter().flat_map(|r| r.names.clone()).collect(),
        }
    } else {
        Outcome::Chosen(ranked[0].names.first().cloned().unwrap_or_default())
    };

    Evidence {
        evidence_version: EVIDENCE_VERSION,
        taken_unix: now_unix,
        strategy: strategy.to_string(),
        operational_margin_percent: headroom.operational_margin_percent,
        inventory_max_age_seconds: headroom.inventory_max_age_seconds,
        ask: ask.clone(),
        outcome,
        destinations: rows,
    }
}

/// One destination's verdict, filling in every node's.
fn destination_verdict(
    now_unix: u64,
    ask: &Ask,
    headroom: Headroom,
    d: &DestinationFacts,
    nodes: &mut BTreeMap<String, NodeVerdict>,
) -> DestinationVerdict {
    // The order below is the order the ADR's four refusals are owed in: an
    // authorization that was refused is not a capacity question, and reading
    // capacity we are not allowed to read would be the guess D6 forbids.
    if let Authz::Refused(why) = &d.cluster_authz {
        return DestinationVerdict::Excluded(format!("the cluster refused the read: {why}"));
    }
    if let Authz::Refused(why) = &d.namespace_authz {
        return DestinationVerdict::Excluded(format!(
            "namespace '{}' refused the read: {why}",
            d.namespace
        ));
    }
    if let Authz::Indeterminate(why) = &d.cluster_authz {
        return DestinationVerdict::Indeterminate(format!(
            "the cluster's authorization could not be established: {why}"
        ));
    }
    if let Authz::Indeterminate(why) = &d.namespace_authz {
        return DestinationVerdict::Indeterminate(format!(
            "the authorization of namespace '{}' could not be established: {why}",
            d.namespace
        ));
    }
    if let Some(e) = &d.read_error {
        return DestinationVerdict::Indeterminate(format!("the read failed: {e}"));
    }
    // The inventory's own age. `saturating_sub` and not a subtraction: a node
    // whose clock is ahead would otherwise panic in debug and wrap in release,
    // and a destination must not be excluded by an overflow.
    let age = now_unix.saturating_sub(d.taken_unix);
    if age > headroom.inventory_max_age_seconds {
        return DestinationVerdict::Excluded(format!(
            "the inventory is {age}s old, past the {}s this request allows",
            headroom.inventory_max_age_seconds
        ));
    }
    if !ask.indeterminate.is_empty() {
        return DestinationVerdict::Indeterminate(format!(
            "a mandatory constraint of the target could not be evaluated: {}",
            ask.indeterminate.join("; ")
        ));
    }
    if let Some(q) = &d.quota {
        match quota_bar(q, ask) {
            Some(QuotaBar::Refused(why)) => return DestinationVerdict::Excluded(why),
            Some(QuotaBar::Unevaluable(why)) => return DestinationVerdict::Indeterminate(why),
            None => {}
        }
    }
    if d.nodes.is_empty() {
        return DestinationVerdict::Excluded("the destination reported no node".into());
    }

    let mut best: Option<(f64, String, String)> = None;
    let mut eligible = 0usize;
    for n in &d.nodes {
        let v = judge_node(n, ask, headroom.operational_margin_percent);
        if let NodeVerdict::Eligible { score, binding } = &v {
            eligible += 1;
            if best.as_ref().is_none_or(|(b, _, _)| *score > *b) {
                best = Some((*score, n.name.clone(), binding.clone()));
            }
        }
        nodes.insert(n.name.clone(), v);
    }

    match best {
        Some((score, best_node, binding)) => DestinationVerdict::Eligible {
            score,
            binding,
            best_node,
            eligible_nodes: eligible,
        },
        // This is the fragmentation sentence of D6, and it is deliberately not
        // «not enough capacity»: the sum across the nodes may well be more than
        // the request, and saying so is what stops the reader from going to
        // look for capacity that is there and cannot be used.
        None => DestinationVerdict::Excluded(format!(
            "no single node holds the whole request ({} node(s) read, none eligible); \
             fragmented capacity is never summed",
            d.nodes.len()
        )),
    }
}

// ---- Kubernetes quantities ----

/// Parses a Kubernetes quantity into an integer of the resource's own unit:
/// millicores for `cpu`, bytes for anything measured in bytes, and a plain
/// count for the rest.
///
/// There was no parser for this in the tree — `compose_lower.rs` only ever
/// *writes* quantities — and writing one was unavoidable: `allocatable` comes
/// back as `"3920Mi"` and `"3800m"`, and comparing those as strings is how two
/// figures silently differ by a factor of 1024.
///
/// `milli` says whether a bare number means thousandths (CPU) or units.
/// Returns `None` for anything it does not fully understand, and the caller
/// turns that into `indeterminate` rather than into a zero: a resource read as
/// zero would exclude a destination that is in fact the largest one.
pub(crate) fn parse_quantity(raw: &str, milli: bool) -> Option<i64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    // Binary suffixes first: `Mi` ends in `i` and would otherwise be read as
    // the decimal `M` with a stray letter.
    const BINARY: [(&str, f64); 6] = [
        ("Ki", 1024.0),
        ("Mi", 1048576.0),
        ("Gi", 1073741824.0),
        ("Ti", 1099511627776.0),
        ("Pi", 1125899906842624.0),
        ("Ei", 1152921504606846976.0),
    ];
    for (suffix, factor) in BINARY {
        if let Some(head) = s.strip_suffix(suffix) {
            let n: f64 = head.trim().parse().ok()?;
            return Some((n * factor).round() as i64);
        }
    }
    // `m` is thousandths of a unit, whatever the resource: `100m` of memory is
    // a tenth of a byte, which Kubernetes permits and nobody writes. It is
    // handled for completeness rather than rounded away.
    if let Some(head) = s.strip_suffix('m') {
        let n: f64 = head.trim().parse().ok()?;
        return Some(if milli {
            n.round() as i64
        } else {
            (n / 1000.0).round() as i64
        });
    }
    const DECIMAL: [(char, f64); 6] = [
        ('k', 1e3),
        ('M', 1e6),
        ('G', 1e9),
        ('T', 1e12),
        ('P', 1e15),
        ('E', 1e18),
    ];
    for (suffix, factor) in DECIMAL {
        if let Some(head) = s.strip_suffix(suffix) {
            let n: f64 = head.trim().parse().ok()?;
            return Some((n * factor).round() as i64);
        }
    }
    let n: f64 = s.parse().ok()?;
    Some(if milli {
        (n * 1000.0).round() as i64
    } else {
        n.round() as i64
    })
}

/// Whether a resource name is counted in millicores. Only `cpu` is, and an
/// extended resource called `example.com/cpu` is not — the check is on the whole
/// name, not on a suffix.
pub(crate) fn is_milli(resource: &str) -> bool {
    resource == "cpu"
}

// ---- the table ----

/// How a score reads to a person. A fraction of 0.5 is «50 %», and the column
/// carries the resource that produced it, because «50 % free» without «of
/// memory» is the figure an operator cannot act on.
fn percent(score: f64) -> String {
    format!("{:.0} %", score * 100.0)
}

/// The human half of «in a table and in versioned JSON».
///
/// Every row carries its verdict in full, including the excluded ones: a table
/// that lists only the candidates is the table that made ADR-0141's own worked
/// example impossible to check, because the reader cannot see that A was
/// dropped for fragmentation rather than never read.
pub(crate) fn render_table(evidence: &Evidence) -> String {
    let mut out = String::new();
    out.push_str("DESTINATION\tNAMESPACE\tVERDICT\tMARGIN\tBINDING\tNODES\n");
    for row in &evidence.destinations {
        let name = row.names.join(",");
        let (verdict, margin, binding, nodes) = match &row.verdict {
            DestinationVerdict::Eligible {
                score,
                binding,
                best_node,
                eligible_nodes,
            } => (
                "eligible".to_string(),
                percent(*score),
                binding.clone(),
                format!("{eligible_nodes} eligible, best {best_node}"),
            ),
            DestinationVerdict::Excluded(why) => {
                ("excluded".to_string(), "-".into(), "-".into(), why.clone())
            }
            DestinationVerdict::Indeterminate(why) => (
                "indeterminate".to_string(),
                "-".into(),
                "-".into(),
                why.clone(),
            ),
        };
        out.push_str(&format!(
            "{name}\t{}\t{verdict}\t{margin}\t{binding}\t{nodes}\n",
            row.namespace
        ));
    }
    out.push('\n');
    out.push_str(&match &evidence.outcome {
        Outcome::Chosen(d) => format!("chosen: {d} (by {})\n", evidence.strategy),
        Outcome::RankingNeedsLatency {
            strategy,
            candidates,
        } => format!(
            "no choice: '{strategy}' orders by a measured round trip and ADR-0141 F3 \
             is the phase that measures it. {} destination(s) hold the request on \
             headroom alone: {}\n",
            candidates.len(),
            candidates.join(", ")
        ),
        Outcome::NoEligibleDestination => {
            "no eligible destination; every row above says why\n".to_string()
        }
        Outcome::WithheldForIndeterminate(which) => format!(
            "no choice: requireBestOffer is set and {} could not be evaluated \
             reliably, so the choice is withheld rather than taken among the rest\n",
            which.join(", ")
        ),
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const GI: i64 = 1073741824;

    fn ask() -> Ask {
        Ask {
            requests: BTreeMap::from([("cpu".to_string(), 1000), ("memory".to_string(), GI)]),
            ..Ask::default()
        }
    }

    fn node(name: &str, cpu_used: i64, mem_used: i64) -> NodeFacts {
        NodeFacts {
            name: name.into(),
            ready: true,
            schedulable: true,
            allocatable: BTreeMap::from([
                ("cpu".to_string(), 4000),
                ("memory".to_string(), 4 * GI),
            ]),
            requested: BTreeMap::from([
                ("cpu".to_string(), cpu_used),
                ("memory".to_string(), mem_used),
            ]),
            taints: Vec::new(),
            labels: BTreeMap::new(),
        }
    }

    fn dest(name: &str, nodes: Vec<NodeFacts>) -> DestinationFacts {
        DestinationFacts {
            names: vec![name.into()],
            identity: Some(format!("uid-{name}")),
            namespace: "apps".into(),
            cluster_authz: Authz::Allowed,
            namespace_authz: Authz::Allowed,
            taken_unix: 1_000,
            nodes,
            quota: None,
            read_error: None,
        }
    }

    fn headroom() -> Headroom {
        Headroom {
            operational_margin_percent: 0.0,
            inventory_max_age_seconds: 120,
        }
    }

    fn run(facts: &[DestinationFacts]) -> Evidence {
        evaluate(
            1_000,
            "MostHeadroom",
            false,
            true,
            &ask(),
            headroom(),
            facts,
        )
    }

    /// The gate of ADR-0141 F2, in its own words: «A excluded for
    /// fragmentation, B chosen at 50 % against C's 25 %».
    ///
    /// A's two nodes have 500m and half a gibibyte free each — 1000m and 1 GiB
    /// in total, which is exactly the request. Summing that is the mistake D6
    /// forbids, so A has to be excluded with the fragmentation sentence and not
    /// ranked last.
    #[test]
    fn the_worked_example_excludes_a_for_fragmentation_and_chooses_b_over_c() {
        let ev = run(&[
            dest(
                "a",
                vec![
                    node("a-1", 3500, 4 * GI - GI / 2),
                    node("a-2", 3500, 4 * GI - GI / 2),
                ],
            ),
            dest("b", vec![node("b-1", 1000, GI)]),
            dest("c", vec![node("c-1", 2000, 2 * GI)]),
        ]);

        let by = |n: &str| {
            ev.destinations
                .iter()
                .find(|r| r.names == vec![n.to_string()])
                .expect("row")
                .verdict
                .clone()
        };

        match by("a") {
            DestinationVerdict::Excluded(why) => {
                assert!(
                    why.contains("no single node holds the whole request")
                        && why.contains("fragmented capacity is never summed"),
                    "A's exclusion has to say it is fragmentation: {why}"
                );
            }
            other => panic!("A should be excluded for fragmentation, got {other:?}"),
        }
        match by("b") {
            DestinationVerdict::Eligible { score, .. } => assert_eq!(percent(score), "50 %"),
            other => panic!("B should be eligible at 50 %, got {other:?}"),
        }
        match by("c") {
            DestinationVerdict::Eligible { score, .. } => assert_eq!(percent(score), "25 %"),
            other => panic!("C should be eligible at 25 %, got {other:?}"),
        }
        assert_eq!(ev.outcome, Outcome::Chosen("b".into()));
    }

    /// Each of the four cases the gate names refuses with a reason of its own.
    /// Written as one test over four fixtures so that a case silently stopping
    /// at the first `return` cannot pass — the loop asserts on all four.
    #[test]
    fn rbac_expiry_quota_and_an_indeterminate_constraint_each_refuse_by_name() {
        // 1. Insufficient RBAC on a destination the operator DID name.
        let mut rbac = dest("rbac", vec![node("n", 0, 0)]);
        rbac.namespace_authz = Authz::Refused("cannot list pods".into());

        // 2. An inventory past the age this request allows.
        let mut stale = dest("stale", vec![node("n", 0, 0)]);
        stale.taken_unix = 1;

        // 3. A quota that changed under the request.
        let mut quota = dest("quota", vec![node("n", 0, 0)]);
        quota.quota = Some(QuotaFacts {
            namespace: "apps".into(),
            hard: BTreeMap::from([("requests.cpu".to_string(), 4000)]),
            used: BTreeMap::from([("requests.cpu".to_string(), 3500)]),
        });

        let cases: [(&str, &str); 3] = [
            ("rbac", "refused the read"),
            ("stale", "past the 120s this request allows"),
            ("quota", "leaves 500 of 'requests.cpu'"),
        ];
        let ev = run(&[rbac, stale, quota]);
        for (name, expected) in cases {
            let row = ev
                .destinations
                .iter()
                .find(|r| r.names == vec![name.to_string()])
                .unwrap_or_else(|| panic!("{name} has no row"));
            match &row.verdict {
                DestinationVerdict::Excluded(why) => assert!(
                    why.contains(expected),
                    "{name} should say «{expected}», said «{why}»"
                ),
                other => panic!("{name} should be excluded, got {other:?}"),
            }
        }
        assert_eq!(ev.outcome, Outcome::NoEligibleDestination);

        // 4. A mandatory constraint of the TARGET that could not be read.
        let mut unreadable = ask();
        unreadable.indeterminate = vec!["requiredDuringScheduling affinity".into()];
        let ev = evaluate(
            1_000,
            "MostHeadroom",
            false,
            true,
            &unreadable,
            headroom(),
            &[dest("ok", vec![node("n", 0, 0)])],
        );
        assert!(
            matches!(&ev.destinations[0].verdict, DestinationVerdict::Indeterminate(w)
                if w.contains("requiredDuringScheduling affinity")),
            "an unevaluable constraint is indeterminate, not excluded: {:?}",
            ev.destinations[0].verdict
        );
    }

    /// A `limits.*` quota is not a `requests.*` one, and this phase carries one
    /// figure per resource. Rather than compare a request against a limits
    /// quota — right only while the two are equal — the destination is
    /// indeterminate and says so.
    #[test]
    fn a_limits_quota_is_not_evaluated_and_is_not_silently_passed() {
        let mut d = dest("lim", vec![node("n", 0, 0)]);
        d.quota = Some(QuotaFacts {
            namespace: "apps".into(),
            hard: BTreeMap::from([("limits.cpu".to_string(), 8000)]),
            used: BTreeMap::new(),
        });
        let ev = run(&[d]);
        match &ev.destinations[0].verdict {
            DestinationVerdict::Indeterminate(why) => assert!(
                why.contains("'limits.cpu' quota") && why.contains("does not"),
                "{why}"
            ),
            other => panic!("a limits quota must not read as no quota: {other:?}"),
        }
    }

    /// `requireBestOffer` is what turns «one destination could not be read» into
    /// a withheld choice instead of a quiet choice among the rest. Without it
    /// the runner-up is offered; with it, it is not.
    #[test]
    fn an_indeterminate_destination_withholds_the_choice_only_under_require_best_offer() {
        let mut blind = dest("blind", vec![node("n", 0, 0)]);
        blind.cluster_authz = Authz::Indeterminate("the API server did not answer".into());
        let facts = vec![blind, dest("b", vec![node("b-1", 1000, GI)])];

        let withheld = evaluate(
            1_000,
            "MostHeadroom",
            false,
            true,
            &ask(),
            headroom(),
            &facts,
        );
        assert_eq!(
            withheld.outcome,
            Outcome::WithheldForIndeterminate(vec!["blind".into()])
        );

        let offered = evaluate(
            1_000,
            "MostHeadroom",
            false,
            false,
            &ask(),
            headroom(),
            &facts,
        );
        assert_eq!(offered.outcome, Outcome::Chosen("b".into()));
    }

    /// D5, which F2 obeys by refusing to rank rather than by approximating:
    /// three of the four strategies order by a round trip nobody has measured
    /// yet, and the answer names the phase that owes the figure.
    #[test]
    fn a_latency_strategy_finds_candidates_and_chooses_none() {
        let ev = evaluate(
            1_000,
            "LowestLatency",
            true,
            false,
            &ask(),
            headroom(),
            &[dest("b", vec![node("b-1", 1000, GI)])],
        );
        match ev.outcome {
            Outcome::RankingNeedsLatency {
                ref strategy,
                ref candidates,
            } => {
                assert_eq!(strategy, "LowestLatency");
                assert_eq!(candidates, &vec!["b".to_string()]);
            }
            other => panic!("a latency strategy must not choose in F2, got {other:?}"),
        }
        assert!(render_table(&ev).contains("ADR-0141 F3"));
    }

    /// The margin is held back from `allocatable` and not from the remainder.
    /// Measured here because the two readings differ by exactly the amount an
    /// operator thought they had reserved: with a 25 % margin on a 4000m node
    /// whose Pods already request 1000m, 2000m is free for a 1000m request and
    /// the score is 25 %, not the 50 % of the same node with no margin.
    #[test]
    fn the_operational_margin_comes_off_allocatable() {
        let ev = evaluate(
            1_000,
            "MostHeadroom",
            false,
            false,
            &ask(),
            Headroom {
                operational_margin_percent: 25.0,
                inventory_max_age_seconds: 120,
            },
            &[dest("b", vec![node("b-1", 1000, GI)])],
        );
        match ev.destinations[0].verdict {
            DestinationVerdict::Eligible { score, .. } => assert_eq!(percent(score), "25 %"),
            ref other => panic!("expected eligible, got {other:?}"),
        }
        assert!(
            render_table(&ev).contains("25 %"),
            "the table prints the margin that was applied"
        );
    }

    /// A node that does not report an extended resource at all is not «short of
    /// it»: the device plugin is missing, and saying so sends the reader
    /// somewhere different from «buy a bigger node».
    #[test]
    fn an_absent_extended_resource_is_not_an_insufficient_one() {
        let mut gpu = ask();
        gpu.requests.insert("nvidia.com/gpu".into(), 1);
        let ev = evaluate(
            1_000,
            "MostHeadroom",
            false,
            false,
            &gpu,
            headroom(),
            &[dest("b", vec![node("b-1", 0, 0)])],
        );
        assert_eq!(
            ev.destinations[0].nodes.get("b-1"),
            Some(&NodeVerdict::ResourceAbsent("nvidia.com/gpu".into()))
        );
    }

    /// Not ready, cordoned, tainted and mislabelled are four different answers,
    /// and D6 counts only `Ready` and schedulable nodes.
    #[test]
    fn the_four_node_level_bars_are_told_apart() {
        let mut not_ready = node("not-ready", 0, 0);
        not_ready.ready = false;
        let mut cordoned = node("cordoned", 0, 0);
        cordoned.schedulable = false;
        let mut tainted = node("tainted", 0, 0);
        tainted.taints = vec![Taint {
            key: "dedicated".into(),
            effect: "NoSchedule".into(),
        }];
        let mut preferred = node("preferred", 0, 0);
        preferred.taints = vec![Taint {
            key: "soft".into(),
            effect: "PreferNoSchedule".into(),
        }];
        let mut wanted_label = ask();
        wanted_label
            .node_selector
            .insert("disk".into(), "ssd".into());

        let ev = evaluate(
            1_000,
            "MostHeadroom",
            false,
            false,
            &wanted_label,
            headroom(),
            &[dest(
                "d",
                vec![not_ready, cordoned, tainted, preferred, node("plain", 0, 0)],
            )],
        );
        let n = &ev.destinations[0].nodes;
        assert_eq!(n.get("not-ready"), Some(&NodeVerdict::NotReady));
        assert_eq!(n.get("cordoned"), Some(&NodeVerdict::Cordoned));
        assert_eq!(
            n.get("tainted"),
            Some(&NodeVerdict::Tainted("dedicated:NoSchedule".into()))
        );
        // A preference is not a bar, so this node gets as far as the label.
        assert_eq!(
            n.get("preferred"),
            Some(&NodeVerdict::LabelMismatch("disk=ssd".into()))
        );
        assert_eq!(
            n.get("plain"),
            Some(&NodeVerdict::LabelMismatch("disk=ssd".into()))
        );
    }

    /// Quantities, in the units the comparison happens in. `3920Mi` against
    /// `4Gi` is the pair that reads as equal to a string comparison and is not.
    #[test]
    fn quantities_parse_into_millicores_and_bytes() {
        assert_eq!(parse_quantity("100m", true), Some(100));
        assert_eq!(parse_quantity("2", true), Some(2000));
        assert_eq!(parse_quantity("3800m", true), Some(3800));
        assert_eq!(parse_quantity("4Gi", false), Some(4 * GI));
        assert_eq!(parse_quantity("3920Mi", false), Some(3920 * 1048576));
        assert!(parse_quantity("3920Mi", false) < parse_quantity("4Gi", false));
        assert_eq!(parse_quantity("1G", false), Some(1_000_000_000));
        assert_eq!(parse_quantity("512Ki", false), Some(524_288));
        assert_eq!(parse_quantity("1e3", false), Some(1000));
        // Not understood, and therefore NOT zero.
        assert_eq!(parse_quantity("plenty", false), None);
        assert_eq!(parse_quantity("", false), None);
        assert_eq!(parse_quantity("4Xi", false), None);
        assert!(is_milli("cpu"));
        assert!(!is_milli("example.com/cpu"));
    }

    /// Ties end on the stable identifier, which is the ADR's rule for every
    /// ordering. Two destinations with the same margin and the same node count
    /// must not swap between two runs over the same facts.
    #[test]
    fn a_tie_is_broken_by_the_stable_identifier() {
        let facts = vec![
            dest("zulu", vec![node("z-1", 1000, GI)]),
            dest("alpha", vec![node("a-1", 1000, GI)]),
        ];
        assert_eq!(run(&facts).outcome, Outcome::Chosen("alpha".into()));
    }

    /// The number of eligible nodes breaks a tie before the identifier does.
    #[test]
    fn a_tie_on_margin_prefers_the_destination_with_more_eligible_nodes() {
        let facts = vec![
            dest("zulu", vec![node("z-1", 1000, GI), node("z-2", 1000, GI)]),
            dest("alpha", vec![node("a-1", 1000, GI)]),
        ];
        assert_eq!(run(&facts).outcome, Outcome::Chosen("zulu".into()));
    }
}
