//! What a CVE means for whoever runs the image: how severe it is (CVSS), whether
//! it is being exploited (CISA KEV, CISA's SSVC), how likely it is to be (EPSS),
//! and who found and published it (the CVE record at cve.org).
//!
//! Every function here is pure — bytes in, facts out — so the parsing is tested
//! without the network; `image scan` does the fetching and the caching.
//!
//! The sources, all public and keyless:
//! - CVSS: the vector the OSV record carries (`severity[]`), scored here.
//! - KEV: <https://www.cisa.gov/sites/default/files/feeds/known_exploited_vulnerabilities.json>
//! - EPSS: <https://epss.empiricalsecurity.com/epss_scores-current.csv.gz>
//! - CVE record: <https://cveawg.mitre.org/api/cve/CVE-…> (CVE JSON 5, with CISA's
//!   "vulnrichment" ADP container).

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};

use crate::Severity;

/// Where `image scan --update` fetches the KEV catalogue.
pub const KEV_URL: &str =
    "https://www.cisa.gov/sites/default/files/feeds/known_exploited_vulnerabilities.json";
/// Where `image scan --update` fetches the day's EPSS scores.
pub const EPSS_URL: &str = "https://epss.empiricalsecurity.com/epss_scores-current.csv.gz";
/// The CVE Program's record of one CVE.
pub fn cve_record_url(id: &str) -> String {
    format!("https://cveawg.mitre.org/api/cve/{id}")
}

// ---------------------------------------------------------------------------
// CVSS
// ---------------------------------------------------------------------------

/// A CVSS vector, read: the metrics that say what an attacker needs and what
/// they get, and its base score — v3.x by the specification's formula, v4.0
/// by FIRST's reference calculator ([`crate::cvss4`]).
#[derive(Clone, Debug, PartialEq)]
pub struct Cvss {
    /// `3.0`, `3.1` or `4.0`.
    pub version: String,
    pub vector: String,
    pub score: Option<f32>,
    /// Attack vector: `N`etwork, `A`djacent, `L`ocal, `P`hysical.
    pub attack_vector: char,
    /// Attack complexity: `L`ow or `H`igh.
    pub complexity: char,
    /// Privileges required: `N`one, `L`ow, `H`igh.
    pub privileges: char,
    /// User interaction: `N`one, `R`equired (v4: `P`assive / `A`ctive too).
    pub user_interaction: char,
    /// Impact on confidentiality, integrity, availability: `H`, `L`, `N`.
    pub confidentiality: char,
    pub integrity: char,
    pub availability: char,
}

impl Cvss {
    /// Reads a `CVSS:3.x/…` or `CVSS:4.0/…` vector. `None` for anything else
    /// or a vector missing a base metric.
    pub fn parse(vector: &str) -> Option<Cvss> {
        let mut parts = vector.split('/');
        let version = parts.next()?.strip_prefix("CVSS:")?.to_string();
        let m: HashMap<&str, &str> = parts.filter_map(|p| p.split_once(':')).collect();
        let one = |k: &str| m.get(k).and_then(|v| v.chars().next());
        let v4 = version == "4.0";
        if !matches!(version.as_str(), "3.0" | "3.1" | "4.0") {
            return None;
        }
        let (c, i, a) = if v4 {
            (one("VC")?, one("VI")?, one("VA")?)
        } else {
            (one("C")?, one("I")?, one("A")?)
        };
        let mut out = Cvss {
            version,
            vector: vector.to_string(),
            score: None,
            attack_vector: one("AV")?,
            complexity: one("AC")?,
            privileges: one("PR")?,
            user_interaction: one("UI")?,
            confidentiality: c,
            integrity: i,
            availability: a,
        };
        out.score = if v4 {
            Some(crate::cvss4::score(vector)? as f32)
        } else {
            Some(v3_base_score(&out, one("S")? == 'C')?)
        };
        Some(out)
    }

    /// The qualitative rating of the score (FIRST's table); `None` without a
    /// score. A 0.0 ("None") reads as Low — the scanner has no lower rung.
    pub fn severity(&self) -> Option<Severity> {
        let s = self.score?;
        Some(if s >= 9.0 {
            Severity::Critical
        } else if s >= 7.0 {
            Severity::High
        } else if s >= 4.0 {
            Severity::Medium
        } else {
            Severity::Low
        })
    }
}

