//! The African-cloud catalogue (ADR-0141 D7), and the residency rule it makes
//! evaluable — phase F4a.
//!
//! # What this closes
//!
//! F2 shipped `policy.residency` **validated and never evaluated**, and F3 said
//! so in the only honest way available to it: every destination came back
//! `indeterminate` with the sentence «the engine records no country for a
//! destination». That is the defect class this ADR keeps finding — a constraint
//! declared, validated, recorded, and honoured by nothing. The missing piece
//! was never the comparison; it was the **country of a destination**, which
//! ADR-0115 deliberately does not reserve (it reserves `region` and `zone` «and
//! nothing else, because a country is a legal fact and the engine does not
//! adjudicate it»).
//!
//! So a country is not invented here. It is **looked up**, from exactly two
//! places, and where neither answers, the destination stays `indeterminate`
//! with the label that was read and the file to put the answer in:
//!
//! 1. the operator's own inventory, `<root>/compute-sites.json`, which maps a
//!    cluster region to a country — the fallback F4's row in the ADR names;
//! 2. the shipped catalogue of D7, which carries each operator's regions and
//!    their physical location.
//!
//! # What this is not
//!
//! - **Not a Kind.** D7 is explicit: the catalogue «lives as data under
//!   `bins/delonix/data/`, not as a Kind». It is compiled in with
//!   `include_str!`, so a release carries exactly the entries it was built
//!   with and a reader can diff them.
//! - **Not authorization.** A catalogue entry never confers the authorization
//!   of D3. Nothing in this module reads a kubeconfig, opens a socket, or adds
//!   a destination: it only answers «which country is this destination in» and
//!   «does the policy allow it».
//! - **Not a contract.** Every entry that ships today carries
//!   `PROVIDER_API_UNVERIFIED` and the measurement that put it there. ADR-0142
//!   measured the worked case and found no public API contract discoverable;
//!   a simulation is never presented as a working integration, and an operator
//!   that was never reached is never listed as if it had been.
//!
//! # The intersection
//!
//! D7: «Residency is the intersection of the project's policy and the
//! request's, applied before any consultation». The project's half lives at
//! `<root>/compute-residency.json`. The intersection is never relaxed because
//! no alternative was found — an **empty** intersection is a policy that
//! admits nothing, and it is reported as that, not as a missing policy.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::Deserialize;

/// The catalogue of D7, compiled in. `bins/delonix/data/` is the path the ADR
/// names; a release therefore carries exactly the entries it was built with.
const CATALOGUE_JSON: &str = include_str!("../../data/africa-cloud-catalogue.json");

/// The well-known Kubernetes topology label. The engine's own vocabulary
/// (ADR-0115) uses `topology.delonix.io/region`; a cluster the operator did not
/// build with delonix uses the upstream one. Both are read, delonix's first,
/// because on a delonix-built cluster it is the one the engine wrote.
pub(crate) const REGION_LABELS: &[&str] = &[
    "topology.delonix.io/region",
    "topology.kubernetes.io/region",
];

