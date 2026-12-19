//! Distributed tracing, OpenTelemetry-compatible.
//!
//! Every request is given a W3C trace id (`telemetry::new_trace_id`) that the
//! HTTP middleware scopes for the duration of handling. Because the id lives in
//! a task-local, any work the request starts — a use case, an outbound webhook
//! delivery — can read it and carry it onward: the dispatcher sets a
//! `traceparent` header built from it, so the whole causal chain shares one
//! trace id, and so does every structured log line emitted while the scope is
//! active (`logging` records it on the request span).
//!
//! The ids are the W3C Trace Context shape (32-hex trace id, 16-hex span id),
//! so a collector or a downstream service reads them without translation.
//!
//! # Export
//!
//! Spans leave the process over OTLP/HTTP as soon as the standard
//! `OTEL_EXPORTER_OTLP_ENDPOINT` names a collector, and never otherwise
//! (`start_export`). There is no project-specific switch: the variables are the
//! ones every OpenTelemetry SDK reads, which is what `delonix init` wires into
//! `compose.yaml` and the chart's `values.yaml`, and `OTEL_SDK_DISABLED=true`
//! turns export off again. Export never blocks startup — the exporter connects
//! lazily on the first batch, so a collector that is down costs dropped
//! batches, not requests, and the SDK reports those drops as warnings on this
//! process's own log.
//!
//! With export on, the id a request is given (`span_trace_id`) IS the id of the
//! exported span, so one id finds the log line, the trace and anything the
//! request called. With export off there is no OpenTelemetry span context and
//! the service makes its own id: the logs still correlate with each other, there
//! is simply no trace to join them to.

use crate::notes::{hex, CreateInput, Note, NotesApi, NotesError, Page};
use async_trait::async_trait;
use std::sync::Arc;
use tracing::Instrument;

tokio::task_local! {
    static TRACE_ID: String;
}

/// A fresh 16-byte (32-hex) trace id.
pub fn new_trace_id() -> String {
    use std::io::Read;
    let mut b = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .expect("/dev/urandom");
    hex(&b)
}

/// The trace id of the current request, if one is in scope.
pub fn current_trace_id() -> Option<String> {
    TRACE_ID.try_with(|t| t.clone()).ok()
}

/// Runs `fut` with `trace_id` in scope, so `current_trace_id` returns it and
/// the request span carries it.
pub async fn with_trace<F, T>(trace_id: String, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    TRACE_ID.scope(trace_id, fut).await
}

/// Wraps the use cases with one span each, so a trace shows the business step
/// between the HTTP span and the calls it makes — without the `notes` package
/// importing any telemetry.
pub struct TracedNotes {
    inner: Arc<dyn NotesApi>,
}

