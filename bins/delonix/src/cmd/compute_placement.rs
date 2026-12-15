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

use super::kinds as k;
use std::collections::BTreeMap;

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
    #[serde(default)]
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
        (Some(l), false) => {
            if l.max_ms.is_some() || l.tolerance_ms.is_some() || l.baseline_ref.is_some() {
                return bad(
                    "strategy MostHeadroom declares a latency limit it will never apply. A \
                     limit that is never applied reads as a limit that passed — drop the \
                     block, or choose a strategy that orders by it"
                        .into(),
                );
            }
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
pub fn apply(docs: &[ManifestDoc]) -> Result<()> {
    let store = ComputePlacementStore::open(state_root())?;
    for doc in manifest::of_kind(docs, k::COMPUTE_PLACEMENT) {
        let name = &doc.metadata.name;
        let spec: ComputePlacementSpec = manifest::spec_of(doc)?;
        validate(name, &spec)?;

        let previous = store.load(name).ok();
        let destinations = all_destinations(&spec);
        store.save(&ComputePlacementRecord {
            name: name.clone(),
            spec: serde_json::to_value(&doc.spec)?,
            target_kind: spec.target.kind.as_str().to_string(),
            target_ref: spec.target.manifest_ref.clone(),
            strategy: spec.policy.strategy.as_str().to_string(),
            destinations: destinations.clone(),
            // F1 evaluates nothing, so nothing has been decided. Carrying the
            // PREVIOUS decision forward would be worse than none: it would make
            // a changed policy read as already answered.
            decided_unix: None,
            labels: BTreeMap::new(),
            annotations: BTreeMap::new(),
            updated_unix: now_unix(),
        })?;

        println!(
            "{}",
            match previous {
                None => super::po::tf(
                    "computeplacement/{name}: created, {n} destinations, nothing decided yet (ADR-0141 F1)",
                    &[("name", name), ("n", &destinations.len().to_string())],
                ),
                Some(_) => super::po::tf(
                    "computeplacement/{name}: updated, {n} destinations",
                    &[("name", name), ("n", &destinations.len().to_string())],
                ),
            }
        );
    }
    Ok(())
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
pub(crate) const RECONCILED_COMPUTE_PLACEMENT_FIELDS: &[&str] =
    &["targetKind", "targetRef", "strategy", "destinations"];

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
) -> BTreeMap<String, String> {
    let mut f = BTreeMap::new();
    f.insert("targetKind".into(), target_kind.to_string());
    f.insert("targetRef".into(), target_ref.to_string());
    f.insert("strategy".into(), strategy.to_string());
    f.insert("destinations".into(), destinations.join(","));
    f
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
/// The DECIDED column prints `-` and not a date in F1, because nothing has
/// evaluated anything. An empty date column would read as «decided, long ago»;
/// a dash reads as what it is.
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
                "Decision:     none — F1 stores the Kind and decides nothing (ADR-0141 F1)"
            ),
            Some(t) => println!("Decision:     taken {} ago", output::fmt_age(t)),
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
