//! `delonix image scan` — SBOM + CVE scan, and the admission policy on pull.
//!
//! The engine (`delonix-scanner`) does the work: it extracts the SBOM by reading the layers
//! from the CAS (apk/dpkg, without mounting or running) and cross-references it with an OSV
//! advisory database. Here that is wired to the CLI and to the decision points (scan-on-pull).
//!
//! **Honest provenance**: the EMBEDDED database is a 5-entry placeholder — a
//! "no vulnerabilities" against it is NOT a clean bill of health, and the output
//! says so explicitly. Only a synced OSV feed (`scan --update`) gives a
//! trustworthy answer.

use std::path::{Path, PathBuf};

use delonix_model::{Error, Result};
use delonix_oci::{Image, ImageStore};
use delonix_scanner::{AdvisoryDb, Severity};

use super::output;
use super::util::{open_stores, resolve_or_pull, state_root};

/// `<root>/images/<id>.sbom.spdx.json` — the SBOM as a document, distinct
/// from `<id>.json` (the image record `ImageStore` owns) so a store that
/// only knows to read/write `*.json` records never trips over this file.
fn sbom_path(root: &Path, image_id: &str) -> PathBuf {
    root.join("images").join(format!(
        "{}.sbom.spdx.json",
        delonix_oci::cas::strip(image_id)
    ))
}

/// `<root>/images/<id>.provenance.json` — the SLSA provenance a `--provenance`
/// build cached, distinct from the SBOM and the image record. `pub(crate)` so
/// `build::write_provenance` and `cmd_provenance` agree on one location.
pub(crate) fn provenance_path(root: &Path, image_id: &str) -> PathBuf {
    root.join("images").join(format!(
        "{}.provenance.json",
        delonix_oci::cas::strip(image_id)
    ))
}

/// Writes the SPDX SBOM for `image` to disk (`--build` calls this right
/// after a successful commit; `image sbom` calls it lazily on read, so an
/// image pulled/imported before this existed still gets one on first ask).
///
/// Best-effort ON PURPOSE for the caller that runs after every build:
/// `Ok(None)` for an image with no package manager this scanner reads
/// (`scratch`, a from-scratch static binary) is not a failure — see
/// `delonix_scanner::Error::EmptySbom`'s own reason for existing. Any OTHER
/// error (a corrupt layer, a write failure) still propagates: silently
/// producing no SBOM for a reason nobody asked for is the exact failure mode
/// this whole module exists to refuse.
pub(crate) fn write_sbom(images: &ImageStore, image: &Image) -> Result<Option<PathBuf>> {
    let pkgs = match delonix_scanner::extract_sbom(images, image) {
        Ok(p) => p,
        Err(delonix_scanner::Error::EmptySbom) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let doc = delonix_scanner::sbom_spdx(image, &pkgs);
    let path = sbom_path(images.root(), &image.id);
    let bytes =
        serde_json::to_vec_pretty(&doc).map_err(|e| Error::Invalid(format!("sbom: {e}")))?;
    std::fs::write(&path, bytes)?;
    Ok(Some(path))
}

/// `delonix image sbom <ref>` — the SPDX document, not the table `image scan
/// --sbom` prints. Reuses the cached file `--build` already wrote when there
/// is one (so this is instant for anything built by THIS engine); computes
/// and caches it on the spot otherwise (a pulled/imported image, or one
/// built before this existed).
pub(crate) fn cmd_sbom(image: &str, attach: bool) -> Result<()> {
    let (images, _store) = open_stores()?;
    let img = resolve_or_pull(&images, image)?;
    if attach {
        return attach_sbom(&images, &img, image);
    }
    let cached = sbom_path(images.root(), &img.id);
    let path = if cached.is_file() {
        cached
    } else {
        write_sbom(&images, &img)?.ok_or_else(|| {
            Error::Invalid(super::po::tf(
                "'{img}' has no package database this scanner reads (apk/dpkg) — nothing to \
                 list. This is not an error for a `scratch`-based image; it means there is no \
                 SBOM to generate, not that one failed to generate.",
                &[("img", image)],
            ))
        })?
    };
    let text = std::fs::read_to_string(&path)?;
    print!("{text}");
    Ok(())
}

/// `delonix image attestations <ref>` — list what is attached to the image in
/// its registry (the read side of `--attach`), via the OCI 1.1 Referrers API.
/// One line per referrer: its digest, the `artifactType`, and the in-toto
/// predicate type. The predicate type comes from the referrer descriptor when
/// the registry surfaced it there, else from the referrer manifest's layer
/// annotation (registries differ on whether they copy it up) — so the column is
/// filled whenever the attestation carries one.
pub(crate) fn cmd_attestations(image: &str) -> Result<()> {
    let (images, _store) = open_stores()?;
    let mut c = delonix_oci::registry::registry_client(&images, image)?;
    let refs = c.list_referrers()?;
    if refs.is_empty() {
        println!(
            "{}",
            super::po::tf("no attestations attached to {ref}", &[("ref", image)])
        );
        return Ok(());
    }
    for r in &refs {
        let predicate = r.predicate_type.clone().or_else(|| {
            c.get_manifest(&r.digest).ok().and_then(|b| {
                serde_json::from_slice::<serde_json::Value>(&b)
                    .ok()
                    .and_then(|m| {
                        m.pointer("/layers/0/annotations/in-toto.io~1predicate-type")
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                    })
            })
        });
        println!(
            "{}  {}  {}",
            r.digest,
            r.artifact_type.as_deref().unwrap_or("-"),
            predicate.as_deref().unwrap_or("-"),
        );
    }
    Ok(())
}

/// `delonix image provenance <ref> [--attach]` — print or attach the SLSA
/// provenance a `--provenance` build cached. `--attach` wraps it in an in-toto
/// Statement and pushes it to the registry via the SAME referrer path the SBOM
/// uses, with the SLSA predicate type. Provenance can only be produced at build
/// time (it records the build inputs), so this reads the cache rather than
/// recomputing.
pub(crate) fn cmd_provenance(image: &str, attach: bool) -> Result<()> {
    let (images, _store) = open_stores()?;
    let img = resolve_or_pull(&images, image)?;
    let path = provenance_path(images.root(), &img.id);
    let text = std::fs::read_to_string(&path).map_err(|_| {
        Error::Invalid(super::po::tf(
            "no provenance cached for '{img}' — build it with `delonix build --provenance` \
             (provenance records the build inputs, so it can only be produced at build time).",
            &[("img", image)],
        ))
    })?;
    if !attach {
        print!("{text}");
        return Ok(());
    }
    let predicate: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| Error::Invalid(format!("cached provenance is not valid JSON: {e}")))?;
    let name = img
        .repo_tags
        .first()
        .cloned()
        .unwrap_or_else(|| img.short_id());
    let mut c = delonix_oci::registry::registry_client(&images, image)?;
    let manifest_hex = c.manifest_sha256_hex()?;
    let statement = delonix_scanner::intoto_statement(
        delonix_scanner::PREDICATE_TYPE_SLSA,
        &name,
        &manifest_hex,
        predicate,
    );
    let bytes = serde_json::to_vec(&statement)?;
    let digest = c.push_attestation(&bytes, delonix_scanner::PREDICATE_TYPE_SLSA)?;
    println!(
        "{}",
        super::po::tf(
            "attached provenance attestation {att} to {ref} (subject sha256:{sub})",
            &[("att", &digest), ("ref", image), ("sub", &manifest_hex)],
        )
    );
    Ok(())
}

