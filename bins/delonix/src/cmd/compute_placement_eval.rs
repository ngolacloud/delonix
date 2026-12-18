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

use super::compute_placement_catalogue as cat;

/// The version of the JSON this module emits. **3 since ADR-0141 F4a**, and
/// this is the reason the field exists: each phase adds a key, and a reader
/// cannot tell «the key is absent because the writer was older» from «the key
/// is absent because every measurement failed» without being told which writer
/// it is reading. 2 added `latency` (F3, the measured round trip); 3 adds
/// `residency` and a per-destination `country` (F4a, D7).
pub(crate) const EVIDENCE_VERSION: u32 = 3;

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
    /// Where this destination is, as F4a established it — or why it could not
    /// be established. Never a default and never the reader's own country.
    pub(crate) country: cat::CountryOf,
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
    /// The round trip to this destination, measured or not, with its reason
    /// either way (ADR-0141 F3, D4 and D5).
    pub(crate) latency: LatencyVerdict,
    /// Where this destination is (ADR-0141 D7, F4a), carried into the record
    /// so that a residency verdict can be checked against the country and the
    /// file the country was read from.
    pub(crate) country: cat::CountryOf,
    /// Every node, with its own verdict, so that «excluded for fragmentation»
    /// can be checked rather than believed.
    pub(crate) nodes: BTreeMap<String, NodeVerdict>,
}

/// What F2 can conclude.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", tag = "outcome", content = "detail")]
pub(crate) enum Outcome {
    /// One destination won, and `by` says on which criterion — «the lowest
    /// p95, 12.0 ms» and «tied at 12.0 ms, so the larger margin decided» are
    /// different answers, and a record that prints only the winner cannot tell
    /// them apart.
    Chosen { destination: String, by: String },
    /// The strategy orders by a round trip and not one usable figure survived,
    /// so **selection by latency is refused** rather than degraded to a guess
    /// (D5, in those words). Every reason is listed: an origin that is not a
    /// vantage point, too few successes, too many failures, an expired series,
    /// a p95 past the limit, a baseline that does not resolve.
    LatencySelectionRefused {
        strategy: String,
        reasons: Vec<String>,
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
    /// The latency policy as it was applied, so that two records taken under
    /// different windows cannot be compared by accident (D5: «comparisons are
    /// only ever made between the same metric, the same origin and the same
    /// window»). `None` for a strategy that orders by nothing measured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) latency_policy: Option<LatencyPolicyRecord>,
    pub(crate) ask: Ask,
    /// The effective residency policy — the intersection of the project's and
    /// the request's (D7) — as it was applied. `None` when neither half
    /// declares one, which is «nothing was constrained», not «nothing was
    /// checked».
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) residency: Option<cat::Residency>,
    pub(crate) outcome: Outcome,
    pub(crate) destinations: Vec<DestinationRow>,
}

/// [`LatencyPolicy`] as it goes into the record.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LatencyPolicyRecord {
    pub(crate) metric: String,
    pub(crate) max_ms: Option<f64>,
    pub(crate) tolerance_ms: Option<f64>,
    pub(crate) baseline_ref: Option<String>,
    pub(crate) window_seconds: u64,
    pub(crate) min_samples: u32,
    pub(crate) max_age_seconds: u64,
    pub(crate) max_failure_ratio: f64,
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
/// Everything the decision needs that is not a destination's own facts.
pub(crate) struct Request<'a> {
    pub(crate) strategy: &'a str,
    pub(crate) uses_latency: bool,
    pub(crate) require_best_offer: bool,
    /// The effective residency policy (D7): the intersection of the project's
    /// and the request's, already taken. `None` when neither half declares
    /// one. An **empty** intersection never reaches here — the caller refuses
    /// the request outright, because a policy that admits nothing is not the
    /// same answer as «no destination had room».
    pub(crate) residency: Option<cat::Residency>,
    /// The 54 African states, from the shipped catalogue: what decides a
    /// `continent: AF` policy. Borrowed rather than copied so the record and
    /// the verdict are decided by the same set the release shipped.
    pub(crate) african_countries: &'a BTreeSet<String>,
    pub(crate) ask: &'a Ask,
    pub(crate) headroom: Headroom,
    /// `None` for `MostHeadroom`, which needs no latency block and refuses one.
    pub(crate) latency: Option<(LatencyPolicy, LatencyPolicyRecord)>,
    /// Keyed by the destination's first name, as `DestinationFacts::names`
    /// spells it.
    pub(crate) series: &'a BTreeMap<String, LatencySeries>,
    /// Why no probe ran at all. D5 does not accept the CLI's own location as a
    /// vantage point for somewhere else, so an origin that does not resolve to
    /// THIS host stops every measurement — and the reason has to reach each
    /// row, because «no series was taken» and «the origin was not accepted»
    /// send the reader to two different places.
    pub(crate) origin_error: Option<String>,
}

