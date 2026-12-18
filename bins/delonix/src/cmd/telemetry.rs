//! `kind: Telemetry` — one document says FROM and TO (ADR-0124 D1).
//!
//! The owner's decision of 2026-12-18 was the Kind, in `core`, and not a
//! `telemetry:` block on the four Kinds that carry workloads: one pipeline
//! usually spans several workloads **and** an engine-wide source
//! (`engine: true`), which a block bound to a single workload cannot express.
//!
//! This module is the DOCUMENT: the spec, what the spec is allowed to say, and
//! the refusals. It renders nothing and runs nothing — the renderer that turns
//! a document into a collector configuration, and the `delonix-otel` system
//! container that runs it, are the slices after this one (ADR-0124 D2). That is
//! also why `kinds::TELEMETRY` is `in_stack: false` for now, with the reason in
//! `stack_group_absent_reason`: a Kind inside the apply that nothing applies
//! would promise work the engine does not do.
//!
//! # What a destination may be sent, and why the table is not a guess
//!
//! Every row of [`DESTINATIONS`] was measured on 2026-12-18, in the artefacts
//! and not in the documentation (`.handoffs/delonix/adr-0124-fase2/`):
//!
//! - The exporter side, from `otelcol-contrib components` on
//!   `otel/opentelemetry-collector-contrib:0.161.0`
//!   (`sha256:fd328de2…`): 48 exporters, each with a stability per signal.
//!   There is **no** `loki` exporter and **no** `gelf` exporter in that build,
//!   which is why Loki and Graylog are reached over OTLP and not by an exporter
//!   of their own name.
//! - The receiver side, where it is narrower than the exporter. Two are:
//!   **Loki** takes OTLP logs at `POST /otlp/v1/logs` and nothing else, and
//!   **Graylog**'s OpenTelemetry input — which arrived in **6.2.0**, so the
//!   `6.1` this ADR was first drafted against does not have it — knows only
//!   `ExportLogsServiceRequest`: its `org/graylog/inputs/otel` package holds
//!   `OTelLogsCodec` and `OTelLogsService`, and no metrics or traces service
//!   exists in it at all. The owner pinned `graylog/graylog:7.2`.
//!
//! The distinction the table keeps is the one that matters: an exporter being
//! able to CARRY a signal is not the destination being able to RECEIVE it. The
//! `otlp_grpc` exporter is `Stable` for all three, and sending traces to
//! Graylog over it would still arrive nowhere — a send that succeeds against a
//! destination that stores nothing is exactly the failure D5 exists to catch,
//! so it is refused here at the document instead.

use std::collections::BTreeMap;

use delonix_model::{Error, Result};
use serde::Deserialize;

/// One of the three signals OpenTelemetry carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Signal {
    Logs,
    Metrics,
    Traces,
}

impl Signal {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Signal::Logs => "logs",
            Signal::Metrics => "metrics",
            Signal::Traces => "traces",
        }
    }
}

/// A destination kind: what the engine knows how to reach, with the signals it
/// sends there by default and the ones it accepts at all.
pub(crate) struct DestinationKind {
    /// The key a person writes under `spec.to` (`- loki: http://loki:3100`).
    pub kind: &'static str,
    /// The contrib exporter the renderer will use (ADR-0124 D4).
    pub exporter: &'static str,
    /// Sent when the document does not say `signals:`.
    pub default_signals: &'static [Signal],
    /// Everything this destination can receive. A `signals:` outside this set
    /// is refused, with the reason, rather than configured into a silence.
    pub accepts: &'static [Signal],
    /// Why `accepts` is narrower than all three, for the refusal to quote.
    /// Empty when it is not narrower.
    pub narrower_because: &'static str,
}

const LOGS: &[Signal] = &[Signal::Logs];
const METRICS: &[Signal] = &[Signal::Metrics];
const ALL: &[Signal] = &[Signal::Logs, Signal::Metrics, Signal::Traces];
const LOGS_TRACES: &[Signal] = &[Signal::Logs, Signal::Traces];

