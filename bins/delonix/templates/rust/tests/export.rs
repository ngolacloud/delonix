//! What the exporter is for: the id a client is given is the id of the span
//! that left the process, and the id on the log line of that same request. An
//! operator who has one of the three can find the other two; that, and not the
//! presence of a dependency, is what "the app exports" has to mean.
//!
//! The spans are read from an in-memory exporter instead of a collector, so the
//! test proves the wiring (middleware → span → exported span) with nothing
//! listening anywhere.

mod common;

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::Request;
use common::state;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};
use tower::ServiceExt;
use tracing_subscriber::layer::SubscriberExt;

use __MODULE__::httpapi::router;

/// A `MakeWriter` that keeps every line in memory.
#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Buffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buffer {
    type Writer = Buffer;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[test]
fn the_trace_id_the_client_is_given_is_the_id_of_the_exported_span() {
    let exporter = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(exporter.clone())
        .build();
    let logs = Buffer::default();

    // The same two layers `main` installs: the OpenTelemetry one, and the JSON
    // log. A current-thread runtime, so the request is handled on the thread
    // the subscriber is the default for.
    let subscriber = tracing_subscriber::registry()
        .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("test")))
        .with(
            tracing_subscriber::fmt::layer()
                .json()
                .with_current_span(true)
                .with_span_list(false)
                .flatten_event(true)
                .with_writer(logs.clone()),
        );
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let trace_id = tracing::subscriber::with_default(subscriber, || {
        rt.block_on(async {
            let resp = router(state(false, None))
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/notes")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), 200);
            resp.headers()
                .get("x-trace-id")
                .unwrap()
                .to_str()
                .unwrap()
                .to_string()
        })
    });

    provider.force_flush().unwrap();
    let spans = exporter.get_finished_spans().unwrap();
    assert!(!spans.is_empty(), "nothing was exported");
    assert!(
        spans
            .iter()
            .any(|s| s.span_context.trace_id().to_string() == trace_id),
        "the exported spans carry {:?}, the client was given {trace_id}",
        spans
            .iter()
            .map(|s| s.span_context.trace_id().to_string())
            .collect::<Vec<_>>()
    );

    // ...and the access log line, the one an operator greps, carries it too.
    let logged = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    let access = logged
        .lines()
        .find(|l| l.contains("\"message\":\"request\""))
        .unwrap_or_else(|| panic!("no access log line in {logged}"));
    assert!(
        access.contains(&format!("\"trace_id\":\"{trace_id}\"")),
        "the access log line does not carry the trace id: {access}"
    );
}