/// CVSS v3.1 base score (specification §7.1), rounded up to one decimal the
/// way §Appendix A does (integer arithmetic, so 4.000001 does not become 4.1).
fn v3_base_score(c: &Cvss, scope_changed: bool) -> Option<f32> {
    let av = match c.attack_vector {
        'N' => 0.85,
        'A' => 0.62,
        'L' => 0.55,
        'P' => 0.2,
        _ => return None,
    };
    let ac = match c.complexity {
        'L' => 0.77,
        'H' => 0.44,
        _ => return None,
    };
    let pr = match (c.privileges, scope_changed) {
        ('N', _) => 0.85,
        ('L', false) => 0.62,
        ('L', true) => 0.68,
        ('H', false) => 0.27,
        ('H', true) => 0.5,
        _ => return None,
    };
    let ui = match c.user_interaction {
        'N' => 0.85,
        'R' => 0.62,
        _ => return None,
    };
    let cia = |x: char| match x {
        'H' => Some(0.56),
        'L' => Some(0.22),
        'N' => Some(0.0),
        _ => None,
    };
    let (cc, ii, aa): (f64, f64, f64) = (
        cia(c.confidentiality)?,
        cia(c.integrity)?,
        cia(c.availability)?,
    );
    let iss = 1.0 - (1.0 - cc) * (1.0 - ii) * (1.0 - aa);
    let impact = if scope_changed {
        7.52 * (iss - 0.029) - 3.25 * (iss - 0.02f64).powi(15)
    } else {
        6.42 * iss
    };
    let exploitability = 8.22 * av * ac * pr * ui;
    if impact <= 0.0 {
        return Some(0.0);
    }
    let raw = if scope_changed {
        (1.08 * (impact + exploitability)).min(10.0)
    } else {
        (impact + exploitability).min(10.0)
    };
    let int = (raw * 100_000.0).round() as i64;
    let up = if int % 10_000 == 0 {
        int as f64 / 100_000.0
    } else {
        ((int / 10_000) + 1) as f64 / 10.0
    };
    Some(up as f32)
}

/// The vector an OSV record's `severity[]` carries: a v3 one when there is —
/// the rating trivy, grype and the NVD show for the same CVE — else a v4 one.
pub fn osv_cvss_vector(severity: Option<&serde_json::Value>) -> Option<String> {
    let entries = severity?.as_array()?;
    let pick = |t: &str| {
        entries.iter().find_map(|e| {
            (e.get("type")?.as_str()? == t)
                .then(|| e.get("score")?.as_str().map(str::to_string))
                .flatten()
        })
    };
    pick("CVSS_V3").or_else(|| pick("CVSS_V4"))
}

// ---------------------------------------------------------------------------
// CISA KEV
// ---------------------------------------------------------------------------

/// One entry of CISA's Known Exploited Vulnerabilities catalogue: proof that
/// the CVE is being exploited in the wild.
#[derive(Clone, Debug, PartialEq)]
pub struct KevEntry {
    /// The day CISA added it (`2023-11-21`).
    pub date_added: String,
    /// Known to be used in ransomware campaigns (`Known`), not just "unknown".
    pub ransomware: bool,
    /// CISA's name for it (`GNU C Library Buffer Overflow Vulnerability`).
    pub name: String,
}

/// The KEV catalogue: its release date and its entries by CVE id. `None` for
/// bytes that are not the catalogue.
pub fn kev_catalog(json: &[u8]) -> Option<(String, HashMap<String, KevEntry>)> {
    let v: serde_json::Value = serde_json::from_slice(json).ok()?;
    let released = v
        .get("dateReleased")
        .and_then(|d| d.as_str())
        .map(|d| d.get(..10).unwrap_or(d).to_string())
        .unwrap_or_default();
    let mut out = HashMap::new();
    for e in v.get("vulnerabilities")?.as_array()? {
        let s = |k: &str| e.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
        let id = s("cveID");
        if id.is_empty() {
            continue;
        }
        out.insert(
            id,
            KevEntry {
                date_added: s("dateAdded"),
                ransomware: s("knownRansomwareCampaignUse").eq_ignore_ascii_case("known"),
                name: s("vulnerabilityName"),
            },
        );
    }
    Some((released, out))
}

// ---------------------------------------------------------------------------
// EPSS
// ---------------------------------------------------------------------------