/// `delonix image sbom <ref> --attach` — wrap the SPDX SBOM in an in-toto
/// Statement and attach it to the image in its registry as an OCI 1.1 referrer
/// (GAP-0009). A `cosign verify-attestation` / `buildx imagetools inspect` then
/// discovers it. The in-toto subject is the image's MANIFEST digest (resolved
/// from the registry), so it matches the OCI `subject` the attach sets.
fn attach_sbom(images: &ImageStore, img: &Image, reference: &str) -> Result<()> {
    let pkgs = match delonix_scanner::extract_sbom(images, img) {
        Ok(p) => p,
        // Same EmptySbom-vs-everything-else split `write_sbom` makes: a
        // `scratch`-based image has nothing to attach, and that is not a failure.
        Err(delonix_scanner::Error::EmptySbom) => {
            return Err(Error::Invalid(super::po::tf(
                "'{img}' has no package database this scanner reads (apk/dpkg) — there is no \
                 SBOM to attach. This is not an error for a `scratch`-based image.",
                &[("img", reference)],
            )));
        }
        Err(e) => return Err(e.into()),
    };
    let mut c = delonix_oci::registry::registry_client(images, reference)?;
    let manifest_hex = c.manifest_sha256_hex()?;
    let statement = delonix_scanner::sbom_intoto_statement(img, &pkgs, &manifest_hex);
    let bytes = serde_json::to_vec(&statement)?;
    let digest = c.push_attestation(&bytes, delonix_scanner::PREDICATE_TYPE_SPDX)?;
    println!(
        "{}",
        super::po::tf(
            "attached SBOM attestation {att} to {ref} (subject sha256:{sub})",
            &[("att", &digest), ("ref", reference), ("sub", &manifest_hex),],
        )
    );
    Ok(())
}

/// The embedded placeholder database — 5 entries, so the scan doesn't blow up without a
/// synced feed. It is NEVER presented as definitive (see `Provenance`).
const EMBEDDED_ADVISORIES: &str =
    include_str!("../../../../crates/adapters/delonix-scanner/data/advisories.json");

/// How many distribution entries of the embedded placeholder carry no release —
/// the baseline a synced database is compared against before it is called
/// stale (those few apply to any release on purpose).
fn embedded_untagged_distro() -> usize {
    AdvisoryDb::load(EMBEDDED_ADVISORIES).map_or(0, |db| db.untagged_distro_count())
}

struct Provenance {
    label: String,
    synced_unix: Option<u64>,
    placeholder: bool,
    /// What each synced feed said about itself (`advisories.meta.json`
    /// `feeds`). Empty for a database synced before it was recorded.
    feeds: Vec<FeedMeta>,
    /// The one source such an older database names.
    legacy_source: Option<String>,
}

/// One synced feed, as `advisories.meta.json` records it.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
struct FeedMeta {
    source: String,
    synced_unix: u64,
    /// The newest `modified` among its records — how current the feed itself
    /// is, which the sync time does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    newest_modified: Option<String>,
    #[serde(default)]
    withdrawn: usize,
    /// The releases it covers, with how many entries each.
    #[serde(default)]
    releases: std::collections::BTreeMap<String, usize>,
}

use delonix_node::now_unix;

/// The synced feeds recorded in `advisories.meta.json`.
fn read_meta(root: &Path) -> Option<serde_json::Value> {
    std::fs::read_to_string(root.join("advisories.meta.json"))
        .ok()
        .and_then(|m| serde_json::from_str::<serde_json::Value>(&m).ok())
}

fn meta_feeds(meta: Option<&serde_json::Value>) -> Vec<FeedMeta> {
    meta.and_then(|m| m.get("feeds"))
        .and_then(|f| serde_json::from_value(f.clone()).ok())
        .unwrap_or_default()
}

