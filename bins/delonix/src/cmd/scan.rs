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
    let refs = c
        .list_referrers()
        .map_err(|e| only_local(&images, image, e.into()))?;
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

/// The registry's «no such image» about an image the LOCAL store holds, said
/// as what it is. Attestations and signatures live in a registry next to the
/// image, so asking for them on an image that was only built or tagged here
/// reached the registry and printed «it does not exist, or it is private»
/// about an image `image exists` had just confirmed. The class stays «not
/// found» (exit 4, same number) — the registry copy really is absent; only the
/// sentence changes, and it names the next step. Any other failure, and a
/// not-found for an image this store does not hold either, passes through.
pub(crate) fn only_local(images: &ImageStore, image: &str, e: Error) -> Error {
    if e.number() / 1000 != 4 || images.resolve(image).is_err() {
        return e;
    }
    Error::coded(
        e.number(),
        Error::NotFound(super::po::tf(
            "registry copy of {img} — it is only in the local store, and attestations and \
             signatures live in a registry. Push it first (`delonix image push {img} \
             REGISTRY/REPO:TAG`), or `delonix image login <registry>` if it is in a private one.",
            &[("img", image)],
        )),
    )
}

/// What `image provenance` answers for an image that has none cached.
/// NotFound (exit 4), not Invalid (exit 1): the argument is fine and the image
/// is there; what is absent is the provenance, and that is the class a script
/// branches on.
fn no_provenance(image: &str) -> Error {
    Error::NotFound(super::po::tf(
        "provenance cached for '{img}' — build it with `delonix build --provenance` \
         (provenance records the build inputs, so it can only be produced at build time).",
        &[("img", image)],
    ))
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
    let text = std::fs::read_to_string(&path).map_err(|_| no_provenance(image))?;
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
/// What `image scan <image>` was asked for, besides the image.
pub(crate) struct ScanOpts<'a> {
    /// List the SBOM instead of scanning.
    pub sbom: bool,
    pub fail_on: Option<&'a str>,
    pub policy: Option<&'a str>,
    pub compare_to: Option<&'a str>,
    /// Every vulnerability, not the riskiest ten.
    pub all: bool,
    /// Explain this one CVE.
    pub cve: Option<&'a str>,
    pub output: output::OutputFormat,
}

pub(crate) fn cmd_scan(image: &str, opts: ScanOpts) -> Result<()> {
    let ScanOpts {
        sbom,
        fail_on,
        policy: policy_file,
        compare_to,
        all,
        cve,
        output,
    } = opts;
    let json = output == output::OutputFormat::Json;
    if json && (sbom || compare_to.is_some() || cve.is_some()) {
        return Err(Error::Invalid(
            super::po::t(
                "`-o json` is for the scan report; drop `--sbom`, `--compare-to` or `--cve`",
            )
            .into(),
        ));
    }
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
    if let Some(id) = cve {
        return explain_cve(&images, &img, id);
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
    let outcome = scan_report(&images, &img, all, json)?;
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
            let line = output::dim(&super::po::tf(
                if outcome.waived.len() == 1 {
                    "policy waived 1 finding: {ids}"
                } else {
                    "policy waived {n} findings: {ids}"
                },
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
            ));
            // `-o json` keeps stdout to the document alone.
            if json {
                eprintln!("{line}");
            } else {
                println!("{line}");
            }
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
            severity_word(rating(f)),
        ]);
    }
    for f in &diff.removed {
        t.row(vec![
            "- removed".into(),
            f.id.clone(),
            f.package.clone(),
            severity_word(rating(f)),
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
    scan_report(images, image, false, false)
}

/// How many vulnerabilities the dashboard lists before it summarises the rest
/// (`--all` lists them all).
const TOP_ROWS: usize = 10;

/// An EPSS probability at or above this reads as "likely to be exploited".
const EPSS_LIKELY: f32 = 0.10;

/// The exploitation data `scan --update` keeps beside the advisories: CISA's
/// KEV catalogue and the day's EPSS scores, as downloaded.
#[derive(Default)]
struct Intel {
    kev: std::collections::HashMap<String, delonix_scanner::intel::KevEntry>,
    kev_date: Option<String>,
    epss: std::collections::HashMap<String, delonix_scanner::intel::Epss>,
    epss_date: Option<String>,
}

const KEV_FILE: &str = "kev.json";
const EPSS_FILE: &str = "epss.csv.gz";

/// Loads the KEV catalogue whole and the EPSS scores of `ids` only. Missing
/// or unreadable files leave the matching half empty — the report then says
/// nothing about exploitation rather than "not exploited".
fn load_intel(root: &Path, ids: &std::collections::HashSet<&str>) -> Intel {
    use delonix_scanner::intel;
    let mut out = Intel::default();
    if let Some((date, kev)) = std::fs::read(root.join(KEV_FILE))
        .ok()
        .and_then(|b| intel::kev_catalog(&b))
    {
        out.kev = kev;
        out.kev_date = Some(date).filter(|d| !d.is_empty());
    }
    if let Some((date, epss)) = std::fs::read(root.join(EPSS_FILE))
        .ok()
        .and_then(|b| intel::epss_scores(&b, ids))
    {
        out.epss = epss;
        out.epss_date = date;
    }
    out
}

/// One vulnerability as the report shows it: a CVE once, with every package
/// of the image it is in.
struct Row<'a> {
    id: &'a str,
    /// The rating a source gave; `None` when none did (shown as Unknown,
    /// ranked last).
    severity: Option<Severity>,
    /// What `--fail-on` judges: the rating, or the conservative Medium.
    gate: Severity,
    cvss: Option<delonix_scanner::intel::Cvss>,
    epss: Option<delonix_scanner::intel::Epss>,
    kev: Option<&'a delonix_scanner::intel::KevEntry>,
    packages: Vec<&'a str>,
    installed: &'a str,
    fixed: &'a str,
    published: Option<&'a str>,
}

impl Row<'_> {
    fn likely(&self) -> bool {
        self.epss.is_some_and(|e| e.probability >= EPSS_LIKELY)
    }
}

