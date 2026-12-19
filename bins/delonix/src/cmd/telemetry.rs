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

use super::kinds as k;
use std::collections::BTreeMap;

use delonix_model::{Error, Result};
use serde::{Deserialize, Serialize};

/// One of the three signals OpenTelemetry carries.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize, schemars::JsonSchema,
)]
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

/// How a destination's exporter is told its address.
///
/// Measured on 2026-12-18 by handing each exporter an `endpoint:` and running
/// `validate` on the pinned collector (`otel/opentelemetry-collector-contrib`
/// `0.161.0`). Seven took it; two did not, and said so by name:
///
/// - `'kafkaexporter.Config' has invalid keys: endpoint` — it wants
///   `brokers: [host:port]`.
/// - `'opensearchexporter.Config' has invalid keys: endpoint` — it nests the
///   HTTP client, so the address goes under `http:`.
///
/// Rendering `endpoint:` for those two would produce a file the collector
/// refuses to start with, which is the one failure this document exists to
/// prevent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EndpointShape {
    /// `endpoint: <address>`.
    Endpoint,
    /// `brokers: [<address>]`.
    Brokers,
    /// `http: {endpoint: <address>}`.
    HttpBlock,
}

/// Where a destination's exporter carries its credential.
///
/// Measured the same way, on the same image:
///
/// - `headers: {Authorization: "Bearer x"}` validated for
///   `prometheus_remote_write`, `otlp_grpc`, `otlp_http` and `elasticsearch`,
///   and for `opensearch` nested under `http:`.
/// - `splunk_hec` refuses to start without one: `requires a non-empty "token"`.
/// - `kafka` and `syslog` both answered `has invalid keys: headers`. They
///   authenticate through blocks of their own, which this slice does not
///   render, so a `secretRef` on either is refused rather than dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CredentialShape {
    /// `headers: {Authorization: "Bearer ${env:...}"}`.
    BearerHeader,
    /// The same header, nested under `http:` with the address.
    HttpBearerHeader,
    /// `token: ${env:...}` — and `splunk_hec` will not start without it.
    SplunkToken,
    /// The exporter takes no credential in a form this slice renders.
    Unsupported,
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
    /// Appended to the endpoint the document writes, so the person types the
    /// address of the SERVICE and the renderer writes the address the exporter
    /// needs. Measured on 2026-12-18 against the pinned collector, by pointing
    /// each exporter at a listener that logged the request line:
    ///
    /// - `otlp_http` with `endpoint: http://host/base` posted to
    ///   **`/base/v1/logs`** (`application/x-protobuf`): it appends the signal
    ///   path. Loki serves `POST /otlp/v1/logs`, so its endpoint is the
    ///   service address plus `/otlp` and the exporter completes it.
    /// - `prometheus_remote_write` with `endpoint: http://host/promw` posted to
    ///   **`/promw`**, six times, appending nothing. So Prometheus needs the
    ///   whole write path written out.
    ///
    /// A guess either way is a pipeline that reports success and stores
    /// nothing, which is what D5 exists to catch.
    pub endpoint_suffix: &'static str,
    /// How the renderer writes the address (measured; see [`EndpointShape`]).
    pub endpoint_shape: EndpointShape,
    /// How the renderer writes the credential (measured; see
    /// [`CredentialShape`]).
    pub credential: CredentialShape,
    /// Whether the exporter refuses an address without an explicit port.
    ///
    /// `otlp_grpc` does, whatever the scheme: with
    /// `endpoint: https://otlp.example.com` the pinned collector answered
    /// `exporters::otlp_grpc::clientconfig: address otlp.example.com: missing
    /// port in address`, and it accepted both `https://otlp.example.com:4317`
    /// and the bare `otlp.example.com:4317`. `otlp_http` has no such rule —
    /// `https://otlp.example.com` validated — because a URL without a port
    /// still has one by its scheme.
    pub requires_port: bool,
    /// Whether the exporter will not start without a credential.
    pub requires_credential: bool,
}

const LOGS: &[Signal] = &[Signal::Logs];
const METRICS: &[Signal] = &[Signal::Metrics];
const ALL: &[Signal] = &[Signal::Logs, Signal::Metrics, Signal::Traces];
const LOGS_TRACES: &[Signal] = &[Signal::Logs, Signal::Traces];

/// The named logs pipeline that carries the destinations reached through the
/// `syslog` exporter, and the transform in front of them. Named instances, not
/// the bare `logs`/`transform`, because the other logs destinations keep the
/// plain pipeline: the collector reads `<type>/<name>` as a distinct instance.
const SYSLOG_PIPELINE: &str = "logs/syslog";
const SYSLOG_TRANSFORM: &str = "transform/syslog";

/// Maps an OTLP log record onto the two fields the `syslog` exporter reads, so
/// the destination gets the record instead of RFC5424 nil values. See the
/// comment at the pipeline that uses it for what was measured.
fn syslog_transform() -> serde_yaml::Value {
    map(vec![(
        "log_statements",
        serde_yaml::Value::Sequence(vec![map(vec![
            ("context", serde_yaml::Value::from("log")),
            (
                "statements",
                seq([
                    // The body: without this the destination stores `- -`.
                    "set(attributes[\"message\"], body) where attributes[\"message\"] == nil"
                        .to_string(),
                    // The sender: without this the destination's `source` is `-`.
                    "set(attributes[\"hostname\"], resource.attributes[\"service.name\"]) \
                     where attributes[\"hostname\"] == nil"
                        .to_string(),
                ]),
            ),
        ])]),
    )])
}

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
        endpoint_suffix: "/api/v1/write",
        endpoint_shape: EndpointShape::Endpoint,
        credential: CredentialShape::BearerHeader,
        requires_port: false,
        requires_credential: false,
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
        endpoint_suffix: "/otlp",
        endpoint_shape: EndpointShape::Endpoint,
        credential: CredentialShape::BearerHeader,
        requires_port: false,
        requires_credential: false,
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
        endpoint_suffix: "",
        endpoint_shape: EndpointShape::Endpoint,
        credential: CredentialShape::BearerHeader,
        requires_port: true,
        requires_credential: false,
    },
    DestinationKind {
        kind: "otlp",
        exporter: "otlp_grpc",
        default_signals: ALL,
        accepts: ALL,
        narrower_because: "",
        endpoint_suffix: "",
        endpoint_shape: EndpointShape::Endpoint,
        credential: CredentialShape::BearerHeader,
        requires_port: true,
        requires_credential: false,
    },
    DestinationKind {
        kind: "elasticsearch",
        exporter: "elasticsearch",
        default_signals: LOGS,
        accepts: LOGS_TRACES,
        narrower_because: "the `elasticsearch` exporter is `Beta` for logs and traces but only \
             `Development` for metrics in contrib 0.161.0",
        endpoint_suffix: "",
        endpoint_shape: EndpointShape::Endpoint,
        credential: CredentialShape::BearerHeader,
        requires_port: false,
        requires_credential: false,
    },
    DestinationKind {
        kind: "opensearch",
        exporter: "opensearch",
        default_signals: LOGS,
        accepts: LOGS_TRACES,
        narrower_because: "the `opensearch` exporter is `Alpha` for logs and traces but only \
             `Development` for metrics in contrib 0.161.0",
        endpoint_suffix: "",
        endpoint_shape: EndpointShape::HttpBlock,
        credential: CredentialShape::HttpBearerHeader,
        requires_port: false,
        requires_credential: false,
    },
    DestinationKind {
        kind: "kafka",
        exporter: "kafka",
        default_signals: LOGS,
        accepts: ALL,
        narrower_because: "",
        endpoint_suffix: "",
        endpoint_shape: EndpointShape::Brokers,
        credential: CredentialShape::Unsupported,
        requires_port: false,
        requires_credential: false,
    },
    DestinationKind {
        kind: "splunk",
        exporter: "splunk_hec",
        default_signals: LOGS,
        accepts: ALL,
        narrower_because: "",
        endpoint_suffix: "",
        endpoint_shape: EndpointShape::Endpoint,
        credential: CredentialShape::SplunkToken,
        requires_port: false,
        requires_credential: true,
    },
    DestinationKind {
        kind: "syslog",
        exporter: "syslog",
        default_signals: LOGS,
        accepts: LOGS,
        narrower_because:
            "the `syslog` exporter is `Alpha` for logs and `Undefined` for metrics and \
             traces in contrib 0.161.0",
        endpoint_suffix: "",
        endpoint_shape: EndpointShape::Endpoint,
        credential: CredentialShape::Unsupported,
        requires_port: false,
        requires_credential: false,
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
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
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
#[derive(Debug, Default, Deserialize, Serialize, schemars::JsonSchema)]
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
#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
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
#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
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
    /// What the document wrote: the address of the SERVICE.
    pub endpoint: String,
    /// What the exporter is configured with: the service address plus the
    /// kind's measured suffix. Both are kept, because a refusal and a
    /// `telemetry config` want different ones — the person recognizes what
    /// they typed, the collector needs what it needs.
    pub exporter_endpoint: String,
    pub signals: Vec<Signal>,
    pub secret: Option<ResolvedSecret>,
}

/// Whether an address carries an explicit port.
///
/// The rule is Go's `net.SplitHostPort`, because that is what refuses the
/// address inside the collector: the port is what follows the last `:` of the
/// authority, and an IPv6 host brings its own colons inside brackets.
fn authority(endpoint: &str) -> &str {
    let rest = endpoint.split_once("://").map_or(endpoint, |(_, r)| r);
    rest.split(['/', '?']).next().unwrap_or(rest)
}

fn has_explicit_port(endpoint: &str) -> bool {
    let authority = authority(endpoint);
    let tail = match authority.rsplit_once(']') {
        Some((_, after)) => after,
        None => authority,
    };
    match tail.rsplit_once(':') {
        Some((_, port)) => !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()),
        None => false,
    }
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

        if known.requires_port && !has_explicit_port(endpoint) {
            return Err(err(super::po::tf(
                "spec.to[{at}]: '{key}' needs a port — the '{exporter}' exporter answers `address {host}: missing port in address` and refuses to start, whatever the scheme (measured on contrib 0.161.0)",
                &[
                    ("at", &at),
                    ("key", key),
                    ("exporter", known.exporter),
                    ("host", authority(endpoint)),
                ],
            )));
        }
        match (known.credential, dest.secret_ref.is_some()) {
            (CredentialShape::Unsupported, true) => {
                return Err(err(super::po::tf(
                    "spec.to[{at}]: '{key}' takes no secretRef — the '{exporter}' exporter answers `has invalid keys: headers` and authenticates through a block of its own, which this slice does not render",
                    &[("at", &at), ("key", key), ("exporter", known.exporter)],
                )))
            }
            _ if known.requires_credential && dest.secret_ref.is_none() => {
                return Err(err(super::po::tf(
                    "spec.to[{at}]: '{key}' needs a secretRef — the '{exporter}' exporter answers `requires a non-empty \"token\"` and refuses to start without one",
                    &[("at", &at), ("key", key), ("exporter", known.exporter)],
                )))
            }
            _ => {}
        }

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
            exporter_endpoint: format!(
                "{}{}",
                endpoint.trim_end_matches('/'),
                known.endpoint_suffix
            ),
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

/// The gRPC port the engine's collector listens on (ADR-0124 D2).
pub(crate) const OTLP_GRPC_PORT: u16 = 4317;
/// The HTTP port, the same two numbers every OTLP SDK defaults to.
pub(crate) const OTLP_HTTP_PORT: u16 = 4318;
/// Where the collector serves its OWN metrics, which is how D5's first question
/// — "what has it sent, and what failed?" — is answered without asking the
/// destination. The collector's default is `localhost:8888`, which nothing
/// outside the container could reach, so the renderer binds it wide.
pub(crate) const COLLECTOR_METRICS_PORT: u16 = 8888;

/// Where a destination's credential arrives, for the renderer to reference and
/// the supervisor to fill. One variable per destination kind, so two
/// destinations never share a token by accident.
pub(crate) fn credential_env(kind: &str) -> String {
    format!("DELONIX_TELEMETRY_{}_TOKEN", kind.to_uppercase())
}

fn map(pairs: Vec<(&str, serde_yaml::Value)>) -> serde_yaml::Value {
    map_owned(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

/// [`map`] for keys built at run time, such as `file_log/<container>`.
fn map_owned(pairs: Vec<(String, serde_yaml::Value)>) -> serde_yaml::Value {
    let mut m = serde_yaml::Mapping::new();
    for (k, v) in pairs {
        m.insert(serde_yaml::Value::from(k), v);
    }
    serde_yaml::Value::Mapping(m)
}

fn seq<I: IntoIterator<Item = String>>(items: I) -> serde_yaml::Value {
    serde_yaml::Value::Sequence(items.into_iter().map(serde_yaml::Value::from).collect())
}

/// The engine's own `/metrics`, as a Prometheus scrape target.
///
/// `serve api` listens on `$DELONIX_API_ADDR`, which defaults to
/// `unix:///run/delonix-mgmt.sock` (`bins/delonix-mgmt-bin/src/main.rs`), and
/// Prometheus cannot scrape a unix socket. So `engine: true` renders a scrape
/// only when the API is on TCP, and otherwise says exactly that instead of
/// writing a target that would never answer.
fn engine_scrape_target(addr: &str) -> std::result::Result<String, String> {
    let addr = addr.to_string();
    let rest = addr
        .split_once("://")
        .map(|(_, r)| r.to_string())
        .unwrap_or_else(|| addr.clone());
    if addr.starts_with("unix:") || rest.starts_with('/') {
        return Err(addr);
    }
    Ok(rest)
}

/// One container whose log the renderer will collect, as the registry knows it.
///
/// Resolved by `cmd_config` from the container store and passed in, for the
/// same reason the API address is: a renderer that reads the registry cannot
/// be tested without a registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CollectedContainer {
    /// `metadata.name` of the workload, as `delonix ps` shows it.
    pub name: String,
    /// The image reference, for the `container.image.name` attribute.
    pub image: String,
    /// The live log file the shim writes (`<root>/containers/<id>/log`).
    pub log_path: String,
    /// Whether the shim writes the CRI format in it (`--log-cri`), which is
    /// what decides the operators below.
    pub cri: bool,
    /// Every network this container is on, so the collector can be put where
    /// the workloads actually are instead of on a network guessed from a name.
    pub networks: Vec<String>,
}

/// The file the log shim rotates the live log into, once, at 1 MiB
/// (`crates/contexts/delonix-node/src/app/container_log.rs`).
fn rotated_log(live: &str) -> String {
    format!("{live}.1")
}

/// Where `serve api` is listening, as the renderer sees it.
///
/// The default is the one `bins/delonix-mgmt-bin/src/main.rs` applies, so the
/// two never disagree. Read in one place and passed down, because a renderer
/// that reads the environment cannot be tested without writing to it.
pub(crate) fn api_addr() -> String {
    std::env::var("DELONIX_API_ADDR")
        .unwrap_or_else(|_| "unix:///run/delonix-mgmt.sock".to_string())
}

/// Render a `Telemetry` document into the configuration of one collector.
///
/// The engine owns a renderer and a supervisor, never a telemetry stack
/// (ADR-0124 D2): every exporter, retry, batch and queue below is the
/// collector's own. The output is deliberately a file a person can read, so
/// that the abstraction never hides what is running.
pub(crate) fn render(
    name: &str,
    spec: &TelemetrySpec,
    containers: &[CollectedContainer],
) -> Result<String> {
    render_with(name, spec, &api_addr(), containers)
}

/// [`render`], with the API address given rather than read.
pub(crate) fn render_with(
    name: &str,
    spec: &TelemetrySpec,
    api_addr: &str,
    containers: &[CollectedContainer],
) -> Result<String> {
    let dests = validate_spec(name, spec)?;
    let err = |m: String| Error::Invalid(format!("Telemetry '{name}': {m}"));

    // Sources this slice does not reach. Refused by name rather than dropped:
    // a document that names a source and renders a configuration without it
    // would collect nothing from it and say nothing about it.
    if let Some(cluster) = &spec.from.cluster {
        return Err(err(super::po::tf(
            "spec.from.cluster '{cluster}' is not collected yet — a cluster's own metrics need a scrape inside it, which this slice does not render (ADR-0124 D3)",
            &[("cluster", cluster)],
        )));
    }
    if spec.from.vms.as_ref().is_some_and(|v| !v.is_empty()) {
        return Err(err(super::po::t(
            "spec.from.vms is not collected yet — a VM is reached through the node_exporter its image ships and OTLP from inside the guest, which this slice does not render (ADR-0124 D3)",
        )
        .into()));
    }

    let mut receivers: Vec<(String, serde_yaml::Value)> = vec![(
        "otlp".to_string(),
        map(vec![(
            "protocols",
            map(vec![
                (
                    "grpc",
                    map(vec![(
                        "endpoint",
                        serde_yaml::Value::from(format!("0.0.0.0:{OTLP_GRPC_PORT}")),
                    )]),
                ),
                (
                    "http",
                    map(vec![(
                        "endpoint",
                        serde_yaml::Value::from(format!("0.0.0.0:{OTLP_HTTP_PORT}")),
                    )]),
                ),
            ]),
        )]),
    )];
    let mut metric_receivers = vec!["otlp".to_string()];
    if spec.from.engine {
        let target = engine_scrape_target(api_addr).map_err(|addr| {
            err(super::po::tf(
                "spec.from.engine needs the engine's /metrics over TCP, and the API is on '{addr}' — serve it with `delonix serve api --addr <host:port>` (or $DELONIX_API_ADDR), because Prometheus cannot scrape a unix socket",
                &[("addr", &addr)],
            ))
        })?;
        receivers.push((
            "prometheus".to_string(),
            map(vec![(
                "config",
                map(vec![(
                    "scrape_configs",
                    serde_yaml::Value::Sequence(vec![map(vec![
                        ("job_name", serde_yaml::Value::from("delonix-engine")),
                        ("metrics_path", serde_yaml::Value::from("/metrics")),
                        (
                            "static_configs",
                            serde_yaml::Value::Sequence(vec![map(vec![(
                                "targets",
                                seq([target]),
                            )])]),
                        ),
                    ])]),
                )]),
            )]),
        ));
        metric_receivers.push("prometheus".to_string());
    }

    // One `file_log` receiver per container whose stdout/stderr is collected.
    //
    // Measured on 2026-12-18 against the pinned collector, with the real files
    // the shim writes; every line below is one of its answers:
    //
    // - the receiver is **`file_log`**: `filelog` still works and warns
    //   «"filelog" alias is deprecated; use "file_log" instead».
    // - the ROTATED generation is included. The shim rotates at 1 MiB and keeps
    //   one generation. With `include: [log]` alone the collector delivered
    //   **7 331** of the **18 606** lines on disk; with `[log, log.1]` it
    //   delivered all 18 606, **no duplicates** — the fingerprint is what stops
    //   a file being read twice, so including the rotated name costs nothing
    //   and not including it loses 60 % of the log in silence.
    // - a CRI log gets the `container` operator with `format: containerd`
    //   (`cri` is not a value it takes; the formats are `docker`,
    //   `containerd`, `crio`), `add_metadata_from_filepath: false` (that
    //   metadata is for the kubelet's `/var/log/pods/...` layout, not this
    //   one) and `include_file_path: true` — two separate requirements, each
    //   refused on its own: without the path the operator says it «has
    //   'add_metadata_from_filepath' enabled, but ... 'log.file.path' is
    //   missing», and with it disabled its internal `recombine` still warns
    //   «entry does not contain the source_identifier».
    // - a container WITHOUT `--log-cri` gets no operators, and its records
    //   arrive with no `Timestamp` at all (only `ObservedTimestamp`, the time
    //   the collector read the line): the shim writes bare lines there. The
    //   CRI format is the one that carries the write time and the stream.
    let mut log_receivers: Vec<String> = Vec::new();
    for c in containers {
        let id = format!("file_log/{}", c.name);
        let mut fields = vec![
            (
                "include",
                seq([c.log_path.clone(), rotated_log(&c.log_path)]),
            ),
            ("start_at", serde_yaml::Value::from("end")),
            ("include_file_path", serde_yaml::Value::from(true)),
        ];
        if c.cri {
            fields.push((
                "operators",
                serde_yaml::Value::Sequence(vec![map(vec![
                    ("type", serde_yaml::Value::from("container")),
                    ("format", serde_yaml::Value::from("containerd")),
                    ("add_metadata_from_filepath", serde_yaml::Value::from(false)),
                ])]),
            ));
        }
        let mut attrs = vec![("delonix.container", serde_yaml::Value::from(c.name.clone()))];
        if !c.image.is_empty() {
            attrs.push((
                "container.image.name",
                serde_yaml::Value::from(c.image.clone()),
            ));
        }
        if let Some(stack) = &spec.from.stack {
            attrs.push(("delonix.stack", serde_yaml::Value::from(stack.clone())));
        }
        fields.push(("attributes", map(attrs)));
        receivers.push((id.clone(), map(fields)));
        log_receivers.push(id);
    }

    // One exporter per destination, named `<type>/<kind>`: two destinations can
    // share an exporter type (`graylog` and `otlp` are both `otlp_grpc`), and
    // an unnamed second instance would overwrite the first in silence.
    let mut exporters: Vec<(String, serde_yaml::Value)> = Vec::new();
    let mut needs_syslog_transform = false;
    for d in &dests {
        let known = destination(d.kind).expect("resolved from the table");
        let address = serde_yaml::Value::from(d.exporter_endpoint.clone());
        let bearer = d.secret.as_ref().map(|_| {
            let var = credential_env(d.kind);
            map(vec![(
                "Authorization",
                serde_yaml::Value::from(format!("Bearer ${{env:{var}}}")),
            )])
        });
        // A bare `host:port` or an `http://` endpoint is not TLS. Saying so
        // explicitly beats letting the exporter attempt TLS against a plaintext
        // port, which fails at the first export and not at startup.
        let plaintext = !d.exporter_endpoint.starts_with("https://");

        let mut fields: Vec<(&str, serde_yaml::Value)> = Vec::new();
        match known.endpoint_shape {
            EndpointShape::Endpoint => fields.push(("endpoint", address)),
            EndpointShape::Brokers => fields.push(("brokers", seq([d.exporter_endpoint.clone()]))),
            EndpointShape::HttpBlock => {
                let mut http = vec![("endpoint", address)];
                if plaintext {
                    http.push((
                        "tls",
                        map(vec![("insecure", serde_yaml::Value::from(true))]),
                    ));
                }
                if known.credential == CredentialShape::HttpBearerHeader {
                    if let Some(h) = bearer.clone() {
                        http.push(("headers", h));
                    }
                }
                fields.push(("http", map(http)));
            }
        }
        if plaintext && known.endpoint_shape != EndpointShape::HttpBlock {
            fields.push((
                "tls",
                map(vec![("insecure", serde_yaml::Value::from(true))]),
            ));
        }
        match known.credential {
            CredentialShape::BearerHeader => {
                if let Some(h) = bearer {
                    fields.push(("headers", h));
                }
            }
            CredentialShape::SplunkToken => {
                let var = credential_env(d.kind);
                fields.push(("token", serde_yaml::Value::from(format!("${{env:{var}}}"))));
            }
            // Already written beside the address, or refused by validate_spec.
            CredentialShape::HttpBearerHeader | CredentialShape::Unsupported => {}
        }
        exporters.push((format!("{}/{}", d.exporter, d.kind), map(fields)));
    }

    let mut pipelines: Vec<(&str, serde_yaml::Value)> = Vec::new();
    let mut logs_receivers = vec!["otlp".to_string()];
    logs_receivers.extend(log_receivers);
    // The `syslog` exporter does not read a log record's BODY: it reads
    // `attributes["message"]`, and sends the RFC5424 nil value `-` for every
    // field it finds missing. Measured on 2026-12-18 against a Graylog Syslog
    // TCP input: the export answered HTTP 200, the exporter logged no error and
    // the destination STORED a message — whose content was `message: "- -"`,
    // `source: "-"`. The body and the record's identity were gone, and nothing
    // on the sending side said so. A credential dropped in silence fails loudly
    // at the destination; a body dropped in silence stores an empty record, so
    // this is the worse of the two silences and the one D5 exists to catch.
    //
    // So a destination reached through `syslog` gets its own logs pipeline with
    // a transform in front of it: `message` carries the body, which is
    // otherwise lost, and `hostname` carries `service.name`, which is otherwise
    // `-` and leaves the destination's `source` unusable. The pipeline is
    // separate, not shared, because every other logs destination takes the body
    // as it is: adding `attributes["message"]` for them would duplicate the body
    // into an attribute nobody asked for.
    let syslog_exporter = |d: &ResolvedDestination| d.exporter == "syslog";
    for (signal, signal_receivers) in [
        (Signal::Logs, logs_receivers),
        (Signal::Metrics, metric_receivers.clone()),
        (Signal::Traces, vec!["otlp".to_string()]),
    ] {
        let taking: Vec<&ResolvedDestination> = dests
            .iter()
            .filter(|d| d.signals.contains(&signal))
            .collect();
        if taking.is_empty() {
            continue;
        }
        let name = |d: &ResolvedDestination| format!("{}/{}", d.exporter, d.kind);
        let plain: Vec<String> = taking
            .iter()
            .filter(|d| !syslog_exporter(d))
            .map(|d| name(d))
            .collect();
        if !plain.is_empty() {
            pipelines.push((
                signal.as_str(),
                map(vec![
                    ("receivers", seq(signal_receivers.clone())),
                    ("processors", seq(["batch".to_string()])),
                    ("exporters", seq(plain)),
                ]),
            ));
        }
        let through_syslog: Vec<String> = taking
            .iter()
            .filter(|d| syslog_exporter(d))
            .map(|d| name(d))
            .collect();
        if !through_syslog.is_empty() {
            needs_syslog_transform = true;
            pipelines.push((
                SYSLOG_PIPELINE,
                map(vec![
                    ("receivers", seq(signal_receivers)),
                    (
                        "processors",
                        seq(["batch".to_string(), SYSLOG_TRANSFORM.to_string()]),
                    ),
                    ("exporters", seq(through_syslog)),
                ]),
            ));
        }
    }

    let config = map(vec![
        ("receivers", map_owned(receivers)),
        ("processors", {
            let mut ps: Vec<(&str, serde_yaml::Value)> =
                vec![("batch", serde_yaml::Value::Mapping(Default::default()))];
            if needs_syslog_transform {
                ps.push((SYSLOG_TRANSFORM, syslog_transform()));
            }
            map(ps)
        }),
        ("exporters", map_owned(exporters)),
        (
            "service",
            map(vec![
                (
                    "telemetry",
                    map(vec![(
                        "metrics",
                        map(vec![(
                            "readers",
                            serde_yaml::Value::Sequence(vec![map(vec![(
                                "pull",
                                map(vec![(
                                    "exporter",
                                    map(vec![(
                                        "prometheus",
                                        map(vec![
                                            ("host", serde_yaml::Value::from("0.0.0.0")),
                                            (
                                                "port",
                                                serde_yaml::Value::from(COLLECTOR_METRICS_PORT),
                                            ),
                                        ]),
                                    )]),
                                )]),
                            )])]),
                        )]),
                    )]),
                ),
                ("pipelines", map(pipelines)),
            ]),
        ),
    ]);

    let body = serde_yaml::to_string(&config)
        .map_err(|e| Error::Invalid(format!("Telemetry '{name}': rendering failed: {e}")))?;

    // The header says where this came from and what is NOT in it, because a
    // rendered file with a silent gap reads as a complete one.
    let mut head = format!(
        "# Rendered by `delonix telemetry config` from kind: Telemetry '{name}' (ADR-0124 D2).\n\
         # Do not edit: the document is the source, this file is derived.\n"
    );
    if let Some(stack) = &spec.from.stack {
        head.push_str(&format!(
            "# spec.from.stack: {stack} — its workloads reach this collector by pushing OTLP to\n\
             #   {COLLECTOR_DNS}:{OTLP_GRPC_PORT}.\n",
            COLLECTOR_DNS = collector_dns(),
        ));
    }
    if spec.from.workloads.as_ref().is_some_and(|w| !w.is_empty()) {
        head.push_str(
            "# spec.from.workloads — the same, for every workload the selector matches.\n",
        );
    }
    if !containers.is_empty() {
        let names: Vec<&str> = containers.iter().map(|c| c.name.as_str()).collect();
        let bare = containers.iter().filter(|c| !c.cri).count();
        head.push_str(&format!(
            "# Container stdout/stderr collected from {n} container(s): {names}.\n\
             #   Read from the log shim's files, with the rotated generation included — the shim\n\
             #   rotates at 1 MiB and keeps ONE, so a line older than that is already gone from\n\
             #   disk and no collector can recover it.\n",
            n = containers.len(),
            names = names.join(", "),
        ));
        if bare > 0 {
            head.push_str(&format!(
                "#   {bare} of them write bare lines (no `--log-cri`): those records arrive with the\n\
                 #   time the collector READ them, not the time the container wrote them, and with no\n\
                 #   stdout/stderr marking. `--log-cri` is what carries both.\n"
            ));
        }
    } else if spec.from.stack.is_some()
        || spec.from.workloads.as_ref().is_some_and(|w| !w.is_empty())
    {
        head.push_str(
            "# No container matched this document's sources on this node, so NOTHING of their\n\
             #   stdout/stderr is collected. What they push over OTLP still arrives. Check with\n\
             #   `delonix ps -a` and the `delonix.io/stack` label that `stack apply` writes.\n",
        );
    }
    let vars: Vec<String> = dests
        .iter()
        .filter(|d| d.secret.is_some())
        .map(|d| credential_env(d.kind))
        .collect();
    if !vars.is_empty() {
        // An unset `${env:VAR}` expands to the empty string, and the collector
        // then starts with an empty credential — measured: `splunk_hec` said
        // `requires a non-empty "token"` and refused, while the exporters that
        // carry a header started and would have exported unauthenticated.
        head.push_str(&format!(
            "# This file references {n} credential(s) and contains none: {vars}.\n\
             #   An unset variable expands to the empty string, so the collector would start\n\
             #   with an empty credential — the supervisor fills them from the secrets named\n\
             #   in the document (ADR-0124 D6).\n",
            n = vars.len(),
            vars = vars.join(", "),
        ));
    }
    Ok(head + &body)
}

/// The collector image this engine runs, pinned by digest (ADR-0124 D2/D7).
///
/// A tag alone would let a node silently change collector between two
/// `telemetry up`s, and every measurement this ADR rests on was made against
/// THIS image.
pub(crate) const COLLECTOR_IMAGE: &str = "otel/opentelemetry-collector-contrib:0.161.0@sha256:fd328de2552466ad78385e1b1289c3f2402b1c45f265b252aab1955b42845ac1";

/// The container the engine runs the rendered configuration in.
///
/// It is `otel` and not `delonix-otel` because **D2 promises the name
/// `otel.delonix.internal`**, and this engine's internal DNS derives that name
/// from the container's: measured on 2026-12-19, a container `dns-a` answered
/// to `dns-a`, `dns-a.default.delonix.internal` AND `dns-a.delonix.internal`,
/// all three on the same address. Named `delonix-otel`, the collector would
/// answer at `delonix-otel.delonix.internal` and the name in the ADR — and in
/// the header of every file this command renders — would be a lie.
pub(crate) const COLLECTOR_CONTAINER: &str = "otel";

/// The name workloads reach the collector by, derived from the container's own
/// name the way this engine's internal DNS derives it. Tied together on
/// purpose: renaming the container renames the promise, instead of leaving the
/// rendered file claiming a name nothing answers to.
pub(crate) fn collector_dns() -> String {
    format!("{COLLECTOR_CONTAINER}.delonix.internal")
}

/// Where the rendered configuration lives, one per node (D2).
fn telemetry_dir() -> std::path::PathBuf {
    super::util::state_root().join("telemetry")
}

/// What `up` recorded: which manifest it rendered, so `status` can render it
/// again and say whether the file still matches the document.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct CollectorSource {
    /// The manifest `up` was given, as an absolute path.
    manifest: String,
    /// The document inside it.
    document: String,
}

fn source_path() -> std::path::PathBuf {
    telemetry_dir().join("source.json")
}

fn config_path() -> std::path::PathBuf {
    telemetry_dir().join("otel.yaml")
}

/// The configuration directory as the collector sees it.
const CONFIG_MOUNT: &str = "/etc/delonix/telemetry";