/// Loads the advisory database: the synced one (`<root>/advisories.json`) takes
/// precedence; otherwise `$DELONIX_ADVISORIES`; otherwise the embedded placeholder.
fn load_advisories() -> Result<(AdvisoryDb, Provenance)> {
    let root = state_root();
    let synced = root.join("advisories.json");
    if let Ok(text) = std::fs::read_to_string(&synced) {
        let db = AdvisoryDb::load(&text)?;
        let meta = read_meta(&root);
        let feeds = meta_feeds(meta.as_ref());
        let legacy_source = meta
            .as_ref()
            .and_then(|m| m.get("source"))
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let synced_unix = meta
            .as_ref()
            .and_then(|m| m.get("synced_unix"))
            .and_then(|v| v.as_u64());
        let src = if feeds.is_empty() {
            legacy_source
                .clone()
                .unwrap_or_else(|| super::po::t("unknown").to_string())
        } else {
            feeds
                .iter()
                .map(|f| f.source.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let label = if meta.is_some() {
            super::po::tf("synced from {src}", &[("src", &src)])
        } else {
            super::po::t("synced").into()
        };
        return Ok((
            db,
            Provenance {
                label,
                synced_unix,
                placeholder: false,
                feeds,
                legacy_source,
            },
        ));
    }
    if let Ok(path) = std::env::var("DELONIX_ADVISORIES") {
        let db = AdvisoryDb::load(&std::fs::read_to_string(&path)?)?;
        return Ok((
            db,
            Provenance {
                label: format!("$DELONIX_ADVISORIES ({path})"),
                synced_unix: None,
                placeholder: false,
                feeds: Vec::new(),
                legacy_source: None,
            },
        ));
    }
    let db = AdvisoryDb::load(EMBEDDED_ADVISORIES)?;
    Ok((
        db,
        Provenance {
            label: super::po::t("EMBEDDED database (placeholder)").into(),
            synced_unix: None,
            placeholder: true,
            feeds: Vec::new(),
            legacy_source: None,
        },
    ))
}

/// `image scan <image>` — vulnerability dashboard. Pulls the image if missing
/// (like `docker scout`).
pub fn cmd_scan(
    image: &str,
    sbom: bool,
    fail_on: Option<&str>,
    policy_file: Option<&str>,
    compare_to: Option<&str>,
) -> Result<()> {
    let (images, _store) = open_stores()?;
    let img = match images.resolve(image) {
        Ok(img) => img,
        Err(e) if e.is_not_found() => {
            // A VM image is NOT a container image, and the difference has to be said before
            // the pull. Measured: `image scan delonix-vm-base:ubuntu-24.04` — an image that
            // IS on this node — announced "not local", went to Docker Hub for
            // `library/delonix-vm-base` and died on `HTTP 401 Unauthorized`. The user asked
            // to scan something they have and got an auth error from a public registry.
            //
            // Refused rather than implemented: scanning a qcow2 means walking the GUEST
            // filesystem (libguestfs), which is a different SBOM path entirely — and a scan
            // that silently does nothing useful is the failure this command exists to avoid.
            if super::vmimage::VmImageStore::open(state_root())
                .ok()
                .and_then(|st| st.get(image).ok())
                .is_some()
            {
                return Err(Error::Invalid(super::po::tf(
                    "'{img}' is a VM image, not a container image — scanning a qcow2 guest \
                     filesystem is not implemented. Scan the container images it runs, or \
                     inspect the guest yourself (`virt-filesystems`/`guestfish`).",
                    &[("img", image)],
                )));
            }
            eprintln!(
                "{}",
                super::po::tf("image '{img}' is not local — pulling…", &[("img", image)])
            );
            resolve_or_pull(&images, image)?
        }
        Err(e) => return Err(e.into()),
    };
    if let Some(other) = compare_to {
        return scan_compare(&images, &img, image, other);
    }
    if sbom {
        let pkgs = delonix_scanner::extract_sbom(&images, &img)?;
        let mut t = output::Table::new(&["PACKAGE", "VERSION", "ECOSYSTEM"]);
        for p in &pkgs {
            t.row(vec![
                p.name.clone(),
                p.version.clone(),
                format!("{:?}", p.ecosystem),
            ]);
        }
        println!(
            "{}",
            super::po::tf(
                "SBOM of {img} — {n} package(s):",
                &[("img", &img.short_id()), ("n", &pkgs.len().to_string())],
            )
        );
        t.print();
        return Ok(());
    }
    let outcome = scan_image(&images, &img)?;
    let worst = outcome.worst;
    // A gate never passes on a scan that could not look: "no findings"
    // against a database with nothing for this release is not a clean image.
    if policy_file.is_some() || fail_on.is_some() {
        if let Some(why) = &outcome.uncovered {
            eprintln!(
                "{}",
                super::po::tf(
                    "gate REFUSED: {why}, so this scan proves nothing — sync the feed for it (`delonix image scan --update`) and scan again",
                    &[("why", why)],
                )
            );
            std::process::exit(1);
        }
    }
    // A `--policy` file is the richer CI gate (threshold + waivers +
    // ignore_unfixed) and takes precedence over a bare `--fail-on`.
    if let Some(path) = policy_file {
        let policy = delonix_scanner::Policy::load(&std::fs::read_to_string(path)?)?;
        let findings = findings_for(&images, &img)?;
        let outcome = delonix_scanner::evaluate_policy(&findings, &policy);
        if !outcome.waived.is_empty() {
            println!(
                "{}",
                output::dim(&super::po::tf(
                    "policy waived {n} finding(s): {ids}",
                    &[
                        ("n", &outcome.waived.len().to_string()),
                        (
                            "ids",
                            &outcome
                                .waived
                                .iter()
                                .map(|f| f.id.clone())
                                .collect::<Vec<_>>()
                                .join(", "),
                        ),
                    ],
                ))
            );
        }
        if outcome.failed {
            eprintln!(
                "{}",
                super::po::tf(
                    "policy FAILED: worst non-waived severity {sev} meets the threshold",
                    &[(
                        "sev",
                        &outcome
                            .worst
                            .map(|w| format!("{w:?}"))
                            .unwrap_or_else(|| "none".into())
                    )],
                )
            );
            std::process::exit(1);
        }
        return Ok(());
    }
    if let Some(threshold) = fail_on {
        let th = Severity::parse(threshold).ok_or_else(|| {
            Error::Invalid(super::po::tf(
                "invalid severity: {threshold} (low|medium|high|critical)",
                &[("threshold", threshold)],
            ))
        })?;
        if worst.map(|w| w >= th).unwrap_or(false) {
            std::process::exit(1);
        }
    }
    Ok(())
}

/// The CVE findings for an image — extract SBOM, load advisories, match. The
/// data behind `scan_image`'s dashboard, without the printing; the policy gate
/// and `compare` consume it.
fn findings_for(images: &ImageStore, image: &Image) -> Result<Vec<delonix_scanner::Finding>> {
    let (sbom, release) = delonix_scanner::extract_sbom_with_release(images, image)?;
    let (db, _prov) = load_advisories()?;
    Ok(db.scan(&sbom, release.as_deref()))
}

/// `image scan <base> --compare-to <target>` — the vulnerability delta between
/// two images (what a bump added/removed), like `docker scout compare`. Honest
/// about direction: `base` is the image named, `target` is `--compare-to`.
fn scan_compare(images: &ImageStore, base_img: &Image, base: &str, target: &str) -> Result<()> {
    let target_img = resolve_or_pull(images, target)?;
    let base_findings = findings_for(images, base_img)?;
    let target_findings = findings_for(images, &target_img)?;
    let diff = delonix_scanner::compare_findings(&base_findings, &target_findings);
    println!(
        "{}",
        output::bold(&super::po::tf(
            "Scan compare · {base} → {target}",
            &[("base", base), ("target", target)],
        ))
    );
    let mut t = output::Table::new(&["CHANGE", "ID", "PACKAGE", "SEVERITY"]);
    for f in &diff.added {
        t.row(vec![
            "+ added".into(),
            f.id.clone(),
            f.package.clone(),
            format!("{:?}", f.severity),
        ]);
    }
    for f in &diff.removed {
        t.row(vec![
            "- removed".into(),
            f.id.clone(),
            f.package.clone(),
            format!("{:?}", f.severity),
        ]);
    }
    if diff.added.is_empty() && diff.removed.is_empty() {
        println!("{}", output::dim(super::po::t("no difference in findings")));
    } else {
        t.print();
    }
    Ok(())
}

/// What a scan concluded, beyond its findings.
pub struct ScanOutcome {
    /// The worst severity found (`None` = none).
    pub worst: Option<Severity>,
    /// Why "no findings" would mean nothing — the database holds no advisory
    /// for the image's release, or the release is unknown. A gate refuses to
    /// pass on such a scan.
    pub uncovered: Option<String>,
}

/// Scans an image and prints the dashboard. Reusable by scan-on-pull.
pub fn scan_image(images: &ImageStore, image: &Image) -> Result<ScanOutcome> {
    let (sbom, release) = delonix_scanner::extract_sbom_with_release(images, image)?;
    let (db, prov) = load_advisories()?;
    let findings = db.scan(&sbom, release.as_deref());
    let distro_pkgs = sbom.iter().any(|p| {
        matches!(
            p.ecosystem,
            delonix_scanner::Ecosystem::Apk | delonix_scanner::Ecosystem::Dpkg
        )
    });
    let coverage = release.as_deref().map(|r| db.release_count(r));

    println!(
        "{}",
        output::bold(&format!("Vulnerability Scan · {}", image.short_id()))
    );
    let count = |sev: Severity| findings.iter().filter(|f| f.severity == sev).count();
    let (crit, high, med, low) = (
        count(Severity::Critical),
        count(Severity::High),
        count(Severity::Medium),
        count(Severity::Low),
    );
    let fixable = findings.iter().filter(|f| !f.fixed.is_empty()).count();
    println!(
        "  {}   {}   {}   {}",
        output::dim(&match &release {
            Some(r) => super::po::tf(
                "SBOM: {n} package(s) · {release}",
                &[("n", &sbom.len().to_string()), ("release", r)],
            ),
            None => super::po::tf("SBOM: {n} package(s)", &[("n", &sbom.len().to_string())]),
        }),
        output::dim(&super::po::tf(
            "advisories: {n}",
            &[("n", &db.len().to_string())],
        )),
        output::dim(&super::po::tf(
            "vulnerabilities: {n}",
            &[("n", &findings.len().to_string())],
        )),
        output::dim(&super::po::tf(
            "with a fix: {n}",
            &[("n", &fixable.to_string())],
        )),
    );
    println!("  {}", sev_line(crit, high, med, low));

    // HONEST provenance: without this, a "no vulnerabilities" against the placeholder
    // database looked like a clean bill of health — a false guarantee.
    println!(
        "  {}",
        output::dim(&super::po::tf(
            "database source: {label} ({n} advisories)",
            &[("label", &prov.label), ("n", &db.len().to_string())],
        ))
    );
    // Which feed the image's release rests on, and how current THAT feed is:
    // the sync time alone said nothing about a feed frozen two years earlier.
    let feed_of_release = release
        .as_deref()
        .and_then(|r| prov.feeds.iter().find(|f| f.releases.contains_key(r)));
    if let (Some(r), Some(n)) = (release.as_deref(), coverage.filter(|&n| n > 0)) {
        let line = match feed_of_release
            .and_then(|f| f.newest_modified.as_deref())
            .and_then(|m| m.get(..10))
        {
            Some(date) => super::po::tf(
                "coverage: {n} advisories for {release} · newest record {date}",
                &[("n", &n.to_string()), ("release", r), ("date", date)],
            ),
            None => super::po::tf(
                "coverage: {n} advisories for {release}",
                &[("n", &n.to_string()), ("release", r)],
            ),
        };
        println!("  {}", output::dim(&line));
    }
    // The feed to sync is the LIVE one for THIS image's distribution.
    let feed = release.as_deref().map_or_else(
        || delonix_scanner::distro::feed_url("<Distro>"),
        delonix_scanner::distro::feed_url,
    );
    let synced_unix = feed_of_release.map(|f| f.synced_unix).or(prov.synced_unix);
    let stale = delonix_scanner::db_is_stale(synced_unix, now_unix(), 14);
    let frozen = feed_of_release.and_then(|f| {
        let newest = f.newest_modified.as_deref()?;
        let lag = delonix_scanner::distro::feed_lag_days(newest, f.synced_unix)?;
        (lag > delonix_scanner::distro::FROZEN_AFTER_DAYS).then_some((f, newest, lag))
    });
    // A database synced before the per-feed record existed names one source;
    // a frozen per-release export is recognisable by its URL alone.
    let legacy_frozen = if prov.feeds.is_empty() {
        prov.legacy_source
            .as_deref()
            .and_then(|s| delonix_scanner::distro::live_replacement(s).map(|live| (s, live)))
    } else {
        None
    };

    let mut uncovered = None;
    if distro_pkgs && release.is_some() && coverage == Some(0) {
        let r = release.as_deref().unwrap_or_default();
        uncovered = Some(super::po::tf(
            "the advisories database holds nothing for {release}",
            &[("release", r)],
        ));
    } else if distro_pkgs && release.is_none() && db.has_release_tagged() {
        uncovered = Some(super::po::t("the image's distribution release is unknown").to_string());
    } else if let Some((_, newest, _)) = frozen {
        uncovered = Some(super::po::tf(
            "the feed for {release} is frozen (newest record {date})",
            &[
                ("release", release.as_deref().unwrap_or_default()),
                ("date", newest.get(..10).unwrap_or(newest)),
            ],
        ));
    } else if legacy_frozen.is_some() {
        uncovered = Some(
            super::po::t("the database comes from a frozen OSV per-release export").to_string(),
        );
    }

    if prov.placeholder {
        output::warn(&super::po::tf(
            "EMBEDDED CVE database (placeholder, {n} entries) — NOT a real feed; a \"no vulnerabilities\" is not to be trusted. \
             Sync: `delonix image scan --update --feed {feed}`",
            &[("n", &db.len().to_string()), ("feed", &feed)],
        ));
    } else if let (Some(r), true) = (release.as_deref(), distro_pkgs && coverage == Some(0)) {
        output::warn(&super::po::tf(
            "the advisories database holds NO advisory for {release}: this scan cannot find anything in this image, and its result is NOT conclusive — sync: `delonix image scan --update --feed {feed}`",
            &[("release", r), ("feed", &feed)],
        ));
    } else if let Some((f, newest, lag)) = frozen {
        output::warn(&super::po::tf(
            "the feed behind {release} is frozen: its newest record is from {date}, {days} days before it was synced ({src}) — the vulnerabilities published since are missing. Sync the live export: `delonix image scan --update --feed {feed}`",
            &[
                ("release", release.as_deref().unwrap_or_default()),
                ("date", newest.get(..10).unwrap_or(newest)),
                ("days", &lag.to_string()),
                ("src", &f.source),
                ("feed", &feed),
            ],
        ));
    } else if let Some((src, live)) = legacy_frozen {
        output::warn(&super::po::tf(
            "the database was synced from {src}, an OSV per-release export that is no longer updated (its records stop in 2024) — the vulnerabilities published since are missing. Sync the live export: `delonix image scan --update --feed {feed}`",
            &[("src", src), ("feed", &live)],
        ));
    } else if db.untagged_distro_count() > embedded_untagged_distro() {
        output::warn(&super::po::tf(
            "the advisories database predates per-release matching, and its distribution entries apply to every release (false positives) — re-sync: `delonix image scan --update --feed {feed}`",
            &[("feed", &feed)],
        ));
    } else if stale {
        output::warn(super::po::t(
            "stale advisories database (>14 days without sync) — run `delonix image scan --update`.",
        ));
    }

    if release.is_none() && db.has_release_tagged() {
        output::warn(super::po::t(
            "the image's distribution release is unknown (no /etc/os-release this scanner recognises) — the distribution advisories were not applied",
        ));
    }

    if findings.is_empty() {
        if prov.placeholder {
            println!(
                "  {}",
                output::dim(super::po::t(
                    "no matches in the placeholder database (not conclusive)"
                ))
            );
        } else if let Some(why) = &uncovered {
            println!(
                "  ✘ {}",
                super::po::tf("not checked: {why} (not a clean result)", &[("why", why)])
            );
        } else {
            println!("  ✔ {}", super::po::t("no known vulnerabilities"));
        }
        return Ok(ScanOutcome {
            worst: None,
            uncovered,
        });
    }

    let mut t = output::Table::new(&["SEVERITY", "PACKAGE", "VERSION", "FIXED", "CVE"]);
    let mut worst = Severity::Low;
    for f in &findings {
        if f.severity > worst {
            worst = f.severity;
        }
        t.row(vec![
            format!("{:?}", f.severity),
            f.package.clone(),
            f.version.clone(),
            if f.fixed.is_empty() {
                super::po::t("(no fix yet)").to_string()
            } else {
                f.fixed.clone()
            },
            f.id.clone(),
        ]);
    }
    t.print();
    Ok(ScanOutcome {
        worst: Some(worst),
        uncovered,
    })
}

fn sev_line(crit: usize, high: usize, med: usize, low: usize) -> String {
    if output::color_enabled() {
        format!(
            "\x1b[1;31m●\x1b[0m CRITICAL {crit}   \x1b[31m●\x1b[0m HIGH {high}   \x1b[33m●\x1b[0m MEDIUM {med}   \x1b[36m●\x1b[0m LOW {low}"
        )
    } else {
        format!("CRITICAL {crit}   HIGH {high}   MEDIUM {med}   LOW {low}")
    }
}

/// `image scan --update` — syncs OSV (or native) feeds to
/// `<root>/advisories.json`. With no feed named, the live Debian and Alpine
/// exports ([`delonix_scanner::distro::default_feeds`]).
pub fn cmd_scan_update(feed: Option<String>) -> Result<()> {
    let (images, _store) = open_stores()?;
    let sources: Vec<String> = match feed.or_else(|| std::env::var("DELONIX_ADVISORY_FEED").ok()) {
        Some(s) => vec![s],
        None => {
            eprintln!(
                "{}",
                super::po::tf(
                    "no --feed named — syncing the live OSV exports for Debian and Alpine (Ubuntu's, {ubuntu}, is 965 MB, over the download limit: fetch it yourself and pass the file with `--feed`)",
                    &[("ubuntu", &delonix_scanner::distro::feed_url("Ubuntu"))],
                )
            );
            delonix_scanner::distro::default_feeds().to_vec()
        }
    };
    for source in &sources {
        sync_feed(&images, source)?;
    }
    Ok(())
}

/// Syncs ONE feed into the database: the entries it carries replace those of
/// the releases it covers ([`delonix_scanner::merge_advisories`]).
fn sync_feed(images: &ImageStore, source: &str) -> Result<()> {
    use delonix_scanner::{distro, Advisory, OsvFeed};
    eprintln!(
        "{}",
        super::po::tf("syncing the CVE feed from {source}…", &[("source", source)])
    );
    let raw = if source.starts_with("http://") || source.starts_with("https://") {
        delonix_oci::http_get_feed(source)?
    } else {
        let path = source.strip_prefix("file://").unwrap_or(source);
        std::fs::read(path)?
    };
    // A ZIP export (OSV distributes `<ecosystem>/all.zip`: one JSON record per
    // vuln, thousands of them — the only shape that gets the local database
    // past the placeholder into real coverage). Detected by the local-file
    // header magic, NOT the URL suffix, so a zip served without `.zip` still
    // works and a JSON served as `.zip` is not fed to the unzipper.
    let is_zip = raw.starts_with(&[0x50, 0x4b, 0x03, 0x04]);
    // `"osv"` for the two OSV shapes (zip export, JSON feed), `"native"` for
    // the internal advisory array — recorded in advisories.meta.json.
    let mut feed_format = "native";
    let parsed: OsvFeed = if is_zip {
        feed_format = "osv";
        let feed = delonix_scanner::osv_feed_from_zip(&raw)?;
        eprintln!(
            "{}",
            super::po::tf(
                "→ OSV zip export detected: {n} advisories converted (Alpine/Debian/Ubuntu)",
                &[("n", &feed.advisories.len().to_string())],
            )
        );
        feed
    } else {
        let text = String::from_utf8_lossy(&raw);
        let value: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| Error::Invalid(format!("{}: {e}", super::po::t("invalid feed"))))?;
        // OSV: `{"vulns":…}` object or an array whose 1st element has `affected`.
        let is_osv = value.get("vulns").is_some()
            || value
                .as_array()
                .and_then(|a| a.first())
                .map(|e| e.get("affected").is_some())
                .unwrap_or(false);
        if is_osv {
            feed_format = "osv";
            let feed = delonix_scanner::osv_feed(&text)?;
            eprintln!(
                "{}",
                super::po::tf(
                    "→ OSV feed detected: {n} advisories converted (Alpine/Debian/Ubuntu)",
                    &[("n", &feed.advisories.len().to_string())],
                )
            );
            feed
        } else {
            OsvFeed {
                advisories: serde_json::from_value(value).map_err(|e| {
                    Error::Invalid(format!("{}: {e}", super::po::t("invalid native feed")))
                })?,
                ..Default::default()
            }
        }
    };
    let now = now_unix();
    if let Some(newest) = parsed.newest_modified.as_deref() {
        eprintln!(
            "  {}",
            super::po::tf(
                "newest record {date} · {w} withdrawn record(s) skipped",
                &[
                    ("date", newest.get(..10).unwrap_or(newest)),
                    ("w", &parsed.withdrawn.to_string()),
                ],
            )
        );
        let lag = distro::feed_lag_days(newest, now).unwrap_or(0);
        if lag > distro::FROZEN_AFTER_DAYS {
            let hint = distro::live_replacement(source)
                .map(|live| {
                    format!(
                        " {}",
                        super::po::tf(
                            "Sync the live export instead: `delonix image scan --update --feed {feed}`",
                            &[("feed", &live)],
                        )
                    )
                })
                .unwrap_or_default();
            output::warn(&format!(
                "{}{hint}",
                super::po::tf(
                    "this feed's newest record is {days} days old ({date}): it is no longer updated, and a scan against it misses every vulnerability published since.",
                    &[
                        ("days", &lag.to_string()),
                        ("date", newest.get(..10).unwrap_or(newest)),
                    ],
                )
            ));
        }
    }

    let dst = images.root().join("advisories.json");
    let embedded: Vec<Advisory> = serde_json::from_str(EMBEDDED_ADVISORIES).unwrap_or_default();
    let existing: Vec<Advisory> = std::fs::read_to_string(&dst)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let releases = delonix_scanner::release_counts(&parsed.advisories);
    let (merged, stats) = delonix_scanner::merge_advisories(embedded, existing, parsed.advisories);
    std::fs::write(&dst, serde_json::to_string(&merged)?)?;

    // The per-feed record: what each feed covers and how current it is. A
    // release this feed covers is no longer another feed's.
    let mut feeds = meta_feeds(read_meta(images.root()).as_ref());
    feeds.retain(|f| f.source != source);
    for f in &mut feeds {
        let had = !f.releases.is_empty();
        f.releases.retain(|r, _| !releases.contains_key(r));
        if had && f.releases.is_empty() {
            f.source.clear();
        }
    }
    feeds.retain(|f| !f.source.is_empty());
    feeds.push(FeedMeta {
        source: source.to_string(),
        synced_unix: now,
        newest_modified: parsed.newest_modified.clone(),
        withdrawn: parsed.withdrawn,
        releases,
    });
    let meta = serde_json::json!({
        "source": source,
        "synced_unix": now,
        "count": merged.len(),
        "format": feed_format,
        "feeds": feeds,
    });
    let _ = std::fs::write(
        images.root().join("advisories.meta.json"),
        serde_json::to_string_pretty(&meta).unwrap_or_default(),
    );
    if stats.dropped_untagged > 0 {
        println!(
            "{}",
            super::po::tf(
                "dropped {n} entries from an older sync that carried no distribution release",
                &[("n", &stats.dropped_untagged.to_string())],
            )
        );
    }
    if stats.superseded > 0 {
        println!(
            "{}",
            super::po::tf(
                "replaced {n} entries of an earlier sync for the releases this feed covers (withdrawn, renamed to their CVE id, or from a frozen export)",
                &[("n", &stats.superseded.to_string())],
            )
        );
    }
    println!(
        "{}",
        super::po::tf(
            "advisories database synced: {n} entries ({added} new) from {source}",
            &[
                ("n", &merged.len().to_string()),
                ("added", &stats.added.to_string()),
                ("source", source),
            ],
        )
    );
    Ok(())
}

/// Does the admission policy reject? `worst >= threshold`.
pub fn admission_rejects(worst: Option<Severity>, policy: &str) -> bool {
    match Severity::parse(policy) {
        Some(th) => worst.map(|w| w >= th).unwrap_or(false),
        None => false,
    }
}

/// `true` for the shapes `DELONIX_SCAN_ON_PULL` accepts: `warn`,
/// `require-sbom`, or a real severity threshold. Factored out so the
/// fail-closed validation in `admission_scan_on_pull` is unit-testable without
/// an `ImageStore`.
fn valid_admission_policy(policy: &str) -> bool {
    policy == "warn" || policy == "require-sbom" || Severity::parse(policy).is_some()
}

/// `true` for the `require-sbom` policy: the pull is refused when the scanner
/// finds NO inventory at all (no package-manager database, no embedded binary
/// manifest). It turns the one outcome every other policy treats as benign
/// ("nothing to scan, pull allowed") into a hard rejection — the knob an
/// operator who only wants to admit images with a readable SBOM reaches for.
fn requires_sbom(policy: &str) -> bool {
    policy == "require-sbom"
}

/// `true` when a scan failure means "this image has no package manager this
/// scanner reads" (`delonix_scanner::Error::EmptySbom`, DX-1401) — the one
/// scan outcome that is NOT a reason to refuse admission. Compares by
/// dictionary number rather than the message text, because by the time
/// `scan_image`'s `?` has converted the error it is already a
/// `delonix_model::Error` and the original variant is gone — the number
/// survives the conversion (`delonix-scanner/src/error.rs`'s own test
/// requires it to). Factored out, like `valid_admission_policy`, so the
/// EmptySbom-vs-everything-else split is unit-testable without an
/// `ImageStore`.
fn is_nothing_to_scan(e: &Error) -> bool {
    e.number() == delonix_scanner::Error::EmptySbom.number()
}

/// The removal clause for a rejection/failure message — honest about whether
/// the undo actually worked, instead of the message claiming "Image removed"
/// regardless of what `images.remove` returned.
fn removed_note(removed: bool) -> &'static str {
    if removed {
        " Image removed."
    } else {
        " The image could NOT be removed — remove it by hand before retrying."
    }
}