/// The findings grouped by CVE and ranked by RISK: exploited in the wild
/// first (CISA KEV), then likely to be (EPSS), then by severity, probability
/// and score — the order to fix them in, not the alphabet.
fn risk_rows<'a>(findings: &'a [delonix_scanner::Finding], intel: &'a Intel) -> Vec<Row<'a>> {
    let mut rows: Vec<Row<'a>> = Vec::new();
    for f in findings {
        if let Some(r) = rows.iter_mut().find(|r| r.id == f.id) {
            if !r.packages.contains(&f.package.as_str()) {
                r.packages.push(&f.package);
            }
            r.severity = r.severity.max(rating(f));
            r.gate = r.gate.max(f.severity);
            continue;
        }
        rows.push(Row {
            id: &f.id,
            severity: rating(f),
            gate: f.severity,
            cvss: f
                .cvss
                .as_deref()
                .and_then(delonix_scanner::intel::Cvss::parse),
            epss: intel.epss.get(&f.id).copied(),
            kev: intel.kev.get(&f.id),
            packages: vec![&f.package],
            installed: &f.version,
            fixed: &f.fixed,
            published: f.published.as_deref(),
        });
    }
    let p = |r: &Row| r.epss.map_or(0.0, |e| e.probability);
    let s = |r: &Row| r.cvss.as_ref().and_then(|c| c.score).unwrap_or(0.0);
    rows.sort_by(|a, b| {
        b.kev
            .is_some()
            .cmp(&a.kev.is_some())
            .then(b.likely().cmp(&a.likely()))
            .then(b.severity.cmp(&a.severity))
            .then(p(b).total_cmp(&p(a)))
            .then(s(b).total_cmp(&s(a)))
            .then(a.fixed.is_empty().cmp(&b.fixed.is_empty()))
            .then(a.id.cmp(b.id))
    });
    rows
}

/// The rating a source gave the finding, or `None` when none did.
fn rating(f: &delonix_scanner::Finding) -> Option<Severity> {
    (!f.unrated).then_some(f.severity)
}

/// A rating as the report writes it: `High`, or `Unknown` when none exists.
fn severity_word(s: Option<Severity>) -> String {
    s.map_or_else(|| "Unknown".to_string(), |s| format!("{s:?}"))
}

/// `0.6377` → `63.8%`; below 0.1% → `<0.1%`.
fn percent(p: f32) -> String {
    if p < 0.001 {
        "<0.1%".into()
    } else {
        format!("{:.1}%", p * 100.0)
    }
}

/// "1 package" / "3 packages" — two sentences, never `package(s)`. Both
/// literals sit at the call site, where the catalogue gate reads them.
fn count_words(n: usize, one: String, many: String) -> String {
    if n == 1 {
        one
    } else {
        many
    }
}

/// A feed's source as the report names it: the OSV export without the bucket.
fn short_source(s: &str) -> String {
    s.strip_prefix("https://osv-vulnerabilities.storage.googleapis.com/")
        .map(|p| format!("OSV {p}"))
        .unwrap_or_else(|| s.to_string())
}

/// `image scan -o json`: one document, one entry per (CVE, package) — the
/// shape trivy (`-f json`) and grype (`-o json`) give, so the three can be
/// compared field by field (`scripts/scan_parity.py`). Field names are stable
/// and language-independent (ADR-0005); `uncovered` says why the result proves
/// nothing, and is `null` when the database covers the image's release.
fn print_scan_json(
    image: &Image,
    release: Option<&str>,
    packages: usize,
    prov: &Provenance,
    findings: &[delonix_scanner::Finding],
    intel: &Intel,
    uncovered: Option<&str>,
) -> Result<()> {
    use delonix_scanner::intel::Cvss;
    // At the precision the source publishes them: a score has one decimal,
    // EPSS five — an `f32` printed raw reads 9.399999618530273.
    let decimals = |x: f32, d: i32| {
        let k = 10f64.powi(d);
        (f64::from(x) * k).round() / k
    };
    // Riskiest first, as the table: rank the CVEs once, then list each one's
    // packages in that order.
    let order: Vec<&str> = risk_rows(findings, intel).iter().map(|r| r.id).collect();
    let rank = |id: &str| order.iter().position(|o| *o == id).unwrap_or(usize::MAX);
    let mut sorted: Vec<&delonix_scanner::Finding> = findings.iter().collect();
    sorted.sort_by(|a, b| {
        rank(&a.id)
            .cmp(&rank(&b.id))
            .then(a.package.cmp(&b.package))
    });
    let vulns: Vec<serde_json::Value> = sorted
        .iter()
        .map(|f| {
            let cvss = f.cvss.as_deref().and_then(Cvss::parse);
            serde_json::json!({
                "id": f.id,
                "osv_id": f.osv_id.as_deref().unwrap_or(&f.id),
                "package": f.package,
                "installed": f.version,
                "fixed": (!f.fixed.is_empty()).then_some(&f.fixed),
                "severity": rating(f).map_or("unknown".to_string(), |s| format!("{s:?}").to_lowercase()),
                "cvss": cvss.map(|c| serde_json::json!({
                    "version": c.version,
                    "vector": c.vector,
                    "score": c.score.map(|x| decimals(x, 1)),
                })),
                "epss": intel.epss.get(&f.id).map(|e| serde_json::json!({
                    "probability": decimals(e.probability, 5),
                    "percentile": decimals(e.percentile, 5),
                })),
                "kev": intel.kev.get(&f.id).map(|k| serde_json::json!({
                    "date_added": k.date_added,
                    "ransomware": k.ransomware,
                })),
                "published": f.published,
            })
        })
        .collect();
    let sources: Vec<&str> = if prov.feeds.is_empty() {
        vec![prov.label.as_str()]
    } else {
        prov.feeds.iter().map(|f| f.source.as_str()).collect()
    };
    let doc = serde_json::json!({
        "image": image.id,
        "release": release,
        "packages": packages,
        "uncovered": uncovered,
        "sources": sources,
        "kev_catalogue": intel.kev_date,
        "epss_scores": intel.epss_date,
        "vulnerabilities": vulns,
    });
    println!("{}", serde_json::to_string_pretty(&doc)?);
    Ok(())
}