impl TracedNotes {
    pub fn new(inner: Arc<dyn NotesApi>) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl NotesApi for TracedNotes {
    async fn create(&self, input: CreateInput) -> Result<Note, NotesError> {
        self.inner
            .create(input)
            .instrument(tracing::info_span!("notes.create"))
            .await
    }

    async fn get(&self, id: &str) -> Result<Note, NotesError> {
        self.inner
            .get(id)
            .instrument(tracing::info_span!("notes.get"))
            .await
    }

    async fn list(&self, offset: i64, limit: i64) -> Result<Page, NotesError> {
        self.inner
            .list(offset, limit)
            .instrument(tracing::info_span!("notes.list"))
            .await
    }
}

// ---- OTLP export (opt-in) --------------------------------------------------

use opentelemetry::trace::TraceContextExt;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry::KeyValue;
use opentelemetry_sdk::trace::SdkTracerProvider;
use opentelemetry_sdk::Resource;
use tracing_opentelemetry::OpenTelemetrySpanExt;

/// The endpoint variables the OTLP exporter reads, per-signal first, exactly as
/// every other OpenTelemetry SDK reads them.
const ENDPOINT_VARS: &[&str] = &[
    "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
    "OTEL_EXPORTER_OTLP_ENDPOINT",
];

/// Whether spans are to be exported: an endpoint is configured and the SDK is
/// not switched off. No project-specific knob — a deployment that sets the
/// standard variables gets export, and one that sets none gets none.
pub fn exporting(getenv: impl Fn(&str) -> Option<String>) -> bool {
    let set = |k: &str| getenv(k).map(|v| !v.trim().is_empty()).unwrap_or(false);
    if getenv("OTEL_SDK_DISABLED")
        .map(|v| v.trim().eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        return false;
    }
    ENDPOINT_VARS.iter().any(|k| set(k))
}

/// Whether `OTEL_RESOURCE_ATTRIBUTES` already carries `key`. The deployment's
/// own answer wins over anything this process could infer.
fn attribute_from_env(getenv: &impl Fn(&str) -> Option<String>, key: &str) -> bool {
    getenv("OTEL_RESOURCE_ATTRIBUTES")
        .unwrap_or_default()
        .split(',')
        .filter_map(|pair| pair.split_once('='))
        .any(|(k, _)| k.trim() == key)
}

/// The attributes this process adds to the resource, on top of whatever the
/// SDK's own environment detector already found.
///
/// `service.name` and `deployment.environment.name` are the DEPLOYMENT's answer,
/// not the build's: when the wiring that points the app at a collector also
/// names them (`OTEL_SERVICE_NAME`, `OTEL_RESOURCE_ATTRIBUTES`), that name wins
/// and this function adds nothing for it. Deriving them from `SERVICE_NAME` and
/// `APP_ENV` unconditionally would make a staging deployment call itself
/// production, because `APP_ENV` is the framework's mode (what the code turns
/// on) and not the environment the deployment runs in — two different axes, and
/// the chart's `values-staging.yaml` sets them separately.
fn fallback_attributes(
    getenv: &impl Fn(&str) -> Option<String>,
    service: &str,
    version: &str,
    env: &str,
) -> Vec<KeyValue> {
    let mut attrs = vec![KeyValue::new("service.version", version.to_string())];
    if !attribute_from_env(getenv, "deployment.environment.name") {
        attrs.push(KeyValue::new(
            "deployment.environment.name",
            env.to_string(),
        ));
    }
    if getenv("OTEL_SERVICE_NAME").is_none() && !attribute_from_env(getenv, "service.name") {
        attrs.push(KeyValue::new("service.name", service.to_string()));
    }
    attrs
}

/// The resource every exported span carries: what the environment says
/// (`Resource::builder` runs the SDK's own detectors) plus this process's
/// fallbacks for what it does not say.
fn resource(
    getenv: &impl Fn(&str) -> Option<String>,
    service: &str,
    version: &str,
    env: &str,
) -> Resource {
    Resource::builder()
        .with_attributes(fallback_attributes(getenv, service, version, env))
        .build()
}

/// The live export. Holding it keeps the batch processor alive; dropping it
/// without `shutdown` loses whatever had not been flushed yet.
pub struct Export {
    provider: SdkTracerProvider,
    service: String,
}

/// Starts the OTLP/HTTP span exporter when the environment asks for one.
///
/// `Ok(None)` is the ordinary case of a process with no collector: nothing is
/// exported and nothing fails. Startup is never blocked — the exporter connects
/// lazily on the first batch, so a collector that is down costs dropped batches,
/// not requests.
pub fn start_export(
    getenv: impl Fn(&str) -> Option<String>,
    service: &str,
    version: &str,
    env: &str,
) -> Result<Option<Export>, String> {
    if !exporting(&getenv) {
        return Ok(None);
    }
    let exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .build()
        .map_err(|e| e.to_string())?;
    let provider = SdkTracerProvider::builder()
        .with_resource(resource(&getenv, service, version, env))
        .with_batch_exporter(exporter)
        .build();
    // The global provider, so any library that asks for a tracer gets this one.
    opentelemetry::global::set_tracer_provider(provider.clone());
    Ok(Some(Export {
        provider,
        service: service.to_string(),
    }))
}

impl Export {
    /// The subscriber layer that turns this process's `tracing` spans into
    /// OpenTelemetry spans. `opentelemetry*` targets are filtered out of it: the
    /// SDK reports its own export failures through `tracing`, and feeding those
    /// back into the exporter would export the report of a failed export.
    pub fn layer(
        &self,
    ) -> Box<dyn tracing_subscriber::Layer<tracing_subscriber::Registry> + Send + Sync> {
        use tracing_subscriber::Layer as _;
        let tracer = self.provider.tracer(self.service.clone());
        Box::new(
            tracing_opentelemetry::layer()
                .with_tracer(tracer)
                .with_filter(tracing_subscriber::filter::filter_fn(|meta| {
                    !meta.target().starts_with("opentelemetry")
                })),
        )
    }