// ---- the shipped catalogue ----

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Catalogue {
    pub(crate) schema_version: u32,
    pub(crate) provenance: Provenance,
    /// The 54 African states by ISO 3166-1 alpha-2. A code this set does not
    /// carry has an unknown continent **here**, which is why a `continent`
    /// policy over anything but `AF` is reported as unevaluable rather than
    /// quietly passed.
    pub(crate) african_countries: BTreeSet<String>,
    pub(crate) operators: Vec<Operator>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Provenance {
    pub(crate) measured_on: String,
    pub(crate) source: String,
    /// Which file this catalogue was read from, filled in by the reader and
    /// never by the file: a reader who cannot tell the shipped entries from an
    /// operator's own cannot check either.
    #[serde(skip)]
    pub(crate) read_from: String,
    /// After this date the catalogue is **expired**, which D7 grades as
    /// *unknown, with the reason* — never as «no offer».
    pub(crate) valid_until: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Operator {
    pub(crate) id: String,
    pub(crate) name: String,
    /// `None` when it was not determined. An operator whose country is unknown
    /// is never assumed to be in the country of the reader.
    pub(crate) country: Option<String>,
    pub(crate) multinational: bool,
    /// `PROVIDER_API_UNVERIFIED` where the contract could not be read, with
    /// `api_status_reason` naming what is missing.
    pub(crate) api_status: String,
    pub(crate) api_status_reason: String,
    /// Where a regional-capacity API can be READ (ADR-0141 F4b). Empty for
    /// every operator the release ships, because none was reachable to verify:
    /// an entry with no endpoint is never called, which is what keeps
    /// `PROVIDER_API_UNVERIFIED` an honest word rather than a label on a thing
    /// that gets dialled anyway.
    #[serde(default)]
    pub(crate) endpoints: Vec<Endpoint>,
    /// An availability figure the operator **declared**, with the date it was
    /// declared on and the date it stops being current. This is the ONLY input
    /// that can reach D7's `recommended` rung, because it is the only one that
    /// is «explicit, recent, sufficient availability» — a published instance
    /// type is a shape on sale and an account quota is a ceiling, and D7 grades
    /// both as *capacity unconfirmed*. `None` for every operator the release
    /// ships, because none supplied one.
    ///
    /// It is still not a reservation and still not an authorization.
    #[serde(default)]
    pub(crate) availability: Option<Availability>,
    pub(crate) regions: Vec<Region>,
}

/// An operator's dated availability declaration (ADR-0141 D7, F4b).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Availability {
    pub(crate) declared_on: String,
    /// Past this date the declaration is **not** current, and D7 grades an
    /// expired figure *unknown with the reason* — never «no offer», and never
    /// as if it still held.
    pub(crate) valid_until: String,
    /// Keyed as the ask is keyed (`cpu`, `memory`), in Kubernetes quantities so
    /// the operator writes `4` and `16Gi` rather than millicores and bytes.
    #[serde(default)]
    pub(crate) capacity: std::collections::BTreeMap<String, String>,
    /// Who said so, and where. A figure with no provenance is not explicit.
    pub(crate) source: String,
}

/// One readable endpoint of an operator. Authentication is **by reference**
/// (D7) and there is deliberately no credential here: F4b reads only the
/// documented, unauthenticated half of a compute API, so there is nothing to
/// authenticate with and nothing to leak.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Endpoint {
    /// The contract this URL speaks. `openstack-compute` is the only one F4b
    /// reads; an unknown kind is skipped rather than guessed at.
    pub(crate) kind: String,
    pub(crate) url: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Region {
    pub(crate) id: String,
    pub(crate) country: String,
    /// The values a cluster's region label takes for this region. Empty for
    /// every operator that ships today, because none was reachable to ask.
    #[serde(default)]
    pub(crate) cluster_regions: Vec<String>,
}

/// Parses the shipped catalogue. A panic here is a build-time defect, not a
/// runtime one — the file is `include_str!`'d — so this returns a `Result` and
/// the one caller turns a failure into «the catalogue could not be read», which
/// D7 grades as *unknown* and which never changes the local decision.
pub(crate) fn shipped() -> std::result::Result<Catalogue, String> {
    let mut c = parse_catalogue(CATALOGUE_JSON)?;
    c.provenance.read_from = "the catalogue compiled into this build".into();
    Ok(c)
}

/// The catalogue in force: the operator's own if there is one, else the shipped
/// one. D7 calls for «a configurable catalogue», and this is that word — an
/// operator who has measured entries of their own does not have to rebuild the
/// engine to carry them.
///
/// A file that exists and cannot be parsed is an **error**, as with the other
/// two operator files: a catalogue that silently became the shipped one would
/// answer with entries the operator did not choose, under their own heading.
pub(crate) fn in_force(root: &Path) -> std::result::Result<Catalogue, String> {
    let path = root.join("africa-cloud-catalogue.json");
    match std::fs::read_to_string(&path) {
        Ok(raw) => {
            let mut c = parse_catalogue(&raw).map_err(|e| format!("{}: {e}", path.display()))?;
            c.provenance.read_from = path.display().to_string();
            Ok(c)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => shipped(),
        Err(e) => Err(format!(
            "{}: {e} — a catalogue that cannot be read is not an absent catalogue",
            path.display()
        )),
    }
}

pub(crate) fn parse_catalogue(raw: &str) -> std::result::Result<Catalogue, String> {
    let c: Catalogue =
        serde_json::from_str(raw).map_err(|e| format!("the africa-cloud catalogue: {e}"))?;
    if c.schema_version != 1 {
        return Err(format!(
            "the africa-cloud catalogue declares schemaVersion {}, and this build reads 1",
            c.schema_version
        ));
    }
    Ok(c)
}

// ---- the operator's own inventory ----

/// `<root>/compute-sites.json` — the operator-supplied fallback.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Sites {
    /// Absent means 1: the first shape had none, and a file written against it
    /// is still a valid file. A version this build does not read is REFUSED,
    /// because a key it silently ignored would be a country it silently did
    /// not apply.
    #[serde(default)]
    pub(crate) schema_version: Option<u32>,
    #[serde(default)]
    pub(crate) sites: Vec<Site>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Site {
    /// The value the cluster's region label carries.
    pub(crate) cluster_region: String,
    /// ISO 3166-1 alpha-2, upper case.
    pub(crate) country: String,
}

pub(crate) fn parse_sites(raw: &str) -> std::result::Result<Sites, String> {
    let s: Sites = serde_json::from_str(raw).map_err(|e| format!("compute-sites.json: {e}"))?;
    if !matches!(s.schema_version, None | Some(1)) {
        return Err(format!(
            "compute-sites.json declares schemaVersion {}, and this build reads 1",
            s.schema_version.unwrap_or(1)
        ));
    }
    for site in &s.sites {
        if site.country.len() != 2 || !site.country.chars().all(|c| c.is_ascii_uppercase()) {
            return Err(format!(
                "compute-sites.json: region '{}' has country '{}' — ISO 3166-1 alpha-2, upper \
                 case (AO, NA, ZA). A code that matches no policy would read as 'excluded by \
                 residency' rather than as the typo it is",
                site.cluster_region, site.country
            ));
        }
    }
    Ok(s)
}

// ---- the project's half of the policy ----

/// `<root>/compute-residency.json` — the project's residency policy, which D7
/// intersects with the request's.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectResidency {
    /// As on [`Sites`]: absent means 1, and anything else is refused.
    #[serde(default)]
    pub(crate) schema_version: Option<u32>,
    #[serde(default)]
    pub(crate) continent: Option<String>,
    #[serde(default)]
    pub(crate) allowed_countries: Vec<String>,
}

pub(crate) fn parse_project_residency(raw: &str) -> std::result::Result<ProjectResidency, String> {
    let p: ProjectResidency =
        serde_json::from_str(raw).map_err(|e| format!("compute-residency.json: {e}"))?;
    if !matches!(p.schema_version, None | Some(1)) {
        return Err(format!(
            "compute-residency.json declares schemaVersion {}, and this build reads 1",
            p.schema_version.unwrap_or(1)
        ));
    }
    for c in &p.allowed_countries {
        if c.len() != 2 || !c.chars().all(|ch| ch.is_ascii_uppercase()) {
            return Err(format!(
                "compute-residency.json: allowedCountries has '{c}' — ISO 3166-1 alpha-2, \
                 upper case"
            ));
        }
    }
    Ok(p)
}

// ---- the intersection ----

/// The effective residency policy, and where each half came from.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Residency {
    /// `None` when neither half declares one.
    pub(crate) continent: Option<String>,
    /// `None` when neither half lists countries — which is «this policy says
    /// nothing about countries», NOT «no country is allowed».
    pub(crate) allowed_countries: Option<BTreeSet<String>>,
    /// Named so the record says which document bound the request, and so that
    /// «the project forbade it» cannot be mistaken for «you asked for it».
    pub(crate) sources: Vec<String>,
}

