//! **Admission of a pulled image**: what every process that fetches an image
//! from a registry decides before it keeps it.
//!
//! Two gates, both off unless configured, in this order:
//! 1. **signature trust** (`DELONIX_TRUST_POLICY`, else `<root>/trust.json`):
//!    is the image signed by the key trusted for its repo?
//! 2. **CVE scan** (`DELONIX_SCAN_ON_PULL`): what does it bring? A severity
//!    threshold refuses an image with a vulnerability at or above it, and also
//!    one the scan has NO DATA for, unless `DELONIX_SCAN_ACCEPT_UNCOVERED`
//!    names it.
//!
//! The decisions live here, in a crate every server can link, because they
//! lived in the CLI binary: the node API's container run and the CRI's
//! `PullImage` (what the kubelet calls) fetched images past both gates. The CLI
//! renders the same decisions in its own words and may ask the operator; a
//! server never asks, and gets English text from [`admit_unattended`].

use std::path::{Path, PathBuf};

use delonix_oci::{Image, ImageStore};
use serde::{Deserialize, Serialize};

use crate::{AdvisoryDb, Error, Result, Severity};

// ---- the advisories database and where it came from --------------------------

/// The embedded placeholder database: a handful of entries, so a scan does not
/// fail without a synced feed. It is NEVER presented as definitive (see
/// [`Provenance::placeholder`]).
pub const EMBEDDED_ADVISORIES: &str = include_str!("../data/advisories.json");

/// How many distribution entries of the embedded placeholder carry no release:
/// the baseline a synced database is compared against before it is called
/// stale (those few apply to any release on purpose).
pub fn embedded_untagged_distro() -> usize {
    AdvisoryDb::load(EMBEDDED_ADVISORIES).map_or(0, |db| db.untagged_distro_count())
}

/// Where the loaded advisories came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// `<root>/advisories.json`, synced by `image scan --update`. `meta` is
    /// whether `advisories.meta.json` was there to say from what.
    Synced { meta: bool },
    /// The file `$DELONIX_ADVISORIES` names.
    EnvFile(String),
    /// [`EMBEDDED_ADVISORIES`].
    Embedded,
}

/// What is known about the loaded advisories database.
#[derive(Debug, Clone)]
pub struct Provenance {
    pub origin: Origin,
    /// When it was synced, for a database whose meta records only one time.
    pub synced_unix: Option<u64>,
    /// What each synced feed said about itself (`advisories.meta.json`
    /// `feeds`). Empty for a database synced before it was recorded.
    pub feeds: Vec<FeedMeta>,
    /// The one source such an older database names.
    pub legacy_source: Option<String>,
}

impl Provenance {
    /// `true` for the embedded placeholder: a "no vulnerabilities" against it
    /// means nothing.
    pub fn placeholder(&self) -> bool {
        self.origin == Origin::Embedded
    }
}

/// One synced feed, as `advisories.meta.json` records it.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct FeedMeta {
    pub source: String,
    pub synced_unix: u64,
    /// The newest `modified` among its records: how current the feed itself
    /// is, which the sync time does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newest_modified: Option<String>,
    #[serde(default)]
    pub withdrawn: usize,
    /// The releases it covers, with how many entries each.
    #[serde(default)]
    pub releases: std::collections::BTreeMap<String, usize>,
}

/// `<root>/advisories.meta.json`, parsed.
pub fn read_meta(root: &Path) -> Option<serde_json::Value> {
    std::fs::read_to_string(root.join("advisories.meta.json"))
        .ok()
        .and_then(|m| serde_json::from_str::<serde_json::Value>(&m).ok())
}

/// The synced feeds recorded in `advisories.meta.json`.
pub fn meta_feeds(meta: Option<&serde_json::Value>) -> Vec<FeedMeta> {
    meta.and_then(|m| m.get("feeds"))
        .and_then(|f| serde_json::from_value(f.clone()).ok())
        .unwrap_or_default()
}

/// Loads the advisory database: the synced one (`<root>/advisories.json`)
/// takes precedence; otherwise `$DELONIX_ADVISORIES`; otherwise the embedded
/// placeholder.
pub fn load_advisories(root: &Path) -> Result<(AdvisoryDb, Provenance)> {
    if let Ok(text) = std::fs::read_to_string(root.join("advisories.json")) {
        let db = AdvisoryDb::load(&text)?;
        let meta = read_meta(root);
        return Ok((
            db,
            Provenance {
                origin: Origin::Synced {
                    meta: meta.is_some(),
                },
                synced_unix: meta
                    .as_ref()
                    .and_then(|m| m.get("synced_unix"))
                    .and_then(|v| v.as_u64()),
                feeds: meta_feeds(meta.as_ref()),
                legacy_source: meta
                    .as_ref()
                    .and_then(|m| m.get("source"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
            },
        ));
    }
    if let Ok(path) = std::env::var("DELONIX_ADVISORIES") {
        let db = AdvisoryDb::load(&std::fs::read_to_string(&path)?)?;
        return Ok((
            db,
            Provenance {
                origin: Origin::EnvFile(path),
                synced_unix: None,
                feeds: Vec::new(),
                legacy_source: None,
            },
        ));
    }
    Ok((
        AdvisoryDb::load(EMBEDDED_ADVISORIES)?,
        Provenance {
            origin: Origin::Embedded,
            synced_unix: None,
            feeds: Vec::new(),
            legacy_source: None,
        },
    ))
}

// ---- what a scan can vouch for -------------------------------------------------

/// Why a scan's "no vulnerabilities" would mean nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gap {
    /// The database holds no advisory for the image's release.
    NoAdvisories { release: String },
    /// The image's distribution release is unknown, against a database that
    /// files advisories by release.
    UnknownRelease,
    /// The feed behind the release stopped being updated; `newest` is the
    /// date (`YYYY-MM-DD`) of its newest record.
    FrozenFeed { release: String, newest: String },
    /// The database came from an OSV per-release export frozen upstream.
    FrozenExport,
}

impl std::fmt::Display for Gap {
    /// The English reason, for a server's refusal. The CLI translates each
    /// case itself.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Gap::NoAdvisories { release } => {
                write!(f, "the advisories database holds nothing for {release}")
            }
            Gap::UnknownRelease => f.write_str("the image's distribution release is unknown"),
            Gap::FrozenFeed { release, newest } => {
                write!(
                    f,
                    "the feed for {release} is frozen (newest record {newest})"
                )
            }
            Gap::FrozenExport => {
                f.write_str("the database comes from a frozen OSV per-release export")
            }
        }
    }
}

