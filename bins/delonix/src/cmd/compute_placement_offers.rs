//! The read adapter against an operator's regional-capacity API, and the
//! evidence grading of ADR-0141 D7 over what it returns — phase F4b.
//!
//! # The one design decision that makes the gate provable
//!
//! D7's gate for this phase is «captured calls show zero writes and zero
//! private data». That is a property of the protocol, not of care taken while
//! writing it, so it is built in rather than tested for afterwards:
//!
//! - **Only `GET`.** [`Fetch`] has no other method. There is no code path in
//!   this module that can issue a `POST`, `PUT`, `PATCH` or `DELETE`, under any
//!   flag — D7's «no write operation against any provider, under any flag» is
//!   enforced by the absence of the verb, not by a branch that declines to use
//!   it.
//! - **Nothing of the request is sent.** The adapter reads the operator's
//!   *published* instance types and compares them **locally** against the ask.
//!   It would have been easier to ask «do you have 500m of CPU and 512Mi» and
//!   let the provider answer; then the figures of a customer's workload would
//!   leave the machine. They do not. What crosses the wire is one URL path,
//!   and the capture test asserts that the manifest, the image, the namespace,
//!   the context names and the figures appear in no request.
//!
//! # What it reads, and why that grade and no higher
//!
//! The documented, unauthenticated half of an OpenStack-compatible compute API:
//! the version document, and `flavors/detail`. Those are *listed instance
//! types*, which D7 grades as **capacity unconfirmed** — «a catalogue, a price,
//! an account quota or a listed instance type → capacity unconfirmed, outside
//! the verified recommendations». A flavour that fits the ask proves the
//! operator **sells** a shape that would hold it; it proves nothing about
//! whether one is free right now.
//!
//! [`Grade::Recommended`] therefore exists and **nothing in the shipped
//! configuration can reach it**: it needs explicit, recent, sufficient
//! availability, and no documented public endpoint serves that unauthenticated.
//! Keeping the rung and leaving it empty is the point — the alternative is to
//! quietly grade a flavour list as availability, which is the one thing D7
//! forbids outright.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::Deserialize;

use super::compute_placement_catalogue::{self as cat, Availability, Catalogue, Operator};
use super::compute_placement_eval::{self as eval, is_milli};

/// Resources an instance type is not **about**, and that are therefore not
/// compared against one.
///
/// `pods` is the engine's own count of a node's pod slots, which Kubernetes
/// publishes in `allocatable` and which no operator sells. The first live run
/// of F4b compared it anyway and reported «no published instance type holds the
/// whole request» for a one-pod request against three perfectly adequate
/// flavours: a category error, and the kind that reads as a measurement.
///
/// Note what is NOT on this list: an extended resource such as
/// `nvidia.com/gpu`. That one is a resource an operator can sell and does not
/// publish here, so a type that cannot show it does not hold the request —
/// excluding is the right answer there, and ignoring it would recommend a
/// CPU-only shape for a GPU workload.
const NOT_SOLD_AS_AN_INSTANCE_TYPE: &[&str] = &["pods"];

/// How this module reaches the network: a GET of a URL, and nothing else.
///
/// A trait and not a concrete client so the capture test can record every call
/// and so no test needs a network. The signature carries no body, no method and
/// no headers of the caller's choosing, which is what makes «zero writes»
/// structural.
pub(crate) trait Fetch {
    /// Returns the body, or why it could not be read.
    fn get(&self, url: &str) -> std::result::Result<String, String>;
}

/// The real one.
pub(crate) struct HttpFetch {
    client: reqwest::blocking::Client,
}

impl HttpFetch {
    pub(crate) fn new(timeout_seconds: u64) -> std::result::Result<Self, String> {
        reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(timeout_seconds))
            // No redirect following. A redirect is where a read turns into a
            // request to somewhere the catalogue never named, and the proxmox
            // client of this tree already shipped that defect once.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map(|client| Self { client })
            .map_err(|e| format!("the offers client could not be built: {e}"))
    }
}

impl Fetch for HttpFetch {
    fn get(&self, url: &str) -> std::result::Result<String, String> {
        let resp = self
            .client
            .get(url)
            .send()
            .map_err(|e| format!("GET {url}: {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(format!("GET {url}: HTTP {}", status.as_u16()));
        }
        resp.text().map_err(|e| format!("GET {url}: {e}"))
    }
}

// ---- what the API returns ----

/// One published instance type, in this tree's units: millicores and bytes.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Flavor {
    pub(crate) name: String,
    /// Keyed as the ask is keyed: `cpu`, `memory`, and nothing else is read.
    pub(crate) capacity: BTreeMap<String, i64>,
}

