//! `kind: ComputePlacement` — ADR-0141, phase **F1**: the Kind, with NO evaluation.
//!
//! A ComputePlacement applies, is read back by the generic verbs, and **decides
//! nothing**: no kubeconfig is read, no endpoint is probed, no destination is
//! ranked. That is deliberate and it is the same shape `kind: Pipeline` F1
//! took — the Kind's refusals are what the review of F1 is about, and they are
//! reviewable without an evaluator behind them. Destinations and headroom are
//! F2, latency is F3, the external catalogue is F4.
//!
//! **No imperative `compute` verb**, by D10, which the owner decided on
//! 2026-12-14: the surface rides the generic verbs. `delonix apply -f`,
//! `plan -f`, `get computeplacements`, `describe computeplacement <name>` and
//! `delete computeplacement <name>` route here. So this adds no CLI leaf and
//! owes the documentation gates no new records. A `delonix compute` group would
//! have needed `main.rs`, which the write policy does not open.
//!
//! What F1 *does* carry is the validation, because that is where the ADR's
//! decisions become code that refuses:
//!
//! - **D1** — the Kind decides and never creates. A spec that asks for an
//!   actuation (`create`, `apply`, `actuate`) is refused BY NAME rather than
//!   ignored, so a manifest written against the rejected branch (b) of D1 fails
//!   loudly instead of silently doing half of what it says.
//! - **D2** — `runtime` and `node` belong to ADR-0133's `placement:` block on a
//!   `DatabaseServer`, which is a different axis: *what it runs on*, not *which
//!   destination*. Both are refused by name here, and so is a top-level
//!   `placement:` key, which is the collision D2 is about.
//! - **D5** — a strategy and its latency block have to agree: `MatchBaseline`
//!   needs a baseline, `Balanced` needs a tolerance and refuses a baseline, and
//!   `MostHeadroom` refuses a latency block that declares a limit it will not
//!   use. An **origin is required** whenever latency decides anything: D5 says
//!   the CLI's own location is not an origin, so one that is never stated
//!   cannot be inferred later.
//! - **D6** — a destination list that is empty is refused: D3's authorization
//!   is the whole defence against this becoming a fleet registry, and «none
//!   named» must not silently mean «look everywhere».
//!
//! Numbers are checked too, because a `minSamples: 0` or a `maxFailureRatio:
//! 2.0` is a policy that can never refuse anything, and a policy that cannot
//! refuse reads as a policy that passed.

use super::compute_placement_catalogue as cat;
use super::compute_placement_eval as eval;
use super::compute_placement_offers as offers;
use super::kinds as k;
use std::collections::BTreeMap;
use std::path::Path;

use delonix_model::{Error, Result};
use delonix_node::now_unix;
use delonix_state::{ComputePlacementRecord, ComputePlacementStore};
use serde::Deserialize;

use super::manifest::{self, ManifestDoc};
use super::output;
use super::util::state_root;

/// What is being placed. The three targets of ADR-0141 D8, each of which
/// REFERENCES a Kind that already exists rather than redefining it.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Deserialize, serde::Serialize, schemars::JsonSchema,
)]
pub(crate) enum TargetKind {
    /// ADR-0123's written Kind and its Kubernetes translation.
    Pod,
    VirtualMachine,
    /// ADR-0131's `DatabaseServer`/`Database`. This Kind contributes *which
    /// destination*; ADR-0133 contributes what it runs on and where the bytes
    /// land, and neither is restated here.
    Database,
}

impl TargetKind {
    fn as_str(self) -> &'static str {
        match self {
            TargetKind::Pod => k::POD,
            TargetKind::VirtualMachine => k::VM,
            TargetKind::Database => "Database",
        }
    }
}

/// How the ranking is ordered (ADR-0141 D5 and the ranking section).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Deserialize, serde::Serialize, schemars::JsonSchema,
)]
pub(crate) enum Strategy {
    /// Minimise p95 within `maxMs`.
    LowestLatency,
    /// `p95 <= min(maxMs, baseline p95 + toleranceMs)`.
    MatchBaseline,
    /// The margin of D6 as the first criterion; no latency block needed.
    MostHeadroom,
    /// A group of everything within `toleranceMs` of the LOWEST eligible p95,
    /// then the largest comparable margin inside it. The strategy where the
    /// largest margin can sit outside the group — which is the case a reviewer
    /// should check, and the one the ADR works through.
    Balanced,
}

impl Strategy {
    fn as_str(self) -> &'static str {
        match self {
            Strategy::LowestLatency => "LowestLatency",
            Strategy::MatchBaseline => "MatchBaseline",
            Strategy::MostHeadroom => "MostHeadroom",
            Strategy::Balanced => "Balanced",
        }
    }
    /// Whether the strategy orders by a measured round trip at all.
    fn uses_latency(self) -> bool {
        !matches!(self, Strategy::MostHeadroom)
    }
}

/// `spec.target` — exactly one target per request (D8).
#[derive(Debug, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct TargetSpec {
    pub(crate) kind: TargetKind,
    /// The manifest the target is read from, resolved relative to THIS
    /// manifest (D8). F1 records it and does not open it: reading it is the
    /// evaluator's job, and a path that is valid now may not be when F2 runs.
    pub(crate) manifest_ref: String,
}

/// `spec.destinations` — what the operator already authorized (D3).
#[derive(Debug, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct DestinationsSpec {
    /// Trusted kubeconfig contexts, named one by one. There is deliberately no
    /// `all: true` and no discovery: D3's subtraction — destinations are read
    /// per invocation and never stored as authority — is what separates this
    /// Kind from the fleet registry ADR-0114 D1 put one layer up.
    #[serde(default)]
    pub(crate) kubeconfig_contexts: Vec<String>,
    /// Engine nodes this CLI is already a client of (ADR-0116).
    #[serde(default)]
    pub(crate) nodes: Vec<String>,
}

/// `spec.policy.residency` — intersected with the project's own policy (D7).
#[derive(Debug, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct ResidencySpec {
    /// The continent the destination must sit in: `AF`, `AN`, `AS`, `EU`, `NA`,
    /// `OC` or `SA`.
    //
    // Published as an `enum` (with `null`, for the `Option`) because `validate`
    // closes the set by name: «residency.continent '{c}' is not one of AF, AN,
    // AS, EU, NA, OC, SA». Before this the field was a bare
    // `"type": ["string","null"]` with no description at all, so an editor had
    // nothing to check and nothing to offer.
    #[serde(default)]
    #[schemars(extend("enum" = ["AF", "AN", "AS", "EU", "NA", "OC", "SA", null]))]
    pub(crate) continent: Option<String>,
    /// ISO 3166-1 alpha-2, upper case. Validated here because a lowercase or
    /// three-letter code would match no destination and read as «no eligible
    /// destination» rather than as the typo it is.
    #[serde(default)]
    pub(crate) allowed_countries: Vec<String>,
}

/// `spec.policy.latency.origin` — the stated vantage point (D5).
#[derive(Debug, Default, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct OriginSpec {
    /// A zone in ADR-0115's reserved vocabulary. ADR-0115 was accepted on
    /// 2026-12-14 and its open question 2 answered: a REGION on its own is a
    /// complete origin, because nothing is inferred from the hierarchy — these
    /// keys address a vantage point, they do not measure a distance.
    #[serde(default)]
    pub(crate) zone_ref: Option<String>,
    #[serde(default)]
    pub(crate) region_ref: Option<String>,
    /// An explicitly chosen host.
    #[serde(default)]
    pub(crate) host_ref: Option<String>,
}

/// `spec.policy.latency` (D5).
#[derive(Debug, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct LatencySpec {
    /// Optional to SERDE and required by [`validate`], which is the difference
    /// between «missing field `origin`» and the sentence D5 is owed. An absent
    /// origin is the exact mistake the decision was written against — the
    /// reader assumed the engine would measure from wherever the CLI happens to
    /// run — so the refusal has to say that, not name a struct field.
    #[serde(default)]
    pub(crate) origin: Option<OriginSpec>,
    /// Only `tcpConnectP95` in v1. A second metric is a second thing two
    /// figures could silently differ by, and D5 compares only like with like.
    #[serde(default = "tcp_connect_p95")]
    pub(crate) metric: String,
    #[serde(default)]
    pub(crate) max_ms: Option<f64>,
    #[serde(default)]
    pub(crate) tolerance_ms: Option<f64>,
    #[serde(default)]
    pub(crate) baseline_ref: Option<String>,
    #[serde(default = "default_window")]
    pub(crate) window_seconds: u64,
    #[serde(default = "default_min_samples")]
    pub(crate) min_samples: u32,
    #[serde(default = "default_max_age")]
    pub(crate) max_age_seconds: u64,
    /// Above this share of failed attempts the series is discarded (D5).
    #[serde(default = "default_max_failure_ratio")]
    pub(crate) max_failure_ratio: f64,
}

fn tcp_connect_p95() -> String {
    "tcpConnectP95".into()
}
fn default_window() -> u64 {
    300
}
fn default_min_samples() -> u32 {
    30
}
fn default_max_age() -> u64 {
    60
}
fn default_max_failure_ratio() -> f64 {
    0.05
}

/// `spec.policy`.
#[derive(Debug, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct PolicySpec {
    #[serde(default)]
    pub(crate) residency: Option<ResidencySpec>,
    pub(crate) strategy: Strategy,
    /// The winner is never silently substituted: if it cannot be used, the
    /// answer is a refusal naming which, not the runner-up.
    #[serde(default)]
    pub(crate) require_best_offer: bool,
    #[serde(default)]
    pub(crate) latency: Option<LatencySpec>,
    /// The figures of D6 (ADR-0141 F2). Absent means the defaults, which the
    /// evidence prints rather than assumes.
    #[serde(default)]
    pub(crate) headroom: Option<HeadroomSpec>,

    // ---- refused BY NAME, not ignored (ADR-0141 D2) ----
    // These two are ADR-0133's, on a `DatabaseServer`: `runtime` is container
    // or VM and `node` is which node. That is a DIFFERENT axis from this Kind's
    // «which destination at all», and D2's whole content is that the two words
    // must not merge. They are parsed only so the refusal can name them, the
    // house pattern `ProxmoxAuth` set for an inline credential and
    // `kind: Pipeline` set for `secretEnv`; `schemars(skip)` keeps them out of
    // the published schema, where `additionalProperties: false` already says no.
    #[serde(default)]
    #[schemars(skip)]
    runtime: Option<serde_yaml::Value>,
    #[serde(default)]
    #[schemars(skip)]
    node: Option<serde_yaml::Value>,
}

/// `spec.suggest` — the advisory half (D7).
#[derive(Debug, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct SuggestSpec {
    /// External offers are advisory and never a write target. A catalogue entry
    /// never confers the authorization of D3, which is why this lives beside
    /// `destinations` and not inside it.
    #[serde(default)]
    pub(crate) external_offers: bool,
}