pub(crate) fn evaluate(now_unix: u64, req: &Request<'_>, facts: &[DestinationFacts]) -> Evidence {
    let Request {
        strategy,
        uses_latency,
        require_best_offer,
        ask,
        headroom,
        ..
    } = *req;
    let mut rows: Vec<DestinationRow> = Vec::new();
    let policy = req.latency.as_ref().map(|(p, _)| *p);

    for d in facts {
        let mut nodes: BTreeMap<String, NodeVerdict> = BTreeMap::new();
        let verdict = destination_verdict(now_unix, req, d, &mut nodes);
        // The round trip is judged for every destination, including an excluded
        // one: «excluded for fragmentation, and it was also the fastest» is a
        // sentence an operator can act on, and judging only the candidates
        // would hide it.
        let name = d.names.first().cloned().unwrap_or_default();
        let unmeasured = |reason: String| LatencyVerdict::Unknown {
            reason,
            attempts: 0,
            failures: 0,
            samples: 0,
        };
        let latency = match (policy, req.origin_error.as_deref(), req.series.get(&name)) {
            (None, _, _) => unmeasured("this strategy orders by no measured round trip".into()),
            (Some(_), Some(why), _) => unmeasured(format!(
                "the origin was not accepted, so nothing was probed: {why}"
            )),
            (Some(_), None, None) => unmeasured("no series was taken for this destination".into()),
            (Some(p), None, Some(series)) => judge_series(series, p, now_unix),
        };
        rows.push(DestinationRow {
            names: d.names.clone(),
            identity: d.identity.clone(),
            namespace: d.namespace.clone(),
            taken_unix: d.taken_unix,
            verdict,
            latency,
            country: d.country.clone(),
            nodes,
        });
    }

    let indeterminate: Vec<String> = rows
        .iter()
        .filter(|r| matches!(r.verdict, DestinationVerdict::Indeterminate(_)))
        .flat_map(|r| r.names.clone())
        .collect();

    // The baseline is judged by the SAME `judge_series` as every destination:
    // a reference that is short, stale or lossy is not a baseline, and a second
    // code path here could decide otherwise.
    let baseline_p95 = match (policy, req.latency.as_ref()) {
        (Some(p), Some((_, rec))) => rec
            .baseline_ref
            .as_deref()
            .and_then(|name| req.series.get(name))
            .and_then(|series| judge_series(series, p, now_unix).p95()),
        _ => None,
    };

    let candidates: Vec<Candidate<'_>> = rows
        .iter()
        .filter_map(|r| {
            let (margin, eligible_nodes) = r.verdict.score()?;
            Some(Candidate {
                names: &r.names,
                margin,
                eligible_nodes,
                latency: &r.latency,
            })
        })
        .collect();

    let outcome = if candidates.is_empty() {
        Outcome::NoEligibleDestination
    } else if require_best_offer && !indeterminate.is_empty() {
        Outcome::WithheldForIndeterminate(indeterminate)
    } else {
        rank(
            strategy,
            uses_latency,
            req.latency
                .as_ref()
                .and_then(|(_, rec)| rec.baseline_ref.as_deref()),
            baseline_p95,
            policy.unwrap_or(LatencyPolicy {
                max_ms: None,
                tolerance_ms: None,
                window_seconds: 0,
                min_samples: 0,
                max_age_seconds: 0,
                max_failure_ratio: 1.0,
            }),
            candidates,
        )
    };

    Evidence {
        evidence_version: EVIDENCE_VERSION,
        taken_unix: now_unix,
        strategy: strategy.to_string(),
        operational_margin_percent: headroom.operational_margin_percent,
        inventory_max_age_seconds: headroom.inventory_max_age_seconds,
        latency_policy: req.latency.as_ref().map(|(_, rec)| rec.clone()),
        ask: ask.clone(),
        residency: req.residency.clone(),
        outcome,
        destinations: rows,
    }
}