/// A CVE's EPSS: the probability (0–1) that it is exploited in the next 30
/// days, and where that ranks among every scored CVE (0–1).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Epss {
    pub probability: f32,
    pub percentile: f32,
}

/// The scores of `wanted` from the gzipped EPSS CSV, with the day the scores
/// are for (from its `#model_version:…,score_date:…` header). Reads the
/// 420 000-line file once and keeps only what was asked for. `None` when the
/// bytes are not a gzipped EPSS file.
pub fn epss_scores(
    csv_gz: &[u8],
    wanted: &HashSet<&str>,
) -> Option<(Option<String>, HashMap<String, Epss>)> {
    let reader = BufReader::new(flate2::read::GzDecoder::new(csv_gz));
    let mut date = None;
    let mut out = HashMap::new();
    let mut header_seen = false;
    for line in reader.lines() {
        let line = line.ok()?;
        if let Some(meta) = line.strip_prefix('#') {
            date = meta
                .split(',')
                .find_map(|kv| kv.strip_prefix("score_date:"))
                .map(|d| d.get(..10).unwrap_or(d).to_string());
            continue;
        }
        if !header_seen {
            if !line.starts_with("cve,epss") {
                return None;
            }
            header_seen = true;
            continue;
        }
        let mut f = line.split(',');
        let (Some(id), Some(p), Some(pc)) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        if wanted.contains(id) {
            if let (Ok(probability), Ok(percentile)) = (p.parse(), pc.parse()) {
                out.insert(
                    id.to_string(),
                    Epss {
                        probability,
                        percentile,
                    },
                );
            }
        }
    }
    header_seen.then_some((date, out))
}

// ---------------------------------------------------------------------------
// The CVE record (cve.org, CVE JSON 5)
// ---------------------------------------------------------------------------

/// What the CVE record says about one CVE.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CveRecord {
    pub id: String,
    /// The CNA that assigned and published it (`redhat`, `mitre`, `GitHub_M`).
    pub assigner: Option<String>,
    /// When it was published (`2023-10-03`).
    pub published: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    /// Who found or reported it, in the CNA's words.
    pub credits: Vec<String>,
    /// The CNA's timeline (`2023-09-04 Reported to Red Hat.`).
    pub timeline: Vec<(String, String)>,
    /// Weaknesses: `CWE-122 Heap-based Buffer Overflow`.
    pub cwe: Vec<String>,
    /// A CVSS vector from the CNA, or else from CISA's enrichment.
    pub cvss: Option<String>,
    /// CISA's SSVC decision points: exploitation `none`/`poc`/`active`,
    /// whether it is automatable, its technical impact `partial`/`total`.
    pub exploitation: Option<String>,
    pub automatable: Option<String>,
    pub technical_impact: Option<String>,
    /// The day CISA's enrichment says it entered the KEV catalogue.
    pub kev_added: Option<String>,
}

