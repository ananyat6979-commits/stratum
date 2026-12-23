//! Structured telemetry initialization for stratum-gateway.
//!
//! Writes JSON log events to stdout. Field names start with `stratum.`.
//! Spans are also exported over OTLP when `OTEL_EXPORTER_OTLP_ENDPOINT` is set,
//! for example to `http://127.0.0.1:4318`. The W3C `traceparent` header joins
//! a caller's trace to the gateway's and is passed on to the worker.

use axum::http::HeaderMap;
use opentelemetry::{global, trace::TracerProvider};
use opentelemetry_http::{HeaderExtractor, HeaderInjector};
use opentelemetry_sdk::{propagation::TraceContextPropagator, trace::SdkTracerProvider, Resource};
use tracing::Span;
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::{fmt, layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

/// Make `span` a child of the caller's span, if the caller sent one.
pub fn continue_trace(span: &Span, headers: &HeaderMap) {
    let parent = global::get_text_map_propagator(|p| p.extract(&HeaderExtractor(headers)));
    // Fails only when tracing is off, and then there is nothing to join.
    let _ = span.set_parent(parent);
}

/// Write the current span's identity into headers for the next service.
pub fn inject_trace_context(headers: &mut HeaderMap) {
    let context = Span::current().context();
    global::get_text_map_propagator(|p| p.inject_context(&context, &mut HeaderInjector(headers)));
}

/// Build the OTLP exporter, or `None` when no endpoint is configured.
fn tracer_provider() -> Option<SdkTracerProvider> {
    std::env::var_os("OTEL_EXPORTER_OTLP_ENDPOINT")?;
    let exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .build()
        .expect("OTEL_EXPORTER_OTLP_ENDPOINT must be a valid URL");
    let resource = Resource::builder()
        .with_service_name("stratum-gateway")
        .build();
    Some(
        SdkTracerProvider::builder()
            .with_batch_exporter(exporter)
            .with_resource(resource)
            .build(),
    )
}

/// Initialize the tracing subscriber for this process.
///
/// Call exactly once at process startup, before any spans are created.
/// Subsequent calls are no-ops (tracing-subscriber's set_global_default
/// returns an error if called twice, which we swallow intentionally --
/// test harnesses may call init_telemetry in each test, and that's fine).
///
/// Log level is controlled by RUST_LOG environment variable:
///   RUST_LOG=stratum_gateway=debug,info   (default: info)
///
/// Returns the exporter, if there is one, so the caller can flush it on exit.
pub fn init_telemetry() -> Option<SdkTracerProvider> {
    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    // JSON format: machine-parseable and Loki-compatible.
    let fmt_layer = fmt::layer()
        .json()
        .with_current_span(true)
        .with_span_list(true)
        .with_target(true)
        .with_thread_ids(false) // not useful without NUMA context
        .with_file(false); // path info is noise in production logs

    global::set_text_map_propagator(TraceContextPropagator::new());
    let provider = tracer_provider();
    let export_layer = provider
        .as_ref()
        .map(|p| tracing_opentelemetry::layer().with_tracer(p.tracer("stratum-gateway")));

    // Intentionally ignore the error: if a subscriber is already set
    // (e.g., in tests), we don't need another one.
    let _ = tracing_subscriber::registry()
        .with(env_filter)
        .with(fmt_layer)
        .with(export_layer)
        .try_init();
    provider
}