/// `spec` of `kind: ComputePlacement`.
// F1 PARSES and STORES this and evaluates none of it: `destinations`, the
// residency rules and the whole latency block are read by F2 and F3. The
// `dead_code` allow is scoped to the struct for that reason, and the phase that
// reads a field is the phase that removes the allow.
#[allow(dead_code)]
#[derive(Debug, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct ComputePlacementSpec {
    pub(crate) target: TargetSpec,
    pub(crate) destinations: DestinationsSpec,
    pub(crate) policy: PolicySpec,
    #[serde(default)]
    pub(crate) suggest: Option<SuggestSpec>,

    // ---- refused BY NAME (ADR-0141 D1 and D2) ----
    // D1 was decided (a) on 2026-12-14: this Kind decides and never creates. A
    // manifest written against branch (b) names one of these, and naming it in
    // the refusal is the difference between «that branch was not taken» and a
    // key silently doing nothing.
    #[serde(default)]
    #[schemars(skip)]
    create: Option<serde_yaml::Value>,
    #[serde(default)]
    #[schemars(skip)]
    actuate: Option<serde_yaml::Value>,
    // D2: the word `placement` belongs to ADR-0133 for a different axis.
    #[serde(default)]
    #[schemars(skip)]
    placement: Option<serde_yaml::Value>,
}

/// The keys the loader KNOWS, which is not the same as the keys this Kind
/// accepts. The last three are refused by [`validate`] with the reason — they
/// are here so that the refusal is what the reader gets.
///
/// Measured 2026-12-14, with them absent: `spec.create: true` produced
/// «WARNING: unknown field 'create' in spec (check the spelling)» and then
/// «nothing was applied — 1 field(s) not understood». Both are true and neither
/// is the answer. `create` is not a typo for anything; it is branch (b) of D1,
/// which was considered and not taken, and a reader who writes it is owed that
/// sentence rather than a spellcheck. The published schema still omits them
/// (`#[schemars(skip)]`), so nothing advertises a key that cannot be used.
pub(crate) const COMPUTE_PLACEMENT_SPEC_FIELDS: &[&str] = &[
    "target",
    "destinations",
    "policy",
    "suggest",
    "create",
    "actuate",
    "placement",
];

/// Every refusal F1 carries. Called by `apply` AND by `desired`, so a plan can
/// never be greener than the apply that follows it.
/// The spec check the apply runs, for `stack validate` (ADR-0069).
///
/// Measured on `54f78a81c`: a `residency.continent` outside the seven codes,
/// and an empty `destinations`, both answered `stack validate: OK` rc 0 and
/// were refused by `stack plan`.
pub(crate) fn spec_problem(doc: &crate::cmd::manifest::ManifestDoc) -> Option<String> {
    let spec: ComputePlacementSpec = match crate::cmd::manifest::spec_of(doc) {
        Ok(s) => s,
        Err(e) => return Some(e.to_string()),
    };
    validate(&doc.metadata.name, &spec)
        .err()
        .map(|e| e.to_string())
}

fn validate(name: &str, spec: &ComputePlacementSpec) -> Result<()> {
    let bad = |m: String| Err(Error::Invalid(format!("ComputePlacement/{name}: {m}")));

    // ---- D1: it decides, it never creates ----
    for (field, present) in [
        ("create", spec.create.is_some()),
        ("actuate", spec.actuate.is_some()),
    ] {
        if present {
            return bad(format!(
                "'{field}' is refused: ADR-0141 D1 was decided (a) — a ComputePlacement \
                 produces a decision and never creates at a destination. Apply the target \
                 manifest yourself at the destination the decision names"
            ));
        }
    }
    // ---- D2: `placement`, `runtime` and `node` are ADR-0133's ----
    if spec.placement.is_some() {
        return bad(
            "'placement' is refused: it is ADR-0133's block on a DatabaseServer and means a \
             different axis (container or VM, and which node). This Kind's own block is \
             'policy'"
                .into(),
        );
    }
    for (field, present) in [
        ("runtime", spec.policy.runtime.is_some()),
        ("node", spec.policy.node.is_some()),
    ] {
        if present {
            return bad(format!(
                "'policy.{field}' is refused: ADR-0133 owns it on a DatabaseServer, where it \
                 says what the database runs ON. This Kind chooses WHICH DESTINATION, and \
                 merging the two words is what D2 refuses"
            ));
        }
    }

    // ---- D8: a target that can be read ----
    if spec.target.manifest_ref.trim().is_empty() {
        return bad("target.manifestRef is empty — there is nothing to place".into());
    }

    // ---- D3: destinations are what the operator authorized ----
    if spec.destinations.kubeconfig_contexts.is_empty() && spec.destinations.nodes.is_empty() {
        return bad(
            "destinations names neither a kubeconfig context nor a node. An empty list is not \
             'look everywhere': ADR-0141 D3 has no discovery, and a destination the operator \
             has not authorized is not a destination"
                .into(),
        );
    }

    // ---- residency: a code that matches nothing is a typo, not a refusal ----
    if let Some(r) = &spec.policy.residency {
        for c in &r.allowed_countries {
            if c.len() != 2 || !c.chars().all(|ch| ch.is_ascii_uppercase()) {
                return bad(format!(
                    "residency.allowedCountries has '{c}': ISO 3166-1 alpha-2, upper case \
                     (AO, NA, ZA). A code that matches no destination would read as 'no \
                     eligible destination' rather than as the typo it is"
                ));
            }
        }
        if let Some(cont) = &r.continent {
            const CONTINENTS: &[&str] = &["AF", "AN", "AS", "EU", "NA", "OC", "SA"];
            if !CONTINENTS.contains(&cont.as_str()) {
                return bad(format!(
                    "residency.continent '{cont}' is not one of {}",
                    CONTINENTS.join(", ")
                ));
            }
        }
    }

    // ---- D5: the strategy and its latency block have to agree ----
    let strategy = spec.policy.strategy;
    match (&spec.policy.latency, strategy.uses_latency()) {
        (None, true) => {
            return bad(format!(
                "strategy {} orders by a measured round trip and there is no 'latency' block. \
                 ADR-0141 D5 never infers latency from geography, so there is nothing to \
                 order by",
                strategy.as_str()
            ));
        }
        (Some(l), false)
            if l.max_ms.is_some() || l.tolerance_ms.is_some() || l.baseline_ref.is_some() =>
        {
            return bad(
                "strategy MostHeadroom declares a latency limit it will never apply. A \
                 limit that is never applied reads as a limit that passed — drop the \
                 block, or choose a strategy that orders by it"
                    .into(),
            );
        }
        _ => {}
    }

    if let Some(l) = &spec.policy.latency {
        if l.metric != "tcpConnectP95" {
            return bad(format!(
                "latency.metric '{}' is not supported — only 'tcpConnectP95' in v1alpha1. Two \
                 metrics are two things a pair of figures could silently differ by",
                l.metric
            ));
        }
        // D5: the CLI's own location is not an origin.
        let empty = OriginSpec::default();
        let origin = l.origin.as_ref().unwrap_or(&empty);
        if origin.zone_ref.is_none() && origin.region_ref.is_none() && origin.host_ref.is_none() {
            return bad(
                "latency.origin states no vantage point. ADR-0141 D5: the location of the CLI \
                 is not an origin, so one that is never stated cannot be assumed later. Name a \
                 zoneRef, a regionRef (ADR-0115) or a hostRef"
                    .into(),
            );
        }
        if l.min_samples == 0 {
            return bad(
                "latency.minSamples is 0 — a series with no required successes can never be \
                 too thin to decide on, which is the refusal D5 exists to make"
                    .into(),
            );
        }
        if !(0.0..=1.0).contains(&l.max_failure_ratio) {
            return bad(format!(
                "latency.maxFailureRatio is {}, outside 0..=1",
                l.max_failure_ratio
            ));
        }
        if l.window_seconds == 0 || l.max_age_seconds == 0 {
            return bad(
                "latency.windowSeconds and maxAgeSeconds must both be above zero: a zero \
                 window holds no samples and a zero age expires every measurement on arrival"
                    .into(),
            );
        }
        for (field, v) in [("maxMs", l.max_ms), ("toleranceMs", l.tolerance_ms)] {
            if let Some(v) = v {
                if !(v.is_finite() && v > 0.0) {
                    return bad(format!(
                        "latency.{field} must be a positive number, not {v}"
                    ));
                }
            }
        }
        match strategy {
            Strategy::MatchBaseline if l.baseline_ref.is_none() => {
                return bad(
                    "strategy MatchBaseline has no 'latency.baselineRef' — there is nothing to \
                     match. D5 requires a baseline measured under the same conditions"
                        .into(),
                );
            }
            Strategy::MatchBaseline if l.tolerance_ms.is_none() => {
                return bad(
                    "strategy MatchBaseline has no 'latency.toleranceMs' — without it the \
                     permitted band is the baseline exactly, which no real measurement meets"
                        .into(),
                );
            }
            Strategy::Balanced if l.tolerance_ms.is_none() => {
                return bad(
                    "strategy Balanced has no 'latency.toleranceMs' — it is what forms the \
                     group around the lowest eligible p95"
                        .into(),
                );
            }
            Strategy::Balanced if l.baseline_ref.is_some() => {
                return bad(
                    "strategy Balanced takes no 'latency.baselineRef': its group is formed \
                     around the lowest ELIGIBLE p95, measured in this same ranking, not \
                     around a reference. Use MatchBaseline to compare against one"
                        .into(),
                );
            }
            _ => {}
        }
    }
    Ok(())
}