/// One destination's verdict, filling in every node's.
fn destination_verdict(
    now_unix: u64,
    req: &Request<'_>,
    d: &DestinationFacts,
    nodes: &mut BTreeMap<String, NodeVerdict>,
) -> DestinationVerdict {
    let (ask, headroom) = (req.ask, req.headroom);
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
    // D7: residency is applied **before any consultation** — before the quota,
    // before a node is scored, and (in F4b) before any operator is asked. A
    // destination in a forbidden country is not «eligible but excluded later»;
    // it never enters the ranking at all.
    match cat::residency_bar(req.residency.as_ref(), &d.country, req.african_countries) {
        Some(cat::ResidencyBar::Excluded(why)) => return DestinationVerdict::Excluded(why),
        Some(cat::ResidencyBar::Indeterminate(why)) => {
            return DestinationVerdict::Indeterminate(why)
        }
        None => {}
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
    out.push_str("DESTINATION\tNAMESPACE\tCOUNTRY\tVERDICT\tMARGIN\tP95\tBINDING\tNODES\n");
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
        // The P95 column prints the figure, or the word `unknown` — never an
        // empty cell, which would read as «fast», and never a dash, which would
        // read as «not applicable». The REASON is not repeated in the cell: one
        // refused origin put the same two-line sentence in every row and made
        // the table unreadable, measured against the real binary. It is printed
        // once below, grouped by the destinations that share it.
        let p95 = match &row.latency {
            LatencyVerdict::Measured { p95_ms, .. } => format!("{p95_ms:.1} ms"),
            LatencyVerdict::Unknown { .. } => "unknown".to_string(),
        };
        // The COUNTRY column prints the code, or `unknown` — for the same
        // reason the P95 column does. The REASON a country is unknown is not
        // repeated per row either: with no labelled node it is the same
        // sentence for every destination, which is what made the first F3
        // table unreadable. It is printed once below.
        let country = match &row.country {
            cat::CountryOf::Known { code, .. } => code.clone(),
            cat::CountryOf::Unknown { .. } => "unknown".to_string(),
        };
        out.push_str(&format!(
            "{name}\t{}\t{country}\t{verdict}\t{margin}\t{p95}\t{binding}\t{nodes}\n",
            row.namespace
        ));
    }
    // Every distinct reason there is no figure, once, with the destinations it
    // applies to. Grouped because the common case is one cause — an origin that
    // is not a vantage point, a window nobody met — shared by every row.
    let mut by_reason: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for row in &evidence.destinations {
        if let LatencyVerdict::Unknown { reason, .. } = &row.latency {
            by_reason
                .entry(reason.as_str())
                .or_default()
                .push(row.names.join(","));
        }
    }
    if !by_reason.is_empty() {
        out.push('\n');
        for (reason, who) in &by_reason {
            out.push_str(&format!("p95 unknown for {}: {reason}\n", who.join(", ")));
        }
    }

    // The same grouping for the country, and for the same reason.
    let mut country_reasons: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for row in &evidence.destinations {
        if let cat::CountryOf::Unknown { reason } = &row.country {
            country_reasons
                .entry(reason.as_str())
                .or_default()
                .push(row.names.join(","));
        }
    }
    if !country_reasons.is_empty() {
        out.push('\n');
        for (reason, who) in &country_reasons {
            out.push_str(&format!(
                "country unknown for {}: {reason}\n",
                who.join(", ")
            ));
        }
    }

    // The effective policy, printed whenever there is one: «excluded by
    // residency» is a sentence the reader can only act on next to the policy
    // that excluded it, and the policy is an INTERSECTION of two documents —
    // so «I did not ask for that» is answered here rather than in a support
    // thread (ADR-0141 D7).
    if let Some(r) = &evidence.residency {
        out.push('\n');
        out.push_str(&format!("residency in force: {}\n", r.sources.join("; ")));
    }

    out.push('\n');
    out.push_str(&match &evidence.outcome {
        Outcome::Chosen { destination, by } => format!("chosen: {destination} — {by}\n"),
        Outcome::LatencySelectionRefused { strategy, reasons } => format!(
            "no choice: '{strategy}' orders by a measured round trip and not one usable \
             figure survived, so selection by latency is refused rather than guessed \
             (ADR-0141 D5):\n{}\n",
            reasons
                .iter()
                .map(|r| format!("  - {r}"))
                .collect::<Vec<_>>()
                .join("\n")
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

// ===== ADR-0141 F3: latency, D4 and D5 =====

/// How long a measured figure stays usable, which D4 requires every figure to
/// carry. Not a default of this module: it comes from `policy.latency`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LatencyPolicy {
    pub(crate) max_ms: Option<f64>,
    pub(crate) tolerance_ms: Option<f64>,
    pub(crate) window_seconds: u64,
    pub(crate) min_samples: u32,
    pub(crate) max_age_seconds: u64,
    pub(crate) max_failure_ratio: f64,
}

/// One series of round trips to one destination, as the probe took it.
///
/// `samples_ms` is every SUCCESSFUL attempt; `attempts` counts them all. D5
/// requires attempts, failures, the sample count, the hour and the validity to
/// be recorded, so all five are fields and none is derived at print time.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LatencySeries {
    /// What was probed, written down because D5 compares «only like with like»
    /// and an endpoint is half of what makes two figures comparable.
    pub(crate) endpoint: String,
    /// Where it was probed from, in ADR-0115's vocabulary. The other half.
    pub(crate) origin: String,
    pub(crate) metric: String,
    pub(crate) attempts: u32,
    pub(crate) failures: u32,
    /// The successful round trips, in milliseconds, ASCENDING.
    pub(crate) samples_ms: Vec<f64>,
    pub(crate) taken_unix: u64,
    /// How long the whole series took to collect, in seconds. This is what
    /// `windowSeconds` is compared against: D5 says comparisons are made within
    /// «the same window», and a series collected over an hour is not a
    /// measurement of one.
    pub(crate) span_seconds: u64,
}

/// What a series is worth to a decision (D4's three states, of which F3
/// produces two).
///
/// There is deliberately no `Estimated` variant. D4 names it, and D5 says what
/// would produce one — «a regional approximation is labelled as one and ranked
/// separately» — which is a thing F3 does not do: it never infers a round trip
/// from geography, so it never derives a figure, so it has nothing to label.
/// A variant nobody constructs would read as a state this phase can reach.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", tag = "state", content = "detail")]
pub(crate) enum LatencyVerdict {
    Measured {
        p95_ms: f64,
        samples: u32,
        attempts: u32,
        failures: u32,
        failure_ratio: f64,
        taken_unix: u64,
        /// When this figure stops being usable. D4: reading the record back
        /// reports the expiry rather than letting it become stale advice.
        expires_unix: u64,
        endpoint: String,
        origin: String,
    },
    /// Measured and not usable, or not measured at all. The reason is the whole
    /// value of this variant: D5 forbids degrading to a guess, so the only
    /// thing left to give is why.
    Unknown {
        reason: String,
        attempts: u32,
        failures: u32,
        samples: u32,
    },
}

impl LatencyVerdict {
    pub(crate) fn p95(&self) -> Option<f64> {
        match self {
            LatencyVerdict::Measured { p95_ms, .. } => Some(*p95_ms),
            LatencyVerdict::Unknown { .. } => None,
        }
    }
    fn why(&self) -> Option<&str> {
        match self {
            LatencyVerdict::Unknown { reason, .. } => Some(reason),
            LatencyVerdict::Measured { .. } => None,
        }
    }
}

/// `p95` at position `ceil(0.95 × N)` of the ascending series, counting from 1
/// (D5, in those words).
///
/// Written as a function of its own because the off-by-one has three plausible
/// spellings and only one of them is the decision: with `N = 20`,
/// `ceil(0.95 × 20) = 19`, so the answer is the **19th** sample, which is index
/// 18. A zero-based `ceil` would give the 20th and quietly report the worst
/// attempt as the 95th percentile.
pub(crate) fn p95_of(ascending: &[f64]) -> Option<f64> {
    if ascending.is_empty() {
        return None;
    }
    let n = ascending.len() as f64;
    let pos = (0.95 * n).ceil().max(1.0) as usize;
    ascending.get(pos - 1).copied()
}

/// Whether a series may decide anything (D5's three bars, in the order the
/// reader is owed them).
pub(crate) fn judge_series(
    series: &LatencySeries,
    policy: LatencyPolicy,
    now_unix: u64,
) -> LatencyVerdict {
    let samples = series.samples_ms.len() as u32;
    let unknown = |reason: String| LatencyVerdict::Unknown {
        reason,
        attempts: series.attempts,
        failures: series.failures,
        samples,
    };

    // 1. Enough SUCCESSES — D5 says successes, not attempts, and the difference
    //    is the whole point: thirty attempts of which twenty-nine failed is one
    //    sample, and one sample has no 95th percentile.
    if samples < policy.min_samples {
        return unknown(format!(
            "{samples} successful sample(s) of {} attempt(s), and this policy needs {}",
            series.attempts, policy.min_samples
        ));
    }
    // 2. The failure ratio, over ATTEMPTS.
    let ratio = if series.attempts == 0 {
        0.0
    } else {
        f64::from(series.failures) / f64::from(series.attempts)
    };
    if ratio > policy.max_failure_ratio {
        return unknown(format!(
            "{} of {} attempt(s) failed ({:.1} %), past the {:.1} % this policy allows",
            series.failures,
            series.attempts,
            ratio * 100.0,
            policy.max_failure_ratio * 100.0
        ));
    }
    // 3. The window — `windowSeconds`, which D5 makes part of what two figures
    //    have to share to be comparable at all. A series spread wider than the
    //    window is not one measurement of a path, it is several averaged, and
    //    this check is what stops the field from being declared, validated,
    //    recorded and honoured by nothing. `clippy` found it unread, which is
    //    the same defect `headroom` and `policy.residency` had.
    if series.span_seconds > policy.window_seconds {
        return unknown(format!(
            "the series was collected over {}s, wider than the {}s window this policy \
             compares within",
            series.span_seconds, policy.window_seconds
        ));
    }
    // 4. The age. `saturating_sub` for the same reason the inventory check uses
    //    it: a clock ahead of ours must not wrap into «fresh».
    let age = now_unix.saturating_sub(series.taken_unix);
    if age > policy.max_age_seconds {
        return unknown(format!(
            "the series is {age}s old, past the {}s this policy allows",
            policy.max_age_seconds
        ));
    }
    let Some(p95_ms) = p95_of(&series.samples_ms) else {
        return unknown("the series holds no sample".into());
    };
    LatencyVerdict::Measured {
        p95_ms,
        samples,
        attempts: series.attempts,
        failures: series.failures,
        failure_ratio: ratio,
        taken_unix: series.taken_unix,
        expires_unix: series.taken_unix + policy.max_age_seconds,
        endpoint: series.endpoint.clone(),
        origin: series.origin.clone(),
    }
}

/// One candidate as the ranking sees it: a destination that already holds the
/// request on headroom (D6) and may or may not have a usable round trip (D5).
struct Candidate<'a> {
    names: &'a [String],
    margin: f64,
    eligible_nodes: usize,
    latency: &'a LatencyVerdict,
}

impl Candidate<'_> {
    fn name(&self) -> String {
        self.names.first().cloned().unwrap_or_default()
    }
}