/// The dashboard. `all` lists every vulnerability instead of the riskiest.
fn scan_report(images: &ImageStore, image: &Image, all: bool, json: bool) -> Result<ScanOutcome> {
    // The text report prints only for `-o table`; the coverage verdict and the
    // warnings (stderr) are the same for both, so `-o json` cannot be "clean"
    // where the table says "not checked".
    macro_rules! say {
        ($($t:tt)*) => {
            if !json {
                println!($($t)*);
            }
        };
    }
    let (sbom, release) = delonix_scanner::extract_sbom_with_release(images, image)?;
    let (db, prov) = load_advisories()?;
    let findings = db.scan(&sbom, release.as_deref());
    let ids: std::collections::HashSet<&str> = findings.iter().map(|f| f.id.as_str()).collect();
    let intel = load_intel(&state_root(), &ids);
    let rows = risk_rows(&findings, &intel);
    let distro_pkgs = sbom.iter().any(|p| {
        matches!(
            p.ecosystem,
            delonix_scanner::Ecosystem::Apk | delonix_scanner::Ecosystem::Dpkg
        )
    });
    let coverage = release.as_deref().map(|r| db.release_count(r));

    // ---- the summary: what the image carries, in one line each --------------
    say!(
        "{}",
        output::bold(&format!("Vulnerability Scan · {}", image.short_id()))
    );
    let mut what = Vec::new();
    if let Some(r) = &release {
        what.push(r.clone());
    }
    what.push({
        let n = sbom.len();
        let ns = n.to_string();
        count_words(
            n,
            super::po::tf("{n} package", &[("n", &ns)]),
            super::po::tf("{n} packages", &[("n", &ns)]),
        )
    });
    if !rows.is_empty() {
        let fixable = rows.iter().filter(|r| !r.fixed.is_empty()).count();
        let mut v = {
            let n = rows.len();
            let ns = n.to_string();
            count_words(
                n,
                super::po::tf("{n} vulnerability", &[("n", &ns)]),
                super::po::tf("{n} vulnerabilities", &[("n", &ns)]),
            )
        };
        if fixable > 0 {
            v.push_str(&super::po::tf(
                ", {n} with a fix",
                &[("n", &fixable.to_string())],
            ));
        }
        what.push(v);
    }
    say!("  {}", what.join(" · "));
    if !rows.is_empty() {
        let count = |sev: Option<Severity>| rows.iter().filter(|r| r.severity == sev).count();
        say!(
            "  {}",
            sev_line(
                count(Some(Severity::Critical)),
                count(Some(Severity::High)),
                count(Some(Severity::Medium)),
                count(Some(Severity::Low)),
                count(None),
            )
        );
        let kev = rows.iter().filter(|r| r.kev.is_some()).count();
        let likely = rows
            .iter()
            .filter(|r| r.kev.is_none() && r.likely())
            .count();
        let mut risk = Vec::new();
        if kev > 0 {
            risk.push(super::po::tf(
                "{n} exploited in the wild (CISA KEV)",
                &[("n", &kev.to_string())],
            ));
        }
        if likely > 0 {
            risk.push(super::po::tf(
                "{n} likely to be exploited (EPSS ≥ 10%)",
                &[("n", &likely.to_string())],
            ));
        }
        if !risk.is_empty() {
            let line = format!("⚠ {}", risk.join(" · "));
            say!(
                "  {}",
                if output::color_enabled() {
                    format!("{}{line}{}", output::color::RED, output::color::RESET)
                } else {
                    line
                }
            );
        }
    }

    // HONEST provenance: without this, a "no vulnerabilities" against the placeholder
    // database looked like a clean bill of health — a false guarantee. One line:
    // where the data comes from, what it covers, and how current each part is.
    let feed_of_release = release
        .as_deref()
        .and_then(|r| prov.feeds.iter().find(|f| f.releases.contains_key(r)));
    let mut source = vec![if prov.feeds.is_empty() {
        prov.label.clone()
    } else {
        prov.feeds
            .iter()
            .map(|f| short_source(&f.source))
            .collect::<Vec<_>>()
            .join(", ")
    }];
    if let (Some(r), Some(n)) = (release.as_deref(), coverage.filter(|&n| n > 0)) {
        source.push(super::po::tf(
            "{n} advisories for {release}",
            &[("n", &n.to_string()), ("release", r)],
        ));
        if let Some(date) = feed_of_release
            .and_then(|f| f.newest_modified.as_deref())
            .and_then(|m| m.get(..10))
        {
            source.push(super::po::tf("newest record {date}", &[("date", date)]));
        }
    } else {
        source.push({
            let n = db.len();
            let ns = n.to_string();
            count_words(
                n,
                super::po::tf("{n} advisory", &[("n", &ns)]),
                super::po::tf("{n} advisories", &[("n", &ns)]),
            )
        });
    }
    if let Some(d) = &intel.kev_date {
        source.push(format!("KEV {d}"));
    }
    if let Some(d) = &intel.epss_date {
        source.push(format!("EPSS {d}"));
    }
    say!(
        "  {}",
        output::dim(&super::po::tf(
            "database: {what}",
            &[("what", &source.join(" · "))]
        ))
    );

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

    if !findings.is_empty() && intel.kev_date.is_none() && intel.epss_date.is_none() {
        say!(
            "  {}",
            output::dim(super::po::t(
                "no exploitation data yet — `delonix image scan --update` adds whether each one is exploited (CISA KEV) or likely to be (EPSS)"
            ))
        );
    }

    if findings.is_empty() {
        if prov.placeholder {
            say!(
                "  {}",
                output::dim(super::po::t(
                    "no matches in the placeholder database (not conclusive)"
                ))
            );
        } else if let Some(why) = &uncovered {
            say!(
                "  ✘ {}",
                super::po::tf("not checked: {why} (not a clean result)", &[("why", why)])
            );
        } else {
            say!("  ✔ {}", super::po::t("no known vulnerabilities"));
        }
        if json {
            print_scan_json(
                image,
                release.as_deref(),
                sbom.len(),
                &prov,
                &findings,
                &intel,
                uncovered.as_deref(),
            )?;
        }
        return Ok(ScanOutcome {
            worst: None,
            uncovered,
        });
    }

    // ---- the vulnerabilities, riskiest first ---------------------------------
    say!();
    let mut t = output::Table::new(&[
        "CVE",
        "SEVERITY",
        "CVSS",
        "EPSS",
        "KEV",
        "PACKAGE",
        "INSTALLED",
        "FIXED",
        "PUBLISHED",
    ])
    .right_align(2)
    .right_align(3);
    let shown = if all {
        rows.len()
    } else {
        rows.len().min(TOP_ROWS)
    };
    for r in &rows[..shown] {
        let packages = match r.packages.as_slice() {
            [one] => one.to_string(),
            [a, b] => format!("{a}, {b}"),
            [a, rest @ ..] => format!("{a} +{}", rest.len()),
            [] => String::new(),
        };
        t.row(vec![
            r.id.to_string(),
            severity_word(r.severity),
            r.cvss
                .as_ref()
                .and_then(|c| c.score)
                .map(|s| format!("{s:.1}"))
                .unwrap_or_else(|| "-".into()),
            r.epss
                .map(|e| percent(e.probability))
                .unwrap_or_else(|| "-".into()),
            if r.kev.is_some() {
                super::po::t("yes").to_string()
            } else {
                "-".into()
            },
            packages,
            r.installed.to_string(),
            if r.fixed.is_empty() {
                super::po::t("(no fix yet)").to_string()
            } else {
                r.fixed.to_string()
            },
            r.published.unwrap_or("-").to_string(),
        ]);
    }
    if !json {
        t.drop_uninformative().print();
    }
    let rest = &rows[shown..];
    let hint =
        super::po::t("`--cve <id>` explains one: exploitation, who reported it, impact, fix");
    if rest.is_empty() {
        say!("  {}", output::dim(hint));
    } else {
        let unfixed = rest.iter().filter(|r| r.fixed.is_empty()).count();
        let more = if unfixed > 0 {
            super::po::tf(
                "+ {n} more, {u} of them with no fix yet — `--all` lists every one",
                &[("n", &rest.len().to_string()), ("u", &unfixed.to_string())],
            )
        } else {
            super::po::tf(
                "+ {n} more — `--all` lists every one",
                &[("n", &rest.len().to_string())],
            )
        };
        say!("  {}", output::dim(&more));
        say!("  {}", output::dim(hint));
    }
    let worst = rows.iter().map(|r| r.gate).max();
    if json {
        print_scan_json(
            image,
            release.as_deref(),
            sbom.len(),
            &prov,
            &findings,
            &intel,
            uncovered.as_deref(),
        )?;
    }
    Ok(ScanOutcome { worst, uncovered })
}