/// Applies the `kind: ComputePlacement` documents (called by `stack apply`). F1
/// writes the record and nothing else: no destination is read and no endpoint
/// is probed.
/// Writes the declaration and validates it. **Decides nothing** — F1.
///
/// Takes no manifest directory, unlike the `Secret` and `Config` applies beside
/// it, and the omission is deliberate: `target.manifestRef` is stored exactly as
/// written and is never resolved or read here. Resolving it would make the
/// record depend on the working directory of whoever ran the apply, and a
/// `GitOpsSource` re-applies the same document from a checkout somewhere else on
/// a timer (ADR-0021) — the same manifest would then converge to a different
/// record every pass. F2 is the first phase that needs the target's CPU and
/// memory requests, and it resolves the reference against the manifest it is
/// given at that moment.
pub fn apply(docs: &[ManifestDoc], base: &Path) -> Result<()> {
    let root = state_root();
    let store = ComputePlacementStore::open(root.clone())?;
    // One parse of the shipped catalogue for the whole apply: it is
    // `include_str!`'d, so a failure here is a build-time defect and the set it
    // carries cannot change between two documents of one file.
    let african: std::collections::BTreeSet<String> = cat::shipped()
        .map(|c| c.african_countries)
        .unwrap_or_default();
    for doc in manifest::of_kind(docs, k::COMPUTE_PLACEMENT) {
        let name = &doc.metadata.name;
        let spec: ComputePlacementSpec = manifest::spec_of(doc)?;
        validate(name, &spec)?;

        let destinations = all_destinations(&spec);
        let headroom_spec = spec.policy.headroom.as_ref();
        let read_timeout =
            headroom_spec.map_or_else(default_read_timeout, |h| h.read_timeout_seconds);
        let headroom =
            headroom_spec.map_or_else(|| default_headroom().headroom(), |h| h.headroom());

        // ADR-0141 F2: the apply IS the decision (D1(a) — it decides and never
        // creates). Reading happens here and not in `plan`, because `plan`
        // compares a declaration and a probe inside it would make the same
        // manifest plan differently on two runs over one unchanged cluster.
        let ask = ask_of_target(base, &spec.target);

        // ADR-0141 F4a, D7: residency is «the intersection of the project's
        // policy and the request's, applied before any consultation». So it is
        // taken HERE, before a single destination is read: an intersection
        // that admits nothing is not «no destination had room», and reading
        // clusters to then say so would be asking a question whose answer
        // cannot change the verdict.
        let (project_residency, catalogue, sites) = read_residency_inputs(&root)?;
        let residency = match cat::intersect(
            project_residency.as_ref(),
            spec.policy
                .residency
                .as_ref()
                .and_then(|r| r.continent.as_deref()),
            spec.policy
                .residency
                .as_ref()
                .map(|r| r.allowed_countries.as_slice())
                .unwrap_or(&[]),
        ) {
            cat::Intersection::Unconstrained => None,
            cat::Intersection::Policy(r) => Some(r),
            cat::Intersection::Empty(why) => {
                return Err(Error::Invalid(format!(
                    "computeplacement/{name}: the residency policy admits no destination: \
                     {why}"
                )))
            }
        };

        let facts = read_destinations(&spec, read_timeout, &sites, catalogue.as_ref());

        // ADR-0141 F3: the round trip, D4 and D5. Only for a strategy that
        // orders by one — `MostHeadroom` refuses a latency block outright, so
        // probing for it would be measuring something nothing reads.
        let uses_latency = spec.policy.strategy.uses_latency();
        let latency = uses_latency
            .then(|| spec.policy.latency.as_ref().map(latency_policy))
            .flatten();
        let (series, origin_error) = match &latency {
            None => (BTreeMap::new(), None),
            Some((policy, _)) => {
                let origin = spec
                    .policy
                    .latency
                    .as_ref()
                    .and_then(|l| l.origin.as_ref())
                    .ok_or_else(|| "policy.latency declares no origin".to_string())
                    .and_then(resolve_origin);
                match origin {
                    Err(why) => (BTreeMap::new(), Some(why)),
                    Ok(origin) => {
                        // Enough attempts that the allowed failures still leave
                        // `minSamples` successes: asking for exactly
                        // `minSamples` would make one lost packet fail a series
                        // the policy says it tolerates.
                        let budget = (f64::from(policy.min_samples) * policy.max_failure_ratio)
                            .ceil() as u32;
                        // The baseline is probed TOO, and by the same pass:
                        // D5 compares only like with like, so a reference
                        // measured in another invocation, from another origin
                        // or in another window is not a baseline for these
                        // figures. It is not a destination and never becomes a
                        // candidate — it only contributes its own series.
                        let mut probes = spec.destinations.kubeconfig_contexts.clone();
                        if let Some(b) = spec
                            .policy
                            .latency
                            .as_ref()
                            .and_then(|l| l.baseline_ref.clone())
                        {
                            if !probes.contains(&b) {
                                probes.push(b);
                            }
                        }
                        (
                            take_series(
                                &probes,
                                &origin,
                                policy.min_samples + budget,
                                budget,
                                read_timeout,
                            ),
                            None,
                        )
                    }
                }
            }
        };

        let request = eval::Request {
            strategy: spec.policy.strategy.as_str(),
            uses_latency,
            require_best_offer: spec.policy.require_best_offer,
            residency: residency.clone(),
            african_countries: &african,
            ask: &ask,
            headroom,
            latency: latency.clone(),
            series: &series,
            origin_error,
        };
        let evidence = eval::evaluate(now_unix(), &request, &facts);

        store.save(&ComputePlacementRecord {
            name: name.clone(),
            spec: serde_json::to_value(&doc.spec)?,
            target_kind: spec.target.kind.as_str().to_string(),
            target_ref: spec.target.manifest_ref.clone(),
            strategy: spec.policy.strategy.as_str().to_string(),
            destinations: destinations.clone(),
            headroom: Some(headroom_field(spec.policy.headroom.as_ref())),
            residency: Some(residency_field(spec.policy.residency.as_ref())),
            decided_unix: Some(evidence.taken_unix),
            decision: Some(serde_json::to_value(&evidence)?),
            labels: BTreeMap::new(),
            annotations: BTreeMap::new(),
            updated_unix: now_unix(),
        })?;

        print!("{}", eval::render_table(&evidence));

        // D7's order, and it is load-bearing: «the local decision is printed
        // first, the suggestions after, and their absence is stated». An
        // advisory offer is never promoted to executable, so it is printed
        // after a blank line and under its own heading — never as a row of the
        // table above, which is the table of destinations that are AUTHORIZED.
        if spec.suggest.as_ref().is_some_and(|s| s.external_offers) {
            println!();
            let allowed = residency
                .as_ref()
                .and_then(|r| r.allowed_countries.as_ref());
            match catalogue.as_ref() {
                // A catalogue that could not be read, and an EXPIRED one, are
                // both answered without dialling anybody: D7 grades an expired
                // entry *unknown*, and reading an endpoint recorded under
                // figures nobody has rechecked would treat the expiry as a
                // formality. `offers_note` is that answer.
                None => print!("{}", cat::offers_note(None, evidence.taken_unix)),
                Some(c) if cat::is_expired(c, evidence.taken_unix) => {
                    print!("{}", cat::offers_note(Some(c), evidence.taken_unix))
                }
                Some(c) => {
                    print!("{}", cat::provenance_line(c));
                    match offers::HttpFetch::new(read_timeout) {
                        Ok(f) => print!(
                            "{}",
                            offers::render(
                                &offers::consult_all(&f, c, &ask, allowed, evidence.taken_unix),
                                &ask
                            )
                        ),
                        // A client that could not even be built never changes
                        // the local result either.
                        Err(e) => println!(
                            "  {e} — nothing was consulted, and the local decision above is \
                             unchanged"
                        ),
                    }
                }
            }
        }
    }
    Ok(())
}

/// The three inputs residency needs: the project's half of the policy, the
/// shipped catalogue, and the operator's own inventory.
///
/// A file that exists and cannot be parsed is an **error**, not an absent
/// policy — the rule `policy.rs` already states for `policy.json`, and for the
/// same reason: a residency policy that silently became «no policy» because of
/// a trailing comma would place a workload in a country the operator forbade,
/// and the operator would read «eligible» and believe it.
///
/// The shipped catalogue is the one exception, and deliberately: D7 says «a
/// catalogue failure never changes the local result». It is returned as `None`,
/// which makes a region it could have mapped resolve to *unknown* — so the
/// destination goes indeterminate with the reason, never eligible on silence.
fn read_residency_inputs(
    root: &Path,
) -> Result<(
    Option<cat::ProjectResidency>,
    Option<cat::Catalogue>,
    cat::Sites,
)> {
    let project = match std::fs::read_to_string(root.join("compute-residency.json")) {
        Ok(raw) => Some(cat::parse_project_residency(&raw).map_err(Error::Invalid)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(Error::Invalid(format!(
                "compute-residency.json: {e} — a policy that cannot be read is not an absent \
                 policy"
            )))
        }
    };
    let sites = match std::fs::read_to_string(root.join("compute-sites.json")) {
        Ok(raw) => cat::parse_sites(&raw).map_err(Error::Invalid)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => cat::Sites::default(),
        Err(e) => {
            return Err(Error::Invalid(format!(
                "compute-sites.json: {e} — an inventory that cannot be read is not an empty \
                 inventory"
            )))
        }
    };
    // D7's «configurable catalogue»: the operator's own if there is one, else
    // the one compiled in. A failure stays `None` — D7 says a catalogue failure
    // never changes the local result — but the REASON is printed, so an
    // operator who wrote a broken file is not left reading «no offers».
    let catalogue = match cat::in_force(root) {
        Ok(c) => Some(c),
        Err(e) => {
            super::output::warn(&format!(
                "the africa-cloud catalogue was not read ({e}); residency falls back to \
                 <root>/compute-sites.json alone and no offer is suggested"
            ));
            None
        }
    };
    Ok((project, catalogue, sites))
}

/// Every destination the request names, contexts first, in document order.
fn all_destinations(spec: &ComputePlacementSpec) -> Vec<String> {
    spec.destinations
        .kubeconfig_contexts
        .iter()
        .cloned()
        .chain(spec.destinations.nodes.iter().cloned())
        .collect()
}

/// The fields `stack plan` compares. Not the whole spec: the latency thresholds
/// are read by F3, and a field nothing honours yet must not read as converged.
pub(crate) const RECONCILED_COMPUTE_PLACEMENT_FIELDS: &[&str] = &[
    "targetKind",
    "targetRef",
    "strategy",
    "destinations",
    "headroom",
    "residency",
];

pub(crate) fn desired(doc: &ManifestDoc) -> Result<super::reconcile::Desired> {
    let spec: ComputePlacementSpec = manifest::spec_of(doc)?;
    validate(&doc.metadata.name, &spec)?;
    Ok(super::reconcile::Desired {
        kind: k::COMPUTE_PLACEMENT.into(),
        name: manifest::plan_name(doc),
        fields: fields_of(
            spec.target.kind.as_str(),
            &spec.target.manifest_ref,
            spec.policy.strategy.as_str(),
            &all_destinations(&spec),
            &headroom_field(spec.policy.headroom.as_ref()),
            &residency_field(spec.policy.residency.as_ref()),
        ),
        converges: true,
        ownable: true,
    })
}

pub(crate) fn actual() -> Result<Vec<super::reconcile::Actual>> {
    let Some(store) = ComputePlacementStore::open_existing(state_root())? else {
        return Ok(Vec::new());
    };
    Ok(store
        .list()
        .into_iter()
        .map(|rec| super::reconcile::Actual {
            kind: k::COMPUTE_PLACEMENT.into(),
            name: rec.name.clone(),
            fields: fields_of(
                &rec.target_kind,
                &rec.target_ref,
                &rec.strategy,
                &rec.destinations,
                rec.headroom.as_deref().unwrap_or_default(),
                rec.residency.as_deref().unwrap_or_default(),
            ),
            owner: rec.labels.get(super::reconcile::STACK_LABEL).cloned(),
            last_applied: rec
                .annotations
                .get(super::reconcile::LAST_APPLIED)
                .and_then(|raw| super::reconcile::decode_last_applied(raw)),
            protect: rec.labels.contains_key(super::reconcile::PROTECT),
        })
        .collect())
}

