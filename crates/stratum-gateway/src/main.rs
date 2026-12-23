//! stratum-gateway binary entrypoint.
//!
//! Binds the Axum router built in `ingress.rs` to a TCP listener and
//! serves it. There is no config file. `GET /health` answers while the process
//! runs, and a termination signal lets requests in progress finish. If the event
//! log can no longer be written, the process stops by itself in the same way, so
//! that whatever supervises it starts it again and reopens the log.
//!
//! `stratum-gateway healthcheck` asks a gateway on this machine whether it is up.
//! `stratum-gateway drain worker-0` makes it send no new requests to that worker,
//! and returns once the worker has finished the others and can be restarted.
//! `stratum-gateway resume worker-0` ends that.
//!
//! # Configuration via environment variables
//!
//! `STRATUM_ROUTING_STRATEGY` (default `semantic`): `semantic` uses
//! `AppState::with_semantic_router`; `round_robin` uses `AppState::new`.
//! Exists so the SAME binary can be launched twice, with different
//! strategies, for a benchmark that compares them under matched
//! conditions, see `benchmarks/scenarios/semantic_vs_round_robin.yaml`.
//! Not a production feature flag: the production default (no env var
//! set) is still `semantic`, with the safe-fallback behavior described
//! below.
//!
//! `STRATUM_CACHE_ORACLE_URL` (default `http://127.0.0.1:8001`): only
//! consulted when strategy=semantic. The gateway registers its own workers
//! there, so worker URLs must be reachable from the oracle too. Safe even when cache-oracle isn't
//! running, `HttpSignalsProvider`'s staleness handling degrades to
//! neutral/unwarmed signals when the oracle is unreachable, at which
//! point SemanticRouter's own pre-warmup fallback balances load, an
//! already-tested path (see
//! `pre_warmup_fallback_distributes_evenly_across_workers` in
//! stratum-router).
//!
//! `STRATUM_BIND_ADDRESS` (default `127.0.0.1`): the gateway does not check
//! tokens, so give it another address only on a private network.
//!
//! `STRATUM_GATEWAY_PORT` (default `8080`), `STRATUM_EVENT_LOG_PATH`
//! (default `gateway_event_log.redb`), `STRATUM_WORKER_0_URL` (default
//! `http://127.0.0.1:11434`): exist so the same binary can run as two
//! independent instances side by side (one per strategy) without
//! colliding on port or event log file, two processes opening the
//! same redb path concurrently fails; this project hit that exact
//! DatabaseAlreadyOpen error once already, in stratum-gateway's own
//! test suite, before tests were given per-call unique paths.
//!
//! `OTEL_EXPORTER_OTLP_ENDPOINT` (unset by default): where to send traces, for
//! example `http://127.0.0.1:4318`. `GET /metrics` serves Prometheus metrics.
//!
//! `STRATUM_NODE_ID` (default `gateway-node-0`): recorded in every event this
//! gateway logs. Give each instance its own so their logs can be told apart.
//!
//! `STRATUM_MAX_IN_FLIGHT` (default 64): unfinished requests allowed per
//! worker under the semantic strategy. The best value is the number a worker
//! runs at once, because more would only queue there.
//!
//! `STRATUM_MAX_WAITING` (unset by default): when every worker is at that limit,
//! let this many requests per worker wait in line, oldest first. Requests beyond
//! that, or all of them if this is unset, get a 429.
//!
//! `STRATUM_STALL_SECONDS` (unset by default): under the semantic strategy, take
//! a worker out of rotation when it has unfinished requests and has sent no part
//! of any answer for this long. A worker is silent while it reads a prompt, so
//! this must exceed the longest time to a first token, which only the operator
//! knows.
//!
//! `STRATUM_EVENT_LOG_MAX_EVENTS` (unset by default): keep only this many events,
//! dropping the oldest, so that the log cannot fill the disk. A replay can then
//! only start at the oldest event that is left.
//!
//! `STRATUM_PREFIX_BLOCKS` (default 4096): 64-byte prompt blocks remembered per
//! worker under the semantic strategy. Set it near what the backend can cache.
//!
//! `STRATUM_WORKER_1_URL` (optional, no default, worker-0-only if
//! unset): registers a second worker alongside worker-0. Exists
//! specifically for benchmarking SemanticRouter's health tracking
//! (WorkerRegistry) against a realistic topology. A single-worker
//! deployment means that worker going Unavailable after repeated
//! dispatch failures empties the routable worker set entirely,
//! collapsing every subsequent request to a 503 ("no workers
//! available for routing") rather than the routing-overhead
//! measurement the benchmark is meant to isolate, this is exactly
//! what happened when semantic_vs_round_robin.yaml was first run
//! against a single deliberately-unreachable worker. With two workers,
//! one going Unavailable still leaves the other routable, so dispatch
//! is genuinely attempted on (nearly) every request, the way it would
//! be in any real multi-worker deployment.

use stratum_gateway::ingress::{build_router, AppState, DEFAULT_MAX_IN_FLIGHT_PER_WORKER};
use stratum_gateway::telemetry::init_telemetry;
use stratum_router::cache_hit_index::DEFAULT_MAX_BLOCKS;
use stratum_router::router::WorkerSpec;

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