#[derive(Deserialize)]
struct FlavorsDoc {
    #[serde(default)]
    flavors: Vec<FlavorEntry>,
}

#[derive(Deserialize)]
struct FlavorEntry {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    id: Option<String>,
    /// OpenStack's compute API spells these `vcpus` and `ram` (MiB).
    #[serde(default)]
    vcpus: Option<i64>,
    #[serde(default)]
    ram: Option<i64>,
}

/// Parses `flavors/detail`. A flavour missing either figure is **dropped**, not
/// defaulted: a flavour with no `vcpus` is not a flavour with zero vcpus, and
/// defaulting would let it match an ask it cannot hold.
pub(crate) fn parse_flavors(raw: &str) -> std::result::Result<Vec<Flavor>, String> {
    let doc: FlavorsDoc =
        serde_json::from_str(raw).map_err(|e| format!("the flavor list did not parse: {e}"))?;
    let mut out = Vec::new();
    for f in doc.flavors {
        let (Some(vcpus), Some(ram_mib)) = (f.vcpus, f.ram) else {
            continue;
        };
        if vcpus <= 0 || ram_mib <= 0 {
            continue;
        }
        let name = f
            .name
            .or(f.id)
            .unwrap_or_else(|| "<unnamed flavor>".to_string());
        out.push(Flavor {
            name,
            capacity: BTreeMap::from([
                ("cpu".to_string(), vcpus * 1000),
                ("memory".to_string(), ram_mib * 1024 * 1024),
            ]),
        });
    }
    Ok(out)
}

// ---- the grading ladder of D7 ----

/// Exactly the five rungs D7 names, and no sixth.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase", tag = "grade", content = "detail")]
pub(crate) enum Grade {
    /// Explicit, recent, sufficient availability. **Unreachable from the
    /// shipped configuration, deliberately** — see the module doc.
    Recommended { offer: String, valid_until: String },
    /// A catalogue, a price, an account quota or a listed instance type.
    CapacityUnconfirmed { offer: String, reason: String },
    /// Expired or unreachable.
    Unknown { reason: String },
    /// Insufficient, or a country the policy forbids.
    Excluded { reason: String },
}

/// One operator's answer.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OfferRow {
    pub(crate) operator: String,
    pub(crate) name: String,
    pub(crate) country: Option<String>,
    pub(crate) grade: Grade,
}

/// Consults one operator and grades the answer.
///
/// `allowed_countries` is the **effective** residency policy of F4a. D7:
/// residency is «applied before any consultation», so an operator in a
/// forbidden country is excluded **without being asked** — the refusal happens
/// before `fetch` is reachable, and the capture test proves no call was made.
pub(crate) fn consult(
    fetch: &dyn Fetch,
    op: &Operator,
    ask: &eval::Ask,
    allowed_countries: Option<&std::collections::BTreeSet<String>>,
    now_unix: u64,
) -> OfferRow {
    let row = |grade| OfferRow {
        operator: op.id.clone(),
        name: op.name.clone(),
        country: op.country.clone(),
        grade,
    };

    // 1. Residency, before any consultation.
    if let Some(allowed) = allowed_countries {
        match &op.country {
            Some(c) if !allowed.contains(c) => {
                return row(Grade::Excluded {
                    reason: format!(
                        "operator country {c} is not in the effective residency policy, so it \
                         was not consulted at all"
                    ),
                })
            }
            None => {
                return row(Grade::Excluded {
                    reason: "a residency policy is in force and this operator's country was \
                             never determined, so it was not consulted: an unknown country is \
                             never read as an allowed one"
                        .into(),
                })
            }
            Some(_) => {}
        }
    }

    // 2. A declared availability figure, which is the only input that can be
    //    «explicit, recent, sufficient». It is checked BEFORE the network read
    //    because it is a declaration, not a measurement of ours — and a figure
    //    the operator published makes the flavour list redundant.
    if let Some(a) = &op.availability {
        return row(grade_availability(a, ask, now_unix));
    }

    // 3. An entry with no readable contract is never called. `PROVIDER_API_UNVERIFIED`
    //    is the measurement that says so, and calling anyway would be reaching
    //    for an endpoint nobody verified.
    let Some(endpoint) = op.endpoints.iter().find(|e| e.kind == "openstack-compute") else {
        return row(Grade::Unknown {
            reason: format!(
                "{}: {} — no openstack-compute endpoint is recorded, so there was nothing to \
                 read",
                op.api_status, op.api_status_reason
            ),
        });
    };

    // 4. The read. Two GETs and no more.
    let version_url = format!("{}/", endpoint.url.trim_end_matches('/'));
    if let Err(e) = fetch.get(&version_url) {
        return row(Grade::Unknown {
            reason: format!("the version document could not be read: {e}"),
        });
    }
    let flavors_url = format!("{}/flavors/detail", endpoint.url.trim_end_matches('/'));
    let raw = match fetch.get(&flavors_url) {
        Ok(r) => r,
        Err(e) => {
            return row(Grade::Unknown {
                reason: format!("the instance types could not be read: {e}"),
            })
        }
    };
    let flavors = match parse_flavors(&raw) {
        Ok(f) => f,
        Err(e) => return row(Grade::Unknown { reason: e }),
    };
    if flavors.is_empty() {
        return row(Grade::Unknown {
            reason: "the operator published no usable instance type (every entry was missing \
                     vcpus or ram)"
                .into(),
        });
    }

    // 5. The comparison, LOCALLY. Nothing of the ask was sent.
    match smallest_that_holds(&flavors, ask) {
        Some(f) => row(Grade::CapacityUnconfirmed {
            offer: f.name.clone(),
            reason: format!(
                "a published instance type that would hold the request ({} of {} type(s) \
                 read). This is a listed instance type and not availability: it proves the \
                 operator SELLS a shape that fits, not that one is free — D7 grades it \
                 capacity unconfirmed, outside the verified recommendations",
                f.name,
                flavors.len()
            ),
        }),
        None => row(Grade::Excluded {
            reason: format!(
                "no published instance type holds the whole request ({} read); as with a \
                 node, capacity spread across several is never summed",
                flavors.len()
            ),
        }),
    }
}