/// `CRITICAL 9   HIGH 61 …` — only the levels present. UNKNOWN counts the
/// vulnerabilities no source rated (`--fail-on` judges them as Medium).
fn sev_line(crit: usize, high: usize, med: usize, low: usize, unknown: usize) -> String {
    let parts = [
        ("\x1b[1;31m", "CRITICAL", crit),
        ("\x1b[31m", "HIGH", high),
        ("\x1b[33m", "MEDIUM", med),
        ("\x1b[36m", "LOW", low),
        ("\x1b[2m", "UNKNOWN", unknown),
    ];
    parts
        .iter()
        .filter(|(_, _, n)| *n > 0)
        .map(|(c, name, n)| {
            if output::color_enabled() {
                format!("{c}●\x1b[0m {name} {n}")
            } else {
                format!("{name} {n}")
            }
        })
        .collect::<Vec<_>>()
        .join("   ")
}

/// How long a cached CVE record is trusted before cve.org is asked again.
const CVE_RECORD_MAX_AGE_DAYS: u64 = 7;

/// The CVE record of `id`: from the cache under `<root>/cve-records/` while it
/// is fresh, else from cve.org (and cached), else the stale copy if the
/// network fails. `None` when there is neither.
fn cve_record(root: &Path, id: &str) -> Option<delonix_scanner::intel::CveRecord> {
    use delonix_scanner::intel;
    let dir = root.join("cve-records");
    // The id becomes a file name: only what a CVE id is made of.
    if !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return None;
    }
    let path = dir.join(format!("{id}.json"));
    let fresh = std::fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age.as_secs() < CVE_RECORD_MAX_AGE_DAYS * 86_400);
    if fresh {
        if let Some(r) = std::fs::read(&path)
            .ok()
            .and_then(|b| intel::cve_record(&b))
        {
            return Some(r);
        }
    }
    match delonix_oci::http_get(&intel::cve_record_url(id)) {
        Ok(bytes) => {
            let rec = intel::cve_record(&bytes);
            if rec.is_some() {
                let _ = std::fs::create_dir_all(&dir);
                let _ = std::fs::write(&path, &bytes);
            }
            rec
        }
        Err(_) => std::fs::read(&path)
            .ok()
            .and_then(|b| intel::cve_record(&b)),
    }
}

/// One of the values CISA's SSVC writes (`yes`/`no`, `total`/`partial`), in
/// the operator's language; anything else as written.
fn ssvc_word(v: &str) -> &str {
    match v {
        "yes" => super::po::t("yes"),
        "no" => super::po::t("no"),
        "total" => super::po::t("total"),
        "partial" => super::po::t("partial"),
        other => other,
    }
}