fn fields_of(
    target_kind: &str,
    target_ref: &str,
    strategy: &str,
    destinations: &[String],
    headroom: &str,
    residency: &str,
) -> BTreeMap<String, String> {
    let mut f = BTreeMap::new();
    f.insert("targetKind".into(), target_kind.to_string());
    f.insert("targetRef".into(), target_ref.to_string());
    f.insert("strategy".into(), strategy.to_string());
    f.insert("destinations".into(), destinations.join(","));
    f.insert("headroom".into(), headroom.to_string());
    f.insert("residency".into(), residency.to_string());
    f
}

/// `policy.residency` as ONE compared field (ADR-0141 F4a).
///
/// For exactly the reason `headroom_field` exists, and this is the THIRD time
/// this ADR has met the defect: a constraint that is declared, validated and
/// stored, and that nothing compares, lets a request whose residency changed
/// from `[AO]` to `[ZA]` read as converged — so the workload stays where the
/// old policy put it and `plan` reports nothing to do. It is HOT: a changed
/// residency re-decides and rewrites the evidence, it does not invalidate the
/// resource the evidence is about.
///
/// The project's half is NOT in this field, and deliberately: the field
/// compares the DOCUMENT against what was applied from that document, and
/// `<root>/compute-residency.json` is not part of it. A changed project policy
/// is a changed decision, which is why the decision carries the effective
/// intersection and `describe` prints it.
pub(crate) fn residency_field(spec: Option<&ResidencySpec>) -> String {
    match spec {
        None => "none".to_string(),
        Some(r) => format!(
            "continent={},countries={}",
            r.continent.as_deref().unwrap_or("any"),
            if r.allowed_countries.is_empty() {
                "any".to_string()
            } else {
                let mut c = r.allowed_countries.clone();
                c.sort();
                c.join("|")
            }
        ),
    }
}

/// The figures of D6 as ONE compared field (ADR-0141 F2).
///
/// It has to be compared, not merely stored: `plan` compares
/// [`RECONCILED_COMPUTE_PLACEMENT_FIELDS`] and a margin that is not in that list
/// would let a request whose operational margin changed from 0 % to 25 % read as
/// converged — the exact defect the comment above that constant warns about, «a
/// field nothing honours yet must not read as converged». It is HOT, because a
/// changed margin re-evaluates and rewrites the evidence; it does not invalidate
/// the resource the evidence is about, which is what makes `targetKind` and
/// `targetRef` a `Replace` instead.
pub(crate) fn headroom_field(spec: Option<&HeadroomSpec>) -> String {
    let h = spec.map_or_else(default_headroom, |s| HeadroomSpec {
        operational_margin_percent: s.operational_margin_percent,
        inventory_max_age_seconds: s.inventory_max_age_seconds,
        read_timeout_seconds: s.read_timeout_seconds,
    });
    format!(
        "margin={}%,inventoryMaxAge={}s,readTimeout={}s",
        h.operational_margin_percent, h.inventory_max_age_seconds, h.read_timeout_seconds
    )
}

/// The dry-run view: the spec as read, with the defaults made visible.
///
/// Serializing the PARSED struct and not a hand-built summary, for the reason
/// the Pipeline F1 commit had to fix by test: `--dry-run` claims to describe
/// what will be applied, so a summary that does not re-parse describes
/// something the loader then refuses.
pub(crate) fn spec_with_defaults(doc: &ManifestDoc) -> Result<serde_yaml::Value> {
    let spec: ComputePlacementSpec = manifest::spec_of(doc)?;
    serde_yaml::to_value(spec).map_err(|e| Error::Invalid(format!("dry-run: {e}")))
}

// ---- generic-verb surface (get/describe/delete route here) ----

#[derive(serde::Serialize)]
struct ComputePlacementLsRow {
    name: String,
    target_kind: String,
    strategy: String,
    destinations: usize,
    decided: Option<u64>,
    updated_unix: u64,
}

/// `delonix get computeplacements`.
///
/// The DECIDED column prints `-` and not a date when the record carries no
/// decision — a record written before ADR-0141 F2, which evaluates on every
/// apply. An empty date column would read as «decided, long ago»; a dash reads
/// as what it is.
pub fn cmd_ls(output: output::OutputFormat) -> Result<()> {
    let output = super::config::resolve_output(&state_root(), output);
    let rows = match ComputePlacementStore::open_existing(state_root())? {
        Some(store) => store.list(),
        None => Vec::new(),
    };
    if output == output::OutputFormat::Json {
        let json: Vec<ComputePlacementLsRow> = rows
            .into_iter()
            .map(|p| ComputePlacementLsRow {
                name: p.name,
                target_kind: p.target_kind,
                strategy: p.strategy,
                destinations: p.destinations.len(),
                decided: p.decided_unix,
                updated_unix: p.updated_unix,
            })
            .collect();
        return output::print_json(&json);
    }
    let mut t = output::Table::new(&[
        "NAME",
        "TARGET",
        "STRATEGY",
        "DESTINATIONS",
        "DECIDED",
        "AGE",
    ])
    .right_align(3);
    for p in rows {
        t.row(vec![
            p.name,
            p.target_kind,
            p.strategy,
            p.destinations.len().to_string(),
            p.decided_unix
                .map(output::fmt_age)
                .unwrap_or_else(|| "-".into()),
            output::fmt_age(p.updated_unix),
        ]);
    }
    t.print();
    Ok(())
}

/// `delonix describe computeplacement <name>`.
pub fn cmd_describe(names: &[String]) -> Result<()> {
    let store = ComputePlacementStore::open_existing(state_root())?
        .ok_or_else(|| Error::NotFound("computeplacement".into()))?;
    for name in names {
        let p = store.load(name).map_err(Error::from)?;
        println!("Name:         {}", p.name);
        println!("Target:       {} ({})", p.target_kind, p.target_ref);
        println!("Strategy:     {}", p.strategy);
        println!("Destinations: {}", p.destinations.join(", "));
        match p.decided_unix {
            None => println!(
                "Decision:     none — this record predates ADR-0141 F2 and nothing evaluated it"
            ),
            // `fmt_age` already ends in «ago», which F1 did not notice and which
            // printed «14 seconds ago ago» against the real binary. Measured on
            // the stub cluster of the F2 proof, not reasoned about.
            Some(t) => println!("Decision:     taken {}", output::fmt_age(t)),
        }
        if let Some(h) = &p.headroom {
            println!("Headroom:     {h}");
        }
        // The evidence itself, re-rendered from the stored document rather than
        // summarized: `describe` is the verb that answers «on what», and a
        // summary here would be a second rendering of the same facts, free to
        // disagree with the one the apply printed.
        match p
            .decision
            .clone()
            .map(serde_json::from_value::<eval::Evidence>)
        {
            None => {}
            Some(Ok(evidence)) => {
                println!();
                print!("{}", eval::render_table(&evidence));
            }
            // A record written by a LATER version, whose evidence this binary
            // cannot read. Saying so beats printing nothing, which would read as
            // «it decided and recorded no reason».
            Some(Err(e)) => println!(
                "Evidence:     stored, and this binary could not read it \
                 (evidence version {}): {e}",
                p.decision
                    .as_ref()
                    .and_then(|d| d.get("evidenceVersion").cloned())
                    .unwrap_or(serde_json::Value::Null)
            ),
        }
    }
    Ok(())
}

/// `delonix delete computeplacement <name>`.
pub fn cmd_rm(names: &[String]) -> Result<()> {
    let store = ComputePlacementStore::open(state_root())?;
    for name in names {
        store.remove(name).map_err(Error::from)?;
        println!(
            "{}",
            super::po::tf("computeplacement '{name}' removed", &[("name", name)])
        );
    }
    Ok(())
}

/// Stamps stack ownership on the record (`delonix.io/stack`), so a `destroy` or
/// an `apply --prune` of that stack removes this placement.
///
/// A `converges: true` Kind that is never stamped is NOT merely untidy: `plan`
/// then answers «exists and belongs to no stack — will be taken over» on every
/// single re-apply of the manifest that created it, and no `destroy` ever
/// reaches it. Measured 2026-12-14, before this function existed: three
/// placements applied clean, and the second `plan` of the SAME file reported
/// «Summary: 3 to adopt».
pub(crate) fn stamp(
    name: &str,
    stack: &str,
    fields: &BTreeMap<String, String>,
    protected: bool,
) -> Result<()> {
    let store = ComputePlacementStore::open(state_root())?;
    let mut rec = store.load(name)?;
    rec.labels
        .insert(super::reconcile::STACK_LABEL.to_string(), stack.to_string());
    if protected {
        rec.labels
            .insert(super::reconcile::PROTECT.to_string(), "true".to_string());
    }
    rec.labels.insert(
        super::reconcile::MANAGED_BY.to_string(),
        "delonix".to_string(),
    );
    super::reconcile::stamp_annotations(&mut rec.annotations, fields, k::COMPUTE_PLACEMENT);
    store.save(&rec)?;
    Ok(())
}

/// Removes the record for a `--prune`, a `destroy` or a `Replace`.
///
/// Deleting it destroys the measured evidence a past decision rested on
/// (ADR-0141 D9) and nothing else: no resource was ever created anywhere from
/// this document — D1(a) — so there is nothing at any destination to leave
/// behind or to orphan.
pub(crate) fn remove_for_replace(name: &str) -> Result<()> {
    let store = ComputePlacementStore::open(state_root())?;
    store.remove(name)?;
    Ok(())
}

/// Whether a placement of this name exists, and what it has decided — the
/// `PRESENT`/`STATUS` columns of `stack ls` and `plan`.
///
/// Without this arm `presence()` falls through to `("?", "unsupported kind")`,
/// which is what `stack ls` printed for three placements that had just applied
/// cleanly — measured 2026-12-14. The two tests that guard that column only
/// cover `Presence::Declarative`, so a `Presence::Registry` row with no arm says
/// «unsupported» in silence. `kind: Pipeline` is in that state too and is not
/// this change's Kind to fix.
///
/// The status is **never** «no destination»: in F1 nothing is evaluated, and the
/// difference between «not evaluated» and «evaluated, nothing eligible» is the
/// whole reason the record keeps `decided_unix` as an `Option` (D4).
pub(crate) fn presence_of(doc: &ManifestDoc) -> (String, String) {
    let Ok(store) = ComputePlacementStore::open(state_root()) else {
        return ("?".into(), "-".into());
    };
    match store.load(&doc.metadata.name) {
        Err(_) => ("no".into(), "-".into()),
        Ok(rec) => (
            "yes".into(),
            match rec.decided_unix {
                None => super::po::t("not evaluated").into(),
                Some(_) => super::po::tf(
                    "decided: {dest}",
                    &[("dest", rec.destinations.first().map_or("-", |s| s.as_str()))],
                ),
            },
        ),
    }
}