/// Reads a CVE JSON 5 record (`cveawg.mitre.org/api/cve/<id>`). `None` for
/// bytes that are not one.
pub fn cve_record(json: &[u8]) -> Option<CveRecord> {
    let v: serde_json::Value = serde_json::from_slice(json).ok()?;
    let meta = v.get("cveMetadata")?;
    let day = |s: &str| s.get(..10).unwrap_or(s).to_string();
    let text = |x: Option<&serde_json::Value>| x.and_then(|x| x.as_str()).map(str::to_string);
    let mut out = CveRecord {
        id: text(meta.get("cveId"))?,
        assigner: text(meta.get("assignerShortName")),
        published: text(meta.get("datePublished")).map(|d| day(&d)),
        ..Default::default()
    };
    let containers = v.get("containers");
    let cna = containers.and_then(|c| c.get("cna"));
    let adps: Vec<&serde_json::Value> = containers
        .and_then(|c| c.get("adp"))
        .and_then(|a| a.as_array())
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    if let Some(cna) = cna {
        out.title = text(cna.get("title"));
        out.description = cna
            .get("descriptions")
            .and_then(|d| d.as_array())
            .and_then(|d| {
                d.iter()
                    .find(|x| {
                        x.get("lang")
                            .and_then(|l| l.as_str())
                            .is_some_and(|l| l.starts_with("en"))
                    })
                    .or_else(|| d.first())
            })
            .and_then(|d| text(d.get("value")))
            // A CNA writes paragraphs with hard line breaks (OpenSSL's carry
            // "Issue summary:" / "Impact summary:" on lines of their own).
            .map(|d| d.split_whitespace().collect::<Vec<_>>().join(" "));
        for c in cna
            .get("credits")
            .and_then(|c| c.as_array())
            .into_iter()
            .flatten()
        {
            // One finder credited twice (as finder and as reporter) is one name.
            if let Some(v) = text(c.get("value")) {
                if !out.credits.contains(&v) {
                    out.credits.push(v);
                }
            }
        }
        for t in cna
            .get("timeline")
            .and_then(|c| c.as_array())
            .into_iter()
            .flatten()
        {
            if let (Some(time), Some(value)) = (text(t.get("time")), text(t.get("value"))) {
                out.timeline.push((day(&time), value));
            }
        }
    }
    // Weaknesses and CVSS: the CNA's first, CISA's enrichment as the fallback.
    for container in cna.into_iter().chain(adps.iter().copied()) {
        if out.cwe.is_empty() {
            out.cwe = cwes(container);
        }
        if out.cvss.is_none() {
            out.cvss = cvss_vector(container);
        }
    }
    for adp in &adps {
        for m in adp
            .get("metrics")
            .and_then(|m| m.as_array())
            .into_iter()
            .flatten()
        {
            let Some(other) = m.get("other") else {
                continue;
            };
            let content = other.get("content");
            match other.get("type").and_then(|t| t.as_str()) {
                Some("ssvc") => {
                    for opt in content
                        .and_then(|c| c.get("options"))
                        .and_then(|o| o.as_array())
                        .into_iter()
                        .flatten()
                    {
                        let get = |k: &str| text(opt.get(k)).map(|s| s.to_lowercase());
                        out.exploitation = out.exploitation.take().or_else(|| get("Exploitation"));
                        out.automatable = out.automatable.take().or_else(|| get("Automatable"));
                        out.technical_impact = out
                            .technical_impact
                            .take()
                            .or_else(|| get("Technical Impact"));
                    }
                }
                Some("kev") => {
                    out.kev_added = content
                        .and_then(|c| c.get("dateAdded"))
                        .and_then(|d| d.as_str())
                        .map(day);
                }
                _ => {}
            }
        }
    }
    Some(out)
}

fn cwes(container: &serde_json::Value) -> Vec<String> {
    let mut out = Vec::new();
    for pt in container
        .get("problemTypes")
        .and_then(|p| p.as_array())
        .into_iter()
        .flatten()
    {
        for d in pt
            .get("descriptions")
            .and_then(|d| d.as_array())
            .into_iter()
            .flatten()
        {
            let id = d.get("cweId").and_then(|x| x.as_str());
            let desc = d.get("description").and_then(|x| x.as_str()).unwrap_or("");
            match id {
                // "CWE-122 Heap-based Buffer Overflow", without repeating the
                // id when the description already starts with it.
                Some(id) if desc.starts_with(id) => out.push(desc.to_string()),
                Some(id) => out.push(format!("{id} {desc}").trim().to_string()),
                None => {}
            }
        }
    }
    out
}