/// "If not fixed": what an attacker needs and what they get, from the CVSS
/// vector — in words, not metric letters.
fn impact_words(c: &delonix_scanner::intel::Cvss) -> String {
    let who = match c.attack_vector {
        'N' => super::po::t("anyone who can reach it over the network"),
        'A' => super::po::t("anyone on the same network segment"),
        'L' => super::po::t("anyone who can run code on the machine"),
        _ => super::po::t("anyone with physical access to the machine"),
    };
    let account = match c.privileges {
        'N' => super::po::t("without an account"),
        'L' => super::po::t("with an ordinary account"),
        _ => super::po::t("with an administrator account"),
    };
    let mut effects: Vec<&str> = Vec::new();
    match c.confidentiality {
        'H' => effects.push(super::po::t("read any data it holds")),
        'L' => effects.push(super::po::t("read some data")),
        _ => {}
    }
    match c.integrity {
        'H' => effects.push(super::po::t("change any data")),
        'L' => effects.push(super::po::t("change some data")),
        _ => {}
    }
    match c.availability {
        'H' => effects.push(super::po::t("take the service down")),
        'L' => effects.push(super::po::t("slow the service down")),
        _ => {}
    }
    let can = match effects.split_last() {
        None => super::po::t("gains nothing directly measurable").to_string(),
        Some((last, [])) => super::po::tf("can {a}", &[("a", last)]),
        Some((last, rest)) => {
            super::po::tf("can {a} and {b}", &[("a", &rest.join(", ")), ("b", last)])
        }
    };
    let mut s = format!("{who}, {account}, {can}");
    if c.user_interaction != 'N' {
        s.push_str(&format!(
            " · {}",
            super::po::t("only if a user is led to act")
        ));
    }
    if c.complexity == 'H' {
        s.push_str(&format!(
            " · {}",
            super::po::t("only under specific conditions")
        ));
    }
    s
}

/// `image scan <image> --cve <id>` — one vulnerability in full: is it being
/// exploited, who found and published it, what it does if left alone, where it
/// is in this image and what fixes it.
fn explain_cve(images: &ImageStore, image: &Image, id: &str) -> Result<()> {
    use delonix_scanner::intel;
    let id = id.trim().to_ascii_uppercase();
    let (sbom, release) = delonix_scanner::extract_sbom_with_release(images, image)?;
    let (db, _prov) = load_advisories()?;
    let findings: Vec<_> = db
        .scan(&sbom, release.as_deref())
        .into_iter()
        .filter(|f| f.id == id || f.osv_id.as_deref() == Some(id.as_str()))
        .collect();
    let root = state_root();
    let ids: std::collections::HashSet<&str> = [id.as_str()].into();
    let facts = load_intel(&root, &ids);
    let record = cve_record(&root, &id);
    let kev = facts.kev.get(&id);
    let epss = facts.epss.get(&id);
    let cvss = findings
        .iter()
        .find_map(|f| f.cvss.clone())
        .or_else(|| record.as_ref().and_then(|r| r.cvss.clone()))
        .and_then(|v| intel::Cvss::parse(&v));

    // Heading: the id, how severe, whether it is exploited.
    let mut head = vec![id.clone()];
    // The distribution's rating; else the CVSS's (cve.org may score what
    // the feed did not); else said to be unknown.
    let sev = findings
        .iter()
        .filter_map(rating)
        .max()
        .or_else(|| cvss.as_ref().and_then(|c| c.severity()));
    if sev.is_some() || !findings.is_empty() {
        head.push(severity_word(sev));
    }
    if let Some(score) = cvss.as_ref().and_then(|c| c.score) {
        head.push(format!("CVSS {score:.1}"));
    }
    if kev.is_some() || record.as_ref().and_then(|r| r.exploitation.as_deref()) == Some("active") {
        head.push(super::po::t("exploited in the wild").to_string());
    }
    println!("{}", output::bold(&head.join(" · ")));
    if let Some(title) = record.as_ref().and_then(|r| r.title.as_deref()) {
        println!("  {title}");
    }
    let description = record
        .as_ref()
        .and_then(|r| r.description.clone())
        .or_else(|| findings.first().map(|f| f.summary.clone()))
        .filter(|d| !d.is_empty());
    if let Some(d) = description {
        println!("  {}", output::dim(&output::truncate(&d, 400)));
    }
    println!();

    let mut d = output::Describe::new();
    // Exploitation: CISA's catalogue is proof; SSVC is CISA's judgement; EPSS
    // the probability. Each said only when known.
    let mut exploitation = Vec::new();
    if let Some(k) = kev {
        let mut s = super::po::tf(
            "ACTIVE — in CISA's catalogue of exploited vulnerabilities since {date}",
            &[("date", &k.date_added)],
        );
        if k.ransomware {
            s.push_str(&format!(
                " · {}",
                super::po::t("used in ransomware campaigns")
            ));
        }
        exploitation.push(s);
    } else if let Some(e) = record.as_ref().and_then(|r| r.exploitation.as_deref()) {
        exploitation.push(match e {
            "active" => super::po::t("ACTIVE, according to CISA").to_string(),
            "poc" => super::po::t("a public proof of concept exists (CISA)").to_string(),
            "none" => super::po::t("no known exploitation (CISA)").to_string(),
            other => other.to_string(),
        });
    }
    if let Some(e) = epss {
        exploitation.push(super::po::tf(
            "EPSS {p} chance of exploitation in the next 30 days (higher than {pc} of all CVEs)",
            &[
                ("p", &percent(e.probability)),
                ("pc", &percent(e.percentile)),
            ],
        ));
    }
    if let Some(r) = &record {
        let mut ssvc = Vec::new();
        if let Some(a) = &r.automatable {
            ssvc.push(super::po::tf("automatable: {v}", &[("v", ssvc_word(a))]));
        }
        if let Some(ti) = &r.technical_impact {
            ssvc.push(super::po::tf(
                "technical impact: {v}",
                &[("v", ssvc_word(ti))],
            ));
        }
        if !ssvc.is_empty() {
            exploitation.push(format!("CISA SSVC — {}", ssvc.join(", ")));
        }
    }
    if exploitation.is_empty() {
        exploitation.push(super::po::t("no record of exploitation").to_string());
    }
    d.field(super::po::t("Exploitation"), &exploitation[0]);
    for e in &exploitation[1..] {
        d.item(format!("{:w$}{e}", "", w = 14));
    }

    // When and by whom.
    let published = record
        .as_ref()
        .and_then(|r| r.published.clone())
        .or_else(|| findings.iter().find_map(|f| f.published.clone()));
    match (published, record.as_ref().and_then(|r| r.assigner.clone())) {
        (Some(p), Some(a)) => d.field(
            super::po::t("Published"),
            super::po::tf(
                "{date}, by {cna} (the CNA that assigned it)",
                &[("date", &p), ("cna", &a)],
            ),
        ),
        (Some(p), None) => d.field(super::po::t("Published"), p),
        (None, Some(a)) => d.field(
            super::po::t("Published"),
            super::po::tf("by {cna}", &[("cna", &a)]),
        ),
        (None, None) => &mut d,
    };
    if let Some(r) = &record {
        if let Some((first, rest)) = r.credits.split_first() {
            d.field(super::po::t("Reported by"), first);
            for c in rest {
                d.item(format!("{:w$}{c}", "", w = 14));
            }
        }
        if !r.timeline.is_empty() {
            let line = r
                .timeline
                .iter()
                .map(|(t, v)| format!("{t} {v}"))
                .collect::<Vec<_>>()
                .join(" · ");
            d.field(super::po::t("Timeline"), line);
        }
    }

    // What it does if left alone.
    if let Some(c) = &cvss {
        d.field(super::po::t("If not fixed"), impact_words(c));
    }
    if let Some(r) = &record {
        if !r.cwe.is_empty() {
            d.field(super::po::t("Weakness"), r.cwe.join(", "));
        }
    }

    // Where it is, and what fixes it.
    if findings.is_empty() {
        d.field(
            super::po::t("In this image"),
            super::po::t("not found — no package of this image is affected"),
        );
    } else {
        let here = findings
            .iter()
            .map(|f| format!("{} {}", f.package, f.version))
            .collect::<Vec<_>>()
            .join(", ");
        d.field(super::po::t("In this image"), here);
        let fixes: Vec<&str> = {
            let mut v: Vec<&str> = findings
                .iter()
                .map(|f| f.fixed.as_str())
                .filter(|f| !f.is_empty())
                .collect();
            v.dedup();
            v
        };
        let fix = match (fixes.as_slice(), release.as_deref()) {
            ([], _) => super::po::t("none yet — the distribution has not released one").to_string(),
            (f, Some(r)) => super::po::tf(
                "{version} ({release}) — rebuild on an updated base image, or upgrade the package",
                &[("version", &f.join(", ")), ("release", r)],
            ),
            (f, None) => f.join(", "),
        };
        d.field(super::po::t("Fix"), fix);
    }

    // Where to read more: the record, the distribution's tracker, OSV.
    let mut sources = vec![format!("https://www.cve.org/CVERecord?id={id}")];
    match release.as_deref().and_then(|r| r.split(':').next()) {
        Some("Debian") => sources.push(format!("https://security-tracker.debian.org/tracker/{id}")),
        Some("Alpine") => sources.push(format!("https://security.alpinelinux.org/vuln/{id}")),
        Some("Ubuntu") => sources.push(format!("https://ubuntu.com/security/{id}")),
        _ => {}
    }
    if let Some(osv) = findings.iter().find_map(|f| f.osv_id.as_deref()) {
        sources.push(format!("https://osv.dev/vulnerability/{osv}"));
    }
    d.field(super::po::t("Sources"), &sources[0]);
    for s in &sources[1..] {
        d.item(format!("{:w$}{s}", "", w = 14));
    }
    d.print();
    if record.is_none() {
        println!(
            "  {}",
            output::dim(super::po::t(
                "cve.org could not be reached and nothing is cached: who reported it and CISA's assessment are missing"
            ))
        );
    }
    Ok(())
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
    sync_intel(images.root());
    Ok(())
}