// ===== ADR-0141 F2: reading the destinations and the ask =====

/// `spec.policy.headroom` — the configured figures of D6 (F2).
///
/// `operationalMarginPercent` defaults to **zero** and the evidence prints it
/// anyway. A default of, say, ten would be a policy this document never decided,
/// and silently reserving a tenth of every cluster is worse than reserving
/// nothing: nothing is what the operator asked for, and the record says so.
#[derive(Debug, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct HeadroomSpec {
    /// Held back from each node's `allocatable` before anything is subtracted
    /// (D6's «configured operational margin»).
    #[serde(default)]
    pub(crate) operational_margin_percent: f64,
    /// How old an inventory may be and still decide. D3 reads destinations per
    /// invocation, so in practice this bounds a stale answer from a cache or a
    /// proxy rather than a stored registry.
    #[serde(default = "default_inventory_max_age")]
    pub(crate) inventory_max_age_seconds: u64,
    /// The bounded timeout of F2's parallel reads. A destination that does not
    /// answer within it is INDETERMINATE and never «no capacity».
    #[serde(default = "default_read_timeout")]
    pub(crate) read_timeout_seconds: u64,
}

fn default_inventory_max_age() -> u64 {
    120
}
fn default_read_timeout() -> u64 {
    15
}

impl HeadroomSpec {
    fn headroom(&self) -> eval::Headroom {
        eval::Headroom {
            operational_margin_percent: self.operational_margin_percent,
            inventory_max_age_seconds: self.inventory_max_age_seconds,
        }
    }
}

fn default_headroom() -> HeadroomSpec {
    HeadroomSpec {
        operational_margin_percent: 0.0,
        inventory_max_age_seconds: default_inventory_max_age(),
        read_timeout_seconds: default_read_timeout(),
    }
}

/// Sums one container's `resources`, preferring `requests` and falling back to
/// `limits`.
///
/// The fallback is Kubernetes' own rule and not a convenience: a container that
/// declares only `limits` has its requests DEFAULTED to those limits, so reading
/// `requests` alone would place a Pod that asks for half a node as if it asked
/// for nothing. The engine's `kind: Pod` writes `limits` in every example in the
/// tree, which is exactly the shape that would have read as zero.
fn container_requests(
    c: &serde_yaml::Value,
    into: &mut BTreeMap<String, i64>,
    bad: &mut Vec<String>,
) {
    let res = &c["resources"];
    let block = if res["requests"].is_mapping() {
        &res["requests"]
    } else {
        &res["limits"]
    };
    let Some(map) = block.as_mapping() else {
        return;
    };
    for (k, v) in map {
        let Some(name) = k.as_str() else { continue };
        // `cpuWeight` and `cpuset` are delonix extensions that live BESIDE
        // `limits` in the engine's Pod, never inside it; anything that does turn
        // up inside and is not a quantity is named rather than skipped.
        let raw = match v {
            serde_yaml::Value::String(s) => s.clone(),
            serde_yaml::Value::Number(n) => n.to_string(),
            _ => {
                bad.push(format!("resources.{name} is not a quantity"));
                continue;
            }
        };
        match eval::parse_quantity(&raw, eval::is_milli(name)) {
            Some(n) => *into.entry(name.to_string()).or_insert(0) += n,
            None => bad.push(format!("resources.{name}: '{raw}' is not a quantity")),
        }
    }
}

/// What the target asks for, read from the manifest `target.manifestRef` names.
///
/// Resolved against the directory of the manifest being applied, which is what
/// F1's comment promised F2 would do: the record must not depend on the working
/// directory of whoever ran the apply.
fn ask_of_target(base: &Path, target: &TargetSpec) -> eval::Ask {
    let mut ask = eval::Ask::default();
    let path = base.join(&target.manifest_ref);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        ask.indeterminate.push(format!(
            "the target manifest '{}' could not be read from '{}'",
            target.manifest_ref,
            path.display()
        ));
        return ask;
    };

    let wanted = target.kind.as_str();
    let doc = serde_yaml::Deserializer::from_str(&raw)
        .filter_map(|d| serde_yaml::Value::deserialize(d).ok())
        .find(|d| d["kind"].as_str() == Some(wanted));
    let Some(doc) = doc else {
        ask.indeterminate.push(format!(
            "the target manifest '{}' holds no document of kind '{wanted}'",
            target.manifest_ref
        ));
        return ask;
    };

    let spec = &doc["spec"];
    let mut bad: Vec<String> = Vec::new();
    match target.kind {
        TargetKind::Pod => {
            // Kubernetes' effective request: the SUM over the regular
            // containers, each resource then raised to the LARGEST single init
            // container, because init containers run one at a time and before
            // the rest. Adding them would double count, which is the mistake
            // D6's «without double counting» names.
            if let Some(list) = spec["containers"].as_sequence() {
                for c in list {
                    container_requests(c, &mut ask.requests, &mut bad);
                }
            }
            let mut init: BTreeMap<String, i64> = BTreeMap::new();
            if let Some(list) = spec["initContainers"].as_sequence() {
                for c in list {
                    let mut one = BTreeMap::new();
                    container_requests(c, &mut one, &mut bad);
                    for (k, v) in one {
                        let slot = init.entry(k).or_insert(0);
                        *slot = (*slot).max(v);
                    }
                }
            }
            for (k, v) in init {
                let slot = ask.requests.entry(k).or_insert(0);
                *slot = (*slot).max(v);
            }
            if let Some(sel) = spec["nodeSelector"].as_mapping() {
                for (k, v) in sel {
                    if let (Some(k), Some(v)) = (k.as_str(), v.as_str()) {
                        ask.node_selector.insert(k.into(), v.into());
                    }
                }
            }
            // The engine's `kind: Pod` has no `tolerations` field, so a Pod that
            // needs to land on a tainted node cannot say so yet. Reading the key
            // anyway costs nothing and means a k8s-shaped document is not
            // silently stripped of the one field that decides eligibility here.
            if let Some(list) = spec["tolerations"].as_sequence() {
                for t in list {
                    if let Some(k) = t["key"].as_str() {
                        ask.tolerates.insert(k.into());
                    }
                }
            }
            ask.requests.insert("pods".into(), 1);
        }
        TargetKind::VirtualMachine => {
            // A VM's vCPU count is a count of cores, which is 1000 millicores
            // each: the unit the comparison happens in, never the unit the
            // manifest is written in.
            match spec["cpus"].as_u64() {
                Some(n) => {
                    ask.requests.insert("cpu".into(), (n as i64) * 1000);
                }
                None => bad.push("spec.cpus is absent or not a whole number".into()),
            }
            let mem = match &spec["memory"] {
                serde_yaml::Value::String(s) => eval::parse_quantity(s, false),
                serde_yaml::Value::Number(n) => n.as_u64().map(|n| n as i64),
                _ => None,
            };
            match mem {
                Some(n) => {
                    ask.requests.insert("memory".into(), n);
                }
                None => bad.push("spec.memory is absent or not a quantity".into()),
            }
            ask.requests.insert("pods".into(), 1);
        }
        TargetKind::Database => {
            // ADR-0131's `DatabaseServer` carries its size in ADR-0133's
            // `placement:` block, which D2 keeps out of this Kind on purpose.
            // Reading it here would be this Kind answering the other axis, so
            // F2 says what it cannot evaluate instead.
            bad.push(
                "a Database target sizes itself through ADR-0133's placement block, which \
                 ADR-0141 D2 keeps out of this Kind; F2 does not read it"
                    .into(),
            );
        }
    }
    ask.indeterminate.append(&mut bad);
    ask
}

/// Runs one `kubectl` and returns its stdout, or the reason it did not.
///
/// `--request-timeout` is kubectl's own bound and is what makes the read
/// bounded: a thread that is merely joined late still leaves the child process
/// waiting on a socket, and F2 promises «parallel reads with bounded timeouts»,
/// not «parallel reads we stop waiting for».
fn kubectl(args: &[&str], timeout_seconds: u64) -> std::result::Result<String, String> {
    let run = kubectl_raw(args, timeout_seconds)?;
    if !run.ok {
        let line = run.stderr.lines().next().unwrap_or("no message").trim();
        return Err(format!("`kubectl {}` failed: {line}", args.join(" ")));
    }
    Ok(run.stdout)
}

/// One `kubectl` run, with the three things a caller may need to tell apart:
/// whether it exited 0, what it printed, and what it complained about.
///
/// [`kubectl`] collapses the first two into a `Result` and that is enough for a
/// read, but NOT for `auth can-i`, which answers a plain «no» on **stdout** and
/// exits non-zero. Collapsed, that «no» arrives as an error with an empty
/// stderr, and telling it from a connection failure then comes down to matching
/// the error text — which is what this type exists to stop. Measured: with the
/// message `«kubectl … failed: no message»`, a substring test for «no» called a
/// `no such host` an authorization refusal, so an unreachable cluster would have
/// been reported as a cluster that said no.
struct Run {
    ok: bool,
    stdout: String,
    stderr: String,
}