/// The result of intersecting the two halves.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Intersection {
    /// Nothing is declared anywhere: residency does not constrain this request.
    Unconstrained,
    Policy(Residency),
    /// The two halves admit nothing in common. D7: residency «is never relaxed
    /// because no alternative was found», so this is a policy that admits no
    /// destination, and it is reported as that.
    Empty(String),
}

/// Intersects the project's policy with the request's.
///
/// `request_*` is `spec.policy.residency`; `project` is
/// `<root>/compute-residency.json`. Either may be absent.
pub(crate) fn intersect(
    project: Option<&ProjectResidency>,
    request_continent: Option<&str>,
    request_countries: &[String],
) -> Intersection {
    let project_continent = project.and_then(|p| p.continent.as_deref());
    let project_countries: Vec<String> = project
        .map(|p| p.allowed_countries.clone())
        .unwrap_or_default();

    let mut sources: Vec<String> = Vec::new();

    // ---- continent ----
    let continent = match (project_continent, request_continent) {
        (Some(p), Some(r)) if p != r => {
            return Intersection::Empty(format!(
                "the project's policy allows continent '{p}' and this request asks for '{r}': \
                 the intersection is empty, and residency is never relaxed because no \
                 alternative was found (ADR-0141 D7)"
            ));
        }
        (Some(p), Some(_)) => {
            sources.push(format!("continent {p} (both halves)"));
            Some(p.to_string())
        }
        (Some(p), None) => {
            sources.push(format!("continent {p} (the project's policy)"));
            Some(p.to_string())
        }
        (None, Some(r)) => {
            sources.push(format!("continent {r} (this request)"));
            Some(r.to_string())
        }
        (None, None) => None,
    };

    // ---- countries ----
    let allowed_countries = match (project_countries.is_empty(), request_countries.is_empty()) {
        (true, true) => None,
        (false, true) => {
            let set: BTreeSet<String> = project_countries.iter().cloned().collect();
            sources.push(format!("countries {} (the project's policy)", join(&set)));
            Some(set)
        }
        (true, false) => {
            let set: BTreeSet<String> = request_countries.iter().cloned().collect();
            sources.push(format!("countries {} (this request)", join(&set)));
            Some(set)
        }
        (false, false) => {
            let p: BTreeSet<String> = project_countries.iter().cloned().collect();
            let r: BTreeSet<String> = request_countries.iter().cloned().collect();
            let both: BTreeSet<String> = p.intersection(&r).cloned().collect();
            if both.is_empty() {
                return Intersection::Empty(format!(
                    "the project's policy allows {} and this request asks for {}: the \
                     intersection is empty, and residency is never relaxed because no \
                     alternative was found (ADR-0141 D7)",
                    join(&p),
                    join(&r)
                ));
            }
            sources.push(format!(
                "countries {} (both halves intersected)",
                join(&both)
            ));
            Some(both)
        }
    };

    if continent.is_none() && allowed_countries.is_none() {
        return Intersection::Unconstrained;
    }
    Intersection::Policy(Residency {
        continent,
        allowed_countries,
        sources,
    })
}

fn join(s: &BTreeSet<String>) -> String {
    s.iter().cloned().collect::<Vec<_>>().join(", ")
}

// ---- the country of a destination ----

/// Where a destination is, as far as this engine can establish it.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", tag = "state")]
pub(crate) enum CountryOf {
    Known {
        code: String,
        /// Which lookup answered, so the reader can correct the right file.
        source: String,
    },
    /// The country could not be established. Never a default, never the
    /// reader's own country, and never «allowed because nothing said no».
    Unknown { reason: String },
}

/// Resolves the country of a destination from the labels its nodes carry.
///
/// `node_labels` is one map per node, as it was read. Two nodes that disagree
/// about the region are **not** resolved to either: a destination that straddles
/// two regions has no single country, and picking one would place a workload in
/// a country the policy was never shown.
pub(crate) fn country_of(
    node_labels: &[BTreeMap<String, String>],
    sites: &Sites,
    catalogue: Option<&Catalogue>,
) -> CountryOf {
    let mut regions: BTreeSet<String> = BTreeSet::new();
    let mut label_used: Option<&str> = None;
    for labels in node_labels {
        let found = REGION_LABELS
            .iter()
            .find_map(|k| labels.get(*k).map(|v| (*k, v.clone())));
        if let Some((k, v)) = found {
            label_used.get_or_insert(k);
            regions.insert(v);
        }
    }

    if regions.is_empty() {
        return CountryOf::Unknown {
            reason: format!(
                "no node carries a region label ({}), so there is nothing to look a country up \
                 by — label the nodes, or map the region in <root>/compute-sites.json",
                REGION_LABELS.join(" or ")
            ),
        };
    }
    if regions.len() > 1 {
        return CountryOf::Unknown {
            reason: format!(
                "the nodes disagree about the region ({}), so this destination has no single \
                 country; a workload is never placed by picking one of them",
                join(&regions)
            ),
        };
    }
    let region = regions.iter().next().expect("one region").clone();

    // 1. The operator's own inventory wins: it is a declaration by the person
    //    who runs the cluster, and the catalogue is a measurement from outside.
    if let Some(s) = sites.sites.iter().find(|s| s.cluster_region == region) {
        return CountryOf::Known {
            code: s.country.clone(),
            source: format!("<root>/compute-sites.json, region '{region}'"),
        };
    }

    // 2. The shipped catalogue of D7.
    if let Some(cat) = catalogue {
        for op in &cat.operators {
            for r in &op.regions {
                if r.cluster_regions.contains(&region) {
                    return CountryOf::Known {
                        code: r.country.clone(),
                        source: format!(
                            "the africa-cloud catalogue, operator '{}' region '{}'",
                            op.id, r.id
                        ),
                    };
                }
            }
        }
    }

    // The label that carried the region is named, and not only the value: on a
    // cluster that carries both, «ao-lda-1 is unmapped» sends the reader to look
    // at the wrong one. `label_used` exists for this sentence — it was assigned
    // and never read in the first version, which is the same defect this phase
    // closed three times over.
    let label = label_used.unwrap_or(REGION_LABELS[0]);
    CountryOf::Unknown {
        reason: format!(
            "region '{region}' (from {label}) is in neither <root>/compute-sites.json nor the \
             africa-cloud catalogue, so its country is not established; add it to \
             compute-sites.json"
        ),
    }
}