/// How far the database reaches for one image, and what it cannot vouch for.
pub struct Coverage<'a> {
    /// How many advisories the database holds for the image's release.
    pub advisories: Option<usize>,
    /// The synced feed that covers the release.
    pub feed: Option<&'a FeedMeta>,
    /// That feed, when frozen: its newest record and how many days before the
    /// sync it is.
    pub frozen: Option<(&'a FeedMeta, &'a str, u64)>,
    /// An older database's one source, when it is a frozen export, with the
    /// live export that replaces it.
    pub legacy_frozen: Option<(&'a str, String)>,
    /// What makes "no vulnerabilities" meaningless, if anything.
    pub gap: Option<Gap>,
}

/// What `db` (loaded with `prov`) can say about an image of `release`.
/// `distro_pkgs` is whether the image has distribution packages (apk/dpkg):
/// without them, a missing release says nothing.
pub fn coverage<'a>(
    db: &AdvisoryDb,
    prov: &'a Provenance,
    release: Option<&str>,
    distro_pkgs: bool,
) -> Coverage<'a> {
    let advisories = release.map(|r| db.release_count(r));
    let feed = release.and_then(|r| prov.feeds.iter().find(|f| f.releases.contains_key(r)));
    let frozen = feed.and_then(|f| {
        let newest = f.newest_modified.as_deref()?;
        let lag = crate::distro::feed_lag_days(newest, f.synced_unix)?;
        (lag > crate::distro::FROZEN_AFTER_DAYS).then_some((f, newest, lag))
    });
    // A database synced before the per-feed record existed names one source;
    // a frozen per-release export is recognisable by its URL alone.
    let legacy_frozen = if prov.feeds.is_empty() {
        prov.legacy_source
            .as_deref()
            .and_then(|s| crate::distro::live_replacement(s).map(|live| (s, live)))
    } else {
        None
    };
    let gap = match release {
        Some(r) if distro_pkgs && advisories == Some(0) => Some(Gap::NoAdvisories {
            release: r.to_string(),
        }),
        None if distro_pkgs && db.has_release_tagged() => Some(Gap::UnknownRelease),
        _ => match frozen {
            Some((_, newest, _)) => Some(Gap::FrozenFeed {
                release: release.unwrap_or_default().to_string(),
                newest: newest.get(..10).unwrap_or(newest).to_string(),
            }),
            None => legacy_frozen.as_ref().map(|_| Gap::FrozenExport),
        },
    };
    Coverage {
        advisories,
        feed,
        frozen,
        legacy_frozen,
        gap,
    }
}

/// What a scan concluded, for a gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    /// The worst severity found (`None` = none).
    pub worst: Option<Severity>,
    /// Why "no findings" would mean nothing, if it would.
    pub gap: Option<Gap>,
}

/// `true` when the image has packages of a distribution (apk/dpkg), the ones
/// the database files by release.
pub fn has_distro_packages(sbom: &[crate::Package]) -> bool {
    sbom.iter()
        .any(|p| matches!(p.ecosystem, crate::Ecosystem::Apk | crate::Ecosystem::Dpkg))
}

/// Scans `img` against the database under `root`, printing nothing: the
/// verdict a server's gate needs. The CLI's report reaches the same verdict
/// through [`coverage`].
pub fn assess(images: &ImageStore, img: &Image, root: &Path) -> Result<Verdict> {
    let (sbom, release) = crate::extract_sbom_with_release(images, img)?;
    let (db, prov) = load_advisories(root)?;
    let findings = db.scan(&sbom, release.as_deref());
    let gap = coverage(&db, &prov, release.as_deref(), has_distro_packages(&sbom)).gap;
    Ok(Verdict {
        worst: findings.iter().map(|f| f.severity).max(),
        gap,
    })
}

// ---- the CVE policy ------------------------------------------------------------

/// What `DELONIX_SCAN_ON_PULL` asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    /// Scan and report, never refuse.
    Warn,
    /// Refuse an image the scanner can read no inventory from.
    RequireSbom,
    /// Refuse a vulnerability at or above this severity, and an image the
    /// scan has no data for.
    Threshold(Severity),
}

impl Policy {
    /// Parses a value of `DELONIX_SCAN_ON_PULL`, case-insensitively.
    pub fn parse(s: &str) -> Option<Policy> {
        match s.trim().to_ascii_lowercase().as_str() {
            "warn" => Some(Policy::Warn),
            "require-sbom" => Some(Policy::RequireSbom),
            other => Severity::parse(other).map(Policy::Threshold),
        }
    }

    /// `true` when `worst` is at or above the threshold.
    pub fn rejects(self, worst: Option<Severity>) -> bool {
        match self {
            Policy::Threshold(th) => worst.is_some_and(|w| w >= th),
            _ => false,
        }
    }
}

/// `DELONIX_SCAN_ON_PULL` as set: `None` when off (unset or empty), else the
/// value trimmed and lowercased, valid or not. An unknown value is NOT "off":
/// the gate is fail-closed, so the caller refuses on it.
pub fn policy_value() -> Option<String> {
    std::env::var("DELONIX_SCAN_ON_PULL")
        .ok()
        .map(|p| p.trim().to_lowercase())
        .filter(|p| !p.is_empty())
}