/// `delonix telemetry …` — the document, what it renders, and the collector
/// that serves it (ADR-0124 D2).
#[derive(Debug, clap::Subcommand)]
pub enum TelemetryCmd {
    /// Print the collector configuration a `kind: Telemetry` document renders to.
    ///
    /// The point of the command is that the abstraction hides nothing: what it
    /// prints is byte for byte what the collector will be given. Every refusal
    /// the document earns is reported here, before anything runs.
    Config {
        /// The manifest to read.
        #[arg(short = 'f', long = "file")]
        file: std::path::PathBuf,
        /// Which document, when the file holds more than one Telemetry.
        #[arg(long)]
        name: Option<String>,
    },
    /// Render the document and put the collector to work on it.
    ///
    /// Idempotent: run it again after changing the document and the collector
    /// picks up the new configuration; run it again unchanged and nothing
    /// restarts.
    Up {
        /// The manifest to read.
        #[arg(short = 'f', long = "file")]
        file: std::path::PathBuf,
        /// Which document, when the file holds more than one Telemetry.
        #[arg(long)]
        name: Option<String>,
    },
    /// Whether the collector is serving, from which document, and whether the
    /// configuration on disk still matches it.
    Status {
        /// Machine-readable output.
        #[arg(short = 'o', long = "output")]
        output: Option<String>,
    },
    /// Send a canary through the running collector and read it back out of the
    /// destination.
    ///
    /// One record per signal the document carries, each marked with a unique
    /// `delonix.canary` attribute; then the collector's counters are read until
    /// they move, and the destination is asked for the canary from inside the
    /// collector's netns. A control id that was never sent is looked for in the
    /// same answer, so a hit means something.
    Probe {
        /// How long to wait for the counters to move, in seconds.
        #[arg(long, default_value = "20")]
        wait: u64,
        /// Machine-readable output.
        #[arg(short = 'o', long = "output")]
        output: Option<String>,
    },
    /// Write the `kind: Telemetry` document a one-liner means, and serve it.
    ///
    /// The shortcut of D1, for the case that fits on one line: name the stack
    /// and the destinations and the engine writes the document for you. What it
    /// wrote is left where `status` names it, so it can be read, adjusted and
    /// kept in git — a shortcut that leaves nothing to inherit would be a
    /// shortcut out of the catalog.
    Send {
        /// The `kind: Stack` whose workloads are collected.
        #[arg(long)]
        from: Option<String>,
        /// Collect the engine itself as well.
        #[arg(long)]
        engine: bool,
        /// A destination, as `<kind>=<endpoint>`. Repeat for more than one.
        #[arg(long = "to", value_name = "KIND=ENDPOINT", required = true)]
        to: Vec<String>,
        /// The document's name. Default: the stack it collects.
        #[arg(long)]
        name: Option<String>,
        /// Print the document and change nothing.
        #[arg(long = "dry-run")]
        dry_run: bool,
    },
    /// Stop the collector. The rendered configuration stays on disk.
    Down,
    /// The local telemetry environment: the destinations themselves (ADR-0124 D7).
    ///
    /// `up` puts Loki and Prometheus on a node that had nothing, waits until
    /// each one answers, and hands the collector a document naming them — so a
    /// `telemetry probe` that follows is asking a destination that exists.
    #[command(subcommand)]
    Stack(StackCmd),
}

/// Subcommands of `telemetry stack` — the destinations of the local environment.
#[derive(Debug, clap::Subcommand)]
pub enum StackCmd {
    /// Start the destinations and point the collector at them.
    Up {
        /// The `kind: Stack` whose workloads are collected. Default: the
        /// telemetry stack itself, so the environment watches itself.
        #[arg(long)]
        from: Option<String>,
        /// Collect the engine itself as well.
        #[arg(long)]
        engine: bool,
        /// The document's name.
        #[arg(long)]
        name: Option<String>,
        /// An optional component to bring up as well. Only `graylog`, which the
        /// owner kept out of the default stack because it costs ~2.5 GiB
        #[arg(long = "with")]
        with: Vec<String>,
    },
    /// Stop the destinations. What they stored stays on disk.
    Down {
        /// Stop the collector too.
        #[arg(long)]
        collector: bool,
    },
    /// Whether each destination is running and answering.
    Status {
        /// Machine-readable output.
        #[arg(short = 'o', long = "output")]
        output: Option<String>,
    },
}

pub fn run(cmd: TelemetryCmd) -> Result<()> {
    match cmd {
        TelemetryCmd::Config { file, name } => cmd_config(&file, name.as_deref()),
        TelemetryCmd::Up { file, name } => cmd_up(&file, name.as_deref()),
        TelemetryCmd::Status { output } => cmd_status(output.as_deref()),
        TelemetryCmd::Probe { wait, output } => cmd_probe(wait, output.as_deref()),
        TelemetryCmd::Send {
            from,
            engine,
            to,
            name,
            dry_run,
        } => cmd_send(from.as_deref(), engine, &to, name.as_deref(), dry_run),
        TelemetryCmd::Down => cmd_down(),
        TelemetryCmd::Stack(action) => match action {
            StackCmd::Up {
                from,
                engine,
                name,
                with,
            } => cmd_stack_up(from.as_deref(), engine, name.as_deref(), &with),
            StackCmd::Down { collector } => cmd_stack_down(collector),
            StackCmd::Status { output } => cmd_stack_status(output.as_deref()),
        },
    }
}

/// The one `kind: Telemetry` document of a manifest, rendered.
///
/// Shared by `config`, `up` and `status`, so the bytes the collector is given
/// are the bytes `config` prints — the whole point of D2.
fn render_one(file: &std::path::Path, want: Option<&str>) -> Result<(String, String)> {
    let docs = super::manifest::load(file)?;
    let mine: Vec<&super::manifest::ManifestDoc> = super::manifest::of_kind(&docs, k::TELEMETRY)
        .into_iter()
        .filter(|d| want.is_none_or(|w| d.metadata.name == w))
        .collect();
    let [doc] = mine[..] else {
        if mine.is_empty() {
            return Err(Error::Invalid(super::po::tf(
                "{file}: no kind: Telemetry document{named}",
                &[
                    ("file", &file.display().to_string()),
                    (
                        "named",
                        &want.map(|w| format!(" named '{w}'")).unwrap_or_default(),
                    ),
                ],
            )));
        }
        let names: Vec<&str> = mine.iter().map(|d| d.metadata.name.as_str()).collect();
        return Err(Error::Invalid(super::po::tf(
            "{file} holds {n} Telemetry documents ({names}) and one collector runs per node — choose with --name",
            &[
                ("file", &file.display().to_string()),
                ("n", &mine.len().to_string()),
                ("names", &names.join(", ")),
            ],
        )));
    };
    let spec = super::manifest::spec_of::<TelemetrySpec>(doc)?;
    let containers = collected_containers(&spec)?;
    Ok((
        doc.metadata.name.clone(),
        render(&doc.metadata.name, &spec, &containers)?,
    ))
}

/// The networks of the DESTINATIONS that are containers of this engine.
///
/// MEASURED on 2026-12-19, and the reason this exists: with the workload on one
/// network and Loki on another — an arrangement no refusal prevents — `up` put the
/// collector only on the workload's network and printed `ok`. Three proofs of the
/// same thing: `container inspect otel` showed the workload's network with an empty
/// `extra_networks` while the destination sat on a network of its own; `probe`
/// reported `nothing left yet, 1 still queued — the destination is not answering`;
/// and the read-back failed with `error sending request` against the destination's
/// own IP. Every proof until then (F2d, D5, the read-back, `send`) had put workload
/// and destination on the SAME network — the arrangement of the proof, not coverage.
///
/// A host this engine does not know is skipped, not refused: an external
/// `https://vendor…` destination has no network to join and leaves by the host's
/// own route, which works.
/// PURE, with the lookup injected — the same shape `endpoint_for_read_back` uses
/// one screen down, and for the same reason. The first version read the store
/// itself and a mutant that threw the HOST away (`find(|_| true)`, so every
/// destination resolved to whatever container came first) killed nothing: no unit
/// test can stand up a store, so nothing measured the one line that matters.
fn destination_networks(
    dests: &[ResolvedDestination],
    networks_of_host: &dyn Fn(&str) -> Vec<String>,
) -> Vec<String> {
    let mut nets: Vec<String> = Vec::new();
    for d in dests {
        let Some(host) = endpoint_host(&d.endpoint) else {
            continue;
        };
        for n in networks_of_host(host) {
            if !nets.contains(&n) {
                nets.push(n);
            }
        }
    }
    nets
}

/// The engine's own answer to "what networks is the container called `<host>` on?"
/// — empty for a name it does not know, which is how an external destination is
/// skipped rather than refused.
fn container_networks_by_name(host: &str) -> Vec<String> {
    let Ok((_images, store)) = super::util::open_stores_read() else {
        return Vec::new();
    };
    let Some(c) = store
        .list()
        .unwrap_or_default()
        .into_iter()
        .find(|c| c.name == host)
    else {
        return Vec::new();
    };
    c.network
        .clone()
        .into_iter()
        .chain(c.extra_networks.iter().map(|n| n.network.clone()))
        .collect()
}

/// The networks the collector has to be on to be reachable by what it collects.
fn networks_of(containers: &[CollectedContainer]) -> Vec<String> {
    let mut nets: Vec<String> = Vec::new();
    for c in containers {
        for n in &c.networks {
            if !nets.contains(n) {
                nets.push(n.clone());
            }
        }
    }
    nets
}

/// Which network the collector joins first, and which ones it is connected to
/// afterwards — or the refusal that says why there is none.
///
/// The first version fell back to the literal `"default"` when no source
/// resolved to a container on a network. There is no such network: this
/// engine's own default is **`private`** (`container run --net`, and
/// `container.rs`'s `default_value = "private"`). Measured on 2026-12-19, a
/// document with `from.stack: no-such-stack` therefore died with
/// `error[DX-4000] no such network default` — an error naming a network the
/// person never wrote, about a thing they never asked for.
///
/// Falling back to `private` instead would be worse, not better: it starts and
/// says nothing. On a private namespace the collector listens on 4317/4318
/// where nothing can connect, and the `otel.delonix.internal` name D2 promises
/// comes from the container's **network** — on `private` it resolves for
/// nobody. So `up` refuses by name, which is what the rest of this command
/// does with every other impossible document.
fn collector_networks(
    document: &str,
    containers: &[CollectedContainer],
    destination_nets: &[String],
) -> Result<(String, Vec<String>)> {
    let nets = networks_of(containers);
    match nets.split_first() {
        Some((first, rest)) => {
            // THE FIRST NETWORK STILL COMES FROM THE SOURCES, and that order is
            // the point: `otel.delonix.internal` is served on the network the
            // collector is CREATED on (measured in F2d), and the workloads are
            // the ones that have to resolve it to push OTLP. A destination's
            // network joins afterwards, which is all the collector needs of it —
            // it dials the destination, never the other way round. Putting a
            // destination first would have fixed the delivery and broken the
            // intake, with the same quietness.
            let mut extra: Vec<String> = rest.to_vec();
            for n in destination_nets {
                if n != first && !extra.contains(n) {
                    extra.push(n.clone());
                }
            }
            Ok((first.clone(), extra))
        }
        None if containers.is_empty() => Err(Error::Invalid(format!(
            "Telemetry '{document}': no source resolved to a running container, so there is no \
             network to put the collector on — and a collector nothing can reach collects \
             nothing. Start the workloads the document names (`from.stack` or `from.workloads`) \
             and run `telemetry up` again; `telemetry config` renders the file meanwhile."
        ))),
        None => Err(Error::Invalid(format!(
            "Telemetry '{document}': the {} container(s) this document collects are on no \
             network, so the collector has nowhere to be reached — the \
             `otel.delonix.internal` name comes from the container's network, and on the \
             default private namespace it resolves for nobody. Put them on one with \
             `container run --net <network>` (or `stack up`, which makes one) and run \
             `telemetry up` again.",
            containers.len()
        ))),
    }
}

/// What the collector gets mounted: its configuration, and the log files the
/// configuration names.
///
/// The second one is not optional and it is not obvious. Measured on
/// 2026-12-19: with only the configuration mounted the collector started,
/// announced «Everything is ready», logged NOT ONE line about the files it was
/// told to watch, and collected nothing — no error, no warning, nothing to
/// find. A `file_log` receiver whose path does not exist inside the container
/// is simply quiet. So the directory the shim writes into is mounted at the
/// SAME absolute path the rendered configuration names, read-only.
fn collector_volumes(
    config_dir: &std::path::Path,
    containers: &[CollectedContainer],
) -> Vec<String> {
    let mut v = vec![format!("{}:{CONFIG_MOUNT}:ro", config_dir.display())];
    let mut mounted: Vec<String> = Vec::new();
    for c in containers {
        // The parent of `<root>/containers/<id>/log` is the container's own
        // directory: mounting that, and not the whole root, keeps the
        // collector away from everything else the engine keeps there.
        let Some(parent) = std::path::Path::new(&c.log_path).parent() else {
            continue;
        };
        let p = parent.display().to_string();
        if mounted.contains(&p) {
            continue;
        }
        mounted.push(p.clone());
        v.push(format!("{p}:{p}:ro"));
    }
    v
}

/// Where `send` leaves the document it wrote.
///
/// A directory of its own, NOT `telemetry/`: `up` owns `telemetry/otel.yaml`,
/// and `--name otel` would have made `send` write the manifest exactly where
/// the next `up` overwrites it with the collector's configuration. Separating
/// them is cheaper than a refusal that exists only to protect one filename.
fn documents_dir() -> std::path::PathBuf {
    telemetry_dir().join("documents")
}

/// The document `send` was told to write — refused before it becomes a path.
///
/// The name is `metadata.name` AND a filename, so `../x` or `a/b` would write
/// outside the directory this command promises. The accepted set is the
/// catalog's own (DNS-1123 label), not a path sanitizer: a name this engine
/// would refuse in a manifest has no business arriving through a flag either.
fn send_document_name(name: Option<&str>, from: Option<&str>, engine: bool) -> Result<String> {
    let chosen = match (name, from, engine) {
        (Some(n), _, _) => n.to_string(),
        // The stack it collects is the best name there is: `status` then says
        // which stack is being watched, not `default`.
        (None, Some(stack), _) => stack.to_string(),
        (None, None, true) => "engine".to_string(),
        (None, None, false) => {
            return Err(Error::Invalid(
                super::po::t("telemetry send: --from or --engine, and at least one --to")
                    .to_string(),
            ));
        }
    };
    let ok = !chosen.is_empty()
        && chosen.len() <= 63
        && chosen
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !chosen.starts_with('-')
        && !chosen.ends_with('-');
    if !ok {
        return Err(Error::Invalid(super::po::tf(
            "telemetry send: '{name}' is not a document name — lowercase letters, digits and '-', \
             up to 63 characters, not starting or ending with '-'",
            &[("name", &chosen)],
        )));
    }
    Ok(chosen)
}

/// One `--to <kind>=<endpoint>`.
///
/// Split on the FIRST `=` and not the last: an endpoint carries `=` in a query
/// string, and `--to otlp=https://x/?a=b` has to keep its query.
fn parse_destination(arg: &str) -> Result<Destination> {
    let refuse = |m: String| Error::Invalid(format!("telemetry send --to '{arg}': {m}"));
    let Some((kind, endpoint)) = arg.split_once('=') else {
        return Err(refuse(super::po::tf(
            "expected <kind>=<endpoint>, one of {kinds}",
            &[("kinds", &destination_kinds())],
        )));
    };
    if kind.is_empty() {
        return Err(refuse(super::po::tf(
            "no destination kind before the '=' — one of {kinds}",
            &[("kinds", &destination_kinds())],
        )));
    }
    if endpoint.is_empty() {
        return Err(refuse(
            super::po::t("no endpoint after the '='").to_string(),
        ));
    }
    // The kind is NOT checked here even though the table is right there:
    // `validate_spec` already refuses an unknown kind, with the same list, for
    // the document form as well. Two refusals for one mistake drift apart; this one
    // only covers what the document form cannot express — a missing `=`.
    Ok(Destination {
        signals: None,
        secret_ref: None,
        endpoint: BTreeMap::from([(kind.to_string(), endpoint.to_string())]),
    })
}

/// The `kind: Telemetry` document a one-line `send` means.
fn send_document(name: &str, spec: TelemetrySpec) -> Result<super::manifest::ManifestDoc> {
    // The apiVersion comes from the Kind TABLE. `pipeline import` measured what
    // a literal costs: `ci.delonix.io/v1beta1` looked right and the engine
    // answered «unknown apiVersion», so the command emitted a document only
    // itself believed in.
    let facts = super::kinds::facts(k::TELEMETRY).ok_or_else(|| {
        Error::Invalid(super::po::t("kind: Telemetry is not in the Kind table").to_string())
    })?;
    Ok(super::manifest::ManifestDoc {
        api_version: facts.api_version.into(),
        kind: k::TELEMETRY.into(),
        metadata: super::manifest::Metadata {
            name: name.to_string(),
            namespace: None,
            labels: BTreeMap::new(),
            annotations: BTreeMap::new(),
        },
        spec: serde_yaml::to_value(spec).map_err(|e| Error::Invalid(e.to_string()))?,
    })
}

/// The document as a person reads it: pruned.
///
/// `manifest::to_yaml` materializes every default on purpose — that is what
/// `stack plan -o yaml` is for. Here it is the wrong shape: a document whose
/// three meaningful lines came from someone's flags should not arrive buried in
/// `null`s they never typed. Same reasoning, same helper, as `pipeline import`.
///
/// One thing `prune` cannot do for us: it drops a `null`, an empty sequence and
/// an empty mapping, and a `false` is none of those. In `spec.from` a `false`
/// IS the absence — `engine: false` is what "no `--engine`" serializes to, and
/// printing it invites the reader to wonder what else they turned off. Dropped
/// here and not with `skip_serializing_if`, for the reason `prune` itself
/// states: the struct is also what `stack plan -o yaml` and the published
/// schema are built from, where materializing a default is the feature.
fn send_yaml(doc: &super::manifest::ManifestDoc) -> Result<String> {
    let value = serde_yaml::to_value(doc).map_err(|e| Error::Invalid(e.to_string()))?;
    let mut value = super::pipeline_import::prune(value);
    if let Some(from) = value
        .get_mut("spec")
        .and_then(|s| s.get_mut("from"))
        .and_then(serde_yaml::Value::as_mapping_mut)
    {
        from.retain(|_, v| v.as_bool() != Some(false));
    }
    serde_yaml::to_string(&value).map_err(|e| Error::Invalid(e.to_string()))
}

/// `telemetry send` — the one-line case of D1, written as a document.
///
/// What it does, in order, and the order is the point: build the document,
/// VALIDATE it, and only then write or start anything. The F2d defect (#1623)
/// was exactly this order inverted — `up` wrote its files and removed a running
/// collector before discovering it could not start the new one.
/// The flags, turned into a named document and VALIDATED — one function, so a
/// test cannot pass against a second copy of this path.
///
/// It was two: `cmd_send` did this inline and the tests rebuilt it. A mutant
/// that deleted the `validate_spec` call from `cmd_send` then killed nothing,
/// because every refusal test was exercising its own reconstruction. Measured
/// on 2026-12-19; the fix is that there is now only one path to delete from.
fn send_spec(
    from: Option<&str>,
    engine: bool,
    to: &[String],
    name: Option<&str>,
) -> Result<(String, TelemetrySpec)> {
    let document = send_document_name(name, from, engine)?;
    let destinations = to
        .iter()
        .map(|t| parse_destination(t))
        .collect::<Result<Vec<_>>>()?;
    let spec = TelemetrySpec {
        from: Source {
            stack: from.map(str::to_string),
            workloads: None,
            cluster: None,
            vms: None,
            engine,
        },
        to: destinations,
    };
    // Every refusal the document would earn, earned here: an unknown kind, a
    // destination that needs a port, a signal a destination cannot take. The
    // person sees them against the flags they typed, before a file exists.
    validate_spec(&document, &spec)?;
    Ok((document, spec))
}

fn cmd_send(
    from: Option<&str>,
    engine: bool,
    to: &[String],
    name: Option<&str>,
    dry_run: bool,
) -> Result<()> {
    let (document, spec) = send_spec(from, engine, to, name)?;
    let doc = send_document(&document, spec)?;
    let yaml = send_yaml(&doc)?;

    if dry_run {
        print!("{yaml}");
        return Ok(());
    }

    let dir = documents_dir();
    std::fs::create_dir_all(&dir).map_err(|e| Error::Runtime {
        context: "telemetry documents dir",
        message: e.to_string(),
    })?;
    let path = dir.join(format!("{document}.yaml"));
    std::fs::write(&path, &yaml).map_err(|e| Error::Runtime {
        context: "telemetry document",
        message: e.to_string(),
    })?;
    // The path is printed BEFORE `up` runs, and on its own line. If `up` then
    // refuses, the person still knows where the document it refused is, and can
    // edit that file instead of retyping the flags.
    println!(
        "{}",
        super::po::tf("wrote {path}", &[("path", &path.display().to_string())])
    );
    cmd_up(&path, Some(&document))
}

/// `telemetry up` — write the rendered configuration and put the collector on it.
fn cmd_up(file: &std::path::Path, want: Option<&str>) -> Result<()> {
    let (document, config) = render_one(file, want)?;
    let dir = telemetry_dir();
    std::fs::create_dir_all(&dir).map_err(|e| Error::Runtime {
        context: "telemetry dir",
        message: e.to_string(),
    })?;
    let manifest = std::fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    let source = serde_json::to_vec_pretty(&CollectorSource {
        manifest: manifest.display().to_string(),
        document: document.clone(),
    })
    .map_err(|e| Error::Invalid(e.to_string()))?;

    let (images, store) = super::util::open_stores()?;

    // EVERYTHING THAT CAN REFUSE COMES FIRST. The first version wrote the file,
    // overwrote `source.json` and REMOVED the running collector, and only then
    // worked out which network to put the new one on. A document that cannot
    // start therefore took a working collector down with it and left `status`
    // reporting `absent` against a configuration nobody is serving — the
    // on-disk state said the new document, so even the drift read `no`. The
    // order below is the fix: resolve, refuse, and only then touch anything.
    //
    // Where the workloads are. A collector on a network of its own would
    // resolve, listen and receive nothing.
    let spec_containers = {
        let docs = super::manifest::load(file)?;
        let doc = super::manifest::of_kind(&docs, k::TELEMETRY)
            .into_iter()
            .find(|d| d.metadata.name == document)
            .ok_or_else(|| {
                Error::Invalid(format!(
                    "Telemetry '{document}': vanished from {}",
                    file.display()
                ))
            })?;
        let spec = super::manifest::spec_of::<TelemetrySpec>(doc)?;
        let dests = validate_spec(&document, &spec)?;
        (
            collected_containers(&spec)?,
            destination_networks(&dests, &container_networks_by_name),
        )
    };
    let (spec_containers, dest_nets) = spec_containers;
    let (first, rest) = collector_networks(&document, &spec_containers, &dest_nets)?;

    let before = std::fs::read_to_string(config_path()).unwrap_or_default();
    let changed = before != config;
    let running = super::util::find(&store, COLLECTOR_CONTAINER).ok();
    if let Some(existing) = &running {
        if !changed {
            println!(
                "ok — the collector is already serving this configuration (container '{}', document '{document}')",
                existing.name,
            );
            return Ok(());
        }
    }
    delonix_state::write_atomic(&config_path(), config.as_bytes())
        .map_err(|e| Error::Invalid(e.to_string()))?;
    delonix_state::write_atomic(&source_path(), &source)
        .map_err(|e| Error::Invalid(e.to_string()))?;
    if let Some(existing) = &running {
        // The collector reads its file once, at start-up: a changed
        // configuration is a restart, not a signal. Removing it rather than
        // restarting keeps `up` one path instead of two.
        super::container::cmd_rm(&images, &store, &existing.id, true)?;
    }

    super::container::cmd_run(
        &images,
        &store,
        super::container::RunOpts {
            detach: true,
            name: Some(COLLECTOR_CONTAINER.to_string()),
            net: first.clone(),
            // Measured on 2026-12-18: the image runs as a NON-ROOT uid, and
            // with the engine's root under `/home/<user>` (0750) it read no log
            // file at all — zero records and zero errors, the quietest failure
            // there is. Inside the rootless user namespace uid 0 is the user
            // who owns those files.
            user: Some("0:0".to_string()),
            volumes: collector_volumes(&dir, &spec_containers),
            // The collector's own `/metrics` page, published on the loopback
            // ONLY. Measured on 2026-12-19: bound inside the network it was
            // unreachable from the CLI — rootless, the bridge lives in a user
            // namespace the host cannot route into, so `telemetry status` read
            // nothing and said only "did not answer". Published here, the same
            // page also answers a Prometheus running on the host, which is the
            // operator's own way to watch the watcher.
            ports: vec![
                format!("127.0.0.1:{COLLECTOR_METRICS_PORT}:{COLLECTOR_METRICS_PORT}"),
                // And the OTLP/HTTP door, for the same measured reason: the CLI
                // cannot route into the rootless bridge, so `telemetry probe`
                // has nowhere to put its canary unless this port is on the
                // loopback. It is also the door a program running on the HOST
                // (not in a container) uses to reach the collector at all.
                // Only HTTP: the gRPC port stays inside the network, where the
                // containers are, because nothing here needs it from outside.
                format!("127.0.0.1:{OTLP_HTTP_PORT}:{OTLP_HTTP_PORT}"),
            ],
            image: COLLECTOR_IMAGE.to_string(),
            command: vec![format!("--config={CONFIG_MOUNT}/otel.yaml")],
            restart: "always".to_string(),
            labels: vec![format!("delonix.io/telemetry={document}")],
            quiet: true,
            ..Default::default()
        },
    )?;
    for net in &rest {
        super::container::cmd_network_connect(&store, COLLECTOR_CONTAINER, net)?;
    }

    println!(
        "ok — collector '{COLLECTOR_CONTAINER}' serving document '{document}' on {}",
        if rest.is_empty() {
            format!("network '{first}'")
        } else {
            format!(
                "{} network(s): {first}, {}",
                rest.len() + 1,
                rest.join(", ")
            )
        },
    );
    println!("     configuration: {}", config_path().display());
    println!(
        "     reachable as {}:{OTLP_GRPC_PORT} (gRPC) and :{OTLP_HTTP_PORT} (HTTP)",
        collector_dns(),
    );
    if !spec_containers.is_empty() {
        let mounted: Vec<&str> = spec_containers
            .iter()
            .map(|c| c.log_path.as_str())
            .filter(|p| !p.starts_with(super::util::state_root().to_string_lossy().as_ref()))
            .collect();
        if !mounted.is_empty() {
            println!(
                "     NOTE: {} log file(s) live outside the engine's root and are NOT mounted into the collector: {}",
                mounted.len(),
                mounted.join(", "),
            );
        }
    }
    Ok(())
}

/// `telemetry status` — serving or not, and whether the file still matches.
/// What the collector's own metrics say about ONE destination.
///
/// The names are the collector's, measured on
/// `otel/opentelemetry-collector-contrib:0.161.0`: `otelcol_exporter_sent_*`,
/// `otelcol_exporter_send_failed_*`, `otelcol_exporter_queue_size` and
/// `otelcol_exporter_in_flight_requests`, all labelled `exporter="<id>"`.
///
/// Two measured facts shape the reading:
///
/// * this version publishes the counters WITHOUT the `_total` suffix the
///   OpenTelemetry convention asks for, so the two counters are matched by
///   their PREFIX — `otelcol_exporter_sent_` and `otelcol_exporter_send_failed_`
///   — which reads this version and a later one that adds the suffix. (The
///   explicit `strip_suffix` written first was dead code: a mutant that removed
///   it killed no test, because the prefix match had already done the work.)
/// * **while a destination is merely unreachable there is no `send_failed`
///   series at all.** The collector retries from the queue, and only publishes
///   `send_failed_*` once it gives a batch up. So `failed: None` does not mean
///   "nothing failed": with `queue` above zero it means "still retrying", which
///   is why the two are reported side by side and never summed.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct ExporterHealth {
    pub exporter: String,
    pub sent: Option<f64>,
    pub failed: Option<f64>,
    pub queue: Option<f64>,
    pub in_flight: Option<f64>,
}

/// The `exporter="…"` label of one Prometheus sample line, if it has one.
fn label_value(line: &str, key: &str) -> Option<String> {
    let braces = line.find('{')?..line.find('}')?;
    let labels = &line[braces.start + 1..braces.end];
    for pair in labels.split(',') {
        let (k, v) = pair.split_once('=')?;
        if k.trim() == key {
            return Some(v.trim().trim_matches('"').to_string());
        }
    }
    None
}

/// Read the collector's own `/metrics` page into one row per destination.
///
/// Pure on purpose: the scrape is one line of I/O elsewhere, and this is what
/// the tests exercise, with the bytes a real collector served.
pub(crate) fn parse_exporter_health(page: &str) -> Vec<ExporterHealth> {
    let mut rows: BTreeMap<String, ExporterHealth> = BTreeMap::new();
    for line in page.lines() {
        let line = line.trim();
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        let (head, value) = match line.rsplit_once(' ') {
            Some(p) => p,
            None => continue,
        };
        let value: f64 = match value.parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        let name = head.split('{').next().unwrap_or(head);
        let exporter = match label_value(line, "exporter") {
            Some(e) => e,
            None => continue,
        };
        let row = rows
            .entry(exporter.clone())
            .or_insert_with(|| ExporterHealth {
                exporter,
                ..Default::default()
            });
        // The signal suffix (`_log_records`, `_spans`, `_metric_points`) is
        // deliberately folded away: one destination carries one signal in this
        // renderer, and the question is "did it arrive?", not "which kind".
        let slot = if let Some(rest) = name.strip_prefix("otelcol_exporter_sent_") {
            if rest.is_empty() {
                None
            } else {
                Some(&mut row.sent)
            }
        } else if let Some(rest) = name.strip_prefix("otelcol_exporter_send_failed_") {
            if rest.is_empty() {
                None
            } else {
                Some(&mut row.failed)
            }
        } else if name == "otelcol_exporter_queue_size" {
            Some(&mut row.queue)
        } else if name == "otelcol_exporter_in_flight_requests" {
            Some(&mut row.in_flight)
        } else {
            None
        };
        if let Some(slot) = slot {
            *slot = Some(slot.unwrap_or(0.0) + value);
        }
    }
    rows.into_values().collect()
}

/// Scrape the running collector's own metrics endpoint.
///
/// On the loopback, where `telemetry up` publishes it. The container's own
/// leased IP was the first attempt and it does not work: rootless, the bridge
/// lives inside a user namespace, so the CLI — which runs outside it — got
/// `error sending request` for every address the internal DNS serves.
fn scrape_exporter_health() -> Result<Vec<ExporterHealth>> {
    let url = format!("http://127.0.0.1:{COLLECTOR_METRICS_PORT}/metrics");
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .map_err(|e| Error::Invalid(format!("telemetry status: HTTP client: {e}")))?;
    let body = client
        .get(&url)
        .send()
        .and_then(|r| r.error_for_status())
        .and_then(|r| r.text())
        .map_err(|e| {
            Error::Invalid(format!(
                "telemetry status: the collector's own metrics endpoint at {url} did not answer: \
                 {e}. The collector serves it only while running, and only when the \
                 configuration carries the `service.telemetry.metrics.readers` block this \
                 renderer writes — a collector started by an older `telemetry up` has to be \
                 run again"
            ))
        })?;
    Ok(parse_exporter_health(&body))
}

/// One destination's line in `telemetry status`, in words.
fn health_line(h: &ExporterHealth) -> String {
    let n = |v: Option<f64>| match v {
        Some(v) => format!("{v}"),
        None => "—".to_string(),
    };
    let verdict = match (
        h.sent.unwrap_or(0.0),
        h.failed.unwrap_or(0.0),
        h.queue.unwrap_or(0.0),
    ) {
        (_, f, _) if f > 0.0 => "giving up on batches",
        (_, _, q) if q > 0.0 => "retrying — nothing given up yet",
        (s, _, _) if s > 0.0 => "arriving",
        _ => "nothing sent yet",
    };
    format!(
        "sent {}, failed {}, queued {}, in flight {} — {}",
        n(h.sent),
        n(h.failed),
        n(h.queue),
        n(h.in_flight),
        verdict
    )
}