fn kubectl_raw(args: &[&str], timeout_seconds: u64) -> std::result::Result<Run, String> {
    let out = std::process::Command::new("kubectl")
        .arg(format!("--request-timeout={timeout_seconds}s"))
        .args(args)
        .output()
        .map_err(|e| format!("kubectl could not be run: {e}"))?;
    Ok(Run {
        ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

/// What `kubectl auth can-i` said, from its own three signals rather than from
/// the shape of an error string. Separated from [`can_i`] so that the three
/// readings are testable without a cluster.
fn authz_of(run: &Run) -> eval::Authz {
    match run.stdout.trim() {
        "yes" => eval::Authz::Allowed,
        // The refusal: `can-i` prints `no` on stdout and exits 1. A `no` with a
        // zero exit is the same answer and is accepted too, so a future kubectl
        // that stops exiting non-zero does not turn every refusal into an
        // unknown.
        "no" => eval::Authz::Refused("the cluster answered 'no'".into()),
        // Anything else: `can-i` never got far enough to answer. The reason is
        // whatever it complained about, verbatim and not matched against.
        _ => {
            let why = run
                .stderr
                .lines()
                .next()
                .unwrap_or("no message")
                .trim()
                .to_string();
            eval::Authz::Indeterminate(why)
        }
    }
}

/// Turns a `status.allocatable`/`requests` mapping of JSON quantities into this
/// module's units, naming anything it could not read.
fn quantities(v: &serde_json::Value, bad: &mut Vec<String>) -> BTreeMap<String, i64> {
    let mut out = BTreeMap::new();
    let Some(map) = v.as_object() else {
        return out;
    };
    for (k, raw) in map {
        let text = match raw {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Number(n) => n.to_string(),
            _ => continue,
        };
        match eval::parse_quantity(&text, eval::is_milli(k)) {
            Some(n) => {
                out.insert(k.clone(), n);
            }
            None => bad.push(format!("'{k}: {text}' is not a quantity")),
        }
    }
    out
}

/// Every node of one cluster, with the requests already assigned to it.
fn nodes_of(
    ctx: &str,
    timeout: u64,
    bad: &mut Vec<String>,
) -> std::result::Result<Vec<eval::NodeFacts>, String> {
    let raw = kubectl(&["--context", ctx, "get", "nodes", "-o", "json"], timeout)?;
    let doc: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("the node list did not parse: {e}"))?;

    // Every Pod that is still holding a reservation. `Succeeded` and `Failed`
    // are excluded because their requests have been released; everything else,
    // `Pending` included, is still counted by the scheduler and so is counted
    // here.
    let pods_raw = kubectl(
        &[
            "--context",
            ctx,
            "get",
            "pods",
            "--all-namespaces",
            "--field-selector=status.phase!=Succeeded,status.phase!=Failed",
            "-o",
            "json",
        ],
        timeout,
    )?;
    let pods: serde_json::Value =
        serde_json::from_str(&pods_raw).map_err(|e| format!("the pod list did not parse: {e}"))?;

    let mut assigned: BTreeMap<String, BTreeMap<String, i64>> = BTreeMap::new();
    let mut pod_count: BTreeMap<String, i64> = BTreeMap::new();
    for p in pods["items"].as_array().unwrap_or(&Vec::new()) {
        let Some(node) = p["spec"]["nodeName"].as_str() else {
            // Not scheduled yet: it holds no node's capacity.
            continue;
        };
        *pod_count.entry(node.to_string()).or_insert(0) += 1;
        let slot = assigned.entry(node.to_string()).or_default();
        let mut init: BTreeMap<String, i64> = BTreeMap::new();
        for group in ["containers", "initContainers"] {
            for c in p["spec"][group].as_array().unwrap_or(&Vec::new()) {
                let res = &c["resources"];
                let block = if res["requests"].is_object() {
                    &res["requests"]
                } else {
                    &res["limits"]
                };
                for (k, v) in quantities(block, bad) {
                    if group == "containers" {
                        *slot.entry(k).or_insert(0) += v;
                    } else {
                        let e = init.entry(k).or_insert(0);
                        *e = (*e).max(v);
                    }
                }
            }
        }
        for (k, v) in init {
            let e = slot.entry(k).or_insert(0);
            *e = (*e).max(v);
        }
    }

    let mut out = Vec::new();
    for n in doc["items"].as_array().unwrap_or(&Vec::new()) {
        let name = n["metadata"]["name"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let ready = n["status"]["conditions"]
            .as_array()
            .unwrap_or(&Vec::new())
            .iter()
            .any(|c| c["type"] == "Ready" && c["status"] == "True");
        let mut requested = assigned.remove(&name).unwrap_or_default();
        requested.insert("pods".into(), pod_count.get(&name).copied().unwrap_or(0));
        out.push(eval::NodeFacts {
            ready,
            // `spec.unschedulable` is absent on a node that is not cordoned,
            // and absent has to read as schedulable rather than as unknown.
            schedulable: !n["spec"]["unschedulable"].as_bool().unwrap_or(false),
            allocatable: quantities(&n["status"]["allocatable"], bad),
            requested,
            taints: n["spec"]["taints"]
                .as_array()
                .unwrap_or(&Vec::new())
                .iter()
                .map(|t| eval::Taint {
                    key: t["key"].as_str().unwrap_or_default().to_string(),
                    effect: t["effect"].as_str().unwrap_or_default().to_string(),
                })
                .collect(),
            labels: n["metadata"]["labels"]
                .as_object()
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string())))
                        .collect()
                })
                .unwrap_or_default(),
            name,
        });
    }
    Ok(out)
}

/// Whether `kubectl auth can-i` says yes. Three answers, not two: a `no` is a
/// refusal the operator can act on, and a command that could not run at all is
/// not a refusal.
fn can_i(
    ctx: &str,
    namespace: Option<&str>,
    verb: &str,
    resource: &str,
    timeout: u64,
) -> eval::Authz {
    let mut args: Vec<String> = vec!["--context".into(), ctx.into()];
    if let Some(ns) = namespace {
        args.push("-n".into());
        args.push(ns.into());
    }
    args.extend([
        "auth".to_string(),
        "can-i".into(),
        verb.into(),
        resource.into(),
    ]);
    let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
    match kubectl_raw(&borrowed, timeout) {
        Err(e) => eval::Authz::Indeterminate(e),
        Ok(run) => match authz_of(&run) {
            // The verb and the resource are added HERE and not inside
            // `authz_of`, so that the sentence names what was refused: «cannot
            // list pods» is actionable and «the cluster answered no» is not.
            eval::Authz::Refused(_) => eval::Authz::Refused(format!("cannot {verb} {resource}")),
            other => other,
        },
    }
}

/// One destination, read now. Never fails: every failure becomes a state in the
/// facts, because a destination that could not be read has to appear in the
/// table with the reason, and an error return would remove the row entirely —
/// which is the one thing D3 reserves for a destination the operator never
/// named.
fn read_context(ctx: &str, timeout: u64) -> eval::DestinationFacts {
    let mut bad: Vec<String> = Vec::new();
    let namespace = kubectl(
        &[
            "config",
            "view",
            "--minify",
            "--context",
            ctx,
            "-o",
            "jsonpath={..namespace}",
        ],
        timeout,
    )
    .map(|s| s.trim().to_string())
    .ok()
    .filter(|s| !s.is_empty())
    .unwrap_or_else(|| "default".to_string());

    let cluster_authz = can_i(ctx, None, "list", "nodes", timeout);
    let namespace_authz = can_i(ctx, Some(&namespace), "list", "pods", timeout);

    // D3 collapses aliases by VERIFIED IDENTITY, never by name. The `uid` of
    // the `kube-system` namespace is the identifier Kubernetes itself uses for
    // «this cluster», and it is read rather than derived from the server URL —
    // two names for one cluster commonly differ in the URL (a load balancer and
    // a node address) and agree in the uid, which is the case name-matching
    // gets wrong in both directions.
    let identity = kubectl(
        &[
            "--context",
            ctx,
            "get",
            "namespace",
            "kube-system",
            "-o",
            "jsonpath={.metadata.uid}",
        ],
        timeout,
    )
    .ok()
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty());

    let (nodes, read_error) = match nodes_of(ctx, timeout, &mut bad) {
        Ok(n) => (n, None),
        Err(e) => (Vec::new(), Some(e)),
    };

    let quota = kubectl(
        &[
            "--context",
            ctx,
            "-n",
            &namespace,
            "get",
            "resourcequota",
            "-o",
            "json",
        ],
        timeout,
    )
    .ok()
    .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
    .and_then(|doc| {
        // Several quotas in one namespace all bind, so the tightest of each
        // resource is the one that decides. Taking the first would let a second,
        // stricter quota pass unseen.
        let items = doc["items"].as_array()?.clone();
        if items.is_empty() {
            return None;
        }
        let mut hard: BTreeMap<String, i64> = BTreeMap::new();
        let mut used: BTreeMap<String, i64> = BTreeMap::new();
        for q in &items {
            for (k, v) in quantities(&q["status"]["hard"], &mut bad) {
                hard.entry(k).and_modify(|e| *e = (*e).min(v)).or_insert(v);
            }
            for (k, v) in quantities(&q["status"]["used"], &mut bad) {
                used.entry(k).and_modify(|e| *e = (*e).max(v)).or_insert(v);
            }
        }
        Some(eval::QuotaFacts {
            namespace: namespace.clone(),
            hard,
            used,
        })
    });

    eval::DestinationFacts {
        names: vec![ctx.to_string()],
        identity,
        namespace,
        cluster_authz,
        namespace_authz,
        taken_unix: now_unix(),
        nodes,
        quota,
        // Resolved by `read_destinations` once the aliases are collapsed; a
        // per-context answer would be taken twice for one destination.
        country: cat::CountryOf::Unknown {
            reason: "the country was not resolved".into(),
        },
        read_error: read_error.or_else(|| (!bad.is_empty()).then(|| bad.join("; "))),
    }
}

/// Collapses two names for one cluster into one destination (D3).
///
/// The key is the verified identity **and the namespace**: two contexts of the
/// same cluster that select different namespaces are not one destination, because
/// the namespace is what the quota and the per-namespace authorization are about,
/// and collapsing them would answer one request with the other's permissions.
/// A destination with no verified identity is never collapsed — D3 says «never
/// by name», and an unverified pair is exactly the pair name-matching would have
/// merged.
pub(crate) fn collapse_aliases(
    mut facts: Vec<eval::DestinationFacts>,
) -> Vec<eval::DestinationFacts> {
    let mut out: Vec<eval::DestinationFacts> = Vec::new();
    for f in facts.drain(..) {
        let merged = f.identity.as_ref().and_then(|id| {
            out.iter_mut()
                .find(|o| o.identity.as_ref() == Some(id) && o.namespace == f.namespace)
        });
        match merged {
            Some(o) => {
                o.names.extend(f.names);
                o.names.sort();
                o.names.dedup();
            }
            None => out.push(f),
        }
    }
    out
}