/// Fetches what says whether a vulnerability is exploited — CISA's KEV
/// catalogue and the day's EPSS scores — and keeps them as downloaded, once
/// each is proven readable. A failure only warns: the advisories are synced,
/// and the report then says nothing about exploitation instead of failing.
fn sync_intel(root: &Path) {
    use delonix_scanner::intel;
    let kev = delonix_oci::http_get_feed(intel::KEV_URL)
        .map_err(|e| e.to_string())
        .and_then(|b| {
            let (date, cat) =
                intel::kev_catalog(&b).ok_or_else(|| "not the KEV catalogue".to_string())?;
            std::fs::write(root.join(KEV_FILE), &b).map_err(|e| e.to_string())?;
            Ok((date, cat.len()))
        });
    match kev {
        Ok((date, n)) => println!(
            "{}",
            super::po::tf(
                "exploited in the wild (CISA KEV): {n} CVEs, catalogue of {date}",
                &[("n", &n.to_string()), ("date", &date)],
            )
        ),
        Err(e) => output::warn(&super::po::tf(
            "could not fetch CISA's KEV catalogue ({e}) — the report will not say which vulnerabilities are exploited in the wild",
            &[("e", &e)],
        )),
    }
    let none = std::collections::HashSet::new();
    let epss = delonix_oci::http_get_feed(intel::EPSS_URL)
        .map_err(|e| e.to_string())
        .and_then(|b| {
            let (date, _) =
                intel::epss_scores(&b, &none).ok_or_else(|| "not an EPSS file".to_string())?;
            std::fs::write(root.join(EPSS_FILE), &b).map_err(|e| e.to_string())?;
            Ok(date.unwrap_or_default())
        });
    match epss {
        Ok(date) => println!(
            "{}",
            super::po::tf(
                "exploit probability (EPSS): scores of {date}",
                &[("date", &date)],
            )
        ),
        Err(e) => output::warn(&super::po::tf(
            "could not fetch the EPSS scores ({e}) — the report will not say how likely each vulnerability is to be exploited",
            &[("e", &e)],
        )),
    }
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
        let date = newest.get(..10).unwrap_or(newest);
        let w = parsed.withdrawn.to_string();
        let line = match parsed.withdrawn {
            0 => super::po::tf("newest record {date}", &[("date", date)]),
            1 => super::po::tf(
                "newest record {date} · 1 withdrawn record skipped",
                &[("date", date)],
            ),
            _ => super::po::tf(
                "newest record {date} · {w} withdrawn records skipped",
                &[("date", date), ("w", &w)],
            ),
        };
        eprintln!("  {line}");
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
fn remove_rejected(images: &ImageStore, reference: &str) -> bool {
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

/// The repo part of `reference`: `host:port/repo:tag` → `host:port/repo`. The
/// ':' inside host:port is BEFORE the last '/', so only the trailing ':tag' or
/// '@digest' (after the last '/') is dropped.
fn repo_of(reference: &str) -> String {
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
/// with the `:tag`/`@digest` dropped so a trust rule names the repo, not a tag).
/// A single trailing `*` is a prefix wildcard (`ghcr.io/ngolacloud/*`); anything
/// else is an exact match. Pure, so the trust-policy matching is unit-testable
/// without a registry.
fn repo_matches(pattern: &str, reference: &str) -> bool {
    let repo = repo_of(reference);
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
            let removed = remove_rejected(images, reference);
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
///
/// It may ask the operator a question (an image the scan has no data for), so
/// it is for a CLI process. A server answering a request uses
/// [`admit_pulled_unattended`].
pub(crate) fn admit_pulled(images: &ImageStore, reference: &str, img: &Image) -> Result<()> {
    admission_trust_on_pull(images, reference)?;
    admission_scan_on_pull(images, reference, img, true)
}

/// [`admit_pulled`] for a process serving requests, the Docker API: it never
/// asks. Started from a terminal, that server's stdin is still a TTY, and a
/// question there would hang the request until someone typed into the server's
/// window.
pub(crate) fn admit_pulled_unattended(
    images: &ImageStore,
    reference: &str,
    img: &Image,
) -> Result<()> {
    admission_trust_on_pull(images, reference)?;
    admission_scan_on_pull(images, reference, img, false)
}

/// What the admission gate does with a scan that could not look: the
/// advisories database holds nothing for the image's release, the release is
/// unknown, or the feed is frozen. "No vulnerabilities" from such a scan means
/// nothing, so a gate does not pass it on its own.
#[derive(Debug, PartialEq, Eq)]
enum Uncovered {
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

/// The decision for [`Uncovered`], pure so it is testable without an image
/// store or a terminal. `accepted` is `DELONIX_SCAN_ACCEPT_UNCOVERED`: image
/// patterns separated by commas or spaces, each matching the way a trust rule
/// does (`alpine`, `ghcr.io/org/*`, `*`) or naming one exact reference
/// (`alpine:3.24` accepts that tag and no other).
fn uncovered_verdict(
    policy: &str,
    reference: &str,
    accepted: Option<&str>,
    can_ask: bool,
) -> Uncovered {
    if Severity::parse(policy).is_none() {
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

/// `true` for the answers that mean yes, in the two languages the catalog
/// speaks. Anything else, an empty line included, is no: the safe answer to
/// "use an image nobody could check" is the one that takes no keystroke.
fn answered_yes(answer: &str) -> bool {
    matches!(
        answer.trim().to_lowercase().as_str(),
        "y" | "yes" | "s" | "sim"
    )
}

/// Asks on stderr and reads the answer from stdin. Only called when both are a
/// terminal.
fn ask_operator(question: &str) -> bool {
    use std::io::Write as _;
    eprint!("{question} ");
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer).is_ok() && answered_yes(&answer)
}

/// `true` when someone can answer a question: stdin AND stderr are a terminal.
fn operator_at_terminal() -> bool {
    use std::io::IsTerminal as _;
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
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
///
/// A severity gate also refuses an image the scan has NO DATA for (see
/// [`Uncovered`]): it used to admit it, because "0 vulnerabilities" against a
/// database with nothing for that release passed the threshold. The operator
/// decides whether to use it anyway: asked when `may_ask` and a terminal is
/// there, else by naming it in `DELONIX_SCAN_ACCEPT_UNCOVERED`.
pub fn admission_scan_on_pull(
    images: &ImageStore,
    reference: &str,
    img: &Image,
    may_ask: bool,
) -> Result<()> {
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
    //
    // The refused image is taken back like any other: it used to stay in the
    // store, so the next `run` found it local and started it with no pull and
    // no gate (measured 2026-12-10).
    if !valid_admission_policy(&policy) {
        let removed = remove_rejected(images, reference);
        return Err(Error::Invalid(super::po::tf(
            "DELONIX_SCAN_ON_PULL='{policy}' invalid (warn|low|medium|high|critical) — \
             refused (the policy is a fail-closed gate; an unknown value is not treated \
             as 'no policy').{removed}",
            &[("policy", &policy), ("removed", removed_note(removed))],
        )));
    }
    eprintln!(
        "{}",
        super::po::tf(
            "→ admission policy: CVE scan of '{reference}' (DELONIX_SCAN_ON_PULL={policy})…",
            &[("reference", reference), ("policy", &policy)],
        )
    );
    let outcome = match scan_image(images, img) {
        Ok(o) => o,
        // No package manager this scanner reads (scratch/distroless) — nothing
        // to scan. Under `require-sbom` that is itself the rejection reason
        // (fail-closed GATE); under every other policy it is benign — warn and
        // let the pull through.
        Err(e) if is_nothing_to_scan(&e) => {
            if requires_sbom(&policy) {
                let removed = remove_rejected(images, reference);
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
            let removed = remove_rejected(images, reference);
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
    // A finding at or above the threshold refuses even on partial data (a
    // frozen feed still knows old CVEs), so it is judged first.
    if admission_rejects(outcome.worst, &policy) {
        let removed = remove_rejected(images, reference);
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
    let Some(why) = outcome.uncovered else {
        return Ok(());
    };
    let accepted = std::env::var("DELONIX_SCAN_ACCEPT_UNCOVERED").ok();
    let can_ask = may_ask && operator_at_terminal();
    let admitted = match uncovered_verdict(&policy, reference, accepted.as_deref(), can_ask) {
        Uncovered::NotJudged => return Ok(()),
        Uncovered::Accepted(pattern) => {
            output::warn(&super::po::tf(
                "'{reference}' admitted without vulnerability data ({why}): the risk was \
                 accepted in DELONIX_SCAN_ACCEPT_UNCOVERED ({pattern}).",
                &[
                    ("reference", reference),
                    ("why", &why),
                    ("pattern", &pattern),
                ],
            ));
            return Ok(());
        }
        Uncovered::Ask => {
            output::warn(&super::po::tf(
                "there is no vulnerability data for '{reference}': {why}. The scan cannot \
                 tell whether the image carries known CVEs, so its \"0 vulnerabilities\" \
                 means nothing (DELONIX_SCAN_ON_PULL={policy}).",
                &[("reference", reference), ("why", &why), ("policy", &policy)],
            ));
            ask_operator(super::po::t("Use it anyway, accepting the risk? [y/N]"))
        }
        Uncovered::Refuse => false,
    };
    if admitted {
        output::warn(&super::po::tf(
            "'{reference}' admitted without vulnerability data, at your request. To accept \
             it without being asked: DELONIX_SCAN_ACCEPT_UNCOVERED={repo}",
            &[("reference", reference), ("repo", &repo_of(reference))],
        ));
        return Ok(());
    }
    let removed = remove_rejected(images, reference);
    Err(Error::Invalid(super::po::tf(
        "image '{reference}' REJECTED by the admission policy: {why}, so the scan cannot \
         tell whether it carries known CVEs (DELONIX_SCAN_ON_PULL={policy}).{removed} Sync \
         the feed (`delonix image scan --update`) and pull again, or accept the risk for \
         this image with DELONIX_SCAN_ACCEPT_UNCOVERED={repo}",
        &[
            ("reference", reference),
            ("why", &why),
            ("policy", &policy),
            ("removed", removed_note(removed)),
            ("repo", &repo_of(reference)),
        ],
    )))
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
    fn a_severity_gate_does_not_pass_an_image_it_has_no_data_for() {
        // The hole this closes: "0 vulnerabilities" against a database with
        // nothing for the image's release passed `high`. Nobody accepted it
        // and nobody can be asked: refused.
        assert_eq!(
            uncovered_verdict("high", "ubuntu:24.04", None, false),
            Uncovered::Refuse
        );
        // Someone at a terminal is asked instead of refused outright.
        assert_eq!(
            uncovered_verdict("high", "ubuntu:24.04", None, true),
            Uncovered::Ask
        );
        // Every threshold is a gate, `low` as much as `critical`.
        for p in ["low", "medium", "critical"] {
            assert_eq!(
                uncovered_verdict(p, "ubuntu:24.04", None, false),
                Uncovered::Refuse,
                "{p}"
            );
        }
    }

    #[test]
    fn policies_that_do_not_judge_vulnerabilities_leave_missing_data_alone() {
        // `warn` only reports; `require-sbom` asks for an inventory, which this
        // image has. Neither turns missing CVE data into a refusal.
        for p in ["warn", "require-sbom"] {
            assert_eq!(
                uncovered_verdict(p, "ubuntu:24.04", None, false),
                Uncovered::NotJudged,
                "{p}"
            );
        }
    }

    #[test]
    fn accepting_the_risk_names_the_image_it_covers_and_no_other() {
        let v = |accepted: &str, reference: &str| {
            uncovered_verdict("high", reference, Some(accepted), false)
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

    #[test]
    fn only_an_explicit_yes_uses_an_image_nobody_could_check() {
        for yes in ["y", "Y", "yes", "s", "sim", "SIM", " s\n"] {
            assert!(answered_yes(yes), "{yes:?}");
        }
        // Enter alone is no: the safe answer takes no keystroke.
        for no in ["", "\n", "n", "nao", "não", "no", "ys", "maybe"] {
            assert!(!answered_yes(no), "{no:?}");
        }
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
        // `ubuntu:latest` was there before this pull: its name stays, and with
        // it the image, which the refusal did not admit in the first place.
        let pin = format!("ubuntu@sha256:{}", "16".repeat(32));
        let (_dir, images, _id) = store_with(&["ubuntu:latest", "ubuntu:24.04", &pin]);
        assert!(remove_rejected(&images, "ubuntu:24.04"));
        assert!(images.resolve("ubuntu:24.04").is_err());
        assert!(images.resolve("ubuntu:latest").is_ok());
        // Nothing to take back reports so, and the message then says it.
        assert!(!remove_rejected(&images, "redis:7"));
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
    #[test]
    fn an_image_without_provenance_is_not_found_not_an_invalid_argument() {
        // Measured on 2026-12-08: DX-1000 «invalid argument», exit 1.
        let e = no_provenance("local/app:1");
        super::super::util::assert_reads_as_a_noun(&e);
        assert!(e.to_string().contains("local/app:1"), "{e}");
    }

    /// The registry's two not-found answers, as the oci crate converts them.
    fn registry_not_found() -> [Error; 2] {
        [
            delonix_oci::Error::NotVisible(
                "image local/app — it does not exist, or it is private".into(),
            )
            .into(),
            delonix_oci::Error::NoSuchImage("local/app:1".into()).into(),
        ]
    }

    #[test]
    fn a_local_only_image_is_told_to_push_not_that_it_does_not_exist() {
        let (_dir, images, _id) = store_with(&["local/app:1"]);
        for e in registry_not_found() {
            let number = e.number();
            let said = only_local(&images, "local/app:1", e);
            super::super::util::assert_reads_as_a_noun(&said);
            assert_eq!(said.number(), number, "the dictionary number moved");
            let text = said.to_string();
            assert!(!text.contains("no such image"), "{text}");
            assert!(text.contains("only in the local store"), "{text}");
            assert!(text.contains("delonix image push local/app:1"), "{text}");
        }
    }

    #[test]
    fn the_registry_answer_stands_when_the_store_lacks_the_image_or_it_is_not_a_not_found() {
        let (_dir, images, _id) = store_with(&["local/app:1"]);
        // Not here either: the registry's sentence is the right one.
        for e in registry_not_found() {
            let before = e.to_string();
            assert_eq!(only_local(&images, "other/app:1", e).to_string(), before);
        }
        // Here, but the registry failed for another reason: not rewritten.
        let e: Error = delonix_oci::Error::Registry("HTTP 500 at u".into()).into();
        let said = only_local(&images, "local/app:1", e);
        assert_eq!(super::super::exitcode::for_error(&said), 1);
        assert!(said.to_string().contains("HTTP 500"), "{said}");
    }
}