/// The destinations of ADR-0124 D4, each with its measured capability.
pub(crate) const DESTINATIONS: &[DestinationKind] = &[
    DestinationKind {
        kind: "prometheus",
        exporter: "prometheus_remote_write",
        default_signals: METRICS,
        accepts: METRICS,
        narrower_because:
            "the `prometheus_remote_write` exporter carries metrics only — its logs and \
             traces stability are both `Undefined` in contrib 0.161.0",
    },
    DestinationKind {
        kind: "loki",
        exporter: "otlp_http",
        default_signals: LOGS,
        accepts: LOGS,
        narrower_because:
            "Loki's native OTLP endpoint is `POST /otlp/v1/logs`: logs and nothing else \
             (measured on Loki 3.3.2 — HTTP 204, and the canary came back through \
             `query_range`)",
    },
    DestinationKind {
        kind: "graylog",
        exporter: "otlp_grpc",
        default_signals: LOGS,
        accepts: LOGS,
        narrower_because:
            "Graylog's OpenTelemetry input takes logs only: `org/graylog/inputs/otel` holds \
             `OTelLogsCodec`/`OTelLogsService` and the handler knows only \
             `ExportLogsServiceRequest` (read in the jar of `graylog/graylog:7.2`). It also \
             needs Graylog >= 6.2 — the input arrived in 6.2.0",
    },
    DestinationKind {
        kind: "otlp",
        exporter: "otlp_grpc",
        default_signals: ALL,
        accepts: ALL,
        narrower_because: "",
    },
    DestinationKind {
        kind: "elasticsearch",
        exporter: "elasticsearch",
        default_signals: LOGS,
        accepts: LOGS_TRACES,
        narrower_because: "the `elasticsearch` exporter is `Beta` for logs and traces but only \
             `Development` for metrics in contrib 0.161.0",
    },
    DestinationKind {
        kind: "opensearch",
        exporter: "opensearch",
        default_signals: LOGS,
        accepts: LOGS_TRACES,
        narrower_because: "the `opensearch` exporter is `Alpha` for logs and traces but only \
             `Development` for metrics in contrib 0.161.0",
    },
    DestinationKind {
        kind: "kafka",
        exporter: "kafka",
        default_signals: LOGS,
        accepts: ALL,
        narrower_because: "",
    },
    DestinationKind {
        kind: "splunk",
        exporter: "splunk_hec",
        default_signals: LOGS,
        accepts: ALL,
        narrower_because: "",
    },
    DestinationKind {
        kind: "syslog",
        exporter: "syslog",
        default_signals: LOGS,
        accepts: LOGS,
        narrower_because:
            "the `syslog` exporter is `Alpha` for logs and `Undefined` for metrics and \
             traces in contrib 0.161.0",
    },
];

pub(crate) fn destination(kind: &str) -> Option<&'static DestinationKind> {
    DESTINATIONS.iter().find(|d| d.kind == kind)
}

/// The destination kinds, for a refusal to list.
pub(crate) fn destination_kinds() -> String {
    DESTINATIONS
        .iter()
        .map(|d| d.kind)
        .collect::<Vec<_>>()
        .join("|")
}

/// The key a `secretRef` reads when the document does not name one.
///
/// A default and not a refusal, because the catalog's other reference does the
/// same (`Environment`'s kubeconfig has `DEFAULT_KUBECONFIG_KEY`) and because
/// every destination here authenticates with exactly one opaque string. It is
/// a named constant so the renderer and the refusal quote the same word.
pub(crate) const DEFAULT_SECRET_KEY: &str = "token";

/// A credential by reference — the same shape as the rest of the catalog.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub(crate) struct SecretRef {
    /// Name of the `kind: Secret` (or `delonix secret set <name>`) record.
    pub name: String,
    /// Key inside it. Default [`DEFAULT_SECRET_KEY`].
    #[serde(default)]
    pub key: Option<String>,
}

/// A credential a destination will be given, with the key already resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedSecret {
    pub name: String,
    pub key: String,
}

/// Where the telemetry comes from. At least one of these has to say something:
/// a document with an empty `from` would render a collector that scrapes
/// nothing, start cleanly, and report nothing wrong.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub(crate) struct Source {
    /// Every workload of this `kind: Stack`.
    #[serde(default)]
    pub stack: Option<String>,
    /// Workloads carrying these labels, whatever stack they belong to.
    #[serde(default)]
    pub workloads: Option<BTreeMap<String, String>>,
    /// A `kind: KubernetesCluster` this engine made.
    #[serde(default)]
    pub cluster: Option<String>,
    /// VMs by name — the `node_exporter` the image already ships, plus OTLP
    /// from inside the guest (ADR-0124 D3).
    #[serde(default)]
    pub vms: Option<Vec<String>>,
    /// The engine itself: a scrape of `serve api /metrics`.
    #[serde(default)]
    pub engine: bool,
}

impl Source {
    /// Whether this `from` names anything at all.
    pub(crate) fn is_empty(&self) -> bool {
        self.stack.is_none()
            && self.workloads.as_ref().is_none_or(BTreeMap::is_empty)
            && self.cluster.is_none()
            && self.vms.as_ref().is_none_or(Vec::is_empty)
            && !self.engine
    }
}