    /// Flushes what is queued and stops the batch processor. Blocking, and the
    /// last thing the process does, so a trace of the shutdown itself still
    /// leaves the box.
    pub fn shutdown(self) {
        if let Err(e) = self.provider.shutdown() {
            tracing::warn!(error = %e, "telemetry export shutdown");
        }
    }
}

/// The trace id OpenTelemetry gave `span`, when export is on.
///
/// `None` when there is no OpenTelemetry span context — no exporter, or a test
/// with no subscriber. The caller then makes its own id with `new_trace_id`:
/// the logs still correlate with each other, there is just no exported trace to
/// join them to.
pub fn span_trace_id(span: &tracing::Span) -> Option<String> {
    let context = span.context();
    let span_context = context.span().span_context().clone();
    span_context
        .is_valid()
        .then(|| span_context.trace_id().to_string())
}

#[cfg(test)]
mod export_tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k: &str| map.get(k).cloned()
    }

    #[test]
    fn export_is_off_until_an_endpoint_is_configured() {
        assert!(!exporting(env(&[])));
        assert!(!exporting(env(&[("OTEL_EXPORTER_OTLP_ENDPOINT", "   ")])));
        assert!(exporting(env(&[(
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            "http://otel.delonix.internal:4318"
        )])));
        assert!(exporting(env(&[(
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            "http://otel.delonix.internal:4318/v1/traces"
        )])));
    }

    #[test]
    fn otel_sdk_disabled_switches_export_off_with_the_endpoint_still_set() {
        assert!(!exporting(env(&[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://collector:4318"),
            ("OTEL_SDK_DISABLED", "TRUE"),
        ])));
    }

    /// `fallback_attributes` and not `resource`: the SDK's own environment
    /// detector reads the real process environment, which a test cannot set
    /// without racing every other test in the binary. What is this file's to
    /// get right is the DECISION of what to add, and that is this function.
    fn attrs(pairs: &[(&str, &str)], service: &str, env_name: &str) -> Vec<(String, String)> {
        fallback_attributes(&env(pairs), service, "1.2.3", env_name)
            .into_iter()
            .map(|kv| (kv.key.to_string(), kv.value.to_string()))
            .collect()
    }

    #[test]
    fn the_deployment_names_its_own_environment_and_app_env_does_not_override_it() {
        let got = attrs(
            &[(
                "OTEL_RESOURCE_ATTRIBUTES",
                "service.version=ignored,deployment.environment.name=staging",
            )],
            "service-from-the-config",
            "production",
        );
        assert!(
            !got.iter().any(|(k, _)| k == "deployment.environment.name"),
            "APP_ENV overrode the environment the deployment named: {got:?}"
        );
    }

    #[test]
    fn with_nothing_in_the_environment_the_process_names_itself() {
        let got = attrs(&[], "service-from-the-config", "production");
        assert!(
            got.contains(&("service.name".into(), "service-from-the-config".into())),
            "{got:?}"
        );
        assert!(
            got.contains(&("deployment.environment.name".into(), "production".into())),
            "{got:?}"
        );
        assert!(
            got.contains(&("service.version".into(), "1.2.3".into())),
            "{got:?}"
        );
    }

    #[test]
    fn otel_service_name_wins_over_the_configured_service_name() {
        let got = attrs(
            &[("OTEL_SERVICE_NAME", "named-by-the-deployment")],
            "service-from-the-config",
            "production",
        );
        assert!(
            !got.iter().any(|(k, _)| k == "service.name"),
            "SERVICE_NAME overrode OTEL_SERVICE_NAME: {got:?}"
        );
    }

    #[test]
    fn a_service_name_inside_the_resource_attributes_wins_too() {
        let got = attrs(
            &[("OTEL_RESOURCE_ATTRIBUTES", "service.name=named-there")],
            "service-from-the-config",
            "production",
        );
        assert!(
            !got.iter().any(|(k, _)| k == "service.name"),
            "SERVICE_NAME overrode OTEL_RESOURCE_ATTRIBUTES: {got:?}"
        );
    }

    #[test]
    fn no_span_context_no_trace_id() {
        // No subscriber in this test, so no OpenTelemetry span context exists.
        assert_eq!(span_trace_id(&tracing::Span::none()), None);
    }
}
