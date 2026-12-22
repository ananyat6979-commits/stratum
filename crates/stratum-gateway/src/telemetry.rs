//! Structured telemetry initialization for stratum-gateway.
//!
//! Writes JSON log events to stdout. Field names start with `stratum.`.
//! Nothing is exported to a collector.

use tracing_subscriber::{fmt, layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

/// Initialize the tracing subscriber for this process.
///
/// Call exactly once at process startup, before any spans are created.
/// Subsequent calls are no-ops (tracing-subscriber's set_global_default
/// returns an error if called twice, which we swallow intentionally --
/// test harnesses may call init_telemetry in each test, and that's fine).
///
/// Log level is controlled by RUST_LOG environment variable:
///   RUST_LOG=stratum_gateway=debug,info   (default: info)
pub fn init_telemetry() {
    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    // JSON format: machine-parseable, Loki-compatible, OTel-compatible.
    // When switching to OTLP export, remove this layer and add the
    // opentelemetry tracing layer instead. Span field names stay the same.
    let fmt_layer = fmt::layer()
        .json()
        .with_current_span(true)
        .with_span_list(true)
        .with_target(true)
        .with_thread_ids(false) // not useful without NUMA context
        .with_file(false); // path info is noise in production logs

    // Intentionally ignore the error: if a subscriber is already set
    // (e.g., in tests), we don't need another one.
    let _ = tracing_subscriber::registry()
        .with(env_filter)
        .with(fmt_layer)
        .try_init();
}