/// `true` if `pattern` matches the repo part of `reference` (the `host/repo`,
/// with the `:tag`/`@digest` dropped so a trust rule names the repo, not a tag).
/// A single trailing `*` is a prefix wildcard (`ghcr.io/ngolacloud/*`); anything
/// else is an exact match. Pure, so the trust-policy matching is unit-testable
/// without a registry.
fn repo_matches(pattern: &str, reference: &str) -> bool {
    // host:port/repo:tag -> host:port/repo. The ':' inside host:port is BEFORE
    // the last '/', so only the trailing ':tag' (after the last '/') is dropped.
    let repo = match reference.rsplit_once('/') {
        Some((pre, last)) => {
            let last_no_tag = last.split([':', '@']).next().unwrap_or(last);
            format!("{pre}/{last_no_tag}")
        }
        None => reference
            .split([':', '@'])
            .next()
            .unwrap_or(reference)
            .to_string(),
    };
    match pattern.strip_suffix('*') {
        Some(prefix) => repo.starts_with(prefix),
        None => repo == pattern,
    }
}

/// **Signature-trust admission on pull** (GAP-0017, supply-chain). A declarative
/// trust policy — `$DELONIX_TRUST_POLICY`, else `<root>/trust.json` — maps repo
/// patterns to the trusted public key that must have signed the image. On pull,
/// if a rule matches the reference, the image's cosign signature is verified
/// against that key (reusing `verify_signature`); `mode: "enforce"` (default)
/// REFUSES an image not signed by the trusted key, `mode: "warn"` only reports.
/// No policy file, or no rule matching the repo, means no trust requirement —
/// explicit, never a silent allow for a repo the operator did put under policy.
///
/// Shape:
/// `{ "mode": "enforce", "rules": [ { "repo": "ghcr.io/ngolacloud/*",
///    "key": "/path/to/key.pub" } ] }`
pub fn admission_trust_on_pull(images: &ImageStore, reference: &str) -> Result<()> {
    let path = std::env::var("DELONIX_TRUST_POLICY")
        .map(PathBuf::from)
        .unwrap_or_else(|_| state_root().join("trust.json"));
    admission_trust_at(images, reference, &path)
}