/// Reads every destination the request names, in parallel, each with its own
/// bounded timeout (F2).
fn read_destinations(
    spec: &ComputePlacementSpec,
    timeout: u64,
    sites: &cat::Sites,
    catalogue: Option<&cat::Catalogue>,
) -> Vec<eval::DestinationFacts> {
    let contexts = &spec.destinations.kubeconfig_contexts;
    let mut facts: Vec<eval::DestinationFacts> = std::thread::scope(|s| {
        let handles: Vec<_> = contexts
            .iter()
            .map(|ctx| s.spawn(move || read_context(ctx, timeout)))
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join().unwrap_or_else(|_| eval::DestinationFacts {
                    names: vec!["<panicked>".into()],
                    identity: None,
                    namespace: String::new(),
                    cluster_authz: eval::Authz::Indeterminate("the read panicked".into()),
                    namespace_authz: eval::Authz::Indeterminate("the read panicked".into()),
                    taken_unix: now_unix(),
                    nodes: Vec::new(),
                    quota: None,
                    country: cat::CountryOf::Unknown {
                        reason: "the read panicked, so no node label was seen".into(),
                    },
                    read_error: Some("the read panicked".into()),
                })
            })
            .collect()
    });

    // Engine destinations (D3's second source) are read through the node
    // contract of ADR-0116, which this phase does not read. They are reported as
    // indeterminate rather than dropped: dropping would make `nodes: [a, b]`
    // read as a request that named nothing, and guessing their headroom is the
    // estimate D6's last bullet forbids.
    for node in &spec.destinations.nodes {
        facts.push(eval::DestinationFacts {
            names: vec![node.clone()],
            identity: None,
            namespace: String::new(),
            cluster_authz: eval::Authz::Indeterminate(
                "an engine destination is read through the node contract of ADR-0116; \
                 ADR-0141 F2 reads Kubernetes destinations only"
                    .into(),
            ),
            namespace_authz: eval::Authz::Allowed,
            taken_unix: now_unix(),
            nodes: Vec::new(),
            quota: None,
            country: cat::CountryOf::Unknown {
                reason: "an engine destination is read through the node contract of ADR-0116, \
                         which this phase does not read, so it carries no region label here"
                    .into(),
            },
            read_error: None,
        });
    }

    // The country is resolved AFTER the aliases are collapsed, and from the
    // nodes of the destination as it ended up: two contexts of one cluster are
    // one destination with one set of nodes, and resolving before the collapse
    // would ask the same question twice and could answer it twice.
    let mut facts = collapse_aliases(facts);
    for f in &mut facts {
        if f.nodes.is_empty() {
            continue;
        }
        let labels: Vec<BTreeMap<String, String>> =
            f.nodes.iter().map(|n| n.labels.clone()).collect();
        f.country = cat::country_of(&labels, sites, catalogue);
    }
    facts
}

/// `policy.latency` as the evaluator needs it, in both of its shapes: the
/// figures the arithmetic uses and the record they go into.
///
/// Built here and not in the evaluator so that the defaults a manifest did not
/// write — the 300 s window, 30 samples, 60 s validity, 5 % failures — are the
/// ones `serde` already filled in, rather than a second set of defaults free to
/// drift from them.
fn latency_policy(l: &LatencySpec) -> (eval::LatencyPolicy, eval::LatencyPolicyRecord) {
    (
        eval::LatencyPolicy {
            max_ms: l.max_ms,
            tolerance_ms: l.tolerance_ms,
            window_seconds: l.window_seconds,
            min_samples: l.min_samples,
            max_age_seconds: l.max_age_seconds,
            max_failure_ratio: l.max_failure_ratio,
        },
        eval::LatencyPolicyRecord {
            metric: l.metric.clone(),
            max_ms: l.max_ms,
            tolerance_ms: l.tolerance_ms,
            baseline_ref: l.baseline_ref.clone(),
            window_seconds: l.window_seconds,
            min_samples: l.min_samples,
            max_age_seconds: l.max_age_seconds,
            max_failure_ratio: l.max_failure_ratio,
        },
    )
}

// ===== ADR-0141 F3: the origin, the endpoint and the probe =====

/// Where this invocation may claim to be measuring FROM (D5).
///
/// D5's rule is blunt and it is the whole of this function: **the location of
/// the CLI is not an origin** unless it is on the relevant network and says so.
/// So an origin is accepted only when it resolves to *this* host:
///
/// - `hostRef` names this host, by hostname or by the loopback spellings.
/// - `zoneRef` or `regionRef` names the zone or region **this node declares**,
///   in ADR-0115's validated vocabulary, read from the node record rather than
///   from a flag. ADR-0115's open question 2 was answered for this, its first
///   consumer: a region without a zone is a complete origin, because nothing is
///   inferred from the hierarchy.
///
/// Anything else is not a refusal of the request — it is a refusal to pretend
/// that a round trip taken here answers for a vantage point somewhere else.
fn resolve_origin(origin: &OriginSpec) -> std::result::Result<String, String> {
    // The node record is read through `cmd::node::load`, the reader that
    // already exists, and not through a path and a decoder of this file's own.
    // `node_record_one_writer_gate.py` caught the first attempt doing exactly
    // that — ADR-0101 A6 and ADR-0115 §3 keep ONE decoder, which owns what an
    // absent file means and what a damaged one says. An absent record here is
    // «this node declares no zone», which is an answer the refusals below give
    // by name.
    let labels: BTreeMap<String, String> = super::node::load()
        .map(|record| record.metadata.labels.into_iter().collect())
        .unwrap_or_default();
    let here = |key: &str| labels.get(key).cloned();

    if let Some(host) = &origin.host_ref {
        let mine = std::fs::read_to_string("/proc/sys/kernel/hostname")
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if host == &mine || host == "localhost" || host == "127.0.0.1" || host == "::1" {
            return Ok(format!("host={host}"));
        }
        return Err(format!(
            "origin.hostRef is '{host}' and this is '{mine}': ADR-0141 D5 does not accept the \
             CLI's own location as a vantage point for somewhere else, and this phase has no \
             authenticated probe in '{host}' to ask"
        ));
    }
    if let Some(zone) = &origin.zone_ref {
        let mine = here(delonix_model::node_meta::TOPOLOGY_ZONE);
        return match mine.as_deref() {
            Some(z) if z == zone => Ok(format!("zone={zone}")),
            Some(z) => Err(format!(
                "origin.zoneRef is '{zone}' and this node declares zone '{z}' \
                 (topology.delonix.io/zone)"
            )),
            None => Err(format!(
                "origin.zoneRef is '{zone}' and this node declares no \
                 topology.delonix.io/zone, so there is nothing to match it against"
            )),
        };
    }
    if let Some(region) = &origin.region_ref {
        let mine = here(delonix_model::node_meta::TOPOLOGY_REGION);
        return match mine.as_deref() {
            Some(r) if r == region => Ok(format!("region={region}")),
            Some(r) => Err(format!(
                "origin.regionRef is '{region}' and this node declares region '{r}' \
                 (topology.delonix.io/region)"
            )),
            None => Err(format!(
                "origin.regionRef is '{region}' and this node declares no \
                 topology.delonix.io/region, so there is nothing to match it against"
            )),
        };
    }
    Err("policy.latency.origin names no host, zone or region".into())
}

/// The endpoint a destination is probed at: the API server of its kubeconfig
/// context.
///
/// It is the one endpoint this phase can be sure is **authorized** — the
/// operator named the context, which is what D3 means by authorization — and it
/// sits on the region and the network path the destination is reached by. It is
/// NOT the service, and the record says so rather than implying otherwise: the
/// `endpoint` field carries the URL and the table prints it, so a reader can see
/// what the figure is a figure of. A per-destination service endpoint would need
/// a field ADR-0141's shape does not define, and inventing one here would be
/// this phase deciding a thing the ADR did not.
fn endpoint_of(ctx: &str, timeout: u64) -> std::result::Result<(String, u16), String> {
    let raw = kubectl(
        &[
            "config",
            "view",
            "--minify",
            "--context",
            ctx,
            "-o",
            "jsonpath={.clusters[0].cluster.server}",
        ],
        timeout,
    )?;
    let url = raw.trim();
    if url.is_empty() {
        return Err(format!("context '{ctx}' declares no cluster server"));
    }
    // No URL crate for this: the shape is `https://host:port` or `https://host`,
    // and reaching for a parser would add a dependency ADR-0141 D8 refuses for
    // the Kubernetes client and this is the same argument.
    let after = url.split("://").nth(1).unwrap_or(url);
    let hostport = after.split('/').next().unwrap_or(after);
    // An IPv6 literal is bracketed, and splitting it on ':' would cut the
    // address in half.
    if let Some(rest) = hostport.strip_prefix('[') {
        let (host, tail) = rest
            .split_once(']')
            .ok_or_else(|| format!("context '{ctx}': '{url}' has an unclosed IPv6 literal"))?;
        let port = tail.strip_prefix(':').unwrap_or("443");
        let port: u16 = port
            .parse()
            .map_err(|_| format!("context '{ctx}': '{url}' has no readable port"))?;
        return Ok((host.to_string(), port));
    }
    match hostport.rsplit_once(':') {
        Some((host, port)) => {
            let port: u16 = port
                .parse()
                .map_err(|_| format!("context '{ctx}': '{url}' has no readable port"))?;
            Ok((host.to_string(), port))
        }
        None => Ok((hostport.to_string(), 443)),
    }
}