/// The three criteria every ordering of this Kind ends on, in order: the larger
/// margin, the lower p95, then the stable identifier.
///
/// The ADR's rule is that **every ordering ends on a stable identifier**, so
/// this is a total order and two runs over one set of facts cannot disagree.
fn by_margin_then_p95_then_name(a: &Candidate, b: &Candidate) -> std::cmp::Ordering {
    b.margin
        .partial_cmp(&a.margin)
        .unwrap_or(std::cmp::Ordering::Equal)
        .then_with(|| {
            match (a.latency.p95(), b.latency.p95()) {
                (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal),
                // A candidate with no usable figure never sorts ahead of one
                // that has one on this criterion; it got here only because the
                // strategy does not order by latency at all.
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            }
        })
        .then_with(|| a.names.cmp(b.names))
}

/// What the strategy concluded over the candidates.
fn rank(
    strategy: &str,
    uses_latency: bool,
    baseline_ref: Option<&str>,
    baseline_p95: Option<f64>,
    policy: LatencyPolicy,
    mut candidates: Vec<Candidate<'_>>,
) -> Outcome {
    if candidates.is_empty() {
        return Outcome::NoEligibleDestination;
    }
    if !uses_latency {
        // `MostHeadroom`: D6 is the whole of the ordering, and the number of
        // eligible nodes breaks a tie before the identifier does.
        candidates.sort_by(|a, b| {
            b.margin
                .partial_cmp(&a.margin)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(b.eligible_nodes.cmp(&a.eligible_nodes))
                .then(a.names.cmp(b.names))
        });
        return Outcome::Chosen {
            destination: candidates[0].name(),
            by: format!("{strategy}: the largest residual margin"),
        };
    }

    // ---- the three strategies that order by a measured round trip ----
    //
    // A candidate with no usable figure cannot be SELECTED BY LATENCY. It is
    // not dropped from the record — its reason is in its row — but it is not
    // ranked here, because ranking it would mean comparing a figure against its
    // absence, which is the guess D5 forbids.
    let mut refused: Vec<String> = Vec::new();
    let (mut measured, unmeasured): (Vec<Candidate>, Vec<Candidate>) = candidates
        .into_iter()
        .partition(|c| c.latency.p95().is_some());
    for c in &unmeasured {
        refused.push(format!(
            "{}: {}",
            c.name(),
            c.latency.why().unwrap_or("no figure")
        ));
    }
    if measured.is_empty() {
        return Outcome::LatencySelectionRefused {
            strategy: strategy.to_string(),
            reasons: refused,
        };
    }

    // Any declared limit is applied BEFORE ordering, never as a tie-break
    // (the ADR says so in those words).
    if let Some(max_ms) = policy.max_ms {
        let (inside, outside): (Vec<Candidate>, Vec<Candidate>) = measured
            .into_iter()
            .partition(|c| c.latency.p95().is_some_and(|p| p <= max_ms));
        for c in &outside {
            refused.push(format!(
                "{}: p95 {:.1} ms is past the {max_ms} ms limit",
                c.name(),
                c.latency.p95().unwrap_or_default()
            ));
        }
        measured = inside;
        if measured.is_empty() {
            return Outcome::LatencySelectionRefused {
                strategy: strategy.to_string(),
                reasons: refused,
            };
        }
    }

    // `MatchBaseline` needs a baseline that is itself measured, **under the
    // same conditions**. So `baselineRef` names a reference that is probed by
    // this same invocation, from the same origin, with the same metric and the
    // same window — and it is NOT one of the destinations: in the ADR's own
    // worked example the baseline is 18 ms while the destinations measure 12,
    // 20 and 22, so a reading that required it to be among them could not
    // express the example it exists for. A reference whose own series is
    // missing, short, too old or too lossy refuses the selection rather than
    // supplying a number from somewhere else.
    if strategy == "MatchBaseline" {
        let Some(want) = baseline_ref else {
            return Outcome::LatencySelectionRefused {
                strategy: strategy.to_string(),
                reasons: vec!["the policy names no baselineRef".into()],
            };
        };
        let Some(base) = baseline_p95 else {
            refused.push(format!(
                "baselineRef '{want}' has no usable figure of its own, so there is nothing to \
                 compare against under the same conditions"
            ));
            return Outcome::LatencySelectionRefused {
                strategy: strategy.to_string(),
                reasons: refused,
            };
        };
        let tolerance = policy.tolerance_ms.unwrap_or(0.0);
        let limit = policy
            .max_ms
            .map_or(base + tolerance, |m| m.min(base + tolerance));
        let (inside, outside): (Vec<Candidate>, Vec<Candidate>) = measured
            .into_iter()
            .partition(|c| c.latency.p95().is_some_and(|p| p <= limit));
        for c in &outside {
            refused.push(format!(
                "{}: p95 {:.1} ms is past the {limit:.1} ms this baseline permits",
                c.name(),
                c.latency.p95().unwrap_or_default()
            ));
        }
        if inside.is_empty() {
            return Outcome::LatencySelectionRefused {
                strategy: strategy.to_string(),
                reasons: refused,
            };
        }
        let mut inside = inside;
        inside.sort_by(by_margin_then_p95_then_name);
        return Outcome::Chosen {
            destination: inside[0].name(),
            by: format!(
                "MatchBaseline: within {limit:.1} ms (baseline {base:.1} ms + {tolerance} ms), \
                 the larger evidenced margin"
            ),
        };
    }

    if strategy == "Balanced" {
        let tolerance = policy.tolerance_ms.unwrap_or(0.0);
        let lowest = measured
            .iter()
            .filter_map(|c| c.latency.p95())
            .fold(f64::INFINITY, f64::min);
        let boundary = lowest + tolerance;
        let (group, outside): (Vec<Candidate>, Vec<Candidate>) = measured
            .into_iter()
            .partition(|c| c.latency.p95().is_some_and(|p| p <= boundary));
        for c in &outside {
            // The case the ADR says a reviewer should check: the largest margin
            // can sit OUTSIDE the group, and the group boundary is what keeps
            // it out. Saying so is why the reason names the boundary.
            refused.push(format!(
                "{}: p95 {:.1} ms is outside the {boundary:.1} ms group (lowest {lowest:.1} ms \
                 + {tolerance} ms), however large its margin",
                c.name(),
                c.latency.p95().unwrap_or_default()
            ));
        }
        let mut group = group;
        group.sort_by(by_margin_then_p95_then_name);
        return Outcome::Chosen {
            destination: group[0].name(),
            by: format!(
                "Balanced: inside the {boundary:.1} ms group (lowest {lowest:.1} ms + \
                 {tolerance} ms), the larger margin"
            ),
        };
    }

    // `LowestLatency`: minimise p95 within the limit already applied.
    measured.sort_by(|a, b| {
        a.latency
            .p95()
            .unwrap_or(f64::INFINITY)
            .partial_cmp(&b.latency.p95().unwrap_or(f64::INFINITY))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| by_margin_then_p95_then_name(a, b))
    });
    // A TIE at the top: the two fastest measured the same, so the round trip
    // did not decide between them and saying it did would be a claim the
    // measurement does not support. The ordering continues on the criteria the
    // ADR documents — the larger margin, then the stable identifier — and the
    // record says latency tied.
    let tied = measured.len() > 1 && measured[0].latency.p95() == measured[1].latency.p95();
    let at = measured[0].latency.p95().unwrap_or_default();
    if tied {
        let mut equals: Vec<Candidate> = measured
            .into_iter()
            .filter(|c| c.latency.p95() == Some(at))
            .collect();
        equals.sort_by(by_margin_then_p95_then_name);
        return Outcome::Chosen {
            destination: equals[0].name(),
            by: format!(
                "LowestLatency: {} destination(s) tied at p95 {at:.1} ms, so the round trip \
                 selected none of them and the larger margin did",
                equals.len()
            ),
        };
    }
    Outcome::Chosen {
        destination: measured[0].name(),
        by: format!("LowestLatency: the lowest p95, {at:.1} ms"),
    }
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
            // Unknown by default, which is what the engine resolves to for an
            // unlabelled cluster. Every F2/F3 test declares no residency, and
            // with no policy in force an unknown country bars nothing.
            country: cat::CountryOf::Unknown {
                reason: "no node carries a region label".into(),
            },
            read_error: None,
        }
    }

    /// The same destination, placed in a country.
    fn dest_in(name: &str, country: &str, nodes: Vec<NodeFacts>) -> DestinationFacts {
        DestinationFacts {
            country: cat::CountryOf::Known {
                code: country.into(),
                source: "<root>/compute-sites.json, region 'r'".into(),
            },
            ..dest(name, nodes)
        }
    }

    /// The 54 African states, read from the file the release ships, and leaked
    /// once so a `Request` can borrow it for the whole test module.
    fn african() -> &'static BTreeSet<String> {
        static SET: std::sync::OnceLock<BTreeSet<String>> = std::sync::OnceLock::new();
        SET.get_or_init(|| {
            cat::shipped()
                .expect("the shipped catalogue")
                .african_countries
        })
    }

    fn headroom() -> Headroom {
        Headroom {
            operational_margin_percent: 0.0,
            inventory_max_age_seconds: 120,
        }
    }

    /// A request with nothing measured: the shape every F2 test was written
    /// against, now that [`Request`] carries the latency half too.
    fn base<'a>(a: &'a Ask, series: &'a BTreeMap<String, LatencySeries>) -> Request<'a> {
        Request {
            strategy: "MostHeadroom",
            uses_latency: false,
            require_best_offer: true,
            residency: None,
            african_countries: african(),
            ask: a,
            headroom: headroom(),
            latency: None,
            series,
            origin_error: None,
        }
    }

    fn run(facts: &[DestinationFacts]) -> Evidence {
        let a = ask();
        let series = BTreeMap::new();
        evaluate(1_000, &base(&a, &series), facts)
    }

    /// The destination a decision names, or `None` when it named none.
    fn chosen(ev: &Evidence) -> Option<&str> {
        match &ev.outcome {
            Outcome::Chosen { destination, .. } => Some(destination.as_str()),
            _ => None,
        }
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
        assert_eq!(chosen(&ev), Some("b"));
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
        let ev = {
            let series = BTreeMap::new();
            let mut r = base(&unreadable, &series);
            r.strategy = "MostHeadroom";
            r.uses_latency = false;
            r.require_best_offer = true;
            r.headroom = headroom();
            evaluate(1_000, &r, &[dest("ok", vec![node("n", 0, 0)])])
        };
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

        let withheld = {
            let series = BTreeMap::new();
            let a = ask();
            let mut r = base(&a, &series);
            r.strategy = "MostHeadroom";
            r.uses_latency = false;
            r.require_best_offer = true;
            r.headroom = headroom();
            evaluate(1_000, &r, &facts)
        };
        assert_eq!(
            withheld.outcome,
            Outcome::WithheldForIndeterminate(vec!["blind".into()])
        );

        let offered = {
            let series = BTreeMap::new();
            let a = ask();
            let mut r = base(&a, &series);
            r.strategy = "MostHeadroom";
            r.uses_latency = false;
            r.require_best_offer = false;
            r.headroom = headroom();
            evaluate(1_000, &r, &facts)
        };
        assert_eq!(chosen(&offered), Some("b"));
    }

    /// D5, in the words it is written in: expired, insufficient or off-path
    /// evidence **prevents selection by latency** and never degrades to a
    /// guess. With no series at all, the three latency strategies refuse and
    /// name the destination and the reason, one line each.
    #[test]
    fn a_latency_strategy_with_no_usable_figure_refuses_and_says_why() {
        let ev = {
            let series = BTreeMap::new();
            let a = ask();
            let mut r = base(&a, &series);
            r.strategy = "LowestLatency";
            r.uses_latency = true;
            r.require_best_offer = false;
            r.headroom = headroom();
            evaluate(1_000, &r, &[dest("b", vec![node("b-1", 1000, GI)])])
        };
        match ev.outcome {
            Outcome::LatencySelectionRefused {
                ref strategy,
                ref reasons,
            } => {
                assert_eq!(strategy, "LowestLatency");
                assert!(
                    reasons
                        .iter()
                        .any(|r| r.contains("b:") && r.contains("no measured round trip")),
                    "the refusal names the destination and why: {reasons:?}"
                );
            }
            other => panic!("a latency strategy with no figure must refuse, got {other:?}"),
        }
        assert!(render_table(&ev).contains("selection by latency is refused"));
    }

    /// The margin is held back from `allocatable` and not from the remainder.
    /// Measured here because the two readings differ by exactly the amount an
    /// operator thought they had reserved: with a 25 % margin on a 4000m node
    /// whose Pods already request 1000m, 2000m is free for a 1000m request and
    /// the score is 25 %, not the 50 % of the same node with no margin.
    #[test]
    fn the_operational_margin_comes_off_allocatable() {
        let ev = {
            let series = BTreeMap::new();
            let a = ask();
            let mut r = base(&a, &series);
            r.strategy = "MostHeadroom";
            r.uses_latency = false;
            r.require_best_offer = false;
            r.headroom = Headroom {
                operational_margin_percent: 25.0,
                inventory_max_age_seconds: 120,
            };
            evaluate(1_000, &r, &[dest("b", vec![node("b-1", 1000, GI)])])
        };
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
        let ev = {
            let series = BTreeMap::new();
            let mut r = base(&gpu, &series);
            r.strategy = "MostHeadroom";
            r.uses_latency = false;
            r.require_best_offer = false;
            r.headroom = headroom();
            evaluate(1_000, &r, &[dest("b", vec![node("b-1", 0, 0)])])
        };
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

        let ev = {
            let series = BTreeMap::new();
            let mut r = base(&wanted_label, &series);
            r.strategy = "MostHeadroom";
            r.uses_latency = false;
            r.require_best_offer = false;
            r.headroom = headroom();
            evaluate(
                1_000,
                &r,
                &[dest(
                    "d",
                    vec![not_ready, cordoned, tainted, preferred, node("plain", 0, 0)],
                )],
            )
        };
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
        assert_eq!(chosen(&run(&facts)), Some("alpha"));
    }

    /// The number of eligible nodes breaks a tie before the identifier does.
    #[test]
    fn a_tie_on_margin_prefers_the_destination_with_more_eligible_nodes() {
        let facts = vec![
            dest("zulu", vec![node("z-1", 1000, GI), node("z-2", 1000, GI)]),
            dest("alpha", vec![node("a-1", 1000, GI)]),
        ];
        assert_eq!(chosen(&run(&facts)), Some("zulu"));
    }
    // ---- ADR-0141 F3: latency (D4, D5) ----

    /// A series of `n` samples all at `ms`, taken now, with no failures.
    fn series_at(ms: f64, n: u32) -> LatencySeries {
        LatencySeries {
            endpoint: "api:6443".into(),
            origin: "zone=luanda-a".into(),
            metric: "tcpConnectP95".into(),
            attempts: n,
            failures: 0,
            samples_ms: vec![ms; n as usize],
            taken_unix: 1_000,
            span_seconds: 1,
        }
    }

    fn latency_policy(
        max_ms: Option<f64>,
        tolerance_ms: Option<f64>,
        baseline: Option<&str>,
    ) -> (LatencyPolicy, LatencyPolicyRecord) {
        (
            LatencyPolicy {
                max_ms,
                tolerance_ms,
                window_seconds: 300,
                min_samples: 30,
                max_age_seconds: 60,
                max_failure_ratio: 0.05,
            },
            LatencyPolicyRecord {
                metric: "tcpConnectP95".into(),
                max_ms,
                tolerance_ms,
                baseline_ref: baseline.map(str::to_string),
                window_seconds: 300,
                min_samples: 30,
                max_age_seconds: 60,
                max_failure_ratio: 0.05,
            },
        )
    }

    /// `p95` at `ceil(0.95 × N)`, counting from 1 — D5's words, and the
    /// off-by-one that has three plausible spellings.
    ///
    /// With N = 20 the answer is the **19th** sample. A zero-based `ceil` would
    /// give the 20th and report the slowest attempt as the 95th percentile,
    /// which is the reading that makes a healthy destination look like a sick
    /// one.
    #[test]
    fn p95_is_the_ceil_of_0_95_n_counting_from_one() {
        let twenty: Vec<f64> = (1..=20).map(f64::from).collect();
        assert_eq!(p95_of(&twenty), Some(19.0));
        let ten: Vec<f64> = (1..=10).map(f64::from).collect();
        assert_eq!(p95_of(&ten), Some(10.0));
        assert_eq!(p95_of(&[7.0]), Some(7.0));
        assert_eq!(p95_of(&[]), None);
    }

    /// The baseline example of the ADR, both ways: a baseline of 18 ms and a
    /// tolerance of 3, with A at 12, B at 20 and the larger margin, C at 22.
    /// `LowestLatency` chooses **A**; `MatchBaseline` admits A and B and
    /// chooses **B**; C is outside the 21 ms that policy permits.
    #[test]
    fn the_baseline_example_chooses_a_by_latency_and_b_by_baseline() {
        // B carries the larger margin, which is what makes the two strategies
        // answer differently — with equal margins they would both pick A.
        let facts = vec![
            dest("a", vec![node("a-1", 2000, 2 * GI)]),
            dest("b", vec![node("b-1", 1000, GI)]),
            dest("c", vec![node("c-1", 1000, GI)]),
        ];
        let series = BTreeMap::from([
            ("a".to_string(), series_at(12.0, 30)),
            ("b".to_string(), series_at(20.0, 30)),
            ("c".to_string(), series_at(22.0, 30)),
            ("current-app".to_string(), series_at(18.0, 30)),
        ]);
        let a = ask();

        let mut lowest = base(&a, &series);
        lowest.strategy = "LowestLatency";
        lowest.uses_latency = true;
        lowest.require_best_offer = false;
        lowest.latency = Some(latency_policy(Some(25.0), None, None));
        let ev = evaluate(1_000, &lowest, &facts);
        assert_eq!(chosen(&ev), Some("a"), "{:?}", ev.outcome);

        let mut matched = base(&a, &series);
        matched.strategy = "MatchBaseline";
        matched.uses_latency = true;
        matched.require_best_offer = false;
        matched.latency = Some(latency_policy(Some(25.0), Some(3.0), Some("current-app")));
        let ev = evaluate(1_000, &matched, &facts);
        assert_eq!(chosen(&ev), Some("b"), "{:?}", ev.outcome);
        match &ev.outcome {
            Outcome::Chosen { by, .. } => assert!(
                by.contains("21.0 ms") && by.contains("baseline 18.0 ms"),
                "the record says what admitted it: {by}"
            ),
            other => panic!("{other:?}"),
        }
        // C is out, and the row says by how much rather than just «excluded».
        assert!(
            render_table(&ev).contains("22.0 ms"),
            "C's figure is printed even though it lost"
        );
    }

    /// The `Balanced` example of the ADR, which is the case it says a reviewer
    /// should check: A at 12 ms with a 20 % margin, X at 14 with 45 %, C at 16
    /// with 70 %. The group is everything at or below 15 ms, so **C is out of
    /// the group despite having the largest margin**, and `Balanced` chooses X.
    /// Drop A to 10 ms and the group becomes A alone, so it chooses A.
    #[test]
    fn the_balanced_example_keeps_the_largest_margin_out_of_the_group() {
        // Margins: a-1 leaves 25 %, x-1 leaves 50 %, c-1 leaves 75 %.
        let facts = vec![
            dest("a", vec![node("a-1", 2000, 2 * GI)]),
            dest("x", vec![node("x-1", 1000, GI)]),
            dest("c", vec![node("c-1", 0, 0)]),
        ];
        let a = ask();
        let mut series = BTreeMap::from([
            ("a".to_string(), series_at(12.0, 30)),
            ("x".to_string(), series_at(14.0, 30)),
            ("c".to_string(), series_at(16.0, 30)),
        ]);

        let mut r = base(&a, &series);
        r.strategy = "Balanced";
        r.uses_latency = true;
        r.require_best_offer = false;
        r.latency = Some(latency_policy(Some(25.0), Some(3.0), None));
        let ev = evaluate(1_000, &r, &facts);
        assert_eq!(chosen(&ev), Some("x"), "{:?}", ev.outcome);

        // A at 10 ms: the group becomes everything at or below 13 ms, which is
        // A alone, and nothing is created at X.
        series.insert("a".to_string(), series_at(10.0, 30));
        let mut r = base(&a, &series);
        r.strategy = "Balanced";
        r.uses_latency = true;
        r.require_best_offer = false;
        r.latency = Some(latency_policy(Some(25.0), Some(3.0), None));
        let ev = evaluate(1_000, &r, &facts);
        assert_eq!(chosen(&ev), Some("a"), "{:?}", ev.outcome);
    }

    /// The five cases of F3's gate, each refusing selection **by latency**
    /// rather than degrading to an estimate. Written as one test over five
    /// fixtures so that a case silently stopping at the first `return` cannot
    /// pass.
    #[test]
    fn origin_baseline_samples_tie_and_residency_each_refuse_selection_by_latency() {
        let facts = vec![
            dest("a", vec![node("a-1", 2000, 2 * GI)]),
            dest("b", vec![node("b-1", 1000, GI)]),
        ];
        let a = ask();
        let fine = BTreeMap::from([
            ("a".to_string(), series_at(12.0, 30)),
            ("b".to_string(), series_at(20.0, 30)),
        ]);
        fn lowest<'a>(
            a: &'a Ask,
            series: &'a BTreeMap<String, LatencySeries>,
            req_best: bool,
        ) -> Request<'a> {
            Request {
                strategy: "LowestLatency",
                uses_latency: true,
                require_best_offer: req_best,
                residency: None,
                african_countries: african(),
                ask: a,
                headroom: Headroom {
                    operational_margin_percent: 0.0,
                    inventory_max_age_seconds: 120,
                },
                latency: Some(latency_policy(Some(25.0), None, None)),
                series,
                origin_error: None,
            }
        }

        // 1. An origin that is not a vantage point: nothing was probed, and
        //    every row says so rather than saying «no series».
        let empty = BTreeMap::new();
        let mut r = lowest(&a, &empty, false);
        r.origin_error = Some("this node declares zone 'lisbon-a'".into());
        let ev = evaluate(1_000, &r, &facts);
        match &ev.outcome {
            Outcome::LatencySelectionRefused { reasons, .. } => assert!(
                reasons
                    .iter()
                    .all(|x| x.contains("the origin was not accepted")),
                "{reasons:?}"
            ),
            other => panic!("an unusable origin must refuse: {other:?}"),
        }

        // 2. A baseline whose own series is expired.
        let mut stale = fine.clone();
        let mut old = series_at(18.0, 30);
        old.taken_unix = 1; // 999 s before `now`, past the 60 s window
        stale.insert("current-app".to_string(), old);
        let mut r = base(&a, &stale);
        r.strategy = "MatchBaseline";
        r.uses_latency = true;
        r.require_best_offer = false;
        r.latency = Some(latency_policy(Some(25.0), Some(3.0), Some("current-app")));
        let ev = evaluate(1_000, &r, &facts);
        match &ev.outcome {
            Outcome::LatencySelectionRefused { reasons, .. } => assert!(
                reasons
                    .iter()
                    .any(|x| x.contains("baselineRef 'current-app' has no usable figure")),
                "{reasons:?}"
            ),
            other => panic!("an expired baseline must refuse: {other:?}"),
        }

        // 3. Too few successes: twenty-nine of the thirty the policy needs.
        let short = BTreeMap::from([
            ("a".to_string(), series_at(12.0, 29)),
            ("b".to_string(), series_at(20.0, 29)),
        ]);
        let ev = evaluate(1_000, &lowest(&a, &short, false), &facts);
        match &ev.outcome {
            Outcome::LatencySelectionRefused { reasons, .. } => assert!(
                reasons
                    .iter()
                    .all(|x| x.contains("29 successful sample(s)") && x.contains("needs 30")),
                "{reasons:?}"
            ),
            other => panic!("too few samples must refuse: {other:?}"),
        }

        // 4. A tie: both measured 12 ms, so the round trip selected neither and
        //    the larger margin did. The decision stands and says which.
        //
        //    `b` wins, and that is the whole proof: `a` sorts first by name and
        //    `b` has the larger margin (its node leaves 50 % against a's 25 %),
        //    so a tie resolved by the identifier would have answered `a`. This
        //    assertion was written expecting `a` and the test corrected it.
        let tied = BTreeMap::from([
            ("a".to_string(), series_at(12.0, 30)),
            ("b".to_string(), series_at(12.0, 30)),
        ]);
        let ev = evaluate(1_000, &lowest(&a, &tied, false), &facts);
        assert_eq!(chosen(&ev), Some("b"), "{:?}", ev.outcome);
        match &ev.outcome {
            Outcome::Chosen { by, .. } => assert!(
                by.contains("tied at p95 12.0 ms") && by.contains("the larger margin did"),
                "a tie must not read as «latency chose it»: {by}"
            ),
            other => panic!("{other:?}"),
        }

        // 5. A residency policy over destinations whose country nobody has
        //    mapped. F3 reported this as «ADR-0141 F4 brings the data»; F4a
        //    brings it, and the answer is still indeterminate — but now because
        //    THIS cluster carries no region label, which is a sentence the
        //    operator can act on. What it must never become is eligible.
        let cat::Intersection::Policy(policy) = cat::intersect(None, None, &["AO".to_string()])
        else {
            panic!("a request that lists AO is a policy");
        };
        let mut r = lowest(&a, &fine, false);
        r.residency = Some(policy.clone());
        let ev = evaluate(1_000, &r, &facts);
        assert!(
            ev.destinations.iter().all(|d| matches!(
                &d.verdict,
                DestinationVerdict::Indeterminate(w)
                    if w.contains("is in force") && w.contains("region label")
            )),
            "{:?}",
            ev.destinations
                .iter()
                .map(|d| &d.verdict)
                .collect::<Vec<_>>()
        );
        assert_eq!(ev.outcome, Outcome::NoEligibleDestination);
        assert_eq!(ev.residency, Some(policy), "the record carries the policy");

        // 6. The same policy over destinations that ARE placed: AO is allowed
        //    and ZA is not, so the decision is taken among what residency left,
        //    and the excluded row names the country and the file it came from.
        //    This is the half F2 and F3 could not do at all.
        let placed = vec![
            dest_in("a", "AO", vec![node("a-1", 1_000, GI)]),
            dest_in("b", "ZA", vec![node("b-1", 500, GI)]),
        ];
        let series = BTreeMap::from([
            ("a".to_string(), series_at(20.0, 30)),
            ("b".to_string(), series_at(12.0, 30)),
        ]);
        let mut r = lowest(&a, &series, false);
        r.residency = Some(
            match cat::intersect(None, Some("AF"), &["AO".to_string()]) {
                cat::Intersection::Policy(p) => p,
                other => panic!("{other:?}"),
            },
        );
        let ev = evaluate(1_000, &r, &placed);
        assert_eq!(
            chosen(&ev),
            Some("a"),
            "b is faster and in a forbidden country: {:?}",
            ev.outcome
        );
        let b = ev
            .destinations
            .iter()
            .find(|d| d.names[0] == "b")
            .expect("b is still reported");
        let DestinationVerdict::Excluded(why) = &b.verdict else {
            panic!("expected b excluded, got {:?}", b.verdict);
        };
        assert!(why.contains("country ZA"), "{why}");
        assert!(why.contains("compute-sites.json"), "{why}");
        // And it still carries its measurement: «excluded, and it was the
        // fastest» is the sentence an operator acts on.
        assert!(
            matches!(&b.latency, LatencyVerdict::Measured { p95_ms, .. } if *p95_ms == 12.0),
            "{:?}",
            b.latency
        );
    }

    /// A series that is lossy past the policy's ratio is discarded, and the
    /// reason carries both figures. D5 counts the ratio over ATTEMPTS, so
    /// thirty successes out of a hundred attempts is a 70 % failure rate and not
    /// «thirty samples, fine».
    #[test]
    fn a_lossy_series_is_discarded_and_says_both_figures() {
        let mut lossy = series_at(12.0, 30);
        lossy.attempts = 100;
        lossy.failures = 70;
        let v = judge_series(
            &lossy,
            LatencyPolicy {
                max_ms: None,
                tolerance_ms: None,
                window_seconds: 300,
                min_samples: 30,
                max_age_seconds: 60,
                max_failure_ratio: 0.05,
            },
            1_000,
        );
        match v {
            LatencyVerdict::Unknown { reason, .. } => assert!(
                reason.contains("70 of 100 attempt(s) failed (70.0 %)")
                    && reason.contains("5.0 % this policy allows"),
                "{reason}"
            ),
            other => panic!("a 70 % loss must not be measured: {other:?}"),
        }
    }

    /// `windowSeconds` is honoured and not merely recorded. A series spread
    /// wider than the window is several measurements averaged, not one
    /// measurement of a path, and D5 makes the window part of what two figures
    /// must share to be comparable at all.
    ///
    /// This check exists because `clippy` found the field **unread** — the same
    /// defect `headroom` and `policy.residency` had, a figure declared,
    /// validated, recorded and honoured by nothing.
    #[test]
    fn a_series_wider_than_the_window_is_not_one_measurement() {
        let policy = LatencyPolicy {
            max_ms: None,
            tolerance_ms: None,
            window_seconds: 300,
            min_samples: 30,
            max_age_seconds: 60,
            max_failure_ratio: 0.05,
        };
        let mut wide = series_at(12.0, 30);
        wide.span_seconds = 301;
        match judge_series(&wide, policy, 1_000) {
            LatencyVerdict::Unknown { reason, .. } => assert!(
                reason.contains("collected over 301s") && reason.contains("300s window"),
                "{reason}"
            ),
            other => panic!("a series wider than the window must not decide: {other:?}"),
        }
        // Exactly the window is inside it, which is the boundary the comparison
        // is written on: `>` and not `>=`.
        let mut edge = series_at(12.0, 30);
        edge.span_seconds = 300;
        assert!(judge_series(&edge, policy, 1_000).p95().is_some());
    }

    /// A measured figure carries its expiry, which is what D4 requires of every
    /// figure: the record states when it stops being usable instead of letting
    /// it become stale advice.
    #[test]
    fn a_measured_figure_carries_where_when_and_until_when() {
        let v = judge_series(
            &series_at(12.0, 30),
            LatencyPolicy {
                max_ms: None,
                tolerance_ms: None,
                window_seconds: 300,
                min_samples: 30,
                max_age_seconds: 60,
                max_failure_ratio: 0.05,
            },
            1_000,
        );
        match v {
            LatencyVerdict::Measured {
                p95_ms,
                taken_unix,
                expires_unix,
                endpoint,
                origin,
                ..
            } => {
                assert_eq!(p95_ms, 12.0);
                assert_eq!(taken_unix, 1_000);
                assert_eq!(expires_unix, 1_060);
                assert_eq!(endpoint, "api:6443");
                assert_eq!(origin, "zone=luanda-a");
            }
            other => panic!("{other:?}"),
        }
    }

    /// A limit is applied BEFORE ordering and never as a tie-break — the ADR
    /// says so in those words. With `maxMs: 15`, the 20 ms destination is out
    /// before anything is compared, and the reason names the limit.
    #[test]
    fn a_declared_limit_is_applied_before_ordering() {
        let facts = vec![
            dest("a", vec![node("a-1", 3000, 3 * GI)]),
            dest("b", vec![node("b-1", 0, 0)]),
        ];
        let a = ask();
        let series = BTreeMap::from([
            ("a".to_string(), series_at(12.0, 30)),
            ("b".to_string(), series_at(20.0, 30)),
        ]);
        let mut r = base(&a, &series);
        r.strategy = "LowestLatency";
        r.uses_latency = true;
        r.require_best_offer = false;
        r.latency = Some(latency_policy(Some(15.0), None, None));
        let ev = evaluate(1_000, &r, &facts);
        // B has by far the larger margin and is still out: the limit removed it
        // before the margin was ever consulted.
        assert_eq!(chosen(&ev), Some("a"), "{:?}", ev.outcome);
    }
}