// ---- the verdict ----

/// What residency does to one destination.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ResidencyBar {
    /// The policy forbids this destination, and says why.
    Excluded(String),
    /// The policy could not be applied to this destination, and says why.
    Indeterminate(String),
}

/// Applies the effective policy to one destination's country.
///
/// Returns `None` when residency admits the destination — which includes the
/// case where no policy is declared at all.
pub(crate) fn residency_bar(
    policy: Option<&Residency>,
    country: &CountryOf,
    african_countries: &BTreeSet<String>,
) -> Option<ResidencyBar> {
    let policy = policy?;
    let (code, source) = match country {
        CountryOf::Unknown { reason } => {
            return Some(ResidencyBar::Indeterminate(format!(
                "a residency policy is in force ({}) and the country of this destination is \
                 not established: {reason}",
                policy.sources.join("; ")
            )));
        }
        CountryOf::Known { code, source } => (code, source),
    };

    if let Some(allowed) = &policy.allowed_countries {
        if !allowed.contains(code) {
            return Some(ResidencyBar::Excluded(format!(
                "country {code} (read from {source}) is not in the effective residency policy \
                 ({})",
                policy.sources.join("; ")
            )));
        }
    }

    if let Some(cont) = &policy.continent {
        if cont == "AF" {
            if !african_countries.contains(code) {
                return Some(ResidencyBar::Excluded(format!(
                    "country {code} (read from {source}) is not one of the 54 African states \
                     the shipped catalogue lists, and this policy allows continent AF"
                )));
            }
        } else {
            return Some(ResidencyBar::Indeterminate(format!(
                "this policy allows continent {cont}, and the shipped catalogue maps only \
                 Africa: whether {code} is in {cont} is not a fact this build carries, and a \
                 continent is never inferred from a country code"
            )));
        }
    }

    None
}

// ---- the external-offers answer (D7), printed as a second answer ----

