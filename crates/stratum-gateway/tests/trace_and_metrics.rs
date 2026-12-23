//! Alone in its own binary because tracing caches, for the whole process,
//! whether anyone listens to a span. Tests without a subscriber would race it.

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::routing::post;
use axum::Router;
use opentelemetry::trace::TracerProvider;
use stratum_gateway::ingress::{build_router, AppState};
use stratum_router::router::WorkerSpec;
use tower::ServiceExt;
use tracing_subscriber::layer::SubscriberExt;

#[tokio::test]
async fn a_request_keeps_the_callers_trace_and_is_counted() {
    let seen = Arc::new(Mutex::new(None));
    let seen_by_worker = Arc::clone(&seen);
    let worker_app = Router::new().route(
        "/api/generate",
        post(move |headers: HeaderMap| async move {
            *seen_by_worker.lock().unwrap() = headers.get("traceparent").cloned();
            r#"{"response":"hello","done":true}"#
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local worker fixture");
    let address = listener.local_addr().expect("worker fixture address");
    let worker = tokio::spawn(async move { axum::serve(listener, worker_app).await });

    opentelemetry::global::set_text_map_propagator(
        opentelemetry_sdk::propagation::TraceContextPropagator::new(),
    );
    let provider = opentelemetry_sdk::trace::SdkTracerProvider::default();
    let subscriber = tracing_subscriber::registry()
        .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("test")));
    let _default = tracing::subscriber::set_default(subscriber);

    let log_path = std::env::temp_dir().join(format!(
        "stratum-gateway-trace-{}.redb",
        uuid::Uuid::new_v4()
    ));
    let workers = vec![WorkerSpec::new("worker-0", format!("http://{address}"))];
    let state = AppState::new("test-node", log_path, workers);
    let app = build_router(state);
    let trace_id = "0af7651916cd43dd8448eb211c80319c";
    let caller = format!("00-{trace_id}-b7ad6b7169203331-01");
    let body = r#"{"model":"fixture","messages":[{"role":"user","content":"hi"}]}"#;
    let request = Request::post("/v1/chat/completions")
        .header("traceparent", &caller)
        .body(Body::from(body))
        .unwrap();
    let response = app.clone().oneshot(request).await.expect("response");
    assert_eq!(response.status(), StatusCode::OK);

    let passed_on = seen.lock().unwrap().clone().expect("worker got a trace");
    let passed_on = passed_on.to_str().unwrap();
    assert!(passed_on.contains(trace_id));
    assert_ne!(passed_on, caller, "the worker's parent is the gateway");

    let scrape = Request::get("/metrics").body(Body::empty()).unwrap();
    let reply = app.oneshot(scrape).await.expect("metrics");
    let text = axum::body::to_bytes(reply.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8(text.to_vec()).unwrap();
    assert!(text.contains("stratum_requests_total{status=\"200\"} 1"));
    assert!(text
        .contains("stratum_worker_dispatches_total{outcome=\"completed\",worker=\"worker-0\"} 1"));
    assert!(text.contains("stratum_first_token_seconds_count{worker=\"worker-0\"} 1"));
    assert!(text.contains("stratum_requests_waiting 0"));
    worker.abort();
}