fn cvss_vector(container: &serde_json::Value) -> Option<String> {
    let metrics = container.get("metrics")?.as_array()?;
    for key in ["cvssV3_1", "cvssV3_0", "cvssV4_0"] {
        if let Some(v) = metrics
            .iter()
            .find_map(|m| m.get(key)?.get("vectorString")?.as_str())
        {
            return Some(v.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every v3 vector of a corpus against the score published with it:
    /// `CVSS3_PUBLISHED=<file of vector<TAB>score>` (built from the NVD API's
    /// `cvssMetricV31`/`V30`), run by hand. 842 distinct vectors of CVEs
    /// published 2026-08-01…09-15: all equal (2026-12-10).
    #[test]
    #[ignore = "needs CVSS3_PUBLISHED"]
    fn cvss_v3_matches_the_published_scores() {
        let path = std::env::var("CVSS3_PUBLISHED").expect("CVSS3_PUBLISHED");
        let text = std::fs::read_to_string(path).unwrap();
        let mut wrong = Vec::new();
        for line in text.lines() {
            let (vector, want) = line.split_once('\t').unwrap();
            let want: f32 = want.parse().unwrap();
            let got = Cvss::parse(vector).and_then(|c| c.score);
            if got != Some(want) {
                wrong.push(format!("{vector} published {want}, scored {got:?}"));
            }
        }
        let n = text.lines().count();
        assert!(n > 0, "an empty corpus proves nothing");
        assert!(
            wrong.is_empty(),
            "{n} vectors, {} differ:\n{}",
            wrong.len(),
            wrong.join("\n")
        );
    }

    #[test]
    fn cvss_v3_scores_match_the_specifications_examples() {
        let score = |v: &str| Cvss::parse(v).and_then(|c| c.score);
        // CVE-2023-4911 (Looney Tunables), as NVD and Red Hat score it.
        assert_eq!(
            score("CVSS:3.1/AV:L/AC:L/PR:L/UI:N/S:U/C:H/I:H/A:H"),
            Some(7.8)
        );
        assert_eq!(
            score("CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:H/I:H/A:H"),
            Some(9.8)
        );
        assert_eq!(
            score("CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:C/C:H/I:H/A:H"),
            Some(10.0)
        );
        assert_eq!(
            score("CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:N/I:N/A:H"),
            Some(7.5)
        );
        assert_eq!(
            score("CVSS:3.1/AV:N/AC:H/PR:N/UI:R/S:U/C:L/I:N/A:N"),
            Some(3.1)
        );
        assert_eq!(
            score("CVSS:3.0/AV:N/AC:L/PR:L/UI:N/S:C/C:L/I:L/A:N"),
            Some(6.4)
        );
        assert_eq!(
            score("CVSS:3.1/AV:L/AC:L/PR:L/UI:N/S:U/C:N/I:N/A:N"),
            Some(0.0)
        );
        // Not a v3 vector, or one missing a base metric.
        assert_eq!(Cvss::parse("AV:N/AC:L/Au:N/C:P/I:P/A:P"), None);
        assert_eq!(
            Cvss::parse("CVSS:3.1/AV:N/AC:L/PR:N/UI:N/C:H/I:H/A:H"),
            None
        );
        let c = Cvss::parse("CVSS:3.1/AV:L/AC:L/PR:L/UI:N/S:U/C:H/I:H/A:H").unwrap();
        assert_eq!(c.severity(), Some(Severity::High));
        // A v4 vector is read and scored by FIRST's table (its own example).
        let v4 =
            Cvss::parse("CVSS:4.0/AV:N/AC:L/AT:N/PR:N/UI:N/VC:H/VI:H/VA:H/SC:N/SI:N/SA:N").unwrap();
        assert_eq!(
            (v4.score, v4.attack_vector, v4.integrity),
            (Some(9.3), 'N', 'H')
        );
        assert_eq!(v4.severity(), Some(Severity::Critical));
        // An invalid v4 vector is no vector at all.
        assert_eq!(
            Cvss::parse("CVSS:4.0/AV:N/AC:L/AT:N/PR:N/UI:N/VC:H/VI:H/VA:H/SC:N/SI:N"),
            None
        );
    }

    #[test]
    fn the_osv_vector_prefers_v3_the_rating_other_scanners_show() {
        let sev = serde_json::json!([
            {"type": "CVSS_V4", "score": "CVSS:4.0/AV:N/AC:L/AT:N/PR:N/UI:N/VC:H/VI:H/VA:H/SC:N/SI:N/SA:N"},
            {"type": "CVSS_V3", "score": "CVSS:3.1/AV:L/AC:L/PR:L/UI:N/S:U/C:H/I:H/A:H"}
        ]);
        assert_eq!(
            osv_cvss_vector(Some(&sev)).as_deref(),
            Some("CVSS:3.1/AV:L/AC:L/PR:L/UI:N/S:U/C:H/I:H/A:H")
        );
        assert_eq!(osv_cvss_vector(None), None);
    }

    #[test]
    fn kev_reads_cisas_catalogue() {
        let json = br#"{"title":"CISA Catalog of Known Exploited Vulnerabilities",
          "catalogVersion":"2026.12.09","dateReleased":"2026-12-09T20:16:27.4496Z","count":2,
          "vulnerabilities":[
            {"cveID":"CVE-2023-4911","vendorProject":"GNU","product":"GNU C Library",
             "vulnerabilityName":"GNU C Library Buffer Overflow Vulnerability",
             "dateAdded":"2023-11-21","knownRansomwareCampaignUse":"Unknown"},
            {"cveID":"CVE-2021-44228","dateAdded":"2021-12-10",
             "vulnerabilityName":"Apache Log4j2 RCE","knownRansomwareCampaignUse":"Known"}
          ]}"#;
        let (released, kev) = kev_catalog(json).unwrap();
        assert_eq!(released, "2026-12-09");
        assert_eq!(kev["CVE-2023-4911"].date_added, "2023-11-21");
        assert!(!kev["CVE-2023-4911"].ransomware);
        assert!(kev["CVE-2021-44228"].ransomware);
        assert!(kev_catalog(b"<html>").is_none());
    }

    #[test]
    fn epss_keeps_only_what_was_asked_for() {
        use std::io::Write;
        let csv = "#model_version:v2026.06.15,score_date:2026-12-09T12:00:20Z\n\
                   cve,epss,percentile\n\
                   CVE-1999-0001,0.04753,0.92205\n\
                   CVE-2023-4911,0.63769,0.99247\n";
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(csv.as_bytes()).unwrap();
        let gz = gz.finish().unwrap();
        let wanted: HashSet<&str> = ["CVE-2023-4911", "CVE-2099-1"].into();
        let (date, scores) = epss_scores(&gz, &wanted).unwrap();
        assert_eq!(date.as_deref(), Some("2026-12-09"));
        assert_eq!(scores.len(), 1);
        assert_eq!(
            scores["CVE-2023-4911"],
            Epss {
                probability: 0.63769,
                percentile: 0.99247
            }
        );
        assert!(epss_scores(b"not gzip", &wanted).is_none());
    }

    #[test]
    fn the_cve_record_names_who_found_it_and_whether_it_is_exploited() {
        // CVE-2023-4911 as cveawg.mitre.org served it on 2026-12-10, trimmed.
        let json = br#"{"cveMetadata":{"cveId":"CVE-2023-4911","assignerShortName":"redhat",
            "datePublished":"2023-10-03T17:25:08.434Z"},
          "containers":{
            "cna":{"title":"Glibc: buffer overflow in ld.so leading to privilege escalation",
              "descriptions":[{"lang":"en","value":"A buffer overflow was discovered in ld.so."}],
              "credits":[{"lang":"en","value":"Red Hat would like to thank Qualys Research Labs for reporting this issue."}],
              "timeline":[{"lang":"en","time":"2023-09-04T00:00:00.000Z","value":"Reported to Red Hat."}],
              "problemTypes":[{"descriptions":[{"cweId":"CWE-122","description":"Heap-based Buffer Overflow","lang":"en","type":"CWE"}]}],
              "metrics":[{"other":{"type":"Red Hat severity rating","content":{"value":"Important"}}},
                         {"cvssV3_1":{"vectorString":"CVSS:3.1/AV:L/AC:L/PR:L/UI:N/S:U/C:H/I:H/A:H","baseScore":7.8}}]},
            "adp":[{"providerMetadata":{"shortName":"CISA-ADP"},
              "metrics":[{"other":{"type":"ssvc","content":{"options":[{"Exploitation":"active"},{"Automatable":"no"},{"Technical Impact":"total"}]}}},
                         {"other":{"type":"kev","content":{"dateAdded":"2023-11-21"}}}]}]}}"#;
        let r = cve_record(json).unwrap();
        assert_eq!(r.assigner.as_deref(), Some("redhat"));
        assert_eq!(r.published.as_deref(), Some("2023-10-03"));
        assert_eq!(
            r.credits,
            ["Red Hat would like to thank Qualys Research Labs for reporting this issue."]
        );
        assert_eq!(
            r.timeline,
            [("2023-09-04".to_string(), "Reported to Red Hat.".to_string())]
        );
        assert_eq!(r.cwe, ["CWE-122 Heap-based Buffer Overflow"]);
        assert_eq!(
            r.cvss.as_deref(),
            Some("CVSS:3.1/AV:L/AC:L/PR:L/UI:N/S:U/C:H/I:H/A:H")
        );
        assert_eq!(r.exploitation.as_deref(), Some("active"));
        assert_eq!(r.technical_impact.as_deref(), Some("total"));
        assert_eq!(r.kev_added.as_deref(), Some("2023-11-21"));
        assert!(cve_record(b"{}").is_none());
    }
}