/// Days since 1970-01-01 for a `YYYY-MM-DD` date, or `None` if it is not one.
///
/// Howard Hinnant's `days_from_civil`, which is the standard proleptic-Gregorian
/// conversion. Written out rather than pulled in: this file needs one date
/// comparison, and a dependency for it would be a new edge in the layer graph
/// the architecture gate measures.
pub(crate) fn days_from_civil(date: &str) -> Option<i64> {
    let mut parts = date.split('-');
    let y: i64 = parts.next()?.parse().ok()?;
    let m: i64 = parts.next()?.parse().ok()?;
    let d: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

/// Whether the catalogue has passed its `validUntil`.
///
/// A validity that does not parse is **expired**, never «valid»: the one
/// failure mode that must not be silent is a stale entry read as current. And
/// an expired catalogue is never dialled (F4b) — D7 grades it *unknown*, and
/// reading an endpoint recorded under figures nobody has rechecked would be
/// treating the expiry as a formality.
pub(crate) fn is_expired(cat: &Catalogue, now_unix: u64) -> bool {
    let today = (now_unix / 86_400) as i64;
    match days_from_civil(&cat.provenance.valid_until) {
        Some(until) => today > until,
        None => true,
    }
}

/// The one line that says where these entries came from and until when.
pub(crate) fn provenance_line(cat: &Catalogue) -> String {
    format!(
        "external offers: {} operator(s) from {}, measured {} and valid until {} ({})\n",
        cat.operators.len(),
        cat.provenance.read_from,
        cat.provenance.measured_on,
        cat.provenance.valid_until,
        cat.provenance.source
    )
}

/// The advisory half of D7, as F4a can honestly answer it.
///
/// The local decision is printed FIRST by the caller and this after it, because
/// D7 requires exactly that order and requires that a catalogue failure never
/// change the first answer. What this returns is never a destination, never an
/// authorization and never a promise of a reservation.
///
/// F4a makes no network call at all, and that is not a shortcut: every entry the
/// release ships carries `PROVIDER_API_UNVERIFIED`, because ADR-0142 measured
/// the worked case and found no public API contract discoverable. So the honest
/// answer today is the one D7's last rule names — «where no offer is verifiable,
/// it is stated» — with the operators listed, local ones first, and what is
/// missing for each. The read adapter against a documented regional-capacity
/// API is F4b, and a simulation standing in for it would be the one thing D7
/// forbids outright.
pub(crate) fn offers_note(catalogue: Option<&Catalogue>, now_unix: u64) -> String {
    let Some(cat) = catalogue else {
        return "external offers: the catalogue could not be read, so there is nothing to \
                suggest. The local decision above is unchanged (ADR-0141 D7)\n"
            .to_string();
    };

    let expired = is_expired(cat, now_unix);

    let mut out = provenance_line(cat);
    if expired {
        out.push_str(
            "  the catalogue is EXPIRED: every entry below is reported as unknown, not as \
             absent, and the local decision above is unchanged\n",
        );
    }

    // D7: «shows local operators first». A multinational with a region in
    // Africa is not an African operator, and the order is the only place that
    // distinction is visible to a reader who does not read the JSON.
    let mut ordered: Vec<&Operator> = cat.operators.iter().collect();
    ordered.sort_by_key(|o| (o.multinational, o.id.clone()));
    for op in ordered {
        let where_ = match (&op.country, op.multinational) {
            (Some(c), false) => format!("local operator, {c}"),
            (Some(c), true) => format!("multinational with a region in {c}"),
            (None, _) => "country not determined".to_string(),
        };
        out.push_str(&format!(
            "  - {} ({}): {} — {}: {}\n",
            op.name, op.id, where_, op.api_status, op.api_status_reason
        ));
    }
    out.push_str(
        "  no verifiable offer: none of the above exposes a readable regional-capacity \
         contract, so no offer is recommended and none is excluded on capacity. An entry is \
         never an authorization and never a write target (ADR-0141 D7)\n",
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(continent: Option<&str>, countries: &[&str]) -> ProjectResidency {
        ProjectResidency {
            schema_version: Some(1),
            continent: continent.map(str::to_string),
            allowed_countries: countries.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn countries(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn labels(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// The file the release carries has to parse with the reader that ships
    /// beside it, and it has to carry 54 countries: the residency verdict for
    /// `continent: AF` is decided by that set, so a short list would silently
    /// exclude real African destinations.
    #[test]
    fn the_shipped_catalogue_parses_and_carries_the_54_african_states() {
        let c = shipped().expect("the shipped catalogue parses");
        assert_eq!(c.schema_version, 1);
        assert_eq!(c.african_countries.len(), 54, "{:?}", c.african_countries);
        for code in ["AO", "NA", "ZA", "EG", "KE", "NG"] {
            assert!(c.african_countries.contains(code), "missing {code}");
        }
        // Not African, and the policy of `continent: AF` must be able to say so.
        for code in ["PT", "BR", "FR", "US"] {
            assert!(!c.african_countries.contains(code), "{code} is not African");
        }
        assert!(!c.operators.is_empty());
        // D7: no entry that ships today claims a verified contract, because
        // none was reachable to verify. An entry that claimed one would be a
        // simulation presented as an integration.
        for op in &c.operators {
            assert_eq!(
                op.api_status, "PROVIDER_API_UNVERIFIED",
                "operator {} claims a verified API",
                op.id
            );
            assert!(
                !op.api_status_reason.is_empty(),
                "operator {} gives no reason",
                op.id
            );
        }
        assert_eq!(c.provenance.measured_on, "2026-12-14");
        assert!(!c.provenance.source.is_empty());
        assert!(!c.provenance.valid_until.is_empty());
    }

    #[test]
    fn nothing_declared_anywhere_does_not_constrain() {
        assert_eq!(intersect(None, None, &[]), Intersection::Unconstrained);
        let p = project(None, &[]);
        assert_eq!(intersect(Some(&p), None, &[]), Intersection::Unconstrained);
    }

    #[test]
    fn one_half_alone_stands_and_the_record_names_which() {
        let only_request = intersect(None, Some("AF"), &countries(&["AO", "NA"]));
        let Intersection::Policy(r) = only_request else {
            panic!("expected a policy, got {only_request:?}");
        };
        assert_eq!(r.continent.as_deref(), Some("AF"));
        assert_eq!(
            r.allowed_countries,
            Some(["AO", "NA"].iter().map(|s| s.to_string()).collect())
        );
        assert!(
            r.sources.iter().any(|s| s.contains("this request")),
            "{:?}",
            r.sources
        );

        let p = project(Some("AF"), &["AO"]);
        let only_project = intersect(Some(&p), None, &[]);
        let Intersection::Policy(r) = only_project else {
            panic!("expected a policy");
        };
        assert!(
            r.sources.iter().all(|s| s.contains("the project's policy")),
            "{:?}",
            r.sources
        );
    }

    /// The intersection, and the rule that it is never relaxed. Two halves that
    /// admit nothing in common are a policy that admits nothing — the branch a
    /// «be helpful» implementation turns into «no residency policy, then».
    #[test]
    fn an_empty_intersection_is_a_policy_that_admits_nothing() {
        let p = project(None, &["AO", "NA"]);
        let empty = intersect(Some(&p), None, &countries(&["ZA", "KE"]));
        let Intersection::Empty(why) = &empty else {
            panic!("expected Empty, got {empty:?}");
        };
        assert!(why.contains("AO, NA"), "{why}");
        // Sorted, because the set is a `BTreeSet`: the message an operator
        // reads is stable between two runs of the same request.
        assert!(why.contains("KE, ZA"), "{why}");
        assert!(why.contains("never relaxed"), "{why}");

        let p = project(Some("AF"), &[]);
        let clash = intersect(Some(&p), Some("EU"), &[]);
        let Intersection::Empty(why) = &clash else {
            panic!("expected Empty, got {clash:?}");
        };
        assert!(why.contains("'AF'") && why.contains("'EU'"), "{why}");
    }

    #[test]
    fn the_intersection_keeps_only_what_both_halves_allow() {
        let p = project(None, &["AO", "NA", "ZA"]);
        let both = intersect(Some(&p), None, &countries(&["NA", "ZA", "KE"]));
        let Intersection::Policy(r) = both else {
            panic!("expected a policy");
        };
        assert_eq!(
            r.allowed_countries,
            Some(["NA", "ZA"].iter().map(|s| s.to_string()).collect()),
            "KE is only in the request and AO only in the project: neither survives"
        );
    }

    #[test]
    fn a_country_comes_from_the_operators_inventory_first() {
        let sites = parse_sites(
            r#"{"schemaVersion":1,"sites":[{"clusterRegion":"ao-lda-1","country":"AO"}]}"#,
        )
        .expect("parses");
        let got = country_of(
            &[labels(&[("topology.kubernetes.io/region", "ao-lda-1")])],
            &sites,
            None,
        );
        let CountryOf::Known { code, source } = &got else {
            panic!("expected Known, got {got:?}");
        };
        assert_eq!(code, "AO");
        assert!(source.contains("compute-sites.json"), "{source}");
    }

    /// The catalogue answers when the inventory does not. The shipped file maps
    /// no cluster region (none was reachable to ask), so this uses a catalogue
    /// parsed in the test — which is also the proof that the reader accepts one.
    #[test]
    fn the_catalogue_answers_when_the_inventory_does_not() {
        let cat = parse_catalogue(
            r#"{"schemaVersion":1,
                "provenance":{"measuredOn":"2026-12-14","source":"t","validUntil":"2027-06-14"},
                "africanCountries":["AO"],
                "operators":[{"id":"op","name":"Op","country":"AO","multinational":false,
                  "apiStatus":"PROVIDER_API_UNVERIFIED","apiStatusReason":"r",
                  "regions":[{"id":"lda","country":"AO","clusterRegions":["op-lda"]}]}]}"#,
        )
        .expect("parses");
        let got = country_of(
            &[labels(&[("topology.delonix.io/region", "op-lda")])],
            &Sites::default(),
            Some(&cat),
        );
        let CountryOf::Known { code, source } = &got else {
            panic!("expected Known, got {got:?}");
        };
        assert_eq!(code, "AO");
        assert!(source.contains("operator 'op'"), "{source}");
    }

    /// Three ways a country is NOT established, and none of them defaults.
    #[test]
    fn an_unestablished_country_is_never_guessed() {
        // 1. No label at all.
        let none = country_of(
            &[labels(&[("kubernetes.io/hostname", "n1")])],
            &Sites::default(),
            None,
        );
        let CountryOf::Unknown { reason } = &none else {
            panic!("expected Unknown, got {none:?}");
        };
        assert!(
            reason.contains("no node carries a region label"),
            "{reason}"
        );

        // 2. Nodes that disagree: a destination straddling two regions has no
        //    single country, and neither is picked.
        let split = country_of(
            &[
                labels(&[("topology.kubernetes.io/region", "ao-lda-1")]),
                labels(&[("topology.kubernetes.io/region", "za-jnb-1")]),
            ],
            &parse_sites(
                r#"{"schemaVersion":1,"sites":[
                     {"clusterRegion":"ao-lda-1","country":"AO"},
                     {"clusterRegion":"za-jnb-1","country":"ZA"}]}"#,
            )
            .expect("parses"),
            None,
        );
        let CountryOf::Unknown { reason } = &split else {
            panic!("expected Unknown for a split cluster, got {split:?}");
        };
        assert!(reason.contains("disagree about the region"), "{reason}");
        assert!(
            reason.contains("ao-lda-1") && reason.contains("za-jnb-1"),
            "{reason}"
        );

        // 3. A region nobody has mapped.
        let unmapped = country_of(
            &[labels(&[("topology.kubernetes.io/region", "somewhere")])],
            &Sites::default(),
            None,
        );
        let CountryOf::Unknown { reason } = &unmapped else {
            panic!("expected Unknown, got {unmapped:?}");
        };
        assert!(reason.contains("'somewhere'"), "{reason}");
        assert!(reason.contains("compute-sites.json"), "{reason}");
        // And the LABEL that carried it, so a cluster with both labels does
        // not send the reader to the wrong one.
        assert!(reason.contains("topology.kubernetes.io/region"), "{reason}");
    }

    /// The delonix label is read before the upstream one on a cluster that
    /// carries both: on a delonix-built cluster it is the one the engine wrote.
    #[test]
    fn the_delonix_label_wins_over_the_upstream_one() {
        let sites = parse_sites(
            r#"{"schemaVersion":1,"sites":[
                 {"clusterRegion":"delonix-region","country":"AO"},
                 {"clusterRegion":"upstream-region","country":"ZA"}]}"#,
        )
        .expect("parses");
        let got = country_of(
            &[labels(&[
                ("topology.delonix.io/region", "delonix-region"),
                ("topology.kubernetes.io/region", "upstream-region"),
            ])],
            &sites,
            None,
        );
        assert!(
            matches!(&got, CountryOf::Known { code, .. } if code == "AO"),
            "{got:?}"
        );
    }

    fn african() -> BTreeSet<String> {
        shipped().expect("shipped").african_countries
    }

    #[test]
    fn no_policy_bars_nothing() {
        let country = CountryOf::Known {
            code: "PT".into(),
            source: "t".into(),
        };
        assert_eq!(residency_bar(None, &country, &african()), None);
    }

    #[test]
    fn a_forbidden_country_is_excluded_with_the_country_and_the_source() {
        let Intersection::Policy(p) = intersect(None, None, &countries(&["AO", "NA"])) else {
            panic!("expected a policy");
        };
        let country = CountryOf::Known {
            code: "ZA".into(),
            source: "<root>/compute-sites.json, region 'za-jnb-1'".into(),
        };
        let bar = residency_bar(Some(&p), &country, &african());
        let Some(ResidencyBar::Excluded(why)) = &bar else {
            panic!("expected Excluded, got {bar:?}");
        };
        assert!(why.contains("country ZA"), "{why}");
        assert!(why.contains("compute-sites.json"), "{why}");
        assert!(why.contains("AO, NA"), "{why}");
    }

    #[test]
    fn an_allowed_country_passes() {
        let Intersection::Policy(p) = intersect(None, Some("AF"), &countries(&["AO", "NA"])) else {
            panic!("expected a policy");
        };
        let country = CountryOf::Known {
            code: "AO".into(),
            source: "t".into(),
        };
        assert_eq!(residency_bar(Some(&p), &country, &african()), None);
    }

    /// `continent: AF` against a country the table does not carry. This is the
    /// case that makes the 54-state list load-bearing.
    #[test]
    fn continent_af_excludes_a_country_that_is_not_african() {
        let Intersection::Policy(p) = intersect(None, Some("AF"), &[]) else {
            panic!("expected a policy");
        };
        let country = CountryOf::Known {
            code: "PT".into(),
            source: "t".into(),
        };
        let bar = residency_bar(Some(&p), &country, &african());
        let Some(ResidencyBar::Excluded(why)) = &bar else {
            panic!("expected Excluded, got {bar:?}");
        };
        assert!(why.contains("54 African states"), "{why}");
    }

    /// A continent this build cannot map is UNEVALUABLE, not satisfied. The
    /// honest half of the 54-state table: it answers for Africa and says so for
    /// everywhere else, instead of letting `continent: EU` pass on silence.
    #[test]
    fn a_continent_the_catalogue_does_not_map_is_unevaluable() {
        let Intersection::Policy(p) = intersect(None, Some("EU"), &[]) else {
            panic!("expected a policy");
        };
        let country = CountryOf::Known {
            code: "PT".into(),
            source: "t".into(),
        };
        let bar = residency_bar(Some(&p), &country, &african());
        let Some(ResidencyBar::Indeterminate(why)) = &bar else {
            panic!("expected Indeterminate, got {bar:?}");
        };
        assert!(why.contains("maps only") && why.contains("EU"), "{why}");
    }

    #[test]
    fn an_unknown_country_under_a_policy_is_indeterminate_not_allowed() {
        let Intersection::Policy(p) = intersect(None, None, &countries(&["AO"])) else {
            panic!("expected a policy");
        };
        let country = CountryOf::Unknown {
            reason: "region 'x' is in neither".into(),
        };
        let bar = residency_bar(Some(&p), &country, &african());
        let Some(ResidencyBar::Indeterminate(why)) = &bar else {
            panic!("expected Indeterminate, got {bar:?}");
        };
        assert!(why.contains("is in force"), "{why}");
        assert!(why.contains("region 'x'"), "{why}");
    }

    /// A lowercase or three-letter code in either operator file is a typo, and
    /// a typo that silently excluded every destination would read as a policy.
    #[test]
    fn a_malformed_country_code_in_an_operator_file_is_refused() {
        let e = parse_sites(r#"{"sites":[{"clusterRegion":"r","country":"ao"}]}"#)
            .expect_err("lowercase is refused");
        assert!(e.contains("'ao'"), "{e}");
        let e = parse_project_residency(r#"{"allowedCountries":["AGO"]}"#)
            .expect_err("three letters is refused");
        assert!(e.contains("'AGO'"), "{e}");
    }

    /// 2026-12-15, inside the shipped validity. Taken through the same
    /// conversion the code uses, so the test cannot pass by agreeing with a
    /// hand-computed constant that is itself wrong.
    fn unix_on(date: &str) -> u64 {
        (days_from_civil(date).expect("a date") * 86_400) as u64
    }

    #[test]
    fn days_from_civil_agrees_with_the_epoch_and_with_itself() {
        assert_eq!(days_from_civil("1970-01-01"), Some(0));
        assert_eq!(days_from_civil("1970-01-02"), Some(1));
        assert_eq!(days_from_civil("1969-12-31"), Some(-1));
        // 2000 is a leap year and 1900 is not: the two cases a naive `% 4`
        // gets wrong, and the ones that decide whether a validity is expired.
        assert_eq!(
            days_from_civil("2000-03-01").unwrap() - days_from_civil("2000-02-28").unwrap(),
            2
        );
        // 20 802, checked against Python's `datetime` rather than computed by
        // hand — the comment on `unix_on` warns about exactly this, and the
        // first version of this line was off by one.
        assert_eq!(days_from_civil("2026-12-15"), Some(20_802));
        assert_eq!(days_from_civil("2027-06-14"), Some(20_983));
        assert_eq!(days_from_civil("not-a-date"), None);
        assert_eq!(days_from_civil("2026-13-01"), None);
    }

    /// The advisory answer, and the three rules it must not break: it states
    /// the absence rather than printing nothing, it never names a destination,
    /// and it never claims an authorization.
    #[test]
    fn the_offers_note_states_the_absence_and_lists_local_operators_first() {
        let c = shipped().expect("shipped");
        let note = offers_note(Some(&c), unix_on("2026-12-15"));
        assert!(note.contains("2 operator(s)"), "{note}");
        assert!(note.contains("no verifiable offer"), "{note}");
        assert!(note.contains("never an authorization"), "{note}");
        assert!(!note.contains("EXPIRED"), "inside the validity: {note}");
        // Each entry says what is missing, in its own words, so the reader can
        // tell «nobody has looked» from «it was looked at and refused».
        assert!(note.contains("PROVIDER_API_UNVERIFIED"), "{note}");
        assert!(
            note.contains("refuses the connection") && note.contains("does NOT send"),
            "both measurements reach the reader: {note}"
        );
    }

    /// Past `validUntil` every entry is reported as *unknown, with the reason*
    /// — D7's grading — and never as «no offer», which reads as a measurement
    /// that was taken and came back empty.
    #[test]
    fn an_expired_catalogue_says_so_rather_than_reading_as_no_offer() {
        let c = shipped().expect("shipped");
        let note = offers_note(Some(&c), unix_on("2027-06-15"));
        assert!(note.contains("EXPIRED"), "{note}");
        assert!(note.contains("unchanged"), "{note}");
        // The day before is still valid: a `>` and not a `>=`, so a catalogue
        // does not expire on the morning of the date it is valid until.
        let last_day = offers_note(Some(&c), unix_on("2027-06-14"));
        assert!(!last_day.contains("EXPIRED"), "{last_day}");
    }

    /// A validity that does not parse is EXPIRED, not valid. The one failure
    /// mode that must never be silent is a stale entry read as current.
    #[test]
    fn an_unparseable_validity_is_treated_as_expired() {
        let c = parse_catalogue(
            r#"{"schemaVersion":1,
                "provenance":{"measuredOn":"x","source":"y","validUntil":"soon"},
                "africanCountries":[],"operators":[]}"#,
        )
        .expect("parses");
        assert!(
            offers_note(Some(&c), unix_on("2026-12-15")).contains("EXPIRED"),
            "a validity of 'soon' must not read as valid"
        );
    }

    /// D7: «a catalogue failure never changes the local result». The note says
    /// so in as many words, because the reader has to know that the table above
    /// it is still the answer.
    #[test]
    fn a_catalogue_that_could_not_be_read_leaves_the_local_decision_alone() {
        let note = offers_note(None, unix_on("2026-12-15"));
        assert!(note.contains("could not be read"), "{note}");
        assert!(note.contains("local decision above is unchanged"), "{note}");
    }

    /// The two files `examples/compute/` hands an operator have to parse with
    /// the readers that ship beside them. An example that does not parse is
    /// worse than no example: it is a shape the reader will copy and then be
    /// refused by, with no sign of which of the two is wrong.
    #[test]
    fn the_shipped_examples_parse_with_the_shipped_readers() {
        const SITES: &str = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../examples/compute/compute-sites.json"
        ));
        const RESIDENCY: &str = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../examples/compute/compute-residency.json"
        ));
        let sites = parse_sites(SITES).expect("the example inventory parses");
        assert_eq!(sites.sites.len(), 3, "{:?}", sites.sites);
        let got = country_of(
            &[labels(&[("topology.kubernetes.io/region", "ao-lda-1")])],
            &sites,
            None,
        );
        assert!(
            matches!(&got, CountryOf::Known { code, .. } if code == "AO"),
            "the example maps its own first region: {got:?}"
        );
        let p = parse_project_residency(RESIDENCY).expect("the example policy parses");
        assert_eq!(p.continent.as_deref(), Some("AF"));
        assert_eq!(p.allowed_countries, vec!["AO", "NA", "ZA"]);
        // And the two agree: every country the example inventory places a
        // region in is a country the example policy allows, so copying both
        // gives a working pair rather than a refusal.
        for site in &sites.sites {
            assert!(
                p.allowed_countries.contains(&site.country),
                "the two examples disagree about {}",
                site.country
            );
        }
    }

    /// D7's «configurable»: an operator's own file wins, the shipped one is
    /// the fallback, and the printed provenance says WHICH — a reader who
    /// cannot tell them apart cannot check either.
    #[test]
    fn the_operators_own_catalogue_wins_and_the_provenance_says_which() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Absent: the shipped one, named as such.
        let shipped_one = in_force(dir.path()).expect("falls back");
        assert!(
            shipped_one
                .provenance
                .read_from
                .contains("compiled into this build"),
            "{}",
            shipped_one.provenance.read_from
        );
        assert!(provenance_line(&shipped_one).contains("compiled into this build"));

        // Present: the operator's, named by path.
        let path = dir.path().join("africa-cloud-catalogue.json");
        std::fs::write(
            &path,
            r#"{"schemaVersion":1,
                "provenance":{"measuredOn":"2026-12-15","source":"mine","validUntil":"2027-01-01"},
                "africanCountries":["AO"],"operators":[]}"#,
        )
        .expect("write");
        let mine = in_force(dir.path()).expect("reads the operator's");
        assert_eq!(mine.provenance.source, "mine");
        assert_eq!(mine.provenance.read_from, path.display().to_string());
        assert!(provenance_line(&mine).contains("0 operator(s)"));

        // Broken: an ERROR, not a silent fall back to the shipped entries —
        // which would answer with entries the operator did not choose.
        std::fs::write(&path, "{ not json").expect("write");
        let e = in_force(dir.path()).expect_err("a broken catalogue is refused");
        assert!(e.contains("africa-cloud-catalogue.json"), "{e}");
    }

    #[test]
    fn an_operator_file_of_another_schema_version_is_refused() {
        let e = parse_sites(r#"{"schemaVersion":2,"sites":[]}"#).expect_err("refused");
        assert!(e.contains("schemaVersion 2"), "{e}");
        let e = parse_project_residency(r#"{"schemaVersion":7}"#).expect_err("refused");
        assert!(e.contains("schemaVersion 7"), "{e}");
        // Absent means 1: the first shape carried no version at all.
        assert!(parse_sites(r#"{"sites":[]}"#).is_ok());
    }

    #[test]
    fn a_catalogue_of_another_schema_version_is_refused_rather_than_half_read() {
        let e = parse_catalogue(
            r#"{"schemaVersion":2,"provenance":{"measuredOn":"x","source":"y","validUntil":"z"},
                "africanCountries":[],"operators":[]}"#,
        )
        .expect_err("version 2 is refused");
        assert!(e.contains("schemaVersion 2"), "{e}");
    }
}