/// Grades a declared availability figure on D7's ladder.
///
/// `recommended` is reached only when the declaration is **all four** things:
/// explicit (it names its source), recent (it has not passed `validUntil`),
/// sufficient (it holds the whole ask) and parseable. Any one missing drops it
/// a rung, and each drop names which — an expired figure must not read the same
/// as an insufficient one.
fn grade_availability(a: &Availability, ask: &eval::Ask, now_unix: u64) -> Grade {
    if a.source.trim().is_empty() {
        return Grade::Unknown {
            reason: format!(
                "an availability was declared on {} with no source: a figure with no \
                 provenance is not explicit, and D7's recommended rung requires explicit",
                a.declared_on
            ),
        };
    }
    let today = (now_unix / 86_400) as i64;
    match cat::days_from_civil(&a.valid_until) {
        // Unparseable is expired, for the reason the catalogue's own validity
        // is: a stale figure read as current is the failure that must not be
        // silent.
        None => {
            return Grade::Unknown {
                reason: format!(
                    "the declared availability carries validUntil '{}', which is not a date, \
                     so it is treated as expired",
                    a.valid_until
                ),
            }
        }
        Some(until) if today > until => {
            return Grade::Unknown {
                reason: format!(
                    "the availability declared on {} expired on {} and is not current; an \
                     expired figure is unknown, never 'no offer'",
                    a.declared_on, a.valid_until
                ),
            }
        }
        Some(_) => {}
    }
    for (resource, wanted) in comparable(ask) {
        let Some(raw) = a.capacity.get(resource) else {
            return Grade::Unknown {
                reason: format!(
                    "the declared availability says nothing about '{resource}', which this \
                     request needs: a resource not declared is not a resource available"
                ),
            };
        };
        let Some(have) = eval::parse_quantity(raw, is_milli(resource)) else {
            return Grade::Unknown {
                reason: format!(
                    "the declared availability gives '{resource}' as '{raw}', which is not a \
                     quantity this build reads"
                ),
            };
        };
        if have < *wanted {
            return Grade::Excluded {
                reason: format!(
                    "the declared availability holds {raw} of '{resource}' and this request \
                     needs more; declared on {} by {}",
                    a.declared_on, a.source
                ),
            };
        }
    }
    Grade::Recommended {
        offer: format!(
            "declared availability of {}, on {} by {}",
            a.capacity
                .iter()
                .map(|(k, v)| format!("{k} {v}"))
                .collect::<Vec<_>>()
                .join(", "),
            a.declared_on,
            a.source
        ),
        valid_until: a.valid_until.clone(),
    }
}

/// The figures of the ask that an instance type can be compared against.
fn comparable(ask: &eval::Ask) -> impl Iterator<Item = (&String, &i64)> {
    ask.requests
        .iter()
        .filter(|(r, _)| !NOT_SOLD_AS_AN_INSTANCE_TYPE.contains(&r.as_str()))
}

/// What the ask carried that was NOT compared, so the reader is told rather
/// than left to assume it was.
fn not_compared(ask: &eval::Ask) -> Vec<&str> {
    NOT_SOLD_AS_AN_INSTANCE_TYPE
        .iter()
        .copied()
        .filter(|r| ask.requests.contains_key(*r))
        .collect()
}