fn cmd_status(output: Option<&str>) -> Result<()> {
    let (_images, store) = super::util::open_stores_read()?;
    let found = super::util::find(&store, COLLECTOR_CONTAINER).ok();
    let source: Option<CollectorSource> = std::fs::read(source_path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());
    let on_disk = std::fs::read_to_string(config_path()).ok();
    // Drift: the document is the source, so `status` renders it AGAIN and
    // compares. A collector serving yesterday's file is the failure this
    // answers — it reads its configuration once, at start-up.
    let drift = match (&source, &on_disk) {
        (Some(src), Some(disk)) => {
            match render_one(std::path::Path::new(&src.manifest), Some(&src.document)) {
                Ok((_, now)) => Some(now != *disk),
                Err(_) => None,
            }
        }
        _ => None,
    };
    let state = found
        .as_ref()
        .map(|c| format!("{:?}", c.status))
        .unwrap_or_else(|| "absent".to_string());
    // D5's first question — "is it arriving?" — answered from the collector's
    // own counters, not from the destination. An unreachable endpoint is not an
    // error of `status` itself: the command still has to say what it DOES know,
    // so the failure travels as a sentence, not as a non-zero exit.
    let running = found
        .as_ref()
        .is_some_and(|c| matches!(c.status, delonix_model::records::Status::Running));
    let (health, health_error): (Vec<ExporterHealth>, Option<String>) = if running {
        match scrape_exporter_health() {
            Ok(h) => (h, None),
            Err(e) => (Vec::new(), Some(e.to_string())),
        }
    } else {
        (Vec::new(), None)
    };
    if output == Some("json") {
        let v = serde_json::json!({
            "container": COLLECTOR_CONTAINER,
            "state": state,
            "image": COLLECTOR_IMAGE,
            "document": source.as_ref().map(|s| s.document.clone()),
            "manifest": source.as_ref().map(|s| s.manifest.clone()),
            "config": config_path().display().to_string(),
            "drift": drift,
            "destinations": health
                .iter()
                .map(|h| serde_json::json!({
                    "exporter": h.exporter,
                    "sent": h.sent,
                    "send_failed": h.failed,
                    "queue_size": h.queue,
                    "in_flight_requests": h.in_flight,
                }))
                .collect::<Vec<_>>(),
            "metrics_error": health_error,
        });
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
        return Ok(());
    }
    let mut d = super::output::Describe::new();
    d.field("Container", COLLECTOR_CONTAINER);
    d.field("State", &state);
    d.field_opt("Document", source.as_ref().map(|s| &s.document));
    d.field_opt("Manifest", source.as_ref().map(|s| &s.manifest));
    d.field("Configuration", config_path().display().to_string());
    d.field(
        "Drift",
        match drift {
            Some(true) => "YES — the document renders something else now; run `telemetry up`",
            Some(false) => "no — the file is what the document renders",
            None => "unknown — no document recorded, or it no longer renders",
        },
    );
    if !health.is_empty() {
        d.section("Destinations");
        for h in &health {
            d.field(&h.exporter, health_line(h));
        }
    }
    if let Some(e) = &health_error {
        d.field("Destinations", e);
    }
    d.print();
    Ok(())
}

/// The attribute the canary travels in.
///
/// D5 names this the hard way round: the canary is recognised by its own
/// attribute and never by the metric name, the trace id or `source`, because
/// three of the four measured destinations transform those. Prometheus renames
/// the metric, Tempo re-encodes the trace id, Graylog puts the sender's IP in
/// `source` — the attribute was the only thing that arrived verbatim in all
/// four.
const CANARY_ATTR: &str = "delonix.canary";

/// A canary id with enough entropy that two probes never collide, and short
/// enough to read out loud.
///
/// `/dev/urandom` rather than a dependency: this is 8 bytes, once per command.
fn canary_id() -> String {
    let mut b = [0u8; 8];
    if std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut b))
        .is_err()
    {
        // Fallback, never silent about being one: time and pid still separate
        // two probes on the same machine.
        let ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        b = (ns ^ ((std::process::id() as u64) << 32)).to_be_bytes();
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Hex of `n` bytes, for the trace and span ids OTLP wants (16 and 8 bytes).
fn hex_bytes(n: usize) -> String {
    let mut b = vec![0u8; n];
    if std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut b))
        .is_err()
    {
        for (i, x) in b.iter_mut().enumerate() {
            *x = (std::process::id() as u8).wrapping_add(i as u8).max(1);
        }
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// One OTLP attribute, in the JSON encoding the collector's HTTP receiver takes.
fn otlp_attr(key: &str, value: &str) -> serde_json::Value {
    serde_json::json!({"key": key, "value": {"stringValue": value}})
}

/// The canary payload for one signal, as OTLP/HTTP JSON.
///
/// Written by hand rather than through an SDK on purpose: the engine configures
/// a telemetry stack, it does not become one, and one record per signal is not
/// worth a dependency. The shapes are the proto's JSON mapping, each measured
/// against the pinned collector, which answers `{"partialSuccess":{}}` when it
/// accepts a payload and names the offending field when it does not.
pub(crate) fn canary_payload(signal: Signal, id: &str, now_nanos: u128) -> serde_json::Value {
    let attrs = vec![otlp_attr(CANARY_ATTR, id)];
    let resource = serde_json::json!({
        "attributes": [otlp_attr("service.name", "delonix"), otlp_attr(CANARY_ATTR, id)]
    });
    let ns = now_nanos.to_string();
    match signal {
        Signal::Logs => serde_json::json!({"resourceLogs": [{
            "resource": resource,
            "scopeLogs": [{"logRecords": [{
                "timeUnixNano": ns,
                "observedTimeUnixNano": ns,
                "severityNumber": 9,
                "severityText": "INFO",
                "body": {"stringValue": format!("canary {id} from delonix telemetry probe")},
                "attributes": attrs,
            }]}],
        }]}),
        Signal::Metrics => serde_json::json!({"resourceMetrics": [{
            "resource": resource,
            "scopeMetrics": [{"metrics": [{
                "name": "delonix_canary",
                "description": "one sample sent by `delonix telemetry probe`",
                "gauge": {"dataPoints": [{
                    "timeUnixNano": ns,
                    "asDouble": 1.0,
                    "attributes": attrs,
                }]},
            }]}],
        }]}),
        Signal::Traces => {
            let (trace, span) = (hex_bytes(16), hex_bytes(8));
            serde_json::json!({"resourceSpans": [{
                "resource": resource,
                "scopeSpans": [{"spans": [{
                    "traceId": trace,
                    "spanId": span,
                    "name": "delonix.canary",
                    "kind": 1,
                    "startTimeUnixNano": ns,
                    "endTimeUnixNano": (now_nanos + 1_000_000).to_string(),
                    "attributes": attrs,
                }]}],
            }]})
        }
    }
}

/// Which OTLP/HTTP path takes which signal.
pub(crate) fn canary_path(signal: Signal) -> &'static str {
    match signal {
        Signal::Logs => "/v1/logs",
        Signal::Metrics => "/v1/metrics",
        Signal::Traces => "/v1/traces",
    }
}

/// What one destination did with the canary: the counters before, and after.
#[derive(Debug, PartialEq)]
pub(crate) struct CanaryVerdict {
    pub exporter: String,
    pub sent_before: f64,
    pub sent_after: f64,
    pub failed_before: f64,
    pub failed_after: f64,
    pub queued_after: f64,
}

/// The reading in words. The counters are the collector's, so this is honest
/// about what it proves: the record LEFT, not that the destination kept it.
pub(crate) fn canary_line(v: &CanaryVerdict) -> String {
    let sent = v.sent_after - v.sent_before;
    let failed = v.failed_after - v.failed_before;
    if failed > 0.0 {
        format!(
            "{} record(s) given up on — the destination refused or timed out",
            failed as i64
        )
    } else if sent > 0.0 {
        format!("{} record(s) left for the destination", sent as i64)
    } else if v.queued_after > 0.0 {
        format!(
            "nothing left yet, {} still queued — the destination is not answering",
            v.queued_after as i64
        )
    } else {
        "nothing left and nothing queued — the pipeline did not carry it".to_string()
    }
}

/// Pair up the counters read before and after the canary.
pub(crate) fn canary_verdicts(
    before: &[ExporterHealth],
    after: &[ExporterHealth],
) -> Vec<CanaryVerdict> {
    after
        .iter()
        .map(|a| {
            let b = before.iter().find(|b| b.exporter == a.exporter);
            CanaryVerdict {
                exporter: a.exporter.clone(),
                sent_before: b.and_then(|b| b.sent).unwrap_or(0.0),
                sent_after: a.sent.unwrap_or(0.0),
                failed_before: b.and_then(|b| b.failed).unwrap_or(0.0),
                failed_after: a.failed.unwrap_or(0.0),
                queued_after: a.queue.unwrap_or(0.0),
            }
        })
        .collect()
}

/// `telemetry probe` — put a canary in and watch the counters move.
/// What a read-back established. FOUR outcomes and not two, on purpose.
///
/// `CouldNotAsk` is the lesson `vm ls --ports` paid for in #1133: collapsing «the
/// question could not be put» into «the answer was no» made a VM that was serving
/// read as closed. Here it would be worse than cosmetic — a red destination is the
/// line a person acts on, and «I could not reach it to ask» is not evidence that
/// the destination dropped anything.
///
/// `Unsupported` is separate from `Absent` for the same reason: this engine only
/// claims what it measured, and a destination whose read-back query has never been
/// measured must not be reported as empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReadBack {
    /// The canary came back OUT of the destination.
    Found,
    /// The destination answered, and the canary is not in what it returned.
    Absent,
    /// The question could not be put, with the reason.
    CouldNotAsk(String),
    /// No read-back query has been measured for this destination kind yet.
    Unsupported,
}

/// `probe-get` — the CHILD half of the read-back, run inside the collector's netns.
///
/// Deliberately dumb: one GET, print the status and the body, exit. All the
/// judgement lives in the parent, which is the half that has the canary id and the
/// destination's shape. Prints the status on the FIRST line so the parent can tell
/// «the destination answered 404» from «the body happens to be empty».
pub(crate) fn run_probe_get(url: &str, timeout_ms: u64) -> Result<()> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_millis(timeout_ms))
        .build()
        .map_err(|e| Error::Invalid(format!("probe-get: HTTP client: {e}")))?;
    let r = client
        .get(url)
        .send()
        .map_err(|e| Error::Invalid(format!("probe-get: {url}: {e}")))?;
    let status = r.status().as_u16();
    let body = r.text().unwrap_or_default();
    println!("{status}");
    print!("{body}");
    Ok(())
}

/// Runs a GET from INSIDE the netns of `network`: `nsenter … -- <delonix>
/// probe-get --url …`.
///
/// The same shape `vm ls --ports` uses for `probe-ports` and `capture` uses for
/// `tcpdump`, and for the same reason: a destination written as
/// `http://loki:3100` is a name the engine serves to the containers ON that
/// network, and the CLI is not on it. Measured on 2026-12-19 while building the
/// canary: a POST from the host to the collector's own address answered `000`
/// while the published loopback port answered 200.
///
/// Runs OUR OWN binary rather than the host's `curl`, so unlike `capture` this
/// adds no host dependency to check for: the executable is the one already
/// running.
///
/// `collector_id` is the COLLECTOR's container id, and that is not a detail.
/// MEASURED on 2026-12-19: passing the NETWORK's name fails with `Cannot open
/// network namespace "f3-net": No such file or directory`, because a netns is named
/// after the CONTAINER that owns it (`infra::netns_name`), one per container on a
/// custom network — the same class of mistake `capture` documents for a pod
/// member. The collector's own netns is also the RIGHT vantage point, not merely a
/// working one: it is the process whose reachability the read-back is asserting.
///
/// `Err` is always «could not ask», never «not there».
fn read_back_in_netns(
    collector_id: &str,
    url: &str,
    timeout: std::time::Duration,
) -> std::result::Result<(u16, String), String> {
    let netns = delonix_sdn::infra::sanitize(collector_id);
    let join = delonix_sdn::infra::join_argv(&netns)
        .ok_or_else(|| "the ingress infra is down — there is no holder to enter".to_string())?;
    let exe = delonix_node::own_exe().map_err(|e| format!("own executable: {e}"))?;
    let mut argv: Vec<String> = join;
    argv.push(exe.to_string_lossy().into_owned());
    argv.push("probe-get".into());
    argv.push("--url".into());
    argv.push(url.to_string());
    argv.push("--timeout-ms".into());
    argv.push(timeout.as_millis().to_string());
    let out = std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("could not run the probe inside the collector's netns: {e}"))?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr);
        let why = why.trim();
        return Err(if why.is_empty() {
            "the probe inside the collector's netns failed with no message".to_string()
        } else {
            why.to_string()
        });
    }
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let (head, body) = text.split_once('\n').unwrap_or((text.as_str(), ""));
    let status: u16 = head
        .trim()
        .parse()
        .map_err(|_| format!("the probe printed no status line, only: {}", head.trim()))?;
    Ok((status, body.to_string()))
}

/// Swaps a destination's HOST for the address the engine already knows, when that
/// host is one of its own containers.
///
/// MEASURED on 2026-12-19, and the reason this exists: from inside the collector's
/// netns the read-back reached `http://10.219.43.29:3100` and failed on
/// `http://loki:3100` with `error sending request`. Connectivity was never the
/// problem — NAME RESOLUTION was. `join_argv` enters with `-m`, so the child reads
/// the HOLDER's `/etc/resolv.conf`, not the container's, and the engine's internal
/// DNS is what serves `loki` to containers on that network.
///
/// Resolving through the engine's own records instead of fixing DNS is the smaller
/// and truer move: the name in the document IS a container on that network, and the
/// engine is the thing that assigned its address. A host it does not know is left
/// exactly as written, so an external `https://…` destination still goes through
/// real DNS, which works from here.
/// The HOST an endpoint names, when it names one this engine could know.
///
/// `None` for anything there is nothing to look up in: no scheme, or an IPv6
/// literal, which brings its own colons inside brackets and would be corrupted by
/// splitting on `:`. Shared by the read-back (which wants the host's ADDRESS) and
/// by `destination_networks` (which wants its NETWORKS), so the two cannot drift
/// into disagreeing about what counts as a name.
fn endpoint_host(endpoint: &str) -> Option<&str> {
    let (_, rest) = endpoint.split_once("://")?;
    let authority = rest.split_once('/').map_or(rest, |(a, _)| a);
    if authority.starts_with('[') {
        return None;
    }
    Some(authority.rsplit_once(':').map_or(authority, |(h, _)| h))
}

fn endpoint_for_read_back(endpoint: &str, ip_of: &dyn Fn(&str) -> Option<String>) -> String {
    let Some((scheme, rest)) = endpoint.split_once("://") else {
        return endpoint.to_string();
    };
    let (authority, path) = rest.split_once('/').map_or((rest, ""), |(a, p)| (a, p));
    let Some(host) = endpoint_host(endpoint) else {
        return endpoint.to_string();
    };
    let port = authority.rsplit_once(':').map(|(_, p)| p);
    let Some(ip) = ip_of(host) else {
        return endpoint.to_string();
    };
    let mut out = format!("{scheme}://{ip}");
    if let Some(p) = port {
        out.push(':');
        out.push_str(p);
    }
    if !path.is_empty() {
        out.push('/');
        out.push_str(path);
    }
    out
}