/// Takes one series of TCP connect times (D5's metric).
///
/// A connect is timed and then DROPPED: nothing is sent and nothing is read, so
/// the figure is the round trip to the port and not the latency of any request.
/// Each attempt carries the same per-attempt timeout, and a timeout counts as a
/// failure rather than as a very slow sample — counting it as a sample would put
/// the timeout itself into the 95th percentile and make the policy's own
/// patience look like the network's.
fn probe(
    host: &str,
    port: u16,
    origin: &str,
    attempts: u32,
    failure_budget: u32,
    per_attempt: std::time::Duration,
) -> LatencySeriesOrError {
    use std::net::ToSocketAddrs;
    let endpoint = format!("{host}:{port}");
    let addr = match endpoint.to_socket_addrs() {
        Ok(mut it) => match it.next() {
            Some(a) => a,
            None => return Err(format!("'{endpoint}' resolved to no address")),
        },
        Err(e) => return Err(format!("'{endpoint}' did not resolve: {e}")),
    };
    let mut samples: Vec<f64> = Vec::with_capacity(attempts as usize);
    let mut failures = 0u32;
    let mut made = 0u32;
    let series_started = std::time::Instant::now();
    for _ in 0..attempts {
        made += 1;
        let started = std::time::Instant::now();
        match std::net::TcpStream::connect_timeout(&addr, per_attempt) {
            Ok(stream) => {
                let elapsed = started.elapsed();
                drop(stream);
                samples.push(elapsed.as_secs_f64() * 1000.0);
            }
            Err(_) => failures += 1,
        }
        // Once the failure budget is spent the series can no longer pass the
        // ratio of D5 whatever the remaining attempts do, so continuing is pure
        // waiting: thirty attempts at a fifteen-second timeout against an
        // unreachable endpoint is seven and a half minutes to learn what the
        // fourth attempt already proved. `attempts` records what was actually
        // made, not what was planned, because D5 requires attempts to be
        // recorded and a planned number is not a measurement.
        if failures > failure_budget {
            break;
        }
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    Ok(eval::LatencySeries {
        endpoint,
        origin: origin.to_string(),
        metric: "tcpConnectP95".into(),
        attempts: made,
        failures,
        samples_ms: samples,
        taken_unix: now_unix(),
        span_seconds: series_started.elapsed().as_secs(),
    })
}

type LatencySeriesOrError = std::result::Result<eval::LatencySeries, String>;

/// Probes every destination, in parallel, once the origin has been accepted.
///
/// A destination whose probe could not even start gets a series of zero samples
/// with its attempts counted as failures, so that `judge_series` reaches the
/// same `Unknown` through the same arithmetic instead of through a second code
/// path that could disagree with it.
fn take_series(
    contexts: &[String],
    origin: &str,
    attempts: u32,
    failure_budget: u32,
    timeout: u64,
) -> BTreeMap<String, eval::LatencySeries> {
    let per_attempt = std::time::Duration::from_secs(timeout.max(1));
    std::thread::scope(|s| {
        let handles: Vec<_> = contexts
            .iter()
            .map(|ctx| {
                s.spawn(move || {
                    let series = match endpoint_of(ctx, timeout) {
                        Ok((host, port)) => {
                            probe(&host, port, origin, attempts, failure_budget, per_attempt)
                        }
                        Err(e) => Err(e),
                    };
                    (
                        ctx.clone(),
                        series.unwrap_or_else(|e| eval::LatencySeries {
                            endpoint: format!("<unreached: {e}>"),
                            origin: origin.to_string(),
                            metric: "tcpConnectP95".into(),
                            attempts,
                            failures: attempts,
                            samples_ms: Vec::new(),
                            taken_unix: now_unix(),
                            span_seconds: 0,
                        }),
                    )
                })
            })
            .collect();
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, body).unwrap();
        p
    }

    fn target(kind: TargetKind, r: &str) -> TargetSpec {
        TargetSpec {
            kind,
            manifest_ref: r.into(),
        }
    }

    /// A Pod that declares only `limits` asks for those limits. This is the
    /// case the whole tree is written in — every `resources:` block in
    /// `examples/compute/pod.yaml` has `limits` and no `requests` — so reading
    /// `requests` alone would have placed every example Pod as if it asked for
    /// nothing at all.
    #[test]
    fn a_pod_with_only_limits_still_asks_for_them() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "pod.yaml",
            // A RAW string, with the indentation that YAML needs. A `\`
            // continuation would strip exactly that indentation and leave
            // `containers:` at column 0, which parses as a document whose
            // `spec` is null — the same class of mistake as a formatter
            // joining a continued line, and it reads as «the Pod asks for
            // nothing» rather than as a broken fixture.
            r#"apiVersion: compute.delonix.io/v1beta1
kind: Pod
metadata: { name: web }
spec:
  containers:
    - image: nginx:1
      resources: { limits: { cpu: "500m", memory: 256Mi } }
"#,
        );
        let ask = ask_of_target(dir.path(), &target(TargetKind::Pod, "pod.yaml"));
        assert_eq!(ask.requests.get("cpu"), Some(&500));
        assert_eq!(ask.requests.get("memory"), Some(&(256 * 1048576)));
        assert_eq!(ask.requests.get("pods"), Some(&1));
        assert!(ask.indeterminate.is_empty(), "{:?}", ask.indeterminate);
    }

    /// Kubernetes' effective request: the regular containers are SUMMED and
    /// each resource is then raised to the largest single init container, never
    /// added to it. Here two containers want 500m each and one init container
    /// wants 2000m: the answer is 2000m, not 3000m and not 1000m.
    #[test]
    fn init_containers_raise_the_request_and_are_not_added_to_it() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "pod.yaml",
            r#"kind: Pod
spec:
  initContainers:
    - image: m:1
      resources: { requests: { cpu: "2" } }
    - image: m:2
      resources: { requests: { cpu: "1" } }
  containers:
    - image: a:1
      resources: { requests: { cpu: "500m" } }
    - image: b:1
      resources: { requests: { cpu: "500m" } }
"#,
        );
        let ask = ask_of_target(dir.path(), &target(TargetKind::Pod, "pod.yaml"));
        assert_eq!(ask.requests.get("cpu"), Some(&2000));
    }

    /// `requests` wins over `limits` when both are there, which is the
    /// direction Kubernetes schedules in.
    #[test]
    fn requests_win_over_limits_when_both_are_declared() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "pod.yaml",
            r#"kind: Pod
spec:
  nodeSelector: { disk: ssd }
  tolerations: [ { key: dedicated, operator: Exists } ]
  containers:
    - image: a:1
      resources:
        requests: { cpu: "250m" }
        limits: { cpu: "2" }
"#,
        );
        let ask = ask_of_target(dir.path(), &target(TargetKind::Pod, "pod.yaml"));
        assert_eq!(ask.requests.get("cpu"), Some(&250));
        assert_eq!(
            ask.node_selector.get("disk").map(String::as_str),
            Some("ssd")
        );
        assert!(ask.tolerates.contains("dedicated"));
    }

    /// A VM's vCPU count is cores, and the comparison happens in millicores.
    #[test]
    fn a_vm_asks_in_millicores_and_bytes() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "vm.yaml",
            "kind: VirtualMachine\nspec: { cpus: 4, memory: 8Gi }\n",
        );
        let ask = ask_of_target(dir.path(), &target(TargetKind::VirtualMachine, "vm.yaml"));
        assert_eq!(ask.requests.get("cpu"), Some(&4000));
        assert_eq!(ask.requests.get("memory"), Some(&(8 * 1073741824)));
    }

    /// Four ways the ask cannot be read, and each of them is NAMED rather than
    /// silently becoming a request for nothing — a request for nothing would be
    /// eligible everywhere and would win every ranking.
    #[test]
    fn an_unreadable_target_is_named_and_never_a_request_for_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let missing = ask_of_target(dir.path(), &target(TargetKind::Pod, "absent.yaml"));
        assert!(missing.indeterminate[0].contains("could not be read"));

        write(dir.path(), "other.yaml", "kind: Network\nspec: {}\n");
        let wrong = ask_of_target(dir.path(), &target(TargetKind::Pod, "other.yaml"));
        assert!(wrong.indeterminate[0].contains("no document of kind 'Pod'"));

        write(
            dir.path(),
            "odd.yaml",
            "kind: Pod\nspec:\n  containers:\n    - image: a:1\n      resources: { limits: { cpu: plenty } }\n",
        );
        let odd = ask_of_target(dir.path(), &target(TargetKind::Pod, "odd.yaml"));
        assert!(
            odd.indeterminate[0].contains("'plenty' is not a quantity"),
            "{:?}",
            odd.indeterminate
        );

        write(dir.path(), "db.yaml", "kind: Database\nspec: {}\n");
        let db = ask_of_target(dir.path(), &target(TargetKind::Database, "db.yaml"));
        assert!(db.indeterminate[0].contains("ADR-0133's placement block"));
    }

    fn facts(name: &str, identity: Option<&str>, namespace: &str) -> eval::DestinationFacts {
        eval::DestinationFacts {
            names: vec![name.into()],
            identity: identity.map(str::to_string),
            namespace: namespace.into(),
            cluster_authz: eval::Authz::Allowed,
            namespace_authz: eval::Authz::Allowed,
            taken_unix: 1,
            nodes: Vec::new(),
            quota: None,
            country: cat::CountryOf::Unknown {
                reason: "no node carries a region label".into(),
            },
            read_error: None,
        }
    }

    /// D3 collapses aliases **by verified identity, never by name**. Two
    /// contexts of one cluster become one destination that carries both names;
    /// two contexts with no verified identity stay two, which is the pair
    /// name-matching would have merged wrongly in either direction.
    #[test]
    fn two_names_for_one_cluster_collapse_only_on_a_verified_identity() {
        let collapsed = collapse_aliases(vec![
            facts("prod-ao", Some("uid-1"), "apps"),
            facts("prod-ao-lb", Some("uid-1"), "apps"),
            facts("prod-na", Some("uid-2"), "apps"),
        ]);
        assert_eq!(collapsed.len(), 2);
        assert_eq!(
            collapsed[0].names,
            vec!["prod-ao".to_string(), "prod-ao-lb".to_string()]
        );

        // No identity: never collapsed, however alike the names look.
        let unverified = collapse_aliases(vec![
            facts("prod-ao", None, "apps"),
            facts("prod-ao", None, "apps"),
        ]);
        assert_eq!(unverified.len(), 2);
    }

    /// One cluster and two namespaces is two destinations, because the
    /// namespace is what the quota and the per-namespace authorization of D3
    /// are about. Collapsing them would answer one request with the other's
    /// permissions.
    #[test]
    fn one_cluster_in_two_namespaces_is_two_destinations() {
        let out = collapse_aliases(vec![
            facts("prod-apps", Some("uid-1"), "apps"),
            facts("prod-batch", Some("uid-1"), "batch"),
        ]);
        assert_eq!(out.len(), 2);
    }

    fn run(ok: bool, stdout: &str, stderr: &str) -> Run {
        Run {
            ok,
            stdout: stdout.into(),
            stderr: stderr.into(),
        }
    }

    /// A cluster that says «no» and a cluster that cannot be reached are two
    /// different answers, and the difference decides whether the destination is
    /// EXCLUDED with a reason or withheld as indeterminate.
    ///
    /// This is a defect found by re-reading the code rather than by a failing
    /// test: `auth can-i` answers «no» on stdout and exits 1, so the refusal
    /// used to arrive as the error string «`kubectl …` failed: no message» —
    /// and a substring test for «no» inside it also matched `no such host`, so
    /// an unreachable cluster was reported as a cluster that refused. Read from
    /// stdout, the two cannot be confused.
    #[test]
    fn a_refusal_and_an_unreachable_cluster_are_different_answers() {
        assert_eq!(authz_of(&run(true, "yes\n", "")), eval::Authz::Allowed);
        assert_eq!(
            authz_of(&run(false, "no\n", "")),
            eval::Authz::Refused("the cluster answered 'no'".into())
        );
        // A future kubectl that stops exiting non-zero on a «no» still answers
        // «no», and must not turn every refusal into an unknown.
        assert_eq!(
            authz_of(&run(true, "no\n", "")),
            eval::Authz::Refused("the cluster answered 'no'".into())
        );
        // The case the old string match got wrong.
        assert_eq!(
            authz_of(&run(
                false,
                "",
                "Unable to connect to the server: dial tcp: lookup k8s.example: no such host\n"
            )),
            eval::Authz::Indeterminate(
                "Unable to connect to the server: dial tcp: lookup k8s.example: no such host"
                    .into()
            )
        );
        // Nothing on either stream is still not a refusal.
        assert_eq!(
            authz_of(&run(false, "", "")),
            eval::Authz::Indeterminate("no message".into())
        );
    }

    /// An engine destination is reported, not dropped. `nodes: [n1]` with no
    /// Kubernetes context must not read as a request that named no destination
    /// at all.
    #[test]
    fn an_engine_destination_is_reported_as_indeterminate_not_dropped() {
        let spec: ComputePlacementSpec = serde_yaml::from_str(
            r#"target: { kind: Pod, manifestRef: ./pod.yaml }
destinations: { nodes: [n1] }
policy: { strategy: MostHeadroom }
"#,
        )
        .unwrap();
        let read = read_destinations(&spec, 1, &cat::Sites::default(), None);
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].names, vec!["n1".to_string()]);
        assert!(matches!(
            &read[0].cluster_authz,
            eval::Authz::Indeterminate(w) if w.contains("ADR-0116")
        ));
    }
}