/// One entry of `spec.to`: `- <kind>: <endpoint>`, plus the optional overrides.
///
/// The endpoint is the KEY and not a `kind:`/`url:` pair, because that is the
/// form the owner decided: `- loki: http://loki:3100` reads as one line about
/// one destination. The cost is that the kind arrives in a flattened map, so
/// "exactly one, and it is a destination this engine knows" is checked here
/// rather than by the deserializer.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub(crate) struct Destination {
    /// Overrides the destination kind's default signals.
    #[serde(default)]
    pub signals: Option<Vec<Signal>>,
    /// The credential, when the destination needs one.
    #[serde(default, rename = "secretRef")]
    pub secret_ref: Option<SecretRef>,
    /// `<destination kind>: <endpoint>` — exactly one entry.
    #[serde(flatten)]
    pub endpoint: BTreeMap<String, String>,
}

/// `spec` of `kind: Telemetry`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub(crate) struct TelemetrySpec {
    /// What is collected.
    #[serde(default)]
    pub from: Source,
    /// Where it is sent.
    #[serde(default)]
    pub to: Vec<Destination>,
}

/// Names accepted in the `kind: Telemetry` `spec`, for the unknown-field
/// warning.
pub(crate) const TELEMETRY_SPEC_FIELDS: &[&str] = &["from", "to"];

/// One destination, resolved: the kind, its endpoint and the signals it will
/// actually be sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedDestination {
    pub kind: &'static str,
    pub exporter: &'static str,
    pub endpoint: String,
    pub signals: Vec<Signal>,
    pub secret: Option<ResolvedSecret>,
}