/// `DELONIX_SCAN_ACCEPT_UNCOVERED` as set.
pub fn accepted_value() -> Option<String> {
    std::env::var("DELONIX_SCAN_ACCEPT_UNCOVERED").ok()
}

/// `true` when a scan failure means "this image has no package manager this
/// scanner reads" ([`Error::EmptySbom`], DX-1401), the one failure that is
/// NOT a reason to refuse admission. Compares by dictionary number, because a
/// caller may already have converted the error into a `delonix_model::Error`,
/// where the variant is gone and the number survives.
pub fn is_nothing_to_scan(e: &delonix_model::Error) -> bool {
    e.number() == Error::EmptySbom.number()
}

/// What to do with an image the scan has no data for.
#[derive(Debug, PartialEq, Eq)]
pub enum Uncovered {
    /// The policy does not judge vulnerabilities (`warn`, `require-sbom`):
    /// the report's own warning is all there is to say.
    NotJudged,
    /// The operator accepted the risk for this image beforehand, in
    /// `DELONIX_SCAN_ACCEPT_UNCOVERED`; carries the pattern that matched.
    Accepted(String),
    /// Nobody accepted it yet and someone is at a terminal: ask them.
    Ask,
    /// Nobody accepted it and nobody can be asked: refuse.
    Refuse,
}

/// The decision for [`Uncovered`]. `accepted` is
/// `DELONIX_SCAN_ACCEPT_UNCOVERED`: image patterns separated by commas or
/// spaces, each matching the way a trust rule does (`alpine`, `ghcr.io/org/*`,
/// `*`) or naming one exact reference (`alpine:3.24` accepts that tag and no
/// other).
pub fn uncovered_verdict(
    policy: Policy,
    reference: &str,
    accepted: Option<&str>,
    can_ask: bool,
) -> Uncovered {
    if !matches!(policy, Policy::Threshold(_)) {
        return Uncovered::NotJudged;
    }
    let matched = accepted
        .unwrap_or_default()
        .split([',', ' ', '\t', '\n'])
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .find(|p| *p == reference || repo_matches(p, reference));
    match matched {
        Some(p) => Uncovered::Accepted(p.to_string()),
        None if can_ask => Uncovered::Ask,
        None => Uncovered::Refuse,
    }
}

/// What the CVE gate decided for one pulled image. The caller renders it, and
/// takes a refused image back with [`remove_rejected`].
#[derive(Debug)]
pub enum Decision {
    /// Admitted: nothing to say beyond the scan's own report.
    Admit,
    /// Admitted: the image has no inventory to scan (scratch, distroless
    /// without a manifest); carries why.
    NothingToScan(delonix_model::Error),
    /// Admitted without vulnerability data: the risk was accepted beforehand
    /// for the pattern carried.
    Accepted { gap: Gap, pattern: String },
    /// No data, nobody accepted it, and someone can be asked.
    Ask(Gap),
    /// Refused.
    Refuse(Refusal),
}

/// Why the CVE gate refused.
#[derive(Debug)]
pub enum Refusal {
    /// `require-sbom`, and no inventory could be read.
    NoSbom(delonix_model::Error),
    /// The scan itself failed (a broken database, an unreadable layer): a
    /// fail-closed gate does not read that as "nothing to scan".
    ScanFailed(delonix_model::Error),
    /// A vulnerability at or above the threshold.
    Vulnerable,
    /// No data to judge by, and the risk was not accepted.
    Uncovered(Gap),
}

/// The CVE gate's decision for `reference` under `policy`, given what the scan
/// returned. Pure: the scan, the environment and the terminal are the
/// caller's. A known vulnerability is judged first, so it refuses even on
/// partial data (a frozen feed still knows old CVEs), and accepting the risk of
/// missing data never lowers the threshold.
pub fn decide(
    policy: Policy,
    scan: std::result::Result<Verdict, delonix_model::Error>,
    reference: &str,
    accepted: Option<&str>,
    can_ask: bool,
) -> Decision {
    let verdict = match scan {
        Ok(v) => v,
        Err(e) if is_nothing_to_scan(&e) => {
            return if policy == Policy::RequireSbom {
                Decision::Refuse(Refusal::NoSbom(e))
            } else {
                Decision::NothingToScan(e)
            };
        }
        Err(e) => return Decision::Refuse(Refusal::ScanFailed(e)),
    };
    if policy.rejects(verdict.worst) {
        return Decision::Refuse(Refusal::Vulnerable);
    }
    let Some(gap) = verdict.gap else {
        return Decision::Admit;
    };
    match uncovered_verdict(policy, reference, accepted, can_ask) {
        Uncovered::NotJudged => Decision::Admit,
        Uncovered::Accepted(pattern) => Decision::Accepted { gap, pattern },
        Uncovered::Ask => Decision::Ask(gap),
        Uncovered::Refuse => Decision::Refuse(Refusal::Uncovered(gap)),
    }
}

// ---- taking a refused image back -----------------------------------------------

/// Takes back an image an admission gate refused, and says whether it is gone.
///
/// `images.remove(reference)` alone was not enough: a pull records the image
/// under its tag AND pinned by digest (`ubuntu@sha256:…`), and removing a
/// record's tag while it has another only untags. The rejected image stayed
/// in `image ls`, and since a local digest pin is trusted as that content,
/// `run ubuntu@sha256:…` started the very image the gate refused, with no pull
/// to stop it. Measured on 2026-12-10 with `ubuntu:24.04`.
///
/// So once the tag is gone, a record left with nothing but digest pins (what
/// the pull wrote beside the tag) is deleted. One that still carries a plain
/// tag (`ubuntu:latest`, already there before this pull) keeps it: that name
/// was not this pull's to take.
pub fn remove_rejected(images: &ImageStore, reference: &str) -> bool {
    let Ok(img) = images.resolve(reference) else {
        return false;
    };
    if images.remove(reference).is_err() {
        return false;
    }
    let Ok(rest) = images.resolve(&img.id) else {
        return true;
    };
    if !only_digest_pins(&rest.repo_tags) {
        return true;
    }
    images.remove(&img.id).is_ok() && images.resolve(&img.id).is_err()
}