/// The smallest published type that holds the whole ask.
///
/// «The whole ask» for the same reason D6 requires it of a node: a request is
/// not satisfied by two instances that each hold half of it. Smallest, so the
/// suggestion is the cheapest shape that fits rather than the largest on offer.
fn smallest_that_holds<'a>(flavors: &'a [Flavor], ask: &eval::Ask) -> Option<&'a Flavor> {
    flavors
        .iter()
        .filter(|f| {
            comparable(ask).all(|(resource, wanted)| {
                // A resource the operator does not publish is not a resource it
                // has: an extended resource (a GPU, say) cannot be matched
                // against a flavour list that carries only vcpus and ram, so
                // the flavour does not hold the request.
                f.capacity.get(resource).is_some_and(|have| have >= wanted)
            })
        })
        .min_by_key(|f| {
            // Ordered by the figures the ask actually names, so a request for
            // memory alone is not ranked by vcpus.
            comparable(ask)
                .filter_map(|(r, _)| f.capacity.get(r))
                .sum::<i64>()
        })
}

// ---- the printed answer ----

/// The suggestions, as a second answer under the local decision.
///
/// Printed **whenever the request asked for them**, including when the local
/// decision found no eligible destination — which is the other half of this
/// phase's gate, «suggestions appear with no eligible destination present». A
/// suggestion withheld because nothing local was eligible would hide the one
/// case the reader most needs it in.
pub(crate) fn render(rows: &[OfferRow], ask: &eval::Ask) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "  {} operator(s) consulted for {}\n",
        rows.len(),
        describe_ask(ask)
    ));
    let skipped = not_compared(ask);
    if !skipped.is_empty() {
        out.push_str(&format!(
            "  not compared: {} — an instance type is not sold by the pod slot, so comparing \
             it would read as a measurement of something nobody published\n",
            skipped.join(", ")
        ));
    }
    for r in rows {
        let (grade, detail) = match &r.grade {
            Grade::Recommended { offer, valid_until } => (
                "recommended",
                format!("{offer}, valid until {valid_until}; no reservation is promised"),
            ),
            Grade::CapacityUnconfirmed { offer, reason } => {
                ("capacity unconfirmed", format!("{offer} — {reason}"))
            }
            Grade::Unknown { reason } => ("unknown", reason.clone()),
            Grade::Excluded { reason } => ("excluded", reason.clone()),
        };
        out.push_str(&format!(
            "  - {} ({}): {grade} — {detail}\n",
            r.name, r.operator
        ));
    }
    if !rows
        .iter()
        .any(|r| matches!(r.grade, Grade::Recommended { .. }))
    {
        out.push_str(
            "  no offer is RECOMMENDED: that rung needs explicit, recent, sufficient \
             availability, and nothing above supplied it. An advisory offer is never promoted \
             to an executable destination because it won on the numbers, and a catalogue entry \
             never confers an authorization (ADR-0141 D7)\n",
        );
    }
    out
}