/// [`admission_trust_on_pull`] against the trust policy at `path`.
fn admission_trust_at(images: &ImageStore, reference: &str, path: &Path) -> Result<()> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Ok(()); // no trust policy configured
    };
    let doc: serde_json::Value = serde_json::from_str(&text).map_err(|e| {
        Error::Invalid(super::po::tf(
            "trust policy {path} is not valid JSON: {err}",
            &[
                ("path", &path.display().to_string()),
                ("err", &e.to_string()),
            ],
        ))
    })?;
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
                .map(|pat| repo_matches(pat, reference))
                .unwrap_or(false)
        })
    }) else {
        return Ok(()); // this repo is not under the trust policy
    };
    let key = rule.get("key").and_then(|k| k.as_str()).ok_or_else(|| {
        Error::Invalid(
            super::po::t("trust policy rule matched but has no 'key' — cannot verify trust").into(),
        )
    })?;
    let pem = std::fs::read_to_string(key).map_err(|e| {
        Error::Invalid(super::po::tf(
            "trust policy key {key} unreadable: {err}",
            &[("key", key), ("err", &e.to_string())],
        ))
    })?;
    match delonix_oci::verify_signature(images, reference, &pem) {
        Ok(digest) => {
            eprintln!(
                "{}",
                super::po::tf(
                    "→ trust: valid signature for {reference} ({digest})",
                    &[("reference", reference), ("digest", &digest)],
                )
            );
            Ok(())
        }
        Err(e) if !enforce => {
            output::warn(&super::po::tf(
                "trust policy (warn): {reference} failed signature trust: {err}",
                &[("reference", reference), ("err", &e.to_string())],
            ));
            Ok(())
        }
        Err(e) => {
            // The pull already stored it. Left there, the next `run` of the
            // same name resolves it LOCALLY and never asks again — the refusal
            // would stop this command and nothing after it.
            let removed = images.remove(reference).is_ok();
            Err(Error::Invalid(super::po::tf(
                "refused: '{reference}' is not signed by a key trusted for this repo per the \
                 trust policy ({path}): {err}.{removed}",
                &[
                    ("reference", reference),
                    ("path", &path.display().to_string()),
                    ("err", &e.to_string()),
                    ("removed", removed_note(removed)),
                ],
            )))
        }
    }
}