/// Check a `Telemetry` document and resolve its destinations.
///
/// Every refusal names the document, the entry and what to write instead: a
/// telemetry pipeline that is wrong is silent by nature, so the moment to be
/// loud about it is here.
pub(crate) fn validate_spec(name: &str, spec: &TelemetrySpec) -> Result<Vec<ResolvedDestination>> {
    let err = |m: String| Error::Invalid(format!("Telemetry '{name}': {m}"));

    if spec.from.is_empty() {
        return Err(err(super::po::t(
            "spec.from names no source (use stack, workloads, cluster, vms or engine: true) — a Telemetry that collects nothing would start cleanly and report nothing wrong",
        )
        .into()));
    }
    if spec.to.is_empty() {
        return Err(err(super::po::t(
            "spec.to is empty: there is nowhere to send to",
        )
        .into()));
    }

    let mut out = Vec::with_capacity(spec.to.len());
    let mut seen: Vec<&'static str> = Vec::new();
    for (i, dest) in spec.to.iter().enumerate() {
        let at = (i + 1).to_string();
        let keys: Vec<&String> = dest.endpoint.keys().collect();
        let key = match keys.len() {
            1 => keys[0].as_str(),
            0 => {
                return Err(err(super::po::tf(
                    "spec.to[{at}] names no destination — write one '<kind>: <endpoint>' ({kinds})",
                    &[("at", &at), ("kinds", &destination_kinds())],
                )))
            }
            _ => {
                let mut names: Vec<&str> = keys.iter().map(|k| k.as_str()).collect();
                names.sort_unstable();
                return Err(err(super::po::tf(
                    "spec.to[{at}] names {n} destinations at once ({names}) — one entry per destination",
                    &[("at", &at), ("n", &keys.len().to_string()), ("names", &names.join(", "))],
                )));
            }
        };
        let Some(known) = destination(key) else {
            return Err(err(super::po::tf(
                "spec.to[{at}]: '{key}' is not a destination this engine reaches ({kinds})",
                &[("at", &at), ("key", key), ("kinds", &destination_kinds())],
            )));
        };
        let endpoint = dest.endpoint[key].trim();
        if endpoint.is_empty() {
            return Err(err(super::po::tf(
                "spec.to[{at}]: '{key}' has no endpoint",
                &[("at", &at), ("key", key)],
            )));
        }
        if seen.contains(&known.kind) {
            return Err(err(super::po::tf(
                "spec.to names '{key}' twice — one entry per destination, with its own signals",
                &[("key", key)],
            )));
        }
        seen.push(known.kind);

        let signals: Vec<Signal> = match &dest.signals {
            None => known.default_signals.to_vec(),
            Some(asked) if asked.is_empty() => {
                return Err(err(super::po::tf(
                    "spec.to[{at}]: '{key}' has signals: [] — remove the key to get the default, or name the signals",
                    &[("at", &at), ("key", key)],
                )))
            }
            Some(asked) => {
                for s in asked {
                    if !known.accepts.contains(s) {
                        return Err(err(super::po::tf(
                            "spec.to[{at}]: '{key}' cannot receive {signal} — {why}",
                            &[
                                ("at", &at),
                                ("key", key),
                                ("signal", s.as_str()),
                                ("why", known.narrower_because),
                            ],
                        )));
                    }
                }
                let mut v = asked.clone();
                v.sort_unstable();
                v.dedup();
                v
            }
        };

        out.push(ResolvedDestination {
            kind: known.kind,
            exporter: known.exporter,
            endpoint: endpoint.to_string(),
            signals,
            secret: dest.secret_ref.as_ref().map(|s| ResolvedSecret {
                name: s.name.clone(),
                key: s
                    .key
                    .clone()
                    .unwrap_or_else(|| DEFAULT_SECRET_KEY.to_string()),
            }),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(yaml: &str) -> TelemetrySpec {
        serde_yaml::from_str(yaml).expect("the fixture parses")
    }

    fn refusal(yaml: &str) -> String {
        validate_spec("obs", &spec(yaml))
            .expect_err("expected a refusal")
            .to_string()
    }

    #[test]
    fn the_document_of_the_adr_is_accepted_and_resolves_its_defaults() {
        let got = validate_spec(
            "obs",
            &spec(
                "from:\n  stack: gdg-arvore\nto:\n  - prometheus: http://prometheus:9090\n  - loki: http://loki:3100\n  - graylog: graylog:4317\n  - otlp: https://otlp.example.com\n",
            ),
        )
        .expect("the ADR's own example is valid");
        assert_eq!(
            got.iter()
                .map(|d| (d.kind, d.signals.clone()))
                .collect::<Vec<_>>(),
            vec![
                ("prometheus", vec![Signal::Metrics]),
                ("loki", vec![Signal::Logs]),
                ("graylog", vec![Signal::Logs]),
                ("otlp", vec![Signal::Logs, Signal::Metrics, Signal::Traces]),
            ],
            "each destination gets the signals its kind receives by default",
        );
        assert_eq!(
            got[0].exporter, "prometheus_remote_write",
            "the exporter comes from the table, not from the name",
        );
        assert_eq!(
            got[1].exporter, "otlp_http",
            "Loki is reached over OTLP/HTTP"
        );
    }

    /// The measurement of 2026-12-18, turned into a refusal.
    #[test]
    fn graylog_refuses_metrics_and_says_what_was_read_in_the_jar() {
        let msg = refusal(
            "from:\n  engine: true\nto:\n  - graylog: graylog:4317\n    signals: [metrics]\n",
        );
        assert!(
            msg.contains("cannot receive metrics"),
            "the signal has to be named: {msg}",
        );
        assert!(
            msg.contains("ExportLogsServiceRequest"),
            "and the reason has to be the measurement, not an opinion: {msg}",
        );
    }

    #[test]
    fn loki_refuses_traces_because_its_endpoint_is_logs_only() {
        let msg = refusal(
            "from:\n  engine: true\nto:\n  - loki: http://loki:3100\n    signals: [traces]\n",
        );
        assert!(msg.contains("cannot receive traces"), "{msg}");
        assert!(
            msg.contains("/otlp/v1/logs"),
            "the endpoint is the evidence: {msg}"
        );
    }

    #[test]
    fn otlp_accepts_all_three() {
        let got = validate_spec(
            "obs",
            &spec("from:\n  engine: true\nto:\n  - otlp: https://o.example.com\n    signals: [traces, logs, metrics]\n"),
        )
        .expect("an OTLP backend receives every signal");
        assert_eq!(
            got[0].signals,
            vec![Signal::Logs, Signal::Metrics, Signal::Traces],
            "sorted, so the rendered configuration does not depend on the order typed",
        );
    }

    #[test]
    fn a_source_that_names_nothing_is_refused() {
        let msg = refusal("to:\n  - loki: http://loki:3100\n");
        assert!(msg.contains("names no source"), "{msg}");
        assert!(
            msg.contains("report nothing wrong"),
            "the refusal says WHY silence is the danger: {msg}",
        );
    }

    #[test]
    fn an_empty_destination_list_is_refused() {
        let msg = refusal("from:\n  engine: true\nto: []\n");
        assert!(msg.contains("nowhere to send"), "{msg}");
    }

    #[test]
    fn an_unknown_destination_kind_is_refused_and_the_known_ones_listed() {
        let msg = refusal("from:\n  engine: true\nto:\n  - datadog: https://dd.example.com\n");
        assert!(msg.contains("'datadog' is not a destination"), "{msg}");
        assert!(
            msg.contains("prometheus|loki|graylog|otlp"),
            "the alternatives have to be in the message: {msg}",
        );
    }

    #[test]
    fn two_destinations_in_one_entry_are_refused() {
        let msg = refusal(
            "from:\n  engine: true\nto:\n  - loki: http://loki:3100\n    graylog: graylog:4317\n",
        );
        assert!(msg.contains("names 2 destinations at once"), "{msg}");
        assert!(
            msg.contains("graylog, loki"),
            "both have to be named: {msg}"
        );
    }

    #[test]
    fn an_entry_with_no_destination_at_all_is_refused() {
        let msg = refusal("from:\n  engine: true\nto:\n  - signals: [logs]\n");
        assert!(msg.contains("names no destination"), "{msg}");
    }

    #[test]
    fn an_empty_endpoint_is_refused() {
        let msg = refusal("from:\n  engine: true\nto:\n  - loki: \"  \"\n");
        assert!(msg.contains("has no endpoint"), "{msg}");
    }

    #[test]
    fn the_same_destination_twice_is_refused() {
        let msg = refusal(
            "from:\n  engine: true\nto:\n  - loki: http://a:3100\n  - loki: http://b:3100\n",
        );
        assert!(msg.contains("names 'loki' twice"), "{msg}");
    }

    #[test]
    fn signals_explicitly_empty_is_refused_rather_than_read_as_the_default() {
        let msg =
            refusal("from:\n  engine: true\nto:\n  - loki: http://loki:3100\n    signals: []\n");
        assert!(
            msg.contains("remove the key to get the default"),
            "an empty list is a mistake with a silent reading: {msg}",
        );
    }

    /// Every `accepts` narrower than all three owes a reason, and every one
    /// that is not narrower owes none: otherwise a refusal would quote an
    /// empty string at the operator.
    #[test]
    fn every_narrowed_destination_carries_its_measurement() {
        for d in DESTINATIONS {
            let narrowed = d.accepts.len() < 3;
            assert_eq!(
                narrowed,
                !d.narrower_because.is_empty(),
                "'{}' : accepts {} signals and narrower_because is {:?}",
                d.kind,
                d.accepts.len(),
                d.narrower_because,
            );
            for s in d.default_signals {
                assert!(
                    d.accepts.contains(s),
                    "'{}' sends {} by default but does not accept it",
                    d.kind,
                    s.as_str(),
                );
            }
        }
    }

    #[test]
    fn a_secret_ref_resolves_its_key_and_defaults_when_none_is_named() {
        let got = validate_spec(
            "obs",
            &spec(
                "from:\n  engine: true\nto:\n  - graylog: graylog:4317\n    secretRef:\n      name: graylog-otlp\n      key: bearerToken\n  - loki: http://loki:3100\n    secretRef:\n      name: loki-basic\n",
            ),
        )
        .expect("both references are well formed");
        assert_eq!(
            got[0].secret,
            Some(ResolvedSecret {
                name: "graylog-otlp".into(),
                key: "bearerToken".into()
            }),
            "a named key is carried through verbatim",
        );
        assert_eq!(
            got[1].secret,
            Some(ResolvedSecret {
                name: "loki-basic".into(),
                key: DEFAULT_SECRET_KEY.into()
            }),
            "and an unnamed one resolves to the documented default, here and not in the renderer",
        );
    }

    #[test]
    fn a_destination_with_no_credential_resolves_to_none() {
        let got = validate_spec(
            "obs",
            &spec("from:\n  engine: true\nto:\n  - loki: http://loki:3100\n"),
        )
        .expect("a destination needs no credential");
        assert_eq!(got[0].secret, None);
    }

    #[test]
    fn the_spec_field_list_matches_the_struct() {
        let schema = schemars::schema_for!(TelemetrySpec);
        let json = serde_json::to_value(&schema).expect("the schema serializes");
        let props = json["properties"].as_object().expect("an object schema");
        let mut named: Vec<&str> = props.keys().map(String::as_str).collect();
        named.sort_unstable();
        let mut declared = TELEMETRY_SPEC_FIELDS.to_vec();
        declared.sort_unstable();
        assert_eq!(
            named, declared,
            "TELEMETRY_SPEC_FIELDS is what the unknown-field warning reads: a field missing from it warns about itself",
        );
    }
}