/// `true` when every tag left is a digest pin (`repo@sha256:…`), or none is
/// left: nothing a person named remains.
fn only_digest_pins(tags: &[String]) -> bool {
    tags.iter().all(|t| t.contains('@'))
}

/// The repo part of `reference`: `host:port/repo:tag` → `host:port/repo`. The
/// ':' inside host:port is BEFORE the last '/', so only the trailing ':tag' or
/// '@digest' (after the last '/') is dropped.
pub fn repo_of(reference: &str) -> String {
    match reference.rsplit_once('/') {
        Some((pre, last)) => {
            let last_no_tag = last.split([':', '@']).next().unwrap_or(last);
            format!("{pre}/{last_no_tag}")
        }
        None => reference
            .split([':', '@'])
            .next()
            .unwrap_or(reference)
            .to_string(),
    }
}

/// `true` if `pattern` matches the repo part of `reference` (the `host/repo`,
/// with the `:tag`/`@digest` dropped so a rule names the repo, not a tag). A
/// single trailing `*` is a prefix wildcard (`ghcr.io/ngolacloud/*`); anything
/// else is an exact match.
pub fn repo_matches(pattern: &str, reference: &str) -> bool {
    let repo = repo_of(reference);
    match pattern.strip_suffix('*') {
        Some(prefix) => repo.starts_with(prefix),
        None => repo == pattern,
    }
}

// ---- signature trust -----------------------------------------------------------

/// The trust policy in force: `$DELONIX_TRUST_POLICY`, else
/// `<root>/trust.json`.
pub fn trust_policy_path(root: &Path) -> PathBuf {
    std::env::var("DELONIX_TRUST_POLICY")
        .map(PathBuf::from)
        .unwrap_or_else(|_| root.join("trust.json"))
}

/// What the trust policy said about one image.
#[derive(Debug, PartialEq, Eq)]
pub enum Trust {
    /// No policy file, or no rule for this repo: no requirement.
    NotRequired,
    /// Signed by the trusted key; carries the verified digest.
    Trusted(String),
    /// Not signed by the trusted key. `enforce` is `false` under
    /// `mode: "warn"`, where it is only reported.
    Untrusted { enforce: bool, err: String },
}

/// A trust policy that cannot be applied. Never read as "no requirement".
#[derive(Debug, PartialEq, Eq)]
pub enum TrustPolicyError {
    /// The file is not JSON.
    NotJson(String),
    /// A rule matched and names no key.
    NoKey,
    /// The rule's key could not be read.
    KeyUnreadable { key: String, err: String },
}

/// Checks `reference` against the trust policy at `path`, verifying the
/// signature over `manifest_digest` — the manifest the pull actually read.
///
/// Shape: `{ "mode": "enforce", "rules": [ { "repo": "ghcr.io/ngolacloud/*",
/// "key": "/path/to/key.pub" } ] }`. `mode` defaults to `enforce`.
///
/// `manifest_digest` is a parameter rather than something this function looks
/// up, because looking it up again is the defect. Until 2026-12-18 the check
/// called `verify_signature(images, reference, ..)`, which resolves the TAG a
/// second time against the registry, AFTER the pull had already stored a
/// manifest. A registry answering the two fetches differently — or a tag pushed
/// in between — satisfied a `mode: "enforce"` policy with a manifest that is
/// not the one on disk. `delonix vm pull` and `delonix image pull` were fixed
/// the same way; this is the check every pull goes through, the CRI's
/// `PullImage` and the node API's container run included.
pub fn check_trust(
    images: &ImageStore,
    reference: &str,
    manifest_digest: &str,
    path: &Path,
) -> std::result::Result<Trust, TrustPolicyError> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Ok(Trust::NotRequired);
    };
    let doc: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| TrustPolicyError::NotJson(e.to_string()))?;
    let enforce = doc
        .get("mode")
        .and_then(|m| m.as_str())
        .unwrap_or("enforce")
        != "warn";
    let rules = doc.get("rules").and_then(|r| r.as_array());
    let Some(rule) = rules.and_then(|rs| {
        rs.iter().find(|r| {
            r.get("repo")
                .and_then(|p| p.as_str())
                .is_some_and(|pat| repo_matches(pat, reference))
        })
    }) else {
        return Ok(Trust::NotRequired);
    };
    let key = rule
        .get("key")
        .and_then(|k| k.as_str())
        .ok_or(TrustPolicyError::NoKey)?;
    let pem = std::fs::read_to_string(key).map_err(|e| TrustPolicyError::KeyUnreadable {
        key: key.to_string(),
        err: e.to_string(),
    })?;
    Ok(
        match delonix_oci::verify_pulled_signature_at(
            images.root(),
            reference,
            manifest_digest,
            &pem,
        ) {
            Ok(digest) => Trust::Trusted(digest),
            Err(e) => Trust::Untrusted {
                enforce,
                err: e.to_string(),
            },
        },
    )
}

// ---- the whole gate, for a process nobody answers --------------------------------

/// An image an unattended admission refused, already taken back out of the
/// store when it could be.
#[derive(Debug)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

fn removed_note(removed: bool) -> &'static str {
    if removed {
        " Image removed."
    } else {
        " The image could NOT be removed; remove it by hand before retrying."
    }
}