/// Percent-encodes the characters a LogQL selector carries into a query string.
///
/// Not a general encoder, and says so: the selector is ours, built right here from
/// a fixed label and a hex id, so the alphabet is known. A general one would be
/// more code to get wrong for no reader's benefit.
fn encode_query(q: &str) -> String {
    let mut out = String::with_capacity(q.len() * 3);
    for b in q.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The URL that asks Loki for the canary, over the window `[sent, until]`.
///
/// Two corrections live in this one function, both measured on 2026-12-19 against
/// the pinned `grafana/loki:3.3.2`.
///
/// **It selects on `{service_name="delonix"}` and NOT on the canary.** In Loki
/// 3.3.2 only `service_name` is an indexed label — `GET /loki/api/v1/labels`
/// returns exactly `["service_name"]` here — and the canary rides as structured
/// metadata inside the stream. `{delonix_canary="<id>"}` therefore returns the SAME
/// empty answer as an id that was never sent, so a read-back written the obvious
/// way reports a RED destination with the canary sitting inside it.
///
/// **`until` is the instant of the READ, not of the send.** The first version
/// passed `end = now` with `now` captured BEFORE the canary was posted, so the
/// record landed a few hundred milliseconds after the end of the window asking
/// about it: Loki answered 200, with streams, and without the one record being
/// looked for. The canary was in the destination the whole time — the query had
/// excluded it. A window that ends before the event it is looking for is the
/// read-back equivalent of the «200 and stored nothing» this ADR exists to catch.
fn loki_read_back_url(endpoint: &str, sent_nanos: u128, until_nanos: u128) -> String {
    // A second of slack behind the send: the clock that stamps the record is the
    // collector's, not ours, and the two need not agree to the nanosecond.
    let start = sent_nanos.saturating_sub(1_000_000_000);
    let end = until_nanos.max(sent_nanos);
    let q = encode_query("{service_name=\"delonix\"}");
    format!(
        "{}/loki/api/v1/query_range?query={q}&start={start}&end={end}&limit=1000",
        endpoint.trim_end_matches('/')
    )
}

/// The label an OTLP attribute arrives as in Prometheus.
///
/// Measured on 2026-12-19 against the pinned `prom/prometheus:v3.17.0`, through
/// the remote-write receiver: `delonix.canary` arrives as the label
/// `delonix_canary`, value verbatim. Derived here rather than written out so the
/// read-back cannot drift from `CANARY_ATTR` — rename the attribute and the
/// selector follows.
///
/// Anything that is not a letter, a digit or `_` becomes `_`, which is
/// Prometheus's own rule for a label name. A leading digit is not handled
/// because an attribute starting with one is not something this engine sends.
fn prometheus_label(attr: &str) -> String {
    attr.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

/// A nanosecond instant as the seconds-with-fraction Prometheus wants.
///
/// Measured: `start=<seconds>.123456789` is accepted (HTTP 200). Whole seconds would be
/// enough for the window this read-back asks about, but truncating the send
/// instant downwards and the read instant downwards can only ever narrow the
/// window at both ends, and this ADR has already paid once for a window that
/// ended before the event it was looking for.
fn prometheus_seconds(nanos: u128) -> String {
    format!("{}.{:09}", nanos / 1_000_000_000, nanos % 1_000_000_000)
}

/// The URL that asks Prometheus for the canary, over the window `[sent, until]`.
///
/// **It selects on the canary's ATTRIBUTE and never on the metric name**, and
/// that is not caution, it is a reproduced defect. Measured on 2026-12-19 against
/// the pinned `prom/prometheus:v3.17.0`: a canary carrying `unit: "1"` is stored
/// under `delonix_canary_ratio`, so `query=delonix_canary` answered 200 with a
/// non-empty vector that did **not** contain the id that had just been stored —
/// a RED destination with the data sitting in it, which is the exact shape D5
/// exists to catch. `{delonix_canary!=""}` found it. The probe's own payload
/// carries no unit today and is NOT renamed, which is precisely why selecting on
/// the name would look correct until the day somebody adds one.
///
/// It does not select on `{job="delonix"}` either, though that was measured to
/// work: `job` is the remote-write translation of `service.name`, and adding a
/// `service.namespace` would make it `<namespace>/delonix`. The attribute is the
/// one thing that arrived verbatim.
///
/// **`step` is mandatory**, measured: without it the API answers HTTP 400,
/// `cannot parse "" to a valid duration`. Five seconds, which over a window of a
/// few seconds is one or two points — enough, since the question is whether the
/// sample is there at all and not what shape it has.
fn prometheus_read_back_url(endpoint: &str, sent_nanos: u128, until_nanos: u128) -> String {
    // The same second of slack behind the send as Loki's, and for the same
    // reason: the clock that stamps the sample is the collector's, not ours.
    let start = sent_nanos.saturating_sub(1_000_000_000);
    let end = until_nanos.max(sent_nanos);
    let q = encode_query(&format!("{{{}!=\"\"}}", prometheus_label(CANARY_ATTR)));
    format!(
        "{}/api/v1/query_range?query={q}&start={}&end={}&step=5",
        endpoint.trim_end_matches('/'),
        prometheus_seconds(start),
        prometheus_seconds(end),
    )
}

/// The wall clock in nanoseconds, or 0 if the clock is before the epoch.
fn now_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// Whether Loki's answer carries this canary.
///
/// A plain substring search over the body, and that is enough BECAUSE the id is a
/// 16-hex-digit value generated for this one probe: it cannot collide with Loki's
/// own JSON. The alternative — walking `data.result[].values[][]` — would be more
/// code and would still end in the same comparison.
fn body_has_canary(body: &str, id: &str) -> bool {
    !id.is_empty() && body.contains(id)
}

/// What one destination gave back, before any judgement about the canary.
///
/// `Ok(None)` is «this kind has no measured query», `Err` is «the question could
/// not be put», `Ok(Some(body))` is «it answered, here is what it said». Kept
/// apart from the judgement so the canary and the CONTROL are decided from the
/// same single answer — asking twice would let a destination change between the
/// two reads and turn the control into noise.
fn read_back_fetch(
    dest: &ResolvedDestination,
    endpoint: &str,
    collector_id: &str,
    sent_nanos: u128,
    timeout: std::time::Duration,
) -> std::result::Result<Option<String>, String> {
    let url = match dest.kind {
        // `now_nanos()` and not the send instant: the window has to reach up to
        // THIS attempt, or a retry asks the same too-early question again.
        "loki" => loki_read_back_url(endpoint, sent_nanos, now_nanos()),
        // Measured the same way and on the same day as Loki's, against the
        // pinned Prometheus, with the metric-rename defect reproduced on demand
        // first. See `prometheus_read_back_url`.
        "prometheus" => prometheus_read_back_url(endpoint, sent_nanos, now_nanos()),
        // Every other kind by name, rather than a guessed URL. This ADR's own
        // standard — the nine destination rows were each measured — and a
        // read-back nobody has watched work is exactly the «answers 200 and
        // stores nothing» that D5 exists to catch.
        _ => return Ok(None),
    };
    let (status, body) = read_back_in_netns(collector_id, &url, timeout)?;
    if !(200..300).contains(&status) {
        return Err(format!("the destination answered {status}"));
    }
    Ok(Some(body))
}

/// Where and how to put the read-back question.
///
/// Grouped because the five travel together and mean one thing — «ask this
/// address, from this netns, about the window that opened when the canary was
/// sent, and keep trying until here». Clippy counted eight parameters and was
/// right to: a reader cannot hold eight positional arguments, and `sent_nanos`
/// next to `deadline` next to `timeout` is three different clocks in a row.
struct ReadBackAsk<'a> {
    /// The address to ask, already resolved through the engine's records.
    endpoint: &'a str,
    /// The collector's container, whose netns is the vantage point.
    collector_id: &'a str,
    /// When the canary was sent: the start of the window to ask about.
    sent_nanos: u128,
    /// Per-request timeout.
    timeout: std::time::Duration,
    /// When to stop retrying an `absent` reading.
    deadline: std::time::Instant,
}

/// Reads the canary back out of one destination, and checks the control.
///
/// The control is an id that was NEVER sent, looked for in the SAME answer. Without
/// it `Found` is worth very little: a read-back that matched on something which is
/// in every response would report every destination green forever. The control
/// turning up `true` is a defect in the read-back itself, not in the destination,
/// and is reported as such.
fn read_back_of(
    dest: &ResolvedDestination,
    ask: &ReadBackAsk<'_>,
    id: &str,
    control: &str,
) -> (ReadBack, bool) {
    loop {
        match read_back_fetch(
            dest,
            ask.endpoint,
            ask.collector_id,
            ask.sent_nanos,
            ask.timeout,
        ) {
            // A destination that cannot be asked will not start answering because
            // we asked again: DNS does not heal, and a holder that is down stays
            // down for this probe. Returned at once, with the reason.
            Err(why) => return (ReadBack::CouldNotAsk(why), false),
            Ok(None) => return (ReadBack::Unsupported, false),
            Ok(Some(body)) => {
                let control_leaked = body_has_canary(&body, control);
                if body_has_canary(&body, id) {
                    return (ReadBack::Found, control_leaked);
                }
                // ABSENT is the one outcome worth asking again for, and the live
                // run on 2026-12-19 is why: the counters say the record LEFT, and
                // a destination still has its own ingestion to do before the same
                // record is queryable. Reading once, immediately, reported `NOT
                // read back` over a destination that had it moments later.
                if std::time::Instant::now() >= ask.deadline {
                    return (ReadBack::Absent, control_leaked);
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
        }
    }
}

/// The one line a read-back prints.
pub(crate) fn read_back_line(r: &ReadBack) -> String {
    match r {
        ReadBack::Found => "read back — the destination kept it".to_string(),
        ReadBack::Absent => {
            "NOT read back — the destination answered and the canary is not in it".to_string()
        }
        ReadBack::CouldNotAsk(why) => format!("could not ask — {why}"),
        ReadBack::Unsupported => "no read-back measured for this destination kind yet".to_string(),
    }
}

fn cmd_probe(wait: u64, output: Option<&str>) -> Result<()> {
    let (_images, store) = super::util::open_stores_read()?;
    let found = super::util::find(&store, COLLECTOR_CONTAINER).ok();
    if !found
        .as_ref()
        .is_some_and(|c| matches!(c.status, delonix_model::records::Status::Running))
    {
        return Err(Error::Invalid(
            "telemetry probe: no collector is running — there is nothing for a canary to travel \
             through. Run `telemetry up -f <file>` first, and `telemetry status` to see what it \
             is serving."
                .to_string(),
        ));
    }
    let source: CollectorSource = std::fs::read(source_path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or_else(|| {
            Error::Invalid(format!(
                "telemetry probe: the collector is running but {} does not say which document it \
                 serves, so the probe cannot know which signals to send. Run `telemetry up` \
                 again.",
                source_path().display()
            ))
        })?;

    // The signals to send are the document's own: a metric sent to a document
    // with no metrics pipeline is dropped by the collector with nothing to
    // show for it, which would read as a red destination that is in fact fine.
    let docs = super::manifest::load(std::path::Path::new(&source.manifest))?;
    let doc = super::manifest::of_kind(&docs, k::TELEMETRY)
        .into_iter()
        .find(|d| d.metadata.name == source.document)
        .ok_or_else(|| {
            Error::Invalid(format!(
                "telemetry probe: document '{}' is no longer in {}",
                source.document, source.manifest
            ))
        })?;
    let spec = super::manifest::spec_of::<TelemetrySpec>(doc)?;
    let dests = validate_spec(&source.document, &spec)?;
    // The read-back asks from the COLLECTOR's own netns, so what it needs is that
    // container's id — not the network's name, which names no netns at all (see
    // `read_back_in_netns`). `found` is Some and Running by the check above.
    let collector_id = found
        .as_ref()
        .map(|c| c.id.clone())
        .unwrap_or_else(|| COLLECTOR_CONTAINER.to_string());
    let mut signals: Vec<Signal> = Vec::new();
    for d in &dests {
        for s in &d.signals {
            if !signals.contains(s) {
                signals.push(*s);
            }
        }
    }

    let id = canary_id();
    let before = scrape_exporter_health()?;
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .map_err(|e| Error::Invalid(format!("telemetry probe: HTTP client: {e}")))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut accepted: Vec<String> = Vec::new();
    for s in &signals {
        let url = format!("http://127.0.0.1:{OTLP_HTTP_PORT}{}", canary_path(*s));
        let body = canary_payload(*s, &id, now);
        let r = client
            .post(&url)
            .header("content-type", "application/json")
            .body(serde_json::to_vec(&body).unwrap_or_default())
            .send()
            .and_then(|r| r.error_for_status())
            .map_err(|e| {
                Error::Invalid(format!(
                    "telemetry probe: the collector did not take the {s:?} canary at {url}: {e}. \
                     That port is published on the loopback by `telemetry up`; a collector \
                     started by an older one does not have it, and has to be run again."
                ))
            })?;
        let _ = r.text();
        accepted.push(format!("{s:?}"));
    }

    // Wait for the counters to move. The exporters batch, so the record does
    // not leave on the same millisecond it arrives.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(wait);
    let mut after;
    loop {
        after = scrape_exporter_health()?;
        let moved = canary_verdicts(&before, &after)
            .iter()
            .all(|v| v.sent_after > v.sent_before || v.failed_after > v.failed_before);
        if (moved && !after.is_empty()) || std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    let verdicts = canary_verdicts(&before, &after);

    // The read-back, which is D5's actual criterion. `control` is an id that is
    // never sent anywhere: it is generated here and only ever searched for.
    let control = canary_id();
    let timeout = std::time::Duration::from_secs(5);
    // The name a document writes is resolved through the engine's own records,
    // because the child cannot resolve it with DNS from where it runs (see
    // `endpoint_for_read_back`). Built once, from the store already open.
    let known: Vec<(String, String)> = store
        .list()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|c| c.ip.clone().map(|ip| (c.name.clone(), ip)))
        .collect();
    let ip_of = |host: &str| -> Option<String> {
        known
            .iter()
            .find(|(n, _)| n == host)
            .map(|(_, ip)| ip.clone())
    };
    // The read-back gets the same budget the counters got: a destination has its
    // own ingestion to do after the record leaves.
    let read_deadline = std::time::Instant::now() + std::time::Duration::from_secs(wait.max(5));
    let reads: Vec<(&'static str, String, ReadBack, bool)> = dests
        .iter()
        .map(|d| {
            let endpoint = endpoint_for_read_back(&d.endpoint, &ip_of);
            let ask = ReadBackAsk {
                endpoint: &endpoint,
                collector_id: &collector_id,
                sent_nanos: now,
                timeout,
                deadline: read_deadline,
            };
            let (verdict, leaked) = read_back_of(d, &ask, &id, &control);
            (d.kind, d.endpoint.clone(), verdict, leaked)
        })
        .collect();

    if output == Some("json") {
        let v = serde_json::json!({
            "canary": id,
            "attribute": CANARY_ATTR,
            "document": source.document,
            "signals": accepted,
            "destinations": verdicts.iter().map(|v| serde_json::json!({
                "exporter": v.exporter,
                "sent": v.sent_after - v.sent_before,
                "send_failed": v.failed_after - v.failed_before,
                "queue_size": v.queued_after,
            })).collect::<Vec<_>>(),
            "read_back": reads.iter().map(|(kind, endpoint, r, leaked)| serde_json::json!({
                // Kept as one string, the shape the first version published: a
                // machine reader that already splits on the space would break
                // for nothing. The HUMAN line is the one that changed.
                "destination": format!("{kind} {endpoint}"),
                "verdict": match r {
                    ReadBack::Found => "found",
                    ReadBack::Absent => "absent",
                    ReadBack::CouldNotAsk(_) => "could-not-ask",
                    ReadBack::Unsupported => "unsupported",
                },
                "detail": read_back_line(r),
                "control_leaked": leaked,
            })).collect::<Vec<_>>(),
            "control": control,
        });
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
        return Ok(());
    }
    let mut d = super::output::Describe::new();
    d.field("Canary", &id);
    d.field("Attribute", CANARY_ATTR);
    d.field("Document", &source.document);
    d.field("Signals", accepted.join(", "));
    if !verdicts.is_empty() {
        d.section("Destinations");
        for v in &verdicts {
            d.field(&v.exporter, canary_line(v));
        }
    }
    if !reads.is_empty() {
        d.section("Read-back");
        for (kind, endpoint, r, _) in &reads {
            // The KIND is the key and the endpoint goes in the value. The first
            // version keyed on `"<kind> <endpoint>"`, and `field` pads a key to
            // 16 columns and does NOT pad past it: `loki http://f2e-loki:3100`
            // printed as `…:3100:read back`, with the verdict welded to the
            // port. Measured on 2026-12-19, on the live run of the slice after
            // it. Keying on the kind also lines this section up with
            // `Destinations` directly above, which keys on the exporter.
            d.field(kind, format!("{endpoint} — {}", read_back_line(r)));
        }
    }
    d.print();
    let leaked: Vec<String> = reads
        .iter()
        .filter(|(_, _, _, l)| *l)
        .map(|(kind, endpoint, _, _)| format!("{kind} {endpoint}"))
        .collect();
    // The control is only EVIDENCE where a read-back actually happened. Claiming
    // «no destination returned it» after four «could not ask» would be the same
    // empty reassurance this command exists to remove — measured on 2026-12-19,
    // when the first live run printed exactly that over a failed read-back.
    let asked = reads
        .iter()
        .filter(|(_, _, r, _)| matches!(r, ReadBack::Found | ReadBack::Absent))
        .count();
    if leaked.is_empty() {
        let control_note = if asked == 0 {
            "No destination could be read back, so the control proves nothing here.".to_string()
        } else {
            format!(
                "Control: the id {control} was never sent, and none of the {asked} destination(s) \
                 that answered returned it."
            )
        };
        println!(
            "\nThe counters above say the canary LEFT the engine; the read-back says whether the \
             destination KEPT it, which is what D5 asks. A destination can answer 200 and store \
             nothing, and only `{CANARY_ATTR}={id}` coming back out settles it. {control_note}"
        );
    } else {
        println!(
            "\nWARNING: the control id {control} was NEVER SENT and yet came back from: {}. That \
             is a defect in this read-back, not in the destination — whatever it matched on is in \
             every answer, so a green reading here means nothing until it is fixed.",
            leaked.join(", ")
        );
    }
    Ok(())
}

/// `telemetry down` — stop the collector, keep the file.
fn cmd_down() -> Result<()> {
    let (images, store) = super::util::open_stores()?;
    match super::util::find(&store, COLLECTOR_CONTAINER) {
        Ok(c) => {
            super::container::cmd_rm(&images, &store, &c.id, true)?;
            println!(
                "ok — collector '{COLLECTOR_CONTAINER}' stopped; {} kept",
                config_path().display()
            );
            Ok(())
        }
        Err(_) => {
            println!("ok — no collector was running");
            Ok(())
        }
    }
}

// ===================== The local telemetry stack (ADR-0124 D7) =====================
//
// Phase 5 of the ADR: `telemetry stack up` puts the destinations on a node that
// had nothing, and hands the collector a `kind: Telemetry` document naming them.
// What makes it one command and not a README is that every destination here was
// measured end to end first — the canary of D5 came back out of each one — so
// what `up` starts is a configuration somebody has watched work, not a sketch.

/// Pinned by digest for the same reason `COLLECTOR_IMAGE` is: a tag lets a node
/// change version in silence between two `stack up`s, and every number in this
/// ADR — memory at rest, time to ready, which receivers answer — was measured
/// against exactly these bytes.
const LOKI_IMAGE: &str =
    "grafana/loki:3.3.2@sha256:8af2de1abbdd7aa92b27c9bcc96f0f4140c9096b507c77921ffddf1c6ad6c48f";
const PROMETHEUS_IMAGE: &str =
    "prom/prometheus:v3.17.0@sha256:a6f2ddb4d32d78318cb4b13444db5bc15121785be19b74599ae1067a9a20761c";
const GRAFANA_IMAGE: &str =
    "grafana/grafana:13.4.0@sha256:0dcf4655bb133fe9f477dadc16c89b28d3da234b4598221ea693c391ac0d68b2";

/// The network the stack lives on, and the label that says a container is ours.
const STACK_NETWORK: &str = "delonix-telemetry";
const STACK_OWNER_LABEL: &str = "delonix.io/telemetry-stack";

/// The document `stack up` writes when nothing else is named.
const STACK_DOCUMENT: &str = "local";

/// One service of the stack: its container, its configuration, and how to tell
/// it is ready.
///
/// The destination `kind` and the endpoint are the SAME pair a person would
/// type after `--to`, because that is what this command passes on. The stack
/// does not get a private path into the renderer: it earns every refusal a
/// hand-written document earns, from the same `send_spec`.
struct StackService {
    /// Also the DNS name: the engine's internal DNS derives the name from the
    /// container's, measured in F2d, which is why the endpoint below can name
    /// it plainly.
    container: &'static str,
    image: &'static str,
    /// The configuration files: `(path under the mount, the bytes)`.
    ///
    /// A LIST, because Grafana needs three — the data sources, the dashboard
    /// provider, and the dashboard itself. Measured on 2026-12-19: mounting the
    /// whole `provisioning` directory instead COVERS the empty `plugins/` and
    /// `alerting/` subdirectories the image ships, and Grafana logs two errors
    /// about them on every start. File by file leaves the image's own
    /// directories in place and the start-up log clean.
    config: &'static [(&'static str, &'static str)],
    /// Where those files are mounted, and the arguments that point at them.
    config_mount: &'static str,
    command: &'static [&'static str],
    /// Environment the service needs, as `KEY=VALUE`.
    env: &'static [&'static str],
    /// The writable directory the service needs, inside the container.
    data_mount: &'static str,
    /// The uid the container runs as, `None` for the image's own user.
    ///
    /// Measured on 2026-12-19, and the reason this is not a constant: the
    /// OpenSearch image REFUSES uid 0 — «OpenSearch cannot run as root» — and
    /// restarted eleven times before `up` gave up. Running as the image's own
    /// user means writing into the data directory through the user namespace as
    /// a subuid, which is why the directory is made world-writable for exactly
    /// these services.
    user: Option<&'static str>,
    /// Published on the LOOPBACK, and the port the readiness probe asks.
    port: u16,
    /// Published too, and NOT asked.
    ///
    /// Empty for every service so far, and the field exists because the live run
    /// of 2026-12-19 proved the opposite needs saying: Graylog answers readiness
    /// on its API port and receives OTLP on another, and publishing the second
    /// took the collector's own 4317.
    extra_ports: &'static [u16],
    /// The path that answers while the service is still starting.
    ///
    /// `None` for a service with no HTTP of its own — Mongo. Measured reason not
    /// to invent one: Graylog is not `ALIVE` until Mongo answers IT, so Mongo's
    /// readiness is already covered by the service that depends on it.
    ready_path: Option<&'static str>,
    /// `<kind>=<endpoint>`, for `--to`. The renderer appends each kind's own
    /// suffix (`/otlp`, `/api/v1/write`) from the D4 table, so it is NOT
    /// written here — two copies of a suffix is one copy too many.
    ///
    /// `None` for a service that is not a destination. Grafana READS what the
    /// others store: putting it in the document as a `--to` would hand the
    /// collector an endpoint that accepts nothing, and the renderer would be
    /// right to refuse it.
    destination: Option<StackDestination>,
    /// How long to keep asking THIS service, in seconds.
    ///
    /// Per service, because the measured times are orders of magnitude apart and
    /// one number cannot serve both ends: Prometheus answered on the first probe
    /// and Grafana took between 26 s and 339 s across seven starts of the same
    /// pinned image on the SAME machine — a thirteen-fold spread, from the page
    /// cache and the disk and not from the core count, since the starts capped
    /// at 2 and 1 vCPU came in at 83 s and 43 s. A single budget wide enough for
    /// Grafana would leave `up` stuck for twelve minutes on a Loki that is never
    /// coming back; one narrow enough for Loki would fail a Grafana that was
    /// working.
    ready_budget_s: u64,
}

/// How a service is named in the document the collector is given.
#[derive(Clone, Copy)]
struct StackDestination {
    kind: &'static str,
    /// NOT always the port readiness is asked on: Graylog answers on 9000 and
    /// receives OTLP on 4317.
    port: u16,
    /// `Some("http")` for an endpoint the D4 table writes as a URL, `None` for
    /// one it writes as `host:port` — `graylog: graylog:4317`, measured against
    /// the renderer, which refuses a scheme there.
    scheme: Option<&'static str>,
}

/// Loki's configuration, measured on the pinned image on 2026-12-19.
///
/// Four things in it are load-bearing and were each watched to matter:
///
/// * `schema_config` with `tsdb`/`v13` — the only schema 3.3.2 will index into;
/// * `allow_structured_metadata: true` — without it the OTLP attributes (the
///   canary's own `delonix.canary` among them) are refused at ingestion;
/// * the ring `inmemory` with `replication_factor: 1` — one node, no consul;
/// * `reject_old_samples: false` — a canary is stamped by the sender, and a
///   node whose clock drifted behind Loki's would otherwise have its record
///   dropped while every hop reported success, which is exactly the silence D5
///   exists to break.
const LOKI_CONFIG: &str = r#"auth_enabled: false
server:
  http_listen_port: 3100
  grpc_listen_port: 9096
  log_level: warn
common:
  instance_addr: 127.0.0.1
  path_prefix: /loki
  storage:
    filesystem:
      chunks_directory: /loki/chunks
      rules_directory: /loki/rules
  replication_factor: 1
  ring:
    kvstore:
      store: inmemory
schema_config:
  configs:
    - from: 2024-01-01
      store: tsdb
      object_store: filesystem
      schema: v13
      index:
        prefix: index_
        period: 24h
limits_config:
  allow_structured_metadata: true
  reject_old_samples: false
"#;

/// Prometheus does not go looking for workloads: the collector WRITES their
/// metrics to it, through `prometheus_remote_write`.
///
/// It scrapes exactly ONE target, the collector's own `:8888`, and that is not
/// decoration. Measured on 2026-12-19 with `scrape_configs: []`: the collector
/// served `otelcol_receiver_accepted_log_records` on that port the whole time
/// and NOTHING read it, so a query for it through Grafana answered
/// `status: success` with zero series — a dashboard panel that is empty for ever
/// while every component reports healthy. That is the exact shape of quiet
/// failure this ADR exists to remove, so the panel that answers «did anything
/// arrive?» gets the one scrape that makes it answerable.
///
/// The target is the collector's CONTAINER NAME, which the engine's internal DNS
/// resolves on this network — and it is scraped before the collector exists,
/// because `stack up` starts the collector last. Prometheus resolves at each
/// scrape, so the target goes from down to up on its own; `up{job="otel"}`
/// is itself the honest record of that.
const PROMETHEUS_CONFIG: &str = r#"global:
  scrape_interval: 30s
scrape_configs:
  - job_name: otel
    static_configs:
      - targets: ['otel:8888']
"#;

/// Grafana's data sources, provisioned from a file so that nothing has to be
/// clicked. D7 asks for exactly this: «Grafana with the Prometheus and Loki data
/// sources provisioned».
///
/// The URLs are the CONTAINER NAMES, which the engine's internal DNS resolves on
/// this network — the same property that lets the collector's document name the
/// destinations. `access: proxy` and not `direct` is what makes that work at
/// all: with `direct` the browser resolves the URL, and a browser on the host
/// cannot reach a rootless bridge, so every panel would fail while Grafana
/// itself was healthy.
///
/// The `uid`s are fixed rather than generated, because a dashboard refers to a
/// data source by uid: a generated one would make every dashboard this stack
/// ever ships unportable between two `stack up`s.
const GRAFANA_DATASOURCES: &str = r#"apiVersion: 1
datasources:
  - name: Prometheus
    type: prometheus
    access: proxy
    url: http://prometheus:9090
    isDefault: true
    uid: delonix-prometheus
  - name: Loki
    type: loki
    access: proxy
    url: http://loki:3100
    uid: delonix-loki
"#;

/// The dashboard provider: it tells Grafana to read `*.json` out of the
/// provisioning directory it is itself declared in.
///
/// `path` points INSIDE the configuration mount and not into the data volume:
/// the dashboard is part of what this engine ships, so it is replaced whenever
/// the engine is, and `can_keep_service` compares it like any other
/// configuration file. Writing it into `/var/lib/grafana` instead would leave
/// yesterday's dashboard in a volume that `down` deliberately keeps.
///
/// `allowUiUpdates: false` so a panel edited in the browser is not silently the
/// new truth: the file is.
const GRAFANA_DASHBOARD_PROVIDER: &str = r#"apiVersion: 1
providers:
  - name: delonix
    orgId: 1
    folder: Delonix
    type: file
    disableDeletion: false
    allowUiUpdates: false
    options:
      path: /etc/grafana/provisioning/dashboards
"#;

/// The dashboard's uid: the stable half of the URL `up` prints, and the reason
/// the data source uids above are fixed too.
const GRAFANA_DASHBOARD_UID: &str = "delonix-telemetry";

/// The counters the pinned collector was MEASURED to serve on `:8888`, on
/// 2026-12-19, with a document carrying Logs and Metrics.
///
/// This list exists because the first dashboard written for this stack asked for
/// `otelcol_receiver_accepted_spans`, and the panel was empty for ever: a
/// collector only creates a signal's counters once it has accepted that signal,
/// and no document of this stack collects traces. Measured in three steps — 20
/// metric names before anything was sent, none of them a receiver counter; then
/// `otelcol_receiver_accepted_log_records{receiver="otlp"} = 1` within one
/// scrape of the canary; then 35 names, these among them. A panel naming
/// anything outside this list is a panel nobody can distinguish from a broken
/// one.
/// `#[cfg(test)]`: this is the measurement the dashboard is checked against, not
/// something the engine reads at run time — the dashboard is a constant, so the
/// check belongs where constants are checked.
#[cfg(test)]
const COLLECTOR_COUNTERS: &[&str] = &[
    "otelcol_receiver_accepted_log_records",
    "otelcol_receiver_accepted_metric_points",
    "otelcol_receiver_refused_log_records",
    "otelcol_receiver_refused_metric_points",
    "otelcol_receiver_failed_log_records",
    "otelcol_receiver_failed_metric_points",
    "otelcol_exporter_sent_log_records",
    "otelcol_exporter_sent_metric_points",
];

/// The dashboard the stack ships: what arrived, what left, and what was lost —
/// each panel naming its data source by the uid fixed above.
///
/// These are the collector's OWN counters, which is what makes the dashboard
/// answer the question this ADR opens with — «did anything arrive?» — rather
/// than requiring a workload to be instrumented first. In and out are on the
/// same panel on purpose: accepted without sent is the collector holding a
/// queue, and that difference is the whole diagnosis.
///
/// The third panel is the one worth having. `refused` and `failed` are how a
/// record disappears while every container reports healthy, which is exactly the
/// failure D5's canary exists to catch — and a canary is a single moment, while
/// this panel is the standing version of the same question.
const GRAFANA_DASHBOARD: &str = r#"{
  "uid": "delonix-telemetry",
  "title": "Telemetry",
  "tags": ["delonix"],
  "timezone": "browser",
  "schemaVersion": 39,
  "time": { "from": "now-1h", "to": "now" },
  "panels": [
    {
      "type": "timeseries",
      "title": "Logs: accepted by the collector, sent to the destination",
      "datasource": { "type": "prometheus", "uid": "delonix-prometheus" },
      "gridPos": { "h": 8, "w": 12, "x": 0, "y": 0 },
      "targets": [
        {
          "expr": "otelcol_receiver_accepted_log_records",
          "legendFormat": "accepted",
          "refId": "A"
        },
        {
          "expr": "otelcol_exporter_sent_log_records",
          "legendFormat": "sent",
          "refId": "B"
        }
      ]
    },
    {
      "type": "timeseries",
      "title": "Metric points: accepted by the collector, sent to the destination",
      "datasource": { "type": "prometheus", "uid": "delonix-prometheus" },
      "gridPos": { "h": 8, "w": 12, "x": 12, "y": 0 },
      "targets": [
        {
          "expr": "otelcol_receiver_accepted_metric_points",
          "legendFormat": "accepted",
          "refId": "A"
        },
        {
          "expr": "otelcol_exporter_sent_metric_points",
          "legendFormat": "sent",
          "refId": "B"
        }
      ]
    },
    {
      "type": "timeseries",
      "title": "Refused and failed — a record lost while everything reports healthy",
      "datasource": { "type": "prometheus", "uid": "delonix-prometheus" },
      "gridPos": { "h": 8, "w": 24, "x": 0, "y": 8 },
      "targets": [
        {
          "expr": "otelcol_receiver_refused_log_records",
          "legendFormat": "logs refused",
          "refId": "A"
        },
        {
          "expr": "otelcol_receiver_failed_log_records",
          "legendFormat": "logs failed",
          "refId": "B"
        },
        {
          "expr": "otelcol_receiver_refused_metric_points",
          "legendFormat": "metric points refused",
          "refId": "C"
        },
        {
          "expr": "otelcol_receiver_failed_metric_points",
          "legendFormat": "metric points failed",
          "refId": "D"
        }
      ]
    },
    {
      "type": "logs",
      "title": "Logs",
      "datasource": { "type": "loki", "uid": "delonix-loki" },
      "gridPos": { "h": 10, "w": 24, "x": 0, "y": 16 },
      "targets": [{ "expr": "{service_name=~\".+\"}", "refId": "A" }]
    }
  ]
}
"#;

/// The services, in the order `up` starts them.
const STACK_SERVICES: &[StackService] = &[
    StackService {
        container: "loki",
        image: LOKI_IMAGE,
        config: &[("config.yaml", LOKI_CONFIG)],
        config_mount: "/etc/loki",
        command: &["-config.file=/etc/loki/config.yaml"],
        env: &[],
        data_mount: "/loki",
        user: Some("0:0"),
        port: 3100,
        // Measured: `/ready` answers 503 with a body while the ingester is
        // still joining the ring, and `ready` once it has.
        extra_ports: &[],
        ready_path: Some("/ready"),
        destination: Some(StackDestination {
            kind: "loki",
            port: 3100,
            scheme: Some("http"),
        }),
        // Measured at ~15–18 s with the machine quiet; a generous multiple of
        // that, because the ring join is disk work and this host has been at
        // 97 % disk with load 58 inside the same week.
        ready_budget_s: 300,
    },
    StackService {
        container: "prometheus",
        image: PROMETHEUS_IMAGE,
        config: &[("prometheus.yml", PROMETHEUS_CONFIG)],
        config_mount: "/etc/prometheus",
        // `--web.enable-remote-write-receiver` is not optional, and this is not
        // read out of documentation: without it the pinned image answers
        // `POST /api/v1/write` with 404 and the text «remote write receiver
        // needs to be enabled with --web.enable-remote-write-receiver»; with
        // it, 400 on an empty body, because the route now exists and is trying
        // to decompress. Measured on 2026-12-19 in both directions, with a 404
        // on a route that does not exist as the control.
        command: &[
            "--config.file=/etc/prometheus/prometheus.yml",
            "--storage.tsdb.path=/prometheus",
            "--web.enable-remote-write-receiver",
        ],
        env: &[],
        data_mount: "/prometheus",
        user: Some("0:0"),
        port: 9090,
        extra_ports: &[],
        ready_path: Some("/-/ready"),
        destination: Some(StackDestination {
            kind: "prometheus",
            port: 9090,
            scheme: Some("http"),
        }),
        // Answered on the FIRST probe, twice measured. Still 300: the budget is
        // what the engine will tolerate, not what it expects.
        ready_budget_s: 300,
    },
    // Grafana comes LAST, and that is the whole reason it can be here at all.
    // Its data sources name `prometheus` and `loki`, so it is only useful once
    // those two answer; and because `up` waits for each service before starting
    // the next, by the time Grafana boots its two back ends are already up. A
    // Grafana started first would come up healthy with two data sources that
    // fail, which is the shape of quiet failure this ADR exists to remove.
    StackService {
        container: "grafana",
        image: GRAFANA_IMAGE,
        // PATHS under the mount, not bare names: Grafana reads provisioning from
        // `<dir>/datasources/*.yaml` and `<dir>/dashboards/*.yaml`, and a file
        // in the wrong place is read by nobody and reported by nothing.
        config: &[
            ("datasources/delonix.yaml", GRAFANA_DATASOURCES),
            ("dashboards/delonix.yaml", GRAFANA_DASHBOARD_PROVIDER),
            ("dashboards/telemetry.json", GRAFANA_DASHBOARD),
        ],
        config_mount: "/etc/grafana/provisioning",
        // No arguments: everything it needs is the provisioning directory and
        // its own data directory.
        command: &[],
        // Read-only anonymous access, which is the owner's decision of
        // 2026-12-19: a local stack that the engine starts prints an address and
        // NO credential, so there is nothing to type and nothing to leak into a
        // handoff. Measured without it: `/api/search` and
        // `/api/dashboards/uid/delonix-telemetry` answer 401, so the dashboard
        // this stack provisions could not be opened by the person the stack was
        // started for. `Viewer` and not `Editor`: a panel changed in the browser
        // must not become the truth, the provisioned file is.
        env: &[
            "GF_AUTH_ANONYMOUS_ENABLED=true",
            "GF_AUTH_ANONYMOUS_ORG_ROLE=Viewer",
        ],
        data_mount: "/var/lib/grafana",
        user: Some("0:0"),
        port: 3000,
        // `/api/health` answers WITHOUT credentials and carries the database's
        // own verdict, which is the part that takes the time: the unified
        // storage migrations.
        extra_ports: &[],
        ready_path: Some("/api/health"),
        // Not a destination: it reads what the other two store.
        destination: None,
        // Twelve minutes, and the number is not padding. Measured on THE SAME
        // machine on 2026-12-19, same pinned image, across seven starts: 26 s,
        // 43 s, 83 s, 88 s, 176 s and 339 s — a thirteen-fold spread with the
        // code unchanged. The spread does not come from the core count: the
        // starts capped at 2 and 1 vCPU took 83 s and 43 s, FASTER than two of
        // the 22-core ones. What it tracks is the page cache and the disk, over
        // a 518 MB image and 832 database migrations. A budget set to what a
        // warm run does would turn a cold one into a failure, so this is set
        // over twice the slowest start measured.
        ready_budget_s: 720,
    },
];

/// The line `up` ends with: where to look, for the service that is there to be
/// LOOKED AT.
///
/// PURE, and it returns nothing for a destination: Loki and Prometheus have
/// addresses too, but printing three URLs leaves the operator choosing between
/// them, and two of the three answer with JSON.
///
/// No credential in the line, and none anywhere else either — that is the
/// owner's decision of 2026-12-19, and the `env` of the Grafana row is what
/// makes the line true. A line that named an address behind a login would be
/// worse than no line: the person follows it and meets a form.
fn stack_open_line(service: &StackService) -> Option<String> {
    if service.destination.is_some() {
        return None;
    }
    Some(format!(
        "open http://127.0.0.1:{}/d/{GRAFANA_DASHBOARD_UID} — read-only, no sign-in",
        service.port
    ))
}

/// The three images `--with graylog` adds, pinned for the reason the rest are.
///
/// The Graylog digest is the owner's `7.2` from D7. The other two are the
/// versions phase 1 measured the 2.42 GiB with, because that figure is what the
/// owner decided `--with graylog` against and a different version would describe
/// a different decision.
const GRAYLOG_IMAGE: &str =
    "graylog/graylog:7.2@sha256:6aa8a8f968b1599118c8d0a11cff39ed0863b93b228ff27811466a46d56ad77a";
const OPENSEARCH_IMAGE: &str = "opensearchproject/opensearch:2.19.1";
const MONGO_IMAGE: &str = "mongo:7.0";

/// The three services of `--with graylog`, in the order they have to start.
///
/// Two measurements on 2026-12-19 shape this table, and neither is in the ADR:
///
/// * **The OpenSearch switch is not the one the ADR implies.** Setting
///   `plugins.security.disabled=true` is not enough: from 2.12 the image's
///   entrypoint runs the demo-configuration installer and QUITS without
///   `OPENSEARCH_INITIAL_ADMIN_PASSWORD` — the container dies before OpenSearch
///   starts, with its own message and not the engine's. `DISABLE_SECURITY_PLUGIN`
///   and `DISABLE_INSTALL_DEMO_CONFIG` are the switches that work; with them,
///   OpenSearch answered 200 in 37 s and Graylog in 23 s more.
/// * **The heap is pinned here, on purpose.** D7 says so in words: left alone,
///   the JVM sizes itself from the RAM it can see, so on a 16 GB laptop
///   OpenSearch alone would reserve several GiB, and the 2.42 GiB the decision
///   rests on is the best configured case. Measured here, rootless, with the
///   heap pinned: graylog 798 MiB anon, opensearch 1 615, mongo 88 — **2 501 MiB
///   irreducible**, which is MORE than the 2 114 the disposable VM reported and
///   seven times the default stack's ~360. The owner's decision to keep this
///   behind an opt-in comes out stronger, not weaker.
const GRAYLOG_SERVICES: &[StackService] = &[
    StackService {
        container: "mongo",
        image: MONGO_IMAGE,
        config: &[],
        config_mount: "",
        command: &[],
        env: &[],
        data_mount: "/data/db",
        user: Some("0:0"),
        // Published nowhere and asked nothing: a database the operator has no
        // business reaching, whose readiness Graylog's own `ALIVE` already
        // covers. The port is still named because the DNS name and the port are
        // how Graylog finds it on this network.
        port: 27017,
        extra_ports: &[],
        ready_path: None,
        destination: None,
        // Asked nothing, so the budget buys nothing; it is still a real number
        // and not zero, because the field is what `wait_until_ready` is given
        // and a zero here would mean «give up before the first question» the day
        // somebody gives Mongo a probe.
        ready_budget_s: 300,
    },
    StackService {
        container: "opensearch",
        image: OPENSEARCH_IMAGE,
        config: &[],
        config_mount: "",
        command: &[],
        env: &[
            "OPENSEARCH_JAVA_OPTS=-Xms1g -Xmx1g",
            "discovery.type=single-node",
            "DISABLE_SECURITY_PLUGIN=true",
            "DISABLE_INSTALL_DEMO_CONFIG=true",
            "bootstrap.memory_lock=false",
            // Graylog creates and manages its own indices and index sets; an
            // index that appeared because something wrote to a name would be an
            // index Graylog does not know it has.
            "action.auto_create_index=false",
        ],
        data_mount: "/usr/share/opensearch/data",
        // NOT root: the image refuses it. See `user` on the struct.
        user: None,
        port: 9200,
        extra_ports: &[],
        // ASKED, and this is the correction the live run earned. With no probe
        // here, `up` started OpenSearch, moved on, and spent Graylog's whole
        // budget on a Graylog that could never answer — 18m42s, and the error
        // blamed Graylog for a failure one layer below it. Measured: `/` answers
        // 200 once the node is up, 37 s on a warm image.
        ready_path: Some("/"),
        destination: None,
        // 37 s measured on a warm image; 300 to survive the cold pull of a
        // 1.1 GB image on this disk.
        ready_budget_s: 300,
    },
    StackService {
        container: "graylog",
        image: GRAYLOG_IMAGE,
        config: &[],
        config_mount: "",
        command: &[],
        env: &[
            // Sixteen characters minimum, and the same on every start or the
            // stored sessions and encrypted input fields stop decrypting. It is
            // a LOCAL diagnostic stack reachable only on the loopback, so this
            // is a fixed value and not a generated one: a secret that changed
            // per `up` would silently invalidate what the previous `up` stored.
            // Written out, because `env` is a list of `KEY=VALUE` literals and
            // `concat!` does not take a const. The two consts below are the same
            // bytes, and `the_two_secrets_of_the_table_are_the_two_consts` is
            // what keeps them the same bytes.
            "GRAYLOG_PASSWORD_SECRET=delonix-telemetry-stack-local-secret",
            "GRAYLOG_ROOT_PASSWORD_SHA2=\
             8c6976e5b5410415bde908bd4dee15dfb167a9c873fc4bb8a81f6f2ab448a918",
            "GRAYLOG_HTTP_EXTERNAL_URI=http://127.0.0.1:9000/",
            "GRAYLOG_MONGODB_URI=mongodb://mongo:27017/graylog",
            "GRAYLOG_ELASTICSEARCH_HOSTS=http://opensearch:9200",
        ],
        data_mount: "/usr/share/graylog/data/data",
        user: Some("0:0"),
        port: 9000,
        // The OTLP port is NOT published, and the live run of 2026-12-19 is why.
        // Publishing it took `127.0.0.1:4317` — the very port the collector
        // publishes — and the collector then died without writing a line, so
        // `stack up` reported five services `ready` and left the thing they
        // exist to feed dead. Nothing on the HOST sends to this port: the canary
        // goes to the COLLECTOR on 4318, the collector reaches Graylog inside the
        // network by the DNS name of D2, and the read-back is Graylog's HTTP API
        // on 9000, which IS published.
        extra_ports: &[],
        // Measured, and the reason this is not `/api/system`: `lbstatus` answers
        // `ALIVE` with NO credential, while `/api/system` answers 401 — a probe
        // pointed at the second would read 401 for ever.
        ready_path: Some("/api/system/lbstatus"),
        destination: Some(StackDestination {
            kind: "graylog",
            port: GRAYLOG_OTLP_PORT,
            // No scheme: the D4 table writes an `otlp_grpc` endpoint as
            // `host:port`, and the renderer refuses one with a scheme.
            scheme: None,
        }),
        // 23 s after OpenSearch answered, measured by hand on 2026-12-19, and
        // 215 s in the phase-1 artefact on a colder machine. Six hundred, for the
        // same reason Grafana gets 720: the slow case here is a cold pull plus
        // the journal and index-set bootstrap, not the fast one.
        ready_budget_s: 600,
    },
];

/// The OTLP port of D4's `graylog` destination: gRPC, 4317.
///
/// The owner's default, and it is MEASURED and not read: #1618 proved delivery
/// over 4317 with the collector's counters and the record back, after the jar
/// reading alone had only proved the class exists.
const GRAYLOG_OTLP_PORT: u16 = 4317;

/// What the two secrets of the table above are EXPECTED to be: `admin`,
/// SHA-256, and a fixed password secret.
///
/// Test-only, and the duplication is the point. `env` is a list of `KEY=VALUE`
/// literals, and no macro in std builds one from a const, so the bytes have to
/// be written out in the table; these two are the second copy, and
/// `the_two_secrets_of_the_table_are_the_two_consts` is what keeps the two
/// copies equal. Without them the table could be edited to anything and nothing
/// would say so.
///
/// Both are fixed rather than generated for a measured reason: Graylog stops
/// decrypting the sessions and encrypted input fields the previous `up` stored
/// the moment the password secret changes, so a value generated per `up` would
/// lock the operator out of the stack they already have.
#[cfg(test)]
const GRAYLOG_ROOT_PASSWORD_SHA2: &str =
    "8c6976e5b5410415bde908bd4dee15dfb167a9c873fc4bb8a81f6f2ab448a918";
#[cfg(test)]
const GRAYLOG_PASSWORD_SECRET: &str = "delonix-telemetry-stack-local-secret";

/// What `--with` understands, and what it refuses.
fn stack_services(with: &[String]) -> std::result::Result<Vec<&'static StackService>, String> {
    let mut out: Vec<&StackService> = STACK_SERVICES.iter().collect();
    for name in with {
        match name.as_str() {
            // The three go in FRONT: Graylog cannot answer before Mongo and
            // OpenSearch do, and `up` starts them in the order of this list.
            "graylog" => {
                let mut group: Vec<&StackService> = GRAYLOG_SERVICES.iter().collect();
                group.extend(out);
                out = group;
            }
            // REFUSED BY NAME, with the list: `--with tempo` is the obvious
            // thing to try next — the ADR pins Tempo and D5 read a span back
            // from it — and «unknown value» would not say that it is simply not
            // built yet. Grafana is NOT in this message any more: F5b put it in
            // the default stack, so naming it here would send the operator
            // looking for a flag for something they already have.
            other => {
                return Err(format!(
                    "--with {other}: this stack knows only 'graylog'. Tempo is pinned in \
                     ADR-0124 but is not part of `stack up` yet; run it yourself and point a \
                     `kind: Telemetry` document at it with `telemetry up`"
                ))
            }
        }
    }
    Ok(out)
}

/// Every service this command knows about, whatever `--with` said.
///
/// `down` and `status` use this and not `stack_services`: a `stack down` that
/// only looked at the services NAMED on its own command line would leave 2.5 GiB
/// of Graylog running and report `ok`, which is the shape of silent success this
/// whole ADR exists to remove. Ownership is decided by the label, not by a flag.
fn all_stack_services() -> Vec<&'static StackService> {
    GRAYLOG_SERVICES
        .iter()
        .chain(STACK_SERVICES.iter())
        .collect()
}

/// The host setting OpenSearch cannot start without.
///
/// Refused BEFORE anything is pulled, by the rule #1623 wrote into `up`: 2.3 GB
/// of images and three containers, and then a Java exception out of a container
/// the operator did not choose to run, is the worst possible way to learn that a
/// sysctl is 65530. It is 262144 on this machine; the Linux default is 65530,
/// and rootless cannot raise it, so the fix belongs to the operator.
fn max_map_count_ok(read: &dyn Fn() -> Option<u64>) -> std::result::Result<(), String> {
    const NEEDED: u64 = 262_144;
    match read() {
        Some(v) if v >= NEEDED => Ok(()),
        Some(v) => Err(format!(
            "vm.max_map_count is {v}, and OpenSearch needs at least {NEEDED} — \
             `--with graylog` would pull 2.3 GB and then die inside a container. \
             Raise it with `sudo sysctl -w vm.max_map_count={NEEDED}` (and in \
             /etc/sysctl.d to keep it), or leave `--with graylog` out"
        )),
        // Unreadable is NOT a refusal: a kernel that does not publish the knob
        // is not a kernel known to be below it, and refusing on absence would
        // block a machine that works.
        None => Ok(()),
    }
}

fn host_max_map_count() -> Option<u64> {
    std::fs::read_to_string("/proc/sys/vm/max_map_count")
        .ok()?
        .trim()
        .parse()
        .ok()
}

fn stack_dir() -> std::path::PathBuf {
    telemetry_dir().join("stack")
}