/// Read a positive whole number, if the variable is set.
fn env_count(key: &str) -> Option<usize> {
    let value = std::env::var(key).ok()?;
    match value.parse() {
        Ok(count) if count > 0 => Some(count),
        _ => panic!("{key}={value} is not a positive whole number"),
    }
}

/// Ask the gateway on this machine something. For containers, whose image has no
/// shell or curl.
async fn ask(request: reqwest::RequestBuilder) -> std::process::ExitCode {
    match request.send().await.and_then(|r| r.error_for_status()) {
        Ok(_) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let port = env_or("STRATUM_GATEWAY_PORT", "8080");
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let own = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::builder().no_proxy().build();
    let client = client.expect("an HTTP client");
    match arguments.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => {}
        ["healthcheck"] => {
            let limit = std::time::Duration::from_secs(3);
            return ask(client.get(format!("{own}/health")).timeout(limit)).await;
        }
        [action @ ("drain" | "resume"), worker] => {
            return ask(client.post(format!("{own}/workers/{worker}/{action}"))).await;
        }
        _ => panic!("expected no arguments, healthcheck, drain WORKER or resume WORKER"),
    }
    let trace_exporter = init_telemetry();

    let strategy = env_or("STRATUM_ROUTING_STRATEGY", "semantic");
    let node_id = env_or("STRATUM_NODE_ID", "gateway-node-0");
    let event_log_path = env_or("STRATUM_EVENT_LOG_PATH", "gateway_event_log.redb");
    let worker_0_url = env_or("STRATUM_WORKER_0_URL", "http://127.0.0.1:11434");
    let cache_oracle_url = env_or("STRATUM_CACHE_ORACLE_URL", "http://127.0.0.1:8001");
    let bind_addr = format!("{}:{port}", env_or("STRATUM_BIND_ADDRESS", "127.0.0.1"));

    let mut workers = vec![WorkerSpec::new("worker-0", worker_0_url)];
    if let Ok(worker_1_url) = std::env::var("STRATUM_WORKER_1_URL") {
        println!("stratum-gateway: registering second worker at {worker_1_url}");
        workers.push(WorkerSpec::new("worker-1", worker_1_url));
    }

    let mut state = match strategy.as_str() {
        "round_robin" => {
            println!("stratum-gateway: routing strategy = round_robin");
            AppState::new(node_id, &event_log_path, workers)
        }
        "semantic" => {
            println!(
                "stratum-gateway: routing strategy = semantic (cache-oracle at {cache_oracle_url})"
            );
            println!(
                "  if cache-oracle isn't reachable there, each request goes to the \
                 worker with the shortest expected wait until it is"
            );
            AppState::with_prefix_blocks(
                node_id,
                &event_log_path,
                workers,
                cache_oracle_url,
                env_count("STRATUM_PREFIX_BLOCKS").unwrap_or(DEFAULT_MAX_BLOCKS),
            )
        }
        other => {
            panic!(
                "STRATUM_ROUTING_STRATEGY={other} is not recognized, expected \
                 \"semantic\" or \"round_robin\""
            );
        }
    };

    state.max_in_flight_per_worker =
        env_count("STRATUM_MAX_IN_FLIGHT").unwrap_or(DEFAULT_MAX_IN_FLIGHT_PER_WORKER);
    state.max_waiting_per_worker = env_count("STRATUM_MAX_WAITING").unwrap_or(0);
    if let Some(seconds) = env_count("STRATUM_STALL_SECONDS") {
        if let Some(registry) = &state.worker_registry {
            registry.set_stall_limit(std::time::Duration::from_secs(seconds as u64));
        }
    }
    if let Some(count) = env_count("STRATUM_EVENT_LOG_MAX_EVENTS") {
        let limited = state.event_log.keep_latest(count as u64);
        limited.expect("remove the oldest events");
    }

    let mut broken = state.broken.subscribe();
    let app = build_router(state);
    let listener = tokio::net::TcpListener::bind(bind_addr.as_str())
        .await
        .unwrap_or_else(|e| {
            panic!("failed to bind to {bind_addr}: is the port already in use? ({e})")
        });
    println!("stratum-gateway listening on http://{bind_addr}");
    println!("try: curl -X POST http://{bind_addr}/v1/chat/completions \\");
    println!(r#"       -H "Content-Type: application/json" \"#);
    println!(
        r#"       -d '{{"model":"phi3:mini","messages":[{{"role":"user","content":"hello"}}],"max_tokens":50}}'"#
    );
    let mut stop_when_broken = broken.clone();
    let stop = async move {
        tokio::select! {
            () = termination() => {}
            _ = stop_when_broken.wait_for(|broken| *broken) => {}
        }
    };
    let app = app.into_make_service_with_connect_info::<std::net::SocketAddr>();
    axum::serve(listener, app)
        .with_graceful_shutdown(stop)
        .await
        .expect("server error");
    if let Some(exporter) = trace_exporter {
        // Spans still in memory are lost if the collector is gone. Only say so.
        if let Err(e) = exporter.shutdown() {
            eprintln!("could not flush traces: {e}");
        }
    }
    if *broken.borrow_and_update() {
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}

/// Resolves on Ctrl-C, or on SIGTERM, which is how containers are stopped.
async fn termination() {
    let interrupt = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to listen for Ctrl-C");
    };
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("failed to listen for SIGTERM");
        tokio::select! {
            () = interrupt => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    interrupt.await;
}