/// The whole admission (trust, then CVE scan) for a process serving requests:
/// the node API's container run and the CRI's `PullImage`. It never asks, and
/// speaks English like the rest of those APIs. On `Ok`, the warnings to log
/// (an image admitted without data because the risk was accepted, a trust
/// failure under `mode: "warn"`); on `Err`, why, with the image already taken
/// back out of the store.
///
/// The CLI does not call this: it renders [`decide`] and [`check_trust`] in
/// the operator's language and may ask.
pub fn admit_unattended(
    images: &ImageStore,
    reference: &str,
    manifest_digest: &str,
    img: &Image,
    root: &Path,
) -> std::result::Result<Vec<String>, Refused> {
    let mut notes = Vec::new();
    let path = trust_policy_path(root);
    let refuse = |why: String| {
        let removed = remove_rejected(images, reference);
        Refused(format!("{why}.{}", removed_note(removed)))
    };
    match check_trust(images, reference, manifest_digest, &path) {
        Ok(Trust::NotRequired | Trust::Trusted(_)) => {}
        Ok(Trust::Untrusted {
            enforce: false,
            err,
        }) => notes.push(format!(
            "trust policy (warn): {reference} failed signature trust: {err}"
        )),
        Ok(Trust::Untrusted { enforce: true, err }) => {
            return Err(refuse(format!(
                "refused: '{reference}' is not signed by a key trusted for this repo per the \
                 trust policy ({}): {err}",
                path.display()
            )))
        }
        Err(e) => {
            return Err(refuse(format!(
                "refused: the trust policy {} cannot be applied to '{reference}': {e:?}",
                path.display()
            )))
        }
    }
    let Some(value) = policy_value() else {
        return Ok(notes);
    };
    let Some(policy) = Policy::parse(&value) else {
        return Err(refuse(format!(
            "DELONIX_SCAN_ON_PULL='{value}' invalid (warn|require-sbom|low|medium|high|critical): \
             refused, the policy is a fail-closed gate"
        )));
    };
    let scan = assess(images, img, root).map_err(delonix_model::Error::from);
    let accepted = accepted_value();
    match decide(policy, scan, reference, accepted.as_deref(), false) {
        Decision::Admit => {}
        Decision::NothingToScan(e) => notes.push(format!(
            "no SBOM for '{reference}' ({e}): admission scan skipped, pull allowed"
        )),
        Decision::Accepted { gap, pattern } => notes.push(format!(
            "'{reference}' admitted without vulnerability data ({gap}): the risk was accepted \
             in DELONIX_SCAN_ACCEPT_UNCOVERED ({pattern})"
        )),
        // `can_ask` was false: never reached, but refused if it were.
        Decision::Ask(gap) | Decision::Refuse(Refusal::Uncovered(gap)) => {
            return Err(refuse(format!(
                "image '{reference}' REJECTED by the admission policy: {gap}, so the scan cannot \
                 tell whether it carries known CVEs (DELONIX_SCAN_ON_PULL={value}). Sync the \
                 feed (`delonix image scan --update`), or accept the risk for this image with \
                 DELONIX_SCAN_ACCEPT_UNCOVERED={}",
                repo_of(reference)
            )))
        }
        Decision::Refuse(Refusal::Vulnerable) => {
            return Err(refuse(format!(
                "image '{reference}' REJECTED by the admission policy: vulnerability >= {value} \
                 (DELONIX_SCAN_ON_PULL)"
            )))
        }
        Decision::Refuse(Refusal::NoSbom(e)) => {
            return Err(refuse(format!(
                "image '{reference}' REJECTED by the admission policy: no SBOM could be read \
                 ({e}) and DELONIX_SCAN_ON_PULL=require-sbom demands one"
            )))
        }
        Decision::Refuse(Refusal::ScanFailed(e)) => {
            return Err(refuse(format!(
                "admission scan FAILED for '{reference}': {e}: refused, a broken scan is not \
                 treated as 'nothing to scan'"
            )))
        }
    }
    Ok(notes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_matches_exact_wildcard_and_drops_the_tag() {
        // Exact repo, tag ignored.
        assert!(repo_matches(
            "127.0.0.1:5000/alpine",
            "127.0.0.1:5000/alpine:att"
        ));
        // The host's own ':port' is kept; only the trailing ':tag' is dropped.
        assert!(!repo_matches(
            "127.0.0.1:5000/alpine",
            "127.0.0.1:5000/busybox"
        ));
        // Prefix wildcard.
        assert!(repo_matches(
            "ghcr.io/ngolacloud/*",
            "ghcr.io/ngolacloud/delonix:1.0"
        ));
        assert!(!repo_matches("ghcr.io/ngolacloud/*", "ghcr.io/other/x:1.0"));
        // A digest reference drops the '@sha256:…' too.
        assert!(repo_matches(
            "docker.io/library/alpine",
            "docker.io/library/alpine@sha256:abc"
        ));
    }

    #[test]
    fn a_threshold_rejects_by_severity_and_the_other_policies_never_do() {
        let high = Policy::parse("high").unwrap();
        assert!(high.rejects(Some(Severity::Critical)));
        assert!(high.rejects(Some(Severity::High)));
        assert!(!high.rejects(Some(Severity::Medium)));
        assert!(!high.rejects(Some(Severity::Low)));
        assert!(!high.rejects(None));
        // `warn` only reports; `require-sbom` is a presence gate.
        assert!(!Policy::Warn.rejects(Some(Severity::Critical)));
        assert!(!Policy::RequireSbom.rejects(Some(Severity::Critical)));
    }

    #[test]
    fn an_unknown_policy_value_does_not_parse() {
        // BUG regression guard: a typo like "criticl" used to fall through to
        // "does not reject", and the pull was silently ADMITTED. It must not
        // parse, so the caller refuses.
        assert_eq!(Policy::parse("warn"), Some(Policy::Warn));
        assert_eq!(Policy::parse("require-sbom"), Some(Policy::RequireSbom));
        assert_eq!(Policy::parse("low"), Some(Policy::Threshold(Severity::Low)));
        assert_eq!(
            Policy::parse("crit"),
            Some(Policy::Threshold(Severity::Critical))
        );
        assert_eq!(
            Policy::parse("Critical"),
            Some(Policy::Threshold(Severity::Critical))
        );
        assert_eq!(Policy::parse("criticl"), None);
        assert_eq!(Policy::parse(""), None);
    }

    #[test]
    fn the_embedded_database_parses() {
        // If the embedded placeholder doesn't parse, the whole scan fails.
        assert!(AdvisoryDb::load(EMBEDDED_ADVISORIES).is_ok());
    }

    #[test]
    fn is_nothing_to_scan_only_matches_empty_sbom() {
        // BUG regression guard: every scan failure used to read as "nothing to
        // scan, allow it". A corrupted advisories.json or an unreadable layer
        // blob is an infrastructure fault and must NOT take this branch.
        assert!(is_nothing_to_scan(&Error::EmptySbom.into()));
        let bad_json = || serde_json::from_str::<serde_json::Value>("{").unwrap_err();
        assert!(!is_nothing_to_scan(&Error::AdvisoryDb(bad_json()).into()));
        assert!(!is_nothing_to_scan(&Error::OsvShape.into()));
        assert!(!is_nothing_to_scan(&delonix_model::Error::NotFound(
            "image x".into()
        )));
    }

    fn high() -> Policy {
        Policy::Threshold(Severity::High)
    }

    #[test]
    fn a_severity_gate_does_not_pass_an_image_it_has_no_data_for() {
        assert_eq!(
            uncovered_verdict(high(), "ubuntu:24.04", None, false),
            Uncovered::Refuse
        );
        // Someone at a terminal is asked instead of refused outright.
        assert_eq!(
            uncovered_verdict(high(), "ubuntu:24.04", None, true),
            Uncovered::Ask
        );
        for s in [Severity::Low, Severity::Medium, Severity::Critical] {
            assert_eq!(
                uncovered_verdict(Policy::Threshold(s), "ubuntu:24.04", None, false),
                Uncovered::Refuse,
                "{s:?}"
            );
        }
    }

    #[test]
    fn policies_that_do_not_judge_vulnerabilities_leave_missing_data_alone() {
        for p in [Policy::Warn, Policy::RequireSbom] {
            assert_eq!(
                uncovered_verdict(p, "ubuntu:24.04", None, false),
                Uncovered::NotJudged,
                "{p:?}"
            );
        }
    }

    #[test]
    fn accepting_the_risk_names_the_image_it_covers_and_no_other() {
        let v = |accepted: &str, reference: &str| {
            uncovered_verdict(high(), reference, Some(accepted), false)
        };
        // A repo accepts every tag of it, the way a trust rule matches.
        assert_eq!(
            v("ubuntu", "ubuntu:24.04"),
            Uncovered::Accepted("ubuntu".into())
        );
        // A tag accepts that tag only.
        assert_eq!(
            v("ubuntu:24.04", "ubuntu:24.04"),
            Uncovered::Accepted("ubuntu:24.04".into())
        );
        assert_eq!(v("ubuntu:22.04", "ubuntu:24.04"), Uncovered::Refuse);
        // A prefix wildcard, and a list in either separator.
        assert_eq!(
            v("ghcr.io/org/*", "ghcr.io/org/app:1"),
            Uncovered::Accepted("ghcr.io/org/*".into())
        );
        assert_eq!(
            v("alpine, ubuntu", "ubuntu:24.04"),
            Uncovered::Accepted("ubuntu".into())
        );
        assert_eq!(
            v("alpine ubuntu", "ubuntu:24.04"),
            Uncovered::Accepted("ubuntu".into())
        );
        // `*` accepts everything: a choice, so it has to be written.
        assert_eq!(v("*", "ubuntu:24.04"), Uncovered::Accepted("*".into()));
        // Another image, an empty value, or only separators accept nothing.
        assert_eq!(v("alpine", "ubuntu:24.04"), Uncovered::Refuse);
        assert_eq!(v("", "ubuntu:24.04"), Uncovered::Refuse);
        assert_eq!(v(" , ", "ubuntu:24.04"), Uncovered::Refuse);
        // A repo name is not a prefix: `ubuntu` does not accept `ubuntu-dev`.
        assert_eq!(v("ubuntu", "ubuntu-dev:1"), Uncovered::Refuse);
    }

    fn uncovered() -> Verdict {
        Verdict {
            worst: None,
            gap: Some(Gap::NoAdvisories {
                release: "Ubuntu:24.04".into(),
            }),
        }
    }

    #[test]
    fn a_known_vulnerability_refuses_even_when_the_missing_data_was_accepted() {
        let v = Verdict {
            worst: Some(Severity::Critical),
            ..uncovered()
        };
        assert!(matches!(
            decide(high(), Ok(v), "ubuntu:24.04", Some("*"), true),
            Decision::Refuse(Refusal::Vulnerable)
        ));
    }

    #[test]
    fn the_decision_follows_the_data_the_acceptance_and_the_terminal() {
        assert!(matches!(
            decide(
                high(),
                Ok(Verdict {
                    worst: Some(Severity::Medium),
                    gap: None
                }),
                "alpine:3",
                None,
                false
            ),
            Decision::Admit
        ));
        assert!(matches!(
            decide(high(), Ok(uncovered()), "ubuntu:24.04", None, false),
            Decision::Refuse(Refusal::Uncovered(_))
        ));
        assert!(matches!(
            decide(high(), Ok(uncovered()), "ubuntu:24.04", None, true),
            Decision::Ask(_)
        ));
        assert!(matches!(
            decide(
                high(),
                Ok(uncovered()),
                "ubuntu:24.04",
                Some("ubuntu"),
                false
            ),
            Decision::Accepted { .. }
        ));
        assert!(matches!(
            decide(Policy::Warn, Ok(uncovered()), "ubuntu:24.04", None, false),
            Decision::Admit
        ));
    }

    #[test]
    fn a_broken_scan_refuses_and_an_empty_one_refuses_only_under_require_sbom() {
        let broken = || Error::OsvShape.into();
        let empty = || Error::EmptySbom.into();
        assert!(matches!(
            decide(Policy::Warn, Err(broken()), "x:1", None, false),
            Decision::Refuse(Refusal::ScanFailed(_))
        ));
        assert!(matches!(
            decide(high(), Err(empty()), "x:1", None, false),
            Decision::NothingToScan(_)
        ));
        assert!(matches!(
            decide(Policy::RequireSbom, Err(empty()), "x:1", None, false),
            Decision::Refuse(Refusal::NoSbom(_))
        ));
    }

    #[test]
    fn the_refusal_names_the_repo_to_accept_without_its_tag() {
        assert_eq!(repo_of("ubuntu:24.04"), "ubuntu");
        assert_eq!(repo_of("ghcr.io/org/app@sha256:ab"), "ghcr.io/org/app");
        assert_eq!(repo_of("127.0.0.1:5000/alpine:3"), "127.0.0.1:5000/alpine");
    }

    /// A store holding one image under `tags`, as a pull leaves it.
    fn store_with(tags: &[&str]) -> (tempfile::TempDir, ImageStore, String) {
        let dir = tempfile::tempdir().unwrap();
        let images = ImageStore::open(dir.path()).unwrap();
        let id = format!("sha256:{}", "c8".repeat(32));
        images
            .save(&Image {
                id: id.clone(),
                repo_tags: tags.iter().map(|t| t.to_string()).collect(),
                layers: vec![],
                config: Default::default(),
                created_unix: 0,
            })
            .unwrap();
        (dir, images, id)
    }

    #[test]
    fn a_refused_image_is_gone_and_not_left_runnable_by_its_digest() {
        // What a pull of `ubuntu:24.04` records. The old removal only took the
        // tag, and `run ubuntu@sha256:…` then started the refused image.
        let pin = format!("ubuntu@sha256:{}", "16".repeat(32));
        let (_dir, images, id) = store_with(&["ubuntu:24.04", &pin]);
        assert!(remove_rejected(&images, "ubuntu:24.04"));
        assert!(images.resolve(&pin).is_err(), "the digest pin survived");
        assert!(images.resolve(&id).is_err(), "the record survived");
        assert!(images.list().unwrap().is_empty());
    }

    #[test]
    fn a_refusal_leaves_a_name_the_pull_did_not_write() {
        let pin = format!("ubuntu@sha256:{}", "16".repeat(32));
        let (_dir, images, _id) = store_with(&["ubuntu:latest", "ubuntu:24.04", &pin]);
        assert!(remove_rejected(&images, "ubuntu:24.04"));
        assert!(images.resolve("ubuntu:24.04").is_err());
        assert!(images.resolve("ubuntu:latest").is_ok());
        // Nothing to take back reports so.
        assert!(!remove_rejected(&images, "redis:7"));
    }

    /// A digest standing in for what a pull read. These cases never reach the
    /// registry — the key is unreadable, the policy is broken, or no rule
    /// matches — so the value only has to be a well-formed digest.
    const PULLED: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000000";

    #[test]
    fn an_untrusted_image_is_reported_with_the_mode_and_a_broken_policy_is_an_error() {
        let (dir, images, _id) = store_with(&["registry.invalid/app:1"]);
        let key = dir.path().join("key.pem");
        std::fs::write(&key, "not a key").unwrap();
        let policy = dir.path().join("trust.json");
        let write = |doc: serde_json::Value| std::fs::write(&policy, doc.to_string()).unwrap();
        write(serde_json::json!({"rules": [{"repo": "registry.invalid/*", "key": key}]}));
        assert!(matches!(
            check_trust(&images, "registry.invalid/app:1", PULLED, &policy),
            Ok(Trust::Untrusted { enforce: true, .. })
        ));
        write(
            serde_json::json!({"mode": "warn", "rules": [{"repo": "registry.invalid/*", "key": key}]}),
        );
        assert!(matches!(
            check_trust(&images, "registry.invalid/app:1", PULLED, &policy),
            Ok(Trust::Untrusted { enforce: false, .. })
        ));
        // Another repo is not under the policy.
        assert_eq!(
            check_trust(&images, "docker.io/library/alpine:3", PULLED, &policy),
            Ok(Trust::NotRequired)
        );
        write(serde_json::json!({"rules": [{"repo": "registry.invalid/*"}]}));
        assert_eq!(
            check_trust(&images, "registry.invalid/app:1", PULLED, &policy),
            Err(TrustPolicyError::NoKey)
        );
        std::fs::write(&policy, "{").unwrap();
        assert!(matches!(
            check_trust(&images, "registry.invalid/app:1", PULLED, &policy),
            Err(TrustPolicyError::NotJson(_))
        ));
        // No file: no requirement.
        assert_eq!(
            check_trust(
                &images,
                "registry.invalid/app:1",
                PULLED,
                &dir.path().join("none.json")
            ),
            Ok(Trust::NotRequired)
        );
    }

    /// A real P-256 public key, so the check gets PAST `p256_point_from_pem`
    /// and reaches the registry — which is the step under test.
    const PUBKEY: &str = "-----BEGIN PUBLIC KEY-----\n\
MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEs5AIbtuBI7wAMnCHN6UfPGGi8Dkv\n\
ZwHZHOMpGnrrxWEHZF+LnxSt/WSCgG7WlWNd/noOrkE73G5/+v+CCKIKQA==\n\
-----END PUBLIC KEY-----\n";

    /// The trust policy — the check EVERY pull goes through, the CRI's
    /// `PullImage` and the node API's container run included — resolved the TAG
    /// a second time, AFTER the pull had already stored a manifest. A registry
    /// answering the two fetches differently, or a tag pushed in between,
    /// satisfied a `mode: "enforce"` policy with a manifest that is not the one
    /// on disk. `delonix vm pull` and `delonix image pull` were fixed the same
    /// way (and `registry.rs` replays that race against the fake registry).
    ///
    /// This is proved here by WHAT THE CHECK ASKS FOR, not by a second copy of
    /// the eighty-line registry mock: the registry is unreachable, so the error
    /// names the reference it tried to fetch. Before the fix that reference was
    /// the tag; now it is the pulled manifest, pinned by digest. The two cannot
    /// both be true of one request, which is the whole of the defect.
    #[test]
    fn the_trust_check_asks_about_the_pulled_manifest_and_not_the_tag() {
        let (dir, images, _id) = store_with(&["registry.invalid/app:1"]);
        let key = dir.path().join("key.pub");
        std::fs::write(&key, PUBKEY).unwrap();
        let policy = dir.path().join("trust.json");
        std::fs::write(
            &policy,
            serde_json::json!({"rules": [{"repo": "registry.invalid/*", "key": key}]}).to_string(),
        )
        .unwrap();
        let pulled = format!("sha256:{}", "7c".repeat(32));
        let got = check_trust(&images, "registry.invalid/app:1", &pulled, &policy);
        let Ok(Trust::Untrusted { enforce: true, err }) = got else {
            panic!("an unreachable registry under `enforce` is Untrusted, got {got:?}");
        };
        assert!(
            err.contains(&pulled),
            "the check must ask about the PULLED manifest: {err}"
        );
        assert!(
            !err.contains("app:1"),
            "asking by the tag is the defect — it fetches it a second time: {err}"
        );
    }

    #[test]
    fn an_unattended_refusal_by_trust_takes_the_image_back_out() {
        // The server path: no terminal, English text, and the image gone.
        let (dir, images, _id) = store_with(&["registry.invalid/app:1"]);
        let key = dir.path().join("key.pem");
        std::fs::write(&key, "not a key").unwrap();
        std::fs::write(
            dir.path().join("trust.json"),
            serde_json::json!({"rules": [{"repo": "registry.invalid/*", "key": key}]}).to_string(),
        )
        .unwrap();
        let img = images.resolve("registry.invalid/app:1").unwrap();
        // `DELONIX_TRUST_POLICY` unset in the test process: the policy is
        // `<root>/trust.json`.
        let e = admit_unattended(&images, "registry.invalid/app:1", PULLED, &img, dir.path())
            .unwrap_err();
        assert!(e.0.contains("not signed by a key trusted"), "{e}");
        assert!(e.0.contains("Image removed"), "{e}");
        assert!(images.resolve("registry.invalid/app:1").is_err());
    }

    fn feed(newest: &str, synced_unix: u64, release: &str) -> FeedMeta {
        FeedMeta {
            source: "https://osv-vulnerabilities.storage.googleapis.com/Debian/all.zip".into(),
            synced_unix,
            newest_modified: Some(newest.into()),
            withdrawn: 0,
            releases: [(release.to_string(), 10)].into_iter().collect(),
        }
    }

    fn synced(feeds: Vec<FeedMeta>, legacy: Option<&str>) -> Provenance {
        Provenance {
            origin: Origin::Synced { meta: true },
            synced_unix: None,
            feeds,
            legacy_source: legacy.map(str::to_string),
        }
    }

    #[test]
    fn coverage_names_each_gap_and_none_for_a_live_feed() {
        let release = "Debian:12".to_string();
        let db = AdvisoryDb::load(
            &serde_json::json!([{
                "id": "CVE-2024-0001", "package": "zlib1g", "ecosystem": "Dpkg",
                "fixed": "1:1.2.13", "severity": "high", "summary": "s", "release": release
            }])
            .to_string(),
        )
        .unwrap();
        let none = synced(Vec::new(), None);
        // A release the database holds nothing for.
        assert_eq!(
            coverage(&db, &none, Some("Ubuntu:24.04"), true).gap,
            Some(Gap::NoAdvisories {
                release: "Ubuntu:24.04".into()
            })
        );
        // Without distribution packages, a missing release says nothing.
        assert_eq!(coverage(&db, &none, Some("Ubuntu:24.04"), false).gap, None);
        // An image whose release is unknown, against a database filed by release.
        assert_eq!(
            coverage(&db, &none, None, true).gap,
            Some(Gap::UnknownRelease)
        );
        // A frozen per-release export, recognised by its URL alone.
        let legacy = synced(
            Vec::new(),
            Some("https://osv-vulnerabilities.storage.googleapis.com/Debian:12/all.zip"),
        );
        assert_eq!(
            coverage(&db, &legacy, Some(&release), true).gap,
            Some(Gap::FrozenExport)
        );
        // A feed whose newest record is far older than its sync.
        let day = 86_400;
        let frozen = synced(
            vec![feed(
                "2024-10-01T00:00:00Z",
                1_733_011_200 + 400 * day,
                &release,
            )],
            None,
        );
        assert!(matches!(
            coverage(&db, &frozen, Some(&release), true).gap,
            Some(Gap::FrozenFeed { ref newest, .. }) if newest == "2024-10-01"
        ));
        // A live feed: nothing to say.
        let live = synced(
            vec![feed("2024-12-01T00:00:00Z", 1_733_011_200, &release)],
            None,
        );
        assert_eq!(coverage(&db, &live, Some(&release), true).gap, None);
    }
}