/// The ask in one phrase, so the reader can see what the offers were measured
/// against rather than taking «it fits» on trust.
fn describe_ask(ask: &eval::Ask) -> String {
    if comparable(ask).next().is_none() {
        return "a request with no figure an instance type carries".to_string();
    }
    comparable(ask)
        .map(|(r, v)| {
            if is_milli(r) {
                format!("{r} {v}m")
            } else if r == "memory" {
                format!("{r} {}Mi", v / (1024 * 1024))
            } else {
                format!("{r} {v}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Consults every operator the catalogue carries, local ones first (D7).
pub(crate) fn consult_all(
    fetch: &dyn Fetch,
    catalogue: &Catalogue,
    ask: &eval::Ask,
    allowed_countries: Option<&std::collections::BTreeSet<String>>,
    now_unix: u64,
) -> Vec<OfferRow> {
    let mut ordered: Vec<&Operator> = catalogue.operators.iter().collect();
    ordered.sort_by_key(|o| (o.multinational, o.id.clone()));
    ordered
        .into_iter()
        .map(|op| consult(fetch, op, ask, allowed_countries, now_unix))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::compute_placement_catalogue::Endpoint;
    use super::*;
    use std::collections::BTreeSet;
    use std::sync::Mutex;

    /// Records every call, so the gate «zero writes and zero private data» is
    /// measured against what crossed the boundary and not against intent.
    struct Capture {
        calls: Mutex<Vec<String>>,
        body: String,
    }

    impl Capture {
        fn new(body: &str) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                body: body.to_string(),
            }
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().expect("lock").clone()
        }
    }

    impl Fetch for Capture {
        fn get(&self, url: &str) -> std::result::Result<String, String> {
            self.calls.lock().expect("lock").push(url.to_string());
            if url.ends_with("/flavors/detail") {
                Ok(self.body.clone())
            } else {
                Ok("{\"versions\":[{\"id\":\"v2.1\",\"status\":\"CURRENT\"}]}".to_string())
            }
        }
    }

    struct Refuse;
    impl Fetch for Refuse {
        fn get(&self, url: &str) -> std::result::Result<String, String> {
            Err(format!("GET {url}: connection refused"))
        }
    }

    /// A fetcher that must never be called. Panicking is the assertion: a
    /// refusal that happens «before any consultation» is only proved by the
    /// call not existing.
    struct NeverCalled;
    impl Fetch for NeverCalled {
        fn get(&self, url: &str) -> std::result::Result<String, String> {
            panic!("this operator must not be consulted at all, and GET {url} was issued");
        }
    }

    fn op(id: &str, country: Option<&str>, endpoint: Option<&str>) -> Operator {
        Operator {
            id: id.into(),
            name: format!("Op {id}"),
            country: country.map(str::to_string),
            multinational: false,
            api_status: if endpoint.is_some() {
                "PROVIDER_API_READ_ONLY".into()
            } else {
                "PROVIDER_API_UNVERIFIED".into()
            },
            api_status_reason: "measured".into(),
            endpoints: endpoint
                .map(|u| {
                    vec![Endpoint {
                        kind: "openstack-compute".into(),
                        url: u.into(),
                    }]
                })
                .unwrap_or_default(),
            availability: None,
            regions: Vec::new(),
        }
    }

    fn ask(cpu_milli: i64, mem_bytes: i64) -> eval::Ask {
        eval::Ask {
            requests: BTreeMap::from([
                ("cpu".to_string(), cpu_milli),
                ("memory".to_string(), mem_bytes),
            ]),
            ..Default::default()
        }
    }

    /// 2026-12-15, through the catalogue's own conversion.
    const NOW: u64 = 20_802 * 86_400;

    const FLAVORS: &str = r#"{"flavors":[
        {"name":"tiny","vcpus":1,"ram":512},
        {"name":"small","vcpus":2,"ram":2048},
        {"name":"large","vcpus":8,"ram":16384},
        {"name":"broken","ram":1024},
        {"name":"zero","vcpus":0,"ram":0}
    ]}"#;

    /// The gate, measured: every call is a GET of a URL, there is no verb that
    /// could be anything else, and **nothing of the request** appears in what
    /// crossed the boundary.
    #[test]
    fn every_call_is_a_read_and_carries_nothing_of_the_request() {
        let cap = Capture::new(FLAVORS);
        let row = consult(
            &cap,
            &op("o", Some("AO"), Some("https://api.example/v2.1")),
            &ask(500, 512 * 1024 * 1024),
            None,
            NOW,
        );
        let calls = cap.calls();
        assert_eq!(
            calls,
            vec![
                "https://api.example/v2.1/".to_string(),
                "https://api.example/v2.1/flavors/detail".to_string()
            ],
            "two reads, in this order, and nothing else"
        );
        // Zero private data: the figures of the ask, and every name a manifest
        // could carry, appear in no call. The comparison is local, which is the
        // design decision that makes this assertion possible at all.
        for call in &calls {
            for secret in [
                "500", "512", "cpu", "memory", "erp", "nginx", "apps", "prod-ao",
            ] {
                assert!(
                    !call.contains(secret),
                    "'{secret}' crossed the boundary in {call}"
                );
            }
        }
        assert!(
            matches!(&row.grade, Grade::CapacityUnconfirmed { offer, .. } if offer == "tiny"),
            "{:?}",
            row.grade
        );
    }

    /// The smallest that holds, not the largest on offer, and never two added
    /// together.
    #[test]
    fn the_suggestion_is_the_smallest_published_type_that_holds_the_whole_request() {
        let cap = Capture::new(FLAVORS);
        let o = op("o", Some("AO"), Some("https://api.example/v2.1"));
        let small = consult(&cap, &o, &ask(1500, 1024 * 1024 * 1024), None, NOW);
        assert!(
            matches!(&small.grade, Grade::CapacityUnconfirmed { offer, .. } if offer == "small"),
            "1.5 vCPU and 1 GiB fits `small` and not `tiny`: {:?}",
            small.grade
        );
        // `tiny` has the CPU for this and not the memory, `small` has both:
        // a type must hold the WHOLE request, as D6 requires of a node.
        let both = consult(&cap, &o, &ask(900, 2 * 1024 * 1024 * 1024), None, NOW);
        assert!(
            matches!(&both.grade, Grade::CapacityUnconfirmed { offer, .. } if offer == "small"),
            "{:?}",
            both.grade
        );
    }

    #[test]
    fn a_request_no_published_type_holds_is_excluded_and_never_summed() {
        let cap = Capture::new(FLAVORS);
        let row = consult(
            &cap,
            &op("o", Some("AO"), Some("https://api.example/v2.1")),
            &ask(32_000, 64 * 1024 * 1024 * 1024),
            None,
            NOW,
        );
        let Grade::Excluded { reason } = &row.grade else {
            panic!("expected Excluded, got {:?}", row.grade);
        };
        assert!(reason.contains("never summed"), "{reason}");
        assert!(
            reason.contains("3 read"),
            "broken and zero are dropped: {reason}"
        );
    }

    /// The defect the first live run found, pinned. A one-pod request against
    /// three adequate flavours read as «no published instance type holds the
    /// whole request», because `pods` was being compared against a list that
    /// cannot carry it. It is now named as not compared, and the extended
    /// resource below still excludes — the two cases must not collapse.
    #[test]
    fn pod_slots_are_not_compared_against_an_instance_type_and_the_reader_is_told() {
        let cap = Capture::new(FLAVORS);
        let mut a = ask(500, 512 * 1024 * 1024);
        a.requests.insert("pods".to_string(), 1);
        let row = consult(
            &cap,
            &op("o", Some("AO"), Some("https://api.example/v2.1")),
            &a,
            None,
            NOW,
        );
        assert!(
            matches!(&row.grade, Grade::CapacityUnconfirmed { offer, .. } if offer == "tiny"),
            "a one-pod request must not exclude every flavour: {:?}",
            row.grade
        );
        let out = render(&[row], &a);
        assert!(out.contains("not compared: pods"), "{out}");
        assert!(out.contains("not sold by the pod slot"), "{out}");
        // And the figure itself is not printed as if it had been weighed.
        assert!(!out.contains("pods 1"), "{out}");
    }

    /// An extended resource cannot be matched against a flavour list of vcpus
    /// and ram, so the flavour does not hold the request. The branch that
    /// «ignores what it does not understand» would recommend a CPU-only shape
    /// for a GPU workload.
    #[test]
    fn a_resource_the_operator_does_not_publish_is_not_a_resource_it_has() {
        let cap = Capture::new(FLAVORS);
        let mut a = ask(500, 512 * 1024 * 1024);
        a.requests.insert("nvidia.com/gpu".to_string(), 1);
        let row = consult(
            &cap,
            &op("o", Some("AO"), Some("https://api.example/v2.1")),
            &a,
            None,
            NOW,
        );
        assert!(
            matches!(row.grade, Grade::Excluded { .. }),
            "{:?}",
            row.grade
        );
    }

    /// D7's order: residency is applied **before any consultation**. Proved by
    /// a fetcher that panics if it is reached.
    #[test]
    fn a_forbidden_country_is_not_consulted_at_all() {
        let allowed: BTreeSet<String> = ["AO".to_string()].into_iter().collect();
        let row = consult(
            &NeverCalled,
            &op("za", Some("ZA"), Some("https://api.example/v2.1")),
            &ask(500, 512 * 1024 * 1024),
            Some(&allowed),
            NOW,
        );
        let Grade::Excluded { reason } = &row.grade else {
            panic!("expected Excluded, got {:?}", row.grade);
        };
        assert!(reason.contains("not consulted at all"), "{reason}");

        // And an operator whose country was never determined is excluded the
        // same way: an unknown country is never read as an allowed one.
        let unknown = consult(
            &NeverCalled,
            &op("x", None, Some("https://api.example/v2.1")),
            &ask(500, 512 * 1024 * 1024),
            Some(&allowed),
            NOW,
        );
        assert!(
            matches!(&unknown.grade, Grade::Excluded { reason } if reason.contains("never determined")),
            "{:?}",
            unknown.grade
        );
    }

    /// An entry with no recorded endpoint is never called — which is every
    /// entry the release ships today.
    #[test]
    fn an_unverified_entry_is_never_called_and_grades_unknown() {
        let row = consult(
            &NeverCalled,
            &op("o", Some("AO"), None),
            &ask(500, 512 * 1024 * 1024),
            None,
            NOW,
        );
        let Grade::Unknown { reason } = &row.grade else {
            panic!("expected Unknown, got {:?}", row.grade);
        };
        assert!(reason.contains("PROVIDER_API_UNVERIFIED"), "{reason}");
        assert!(reason.contains("nothing to read"), "{reason}");
    }

    /// Unreachable grades *unknown with the reason*, never «no offer» — the
    /// distinction D7 draws and the one an operator acts on.
    #[test]
    fn an_unreachable_endpoint_grades_unknown_with_the_reason() {
        let row = consult(
            &Refuse,
            &op("o", Some("AO"), Some("https://api.example/v2.1")),
            &ask(500, 512 * 1024 * 1024),
            None,
            NOW,
        );
        let Grade::Unknown { reason } = &row.grade else {
            panic!("expected Unknown, got {:?}", row.grade);
        };
        assert!(reason.contains("version document"), "{reason}");
        assert!(reason.contains("connection refused"), "{reason}");
    }

    #[test]
    fn a_flavor_missing_a_figure_is_dropped_and_never_defaulted() {
        let f = parse_flavors(FLAVORS).expect("parses");
        assert_eq!(
            f.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
            vec!["tiny", "small", "large"],
            "`broken` has no vcpus and `zero` has nothing: a missing figure is not a zero"
        );
        assert_eq!(f[0].capacity["cpu"], 1000, "vcpus are millicores here");
        assert_eq!(
            f[0].capacity["memory"],
            512 * 1024 * 1024,
            "ram is MiB there"
        );
        // An id stands in for a missing name rather than the row disappearing.
        let by_id =
            parse_flavors(r#"{"flavors":[{"id":"42","vcpus":1,"ram":512}]}"#).expect("parses");
        assert_eq!(by_id[0].name, "42");
        assert!(parse_flavors("not json").is_err());
    }

    fn with_availability(
        declared_on: &str,
        valid_until: &str,
        capacity: &[(&str, &str)],
        source: &str,
    ) -> Operator {
        Operator {
            availability: Some(Availability {
                declared_on: declared_on.into(),
                valid_until: valid_until.into(),
                capacity: capacity
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                source: source.into(),
            }),
            ..op("o", Some("AO"), Some("https://api.example/v2.1"))
        }
    }

    /// The only rung that can be `recommended`, and the proof it is reachable
    /// at all — a variant that nothing constructs is a rung that does not
    /// exist, which is the dead-code defect this ADR met five times.
    ///
    /// Note what it does NOT do: it does not dial anybody. A figure the
    /// operator declared makes the flavour list redundant, so `NeverCalled`
    /// proves no read happened.
    #[test]
    fn a_dated_sufficient_declaration_is_the_one_thing_that_reaches_recommended() {
        let row = consult(
            &NeverCalled,
            &with_availability(
                "2026-12-10",
                "2027-01-10",
                &[("cpu", "4"), ("memory", "16Gi")],
                "the operator's capacity statement of 2026-12-10",
            ),
            &ask(500, 512 * 1024 * 1024),
            None,
            NOW,
        );
        let Grade::Recommended { offer, valid_until } = &row.grade else {
            panic!("expected Recommended, got {:?}", row.grade);
        };
        assert_eq!(valid_until, "2027-01-10");
        assert!(
            offer.contains("cpu 4") && offer.contains("memory 16Gi"),
            "{offer}"
        );
        assert!(
            offer.contains("capacity statement"),
            "the source is named: {offer}"
        );
        // And the printed form says it is not a reservation.
        let out = render(&[row], &ask(500, 512 * 1024 * 1024));
        assert!(out.contains("no reservation is promised"), "{out}");
        assert!(
            !out.contains("no offer is RECOMMENDED"),
            "that line is for when nothing reached the rung: {out}"
        );
    }

    /// Four ways a declaration drops a rung, each naming which. The one that
    /// matters most: expired is UNKNOWN, not «no offer» and not «still holds».
    #[test]
    fn a_declaration_that_is_not_all_four_things_drops_a_rung_and_says_which() {
        let a = ask(500, 512 * 1024 * 1024);

        // 1. Expired.
        let expired = consult(
            &NeverCalled,
            &with_availability(
                "2026-01-01",
                "2026-06-01",
                &[("cpu", "4"), ("memory", "16Gi")],
                "s",
            ),
            &a,
            None,
            NOW,
        );
        let Grade::Unknown { reason } = &expired.grade else {
            panic!("expected Unknown, got {:?}", expired.grade);
        };
        assert!(reason.contains("expired on 2026-06-01"), "{reason}");
        assert!(reason.contains("never 'no offer'"), "{reason}");

        // 2. Not explicit: a figure with no provenance.
        let anon = consult(
            &NeverCalled,
            &with_availability("2026-12-10", "2027-01-10", &[("cpu", "4")], "   "),
            &a,
            None,
            NOW,
        );
        assert!(
            matches!(&anon.grade, Grade::Unknown { reason } if reason.contains("not explicit")),
            "{:?}",
            anon.grade
        );

        // 3. Insufficient: EXCLUDED, which is a different answer from unknown.
        let small = consult(
            &NeverCalled,
            &with_availability(
                "2026-12-10",
                "2027-01-10",
                &[("cpu", "100m"), ("memory", "16Gi")],
                "s",
            ),
            &a,
            None,
            NOW,
        );
        let Grade::Excluded { reason } = &small.grade else {
            panic!("expected Excluded, got {:?}", small.grade);
        };
        assert!(reason.contains("100m"), "{reason}");

        // 4. Silent about a resource the request needs. Not a zero, and not a
        //    pass: a resource not declared is not a resource available.
        let partial = consult(
            &NeverCalled,
            &with_availability("2026-12-10", "2027-01-10", &[("cpu", "4")], "s"),
            &a,
            None,
            NOW,
        );
        assert!(
            matches!(&partial.grade, Grade::Unknown { reason } if reason.contains("'memory'")),
            "{:?}",
            partial.grade
        );

        // And a validity that is not a date at all is expired, never valid.
        let nodate = consult(
            &NeverCalled,
            &with_availability(
                "2026-12-10",
                "soon",
                &[("cpu", "4"), ("memory", "16Gi")],
                "s",
            ),
            &a,
            None,
            NOW,
        );
        assert!(
            matches!(&nodate.grade, Grade::Unknown { reason } if reason.contains("treated as expired")),
            "{:?}",
            nodate.grade
        );
    }

    /// Every operator the RELEASE ships must be unreachable: none has an
    /// endpoint and none has a declaration, so `consult_all` over the shipped
    /// catalogue dials nobody. This is the assertion that stops a future entry
    /// from quietly acquiring a URL nobody verified.
    #[test]
    fn the_shipped_catalogue_dials_nobody() {
        let c = cat::shipped().expect("the shipped catalogue");
        let rows = consult_all(&NeverCalled, &c, &ask(500, 512 * 1024 * 1024), None, NOW);
        assert_eq!(rows.len(), c.operators.len());
        for r in &rows {
            assert!(
                matches!(&r.grade, Grade::Unknown { reason } if reason.contains("PROVIDER_API_UNVERIFIED")),
                "operator {} is reachable and should not be: {:?}",
                r.operator,
                r.grade
            );
        }
        let out = render(&rows, &ask(500, 512 * 1024 * 1024));
        assert!(out.contains("no offer is RECOMMENDED"), "{out}");
    }

    /// The other half of this phase's gate: the suggestions appear even when
    /// the local decision found no eligible destination. `render` does not
    /// read the local outcome at all, which is how that is guaranteed rather
    /// than remembered.
    #[test]
    fn the_suggestions_are_rendered_with_no_eligible_destination_present() {
        let cap = Capture::new(FLAVORS);
        let rows = consult_all(
            &cap,
            &cat::parse_catalogue(
                r#"{"schemaVersion":1,
                    "provenance":{"measuredOn":"2026-12-14","source":"t","validUntil":"2027-06-14"},
                    "africanCountries":["AO"],
                    "operators":[{"id":"o","name":"Op","country":"AO","multinational":false,
                      "apiStatus":"PROVIDER_API_READ_ONLY","apiStatusReason":"r",
                      "endpoints":[{"kind":"openstack-compute","url":"https://api.example/v2.1"}],
                      "regions":[]}]}"#,
            )
            .expect("parses"),
            &ask(500, 512 * 1024 * 1024),
            None,
            NOW,
        );
        let out = render(&rows, &ask(500, 512 * 1024 * 1024));
        assert!(out.contains("capacity unconfirmed"), "{out}");
        assert!(out.contains("1 operator(s) consulted"), "{out}");
    }

    /// The printed answer, and the rung that must stay visibly empty.
    #[test]
    fn the_rendered_answer_says_that_nothing_is_recommended() {
        let cap = Capture::new(FLAVORS);
        let rows = vec![consult(
            &cap,
            &op("o", Some("AO"), Some("https://api.example/v2.1")),
            &ask(500, 512 * 1024 * 1024),
            None,
            NOW,
        )];
        let out = render(&rows, &ask(500, 512 * 1024 * 1024));
        assert!(out.contains("capacity unconfirmed"), "{out}");
        assert!(out.contains("no offer is RECOMMENDED"), "{out}");
        assert!(out.contains("never promoted"), "{out}");
        // The ask is named, so «it fits» can be checked rather than believed.
        assert!(
            out.contains("cpu 500m") && out.contains("memory 512Mi"),
            "{out}"
        );
    }
}