/// The admission every image FETCHED from a registry goes through, whatever
/// asked for it: signature trust first ("is it who it says it is"), then the
/// CVE scan ("what does it bring"). Both are off unless configured.
///
/// It lived only in `image pull`, so the pull-on-miss of `run`, compose, a
/// `kind: Image`, the Docker API and a build's `FROM` fetched untrusted images
/// past a trust policy that said no. It now runs where the bytes arrive.
pub(crate) fn admit_pulled(images: &ImageStore, reference: &str, img: &Image) -> Result<()> {
    admission_trust_on_pull(images, reference)?;
    admission_scan_on_pull(images, reference, img)
}

/// **CVE admission policy on pull** (supply-chain). Controlled by
/// `DELONIX_SCAN_ON_PULL`: unset/empty = off (no latency); `warn` = scan +
/// report; `require-sbom` = fail-closed GATE that refuses an image the scanner
/// can read NO inventory from (no package-manager database, no embedded binary
/// manifest); `low|medium|high|critical` = fail-closed GATE — removes the image
/// and refuses if there is a vulnerability >= that severity.
///
/// It is the enforcement mechanism the supply-chain audit flagged as missing:
/// without this, a `pull` accepts any image without looking at what it brings inside.
pub fn admission_scan_on_pull(images: &ImageStore, reference: &str, img: &Image) -> Result<()> {
    let policy = match std::env::var("DELONIX_SCAN_ON_PULL") {
        Ok(p) => p.trim().to_lowercase(),
        Err(_) => return Ok(()),
    };
    if policy.is_empty() {
        return Ok(());
    }
    // BUG FOUND: an unrecognized policy value (a typo — "criticl" for
    // "critical") used to fall through `admission_rejects` (Severity::parse
    // fails → `false`, meaning "does not reject") and only get flagged with
    // a stderr warning AFTER the pull had already succeeded — a
    // misconfigured GATE silently downgraded to advisory-only. This is
    // documented as a "fail-closed GATE"; validate the policy string BEFORE
    // scanning anything, so a bad value refuses instead of admitting.
    if !valid_admission_policy(&policy) {
        return Err(Error::Invalid(super::po::tf(
            "DELONIX_SCAN_ON_PULL='{policy}' invalid (warn|low|medium|high|critical) — \
             refused (the policy is a fail-closed gate; an unknown value is not treated \
             as 'no policy')",
            &[("policy", &policy)],
        )));
    }
    eprintln!(
        "{}",
        super::po::tf(
            "→ admission policy: CVE scan of '{reference}' (DELONIX_SCAN_ON_PULL={policy})…",
            &[("reference", reference), ("policy", &policy)],
        )
    );
    let worst = match scan_image(images, img) {
        Ok(o) => o.worst,
        // No package manager this scanner reads (scratch/distroless) — nothing
        // to scan. Under `require-sbom` that is itself the rejection reason
        // (fail-closed GATE); under every other policy it is benign — warn and
        // let the pull through.
        Err(e) if is_nothing_to_scan(&e) => {
            if requires_sbom(&policy) {
                let removed = images.remove(reference).is_ok();
                return Err(Error::Invalid(super::po::tf(
                    "image '{reference}' REJECTED by the admission policy: no SBOM could be \
                     read ({e}) and DELONIX_SCAN_ON_PULL=require-sbom demands one.{removed} \
                     Use an image with a package database or embedded manifest, or relax \
                     the policy.",
                    &[
                        ("reference", reference),
                        ("e", &e.to_string()),
                        ("removed", removed_note(removed)),
                    ],
                )));
            }
            output::warn(&super::po::tf(
                "no SBOM for '{reference}' ({e}) — admission scan skipped, pull allowed.",
                &[("reference", reference), ("e", &e.to_string())],
            ));
            return Ok(());
        }
        // Any OTHER scan failure — a corrupted advisories database, an
        // unreadable layer blob — is an infrastructure fault, not "nothing to
        // scan". Treating it the same as the case above would let a broken
        // feed or a damaged CAS blob silently disable the gate: the exact
        // mistake the bad-policy-value refusal above already exists to
        // prevent. Fail closed, same as that one.
        Err(e) => {
            let removed = images.remove(reference).is_ok();
            return Err(Error::Invalid(super::po::tf(
                "admission scan FAILED for '{reference}': {e} — refused (the policy is a \
                 fail-closed gate; a broken scan is not treated as 'nothing to scan').{removed} \
                 Fix the advisories database or the image store and retry.",
                &[
                    ("reference", reference),
                    ("e", &e.to_string()),
                    ("removed", removed_note(removed)),
                ],
            )));
        }
    };
    if admission_rejects(worst, &policy) {
        let removed = images.remove(reference).is_ok();
        return Err(Error::Invalid(super::po::tf(
            "image '{reference}' REJECTED by the admission policy: vulnerability >= {policy} \
             (DELONIX_SCAN_ON_PULL).{removed} Fix the image or adjust the policy.",
            &[
                ("reference", reference),
                ("policy", &policy),
                ("removed", removed_note(removed)),
            ],
        )));
    }
    Ok(())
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
    fn admission_rejects_by_severity() {
        // Gate `high`: rejects critical/high, accepts medium/low/nothing.
        assert!(admission_rejects(Some(Severity::Critical), "high"));
        assert!(admission_rejects(Some(Severity::High), "high"));
        assert!(!admission_rejects(Some(Severity::Medium), "high"));
        assert!(!admission_rejects(Some(Severity::Low), "high"));
        assert!(!admission_rejects(None, "high"));
        // `warn` is not a severity → never rejects (only reports).
        assert!(!admission_rejects(Some(Severity::Critical), "warn"));
    }

    #[test]
    fn valid_admission_policy_rejects_unknown_values() {
        // BUG regression guard: a typo like "criticl" (for "critical") used
        // to fall through Severity::parse → admission_rejects returns
        // false → the pull was silently ADMITTED, only warned about after
        // the fact — a misconfigured fail-closed gate degrading to
        // advisory-only. Validating up front turns that into a hard error.
        assert!(valid_admission_policy("warn"));
        assert!(valid_admission_policy("require-sbom"));
        assert!(valid_admission_policy("low"));
        assert!(valid_admission_policy("critical"));
        assert!(valid_admission_policy("crit")); // Severity::parse's own alias
        assert!(!valid_admission_policy("criticl")); // the actual typo this bug was found from
        assert!(!valid_admission_policy(""));
        assert!(valid_admission_policy("Critical")); // Severity::parse lowercases internally
    }

    #[test]
    fn requires_sbom_only_for_the_require_sbom_policy() {
        // `require-sbom` is the only policy that turns "nothing to scan" into a
        // rejection; every other accepted value leaves that outcome benign.
        assert!(requires_sbom("require-sbom"));
        assert!(!requires_sbom("warn"));
        assert!(!requires_sbom("high"));
        assert!(!requires_sbom(""));
        // It is a presence gate, not a severity gate: it never rejects on a
        // found vulnerability (Severity::parse fails → admission_rejects=false).
        assert!(!admission_rejects(Some(Severity::Critical), "require-sbom"));
    }

    #[test]
    fn base_embebida_parseia() {
        // If the embedded placeholder doesn't parse, the whole scan fails silently.
        assert!(AdvisoryDb::load(EMBEDDED_ADVISORIES).is_ok());
    }

    #[test]
    fn is_nothing_to_scan_only_matches_empty_sbom() {
        // BUG regression guard: `admission_scan_on_pull` used to treat EVERY
        // scan failure — not just "this image has no package manager" — as
        // "nothing to scan, allow it". A corrupted advisories.json or an
        // unreadable layer blob is an infrastructure fault, and must NOT take
        // this branch: that would silently disable a "fail-closed GATE" the
        // moment its own database broke.
        assert!(is_nothing_to_scan(
            &delonix_scanner::Error::EmptySbom.into()
        ));
        let bad_json = || serde_json::from_str::<serde_json::Value>("{").unwrap_err();
        assert!(!is_nothing_to_scan(
            &delonix_scanner::Error::AdvisoryDb(bad_json()).into()
        ));
        assert!(!is_nothing_to_scan(
            &delonix_scanner::Error::OsvShape.into()
        ));
        assert!(!is_nothing_to_scan(&Error::NotFound("image x".into())));
    }

    #[test]
    fn a_refused_trust_check_takes_the_pulled_image_back_out() {
        // H24: the refusal stopped the pull, and the image it had stored was
        // still there — the next `run` of that name resolved it locally.
        let dir = tempfile::tempdir().unwrap();
        let images = ImageStore::open(dir.path().join("store")).unwrap();
        let reference = "registry.invalid/app:1";
        images
            .save(&Image {
                id: "sha256:01".into(),
                repo_tags: vec![reference.into()],
                layers: vec!["sha256:aa".into()],
                config: Default::default(),
                created_unix: 1,
            })
            .unwrap();
        let key = dir.path().join("key.pem");
        std::fs::write(&key, "not a key").unwrap();
        let policy = dir.path().join("trust.json");
        std::fs::write(
            &policy,
            serde_json::json!({"rules": [{"repo": "registry.invalid/*", "key": key}]}).to_string(),
        )
        .unwrap();
        let e = admission_trust_at(&images, reference, &policy).unwrap_err();
        assert!(e.to_string().contains("Image removed"), "{e}");
        assert!(
            images.resolve(reference).is_err(),
            "the untrusted image stayed in the store"
        );
    }

    #[test]
    fn removed_note_reflects_whether_the_undo_actually_worked() {
        // BUG regression guard: the rejection/failure messages used to say
        // "Image removed" unconditionally, even when `images.remove`'s
        // result was discarded with `let _ =` and may have failed.
        assert!(removed_note(true).contains("Image removed"));
        assert!(!removed_note(true).contains("NOT"));
        assert!(removed_note(false).contains("NOT"));
        assert!(!removed_note(false).contains("Image removed."));
    }
}