/// `--to` for the whole stack: each service named by its container, which is
/// its DNS name on this network.
fn stack_destinations(services: &[&StackService]) -> Vec<String> {
    services
        .iter()
        .filter_map(|s| s.destination.map(|d| (s.container, d)))
        .map(|(container, d)| match d.scheme {
            Some(scheme) => format!("{}={scheme}://{container}:{}", d.kind, d.port),
            // `graylog: graylog:4317` — the D4 table writes an `otlp_grpc`
            // endpoint as `host:port`, and the renderer refuses one with a
            // scheme. Measured against the renderer, not read from it.
            None => format!("{}={container}:{}", d.kind, d.port),
        })
        .collect()
}

/// Whether a container of this name is one of OURS.
///
/// PURE, with the lookup injected, for the reason #1637 taught: a function that
/// reads the store itself is a function no unit test measures, and the mutant
/// that deletes the label check then kills nothing.
fn stack_name_is_free(
    container: &str,
    labelled_owner: &dyn Fn(&str) -> Option<Option<String>>,
) -> std::result::Result<(), String> {
    match labelled_owner(container) {
        // Nothing of that name: free.
        None => Ok(()),
        // Ours: `up` may replace it.
        Some(Some(owner)) if owner == STACK_NETWORK => Ok(()),
        // Somebody else's. REFUSE BY NAME rather than take it over: the engine's
        // internal DNS derives `loki.delonix.internal` from the container name,
        // so this command needs that exact name — and a `stack up` that removed
        // a container somebody else is running, in order to claim a name as
        // generic as `loki`, would be the loudest possible version of the quiet
        // failures this ADR is about.
        Some(_) => Err(format!(
            "container '{container}' already exists and is not part of the telemetry stack — \
             `telemetry stack up` needs that exact name, because the destination is reached by \
             its DNS name. Rename or remove it, or run the destinations yourself and point a \
             `kind: Telemetry` document at them with `telemetry up`"
        )),
    }
}

/// What the store says about a name: `None` for absent, `Some(owner)` for
/// present, where `owner` is this stack's label if it carries one.
fn container_stack_owner(name: &str) -> Option<Option<String>> {
    let (_images, store) = super::util::open_stores_read().ok()?;
    let c = store
        .list()
        .unwrap_or_default()
        .into_iter()
        .find(|c| c.name == name)?;
    Some(c.labels.get(STACK_OWNER_LABEL).cloned())
}

/// Whether a service that is already there can be LEFT ALONE.
///
/// PURE, and separated because the first version had no such question: `up`
/// removed and recreated both destinations every time, measured at 27 s and —
/// far worse than the seconds — it restarted a Loki that was serving, losing
/// the collector's in-flight queue with it. `telemetry up` promises idempotence
/// one layer down («run it again unchanged and nothing restarts»); a `stack up`
/// that did not would make the pair unusable together.
///
/// Three things have to hold. EVERY configuration file on disk has to be the one
/// this binary would write, or the service is running yesterday's file — these
/// read their configuration once, at start-up, exactly like the collector, and
/// Grafana has three of them, so comparing only the first would leave a stale
/// dashboard in place for ever. The image has to be the pinned one, or the node
/// is on a version none of this ADR's numbers describe. And it has to be
/// running: a container that exited is not serving, whatever its configuration
/// says.
fn can_keep_service(
    service: &StackService,
    on_disk: &[Option<&str>],
    present: Option<(&str, &str)>,
) -> bool {
    let Some((image, status)) = present else {
        return false;
    };
    if on_disk.len() != service.config.len() {
        return false;
    }
    let same = service
        .config
        .iter()
        .zip(on_disk)
        .all(|((_, body), found)| *found == Some(*body));
    same && image == service.image && status == "Running"
}

/// What a readiness probe found.
#[derive(Debug, PartialEq, Eq)]
enum Ready {
    /// It answered 2xx.
    Yes,
    /// It answered, and said it is not ready yet (Loki's 503 while the ingester
    /// joins the ring).
    NotYet(u16),
    /// Nothing answered: the process has not opened the socket. Measured — and
    /// this is why a probe that only knows about 503 does not cover start-up:
    /// before the listener exists, `curl` reports no status at all.
    NoAnswer(String),
}

/// One readiness question, with the verdict separated from the waiting so the
/// wait loop can be tested without a server.
fn ready_of(status: std::result::Result<u16, String>) -> Ready {
    match status {
        Ok(code) if (200..300).contains(&code) => Ready::Yes,
        Ok(code) => Ready::NotYet(code),
        Err(e) => Ready::NoAnswer(e),
    }
}

fn probe_ready(url: &str, timeout: std::time::Duration) -> std::result::Result<u16, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|e| e.to_string())?;
    client
        .get(url)
        .send()
        .map(|r| r.status().as_u16())
        .map_err(|e| e.to_string())
}

/// How often to ask. HOW LONG is per service (`ready_budget_s`), because the
/// measured times are orders of magnitude apart.
///
/// NOT a short fixed timeout, and the ADR names the reason twice: the Graylog of
/// phase 1 answered in 80 s on one run and 215 s on another, on the same machine
/// on the same night, purely from host load; Grafana ranged from 26 s to 339 s
/// over seven starts of the same pinned image on this one machine. The fast
/// measurement is exactly the number that must not become the budget.
const READY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3);

/// Ask until it is ready or the budget runs out, reporting the LAST thing it
/// said. A timeout that reports only «not ready» tells the operator nothing it
/// did not already know; the last status, or the last connection error, is what
/// separates «still starting» from «started and broken».
///
/// The ASK IS INJECTED, and that is not ceremony. The first version called
/// `probe_ready` itself, and its test then measured THE MACHINE: it ran right
/// after the live proof, found the real Loki still listening on 3100, and
/// reported ready where nothing should have answered — green here, green in CI
/// for the opposite reason, and measuring neither. Same shape, and the same
/// lesson, as `destination_networks` in #1637.
fn wait_until_ready_with(
    service: &StackService,
    budget: std::time::Duration,
    ask: &dyn Fn(&str) -> std::result::Result<u16, String>,
    rest: &dyn Fn(),
) -> Result<()> {
    // Nothing to ask is not a failure and not a readiness either: Mongo has no
    // HTTP of its own, and Graylog's `ALIVE` already depends on it answering.
    let Some(url) = ready_url(service) else {
        return Ok(());
    };
    let deadline = std::time::Instant::now() + budget;
    // It ASKS before it rests, so a service that is ready at once costs nothing:
    // Prometheus answered on the very first probe, measured.
    let last = loop {
        let now = ready_of(ask(&url));
        if now == Ready::Yes {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            break now;
        }
        rest();
    };
    Err(Error::Invalid(format!(
        "'{}' did not become ready within {}s — last answer from {url}: {}",
        service.container,
        budget.as_secs(),
        match &last {
            Ready::Yes => "ready".to_string(),
            Ready::NotYet(code) => format!("HTTP {code}, still starting"),
            Ready::NoAnswer(e) => format!("nothing answered ({e})"),
        },
    )))
}

/// Where the readiness question goes: the LOOPBACK port the service publishes,
/// which is the only address the CLI can reach in rootless — the bridge lives
/// in a user namespace the host cannot route into.
fn ready_url(service: &StackService) -> Option<String> {
    service
        .ready_path
        .map(|path| format!("http://127.0.0.1:{}{path}", service.port))
}

fn wait_until_ready(service: &StackService, budget: std::time::Duration) -> Result<()> {
    wait_until_ready_with(
        service,
        budget,
        &|url| probe_ready(url, std::time::Duration::from_secs(3)),
        &|| std::thread::sleep(READY_INTERVAL),
    )
}

/// Everything `run` is told about one service of the stack.
///
/// PURE, and separated for one measured reason: with the `RunOpts` built inline,
/// DELETING the line that passes the service's environment left every test
/// green. The anonymous access the owner asked for was then a table entry that
/// reached nothing, and the only way to notice was to start Grafana and meet a
/// login form. A field nobody can assert on is a field that silently stops being
/// passed.
fn service_run_opts(
    s: &StackService,
    configs: &[(&str, std::path::PathBuf, &str)],
    data: &std::path::Path,
) -> super::container::RunOpts {
    super::container::RunOpts {
        detach: true,
        name: Some(s.container.to_string()),
        net: STACK_NETWORK.to_string(),
        // The same measured reason the collector runs as uid 0 inside the
        // rootless user namespace: the data directory belongs to the user who
        // owns the engine's root, and these images run as a non-root uid that
        // cannot write into it.
        user: s.user.map(str::to_string),
        volumes: configs
            .iter()
            .map(|(rel, path, _)| format!("{}:{}/{rel}", path.display(), s.config_mount))
            .chain(std::iter::once(format!(
                "{}:{}",
                data.display(),
                s.data_mount
            )))
            .collect(),
        // On the LOOPBACK, like the collector's own two ports: rootless, the
        // bridge lives in a user namespace the host cannot route into, so this is
        // the only way the operator — or a Grafana on the host — reaches these at
        // all. The readiness probe asks through this very port, which means a
        // stack that comes up `ok` is a stack the host can actually see.
        // Only the ports the host has business reaching: the one readiness is
        // asked on, or the one a destination receives from the host. Mongo gets
        // neither, and Graylog's OTLP port gets none — publishing it took the
        // collector's own 4317 and killed the collector without a log.
        ports: std::iter::once(s.port)
            .filter(|_| s.ready_path.is_some() || s.destination.is_some())
            .chain(s.extra_ports.iter().copied())
            .map(|port| format!("127.0.0.1:{port}:{port}"))
            .collect(),
        image: s.image.to_string(),
        command: s.command.iter().map(|a| a.to_string()).collect(),
        env: s.env.iter().map(|e| e.to_string()).collect(),
        restart: "always".to_string(),
        labels: vec![
            format!("{STACK_OWNER_LABEL}={STACK_NETWORK}"),
            // So the stack is collectable as a stack: this is the label
            // `from.stack` matches on, and it is what makes the default source
            // resolve to these containers.
            format!("{}={STACK_NETWORK}", super::reconcile::STACK_LABEL),
        ],
        quiet: true,
        ..Default::default()
    }
}

/// `telemetry stack up` — the destinations, then the collector on them.
///
/// The order is the point, again. The destinations come up and are WATCHED
/// until they answer before the document is written, so a `probe` that follows
/// is asking a destination that exists. The reverse order would hand the
/// collector a document whose endpoints resolve to nothing and report `ok`,
/// which is the defect #1637 corrected one layer down.
fn cmd_stack_up(
    from: Option<&str>,
    engine: bool,
    name: Option<&str>,
    with: &[String],
) -> Result<()> {
    // The opt-in, resolved FIRST: an unknown name is a refusal, and it is worth
    // more before a network exists than after three containers are running.
    let services = stack_services(with).map_err(Error::Invalid)?;
    // And the host prerequisite with it: OpenSearch refuses to start with a low
    // `vm.max_map_count`, and it is a sysctl only the operator can raise. Worth
    // saying before 2.5 GiB of images is pulled.
    if services.iter().any(|s| s.container == "opensearch") {
        max_map_count_ok(&host_max_map_count).map_err(Error::Invalid)?;
    }
    // EVERYTHING THAT CAN REFUSE COMES FIRST — the rule #1623 wrote into `up`.
    // A name this command cannot have is a refusal, and it is worth more before
    // a network exists than after two containers are running.
    for s in &services {
        stack_name_is_free(s.container, &container_stack_owner).map_err(Error::Invalid)?;
    }
    // The document the collector will be given, VALIDATED against the same
    // `send_spec` a hand-typed `telemetry send` goes through. If the stack's own
    // destinations would earn a refusal, it is earned here, before anything runs.
    //
    // The default source is the stack ITSELF: on a node that had nothing there
    // is no other workload to collect, and a telemetry environment that does not
    // watch itself is a strange thing to ship. Loki's own lines go to Loki.
    let source = from.unwrap_or(STACK_NETWORK);
    let document = name.unwrap_or(STACK_DOCUMENT);
    let to = stack_destinations(&services);
    let (document, spec) = send_spec(Some(source), engine, &to, Some(document))?;

    let (images, store) = super::util::open_stores()?;
    let net_store = delonix_sdn::NetworkStore::open(super::util::state_root())?;
    if net_store.get(STACK_NETWORK).is_err() {
        super::network::create_network(
            &net_store,
            STACK_NETWORK,
            "bridge",
            None,
            None,
            "",
            None,
            Vec::new(),
            None,
            None,
        )?;
        println!("created network '{STACK_NETWORK}'");
    }

    for s in &services {
        let dir = stack_dir().join(s.container);
        let data = dir.join("data");
        std::fs::create_dir_all(&data).map_err(|e| Error::Runtime {
            context: "telemetry stack dir",
            message: e.to_string(),
        })?;
        // A service that does NOT run as root writes through the user namespace
        // as a subuid, which owns nothing here. Measured: without this,
        // OpenSearch starts and cannot write a byte. World-writable is the right
        // mode and not a shortcut — the directory lives under the engine's own
        // state root, and the alternative, chowning to a subuid this process
        // would have to compute, is a map the engine already owns.
        if s.user.is_none() {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o777)).map_err(
                |e| Error::Runtime {
                    context: "telemetry stack data dir",
                    message: e.to_string(),
                },
            )?;
        }
        // A path per configuration file. These may be PATHS (Grafana reads
        // provisioning from `<dir>/datasources/*.yaml`), so each parent has to
        // exist too. Measured: without this the atomic write fails on a
        // directory nobody created.
        let configs: Vec<(&str, std::path::PathBuf, &str)> = s
            .config
            .iter()
            .map(|(rel, body)| (*rel, dir.join(rel), *body))
            .collect();
        for (_, path, _) in &configs {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| Error::Runtime {
                    context: "telemetry stack config dir",
                    message: e.to_string(),
                })?;
            }
        }

        // Read BEFORE writing: the comparison is what makes `up` idempotent, and
        // writing first would erase the very difference it has to see.
        let on_disk: Vec<Option<String>> = configs
            .iter()
            .map(|(_, path, _)| std::fs::read_to_string(path).ok())
            .collect();
        let on_disk: Vec<Option<&str>> = on_disk.iter().map(|c| c.as_deref()).collect();
        let existing = super::util::find(&store, s.container).ok();
        let present = existing
            .as_ref()
            .map(|c| (c.image.clone(), format!("{:?}", c.status)));
        if can_keep_service(
            s,
            &on_disk,
            present.as_ref().map(|(i, st)| (i.as_str(), st.as_str())),
        ) {
            println!(
                "'{}' is already serving this configuration on 127.0.0.1:{}",
                s.container, s.port
            );
            continue;
        }
        // The PATH is in the message. Measured on 2026-12-19, with a stale
        // binary that lacked the `create_dir_all` above: `stack up` died with
        // «I/O error: No such file or directory (os error 2)» and named neither
        // the file nor the service, after two destinations were already running.
        // An error that leaves the operator guessing which of three services it
        // came from is barely better than no error.
        for (_, path, body) in &configs {
            delonix_state::write_atomic(path, body.as_bytes()).map_err(|e| {
                Error::Invalid(format!(
                    "'{}': could not write its configuration to {}: {e}",
                    s.container,
                    path.display()
                ))
            })?;
        }

        if let Some(existing) = &existing {
            super::container::cmd_rm(&images, &store, &existing.id, true)?;
        }
        super::container::cmd_run(&images, &store, service_run_opts(s, &configs, &data))?;
        print!("starting '{}' … ", s.container);
        use std::io::Write as _;
        let _ = std::io::stdout().flush();
        wait_until_ready(s, std::time::Duration::from_secs(s.ready_budget_s))?;
        match s.ready_path {
            Some(_) => println!("ready on 127.0.0.1:{}", s.port),
            // Said plainly rather than claiming a readiness nobody asked for.
            None => println!("started (no endpoint of its own to ask)"),
        }
    }

    // The input comes AFTER Graylog answers and BEFORE the document is written,
    // because a document naming `graylog:4317` with no input behind it is the
    // silent success this ADR exists to remove: measured, the published port
    // accepts a TCP connection with zero inputs created, so nothing downstream
    // would notice.
    if let Some(graylog) = services.iter().find(|s| s.container == "graylog") {
        ensure_graylog_input(graylog.port)?;
    }

    for line in services.iter().copied().filter_map(stack_open_line) {
        println!("{line}");
    }

    let doc = send_document(&document, spec)?;
    let yaml = send_yaml(&doc)?;
    let dir = documents_dir();
    std::fs::create_dir_all(&dir).map_err(|e| Error::Runtime {
        context: "telemetry documents dir",
        message: e.to_string(),
    })?;
    let path = dir.join(format!("{document}.yaml"));
    std::fs::write(&path, &yaml).map_err(|e| Error::Runtime {
        context: "telemetry document",
        message: e.to_string(),
    })?;
    println!(
        "{}",
        super::po::tf("wrote {path}", &[("path", &path.display().to_string())])
    );
    cmd_up(&path, Some(&document))
}

/// `telemetry stack down` — stop the destinations. The data stays.
///
/// Symmetrical with `telemetry down`, which leaves the rendered configuration on
/// disk: what was collected is the reason the stack existed, and a `down` that
/// threw it away would make the command unusable for the thing it is for.
fn cmd_stack_down(collector: bool) -> Result<()> {
    let (images, store) = super::util::open_stores()?;
    let mut removed = 0usize;
    if collector {
        cmd_down()?;
    }
    // Over `all_stack_services`, and NOT over what a flag named: a `down` that
    // only looked at its own command line would leave 2.5 GiB of Graylog running
    // and print `ok`. Ownership is decided by the label below, not by a flag.
    for s in all_stack_services() {
        if let Ok(existing) = super::util::find(&store, s.container) {
            let ours =
                existing.labels.get(STACK_OWNER_LABEL).map(String::as_str) == Some(STACK_NETWORK);
            if !ours {
                println!(
                    "skipped '{}' — it exists but is not part of the telemetry stack",
                    s.container
                );
                continue;
            }
            super::container::cmd_rm(&images, &store, &existing.id, true)?;
            removed += 1;
            println!("removed '{}'", s.container);
        }
    }
    let net_store = delonix_sdn::NetworkStore::open(super::util::state_root())?;
    if net_store.get(STACK_NETWORK).is_ok() {
        // Best effort, and deliberately not forced: the network refuses to go
        // while anything is still attached, and that refusal is information —
        // something the operator started is on it.
        match super::network::cmd_rm(&net_store, STACK_NETWORK) {
            Ok(()) => println!("removed network '{STACK_NETWORK}'"),
            Err(e) => println!("network '{STACK_NETWORK}' kept: {e}"),
        }
    }
    println!(
        // SERVICES, not destinations: Grafana is one of them and stores nothing
        // of its own. The word was right while the stack was only Loki and
        // Prometheus, and became a small lie the moment a reader joined them.
        "ok — {removed} service(s) stopped; what they stored stays in {}",
        stack_dir().display()
    );
    Ok(())
}

/// The title of the input `--with graylog` creates. Looked up by it, so a second
/// `up` adds nothing.
const GRAYLOG_INPUT_TITLE: &str = "delonix-otlp";
const GRAYLOG_INPUT_TYPE: &str = "org.graylog.inputs.otel.OTelGrpcInput";

/// The configuration the input is created with.
///
/// FOUR fields, and the fourth is the measurement. `GET /api/system/inputs/types/…`
/// declares three of them mandatory (`bind_address`, `port`,
/// `max_inbound_msg_size`) and declares `insecure` OPTIONAL with a default of
/// `true` — and a `POST` carrying only the three mandatory ones is REFUSED, with
/// `HTTP 400 Missing or invalid input configuration.`, the same opaque message a
/// missing mandatory field earns. Measured by bisection on 2026-12-19 against
/// the pinned `graylog:7.2`: three fields 400, three plus `insecure` 201, three
/// plus the empty `tls_*` and no `insecure` 400 again. The message names no
/// field, so this is not discoverable by reading the error.
fn graylog_input_body() -> serde_json::Value {
    serde_json::json!({
        "title": GRAYLOG_INPUT_TITLE,
        "type": GRAYLOG_INPUT_TYPE,
        "global": true,
        "configuration": {
            "bind_address": "0.0.0.0",
            "port": GRAYLOG_OTLP_PORT,
            "max_inbound_msg_size": 4_194_304,
            "insecure": true,
        },
    })
}

/// Whether the list Graylog returned already holds our input.
///
/// PURE, with the answer passed in, for the reason #1637 and F5a both wrote
/// down: a function that fetches its own answer is a function whose test
/// measures the machine it runs on.
fn graylog_input_present(inputs: &serde_json::Value) -> bool {
    inputs
        .get("inputs")
        .and_then(|v| v.as_array())
        .is_some_and(|a| {
            a.iter()
                .any(|i| i.get("title").and_then(|t| t.as_str()) == Some(GRAYLOG_INPUT_TITLE))
        })
}

/// Create the OTLP input, unless it is already there.
///
/// Graylog receives nothing until an input exists: the destination of D4 is a
/// port, and the port is opened by an input, not by the server. Measured, with
/// zero inputs created, a TCP connection to the published 4317 is ACCEPTED —
/// podman publishes the port whether or not anything listens behind it — so
/// «the port answers» is not evidence the input exists. The evidence is
/// `/api/system/inputstates` reporting `RUNNING`, which is what `probe` then
/// depends on.
fn ensure_graylog_input(api_port: u16) -> Result<()> {
    let base = format!("http://127.0.0.1:{api_port}/api/system/inputs");
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| Error::Invalid(e.to_string()))?;
    let get = client
        .get(&base)
        .basic_auth("admin", Some("admin"))
        // Graylog refuses any state-changing request without it, and sends the
        // same header back as a CSRF measure; it costs nothing on the GET and
        // keeps both calls identical.
        .header("X-Requested-By", "delonix")
        .send()
        .map_err(|e| Error::Invalid(format!("graylog inputs: {e}")))?;
    let listed: serde_json::Value = get
        .json()
        .map_err(|e| Error::Invalid(format!("graylog inputs: {e}")))?;
    if graylog_input_present(&listed) {
        println!(
            "graylog input '{GRAYLOG_INPUT_TITLE}' is already listening on {GRAYLOG_OTLP_PORT}"
        );
        return Ok(());
    }
    let created = client
        .post(&base)
        .basic_auth("admin", Some("admin"))
        .header("X-Requested-By", "delonix")
        .json(&graylog_input_body())
        .send()
        .map_err(|e| Error::Invalid(format!("graylog input: {e}")))?;
    let status = created.status();
    if !status.is_success() {
        let body = created.text().unwrap_or_default();
        return Err(Error::Invalid(format!(
            "graylog refused the OTLP input (HTTP {}): {}",
            status.as_u16(),
            body.trim()
        )));
    }
    println!("created graylog input '{GRAYLOG_INPUT_TITLE}' on {GRAYLOG_OTLP_PORT}");
    Ok(())
}

/// What a service with no endpoint of its own reports, kept in one place
/// because the row text of `status` is matched on it.
const NOTHING_TO_ASK: &str = "nothing to ask";

/// One line of `telemetry stack status`.
#[derive(Debug, serde::Serialize)]
struct StackState {
    service: String,
    image: String,
    state: String,
    ready: String,
}

/// The verdict for one service, separated from the asking so both halves are
/// measurable: what the store says, and what the service itself says.
fn stack_state_of(service: &StackService, present: Option<&str>, ready: &Ready) -> StackState {
    StackState {
        service: service.container.to_string(),
        image: service.image.to_string(),
        state: present.unwrap_or("absent").to_string(),
        ready: match (present, ready) {
            (None, _) => "—".to_string(),
            (Some(_), Ready::Yes) => "ready".to_string(),
            (Some(_), Ready::NotYet(code)) => format!("starting (HTTP {code})"),
            // Told apart from «not answering», which was the third defect the
            // live run found: a service with no probe used to print `ready`,
            // and `opensearch Failed(1) ready` is a line that lies.
            (Some(_), Ready::NoAnswer(e)) if e == NOTHING_TO_ASK => "not asked".to_string(),
            (Some(_), Ready::NoAnswer(_)) => "not answering".to_string(),
        },
    }
}

fn cmd_stack_status(output: Option<&str>) -> Result<()> {
    let (_images, store) = super::util::open_stores_read()?;
    let listed = store.list().unwrap_or_default();
    let mut rows = Vec::new();
    // Over `all_stack_services`, not the base table: a `status` that only knew
    // the default stack would report nothing about 2.5 GiB of Graylog.
    for s in all_stack_services() {
        let present = listed
            .iter()
            .find(|c| c.name == s.container)
            .map(|c| format!("{:?}", c.status));
        let ready = match (present.is_some(), ready_url(s)) {
            (true, Some(url)) => ready_of(probe_ready(&url, std::time::Duration::from_secs(3))),
            // Running, and nothing to ask: Mongo. Said as itself and not as
            // `ready`, which is the lie the live run printed.
            (true, None) => Ready::NoAnswer(NOTHING_TO_ASK.to_string()),
            (false, _) => Ready::NoAnswer("absent".to_string()),
        };
        rows.push(stack_state_of(s, present.as_deref(), &ready));
    }
    if matches!(output, Some("json")) {
        println!(
            "{}",
            serde_json::to_string_pretty(&rows).map_err(|e| Error::Invalid(e.to_string()))?
        );
        return Ok(());
    }
    for r in &rows {
        println!("{:<12} {:<10} {}", r.service, r.state, r.ready);
    }
    Ok(())
}

fn cmd_config(file: &std::path::Path, want: Option<&str>) -> Result<()> {
    let docs = super::manifest::load(file)?;
    let mine: Vec<&super::manifest::ManifestDoc> = super::manifest::of_kind(&docs, k::TELEMETRY)
        .into_iter()
        .filter(|d| want.is_none_or(|w| d.metadata.name == w))
        .collect();
    if mine.is_empty() {
        // Naming the file and the Kind, because the likeliest cause is a
        // manifest that holds other Kinds and the next likeliest is a typo in
        // `--name`; «nothing to do» would not separate them.
        return Err(Error::Invalid(super::po::tf(
            "{file}: no kind: Telemetry document{named}",
            &[
                ("file", &file.display().to_string()),
                (
                    "named",
                    &want.map(|w| format!(" named '{w}'")).unwrap_or_default(),
                ),
            ],
        )));
    }
    for (i, doc) in mine.iter().enumerate() {
        if i > 0 {
            println!("---");
        }
        let spec = super::manifest::spec_of::<TelemetrySpec>(doc)?;
        let containers = collected_containers(&spec)?;
        print!("{}", render(&doc.metadata.name, &spec, &containers)?);
    }
    Ok(())
}

/// The containers whose stdout/stderr this document collects, read from the
/// container store.
///
/// `from.stack` resolves through the `delonix.io/stack` label the reconciler
/// writes, so what is collected is what `stack apply` actually created and not
/// what the manifest hoped for. `from.workloads` is a label selector: a
/// container matches when it carries EVERY pair of it, the same rule the rest
/// of the engine applies to a selector.
fn collected_containers(spec: &TelemetrySpec) -> Result<Vec<CollectedContainer>> {
    let wanted_stack = spec.from.stack.as_deref();
    let selector = spec.from.workloads.clone().unwrap_or_default();
    if wanted_stack.is_none() && selector.is_empty() {
        return Ok(Vec::new());
    }
    let (_images, store) = super::util::open_stores_read()?;
    let root = super::util::state_root();
    let mut out = Vec::new();
    for c in store.list().unwrap_or_default() {
        let by_stack = wanted_stack.is_some_and(|s| {
            c.labels
                .get(super::reconcile::STACK_LABEL)
                .map(String::as_str)
                == Some(s)
        });
        let by_labels = !selector.is_empty()
            && selector
                .iter()
                .all(|(k, v)| c.labels.get(k).map(String::as_str) == Some(v.as_str()));
        if !by_stack && !by_labels {
            continue;
        }
        // The record carries the path when the log was placed by hand
        // (`--log-file`); otherwise it is the shim's default, the same file
        // `container logs` reads.
        let log_path = c.log_path.clone().unwrap_or_else(|| {
            root.join("containers")
                .join(&c.id)
                .join("log")
                .display()
                .to_string()
        });
        let mut networks: Vec<String> = c.network.clone().into_iter().collect();
        networks.extend(c.extra_networks.iter().map(|n| n.network.clone()));
        out.push(CollectedContainer {
            name: c.name.clone(),
            image: c.image.clone(),
            log_path,
            cri: c.log_cri,
            networks,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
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

    /// The helper the `send` tests read: flags in, document YAML out, with the
    /// same validation the command runs before it writes anything.
    fn sent(from: Option<&str>, engine: bool, to: &[&str], name: Option<&str>) -> Result<String> {
        // `send_spec`, the one `cmd_send` calls — NOT a reconstruction of it.
        // The first version of this helper rebuilt the whole path, and a mutant
        // that deleted `validate_spec` from the command survived every refusal
        // test below.
        let owned: Vec<String> = to.iter().map(|t| (*t).to_string()).collect();
        let (document, spec) = send_spec(from, engine, &owned, name)?;
        send_yaml(&send_document(&document, spec)?)
    }

    fn sent_err(from: Option<&str>, engine: bool, to: &[&str], name: Option<&str>) -> String {
        sent(from, engine, to, name)
            .expect_err("expected a refusal")
            .to_string()
    }

    /// The ADR draws the one-liner AND the document it means. If the command
    /// emitted anything else, the shortcut would be a second dialect of the same
    /// Kind — and the whole point of D1 is that there is one.
    #[test]
    fn the_adr_one_liner_becomes_the_document_the_adr_draws() {
        let out = sent(
            Some("gdg-arvore"),
            false,
            &["loki=http://loki:3100", "prometheus=http://prometheus:9090"],
            None,
        )
        .expect("the ADR's own example is accepted");
        assert_eq!(
            out,
            "apiVersion: core.delonix.io/v1beta1\n\
             kind: Telemetry\n\
             metadata:\n  name: gdg-arvore\n\
             spec:\n  from:\n    stack: gdg-arvore\n  to:\n\
             \x20 - loki: http://loki:3100\n  - prometheus: http://prometheus:9090\n",
            "the document a one-liner writes is the document the ADR draws"
        );
    }

    /// What `send` writes has to be readable by the thing that consumes it. A
    /// round trip through the real deserializer is the only check that means
    /// anything here: a hand-written assertion on the text would pass happily on
    /// a document `telemetry up` cannot parse.
    #[test]
    fn what_send_writes_parses_back_as_the_same_document() {
        let out = sent(Some("shop"), true, &["loki=http://loki:3100"], None).expect("accepted");
        let doc: crate::cmd::manifest::ManifestDoc =
            serde_yaml::from_str(&out).expect("what send writes is a manifest document");
        assert_eq!(doc.kind, k::TELEMETRY);
        assert_eq!(doc.metadata.name, "shop");
        let back: TelemetrySpec =
            serde_yaml::from_value(doc.spec).expect("the spec parses as a TelemetrySpec");
        assert_eq!(back.from.stack.as_deref(), Some("shop"));
        assert!(back.from.engine, "`--engine` survives the round trip");
        assert_eq!(back.to.len(), 1);
        validate_spec("shop", &back).expect("and the renderer accepts it with no edit");
    }

    /// `engine: false` is what "no `--engine`" serializes to, and a document is
    /// read by a person: printing a flag nobody set invites them to wonder what
    /// else got turned off. `true` has to survive, or the pruning would be
    /// eating the answer instead of the noise.
    #[test]
    fn the_document_never_carries_a_flag_nobody_set() {
        let without = sent(Some("shop"), false, &["loki=http://l:3100"], None).expect("accepted");
        assert!(
            !without.contains("engine"),
            "no --engine must leave no engine line:\n{without}"
        );
        let with = sent(Some("shop"), true, &["loki=http://l:3100"], None).expect("accepted");
        assert!(
            with.contains("engine: true"),
            "--engine has to be in the document it writes:\n{with}"
        );
    }

    /// Split on the FIRST `=`: an endpoint carries `=` in a query string, and an
    /// endpoint that arrives truncated reaches a destination nobody named.
    #[test]
    fn an_endpoint_keeps_what_follows_a_second_equals() {
        let out = sent(
            Some("shop"),
            false,
            &["otlp=https://vendor.example.com:4317/?tenant=a=b"],
            None,
        )
        .expect("accepted");
        assert!(
            out.contains("otlp: https://vendor.example.com:4317/?tenant=a=b"),
            "the query string survives whole:\n{out}"
        );
    }

    /// The name is `metadata.name` AND a filename. A name that climbs out of the
    /// directory would write the document somewhere the command never promised,
    /// and `telemetry status` would then name a path outside the engine's state.
    #[test]
    fn a_name_that_would_escape_the_directory_is_refused() {
        for bad in ["../fora", "a/b", "GRANDE", "-x", "x-", "", "a b"] {
            let why = sent_err(Some("shop"), false, &["loki=http://l:3100"], Some(bad));
            assert!(
                why.contains("is not a document name"),
                "'{bad}' has to be refused as a name, got: {why}"
            );
        }
        // And the one that cannot be refused by the name rule, because it is
        // not the name that is wrong: 64 characters is one past the label.
        let long = "a".repeat(64);
        assert!(
            sent_err(Some("shop"), false, &["loki=http://l:3100"], Some(&long))
                .contains("is not a document name")
        );
        assert!(
            sent(
                Some("shop"),
                false,
                &["loki=http://l:3100"],
                Some(&"a".repeat(63))
            )
            .is_ok(),
            "63 is the label's limit, not 62"
        );
    }

    /// Each `--to` mistake names ITSELF and the nine kinds. A refusal that said
    /// only "invalid" would send the person to the documentation for a typo.
    #[test]
    fn every_to_that_is_not_kind_equals_endpoint_says_which_part_is_missing() {
        let cases = [
            ("loki", "expected <kind>=<endpoint>"),
            ("=http://l:3100", "no destination kind before the '='"),
            ("loki=", "no endpoint after the '='"),
        ];
        for (arg, expected) in cases {
            let why = sent_err(Some("shop"), false, &[arg], None);
            assert!(
                why.contains(expected),
                "--to '{arg}' should say «{expected}», said: {why}"
            );
            assert!(
                why.contains(arg),
                "--to '{arg}' should quote what was typed, said: {why}"
            );
        }
        // The two that quote the kinds do; the third has a kind already.
        for arg in ["loki", "=http://l:3100"] {
            assert!(
                sent_err(Some("shop"), false, &[arg], None).contains("prometheus|loki|graylog"),
                "--to '{arg}' should list the destinations this engine reaches"
            );
        }
    }

    /// An unknown kind is refused ONCE, by `validate_spec`, with the list — the
    /// same refusal the document form earns. Two refusals for one mistake drift
    /// apart; this test is what keeps the second one from being added back.
    #[test]
    fn an_unknown_destination_kind_is_refused_by_the_document_rule_not_by_the_flag() {
        let why = sent_err(Some("shop"), false, &["nada=http://l:3100"], None);
        assert!(
            why.contains("is not a destination this engine reaches"),
            "the document's own refusal is the one that fires: {why}"
        );
        assert!(
            !why.contains("expected <kind>=<endpoint>"),
            "the flag parser must not refuse a well-formed pair: {why}"
        );
    }

    /// The default name is the stack, because that is what `status` will show
    /// to whoever asks what is being watched. `default` would answer nothing.
    #[test]
    fn the_default_name_says_what_is_being_collected() {
        assert_eq!(
            send_document_name(None, Some("shop"), false).expect("a stack names itself"),
            "shop"
        );
        assert_eq!(
            send_document_name(None, None, true).expect("the engine names itself"),
            "engine"
        );
        assert_eq!(
            send_document_name(Some("chosen"), Some("shop"), false).expect("an explicit name wins"),
            "chosen"
        );
        let why = send_document_name(None, None, false)
            .expect_err("neither a source nor the engine is nothing to collect")
            .to_string();
        assert!(why.contains("--from or --engine"), "{why}");
    }

    #[test]
    fn the_document_of_the_adr_is_accepted_and_resolves_its_defaults() {
        let got = validate_spec(
            "obs",
            &spec(
                "from:\n  stack: gdg-arvore\nto:\n  - prometheus: http://prometheus:9090\n  - loki: http://loki:3100\n  - graylog: graylog:4317\n  - otlp: https://otlp.example.com:4317\n",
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
            &spec("from:\n  engine: true\nto:\n  - otlp: https://o.example.com:4317\n    signals: [traces, logs, metrics]\n"),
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

    /// The renderer under test is given a TCP API, so `engine: true` renders
    /// the engine's scrape instead of refusing it.
    const API_TCP: &str = "tcp://127.0.0.1:9797";

    fn rendered(yaml: &str) -> serde_yaml::Value {
        rendered_with_containers(yaml, &[])
    }

    fn rendered_with_containers(
        yaml: &str,
        containers: &[CollectedContainer],
    ) -> serde_yaml::Value {
        let out =
            render_with("obs", &spec(yaml), API_TCP, containers).expect("the fixture renders");
        serde_yaml::from_str(&out).expect("the output is YAML")
    }

    fn rendered_text(yaml: &str, containers: &[CollectedContainer]) -> String {
        render_with("obs", &spec(yaml), API_TCP, containers).expect("the fixture renders")
    }

    fn container(name: &str, cri: bool) -> CollectedContainer {
        CollectedContainer {
            name: name.to_string(),
            image: "docker.io/library/busybox:latest".to_string(),
            log_path: format!("/root/containers/{name}-id/log"),
            cri,
            networks: vec!["probe_default".to_string()],
        }
    }

    fn render_refusal(yaml: &str) -> String {
        render_with("obs", &spec(yaml), API_TCP, &[])
            .expect_err("expected a refusal")
            .to_string()
    }

    const ADR_DOC: &str = "from:\n  stack: gdg-arvore\n  engine: true\nto:\n  - prometheus: http://prometheus:9090\n  - loki: http://loki:3100\n  - graylog: graylog:4317\n    secretRef:\n      name: graylog-otlp\n      key: bearerToken\n  - otlp: https://otlp.example.com:4317\n    signals: [logs, metrics, traces]\n";

    #[test]
    fn the_endpoint_carries_each_measured_suffix() {
        let got = rendered(ADR_DOC);
        let ex = &got["exporters"];
        assert_eq!(
            ex["prometheus_remote_write/prometheus"]["endpoint"]
                .as_str()
                .expect("an endpoint"),
            "http://prometheus:9090/api/v1/write",
            "`prometheus_remote_write` appends nothing: measured, it posted to the path it was given",
        );
        assert_eq!(
            ex["otlp_http/loki"]["endpoint"]
                .as_str()
                .expect("an endpoint"),
            "http://loki:3100/otlp",
            "`otlp_http` appends `/v1/logs` itself, so Loki's endpoint stops at `/otlp`",
        );
        assert_eq!(
            ex["otlp_grpc/graylog"]["endpoint"]
                .as_str()
                .expect("an endpoint"),
            "graylog:4317",
            "gRPC has no path at all",
        );
    }

    #[test]
    fn two_destinations_of_one_exporter_type_do_not_collide() {
        let got = rendered(ADR_DOC);
        let names: Vec<&str> = got["exporters"]
            .as_mapping()
            .expect("a mapping")
            .keys()
            .map(|k| k.as_str().expect("a name"))
            .collect();
        assert!(
            names.contains(&"otlp_grpc/graylog") && names.contains(&"otlp_grpc/otlp"),
            "graylog and otlp are both `otlp_grpc`: an unnamed second instance would overwrite the first in silence, got {names:?}",
        );
    }

    #[test]
    fn only_a_plaintext_endpoint_is_marked_insecure() {
        let got = rendered(ADR_DOC);
        let ex = &got["exporters"];
        assert_eq!(
            ex["otlp_grpc/graylog"]["tls"]["insecure"].as_bool(),
            Some(true),
            "a bare `host:port` is not TLS, and the exporter would otherwise try TLS at the first export, not at startup",
        );
        assert!(
            ex["otlp_grpc/otlp"]["tls"].is_null(),
            "an `https://` endpoint keeps the collector's own default: {:?}",
            ex["otlp_grpc/otlp"],
        );
    }

    #[test]
    fn the_credential_is_referenced_by_a_variable_of_its_own() {
        let got = rendered(ADR_DOC);
        let ex = &got["exporters"];
        assert_eq!(
            ex["otlp_grpc/graylog"]["headers"]["Authorization"]
                .as_str()
                .expect("a header"),
            "Bearer ${env:DELONIX_TELEMETRY_GRAYLOG_TOKEN}",
            "the token is never written into the file: the variable is per destination so two never share one by accident",
        );
        assert!(
            ex["otlp_grpc/otlp"]["headers"].is_null(),
            "a destination without a secretRef gets no header",
        );
    }

    #[test]
    fn each_signal_gets_the_destinations_that_take_it() {
        let got = rendered(ADR_DOC);
        let takers = |signal: &str| -> Vec<String> {
            got["service"]["pipelines"][signal]["exporters"]
                .as_sequence()
                .expect("a list")
                .iter()
                .map(|v| v.as_str().expect("a name").to_string())
                .collect()
        };
        assert_eq!(
            takers("metrics"),
            vec!["prometheus_remote_write/prometheus", "otlp_grpc/otlp"],
            "Loki and Graylog are logs-only, so they are absent from metrics",
        );
        assert_eq!(
            takers("logs"),
            vec!["otlp_http/loki", "otlp_grpc/graylog", "otlp_grpc/otlp"],
            "and Prometheus is absent from logs",
        );
        assert_eq!(takers("traces"), vec!["otlp_grpc/otlp"]);
        assert_eq!(
            got["service"]["pipelines"]["metrics"]["receivers"]
                .as_sequence()
                .expect("a list")
                .len(),
            2,
            "`engine: true` adds the engine's own scrape, and only to metrics",
        );
    }

    #[test]
    fn a_syslog_destination_carries_the_body_or_it_arrives_empty() {
        // Measured 2026-12-18 against a Graylog Syslog TCP input: without the
        // transform the POST answers HTTP 200, the exporter logs no error, the
        // destination STORES a record — and its content is `message: "- -"`,
        // `source: "-"`. So a rendered config that reaches a destination
        // through `syslog` and has no transform in front of it is a config that
        // loses every message in silence.
        let got = rendered("from:\n  stack: s\nto:\n  - syslog: s.example.com\n");
        let pipelines = got["service"]["pipelines"].as_mapping().expect("a mapping");
        let names: Vec<&str> = pipelines
            .keys()
            .map(|k| k.as_str().expect("a name"))
            .collect();
        assert_eq!(
            names,
            vec![SYSLOG_PIPELINE],
            "a destination reached through `syslog` belongs to its own logs pipeline",
        );
        let procs = got["service"]["pipelines"][SYSLOG_PIPELINE]["processors"]
            .as_sequence()
            .expect("a sequence")
            .iter()
            .map(|p| p.as_str().expect("a name"))
            .collect::<Vec<_>>();
        assert!(
            procs.contains(&SYSLOG_TRANSFORM),
            "without {SYSLOG_TRANSFORM} the destination stores `- -`: {procs:?}",
        );
        let statements = got["processors"][SYSLOG_TRANSFORM]["log_statements"][0]["statements"]
            .as_sequence()
            .expect("the transform is declared")
            .iter()
            .map(|s| s.as_str().expect("a statement").to_string())
            .collect::<Vec<_>>();
        assert!(
            statements
                .iter()
                .any(|s| s.contains("attributes[\"message\"]") && s.contains("body")),
            "the body has to reach `attributes[\"message\"]`, which is what the exporter reads: \
             {statements:?}",
        );
        assert!(
            statements
                .iter()
                .any(|s| s.contains("attributes[\"hostname\"]") && s.contains("service.name")),
            "without `hostname` the destination's `source` is `-`: {statements:?}",
        );
    }

    #[test]
    fn a_syslog_destination_does_not_change_the_others() {
        // The transform is for `syslog` alone: every other logs destination
        // takes the body as it is, and an `attributes["message"]` added for them
        // would duplicate the body into an attribute nobody asked for.
        let got = rendered(
            "from:\n  stack: s\nto:\n  - loki: http://loki:3100\n  - syslog: s.example.com\n",
        );
        let plain: Vec<&str> = got["service"]["pipelines"]["logs"]["exporters"]
            .as_sequence()
            .expect("the plain logs pipeline is still there")
            .iter()
            .map(|e| e.as_str().expect("a name"))
            .collect();
        assert_eq!(
            plain,
            vec!["otlp_http/loki"],
            "Loki keeps the plain pipeline, with no transform in front of it",
        );
        let procs: Vec<&str> = got["service"]["pipelines"]["logs"]["processors"]
            .as_sequence()
            .expect("a sequence")
            .iter()
            .map(|p| p.as_str().expect("a name"))
            .collect();
        assert_eq!(
            procs,
            vec!["batch"],
            "Loki gets no syslog transform: {procs:?}"
        );
        assert_eq!(
            got["service"]["pipelines"][SYSLOG_PIPELINE]["exporters"]
                .as_sequence()
                .expect("the syslog pipeline is there")
                .len(),
            1,
            "and the syslog destination is in its own",
        );
    }

    #[test]
    fn a_config_without_syslog_declares_no_transform() {
        // The processor is not declared when nothing uses it: an unused
        // processor in the map is noise the reader has to rule out.
        let got = rendered("from:\n  stack: s\nto:\n  - loki: http://loki:3100\n");
        let procs = got["processors"].as_mapping().expect("a mapping");
        assert_eq!(
            procs
                .keys()
                .map(|k| k.as_str().expect("a name"))
                .collect::<Vec<_>>(),
            vec!["batch"],
            "only `batch` belongs there when no destination needs the transform",
        );
    }

    #[test]
    fn a_signal_nobody_takes_gets_no_pipeline() {
        let got = rendered("from:\n  stack: s\nto:\n  - loki: http://loki:3100\n");
        let pipelines = got["service"]["pipelines"].as_mapping().expect("a mapping");
        assert_eq!(
            pipelines
                .keys()
                .map(|k| k.as_str().expect("a name"))
                .collect::<Vec<_>>(),
            vec!["logs"],
            "an empty pipeline is a collector that refuses to start",
        );
    }

    #[test]
    fn the_engine_scrape_is_refused_when_the_api_is_on_a_unix_socket() {
        let msg = render_with(
            "obs",
            &spec("from:\n  engine: true\nto:\n  - prometheus: http://p:9090\n"),
            "unix:///run/delonix-mgmt.sock",
            &[],
        )
        .expect_err("a unix socket cannot be scraped")
        .to_string();
        assert!(
            msg.contains("unix:///run/delonix-mgmt.sock") && msg.contains("--addr"),
            "the refusal names the address it read and the flag that changes it: {msg}",
        );
    }

    #[test]
    fn the_default_api_address_is_the_one_the_server_applies() {
        assert_eq!(
            api_addr(),
            std::env::var("DELONIX_API_ADDR")
                .unwrap_or_else(|_| "unix:///run/delonix-mgmt.sock".to_string()),
            "read in one place: a second default would disagree with `serve api` in silence",
        );
    }

    #[test]
    fn a_source_this_slice_does_not_reach_is_refused_by_name() {
        let msg = render_refusal("from:\n  cluster: k1\nto:\n  - loki: http://loki:3100\n");
        assert!(msg.contains("'k1'") && msg.contains("D3"), "{msg}");
        let msg = render_refusal("from:\n  vms: [vm1]\nto:\n  - loki: http://loki:3100\n");
        assert!(msg.contains("node_exporter"), "{msg}");
    }

    #[test]
    fn each_destination_gets_the_address_shape_its_exporter_accepts() {
        let got = rendered(
            "from:\n  stack: s\nto:\n  - kafka: kafka:9092\n  - opensearch: http://os:9200\n    secretRef:\n      name: os\n  - splunk: https://splunk:8088\n    secretRef:\n      name: hec\n",
        );
        let ex = &got["exporters"];
        assert_eq!(
            ex["kafka/kafka"]["brokers"]
                .as_sequence()
                .expect("a list of brokers")
                .len(),
            1,
            "`kafka` answered `has invalid keys: endpoint`: it takes `brokers`",
        );
        assert_eq!(
            ex["opensearch/opensearch"]["http"]["endpoint"]
                .as_str()
                .expect("a nested endpoint"),
            "http://os:9200",
            "`opensearch` answered `has invalid keys: endpoint`: it nests the HTTP client",
        );
        assert_eq!(
            ex["opensearch/opensearch"]["http"]["headers"]["Authorization"]
                .as_str()
                .expect("a nested header"),
            "Bearer ${env:DELONIX_TELEMETRY_OPENSEARCH_TOKEN}",
            "and its credential goes in the same block as its address",
        );
        assert_eq!(
            ex["splunk_hec/splunk"]["token"].as_str().expect("a token"),
            "${env:DELONIX_TELEMETRY_SPLUNK_TOKEN}",
            "`splunk_hec` carries no Authorization header: it refuses to start without `token`",
        );
    }

    #[test]
    fn a_grpc_destination_without_a_port_is_refused() {
        for endpoint in ["https://otlp.example.com", "otlp.example.com"] {
            let msg = refusal(&format!("from:\n  stack: s\nto:\n  - otlp: {endpoint}\n"));
            assert!(
                msg.contains("missing port in address"),
                "the collector refuses this address at startup, so the engine refuses it first: {msg}",
            );
        }
        validate_spec(
            "obs",
            &spec("from:\n  stack: s\nto:\n  - loki: https://loki.example.com\n"),
        )
        .expect("`otlp_http` has no such rule: a URL without a port still has one by its scheme");
    }

    #[test]
    fn a_credential_is_refused_where_it_would_be_dropped_and_required_where_it_is_needed() {
        for kind in ["kafka: kafka:9092", "syslog: s.example.com"] {
            let msg = refusal(&format!(
                "from:\n  stack: s\nto:\n  - {kind}\n    secretRef:\n      name: t\n"
            ));
            assert!(
                msg.contains("has invalid keys: headers"),
                "both answered that, so a secretRef there would be silently dropped: {msg}",
            );
        }
        let msg = refusal("from:\n  stack: s\nto:\n  - splunk: https://splunk:8088\n");
        assert!(
            msg.contains("requires a non-empty"),
            "`splunk_hec` will not start without one: {msg}",
        );
    }

    #[test]
    fn a_port_is_read_the_way_go_reads_it() {
        for yes in ["h:1", "http://h:80/p", "https://[::1]:4317", "[::1]:4317"] {
            assert!(has_explicit_port(yes), "{yes} carries a port");
        }
        for no in ["h", "http://h/p", "https://[::1]", "h:", "h:port"] {
            assert!(!has_explicit_port(no), "{no} carries no port");
        }
    }

    const LOG_DOC: &str = "from:\n  stack: probe\nto:\n  - loki: http://loki:3100\n";

    #[test]
    fn every_collected_container_gets_its_own_receiver_with_the_rotated_generation() {
        let got =
            rendered_with_containers(LOG_DOC, &[container("web", false), container("api", true)]);
        let r = &got["receivers"];
        for name in ["web", "api"] {
            let include = r[format!("file_log/{name}")]["include"]
                .as_sequence()
                .unwrap_or_else(|| panic!("file_log/{name} has no include"));
            let paths: Vec<&str> = include
                .iter()
                .map(|v| v.as_str().expect("a path"))
                .collect();
            assert_eq!(
                paths,
                vec![
                    format!("/root/containers/{name}-id/log").as_str(),
                    format!("/root/containers/{name}-id/log.1").as_str()
                ],
                "the shim rotates at 1 MiB and keeps one generation: measured, `include: [log]` alone delivered 7331 of the 18606 lines on disk",
            );
            assert_eq!(
                r[format!("file_log/{name}")]["start_at"].as_str(),
                Some("end"),
                "a restart must not re-ship the whole backlog",
            );
            assert_eq!(
                r[format!("file_log/{name}")]["include_file_path"].as_bool(),
                Some(true),
                "the container operator's internal recombine needs the source identifier, and said so",
            );
        }
    }

    #[test]
    fn only_a_cri_log_gets_the_container_operator() {
        let got =
            rendered_with_containers(LOG_DOC, &[container("web", false), container("api", true)]);
        let r = &got["receivers"];
        assert!(
            r["file_log/web"]["operators"].is_null(),
            "a bare log has nothing to parse: {:?}",
            r["file_log/web"],
        );
        let op = &r["file_log/api"]["operators"][0];
        assert_eq!(op["type"].as_str(), Some("container"));
        assert_eq!(
            op["format"].as_str(),
            Some("containerd"),
            "`cri` is not a value the operator takes — its formats are docker, containerd and crio",
        );
        assert_eq!(
            op["add_metadata_from_filepath"].as_bool(),
            Some(false),
            "that metadata is read from the kubelet's /var/log/pods path, which this is not",
        );
    }

    #[test]
    fn each_receiver_carries_the_container_the_image_and_the_stack() {
        let got = rendered_with_containers(LOG_DOC, &[container("web", false)]);
        let attrs = &got["receivers"]["file_log/web"]["attributes"];
        assert_eq!(attrs["delonix.container"].as_str(), Some("web"));
        assert_eq!(
            attrs["container.image.name"].as_str(),
            Some("docker.io/library/busybox:latest"),
        );
        assert_eq!(
            attrs["delonix.stack"].as_str(),
            Some("probe"),
            "the stack is what the person asked for by name, so it travels with the record",
        );
    }

    #[test]
    fn the_logs_pipeline_takes_the_file_receivers_and_the_others_do_not() {
        let got = rendered_with_containers(
            "from:\n  stack: probe\n  engine: true\nto:\n  - loki: http://loki:3100\n  - otlp: https://o.example.com:4317\n",
            &[container("web", false)],
        );
        let of = |signal: &str| -> Vec<String> {
            got["service"]["pipelines"][signal]["receivers"]
                .as_sequence()
                .expect("a list")
                .iter()
                .map(|v| v.as_str().expect("a name").to_string())
                .collect()
        };
        assert_eq!(of("logs"), vec!["otlp", "file_log/web"]);
        assert_eq!(
            of("metrics"),
            vec!["otlp", "prometheus"],
            "a log file carries no metrics",
        );
        assert_eq!(of("traces"), vec!["otlp"]);
    }

    #[test]
    fn the_header_says_what_is_collected_and_what_a_bare_log_costs() {
        let text = rendered_text(LOG_DOC, &[container("web", false), container("api", true)]);
        assert!(
            text.contains("collected from 2 container(s): web, api"),
            "the header names them, so nobody has to read the receivers to know: {text}",
        );
        assert!(
            text.contains("1 of them write bare lines"),
            "a bare log arrives with the time it was READ: that has to be said, not discovered: {text}",
        );
        let none = rendered_text(LOG_DOC, &[]);
        assert!(
            none.contains("No container matched") && none.contains("delonix.io/stack"),
            "a source that matches nothing is the silent failure this file exists to prevent: {none}",
        );
        assert!(
            !rendered_text(
                "from:\n  engine: true\nto:\n  - prometheus: http://p:9090\n",
                &[]
            )
            .contains("No container matched"),
            "a document that asks for no container is not missing one",
        );
    }

    #[test]
    fn the_name_the_header_promises_is_the_container_that_answers_it() {
        let text = rendered_text(LOG_DOC, &[container("web", false)]);
        assert!(
            text.contains(&format!("{COLLECTOR_CONTAINER}.delonix.internal:{OTLP_GRPC_PORT}")),
            "the header must promise the name the collector actually answers to — measured: this engine's DNS serves `<container>.delonix.internal`, so a rename of the container renames the promise: {text}",
        );
        assert_eq!(
            collector_dns(),
            "otel.delonix.internal",
            "the name ADR-0124 D2 promises"
        );
    }

    #[test]
    fn the_collector_image_is_pinned_by_digest() {
        assert!(
            COLLECTOR_IMAGE.contains("@sha256:"),
            "a tag alone lets a node change collector between two `telemetry up`s, and every measurement of this ADR was made against one image: {COLLECTOR_IMAGE}",
        );
    }

    #[test]
    fn the_collector_mounts_its_configuration_and_every_log_directory_once() {
        let mut twice = container("web", false);
        twice.log_path = "/root/containers/shared/log".to_string();
        let mut also = container("api", true);
        also.log_path = "/root/containers/shared/log".to_string();
        let v = collector_volumes(
            std::path::Path::new("/root/telemetry"),
            &[container("web", false), twice, also],
        );
        assert_eq!(
            v,
            vec![
                format!("/root/telemetry:{CONFIG_MOUNT}:ro"),
                "/root/containers/web-id:/root/containers/web-id:ro".to_string(),
                "/root/containers/shared:/root/containers/shared:ro".to_string(),
            ],
            "measured: a file_log path that does not exist inside the container is SILENT — the collector said «Everything is ready» and watched nothing. And the path has to be the same on both sides, because the rendered configuration names the host's",
        );
    }

    #[test]
    fn the_collector_goes_where_the_workloads_are() {
        let mut a = container("web", false);
        a.networks = vec!["app_default".to_string()];
        let mut b = container("api", true);
        b.networks = vec!["app_default".to_string(), "data".to_string()];
        assert_eq!(
            networks_of(&[a, b]),
            vec!["app_default", "data"],
            "every network its workloads are on, each once: a collector on a network of its own would resolve, listen and receive nothing",
        );
        assert!(networks_of(&[]).is_empty());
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

    /// The bytes a real collector served at 127.0.0.1:8888 on 2026-12-19, while
    /// its destination was DOWN. Kept verbatim, labels and all: the parser has
    /// to survive the label sets this version actually writes, which differ
    /// between the three series (`data_type` on two, `server_address` and
    /// `url_path` on the third).
    const REAL_PAGE: &str = "\
# HELP otelcol_exporter_in_flight_requests Current number of in-flight requests\n\
# TYPE otelcol_exporter_in_flight_requests gauge\n\
otelcol_exporter_in_flight_requests{data_type=\"logs\",exporter=\"otlp_http/loki\"} 10\n\
otelcol_exporter_queue_size{data_type=\"logs\",exporter=\"otlp_http/loki\"} 21\n\
otelcol_exporter_sent_log_records{exporter=\"otlp_http/loki\",server_address=\"loki\",server_port=\"3100\",url_path=\"/otlp/v1/logs\"} 13\n\
otelcol_receiver_accepted_log_records{receiver=\"otlp\",transport=\"http\"} 1\n\
otelcol_process_uptime_seconds 95.5\n";

    #[test]
    fn the_collectors_own_page_reads_as_one_row_per_destination() {
        let rows = parse_exporter_health(REAL_PAGE);
        assert_eq!(
            rows,
            vec![ExporterHealth {
                exporter: "otlp_http/loki".to_string(),
                sent: Some(13.0),
                failed: None,
                queue: Some(21.0),
                in_flight: Some(10.0),
            }],
            "the three series of one exporter fold into one row, and the receiver and process \
             series — which carry no `exporter` label — are not destinations"
        );
    }

    #[test]
    fn an_unreachable_destination_has_no_send_failed_series_at_all() {
        // Measured, not assumed: with Loki stopped the collector published
        // `queue_size` and `in_flight_requests` and NO `send_failed_*`. So the
        // reading has to say "retrying", never "nothing failed", and never sum
        // the two. A `failed` of `None` with a queue above zero is the live
        // shape of "still trying".
        let rows = parse_exporter_health(REAL_PAGE);
        assert!(rows[0].failed.is_none(), "no series, no number");
        assert_eq!(
            health_line(&rows[0]),
            "sent 13, failed —, queued 21, in flight 10 — retrying — nothing given up yet"
        );
    }

    #[test]
    fn a_counter_that_grows_a_total_suffix_still_counts() {
        // This collector version publishes `otelcol_exporter_sent_log_records`
        // WITHOUT the `_total` the OpenTelemetry convention asks for. A later
        // version adding it must not silently zero the reading.
        let rows = parse_exporter_health(
            "otelcol_exporter_sent_log_records_total{exporter=\"otlp_grpc/graylog\"} 7\n\
             otelcol_exporter_send_failed_log_records_total{exporter=\"otlp_grpc/graylog\"} 2\n",
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].sent, Some(7.0));
        assert_eq!(rows[0].failed, Some(2.0));
        assert_eq!(
            health_line(&rows[0]),
            "sent 7, failed 2, queued —, in flight — — giving up on batches",
            "a destination that drops batches says so first, whatever else it sent"
        );
    }

    #[test]
    fn signals_of_the_same_destination_add_up() {
        // One document can send logs AND traces to the same OTLP endpoint, and
        // the collector counts them in separate series. The question `status`
        // answers is "did it arrive?", so they are summed into one row.
        let rows = parse_exporter_health(
            "otelcol_exporter_sent_log_records{exporter=\"otlp_grpc/otlp\"} 4\n\
             otelcol_exporter_sent_spans{exporter=\"otlp_grpc/otlp\"} 6\n",
        );
        assert_eq!(rows[0].sent, Some(10.0));
    }

    #[test]
    fn the_rendered_collector_serves_its_own_metrics_on_every_interface() {
        // Default is `localhost:8888`, which inside a container nothing outside
        // it can reach. Without this block `telemetry status` has no counters
        // to read at all — it is the whole mechanism of D5's first question.
        let s = spec("from:\n  stack: s\nto:\n  - loki: http://loki:3100\n");
        let out = render_with("t", &s, "127.0.0.1:9900", &[]).expect("renders");
        let doc: serde_yaml::Value = serde_yaml::from_str(&out).expect("valid yaml");
        let reader =
            &doc["service"]["telemetry"]["metrics"]["readers"][0]["pull"]["exporter"]["prometheus"];
        assert_eq!(reader["host"].as_str(), Some("0.0.0.0"));
        assert_eq!(reader["port"].as_u64(), Some(COLLECTOR_METRICS_PORT as u64));
    }

    fn collected(name: &str, networks: &[&str]) -> CollectedContainer {
        CollectedContainer {
            name: name.to_string(),
            image: "busybox".to_string(),
            log_path: format!("/root/containers/{name}/log"),
            cri: true,
            networks: networks.iter().map(|s| s.to_string()).collect(),
        }
    }

    /// A destination as `validate_spec` hands it over. Only the two fields the
    /// network lookup reads are meaningful here; the rest is filled from the
    /// kind's own table so the fixture cannot disagree with the catalog.
    fn resolved(kind: &str, endpoint: &str) -> ResolvedDestination {
        let k = destination(kind).expect("the fixture names a destination this engine knows");
        ResolvedDestination {
            kind: k.kind,
            exporter: k.exporter,
            endpoint: endpoint.to_string(),
            exporter_endpoint: format!("{endpoint}{}", k.endpoint_suffix),
            signals: k.default_signals.to_vec(),
            secret: None,
        }
    }

    #[test]
    fn a_document_whose_sources_resolve_to_nothing_is_refused_by_name() {
        // Measured on 2026-12-19: the first version fell back to the literal
        // `"default"` and the engine answered `error[DX-4000] no such network
        // default` — a network the person never wrote about a thing they never
        // asked for. `private` would be no better: it starts, and listens where
        // nothing can connect.
        let e = collector_networks("probe", &[], &[]).expect_err("must refuse");
        let m = e.to_string();
        assert!(
            m.contains("no source resolved to a running container"),
            "says what is missing, not which network is: {m}"
        );
        assert!(
            !m.contains("no such network"),
            "never the old error, which named `default`: {m}"
        );
        assert!(
            m.contains("telemetry config"),
            "and points at the command that still works without containers: {m}"
        );
    }

    #[test]
    fn containers_on_no_network_are_refused_with_their_count() {
        let e = collector_networks("probe", &[collected("a", &[]), collected("b", &[])], &[])
            .expect_err("must refuse");
        let m = e.to_string();
        assert!(m.contains("the 2 container(s)"), "{m}");
        assert!(
            m.contains("otel.delonix.internal"),
            "the refusal says WHY a private namespace is useless — the name D2 promises comes \
             from the network: {m}"
        );
    }

    #[test]
    fn a_resolved_document_always_names_at_least_one_network() {
        // This is what made the success line's «no networks» branch dead code.
        // It printed «the default network» — the very fiction the refusal above
        // exists to remove — and nothing could reach it, because every case
        // that leaves the list empty returns Err. The invariant is the reason
        // the branch is gone, so it is pinned here rather than left implicit.
        for containers in [
            vec![collected("a", &["net-1"])],
            vec![collected("a", &["net-1"]), collected("b", &[])],
            vec![collected("a", &[]), collected("b", &["net-2"])],
        ] {
            let (first, _) = collector_networks("probe", &containers, &[])
                .expect("a network resolved, so it is Ok");
            assert!(
                !first.is_empty(),
                "an Ok always carries a first network to join"
            );
        }
        for empty in [vec![], vec![collected("a", &[])]] {
            assert!(
                collector_networks("probe", &empty, &[]).is_err(),
                "and every case that would leave the list empty refuses instead"
            );
        }
    }

    /// The defect this slice exists for. A destination on a network of its own
    /// has to be JOINED, or the collector dials a name with no route to it — and
    /// `up` said `ok` while it happened.
    #[test]
    fn a_destination_on_another_network_is_joined_too() {
        let (first, rest) = collector_networks(
            "probe",
            &[collected("app", &["cargas"])],
            &["destinos".to_string()],
        )
        .expect("the source resolved, so it is Ok");
        assert_eq!(
            first, "cargas",
            "the collector is still CREATED on the source's network — that is where \
             otel.delonix.internal has to resolve for the workloads"
        );
        assert_eq!(
            rest,
            vec!["destinos".to_string()],
            "and the destination's network is connected afterwards"
        );
    }

    /// A destination that is already where the workloads are must not be added a
    /// second time: `container network connect` to a network the container is on
    /// is an error, so a duplicate would turn the common arrangement into a
    /// failure — the one every proof so far used.
    #[test]
    fn a_destination_on_the_same_network_is_not_joined_twice() {
        let (first, rest) = collector_networks(
            "probe",
            &[collected("app", &["uma", "outra"])],
            &["uma".to_string(), "outra".to_string()],
        )
        .expect("ok");
        assert_eq!(first, "uma");
        assert_eq!(
            rest,
            vec!["outra".to_string()],
            "neither the first nor an already-listed network comes back"
        );
    }

    /// Destination networks do NOT rescue a document with no sources. A collector
    /// that reaches a destination but collects nothing sends nothing — and the
    /// refusal has to keep naming the real gap.
    #[test]
    fn a_destination_network_does_not_stand_in_for_a_source() {
        let why = collector_networks("probe", &[], &["destinos".to_string()])
            .expect_err("no source is still a refusal")
            .to_string();
        assert!(
            why.contains("no source resolved to a running container"),
            "the refusal must still name the missing source: {why}"
        );
    }

    /// The HOST is what decides which networks come back. A version that looked
    /// the host up and then ignored it would join whatever container happened to
    /// be first — and with the store behind a real lookup, nothing measured it.
    #[test]
    fn the_networks_joined_are_the_ones_of_the_host_the_endpoint_names() {
        let lookup = |host: &str| -> Vec<String> {
            match host {
                "loki" => vec!["destinos".to_string()],
                "prometheus" => vec!["metricas".to_string(), "destinos".to_string()],
                _ => Vec::new(),
            }
        };
        let dests = vec![
            resolved("loki", "http://loki:3100"),
            resolved("prometheus", "http://prometheus:9090"),
        ];
        assert_eq!(
            destination_networks(&dests, &lookup),
            vec!["destinos".to_string(), "metricas".to_string()],
            "every network of every named destination, each once, in the order met"
        );

        // A destination this engine does not know brings nothing, and must not
        // bring somebody else's networks either.
        let unknown = vec![resolved("otlp", "https://vendor.example.com:4317")];
        assert!(
            destination_networks(&unknown, &lookup).is_empty(),
            "an external destination has no network of this engine to join"
        );
    }

    /// What counts as a host to look up, and what is left alone. An external
    /// `https://…` has no network of this engine to join; an IPv6 literal must not
    /// be split on its own colons.
    #[test]
    fn only_an_endpoint_that_names_something_has_a_host_to_resolve() {
        assert_eq!(endpoint_host("http://loki:3100"), Some("loki"));
        assert_eq!(endpoint_host("http://loki"), Some("loki"));
        assert_eq!(
            endpoint_host("https://vendor.example.com:4317/v1/logs"),
            Some("vendor.example.com")
        );
        assert_eq!(
            endpoint_host("http://[fd00::1]:3100"),
            None,
            "an IPv6 literal is an address, not a name — and splitting it on ':' corrupts it"
        );
        assert_eq!(
            endpoint_host("loki:3100"),
            None,
            "no scheme is nothing this can read a host out of"
        );
    }

    #[test]
    fn the_first_network_is_the_one_the_collector_is_created_on() {
        let (first, rest) = collector_networks(
            "probe",
            &[
                collected("a", &["net-1"]),
                collected("b", &["net-2", "net-1"]),
            ],
            &[],
        )
        .expect("two networks resolve");
        assert_eq!(first, "net-1");
        assert_eq!(
            rest,
            vec!["net-2".to_string()],
            "the rest are connected afterwards, once"
        );
    }

    #[test]
    fn the_canary_id_is_random_and_readable() {
        let a = canary_id();
        assert_eq!(a.len(), 16, "8 bytes of hex: {a}");
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()), "{a}");
        assert_ne!(a, canary_id(), "two probes must not collide");
    }

    #[test]
    fn the_canary_carries_its_id_on_the_resource_and_on_the_record() {
        // BOTH, measured on 2026-12-19 against `grafana/loki:3.3.2`: a resource
        // attribute and a record attribute both come back inside the response's
        // `stream` object, so either one is enough to recognise the canary when
        // reading it back — and neither is an indexed label, so the read-back
        // selects on `service_name` and filters. The record attribute is what
        // D5 requires; the resource attribute is what makes the canary visible
        // in a destination that groups by resource.
        let v = canary_payload(Signal::Logs, "abc123", 1_700_000_000_000_000_000);
        let rl = &v["resourceLogs"][0];
        let res: Vec<String> = rl["resource"]["attributes"]
            .as_array()
            .expect("resource attributes")
            .iter()
            .map(|a| a["key"].as_str().unwrap_or_default().to_string())
            .collect();
        assert!(
            res.contains(&CANARY_ATTR.to_string()),
            "on the resource: {res:?}"
        );
        let rec = &rl["scopeLogs"][0]["logRecords"][0];
        assert_eq!(rec["attributes"][0]["key"].as_str(), Some(CANARY_ATTR));
        assert_eq!(
            rec["attributes"][0]["value"]["stringValue"].as_str(),
            Some("abc123")
        );
        assert_eq!(
            rec["body"]["stringValue"].as_str(),
            Some("canary abc123 from delonix telemetry probe"),
            "a person reading the destination's UI should see what this is"
        );
        assert_eq!(
            rec["timeUnixNano"].as_str(),
            Some("1700000000000000000"),
            "OTLP/JSON carries 64-bit nanoseconds as a STRING, never as a number"
        );
    }

    #[test]
    fn the_canary_metric_declares_no_unit_and_is_no_counter() {
        // Both, measured on 2026-12-19 against the pinned `prom/prometheus:v3.17.0`
        // by sending the shapes by hand through the pinned collector:
        //
        // | sent                                  | stored as                     |
        // |---------------------------------------|-------------------------------|
        // | gauge, no unit                        | the name, unchanged           |
        // | gauge, `unit: "1"`                    | `…_ratio`                     |
        // | gauge, `unit: "s"`                    | `…_seconds`                   |
        // | monotonic sum, no unit                | `…_total`                     |
        // | monotonic sum, `unit: "1"`            | `…_total` — the counter wins  |
        //
        // So a `unit` or an `isMonotonic` added here renames the series, and the
        // read-back's immunity to that rests on ONE thing: the selector being the
        // canary's own attribute. It holds today — there is a test for it — but
        // anything that queries `delonix_canary` by name, a dashboard panel most
        // of all, would go quietly empty. The reason is pinned here, where the
        // change would be made, and not only where it would break.
        let m = canary_payload(Signal::Metrics, "m1", 7);
        let metric = &m["resourceMetrics"][0]["scopeMetrics"][0]["metrics"][0];
        assert!(
            metric["unit"].is_null(),
            "a unit renames the series in Prometheus: {metric}"
        );
        assert!(
            metric["sum"].is_null() && metric["gauge"].is_object(),
            "a monotonic sum gains `_total`, whatever the unit says: {metric}"
        );
    }

    #[test]
    fn each_signal_has_its_own_payload_and_its_own_path() {
        let m = canary_payload(Signal::Metrics, "m1", 7);
        assert_eq!(
            m["resourceMetrics"][0]["scopeMetrics"][0]["metrics"][0]["name"].as_str(),
            Some("delonix_canary")
        );
        assert!(m["resourceMetrics"][0]["scopeMetrics"][0]["metrics"][0]["gauge"].is_object());
        let t = canary_payload(Signal::Traces, "t1", 7);
        let span = &t["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
        assert_eq!(
            span["traceId"].as_str().map(str::len),
            Some(32),
            "16 bytes of hex, as OTLP/JSON wants it"
        );
        assert_eq!(span["spanId"].as_str().map(str::len), Some(16));
        assert_eq!(
            span["endTimeUnixNano"].as_str(),
            Some("1000007"),
            "a span with no duration is dropped by some backends"
        );
        assert_eq!(canary_path(Signal::Logs), "/v1/logs");
        assert_eq!(canary_path(Signal::Metrics), "/v1/metrics");
        assert_eq!(canary_path(Signal::Traces), "/v1/traces");
    }

    fn health(
        exporter: &str,
        sent: Option<f64>,
        failed: Option<f64>,
        queue: Option<f64>,
    ) -> ExporterHealth {
        ExporterHealth {
            exporter: exporter.to_string(),
            sent,
            failed,
            queue,
            in_flight: None,
        }
    }

    #[test]
    fn the_verdict_is_the_difference_the_canary_made() {
        // The counters are cumulative, and the collector has been running: the
        // reading has to be the DELTA, or every destination that ever sent
        // anything reads green forever.
        let before = vec![health("otlp_http/loki", Some(41.0), None, Some(0.0))];
        let after = vec![health("otlp_http/loki", Some(42.0), None, Some(0.0))];
        let v = canary_verdicts(&before, &after);
        assert_eq!(canary_line(&v[0]), "1 record(s) left for the destination");
    }

    #[test]
    fn a_destination_that_never_sent_anything_counts_from_zero() {
        // Before the first record there is no `sent` series at all, so the
        // "before" side is absent, not zero — and a missing series must not
        // read as a destination that went backwards.
        let v = canary_verdicts(
            &[],
            &[health("otlp_grpc/graylog", Some(1.0), None, Some(0.0))],
        );
        assert_eq!(v[0].sent_before, 0.0);
        assert_eq!(canary_line(&v[0]), "1 record(s) left for the destination");
    }

    #[test]
    fn a_queue_that_grew_is_not_a_failure_and_says_so() {
        // The same measured fact as `status`: an unreachable destination has no
        // `send_failed` series, only a queue. The probe must not call that a
        // success, and must not call it a failure either.
        let v = canary_verdicts(&[], &[health("otlp_http/loki", None, None, Some(3.0))]);
        assert_eq!(
            canary_line(&v[0]),
            "nothing left yet, 3 still queued — the destination is not answering"
        );
        let f = canary_verdicts(
            &[health("x", Some(1.0), Some(0.0), Some(0.0))],
            &[health("x", Some(1.0), Some(2.0), Some(0.0))],
        );
        assert_eq!(
            canary_line(&f[0]),
            "2 record(s) given up on — the destination refused or timed out",
            "a failure wins over everything else, as it does in `status`"
        );
        let n = canary_verdicts(&[], &[health("x", None, None, None)]);
        assert_eq!(
            canary_line(&n[0]),
            "nothing left and nothing queued — the pipeline did not carry it"
        );
    }

    /// The correction the F3 measurement forced, pinned where it cannot drift
    /// back: the Loki read-back must NOT select on the canary.
    ///
    /// In Loki 3.3.2 only `service_name` and its few siblings are indexed labels;
    /// the canary rides as structured metadata. A selector written the obvious way
    /// — `{delonix_canary="<id>"}` — returns the SAME empty answer as an id that
    /// was never sent, so a read-back built on it reports a RED destination with
    /// the canary sitting inside it. Measured on 2026-12-19.
    #[test]
    fn the_loki_read_back_selects_on_the_service_and_never_on_the_canary() {
        let id = "8fcc07af3193d099";
        let url = loki_read_back_url(
            "http://loki:3100",
            1_000_000_000_000_000_000,
            1_000_000_000_000_000_000,
        );
        assert!(
            url.contains(&encode_query("{service_name=\"delonix\"}")),
            "the selector is the indexed label: {url}"
        );
        assert!(
            !url.contains(id),
            "the canary must not be in the selector, or the answer is always empty: {url}"
        );
        assert!(url.starts_with("http://loki:3100/loki/api/v1/query_range?"));
    }

    /// A trailing slash on the endpoint must not produce `//loki/api/...`.
    #[test]
    fn the_prometheus_label_is_the_attribute_with_every_other_character_underscored() {
        // The rule Prometheus applies to a label name, and the reason the
        // selector is DERIVED from `CANARY_ATTR`: rename the attribute and the
        // read-back follows it, instead of quietly asking about a label nobody
        // writes any more.
        assert_eq!(prometheus_label("delonix.canary"), "delonix_canary");
        assert_eq!(prometheus_label(CANARY_ATTR), "delonix_canary");
        assert_eq!(prometheus_label("a.b-c/d"), "a_b_c_d");
    }

    #[test]
    fn the_prometheus_read_back_selects_on_the_attribute_and_never_on_the_metric_name() {
        let url = prometheus_read_back_url("http://prometheus:9090", 5_000_000_000, 7_000_000_000);
        assert!(
            url.contains(&encode_query("{delonix_canary!=\"\"}")),
            "the selector is the canary's own attribute: {url}"
        );
        // THE defect, reproduced on 2026-12-19 before this function existed: a
        // canary carrying `unit: "1"` is stored as `delonix_canary_ratio`, and
        // `query=delonix_canary` then answered 200 with a non-empty vector that
        // did not contain the id just stored — red, with the data inside.
        assert!(
            !url.contains("query=delonix_canary&") && !url.contains("query=delonix_canary_"),
            "a read-back that names the metric reports red over a destination that kept it: {url}"
        );
    }

    #[test]
    fn the_prometheus_read_back_carries_the_step_its_api_demands() {
        // Measured: without `step` the API answers HTTP 400, `cannot parse "" to
        // a valid duration` — which this command would report as «could not
        // ask», blaming the destination for a URL of ours.
        let url = prometheus_read_back_url("http://prometheus:9090", 1, 2);
        assert!(url.contains("&step="), "query_range requires a step: {url}");
    }

    #[test]
    fn the_prometheus_window_opens_a_second_before_the_send_and_closes_at_the_read() {
        // Seconds with a fraction, which Prometheus accepts (measured, HTTP 200),
        // and the same second of slack Loki's window has: the clock that stamps
        // the sample belongs to the collector, not to us.
        let url = prometheus_read_back_url("http://prometheus:9090", 5_000_000_000, 9_000_000_000);
        assert!(url.contains("&start=4.000000000&"), "{url}");
        assert!(url.contains("&end=9.000000000&"), "{url}");
        // And a read instant BEFORE the send cannot narrow the window past the
        // send, for the reason the Loki version documents.
        let back = prometheus_read_back_url("http://prometheus:9090", 5_000_000_000, 1);
        assert!(back.contains("&end=5.000000000&"), "{back}");
    }

    #[test]
    fn the_prometheus_read_back_url_survives_a_trailing_slash() {
        let url = prometheus_read_back_url("http://prometheus:9090/", 1, 2);
        assert!(
            url.starts_with("http://prometheus:9090/api/v1/query_range?"),
            "{url}"
        );
    }

    #[test]
    fn the_read_back_url_survives_a_trailing_slash_on_the_endpoint() {
        let a = loki_read_back_url("http://loki:3100", 42, 99);
        let b = loki_read_back_url("http://loki:3100/", 42, 99);
        assert_eq!(a, b, "the slash is the person's, not the path's");
    }

    /// The window must not END before the record it is looking for.
    ///
    /// This is the defect the first live run produced, pinned so it cannot come
    /// back: with `end` set to the instant BEFORE the canary was posted, Loki
    /// answered 200, with streams, and without the canary — which read as `NOT
    /// read back` over a destination that had kept it. Measured 2026-12-19.
    #[test]
    fn the_read_back_window_reaches_past_the_send_and_never_underflows() {
        let sent: u128 = 10_000_000_000_000_000_000;
        let later: u128 = sent + 3_000_000_000;
        let url = loki_read_back_url("http://loki:3100", sent, later);
        assert!(
            url.contains(&format!("end={later}")),
            "the window ends at the READ, not at the send: {url}"
        );
        assert!(
            url.contains(&format!("start={}", sent - 1_000_000_000)),
            "a second of slack behind the send, for the collector's clock: {url}"
        );

        // An `until` that is somehow BEHIND the send (clocks that disagree, a
        // retry computed from a stale instant) must not produce a window that
        // ends before it begins — that asks Loki a question with no answer.
        let backwards = loki_read_back_url("http://loki:3100", sent, sent - 5_000_000_000);
        assert!(
            backwards.contains(&format!("end={sent}")),
            "end is clamped to the send at the earliest: {backwards}"
        );

        let tiny = loki_read_back_url("http://loki:3100", 5, 9);
        assert!(tiny.contains("start=0"), "saturating, not wrapping: {tiny}");
    }

    /// The name in the document is resolved through the engine's own records,
    /// because the child cannot resolve it with DNS from where it runs.
    ///
    /// Measured 2026-12-19: from inside the collector's netns the read-back
    /// reached `http://10.219.43.29:3100` and failed on `http://loki:3100` with
    /// `error sending request`. `join_argv` enters with `-m`, so the child reads
    /// the HOLDER's `/etc/resolv.conf` and not the container's.
    #[test]
    fn a_destination_named_after_a_container_is_asked_at_the_address_the_engine_gave_it() {
        let ip_of = |h: &str| (h == "loki").then(|| "10.219.43.29".to_string());

        assert_eq!(
            endpoint_for_read_back("http://loki:3100", &ip_of),
            "http://10.219.43.29:3100",
            "the port the person wrote is kept"
        );
        assert_eq!(
            endpoint_for_read_back("http://loki:3100/otlp", &ip_of),
            "http://10.219.43.29:3100/otlp",
            "and so is the path"
        );
        assert_eq!(
            endpoint_for_read_back("http://loki", &ip_of),
            "http://10.219.43.29",
            "a destination with no port stays with no port"
        );
        // A host the engine does not know is LEFT ALONE, so an external
        // destination still goes through real DNS — which works from here.
        assert_eq!(
            endpoint_for_read_back("https://logs.example.com:443/api", &ip_of),
            "https://logs.example.com:443/api"
        );
        // An IPv6 literal is not a name: splitting it on `:` would corrupt it.
        assert_eq!(
            endpoint_for_read_back("http://[2001:db8::1]:3100", &ip_of),
            "http://[2001:db8::1]:3100"
        );
        // Something with no scheme is not ours to rewrite.
        assert_eq!(endpoint_for_read_back("loki:3100", &ip_of), "loki:3100");
    }

    /// An EMPTY canary id must never match, or the read-back reads green against
    /// any answer at all — the failure mode the control exists to catch, caught
    /// here instead.
    #[test]
    fn an_empty_canary_id_matches_nothing() {
        assert!(!body_has_canary("whatever the destination said", ""));
        assert!(!body_has_canary("", ""));
        assert!(body_has_canary("…\"delonix.canary\":\"abc123\"…", "abc123"));
        assert!(!body_has_canary(
            "…\"delonix.canary\":\"abc123\"…",
            "def456"
        ));
    }

    /// The four outcomes have to READ differently, because each asks a different
    /// thing of the person: fix the destination, fix the network, wait, or
    /// nothing at all. Two of them saying the same words is how «could not ask»
    /// gets acted on as «the destination dropped it».
    #[test]
    fn the_four_read_back_outcomes_each_say_a_different_thing() {
        let lines = [
            read_back_line(&ReadBack::Found),
            read_back_line(&ReadBack::Absent),
            read_back_line(&ReadBack::CouldNotAsk("the holder is down".into())),
            read_back_line(&ReadBack::Unsupported),
        ];
        let mut seen: Vec<&str> = lines.iter().map(String::as_str).collect();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), 4, "four outcomes, four sentences: {lines:?}");
        assert!(
            lines[2].contains("the holder is down"),
            "«could not ask» carries its reason, or it is not actionable: {}",
            lines[2]
        );
        assert!(
            !lines[2].to_lowercase().contains("not read back"),
            "«could not ask» must not read as a verdict about the destination: {}",
            lines[2]
        );
    }

    /// Only `loki` has a measured query; the other eight answer by NAME.
    ///
    /// Pinned as a list and not as «everything else», so that adding a tenth
    /// destination kind without a read-back is a visible decision here rather
    /// than a silent `Unsupported`.
    #[test]
    fn every_destination_kind_without_a_measured_query_says_so_by_name() {
        let measured = ["loki", "prometheus"];
        for k in DESTINATIONS {
            let dest = ResolvedDestination {
                kind: k.kind,
                exporter: k.exporter,
                endpoint: "http://somewhere:9999".into(),
                exporter_endpoint: "http://somewhere:9999".into(),
                signals: k.default_signals.to_vec(),
                secret: None,
            };
            // No network is entered for an unsupported kind: the fetch returns
            // before any `nsenter`, which is what makes this test runnable at all.
            let got = read_back_fetch(
                &dest,
                "http://somewhere:9999",
                "no-such-collector",
                42,
                std::time::Duration::ZERO,
            );
            if measured.contains(&k.kind) {
                assert!(
                    !matches!(got, Ok(None)),
                    "{} has a measured query and must try it",
                    k.kind
                );
            } else {
                assert!(
                    matches!(got, Ok(None)),
                    "{} has no measured read-back and must say so, not guess a URL",
                    k.kind
                );
            }
        }
    }

    /// The encoder covers the selector's alphabet. Not a general encoder, and the
    /// test says which characters it is responsible for.
    #[test]
    fn the_query_encoder_escapes_what_a_selector_carries() {
        assert_eq!(encode_query("{a=\"b\"}"), "%7Ba%3D%22b%22%7D");
        assert_eq!(encode_query("abc-_.~09"), "abc-_.~09");
        assert_eq!(encode_query(" "), "%20");
    }
    // ---------- The local telemetry stack (ADR-0124 D7, phase 5) ----------

    #[test]
    fn every_stack_image_is_pinned_by_digest() {
        for s in STACK_SERVICES {
            assert!(
                s.image.contains("@sha256:"),
                "'{}' is pinned by tag alone: a node would change version in silence between two \
                 `telemetry stack up`s, and every number this ADR records — memory at rest, time \
                 to ready, which receivers answer — was measured against one set of bytes: {}",
                s.container,
                s.image,
            );
        }
    }

    #[test]
    fn the_destinations_are_named_the_way_a_person_would_type_them() {
        // `<kind>=<endpoint>`, byte for byte the `--to` form, because that is
        // what this command passes to `send_spec`. If it diverged, the stack
        // would have a private path into the renderer and would stop earning
        // the refusals a hand-written document earns.
        assert_eq!(
            stack_destinations(&stack_services(&[]).expect("the default stack")),
            vec![
                "loki=http://loki:3100".to_string(),
                "prometheus=http://prometheus:9090".to_string(),
            ]
        );
    }

    #[test]
    fn the_stack_endpoints_carry_no_suffix_of_their_own() {
        // The renderer appends each kind's suffix from the D4 table (`/otlp`,
        // `/api/v1/write`). A second copy here would go stale the day the table
        // changes, and the collector would be handed `/otlp/otlp`.
        for d in stack_destinations(&stack_services(&[]).expect("the default stack")) {
            let (kind, endpoint) = d.split_once('=').expect("the `--to` form");
            let suffix = DESTINATIONS
                .iter()
                .find(|k| k.kind == kind)
                .expect("a kind the D4 table knows")
                .endpoint_suffix;
            assert!(
                suffix.is_empty() || !endpoint.ends_with(suffix),
                "{kind}: the endpoint already carries '{suffix}', which the renderer appends",
            );
        }
    }

    #[test]
    fn the_stack_document_validates_against_the_same_path_a_typed_one_does() {
        // The whole point of building `--to` instead of a private document: the
        // refusals are the same ones. If a destination of the stack ever earned
        // one, `stack up` would refuse before a network exists.
        let (document, spec) = send_spec(
            Some(STACK_NETWORK),
            false,
            &stack_destinations(&stack_services(&[]).expect("the default stack")),
            Some(STACK_DOCUMENT),
        )
        .expect("the stack's own destinations are a valid document");
        assert_eq!(document, "local");
        assert_eq!(spec.from.stack.as_deref(), Some(STACK_NETWORK));
        assert_eq!(
            spec.to.len(),
            STACK_SERVICES
                .iter()
                .filter(|s| s.destination.is_some())
                .count(),
            "every service that IS a destination is in the document, and no service that is not: \
             Grafana reads what the other two store, and a `--to` pointing at it would hand the \
             collector an endpoint that accepts nothing",
        );
        assert!(
            STACK_SERVICES.iter().any(|s| s.destination.is_none()),
            "if this ever became vacuous the assertion above would stop meaning anything",
        );
    }

    #[test]
    fn a_name_nobody_holds_is_free_and_ours_can_be_replaced() {
        assert!(stack_name_is_free("loki", &|_| None).is_ok(), "absent");
        assert!(
            stack_name_is_free("loki", &|_| Some(Some(STACK_NETWORK.to_string()))).is_ok(),
            "ours, by the label"
        );
    }

    #[test]
    fn a_name_somebody_else_holds_is_refused_by_name() {
        // Not taken over. The engine's DNS derives `loki.delonix.internal` from
        // the container name, so this command needs that exact name — and
        // removing somebody's container to claim a name as generic as `loki`
        // would be the loudest version of the quiet failures this ADR is about.
        let unlabelled = stack_name_is_free("loki", &|_| Some(None));
        let err = unlabelled.expect_err("a container that is not ours");
        assert!(
            err.contains("is not part of the telemetry stack"),
            "the refusal has to say WHY the name cannot be taken: {err}"
        );
        let other = stack_name_is_free("loki", &|_| Some(Some("someone-else".to_string())));
        assert!(other.is_err(), "another stack's label is not ours either");
    }

    /// The bytes of one named configuration file of one named service.
    fn config_of(container: &str, rel: &str) -> &'static str {
        STACK_SERVICES
            .iter()
            .find(|s| s.container == container)
            .unwrap_or_else(|| panic!("{container} is in the stack"))
            .config
            .iter()
            .find(|(name, _)| *name == rel)
            .unwrap_or_else(|| panic!("{container} ships {rel}"))
            .1
    }

    #[test]
    fn a_service_is_only_left_alone_when_all_three_things_hold() {
        // Measured on 2026-12-19: before this question existed, a second
        // `stack up` took 27.6 s and restarted a Loki that was serving; with it,
        // 0.103 s and nothing touched. Each of the three conditions is here
        // because leaving it out leaves a different lie standing.
        let s = &STACK_SERVICES[0];
        let cfg: Vec<Option<&str>> = s.config.iter().map(|(_, body)| Some(*body)).collect();

        assert!(
            can_keep_service(s, &cfg, Some((s.image, "Running"))),
            "same configuration, pinned image, running: there is nothing to do"
        );
        assert!(
            !can_keep_service(s, &cfg, None),
            "a container that does not exist cannot be kept"
        );
        assert!(
            !can_keep_service(s, &cfg, Some((s.image, "Exited"))),
            "a container that EXITED is not serving, whatever its configuration says — keeping it \
             would report a stack that is up and answer nothing"
        );
        assert!(
            !can_keep_service(s, &cfg, Some(("grafana/loki:3.3.1", "Running"))),
            "another image is another version, and none of this ADR's numbers describe it"
        );
        assert!(
            !can_keep_service(
                s,
                &[Some("auth_enabled: false\n")],
                Some((s.image, "Running"))
            ),
            "a changed configuration is a restart: these read their file once, at start-up, \
             exactly like the collector"
        );
        assert!(
            !can_keep_service(s, &[None], Some((s.image, "Running"))),
            "no file on disk at all is not «unchanged»"
        );

        // The service with THREE files, where comparing only the first would
        // leave a stale dashboard provisioned for ever: the engine would print
        // «already serving this configuration» over yesterday's panels.
        let g = STACK_SERVICES
            .iter()
            .find(|s| s.container == "grafana")
            .expect("grafana is in the stack");
        assert!(g.config.len() > 1, "grafana is the many-file case");
        let all: Vec<Option<&str>> = g.config.iter().map(|(_, body)| Some(*body)).collect();
        assert!(
            can_keep_service(g, &all, Some((g.image, "Running"))),
            "all three files unchanged: there is nothing to do"
        );
        for i in 0..g.config.len() {
            let mut one_stale = all.clone();
            one_stale[i] = Some("{}\n");
            assert!(
                !can_keep_service(g, &one_stale, Some((g.image, "Running"))),
                "'{}' is stale on disk and the service was kept anyway",
                g.config[i].0,
            );
        }
        assert!(
            !can_keep_service(g, &all[..1], Some((g.image, "Running"))),
            "fewer files read than the service ships is not «unchanged»: it is a file nobody looked \
             at"
        );
    }

    #[test]
    fn nothing_answering_is_not_the_same_as_answering_not_ready() {
        // Measured on 2026-12-19: before the process opens the socket the probe
        // gets no status at all, and Loki answers 503 while the ingester joins
        // the ring. A wait that knew only about 503 would not cover start-up,
        // and one that knew only about connection errors would call a starting
        // Loki broken.
        assert_eq!(ready_of(Ok(200)), Ready::Yes);
        assert_eq!(ready_of(Ok(204)), Ready::Yes);
        assert_eq!(ready_of(Ok(503)), Ready::NotYet(503));
        assert_eq!(
            ready_of(Err("connection refused".to_string())),
            Ready::NoAnswer("connection refused".to_string())
        );
    }

    #[test]
    fn no_readiness_budget_is_the_measured_time() {
        // The ADR names the reason three times now: the same Graylog answered in
        // 80 s on one run and 215 s on another, on the same machine on the same
        // night, purely from host load; and Grafana ranged from 26 s to 339 s
        // over seven starts of the identical pinned image on this one machine. A
        // budget set near what a fast run does turns a slow one into a failure.
        for s in STACK_SERVICES {
            assert!(
                s.ready_budget_s >= 120,
                "'{}' has a budget of {}s — near the measured time, which makes host load a \
                 failure rather than a delay",
                s.container,
                s.ready_budget_s,
            );
        }
    }

    #[test]
    fn grafana_gets_a_budget_of_its_own_and_a_wider_one() {
        // A single global budget cannot serve both ends. Wide enough for
        // Grafana's measured worst case, it would leave `up` stuck for twelve
        // minutes on a Loki that is never coming back; narrow enough for Loki,
        // it would fail a Grafana that was working perfectly.
        let grafana = STACK_SERVICES
            .iter()
            .find(|s| s.container == "grafana")
            .expect("grafana is in the stack");
        let loki = STACK_SERVICES
            .iter()
            .find(|s| s.container == "loki")
            .expect("loki is in the stack");
        assert!(
            grafana.ready_budget_s > loki.ready_budget_s,
            "the service measured between 26 s and 339 s cannot share a budget with the one \
             measured at 18 s",
        );
        assert!(
            grafana.ready_budget_s >= 678,
            "339 s was measured, on this machine, with a cold page cache: {}s leaves no margin \
             over the slowest start there is evidence for",
            grafana.ready_budget_s,
        );
    }

    #[test]
    fn a_wait_that_runs_out_reports_the_last_thing_the_service_said() {
        // A timeout that says only "not ready" tells the operator what they
        // already knew. The last status, or the last connection error, is what
        // separates "still starting" from "started and broken".
        let service = &STACK_SERVICES[0];
        let err = wait_until_ready_with(
            service,
            std::time::Duration::from_millis(0),
            &|_| Err("connection refused".to_string()),
            &|| {},
        )
        .expect_err("nothing answers");
        let text = err.to_string();
        assert!(text.contains("did not become ready"), "{text}");
        assert!(
            text.contains(&ready_url(service).expect("this service is asked")),
            "the operator has to be told WHICH url went unanswered: {text}"
        );
        assert!(
            text.contains("nothing answered (connection refused)"),
            "and what the last answer WAS, verbatim: {text}"
        );

        // And the other kind of last word: answering, and saying not yet.
        let starting = wait_until_ready_with(
            service,
            std::time::Duration::from_millis(0),
            &|_| Ok(503),
            &|| {},
        )
        .expect_err("503 is not ready");
        assert!(
            starting.to_string().contains("HTTP 503, still starting"),
            "a service that ANSWERS 503 is starting, not unreachable: {starting}"
        );
    }

    #[test]
    fn the_wait_survives_a_refused_connection_and_then_a_503() {
        // The measured start-up of the pinned Loki, in order: nothing listening
        // at all, then 503 while the ingester joins the ring, then `ready`. A
        // wait that gave up at either of the first two would never see the
        // third — and this is the ONLY test that measures the loop rather than
        // one verdict of it.
        let asked = std::cell::Cell::new(0u32);
        let slept = std::cell::Cell::new(0u32);
        let out = wait_until_ready_with(
            &STACK_SERVICES[0],
            std::time::Duration::from_secs(60),
            &|_| {
                asked.set(asked.get() + 1);
                match asked.get() {
                    1 => Err("connection refused".to_string()),
                    2 => Ok(503),
                    _ => Ok(200),
                }
            },
            &|| slept.set(slept.get() + 1),
        );
        assert!(out.is_ok(), "the third answer is ready: {out:?}");
        assert_eq!(asked.get(), 3, "it asked until it got a 2xx");
        assert_eq!(
            slept.get(),
            2,
            "and it waited between asks, instead of spinning the CPU on a service that takes \
             minutes"
        );
    }

    #[test]
    fn a_service_that_is_ready_at_once_is_not_slept_on() {
        // Prometheus answered on the FIRST probe, measured. A loop that slept
        // before asking would have added three seconds to every `stack up` for
        // nothing.
        let slept = std::cell::Cell::new(0u32);
        let out = wait_until_ready_with(
            &STACK_SERVICES[1],
            std::time::Duration::from_secs(60),
            &|_| Ok(200),
            &|| slept.set(slept.get() + 1),
        );
        assert!(out.is_ok());
        assert_eq!(slept.get(), 0, "asked first, waited only if it had to");
    }

    #[test]
    fn status_tells_absent_apart_from_present_and_not_answering() {
        let s = &STACK_SERVICES[0];
        let absent = stack_state_of(s, None, &Ready::NoAnswer("absent".to_string()));
        assert_eq!(absent.state, "absent");
        assert_eq!(
            absent.ready, "—",
            "an absent service is not 'not answering'"
        );

        let up = stack_state_of(s, Some("Running"), &Ready::Yes);
        assert_eq!((up.state.as_str(), up.ready.as_str()), ("Running", "ready"));

        let starting = stack_state_of(s, Some("Running"), &Ready::NotYet(503));
        assert_eq!(starting.ready, "starting (HTTP 503)");

        let dead = stack_state_of(
            s,
            Some("Running"),
            &Ready::NoAnswer("timed out".to_string()),
        );
        assert_eq!(
            dead.ready, "not answering",
            "running and not answering is the state worth having a word for"
        );
    }

    #[test]
    fn grafana_comes_after_the_two_it_reads() {
        // Its data sources name `prometheus` and `loki`, and `up` waits for each
        // service before starting the next, so by the time Grafana boots both
        // back ends answer. Started first it would come up HEALTHY with two data
        // sources that fail — the shape of quiet failure this ADR exists to
        // remove. Order is behaviour here, not presentation.
        let pos = |name: &str| {
            STACK_SERVICES
                .iter()
                .position(|s| s.container == name)
                .unwrap_or_else(|| panic!("{name} is in the stack"))
        };
        let grafana = pos("grafana");
        for back_end in STACK_SERVICES
            .iter()
            .filter(|s| s.destination.is_some())
            .map(|s| s.container)
        {
            assert!(
                pos(back_end) < grafana,
                "grafana starts before '{back_end}', which it reads: it would be healthy with a \
                 data source that fails",
            );
        }
    }

    #[test]
    fn every_data_source_names_a_container_of_this_stack() {
        // The URLs are container names because the engine's internal DNS
        // resolves them on this network — the same property the collector's
        // document relies on. A `localhost` here would point Grafana at ITSELF,
        // and an IP would break on the next `stack up`, since the subnet is
        // assigned per network.
        let cfg = config_of("grafana", "datasources/delonix.yaml");
        let mut named = 0;
        for s in STACK_SERVICES.iter().filter(|s| s.destination.is_some()) {
            if cfg.contains(&format!("http://{}:{}", s.container, s.port)) {
                named += 1;
            }
        }
        assert_eq!(
            named,
            STACK_SERVICES
                .iter()
                .filter(|s| s.destination.is_some())
                .count(),
            "a destination this stack runs and Grafana cannot read is a destination nobody looks \
             at: {cfg}",
        );
        assert!(
            !cfg.contains("localhost") && !cfg.contains("127.0.0.1"),
            "a loopback URL inside Grafana points at Grafana: {cfg}",
        );
    }

    #[test]
    fn the_data_sources_are_proxied_and_their_uids_are_fixed() {
        let cfg = config_of("grafana", "datasources/delonix.yaml");
        // `access: direct` makes the BROWSER resolve the URL, and a browser on
        // the host cannot reach a rootless bridge: every panel would fail while
        // Grafana reported itself healthy.
        assert_eq!(
            cfg.matches("access: proxy").count(),
            cfg.matches("type:").count(),
            "every data source has to be proxied through Grafana, or the panels resolve names \
             only the container network knows: {cfg}",
        );
        // A dashboard refers to a data source BY UID. Letting Grafana generate
        // them would make every dashboard this stack ships unportable between
        // two `stack up`s.
        assert!(
            cfg.contains("uid: delonix-prometheus") && cfg.contains("uid: delonix-loki"),
            "the uids are part of the contract, not generated: {cfg}",
        );
    }

    #[test]
    fn what_run_is_told_carries_the_environment_and_a_mount_per_file() {
        // The test this one exists for: with the `RunOpts` built inline, deleting
        // the line that passes `env` left all 105 tests green, so the owner's
        // read-only access was a table entry that reached nothing. Asserting on
        // the table is not asserting on what the engine does with it.
        let g = STACK_SERVICES
            .iter()
            .find(|s| s.container == "grafana")
            .expect("grafana is in the stack");
        let configs: Vec<(&str, std::path::PathBuf, &str)> = g
            .config
            .iter()
            .map(|(rel, body)| {
                (
                    *rel,
                    std::path::PathBuf::from("/state/grafana").join(rel),
                    *body,
                )
            })
            .collect();
        let opts = service_run_opts(g, &configs, std::path::Path::new("/state/grafana/data"));

        assert_eq!(
            opts.env,
            g.env.iter().map(|e| e.to_string()).collect::<Vec<_>>(),
            "the service's environment has to reach `run`, or anonymous access is a comment",
        );
        // One mount per configuration file, each landing where the service reads
        // it, plus the data directory. A file left out is a file nobody reads,
        // and nothing in the start-up log says so.
        assert_eq!(
            opts.volumes.len(),
            g.config.len() + 1,
            "a mount per configuration file and one for the data: {:?}",
            opts.volumes,
        );
        for (rel, path, _) in &configs {
            let want = format!("{}:{}/{rel}", path.display(), g.config_mount);
            assert!(
                opts.volumes.contains(&want),
                "'{rel}' is not mounted where Grafana scans for it: {:?}",
                opts.volumes,
            );
        }
        assert!(
            opts.volumes
                .iter()
                .any(|v| v.ends_with(&format!(":{}", g.data_mount))),
            "the data directory has to be mounted, or `down` keeps an empty one: {:?}",
            opts.volumes,
        );
        // The loopback, not every interface: rootless, the bridge lives in a user
        // namespace the host cannot route into, and the readiness probe asks
        // through this very port.
        assert_eq!(opts.ports, vec![format!("127.0.0.1:{}:{}", g.port, g.port)]);
        assert_eq!(opts.net, STACK_NETWORK);
        assert!(
            opts.labels
                .contains(&format!("{STACK_OWNER_LABEL}={STACK_NETWORK}")),
            "without the owner label a second `up` refuses its own container: {:?}",
            opts.labels,
        );
    }

    #[test]
    fn the_stack_is_opened_without_a_credential() {
        // The owner's decision of 2026-12-19: a local stack prints an address and
        // nothing to type. Measured without the anonymous role: `/api/search`
        // and `/api/dashboards/uid/delonix-telemetry` answer 401, so the
        // dashboard this stack provisions could not be opened by the person it
        // was started for.
        let grafana = STACK_SERVICES
            .iter()
            .find(|s| s.container == "grafana")
            .expect("grafana is in the stack");
        assert!(
            grafana.env.contains(&"GF_AUTH_ANONYMOUS_ENABLED=true"),
            "without anonymous access the address printed by `up` leads to a login form: {:?}",
            grafana.env,
        );
        // Viewer and NOT Editor or Admin: a panel changed in the browser must
        // not become the truth, the provisioned file is — the same reason the
        // dashboard provider sets `allowUiUpdates: false`.
        assert!(
            grafana.env.contains(&"GF_AUTH_ANONYMOUS_ORG_ROLE=Viewer"),
            "anonymous access is READ access: {:?}",
            grafana.env,
        );
        for role in ["Editor", "Admin"] {
            assert!(
                !grafana
                    .env
                    .iter()
                    .any(|e| e == &format!("GF_AUTH_ANONYMOUS_ORG_ROLE={role}")),
                "{role} would let anyone who can reach the port rewrite the stack's dashboards",
            );
        }
    }

    #[test]
    fn up_ends_by_saying_where_to_look_and_nothing_to_type() {
        // The line exists because an engine that starts three containers and
        // says nothing leaves the operator to guess the port. It names the
        // dashboard this stack provisions, by its fixed uid, so the URL lands on
        // panels and not on an empty home page.
        let lines: Vec<String> = STACK_SERVICES.iter().filter_map(stack_open_line).collect();
        assert_eq!(
            lines.len(),
            1,
            "exactly one place to look: the two destinations answer with JSON — {lines:?}",
        );
        let line = &lines[0];
        assert!(
            line.contains(&format!("/d/{GRAFANA_DASHBOARD_UID}")),
            "the address has to land on the provisioned dashboard: {line}",
        );
        assert!(
            GRAFANA_DASHBOARD.contains(&format!("\"uid\": \"{GRAFANA_DASHBOARD_UID}\"")),
            "the uid in the URL is the uid in the dashboard, or the link 404s",
        );
        // No credential in the line, and none in the whole of `up`'s output:
        // there is none to print.
        for leak in ["admin", "password", "GF_SECURITY"] {
            assert!(
                !line.contains(leak),
                "a credential in the line is a credential in every handoff that pastes it: {line}",
            );
        }
    }

    #[test]
    fn every_panel_names_a_data_source_this_stack_provisions() {
        // A dashboard refers to a data source BY UID. A uid that no data source
        // declares gives a panel reading «Datasource not found», with Grafana
        // healthy and the dashboard present — exactly the quiet failure this ADR
        // exists to remove.
        let sources = config_of("grafana", "datasources/delonix.yaml");
        let mut panels = 0;
        for (_, rest) in GRAFANA_DASHBOARD.split_once("\"panels\"").into_iter() {
            for frag in rest.split("\"uid\": \"").skip(1) {
                let uid = frag.split('"').next().expect("a quoted uid");
                panels += 1;
                assert!(
                    sources.contains(&format!("uid: {uid}")),
                    "the dashboard names data source '{uid}', which no provisioned source \
                     declares: {sources}",
                );
            }
        }
        assert!(
            panels >= 2,
            "both destinations are looked at: {panels} panel(s)"
        );
    }

    #[test]
    fn the_only_scraped_target_is_the_collector_itself() {
        // Measured on 2026-12-19 with `scrape_configs: []`: the collector served
        // `otelcol_receiver_accepted_log_records` on :8888 the whole time and
        // nothing read it, so the dashboard panel that asks «did anything
        // arrive?» answered `success` with ZERO series — empty for ever, with
        // every component healthy. The target has to be the collector's own
        // container name and metrics port, which the renderer takes from these
        // same two constants: a literal that drifted from them would scrape
        // nothing and say nothing.
        let cfg = config_of("prometheus", "prometheus.yml");
        assert!(
            cfg.contains(&format!("'{COLLECTOR_CONTAINER}:{COLLECTOR_METRICS_PORT}'")),
            "the scrape target has to be the collector this engine actually starts \
             ({COLLECTOR_CONTAINER}:{COLLECTOR_METRICS_PORT}): {cfg}",
        );
        // Exactly one: this instance is a remote-write destination, not a
        // discovery engine. A second target would be a workload Prometheus went
        // looking for behind the document's back.
        assert_eq!(
            cfg.matches("targets:").count(),
            1,
            "the collector writes workload metrics; Prometheus goes looking for nothing else: \
             {cfg}",
        );
    }

    #[test]
    fn every_metric_panel_asks_for_a_counter_that_was_measured_to_exist() {
        // The defect this test was written for: the first dashboard asked for
        // `otelcol_receiver_accepted_spans`, which the pinned collector never
        // serves for a document carrying Logs and Metrics — the panel read «No
        // data» for ever, indistinguishable from a broken one. Measured on
        // 2026-12-19: 20 metric names before anything was sent (no receiver
        // counter among them), 35 after the canary, and `*_spans` in neither.
        let scrape = config_of("prometheus", "prometheus.yml");
        assert!(
            scrape.contains("job_name"),
            "the collector's counters reach Prometheus by being scraped, not by remote write: \
             {scrape}",
        );
        let mut asked = 0;
        for frag in GRAFANA_DASHBOARD.split("\"expr\": \"").skip(1) {
            let expr = frag.split('"').next().expect("a quoted expression");
            if !expr.starts_with("otelcol_") {
                continue; // a Loki selector, checked by its own test
            }
            asked += 1;
            assert!(
                COLLECTOR_COUNTERS.contains(&expr),
                "the dashboard asks for '{expr}', which this collector was not measured to serve: \
                 a panel nobody can tell apart from a broken one",
            );
        }
        assert!(asked >= 4, "the panels ask for counters at all: {asked}");
        // What arrived AND what was lost. A dashboard that only shows arrivals
        // cannot answer the question D5's canary exists for, and `refused` is
        // how a record disappears with every container reporting healthy.
        for needed in [
            "otelcol_receiver_accepted_log_records",
            "otelcol_exporter_sent_log_records",
            "otelcol_receiver_refused_log_records",
        ] {
            assert!(
                GRAFANA_DASHBOARD.contains(needed),
                "the dashboard stopped asking for '{needed}'",
            );
        }
    }

    #[test]
    fn the_dashboard_provider_reads_where_the_dashboard_is_written() {
        // The provider's `path` is read INSIDE the container, so it has to be
        // the mount point plus the directory the JSON is written into. Measured
        // on 2026-12-19: a provider pointing at a directory with no `*.json` in
        // it leaves Grafana healthy, the folder created and empty, and nothing
        // in the log loud enough to notice.
        let grafana = STACK_SERVICES
            .iter()
            .find(|s| s.container == "grafana")
            .expect("grafana is in the stack");
        let provider = config_of("grafana", "dashboards/delonix.yaml");
        let dir = grafana
            .config
            .iter()
            .find(|(rel, _)| rel.ends_with(".json"))
            .map(|(rel, _)| {
                let (dir, _) = rel
                    .rsplit_once('/')
                    .expect("the dashboard lives in a directory");
                format!("{}/{dir}", grafana.config_mount)
            })
            .expect("the stack ships a dashboard");
        assert!(
            provider.contains(&format!("path: {dir}")),
            "the provider has to read the directory the dashboard is mounted into ({dir}): \
             {provider}",
        );
        // Not the data volume: `down` deliberately keeps that, so a dashboard
        // written there would outlive the engine version that shipped it, and
        // `can_keep_service` would never see it change.
        assert!(
            !provider.contains(&format!("path: {}", grafana.data_mount)),
            "the dashboard is part of what this engine ships, not of what the stack collected: \
             {provider}",
        );
        assert!(
            provider.contains("allowUiUpdates: false"),
            "a panel edited in the browser must not become the truth: {provider}",
        );
    }

    #[test]
    fn a_configuration_path_with_a_directory_is_mounted_where_the_service_reads_it() {
        // Grafana reads provisioning from `<dir>/datasources/*.yaml`, so its
        // configuration paths are PATHS and not bare names. Measured on
        // 2026-12-19: with a binary that lacked the `create_dir_all` for the
        // parent, `up` died on the atomic write AFTER two destinations were
        // already running.
        let grafana = STACK_SERVICES
            .iter()
            .find(|s| s.container == "grafana")
            .expect("grafana is in the stack");
        assert!(
            grafana.config.iter().all(|(rel, _)| rel.contains('/')),
            "grafana's provisioning lives under directories Grafana scans: {:?}",
            grafana.config,
        );
        for s in STACK_SERVICES {
            assert!(
                !s.config.is_empty(),
                "'{}' has no configuration",
                s.container
            );
            for (rel, _) in s.config {
                assert!(
                    !rel.starts_with('/') && !rel.contains(".."),
                    "'{}': the configuration path is relative to the service's own directory and \
                     must not climb out of it: {rel}",
                    s.container,
                );
            }
        }
    }

    #[test]
    fn the_loki_configuration_carries_the_four_things_that_were_measured_to_matter() {
        let cfg = config_of("loki", "config.yaml");
        for (needle, why) in [
            ("schema: v13", "the only schema 3.3.2 indexes into"),
            ("store: tsdb", "the index this schema needs"),
            (
                "allow_structured_metadata: true",
                "without it the OTLP attributes — the canary's own among them — are refused at \
                 ingestion",
            ),
            (
                "reject_old_samples: false",
                "a canary is stamped by the sender, and a node behind Loki's clock would have its \
                 record dropped while every hop reported success",
            ),
        ] {
            assert!(
                cfg.contains(needle),
                "loki's configuration lost '{needle}' — {why}",
            );
        }
    }

    #[test]
    fn prometheus_is_started_with_the_receiver_the_renderer_writes_to() {
        // Measured in BOTH directions on 2026-12-19 against the pinned image:
        // without the flag `POST /api/v1/write` answers 404 and says
        // «remote write receiver needs to be enabled with
        // --web.enable-remote-write-receiver»; with it, 400 on an empty body,
        // because the route exists and is trying to decompress. The control is
        // a 404 on a route that does not exist.
        let p = STACK_SERVICES
            .iter()
            .find(|s| s.container == "prometheus")
            .expect("prometheus is in the stack");
        assert!(
            p.command.contains(&"--web.enable-remote-write-receiver"),
            "the exporter of the D4 table is `prometheus_remote_write`: without this flag the \
             collector's every write is a 404 and `status` still counts them as sent",
        );
    }

    #[test]
    fn every_service_publishes_the_port_its_readiness_probe_asks() {
        // The probe goes through the published loopback port, which means a
        // stack that reports `ready` is a stack the HOST can see. Rootless, the
        // bridge lives in a user namespace the CLI cannot route into — a probe
        // aimed inside the network would have reported nothing, exactly as the
        // collector's own `/metrics` did before #1620 published it.
        // Over every service this command can start, the opt-in's included, and
        // `filter_map` rather than `unwrap`: Mongo HAS no path, which is a
        // separate rule measured by
        // `a_service_with_nothing_to_ask_is_not_reported_ready`.
        for s in all_stack_services() {
            if let Some(path) = s.ready_path {
                assert!(
                    path.starts_with('/'),
                    "'{}': the readiness path is a URL path: {path}",
                    s.container,
                );
            }
            assert!(s.port > 0, "'{}' has no port to publish", s.container);
        }
    }

    #[test]
    fn the_stack_collects_itself_by_the_label_it_puts_on_its_own_containers() {
        // The default source is the stack itself, and that only resolves if the
        // containers carry the stack label `from.stack` matches on. Two
        // constants have to agree for `stack up` to collect anything at all,
        // and nothing else in the code says so.
        assert_eq!(
            STACK_NETWORK, "delonix-telemetry",
            "the network name is also the stack name the document names"
        );
        assert_ne!(
            super::super::reconcile::STACK_LABEL,
            STACK_OWNER_LABEL,
            "the ownership label and the stack label are different questions: one says «this is \
             mine to replace», the other says «collect me»",
        );
    }

    #[test]
    fn a_second_up_does_not_create_the_input_twice() {
        let listed = serde_json::json!({"inputs": [
            {"title": "something else"},
            {"title": GRAYLOG_INPUT_TITLE},
        ]});
        assert!(graylog_input_present(&listed));
        assert!(!graylog_input_present(&serde_json::json!({"inputs": []})));
        assert!(
            !graylog_input_present(&serde_json::json!({"inputs": [{"title": "delonix-otlp-2"}]})),
            "matched by the exact title, not by a prefix",
        );
        assert!(
            !graylog_input_present(&serde_json::json!({})),
            "an answer with no `inputs` at all is not an answer that HAS ours",
        );
    }

    #[test]
    fn a_service_with_nothing_to_ask_is_not_reported_ready() {
        // The live run of 2026-12-19 printed `opensearch  Failed(1)  ready`,
        // because the first version of this answered `Ready::Yes` whenever
        // there was no probe. A dead container reported as ready is the exact
        // silent success this ADR exists to remove — found by running it, not
        // by reading it.
        let mongo = GRAYLOG_SERVICES
            .iter()
            .find(|s| s.container == "mongo")
            .expect("mongo is in the opt-in");
        assert!(mongo.ready_path.is_none(), "mongo publishes no HTTP");
        let row = stack_state_of(
            mongo,
            Some("Failed(1)"),
            &Ready::NoAnswer("nothing to ask".to_string()),
        );
        assert_ne!(
            row.ready, "ready",
            "a failed container is not ready: {row:?}"
        );
        assert_eq!(row.state, "Failed(1)");
        // And it is not accused of silence either: nobody asked it anything.
        assert_eq!(row.ready, "not asked", "{row:?}");
        let answered_nothing = stack_state_of(
            mongo,
            Some("Running"),
            &Ready::NoAnswer("connection refused".to_string()),
        );
        assert_eq!(
            answered_nothing.ready, "not answering",
            "a service that WAS asked and said nothing is a different fact",
        );
    }

    #[test]
    fn down_and_status_see_the_opt_in_even_when_the_flag_is_not_given() {
        // A `stack down` that only looked at the services named on its own
        // command line would leave 2.5 GiB of Graylog running and print `ok`,
        // which is the exact shape of silent success this ADR exists to remove.
        // Ownership is decided by the label, not by a flag.
        let all: Vec<&str> = all_stack_services().iter().map(|s| s.container).collect();
        for name in [
            "mongo",
            "opensearch",
            "graylog",
            "loki",
            "prometheus",
            "grafana",
        ] {
            assert!(
                all.contains(&name),
                "`down` would leave '{name}' running: {all:?}"
            );
        }
    }

    #[test]
    fn graylog_is_asked_where_it_answers_without_a_credential() {
        // Measured on 2026-12-19: `/api/system/lbstatus` answers 200 `ALIVE`
        // with NO credential, while `/api/system` answers 401. A probe aimed at
        // the second would read 401 until the budget ran out and then report a
        // Graylog that was serving as one that never started.
        let g = GRAYLOG_SERVICES
            .iter()
            .find(|s| s.container == "graylog")
            .expect("graylog is in the opt-in");
        assert_eq!(g.ready_path, Some("/api/system/lbstatus"));
        // And the port it RECEIVES on is not the port it is ASKED on.
        assert_eq!(g.port, 9000);
        assert_eq!(
            g.destination.expect("a destination").port,
            GRAYLOG_OTLP_PORT
        );
        assert!(
            !g.extra_ports.contains(&GRAYLOG_OTLP_PORT),
            "publishing it takes the collector's own 127.0.0.1:4317 — measured: the collector then \
             died without writing a line and `up` still reported five services ready",
        );
    }

    #[test]
    fn no_service_claims_a_loopback_port_the_collector_already_publishes() {
        // THE defect the live run of 2026-12-19 found. Graylog's OTLP port is
        // 4317, and so is the collector's: publishing both put two containers on
        // one host port, the collector died with no log at all, and `stack up`
        // printed five services `ready` over a dead collector. Rootless, the
        // engine's forwarder is what fails, which is why there was nothing in
        // the container's log to read.
        let collector = [OTLP_GRPC_PORT, OTLP_HTTP_PORT, COLLECTOR_METRICS_PORT];
        let mut seen: Vec<(u16, &str)> = collector.iter().map(|p| (*p, "otel")).collect();
        for s in all_stack_services() {
            let published: Vec<u16> = std::iter::once(s.port)
                .filter(|_| s.ready_path.is_some() || s.destination.is_some())
                .chain(s.extra_ports.iter().copied())
                .collect();
            for p in published {
                if let Some((_, owner)) = seen.iter().find(|(q, _)| *q == p) {
                    panic!(
                        "'{}' publishes 127.0.0.1:{p}, which '{owner}' already publishes — two \
                         containers cannot hold one host port, and the one that loses dies \
                         without a log",
                        s.container,
                    );
                }
                seen.push((p, s.container));
            }
        }
    }

    #[test]
    fn opensearch_does_not_run_as_root_and_everything_else_does() {
        // Measured on 2026-12-19, through the engine, in the live run that
        // earned this: as uid 0 the image prints «OpenSearch cannot run as
        // root. Please start your container as another user.» and exits —
        // eleven times, because `restart: always` kept trying. F5a runs every
        // service as 0:0 for a measured reason of its own (the bind-mounted
        // data directory belongs to the engine's owner), so the two constraints
        // collide and only this service gets the exception.
        let os = GRAYLOG_SERVICES
            .iter()
            .find(|s| s.container == "opensearch")
            .expect("opensearch is in the opt-in");
        assert_eq!(os.user, None, "as root it exits before it starts");
        for s in all_stack_services() {
            if s.container == "opensearch" {
                continue;
            }
            assert_eq!(
                s.user,
                Some("0:0"),
                "'{}': the data directory belongs to the engine's owner",
                s.container,
            );
        }
    }

    #[test]
    fn opensearch_is_refused_before_anything_is_pulled_when_the_sysctl_is_low() {
        // Measured: the Linux default is 65530 and OpenSearch dies inside a
        // container with a Java exception. Refusing first is the rule #1623
        // wrote into `up` — 2.3 GB of images and three containers is the worst
        // possible way to learn about a sysctl.
        let err = max_map_count_ok(&|| Some(65_530)).expect_err("below the floor");
        assert!(err.contains("65530") && err.contains("262144"), "{err}");
        assert!(
            err.contains("sysctl -w vm.max_map_count=262144"),
            "the refusal has to carry the command that fixes it — rootless cannot raise it: {err}",
        );
        assert!(
            max_map_count_ok(&|| Some(262_144)).is_ok(),
            "exactly the floor is enough"
        );
        assert!(max_map_count_ok(&|| Some(1_048_576)).is_ok());
        assert!(
            max_map_count_ok(&|| None).is_ok(),
            "a kernel that does not publish the knob is not a kernel known to be below it — \
             refusing on absence would block a machine that works",
        );
    }

    #[test]
    fn opensearch_is_waited_for_so_its_failure_is_not_blamed_on_graylog() {
        // The whole cost of not asking, measured: `up` started OpenSearch, went
        // straight on, and spent Graylog's entire 300 s budget on a Graylog that
        // could never answer — 18m42s in all, and the error named Graylog for a
        // failure one layer below it.
        let with = stack_services(&["graylog".to_string()]).expect("the opt-in");
        let os = with
            .iter()
            .find(|s| s.container == "opensearch")
            .expect("in the opt-in");
        assert_eq!(
            os.ready_path,
            Some("/"),
            "OpenSearch answers 200 on `/` once the node is up, measured at 37 s on a warm image",
        );
        let asked: Vec<&str> = with
            .iter()
            .filter(|s| s.ready_path.is_some())
            .map(|s| s.container)
            .collect();
        assert_eq!(
            asked,
            vec!["opensearch", "graylog", "loki", "prometheus", "grafana"],
            "every service that HAS an endpoint is asked, and in start order",
        );
    }

    #[test]
    fn the_opt_ins_memory_is_pinned_where_the_decision_assumed_it() {
        // D7 says it in words: left alone the JVM sizes itself from the RAM it
        // can see, so the 2.42 GiB the owner decided against is the best
        // CONFIGURED case. Unpinned, OpenSearch alone would reserve several GiB
        // on a 16 GB laptop and the opt-in would cost far more than the ADR says.
        let os = GRAYLOG_SERVICES
            .iter()
            .find(|s| s.container == "opensearch")
            .expect("opensearch is in the opt-in");
        let env: std::collections::HashMap<&str, &str> = os
            .env
            .iter()
            .map(|e| e.split_once('=').expect("env is KEY=VALUE"))
            .collect();
        assert_eq!(env.get("OPENSEARCH_JAVA_OPTS"), Some(&"-Xms1g -Xmx1g"));
        // And the two switches measured on 2026-12-19: without them the image's
        // entrypoint runs the demo-configuration installer and QUITS, asking for
        // OPENSEARCH_INITIAL_ADMIN_PASSWORD, before OpenSearch ever starts.
        assert_eq!(env.get("DISABLE_SECURITY_PLUGIN"), Some(&"true"));
        assert_eq!(env.get("DISABLE_INSTALL_DEMO_CONFIG"), Some(&"true"));
    }

    #[test]
    fn the_opt_in_starts_graylogs_storage_before_graylog() {
        let with = stack_services(&["graylog".to_string()]).expect("the opt-in");
        let order: Vec<&str> = with.iter().map(|s| s.container).collect();
        assert_eq!(
            order,
            vec![
                "mongo",
                "opensearch",
                "graylog",
                "loki",
                "prometheus",
                "grafana"
            ],
            "`up` starts them in this order, and Graylog cannot answer `ALIVE` before Mongo and \
             OpenSearch answer IT — measured: OpenSearch 200 in 37 s, Graylog 23 s after that",
        );
        assert_eq!(
            stack_services(&[])
                .expect("the default")
                .iter()
                .map(|s| s.container)
                .collect::<Vec<_>>(),
            vec!["loki", "prometheus", "grafana"],
            "and without the flag the ~2.5 GiB stays off: the owner's decision of 2026-12-18",
        );
    }

    #[test]
    fn the_otlp_input_carries_the_field_the_api_calls_optional() {
        // THE measurement of this slice. `GET …/inputs/types/…OTelGrpcInput`
        // declares `insecure` optional with a default of `true`, and a POST
        // without it is refused — HTTP 400 «Missing or invalid input
        // configuration.», the same opaque message a missing MANDATORY field
        // earns. Bisected on 2026-12-19 against the pinned `graylog:7.2`:
        // the three mandatory fields 400; plus `insecure` 201; plus the empty
        // `tls_*` and no `insecure` 400 again.
        let body = graylog_input_body();
        let cfg = &body["configuration"];
        assert_eq!(cfg["insecure"], serde_json::json!(true), "{body}");
        for field in ["bind_address", "port", "max_inbound_msg_size"] {
            assert!(
                !cfg[field].is_null(),
                "the mandatory '{field}' is missing: {body}"
            );
        }
        assert_eq!(cfg["port"], serde_json::json!(GRAYLOG_OTLP_PORT));
        assert_eq!(body["type"], serde_json::json!(GRAYLOG_INPUT_TYPE));
        assert_eq!(body["global"], serde_json::json!(true));
    }

    #[test]
    fn the_storage_of_the_opt_in_is_not_a_destination() {
        // OpenSearch and Mongo are Graylog's storage. Naming either as a
        // destination would put it in `--to`, and the renderer would be handed a
        // kind the D4 table does not have.
        for name in ["mongo", "opensearch"] {
            let s = GRAYLOG_SERVICES
                .iter()
                .find(|s| s.container == name)
                .expect("in the opt-in");
            assert!(
                s.destination.is_none(),
                "'{name}' is storage, not a destination"
            );
            assert!(
                s.ready_path.is_none() || name != "mongo",
                "mongo publishes no HTTP of its own",
            );
        }
    }

    #[test]
    fn with_refuses_a_name_it_does_not_know_and_says_what_it_does_know() {
        let err = match stack_services(&["tempo".to_string()]) {
            Err(e) => e,
            Ok(_) => panic!("tempo is not built"),
        };
        assert!(err.contains("knows only 'graylog'"), "{err}");
        // Tempo is the one a person WILL try next: the ADR pins it and D5 read a
        // span back from it. «unknown value» would not say that it is pinned and
        // simply not wired into this command yet. Grafana was in this message
        // until F5b put it in the default stack — a refusal that still named it
        // would send the operator hunting for a flag for something they have.
        assert!(
            err.contains("Tempo is pinned") && err.contains("telemetry up"),
            "the refusal has to say where the pinned-but-unwired components stand, and what to do \
             instead: {err}"
        );
        assert!(
            stack_services(&[]).is_ok() && stack_services(&["graylog".to_string()]).is_ok(),
            "the two it does know"
        );
    }

    #[test]
    fn the_two_secrets_of_the_table_are_the_two_consts() {
        // `env` is a list of `KEY=VALUE` literals and `concat!` does not take a
        // const, so the bytes appear twice. This is what keeps them the same
        // bytes: change one and the other is wrong, loudly, here.
        let env: Vec<&str> = GRAYLOG_SERVICES
            .iter()
            .find(|s| s.container == "graylog")
            .expect("graylog is in the opt-in")
            .env
            .to_vec();
        for (key, value) in [
            ("GRAYLOG_PASSWORD_SECRET", GRAYLOG_PASSWORD_SECRET),
            ("GRAYLOG_ROOT_PASSWORD_SHA2", GRAYLOG_ROOT_PASSWORD_SHA2),
        ] {
            assert!(
                env.contains(&format!("{key}={value}").as_str()),
                "'{key}' in the table is not the const any more: {env:?}",
            );
        }
    }
}
