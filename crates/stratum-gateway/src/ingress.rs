//! HTTP ingress: the request pipeline that wires signing, SLA assignment,
//! rate limiting, and proto transcoding into a running Axum server.
//!
//! # Pipeline (strict order)
//! 1. Read raw body bytes (required before parsing, see ADR-003)
//! 2. Extract `Authorization` header
//! 3. Parse JSON body into [`crate::proto::OpenAiCompatRequest`]
//! 4. Assign SLA class from the auth header (via `proto::to_inference_request`,
//!    which internally calls `sla::assign_sla_class`)
//! 5. Check the rate limiter for that SLA class, reject with 429 if exhausted
//! 6. Build the `InferenceRequest` proto (signs `replay_key` from raw bytes)
//! 7. Choose a worker, or wait in line for one, and dispatch while the decision
//!    is written to the event log. If that worker fails, do the same once more
//!    with another. Reply once every decision is on disk, see ADR-017
//!
//! # Why raw bytes are read manually, not via Axum's `Json<T>` extractor
//! `Json<T>` parses and discards the raw bytes in one step. ADR-003 requires
//! `replay_key` to be signed from the exact bytes the client sent, so this
//! handler uses the `Bytes` extractor and parses manually with
//! `serde_json::from_slice`.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use axum::Router;
use prometheus::HistogramTimer;
use serde_json::json;
use tokio::sync::watch;
use tracing::Instrument;

use stratum_replay::event_log::AppendOnlyEventLog;
use stratum_router::backpressure::{BackpressureController, RouterSlaClass};
use stratum_router::cache_hit_index::DEFAULT_MAX_BLOCKS;
use stratum_router::http_signals_provider::HttpSignalsProvider;
use stratum_router::router::{
    route_and_reserve, RoundRobinRouter, RouterError, RouterStrategy, RoutingDecision, WorkerSpec,
};
use stratum_router::semantic_router::SemanticRouter;
use stratum_router::worker_registry::{InFlightGuard, WorkerEntry, WorkerRegistry};

use crate::line::{Line, Place};
use crate::metrics::{DispatchTimer, Metrics, RequestTimer};
use crate::proto::{
    seconds_per_token, to_inference_request, to_openai_completion, to_worker_payload,
    OpenAiCompatRequest,
};
use crate::rate_limit::RateLimiter;
use crate::sla::{assign_sla_class, SlaClass};
use crate::telemetry;

/// How often each worker is probed.
const PROBE_INTERVAL: Duration = Duration::from_secs(2);
/// A probe slower than this counts as no answer.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Workers tried for one request. A generation has no side effects, so sending
/// it to a second worker is safe. More tries would multiply load in an outage.
const MAX_ATTEMPTS: usize = 2;

/// Longest wait a refusal suggests, however long answers take at the moment.
const MAX_RETRY_AFTER_SECONDS: f64 = 60.0;

/// Unfinished requests allowed per worker unless the operator sets a limit.
/// This is a safety bound, not a tuned value. The useful limit depends on how
/// many requests the worker's backend runs at once.
pub const DEFAULT_MAX_IN_FLIGHT_PER_WORKER: usize = 64;

/// Probe every worker until the registry is dropped.
///
/// Any HTTP reply shows that the worker's server is alive. An Unavailable
/// worker comes back only once it completes a generation.
async fn probe_workers(
    registry: Weak<WorkerRegistry>,
    client: reqwest::Client,
    interval: Duration,
) {
    let mut probes = tokio::task::JoinSet::new();
    let mut probing = HashSet::new();
    loop {
        tokio::time::sleep(interval).await;
        while let Some(finished) = probes.try_join_next() {
            probing.remove(&finished.expect("a probe must not panic"));
        }
        // Do not keep the registry alive across a network wait.
        let Some(workers) = registry.upgrade().map(|r| r.all_workers()) else {
            return;
        };
        for entry in workers {
            // A hung worker holds its probe for minutes, which must not delay the others.
            if !probing.insert(entry.spec.worker_id.clone()) {
                continue;
            }
            let (registry, client) = (registry.clone(), client.clone());
            probes.spawn(async move {
                probe(&registry, &client, &entry).await;
                entry.spec.worker_id
            });
        }
    }
}

async fn probe(registry: &Weak<WorkerRegistry>, client: &reqwest::Client, entry: &WorkerEntry) {
    let worker = &entry.spec;
    // Ollama answers this route without loading a model.
    let reply = client
        .get(format!("{}/api/version", worker.address))
        .timeout(PROBE_TIMEOUT)
        .send()
        .await;
    let Some(last_model) = registry.upgrade().map(|registry| {
        if registry.record_probe(&worker.worker_id, reply.is_ok()) {
            tracing::warn!(
                stratum.worker_id = %worker.worker_id,
                "worker stopped answering probes, removed from routing"
            );
        }
        if registry.remove_stalled(&worker.worker_id) {
            tracing::warn!(
                stratum.worker_id = %worker.worker_id,
                "worker accepts requests but answers none, removed from routing"
            );
        }
        registry.last_model()
    }) else {
        return;
    };
    if entry.health.is_routable() || !reply.is_ok_and(|r| r.status().is_success()) {
        return;
    }
    // The model can hang behind a server that answers, so ask it for one token.
    // This also loads the model, which would otherwise delay the next request.
    if let Some(model) = last_model {
        let one_token = json!({
            "model": model,
            "prompt": "Hi",
            "stream": false,
            "options": { "num_predict": 1 },
        });
        if generate(client, worker, &one_token, || {}).await.is_err() {
            return;
        }
    }
    if registry.upgrade().is_some_and(|r| r.readmit(worker)) {
        tracing::info!(
            stratum.worker_id = %worker.worker_id,
            "worker passed a probe, readmitted as degraded"
        );
    }
}

/// Shared state injected into every request handler via Axum's `State`
/// extractor. `Arc`-wrapped so cloning it per-request is cheap (refcount
/// bump only): the `RateLimiter` itself is internally mutex-guarded.
#[derive(Clone)]
pub struct AppState {
    pub rate_limiter: Arc<RateLimiter>,
    pub node_id: Arc<str>,
    /// The active routing strategy. `RoundRobinRouter` by default (see
    /// `AppState::new`), `SemanticRouter` when constructed via
    /// `AppState::with_semantic_router`. Held as a trait object so
    /// `handle_chat_completions` doesn't need to know which strategy is
    /// active, including for `record_outcome`, see
    /// `RouterStrategy::record_outcome`'s doc comment in stratum-router.
    pub router: Arc<dyn RouterStrategy>,
    /// The event log this gateway writes routing decisions to. Shared
    /// across requests, wrapped in Arc since AppState is cloned per-request
    /// by Axum's Router::with_state.
    pub event_log: Arc<AppendOnlyEventLog>,
    /// Static worker list, used directly when `worker_registry` is `None`.
    /// When a registry is present (`with_semantic_router`), the registry's
    /// `routable_workers()` is used instead on every request, so this
    /// field's contents become stale on purpose, it's only the initial
    /// seed the registry was populated from at construction time. Kept
    /// (rather than removed) so `AppState::new`'s existing static-list
    /// behavior, and every existing test built on it, is unchanged.
    pub workers: Vec<WorkerSpec>,
    /// Health-aware worker registry. `None` for `AppState::new`/
    /// `with_rate_limiter` (the RoundRobinRouter-over-a-static-list path
    /// that predates this field and every existing gateway test depends
    /// on). `Some` for `AppState::with_semantic_router`, the only constructor
    /// that populates it. The dispatch loop reports every outcome to it:
    /// see `complete_chat`.
    pub worker_registry: Option<Arc<WorkerRegistry>>,
    /// Unfinished requests allowed per registered worker. Unused when
    /// `worker_registry` is `None`.
    pub max_in_flight_per_worker: usize,
    /// Requests that may wait in `line` for each routable worker, when all are busy.
    pub max_waiting_per_worker: usize,
    pub line: Arc<Line>,
    /// Held from reading worker load until the new request is counted, so
    /// concurrent requests neither overshoot the limit nor score stale load.
    dispatch_turn: Arc<Mutex<()>>,
    /// Turns true when no more workers can be chosen. A failed log write is
    /// enough, because the log's storage engine then refuses every later write
    /// until it is reopened. The process should stop, so that it is restarted.
    pub broken: Arc<watch::Sender<bool>>,
    /// HTTP client used to dispatch requests to the routed worker.
    /// Constructed once and cloned (reqwest::Client is internally
    /// Arc-wrapped, so cloning is cheap) rather than built per-request,
    /// which would discard connection pooling on every call.
    pub worker_client: reqwest::Client,
    pub metrics: Arc<Metrics>,
}

impl AppState {
    pub fn new(
        node_id: impl Into<Arc<str>>,
        event_log_path: impl AsRef<std::path::Path>,
        workers: Vec<WorkerSpec>,
    ) -> Self {
        Self::with_rate_limiter(
            node_id,
            event_log_path,
            workers,
            RateLimiter::with_defaults(),
        )
    }

    /// Same as [`AppState::new`], but with an explicit [`RateLimiter`]
    /// instead of the production default.
    ///
    /// Exists so tests can substitute a bucket whose timing behavior is
    /// controlled (e.g. a refill rate low enough that it cannot regenerate
    /// a token during a multi-request warm-up loop, regardless of how much
    /// wall-clock time that loop takes under CI/test-suite CPU contention).
    /// See `ingress.rs`'s rate-limit exhaustion tests below for why this
    /// seam was needed: `RateLimiter::with_defaults()`'s REALTIME bucket
    /// (capacity 10, refill 10/sec) regenerates a token every 100ms, which
    /// a 10-request loop can cross under parallel `cargo test` execution
    /// even though each individual request is fast, turning an expected
    /// 429 into a 502 nondeterministically.
    pub fn with_rate_limiter(
        node_id: impl Into<Arc<str>>,
        event_log_path: impl AsRef<std::path::Path>,
        workers: Vec<WorkerSpec>,
        rate_limiter: RateLimiter,
    ) -> Self {
        let node_id = node_id.into();
        let (event_log, worker_client) = Self::open_log_and_client(event_log_path, &node_id);

        Self {
            rate_limiter: Arc::new(rate_limiter),
            node_id,
            router: Arc::new(RoundRobinRouter::new()),
            event_log: Arc::new(event_log),
            workers,
            worker_registry: None,
            max_in_flight_per_worker: DEFAULT_MAX_IN_FLIGHT_PER_WORKER,
            max_waiting_per_worker: 0,
            line: Arc::default(),
            dispatch_turn: Arc::default(),
            broken: Arc::new(watch::Sender::new(false)),
            worker_client,
            metrics: Arc::default(),
        }
    }

    /// Constructs an `AppState` with `SemanticRouter` as the active
    /// routing strategy, backed by a live `WorkerRegistry` and an
    /// `HttpSignalsProvider` polling a running cache-oracle instance.
    ///
    /// This is the integration step `docs/SCOPE.md` names as the
    /// project's immediate next step: every piece here (`SemanticRouter`,
    /// `HttpSignalsProvider`, `WorkerRegistry`) already exists and is
    /// tested in isolation in `stratum-router`; this constructor is what
    /// wires them into the gateway's actual request path for the first
    /// time.
    ///
    /// # Arguments
    /// * `initial_workers` - workers registered into the `WorkerRegistry`
    ///   at startup. Unlike `AppState::new`'s static list, this registry
    ///   is mutable afterward (health state changes as requests succeed
    ///   or fail) even though the constructor's input is still a fixed
    ///   list, there's no dynamic worker discovery yet, only dynamic
    ///   health tracking of a fixed worker set. Full discovery is a
    ///   separate, later piece of work, not blocked on this one.
    /// * `cache_oracle_base_url` - e.g. `"http://127.0.0.1:8001"`. Must
    ///   point at a reachable cache-oracle for oracle signals to be
    ///   anything other than the neutral/unwarmed default, see
    ///   `HttpSignalsProvider::new`'s doc comment for staleness handling
    ///   if the oracle is unreachable or goes down after startup.
    ///
    /// # Panics
    /// Must be called from within a Tokio runtime (constructs an
    /// `HttpSignalsProvider`, which spawns a background polling task).
    /// Calling this before `#[tokio::main]`'s runtime is active will
    /// panic. Every existing call site (`main.rs`) already satisfies
    /// this; it's noted here because it's the one behavioral difference
    /// from `AppState::new`, which has no such requirement.
    pub fn with_semantic_router(
        node_id: impl Into<Arc<str>>,
        event_log_path: impl AsRef<std::path::Path>,
        initial_workers: Vec<WorkerSpec>,
        cache_oracle_base_url: impl Into<String>,
    ) -> Self {
        Self::with_prefix_blocks(
            node_id,
            event_log_path,
            initial_workers,
            cache_oracle_base_url,
            DEFAULT_MAX_BLOCKS,
        )
    }

    /// Same as [`AppState::with_semantic_router`], but remembering
    /// `prefix_blocks` prompt blocks per worker.
    pub fn with_prefix_blocks(
        node_id: impl Into<Arc<str>>,
        event_log_path: impl AsRef<std::path::Path>,
        initial_workers: Vec<WorkerSpec>,
        cache_oracle_base_url: impl Into<String>,
        prefix_blocks: usize,
    ) -> Self {
        let node_id = node_id.into();
        let (event_log, worker_client) = Self::open_log_and_client(event_log_path, &node_id);

        let registry = Arc::new(WorkerRegistry::new());
        for worker in &initial_workers {
            registry.register(worker.clone());
        }

        tokio::spawn(probe_workers(
            Arc::downgrade(&registry),
            worker_client.clone(),
            PROBE_INTERVAL,
        ));

        // Poll every 2s, treat signals older than 10s as stale (falls back
        // to neutral/unwarmed rather than serving data that may no longer
        // be accurate).
        let signals_provider = Arc::new(HttpSignalsProvider::new(
            cache_oracle_base_url,
            initial_workers.clone(),
            Duration::from_secs(2),
            Duration::from_secs(10),
        ));

        let backpressure = Arc::new(BackpressureController::with_defaults());

        let router = Arc::new(
            SemanticRouter::new(Arc::clone(&registry), signals_provider, backpressure)
                .with_prefix_blocks(prefix_blocks),
        );

        Self {
            rate_limiter: Arc::new(RateLimiter::with_defaults()),
            node_id,
            router,
            event_log: Arc::new(event_log),
            workers: initial_workers,
            worker_registry: Some(registry),
            max_in_flight_per_worker: DEFAULT_MAX_IN_FLIGHT_PER_WORKER,
            max_waiting_per_worker: 0,
            line: Arc::default(),
            dispatch_turn: Arc::default(),
            broken: Arc::new(watch::Sender::new(false)),
            worker_client,
            metrics: Arc::default(),
        }
    }

    /// Shared construction logic for the event log and worker HTTP
    /// client, factored out so `with_semantic_router` doesn't duplicate
    /// the 120s-timeout rationale (see below) or the event-log-open
    /// error handling.
    fn open_log_and_client(
        event_log_path: impl AsRef<std::path::Path>,
        node_id: &Arc<str>,
    ) -> (AppendOnlyEventLog, reqwest::Client) {
        let event_log = AppendOnlyEventLog::open(event_log_path, Arc::clone(node_id))
            .expect("failed to open event log, check the path is writable");
        // 120s, not 30s. Measured on real hardware: phi3:mini on this dev
        // machine (CPU-only inference, no GPU acceleration active per
        // Ollama's own startup log) takes ~83s total for a 69-token warm
        // response (~1.1s/token). The original 30s was an
        // unmeasured default set before any real inference workload existed
        // to calibrate against, every gateway-mediated request against a
        // real worker on this hardware would time out before Ollama could
        // finish, regardless of model warmth. 120s gives headroom above the
        // measured ~83s warm-call baseline without being unbounded.
        //
        // The time starts again with every part of an answer, so a long answer is
        // not cut off while the worker still writes it.
        let worker_client = reqwest::Client::builder()
            .read_timeout(Duration::from_secs(120))
            // Workers are private, so proxy settings meant for the internet do not apply.
            .no_proxy()
            .build()
            .expect("failed to build worker HTTP client");
        (event_log, worker_client)
    }
}

/// Builds the Axum router with all routes wired to their handlers.
///
/// Kept separate from `main()` so tests can construct the router and
/// drive it with `tower::ServiceExt::oneshot` without binding a real
/// TCP listener.
pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/v1/chat/completions", post(handle_chat_completions))
        .route("/health", get(|| async { "ok" }))
        .route("/metrics", get(render_metrics))
        .route("/workers/:id/drain", post(drain_worker))
        .route("/workers/:id/resume", post(resume_worker))
        .with_state(state)
}

/// Stop or resume sending new requests to a worker. Only this machine may ask for
/// that, because the gateway checks no tokens.
fn set_draining(state: &AppState, peer: SocketAddr, id: &str, draining: bool) -> StatusCode {
    if !peer.ip().to_canonical().is_loopback() {
        return StatusCode::FORBIDDEN;
    }
    // A choice that is being made is counted first.
    let _turn = state.dispatch_turn.lock().unwrap();
    match &state.worker_registry {
        Some(registry) if registry.set_draining(id, draining) => StatusCode::NO_CONTENT,
        _ => StatusCode::NOT_FOUND,
    }
}

/// POST /workers/{id}/drain
///
/// Replies once the worker has no unfinished request of this gateway, so that it
/// can be restarted without cutting off an answer.
async fn drain_worker(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(id): Path<String>,
) -> StatusCode {
    let status = set_draining(&state, peer, &id, true);
    if let (StatusCode::NO_CONTENT, Some(registry)) = (status, &state.worker_registry) {
        loop {
            let change = registry.next_change();
            if registry.in_flight(&id) == 0 {
                break;
            }
            change.await;
        }
    }
    status
}

/// POST /workers/{id}/resume
async fn resume_worker(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(id): Path<String>,
) -> StatusCode {
    set_draining(&state, peer, &id, false)
}

/// Returns the current wall-clock time in nanoseconds since the Unix epoch.
///
/// Separated into its own function so tests can verify handler logic
/// without depending on real time passing between request construction
/// and handler execution, though for this handler, only `proto.rs`'s
/// determinism tests (which take an explicit timestamp parameter) need
/// that control. This function is the one and only place "real now"
/// enters the gateway.
fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is before Unix epoch")
        .as_nanos() as i64
}

/// Extracts the `Authorization` header value as a `&str`, if present and
/// valid UTF-8. Malformed (non-UTF-8) header values are treated as absent
/// , `sla::assign_sla_class` already treats `None` as BATCH, so this is
/// a safe fallback rather than a special error path.
fn extract_auth_header(headers: &HeaderMap) -> Option<&str> {
    headers.get("authorization")?.to_str().ok()
}

fn to_router_sla_class(class: SlaClass) -> RouterSlaClass {
    match class {
        SlaClass::Realtime => RouterSlaClass::Realtime,
        SlaClass::Interactive => RouterSlaClass::Interactive,
        SlaClass::Batch => RouterSlaClass::Batch,
    }
}

/// Whether a non-success worker status is evidence against the worker.
/// Other 4xx replies, such as 404 for an unknown model, describe the client's
/// request. Counting them would let one client exclude a healthy worker.
fn is_worker_fault(status: StatusCode) -> bool {
    status.is_server_error()
        || status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::TOO_MANY_REQUESTS
}

/// Why no worker was selected for a request.
#[derive(Debug)]
enum SelectError {
    /// Workers are healthy, but each one is at its in-flight limit.
    AtCapacity,
    NoWorkers,
    /// No worker can be chosen until the gateway restarts, see [`AppState::broken`].
    Broken(String),
}

impl From<RouterError> for SelectError {
    fn from(error: RouterError) -> Self {
        match error {
            RouterError::NoWorkersAvailable => Self::NoWorkers,
            RouterError::EventLog(e) => Self::Broken(format!("event log error: {e}")),
        }
    }
}

/// A worker for one request.
struct Choice {
    decision: RoutingDecision,
    /// Its place in the event log.
    logged_at: u64,
    /// Counts the request against the worker.
    in_flight: Option<InFlightGuard>,
    /// Runs until the choice is on disk.
    timer: HistogramTimer,
}

type Selection = Result<Choice, SelectError>;

/// Choose a worker, give the decision its place in the log and count the request
/// against the worker. Workers in `tried` already failed this request. A second
/// choice is a second decision in the log, under the same replay key.
///
/// Waits for locks, so call it from a blocking thread.
///
/// ingress_event_id=0 for now, this gateway does not yet write a
/// RequestIngressEvent to the log before routing (that's the full
/// causal.proto RFC-001 wiring, not yet built here). Using 0 as a placeholder
/// dependency means routing decisions in the event log currently have no real
/// causal parent; this is a known simplification, not a correctness claim
/// about causal chains.
fn select_worker(state: &AppState, replay_key: &str, prompt: &str, tried: &[String]) -> Selection {
    let untried = |mut workers: Vec<WorkerSpec>| {
        workers.retain(|w| !tried.contains(&w.worker_id));
        workers
    };
    let route = |workers: &[WorkerSpec]| {
        let router = state.router.as_ref();
        let timer = state.metrics.time_decision();
        route_and_reserve(router, replay_key, prompt, 0u128, workers, &state.event_log).map(
            |(decision, event)| Choice {
                decision,
                logged_at: event.lamport_ts,
                in_flight: None,
                timer,
            },
        )
    };
    let Some(registry) = &state.worker_registry else {
        return Ok(route(&untried(state.workers.clone()))?);
    };

    let _turn = state.dispatch_turn.lock().unwrap();
    let waiting = (state.max_waiting_per_worker > 0).then(|| state.line.len());
    let workers = untried(registry.free_workers(state.max_in_flight_per_worker, waiting));
    if workers.is_empty() && !untried(registry.routable_workers()).is_empty() {
        return Err(SelectError::AtCapacity);
    }
    let mut choice = route(&workers)?;
    choice.in_flight = registry.track_dispatch(&choice.decision.worker.worker_id);
    Ok(choice)
}

/// Run [`select_worker`] on a thread that may block.
async fn look_for_worker(
    state: &AppState,
    replay_key: &str,
    prompt: &str,
    tried: &[String],
) -> Selection {
    let state = state.clone();
    let (replay_key, prompt) = (replay_key.to_string(), prompt.to_string());
    let tried = tried.to_vec();
    tokio::task::spawn_blocking(move || select_worker(&state, &replay_key, &prompt, &tried))
        .instrument(tracing::info_span!("choose_worker"))
        .await
        // A panic leaves the locks it held unusable, so it is as final as a failed write.
        .unwrap_or_else(|panic| Err(SelectError::Broken(panic.to_string())))
}

/// Return once the choice at this place in the log is on disk.
async fn write_choice(
    state: &AppState,
    logged_at: u64,
    timer: HistogramTimer,
) -> Result<(), String> {
    let log = Arc::clone(&state.event_log);
    tokio::task::spawn_blocking(move || {
        let _timer = timer;
        log.write_until(logged_at)
    })
    .instrument(tracing::info_span!("write_choice"))
    .await
    .map_err(|panic| panic.to_string())?
    .map_err(|e| format!("event log error: {e}"))
}

/// Choose a worker. If every worker is busy, wait in line for the next free one,
/// and add that time to `worker_time`.
async fn next_worker(
    state: &AppState,
    arrival: u64,
    replay_key: &str,
    prompt: &str,
    tried: &[String],
    worker_time: &mut Duration,
) -> Selection {
    let Some(registry) = &state.worker_registry else {
        return look_for_worker(state, replay_key, prompt, tried).await;
    };
    let started = Instant::now();
    let mut place: Option<Place> = None;
    loop {
        // Asked for before looking, so that no change in between is missed.
        let (freed, moved) = (registry.next_change(), state.line.next_move());
        let is_my_turn = match &place {
            Some(place) => place.is_first(),
            None => state.line.is_empty(),
        };
        if is_my_turn {
            let waited = started.elapsed();
            let selection = look_for_worker(state, replay_key, prompt, tried).await;
            if !matches!(selection, Err(SelectError::AtCapacity)) {
                if place.is_some() {
                    *worker_time += waited;
                }
                return selection;
            }
        }
        if place.is_none() {
            let limit = match state.max_waiting_per_worker {
                0 => 0,
                // It has lost a worker, so it was accepted long ago.
                _ if !tried.is_empty() => usize::MAX,
                waiting => waiting * registry.routable_workers().len(),
            };
            let joined = state.line.join(arrival, limit);
            place = Some(joined.ok_or(SelectError::AtCapacity)?);
            continue;
        }
        tokio::select! {
            () = freed => {}
            () = moved => {}
            // Time alone can also make another worker the better one.
            () = tokio::time::sleep(PROBE_INTERVAL) => {}
        }
    }
}

/// A refusal that tells the client when to try again, in whole seconds and
/// never less than one.
fn refuse(status: StatusCode, retry_after: Duration, body: serde_json::Value) -> Response {
    let seconds = retry_after.as_secs_f64().ceil();
    let seconds = seconds.clamp(1.0, MAX_RETRY_AFTER_SECONDS);
    (
        status,
        [(header::RETRY_AFTER, seconds.to_string())],
        Json(body),
    )
        .into_response()
}

/// Refuse a request that cannot be logged, and ask for a restart.
fn refuse_unlogged(state: &AppState, error: &str) -> Response {
    tracing::error!(error, "no choice can be logged until the gateway restarts");
    state.broken.send_replace(true);
    refuse(
        StatusCode::SERVICE_UNAVAILABLE,
        PROBE_INTERVAL,
        json!({ "error": format!("routing failed: {error}") }),
    )
}

/// Why a worker call produced no completed generation.
#[derive(Debug)]
enum DispatchError {
    Unreachable(reqwest::Error),
    Status(StatusCode),
    /// The worker answered with success but without a finished generation.
    Incomplete,
    /// The worker became Unavailable while this request waited for it.
    Lost,
}

impl DispatchError {
    /// Whether the failure is evidence against the worker's health.
    fn is_worker_fault(&self) -> bool {
        match self {
            Self::Status(status) => is_worker_fault(*status),
            Self::Unreachable(_) | Self::Incomplete | Self::Lost => true,
        }
    }

    /// Whether the worker could not even be reached, so that no work was started.
    fn is_connect(&self) -> bool {
        matches!(self, Self::Unreachable(e) if e.is_connect())
    }

    /// Whether another worker may still help. After a full timeout the caller
    /// has waited too long already.
    fn is_worth_another_worker(&self) -> bool {
        match self {
            Self::Unreachable(e) => self.is_connect() || !e.is_timeout(),
            _ => self.is_worker_fault(),
        }
    }

    /// Stable name for metrics.
    fn outcome(&self) -> &'static str {
        match self {
            Self::Unreachable(_) => "unreachable",
            Self::Status(_) => "error_status",
            Self::Incomplete => "incomplete",
            Self::Lost => "lost",
        }
    }
}

impl std::fmt::Display for DispatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreachable(e) => write!(f, "worker unreachable: {e}"),
            Self::Status(status) => write!(f, "worker returned status {status}"),
            Self::Incomplete => f.write_str("worker did not return a completed generation"),
            Self::Lost => f.write_str("worker stopped answering"),
        }
    }
}

/// Send one generation to a worker and call `on_part` for each part of the answer.
/// Success means the worker says it is done. Returns its last message, with the
/// whole answer in it.
async fn generate(
    client: &reqwest::Client,
    worker: &WorkerSpec,
    payload: &serde_json::Value,
    mut on_part: impl FnMut(),
) -> Result<serde_json::Value, DispatchError> {
    let mut trace_headers = HeaderMap::new();
    telemetry::inject_trace_context(&mut trace_headers);
    let mut reply = client
        .post(format!("{}/api/generate", worker.address))
        .headers(trace_headers)
        .json(payload)
        .send()
        .await
        .map_err(DispatchError::Unreachable)?;
    if !reply.status().is_success() {
        return Err(DispatchError::Status(reply.status()));
    }
    let (mut unread, mut answer) = (Vec::new(), String::new());
    let mut last = serde_json::Value::Null;
    while let Some(bytes) = reply.chunk().await.map_err(DispatchError::Unreachable)? {
        on_part();
        unread.extend_from_slice(&bytes);
        let mut messages = serde_json::Deserializer::from_slice(&unread).into_iter();
        // A message that is cut off here is read again with the next bytes.
        while let Some(Ok(message)) = messages.next() {
            last = message;
            answer.push_str(last["response"].as_str().unwrap_or_default());
        }
        let read = messages.byte_offset();
        unread.drain(..read);
    }
    if last["done"] == true && last["response"].is_string() && last["error"].is_null() {
        last["response"] = answer.into();
        return Ok(last);
    }
    Err(DispatchError::Incomplete)
}

/// Call a worker, but stop waiting as soon as it becomes Unavailable.
async fn call_worker(
    state: &AppState,
    worker: &WorkerSpec,
    payload: &serde_json::Value,
    on_part: impl FnMut(),
) -> Result<serde_json::Value, DispatchError> {
    let lost = async {
        match &state.worker_registry {
            Some(registry) => registry.wait_until_lost(&worker.worker_id).await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        result = generate(&state.worker_client, worker, payload, on_part) => result,
        () = lost => Err(DispatchError::Lost),
    }
}

/// POST /v1/chat/completions, with one trace span and one set of metrics per
/// request whatever its result.
async fn handle_chat_completions(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let span = tracing::info_span!(
        "chat_completions",
        otel.kind = "server",
        http.response.status_code = tracing::field::Empty,
        stratum.replay_key = tracing::field::Empty,
    );
    telemetry::continue_trace(&span, &headers);
    let timer = RequestTimer::start(&state.metrics);
    let mut worker_time = Duration::ZERO;
    let response = complete_chat(&state, &headers, &body, &mut worker_time)
        .instrument(span.clone())
        .await;
    span.record("http.response.status_code", response.status().as_u16());
    timer.finish(response.status().as_str(), worker_time);
    response
}

/// Run one request through the pipeline described at the top of this module.
///
/// # Cancellation safety
/// This handler performs no partial side effects before its first `await`
/// point that would need cleanup if cancelled, rate limiting (`check`) is
/// synchronous and either fully succeeds or fully fails atomically, and
/// no I/O occurs before it. If the client disconnects after rate limiting
/// succeeds but before the response is sent, the consumed token is not
/// returned (consistent with `RateLimiter::check`'s documented contract:
/// rate limiting must be conservative under cancellation).
async fn complete_chat(
    state: &AppState,
    headers: &HeaderMap,
    body: &Bytes,
    worker_time: &mut Duration,
) -> Response {
    let parsed: OpenAiCompatRequest = match serde_json::from_slice(body) {
        Ok(req) => req,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("invalid request body: {e}") })),
            )
                .into_response();
        }
    };

    if parsed.max_tokens <= 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "max_tokens must be positive" })),
        )
            .into_response();
    }
    if parsed.stream {
        // A client that waits for events cannot read one whole reply.
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "streaming is not supported, send \"stream\": false" })),
        )
            .into_response();
    }

    let auth_header = extract_auth_header(headers);

    // SLA class is assigned twice in this function's call graph: once here
    // (to decide rate limiting) and once inside to_inference_request (to
    // populate the proto field). Both calls are pure and deterministic
    // over the same auth_header, so this is intentional duplication for
    // clarity, not a correctness risk, assign_sla_class has no side
    // effects and is cheap (a few string comparisons).
    let sla_class = assign_sla_class(auth_header);

    if !state.rate_limiter.check(sla_class) {
        tracing::warn!(
            stratum.sla_class = %sla_class.as_str(),
            stratum.rate_limit_allowed = false,
            "request rejected: rate limit exceeded"
        );
        return refuse(
            StatusCode::TOO_MANY_REQUESTS,
            Duration::ZERO, // the bucket gains a token within a second
            json!({
                "error": "rate limit exceeded",
                "sla_class": sla_class.as_str(),
            }),
        );
    }

    if !state.router.admit(to_router_sla_class(sla_class)) {
        tracing::warn!(
            stratum.sla_class = %sla_class.as_str(),
            "request rejected: router backpressure"
        );
        return refuse(
            StatusCode::TOO_MANY_REQUESTS,
            Duration::ZERO,
            json!({
                "error": "router is shedding load",
                "sla_class": sla_class.as_str(),
            }),
        );
    }

    let inference_request =
        to_inference_request(body, &parsed, auth_header, now_ns(), &state.node_id);

    tracing::Span::current().record("stratum.replay_key", &inference_request.replay_key);
    tracing::info!(
        stratum.replay_key = %inference_request.replay_key,
        stratum.sla_class = %sla_class.as_str(),
        stratum.rate_limit_allowed = true,
        stratum.ingress_node_id = %state.node_id,
        "request accepted"
    );

    // Extract prompt text for routing. InferenceRequest's `prompt` field
    // (built by proto.rs's transcoding) is what SemanticRouter-family
    // strategies would use for cache-hit similarity; RoundRobinRouter
    // (the current default) ignores it entirely.
    let prompt_text = &inference_request.prompt;

    let worker_payload = to_worker_payload(&parsed);
    let arrival = state.line.arrive();
    let mut tried: Vec<String> = Vec::new();
    let mut last_failure = None;
    let (routing_decision, result) = loop {
        let selection = next_worker(
            state,
            arrival,
            &inference_request.replay_key,
            prompt_text,
            &tried,
            worker_time,
        )
        .await;
        // The guard in it lives until the call ends, so a disconnected client is
        // uncounted too.
        let choice = match selection {
            Ok(choice) => choice,
            Err(SelectError::AtCapacity) => {
                tracing::warn!("request rejected: every worker is busy and the line is full");
                let registry = state.worker_registry.as_ref();
                return refuse(
                    StatusCode::TOO_MANY_REQUESTS,
                    registry
                        .and_then(|r| r.usual_call_time())
                        .unwrap_or_default(),
                    json!({ "error": "every worker is at its in-flight limit" }),
                );
            }
            Err(SelectError::NoWorkers) => {
                // With nobody left to ask, the first failure says more.
                if let Some(failure) = last_failure {
                    break failure;
                }
                tracing::warn!("routing failed: no worker is available");
                return refuse(
                    StatusCode::SERVICE_UNAVAILABLE,
                    PROBE_INTERVAL,
                    json!({ "error": "routing failed: no workers available for routing" }),
                );
            }
            Err(SelectError::Broken(e)) => return refuse_unlogged(state, &e),
        };

        let routing_decision = choice.decision;
        let worker = &routing_decision.worker;
        let call = async {
            let timer = DispatchTimer::start(&state.metrics, &worker.worker_id);
            let mut is_first_part = true;
            let on_part = || {
                if std::mem::take(&mut is_first_part) {
                    timer.first_part();
                }
                if let Some(in_flight) = &choice.in_flight {
                    in_flight.record_part();
                }
            };
            let result = call_worker(state, worker, &worker_payload, on_part)
                .instrument(tracing::info_span!(
                    "worker_generate",
                    otel.kind = "client",
                    stratum.routed_to_worker = %worker.worker_id,
                ))
                .await;
            let call_time = timer.finish(
                result
                    .as_ref()
                    .map_or_else(|e| e.outcome(), |_| "completed"),
            );
            Ok((result, call_time))
        };
        // The worker need not wait for the disk, but the client does.
        let write = write_choice(state, choice.logged_at, choice.timer);
        let (result, call_time) = match tokio::try_join!(write, call) {
            Ok(((), called)) => called,
            Err(e) => return refuse_unlogged(state, &e),
        };
        *worker_time += call_time;
        if let (Ok(generation), Some(registry)) = (&result, &state.worker_registry) {
            // Only a completed generation shows that the worker is healthy.
            registry.record_completion(
                &worker.worker_id,
                &parsed.model,
                call_time,
                seconds_per_token(generation),
            );
        }

        let Err(e) = &result else {
            break (routing_decision, result);
        };
        if let Some(registry) = &state.worker_registry {
            if e.is_worker_fault() {
                registry.record_failure(&worker.worker_id);
            } else {
                registry.record_reply(&worker.worker_id);
            }
        }
        tracing::warn!(
            stratum.replay_key = %inference_request.replay_key,
            stratum.routed_to_worker = %worker.worker_id,
            error = %e,
            "worker dispatch failed"
        );
        tried.push(worker.worker_id.clone());
        let give_up = tried.len() == MAX_ATTEMPTS || !e.is_worth_another_worker();
        let failure = (routing_decision, result);
        if give_up {
            break failure;
        }
        last_failure = Some(failure);
    };
    let worker = &routing_decision.worker;

    // Worker failures are an expected mode here. They become a 502 that names
    // the worker, never a fake success.
    match result {
        Ok(worker_body) => {
            // Only a completed generation teaches the router that this worker
            // holds the prompt.
            state.router.record_outcome(&worker.worker_id, prompt_text);
            tracing::info!(
                stratum.replay_key = %inference_request.replay_key,
                stratum.routed_to_worker = %worker.worker_id,
                "request dispatched successfully"
            );

            // OpenAI fields first, then the gateway's own.
            let mut reply = to_openai_completion(&inference_request, &parsed.model, &worker_body);
            reply["replay_key"] = json!(inference_request.replay_key);
            reply["sla_class"] = json!(sla_class.as_str());
            reply["routed_to_worker"] = json!(worker.worker_id);
            reply["routing_score"] = json!(routing_decision.score);
            reply["routing_reason"] = json!(routing_decision.reason);
            reply["status"] = json!("dispatched");
            reply["worker_response"] = worker_body;
            (StatusCode::OK, Json(reply)).into_response()
        }
        Err(e) => {
            let body = json!({
                "error": e.to_string(),
                "replay_key": inference_request.replay_key,
                "routed_to_worker": worker.worker_id,
            });
            if e.is_connect() {
                return refuse(StatusCode::BAD_GATEWAY, PROBE_INTERVAL, body);
            }
            (StatusCode::BAD_GATEWAY, Json(body)).into_response()
        }
    }
}

/// GET /metrics
async fn render_metrics(State(state): State<AppState>) -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, prometheus::TEXT_FORMAT)],
        state
            .metrics
            .render(state.worker_registry.as_deref(), state.line.len()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::extract::connect_info::MockConnectInfo;
    use axum::http::Request;
    use redb::{backends::InMemoryBackend, Database, StorageBackend};
    use tower::ServiceExt; // for `oneshot`

    fn test_state() -> AppState {
        let log_path = std::env::temp_dir().join(format!(
            "stratum-gateway-test-{}.redb",
            uuid::Uuid::new_v4()
        ));
        AppState::new(
            "test-node-0",
            log_path,
            vec![WorkerSpec::new("worker-0", "http://127.0.0.1:11434")],
        )
    }

    /// Test state whose REALTIME bucket cannot refill during the test,
    /// no matter how much wall-clock time the test's request loop takes
    /// under CPU contention. Same capacity (10) as `with_defaults()`, so
    /// the exhaustion count under test is unchanged, only the refill rate
    /// differs, isolating "10 tokens consumed" from "how long that took."
    ///
    /// Use this instead of `test_state_with_unreachable_worker()` for any
    /// test asserting exhaustion after an exact request count. See
    /// `AppState::with_rate_limiter`'s doc comment for the failure mode
    /// this replaces.
    fn test_state_with_frozen_realtime_bucket() -> AppState {
        let log_path = std::env::temp_dir().join(format!(
            "stratum-gateway-test-frozen-{}.redb",
            uuid::Uuid::new_v4()
        ));
        let rate_limiter = RateLimiter::new(
            crate::rate_limit::BucketConfig {
                capacity: 10.0,
                refill_rate_per_sec: 0.0,
            },
            crate::rate_limit::BucketConfig {
                capacity: 50.0,
                refill_rate_per_sec: 50.0,
            },
            crate::rate_limit::BucketConfig {
                capacity: 200.0,
                refill_rate_per_sec: 100.0,
            },
        );
        AppState::with_rate_limiter(
            "test-node-0",
            log_path,
            vec![WorkerSpec::new("worker-0", "http://127.0.0.1:0")],
            rate_limiter,
        )
    }

    /// Test state with a deliberately invalid worker address (port 0 is
    /// never a valid connection target). Used for tests that need dispatch
    /// to fail FAST and DETERMINISTICALLY, unlike a real connection-refused
    /// round trip to an unused local port, which still takes measurable
    /// wall-clock time and can introduce enough timing variance to affect
    /// rate-limiter tests that run many requests in a tight loop (the
    /// bucket refills lazily based on elapsed time, see rate_limit.rs).
    fn test_state_with_unreachable_worker() -> AppState {
        let log_path = std::env::temp_dir().join(format!(
            "stratum-gateway-test-unreachable-{}.redb",
            uuid::Uuid::new_v4()
        ));
        AppState::new(
            "test-node-0",
            log_path,
            vec![WorkerSpec::new("worker-0", "http://127.0.0.1:0")],
        )
    }

    /// Test state built via `AppState::with_semantic_router`: SemanticRouter
    /// as the active strategy, a real `WorkerRegistry` seeded with one
    /// deliberately-unreachable worker (port 0, same rationale as
    /// `test_state_with_unreachable_worker`), and an `HttpSignalsProvider`
    /// pointed at a cache-oracle base URL that is never actually queried
    /// by these tests (port 0 as well), staleness handling means an
    /// unreachable oracle degrades to neutral/unwarmed signals rather than
    /// erroring, so this is a valid, deterministic test configuration, not
    /// a shortcut. See `HttpSignalsProvider::new`'s doc comment.
    fn test_state_with_semantic_router() -> AppState {
        let log_path = std::env::temp_dir().join(format!(
            "stratum-gateway-test-semantic-{}.redb",
            uuid::Uuid::new_v4()
        ));
        AppState::with_semantic_router(
            "test-node-0",
            log_path,
            vec![WorkerSpec::new("worker-0", "http://127.0.0.1:0")],
            "http://127.0.0.1:0",
        )
    }

    fn json_request(body: &str, auth: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("content-type", "application/json");

        if let Some(auth_value) = auth {
            builder = builder.header("authorization", auth_value);
        }

        builder.body(Body::from(body.to_string())).unwrap()
    }

    #[tokio::test]
    async fn valid_request_without_running_worker_returns_502() {
        // Uses test_state_with_unreachable_worker(), not test_state(),
        // test_state() points at 127.0.0.1:11434, the real default Ollama
        // port. If a real Ollama instance happens to be running on the
        // test machine (as it now legitimately is, for manual verification
        //  see the live dispatch success confirmed 2026-07-30), that
        // request would genuinely succeed with a real 200, which is
        // CORRECT behavior, not a test failure,  but it means this
        // test's assertion of 502 was never actually testing "gateway
        // handles unreachable worker correctly," it was silently coupled
        // to whether Ollama happened to be running on the developer's
        // machine at test time. A test's correctness must never depend
        // on an external process's incidental state. Fixed to use the
        // deliberately-invalid port 0 worker, same as every other
        // dispatch-failure test in this file.
        let app = build_router(test_state_with_unreachable_worker());
        let body =
            r#"{"model":"phi3:mini","messages":[{"role":"user","content":"hi"}],"max_tokens":50}"#;

        let response = app.oneshot(json_request(body, None)).await.unwrap();

        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(response.headers()[header::RETRY_AFTER], "2");
    }

    #[tokio::test]
    async fn malformed_json_returns_400() {
        let app = build_router(test_state_with_unreachable_worker());
        let response = app
            .oneshot(json_request("not valid json", None))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn missing_messages_field_returns_400() {
        let app = build_router(test_state());
        // "messages" is a required field on OpenAiCompatRequest with no
        // #[serde(default)], omitting it must fail to parse, not panic
        // or silently default to an empty prompt.
        let body = r#"{"model":"phi3:mini"}"#;

        let response = app.oneshot(json_request(body, None)).await.unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn realtime_class_rate_limit_exhausts_after_default_capacity() {
        // Default REALTIME bucket capacity is 10 (see rate_limit::RateLimiter::with_defaults).
        // The 11th immediate request must be rejected with 429.
        let state = test_state_with_frozen_realtime_bucket();
        let body =
            r#"{"model":"phi3:mini","messages":[{"role":"user","content":"hi"}],"max_tokens":50}"#;

        for i in 0..10 {
            let app = build_router(state.clone());
            let response = app
                .oneshot(json_request(body, Some("Bearer rt-abc123")))
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::BAD_GATEWAY,
                "request {i} should pass rate limiting and reach dispatch (which fails, no worker running)"
            );
        }

        let app = build_router(state.clone());
        let response = app
            .oneshot(json_request(body, Some("Bearer rt-abc123")))
            .await
            .unwrap();

        assert_eq!(
            response.status(),
            StatusCode::TOO_MANY_REQUESTS,
            "11th immediate request should exceed default REALTIME capacity of 10"
        );
    }

    #[tokio::test]
    async fn different_sla_classes_share_state_but_have_independent_buckets() {
        // Regression guard: cloning AppState per-request (Router::with_state
        // clones into each call) must NOT reset the underlying RateLimiter,
        // since it's Arc-wrapped. Exhaust REALTIME, confirm BATCH is unaffected
        // using the SAME AppState instance across both routers.
        let state = test_state_with_frozen_realtime_bucket();
        let body =
            r#"{"model":"phi3:mini","messages":[{"role":"user","content":"hi"}],"max_tokens":50}"#;

        for _ in 0..10 {
            let app = build_router(state.clone());
            app.oneshot(json_request(body, Some("Bearer rt-abc123")))
                .await
                .unwrap();
        }

        let app = build_router(state.clone());
        let exhausted = app
            .oneshot(json_request(body, Some("Bearer rt-abc123")))
            .await
            .unwrap();
        assert_eq!(exhausted.status(), StatusCode::TOO_MANY_REQUESTS);

        let app = build_router(state.clone());
        let batch_response = app
            .oneshot(json_request(body, None)) // None auth -> BATCH
            .await
            .unwrap();
        assert_eq!(
            batch_response.status(),
            StatusCode::BAD_GATEWAY,
            "BATCH bucket must be unaffected by REALTIME exhaustion \
             (reaches dispatch, which fails fast, port 0 is never valid, \
             rather than being rejected by rate limiting)"
        );
    }

    #[tokio::test]
    async fn rate_limiting_rejects_before_attempting_dispatch() {
        // Isolates the rate-limiter's own behavior from dispatch outcome:
        // the 11th REALTIME request must be rejected with 429 specifically,
        // not 502, proving rate limiting happens strictly before dispatch
        // is attempted, regardless of whether a worker is reachable.
        let state = test_state_with_frozen_realtime_bucket();
        let body =
            r#"{"model":"phi3:mini","messages":[{"role":"user","content":"hi"}],"max_tokens":50}"#;

        for _ in 0..10 {
            let app = build_router(state.clone());
            app.oneshot(json_request(body, Some("Bearer rt-abc123")))
                .await
                .unwrap();
        }

        let app = build_router(state.clone());
        let response = app
            .oneshot(json_request(body, Some("Bearer rt-abc123")))
            .await
            .unwrap();

        assert_eq!(
            response.status(),
            StatusCode::TOO_MANY_REQUESTS,
            "11th request must be 429 (rate limited), not 502 (dispatch failure), \
             proving rate limiting happens before dispatch is attempted"
        );
    }

    // ---- SemanticRouter / WorkerRegistry integration ----
    //
    // These tests exercise AppState::with_semantic_router specifically,
    // through the real HTTP pipeline (build_router + oneshot), not just
    // stratum-router's own unit tests. That distinction matters: the
    // trait-object wiring (record_outcome_through_trait_object_reaches_
    // cache_hit_index in stratum-router/src/semantic_router.rs) proves
    // the mechanism works in isolation; these prove the gateway actually
    // calls it, on the real request path, with a real WorkerRegistry
    // whose state changes are then visible to routing on the *next*
    // request, the actual end-to-end claim docs/SCOPE.md's "immediate
    // next step" was about.

    #[tokio::test]
    async fn semantic_router_state_starts_with_one_healthy_worker() {
        let state = test_state_with_semantic_router();
        let registry = state
            .worker_registry
            .as_ref()
            .expect("with_semantic_router must populate worker_registry");
        assert_eq!(registry.len(), 1);
        assert_eq!(
            registry.health("worker-0"),
            Some(stratum_router::worker_registry::WorkerHealth::Healthy)
        );
    }

    #[tokio::test]
    async fn semantic_router_dispatch_failures_degrade_then_exclude_worker() {
        // Full cycle through the real HTTP path: dispatch failures against
        // the deliberately-unreachable worker (port 0) accumulate in the
        // registry via handle_chat_completions' new record_failure calls,
        // and once the worker crosses the Unavailable threshold (10
        // consecutive failures, see WorkerRegistry::record_failure),
        // routable_workers() excludes it, so routing itself fails
        // closed (503, "no workers available") rather than continuing to
        // dispatch-and-fail (502) against a worker already known to be down.
        let state = test_state_with_semantic_router();
        let body =
            r#"{"model":"phi3:mini","messages":[{"role":"user","content":"hi"}],"max_tokens":50}"#;

        // Requests 1-2: still Healthy (threshold is 3 consecutive failures).
        for i in 0..2 {
            let app = build_router(state.clone());
            let response = app.oneshot(json_request(body, None)).await.unwrap();
            assert_eq!(
                response.status(),
                StatusCode::BAD_GATEWAY,
                "request {i}: worker still routable while Healthy, dispatch fails (port 0)"
            );
        }

        let registry = state.worker_registry.as_ref().unwrap();
        assert_eq!(
            registry.health("worker-0"),
            Some(stratum_router::worker_registry::WorkerHealth::Healthy),
            "2 consecutive failures must not yet degrade the worker"
        );

        // Requests 3-9: crosses into Degraded (>=3 failures), still routable.
        for i in 2..9 {
            let app = build_router(state.clone());
            let response = app.oneshot(json_request(body, None)).await.unwrap();
            assert_eq!(
                response.status(),
                StatusCode::BAD_GATEWAY,
                "request {i}: worker Degraded but still routable"
            );
        }
        assert_eq!(
            registry.health("worker-0"),
            Some(stratum_router::worker_registry::WorkerHealth::Degraded),
            "3-9 consecutive failures must degrade, not yet exclude, the worker"
        );

        // Request 10: the 10th consecutive failure crosses the Unavailable
        // threshold. This request itself still dispatches (worker was
        // routable when routing ran) and fails with 502; the state change
        // to Unavailable only takes effect for requests *after* this one.
        let app = build_router(state.clone());
        let tenth = app.oneshot(json_request(body, None)).await.unwrap();
        assert_eq!(tenth.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(
            registry.health("worker-0"),
            Some(stratum_router::worker_registry::WorkerHealth::Unavailable),
            "10th consecutive failure must make the worker Unavailable"
        );

        // Request 11: routing now sees zero routable workers (the only
        // registered worker is Unavailable) and fails closed with 503,
        // never reaching dispatch at all.
        let app = build_router(state.clone());
        let eleventh = app.oneshot(json_request(body, None)).await.unwrap();
        assert_eq!(
            eleventh.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "with the only worker Unavailable, routing must fail closed (503) \
             rather than attempt dispatch against a worker already known to be down"
        );
    }

    #[tokio::test]
    async fn round_robin_path_never_touches_worker_registry() {
        // Regression guard for the additive design: AppState::new (the
        // RoundRobinRouter path every pre-existing test in this file
        // depends on) must have worker_registry == None, and dispatch
        // failures against it must not panic or behave differently now
        // that the registry-recording calls exist in the dispatch match
        // arms, they're guarded by `if let Some(registry)`, this proves
        // that guard actually works when the value is None, not just that
        // it compiles.
        let state = test_state_with_unreachable_worker();
        assert!(state.worker_registry.is_none());

        let app = build_router(state.clone());
        let body =
            r#"{"model":"phi3:mini","messages":[{"role":"user","content":"hi"}],"max_tokens":50}"#;
        let response = app.oneshot(json_request(body, None)).await.unwrap();

        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn decisions_are_logged_under_the_configured_node_id() {
        let state = test_state_with_unreachable_worker();
        let body = r#"{"model":"fixture","messages":[{"role":"user","content":"hi"}]}"#;
        build_router(state.clone())
            .oneshot(json_request(body, None))
            .await
            .expect("gateway response");
        let events = state.event_log.load_all().expect("read event log");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].emitter_node_id, "test-node-0");
    }

    #[tokio::test]
    async fn rejects_nonpositive_token_limits_before_routing() {
        let state = test_state_with_unreachable_worker();
        for limit in [0, -1] {
            let body = json!({
                "model": "fixture",
                "max_tokens": limit,
                "messages": [{"role": "user", "content": "hi"}]
            });
            let response = build_router(state.clone())
                .oneshot(json_request(&body.to_string(), None))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
        assert!(state.event_log.is_empty().unwrap());
    }

    #[tokio::test]
    async fn exhausted_batch_backpressure_returns_429_and_admits_realtime() {
        use stratum_router::backpressure::BucketConfig;
        let bucket = |capacity| BucketConfig {
            capacity,
            refill_rate_per_sec: 0.0,
        };
        let mut state = test_state_with_semantic_router();
        state.router = Arc::new(SemanticRouter::new(
            Arc::clone(state.worker_registry.as_ref().expect("worker registry")),
            Arc::new(stratum_router::semantic_router::MockSignalsProvider::neutral()),
            Arc::new(BackpressureController::new(
                bucket(1.0),
                bucket(1.0),
                bucket(0.0),
            )),
        ));
        let body = r#"{"model":"phi3:mini","messages":[{"role":"user","content":"hi"}]}"#;

        for (auth, expected) in [
            (None, StatusCode::TOO_MANY_REQUESTS),
            // Reaches dispatch, which fails because the fixture has no worker.
            (Some("Bearer rt-abc"), StatusCode::BAD_GATEWAY),
        ] {
            let response = build_router(state.clone())
                .oneshot(json_request(body, auth))
                .await
                .expect("gateway response");
            assert_eq!(response.status(), expected);
        }
    }

    #[tokio::test]
    async fn requests_over_the_in_flight_limit_are_refused_until_one_finishes() {
        let release = Arc::new(tokio::sync::Notify::new());
        let arrived = Arc::new(tokio::sync::Notify::new());
        let (release_worker, arrived_worker) = (Arc::clone(&release), Arc::clone(&arrived));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local worker fixture");
        let address = listener.local_addr().expect("worker fixture address");
        let worker_app = Router::new().route(
            "/api/generate",
            post(move || {
                let (release, arrived) = (Arc::clone(&release_worker), Arc::clone(&arrived_worker));
                async move {
                    arrived.notify_one();
                    release.notified().await;
                    r#"{"response":"hello","done":true}"#
                }
            }),
        );
        let worker = tokio::spawn(async move { axum::serve(listener, worker_app).await });
        let log_path = std::env::temp_dir().join(format!(
            "stratum-gateway-in-flight-{}.redb",
            uuid::Uuid::new_v4()
        ));
        let mut state = AppState::with_semantic_router(
            "test-node",
            log_path,
            vec![WorkerSpec::new("worker-0", format!("http://{address}"))],
            "http://127.0.0.1:0",
        );
        state.max_in_flight_per_worker = 1;
        let registry = state.worker_registry.as_ref().expect("registry");
        registry.record_completion("worker-0", "fixture", Duration::from_millis(2200), None);
        let body = r#"{"model":"fixture","messages":[{"role":"user","content":"hi"}]}"#;
        let send = || build_router(state.clone()).oneshot(json_request(body, None));

        let first = tokio::spawn(send());
        arrived.notified().await;
        let refused = send().await.expect("gateway response");
        assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(refused.headers()[header::RETRY_AFTER], "3");

        release.notify_one();
        let first = first.await.expect("first request").expect("response");
        assert_eq!(first.status(), StatusCode::OK);

        release.notify_one();
        let after = send().await.expect("gateway response");
        assert_eq!(after.status(), StatusCode::OK);
        // A refused request is never routed, so only two decisions are logged.
        assert_eq!(state.event_log.len().expect("log length"), 2);
        worker.abort();
    }

    /// Serve `worker_app` on a free local port and return its address.
    async fn start_worker(worker_app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local worker fixture");
        let address = listener.local_addr().expect("worker fixture address");
        tokio::spawn(async move { axum::serve(listener, worker_app).await });
        format!("http://{address}")
    }

    async fn healthy_worker() -> String {
        start_worker(Router::new().route(
            "/api/generate",
            post(|| async { r#"{"response":"hello","done":true}"# }),
        ))
        .await
    }

    fn two_worker_state(first: String, second: String) -> AppState {
        let log_path = std::env::temp_dir().join(format!(
            "stratum-gateway-failover-{}.redb",
            uuid::Uuid::new_v4()
        ));
        AppState::with_semantic_router(
            "test-node",
            log_path,
            vec![
                WorkerSpec::new("worker-0", first),
                WorkerSpec::new("worker-1", second),
            ],
            "http://127.0.0.1:0",
        )
    }

    const HELLO: &str = r#"{"model":"fixture","messages":[{"role":"user","content":"hi"}]}"#;

    #[tokio::test]
    async fn a_drained_worker_finishes_its_answer_and_gets_no_new_request() {
        let asked = Arc::new(tokio::sync::Notify::new());
        let finish = Arc::new(tokio::sync::Notify::new());
        let (asked_worker, may_finish) = (Arc::clone(&asked), Arc::clone(&finish));
        let answer = move || {
            asked_worker.notify_one();
            let may_finish = Arc::clone(&may_finish);
            async move {
                may_finish.notified().await;
                r#"{"response":"hello","done":true}"#
            }
        };
        let slow = start_worker(Router::new().route("/api/generate", post(answer))).await;
        let state = two_worker_state(slow, healthy_worker().await);
        let send = |peer: [u8; 4], request: Request<Body>| {
            let peer = SocketAddr::from((peer, 1));
            tokio::spawn(
                build_router(state.clone())
                    .layer(MockConnectInfo(peer))
                    .oneshot(request),
            )
        };
        let ask = |path: &str| Request::post(path).body(Body::empty()).unwrap();
        let local = [127, 0, 0, 1];

        let first = send(local, json_request(HELLO, None));
        asked.notified().await;
        let elsewhere = send([10, 0, 0, 2], ask("/workers/worker-0/drain")).await;
        assert_eq!(elsewhere.unwrap().unwrap().status(), StatusCode::FORBIDDEN);
        let unknown = send(local, ask("/workers/worker-9/drain")).await;
        assert_eq!(unknown.unwrap().unwrap().status(), StatusCode::NOT_FOUND);
        let drained = send(local, ask("/workers/worker-0/drain"));
        for _ in 0..3 {
            let other = send(local, json_request(HELLO, None)).await;
            assert_eq!(other.unwrap().unwrap().status(), StatusCode::OK);
        }
        assert!(!drained.is_finished() && !first.is_finished());

        finish.notify_one();
        assert_eq!(first.await.unwrap().unwrap().status(), StatusCode::OK);
        let drained = drained.await.unwrap().unwrap();
        assert_eq!(drained.status(), StatusCode::NO_CONTENT);
        let registry = state.worker_registry.as_ref().unwrap();
        assert_eq!(registry.routable_workers().len(), 1);
        let resumed = send(local, ask("/workers/worker-0/resume")).await;
        assert_eq!(resumed.unwrap().unwrap().status(), StatusCode::NO_CONTENT);
        assert_eq!(registry.routable_workers().len(), 2);
    }

    /// Takes the first worker, and a moment to do so.
    struct SlowChoice(Arc<tokio::sync::Notify>);

    impl RouterStrategy for SlowChoice {
        fn route(
            &self,
            replay_key: &str,
            prompt: &str,
            workers: &[WorkerSpec],
        ) -> Result<RoutingDecision, RouterError> {
            self.0.notify_one();
            std::thread::sleep(Duration::from_millis(100));
            RoundRobinRouter::new().route(replay_key, prompt, workers)
        }

        fn strategy_name(&self) -> &'static str {
            "slow-choice"
        }
    }

    #[tokio::test]
    async fn draining_waits_for_a_choice_that_is_being_made() {
        let choosing = Arc::new(tokio::sync::Notify::new());
        let answered = Arc::new(tokio::sync::Semaphore::new(0));
        let by_worker = Arc::clone(&answered);
        let answer = move || {
            by_worker.add_permits(1);
            async { r#"{"response":"hello","done":true}"# }
        };
        let worker = start_worker(Router::new().route("/api/generate", post(answer))).await;
        let mut state = two_worker_state(worker, healthy_worker().await);
        state.router = Arc::new(SlowChoice(Arc::clone(&choosing)));
        let peer = MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 1)));
        let app = build_router(state).layer(peer);

        let question = tokio::spawn(app.clone().oneshot(json_request(HELLO, None)));
        choosing.notified().await;
        let drain = Request::post("/workers/worker-0/drain").body(Body::empty());
        let drained = app.oneshot(drain.unwrap()).await.unwrap();
        assert_eq!(drained.status(), StatusCode::NO_CONTENT);
        assert_eq!(answered.available_permits(), 1);
        assert_eq!(question.await.unwrap().unwrap().status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn a_failed_call_is_answered_by_the_other_worker() {
        let state = two_worker_state("http://127.0.0.1:0".into(), healthy_worker().await);
        for _ in 0..4 {
            let app = build_router(state.clone());
            let response = app.oneshot(json_request(HELLO, None)).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }
        // Two requests met the dead worker first, and left two decisions each.
        assert_eq!(state.event_log.len().expect("log length"), 6);
    }

    #[tokio::test]
    async fn a_worker_whose_model_hangs_returns_only_once_it_generates() {
        use stratum_router::worker_registry::WorkerHealth;

        let hung = Arc::new(watch::Sender::new(true));
        let hung_worker = Arc::clone(&hung);
        // Its server answers every probe. Only its generations never end.
        let worker_app = Router::new()
            .route("/api/version", get(|| async { "{}" }))
            .route(
                "/api/generate",
                post(move || {
                    let mut hung = hung_worker.subscribe();
                    async move {
                        hung.wait_for(|hung| !hung).await.expect("test is running");
                        r#"{"response":"hello","done":true}"#
                    }
                }),
            );
        let state = two_worker_state(start_worker(worker_app).await, healthy_worker().await);
        let registry = state.worker_registry.clone().expect("registry");
        registry.set_stall_limit(Duration::from_millis(50));
        // The gateway remembers which model to try from the last completed answer.
        registry.record_completion("worker-1", "fixture", Duration::ZERO, None);
        tokio::spawn(probe_workers(
            Arc::downgrade(&registry),
            reqwest::Client::new(),
            Duration::from_millis(5),
        ));

        let request = build_router(state).oneshot(json_request(HELLO, None));
        let response = tokio::time::timeout(Duration::from_secs(5), request)
            .await
            .expect("the request moved on")
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(registry.health("worker-0"), Some(WorkerHealth::Unavailable));

        hung.send_replace(false);
        tokio::time::timeout(Duration::from_secs(5), async {
            while registry.health("worker-0") != Some(WorkerHealth::Degraded) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("worker readmitted after it generates");
    }

    /// A worker that sends its answer in these pieces, with a pause before each.
    fn slow_worker(pieces: &'static [&'static [u8]], pause: Duration) -> String {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind worker fixture");
        let address = listener.local_addr().expect("worker fixture address");
        std::thread::spawn(move || {
            for connection in listener.incoming() {
                std::thread::spawn(move || {
                    let mut connection = connection.expect("connection");
                    let _ = connection.read(&mut [0; 4096]);
                    let _ = connection.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
                    for piece in pieces {
                        std::thread::sleep(pause);
                        let _ = connection.write_all(piece);
                    }
                });
            }
        });
        format!("http://{address}")
    }

    #[tokio::test]
    async fn an_answer_that_takes_longer_than_the_stall_limit_is_kept() {
        // Cut inside a message and inside a letter, as a network may do it.
        let pieces: &[&[u8]] = &[
            b"{\"response\":\"He\",\"done\":false}\n{\"resp",
            b"onse\":\"ll\xc3",
            b"\xb6\",\"done\":false}\n",
            b"{\"response\":\" there\",\"done\":false}\n",
            b"{\"response\":\"\",\"done\":true,\"eval_count\":3}\n",
        ];
        let pause = Duration::from_millis(100);
        let state = two_worker_state(slow_worker(pieces, pause), healthy_worker().await);
        let registry = state.worker_registry.clone().expect("registry");
        registry.set_stall_limit(pause * 4);
        tokio::spawn(probe_workers(
            Arc::downgrade(&registry),
            reqwest::Client::new(),
            Duration::from_millis(5),
        ));

        let response = build_router(state.clone())
            .oneshot(json_request(HELLO, None))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let reply: serde_json::Value = serde_json::from_slice(&body).expect("JSON");
        assert_eq!(
            reply["choices"][0]["message"]["content"],
            "Hell\u{f6} there"
        );
        assert_eq!(reply["worker_response"]["eval_count"], 3);
        assert_eq!(reply["routed_to_worker"], "worker-0");
    }

    #[tokio::test]
    async fn waiting_requests_are_served_oldest_first() {
        use stratum_router::worker_registry::WorkerHealth;

        // Each worker reports what it gets and answers once it has a permit.
        let (sent, mut received) = tokio::sync::mpsc::unbounded_channel();
        let permits = Arc::new(tokio::sync::Semaphore::new(0));
        let paced_worker = |name: &'static str| {
            let (sent, permits) = (sent.clone(), Arc::clone(&permits));
            start_worker(Router::new().route(
                "/api/generate",
                post(move |Json(request): Json<serde_json::Value>| async move {
                    let prompt = request["prompt"].as_str().expect("prompt").to_string();
                    sent.send((name, prompt)).expect("test is running");
                    permits.acquire().await.expect("open").forget();
                    r#"{"response":"hello","done":true}"#
                }),
            ))
        };
        let (first, second) = (paced_worker("worker-0"), paced_worker("worker-1"));
        let mut state = two_worker_state(first.await, second.await);
        state.max_in_flight_per_worker = 1;
        state.max_waiting_per_worker = 1;
        let send = |prompt: &str| {
            let body = json!({"model": "m", "messages": [{"role": "user", "content": prompt}]});
            let request = json_request(&body.to_string(), None);
            tokio::spawn(build_router(state.clone()).oneshot(request))
        };
        let line_reaches = |length| {
            let line = Arc::clone(&state.line);
            async move {
                while line.len() != length {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }
        };
        let mut next = async || received.recv().await.expect("worker is running");

        tokio::time::timeout(Duration::from_secs(10), async {
            let first = send("first");
            assert_eq!(next().await, ("worker-0", "first".into()));
            let second = send("second");
            assert_eq!(next().await, ("worker-1", "second".into()));
            let third = send("third");
            line_reaches(1).await;
            let left = send("left");
            line_reaches(2).await;
            let refused = send("refused").await.expect("task").expect("response");
            assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
            left.abort();
            line_reaches(1).await;

            // The first request loses its worker. It is older than the one in line.
            let registry = state.worker_registry.as_ref().expect("registry");
            registry.set_health("worker-0", WorkerHealth::Unavailable);
            line_reaches(2).await;
            permits.add_permits(1);
            assert_eq!(next().await, ("worker-1", "first".into()));
            permits.add_permits(1);
            assert_eq!(next().await, ("worker-1", "third".into()));
            permits.add_permits(1);
            for request in [first, second, third] {
                let response = request.await.expect("task").expect("response");
                assert_eq!(response.status(), StatusCode::OK);
            }
        })
        .await
        .expect("nobody waits for ever");
    }

    #[tokio::test]
    async fn a_gateway_that_cannot_log_refuses_and_asks_for_a_restart() {
        let state = two_worker_state(healthy_worker().await, healthy_worker().await);
        // One more event fits. After it, timestamps start again and writes fail.
        state.event_log.clock.update(u64::MAX - 1);
        let mut broken = state.broken.subscribe();
        for expected in [StatusCode::OK, StatusCode::SERVICE_UNAVAILABLE] {
            assert!(!*broken.borrow_and_update());
            let app = build_router(state.clone());
            let response = app.oneshot(json_request(HELLO, None)).await.unwrap();
            assert_eq!(response.status(), expected);
        }
        assert!(*broken.borrow_and_update());
    }

    #[derive(Clone, Copy, Debug)]
    enum Disk {
        Works,
        Stuck,
        Full,
    }

    #[derive(Debug)]
    struct TestDisk {
        data: InMemoryBackend,
        condition: Arc<Mutex<Disk>>,
    }

    impl StorageBackend for TestDisk {
        fn len(&self) -> std::io::Result<u64> {
            self.data.len()
        }
        fn read(&self, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
            self.data.read(offset, len)
        }
        fn set_len(&self, len: u64) -> std::io::Result<()> {
            self.data.set_len(len)
        }
        fn write(&self, offset: u64, data: &[u8]) -> std::io::Result<()> {
            self.data.write(offset, data)
        }
        fn sync_data(&self, _eventual: bool) -> std::io::Result<()> {
            loop {
                match *self.condition.lock().unwrap() {
                    Disk::Works => return Ok(()),
                    Disk::Full => return Err(std::io::ErrorKind::StorageFull.into()),
                    Disk::Stuck => {}
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    /// One worker, and a gateway that logs to a disk under the test's control.
    fn state_with_test_disk(worker: &str) -> (Arc<Mutex<Disk>>, AppState) {
        let condition = Arc::new(Mutex::new(Disk::Works));
        let disk = TestDisk {
            data: InMemoryBackend::new(),
            condition: Arc::clone(&condition),
        };
        let database = Database::builder().create_with_backend(disk).unwrap();
        let mut state = two_worker_state(worker.into(), worker.into());
        state.event_log = Arc::new(AppendOnlyEventLog::in_database(database, "test-node").unwrap());
        (condition, state)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_slow_disk_delays_the_answer_but_not_the_question() {
        let asked = Arc::new(tokio::sync::Notify::new());
        let asked_worker = Arc::clone(&asked);
        let answer = move || {
            asked_worker.notify_one();
            async { r#"{"response":"hello","done":true}"# }
        };
        let worker = start_worker(Router::new().route("/api/generate", post(answer))).await;
        let (disk, state) = state_with_test_disk(&worker);
        *disk.lock().unwrap() = Disk::Stuck;

        // The worker runs on this thread too, so the request must not block it.
        let request = tokio::spawn(build_router(state.clone()).oneshot(json_request(HELLO, None)));
        let question = tokio::time::timeout(Duration::from_secs(5), asked.notified()).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        let is_answered = request.is_finished();
        *disk.lock().unwrap() = Disk::Works;
        question.expect("the question reaches the worker");
        assert!(!is_answered);

        let response = request.await.expect("request task").expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(state.event_log.len().expect("log length"), 1);
    }

    #[tokio::test]
    async fn a_choice_that_cannot_be_written_is_refused_before_the_worker_answers() {
        let silent = || std::future::pending::<StatusCode>();
        let worker = start_worker(Router::new().route("/api/generate", post(silent))).await;
        let (disk, state) = state_with_test_disk(&worker);
        *disk.lock().unwrap() = Disk::Full;
        let request = build_router(state.clone()).oneshot(json_request(HELLO, None));
        let response = tokio::time::timeout(Duration::from_secs(5), request).await;
        let response = response.expect("a refusal at once").expect("response");
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(response.headers().contains_key(header::RETRY_AFTER));
        assert!(*state.broken.borrow());
    }

    #[tokio::test]
    async fn streaming_is_refused_rather_than_ignored() {
        let state = test_state_with_unreachable_worker();
        let body = r#"{"model":"m","stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
        let app = build_router(state.clone());
        let response = app.oneshot(json_request(body, None)).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(state.event_log.is_empty().unwrap());
    }

    #[tokio::test]
    async fn a_client_error_is_not_sent_to_a_second_worker() {
        let not_found = || async { StatusCode::NOT_FOUND };
        let address = start_worker(Router::new().route("/api/generate", post(not_found))).await;
        let state = two_worker_state(address.clone(), address);
        let app = build_router(state.clone());
        let response = app.oneshot(json_request(HELLO, None)).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(state.event_log.len().expect("log length"), 1);
    }

    #[tokio::test]
    async fn a_request_leaves_a_worker_that_freezes() {
        let arrived = Arc::new(tokio::sync::Notify::new());
        let arrived_worker = Arc::clone(&arrived);
        let frozen = start_worker(Router::new().route(
            "/api/generate",
            post(move || {
                arrived_worker.notify_one();
                std::future::pending::<StatusCode>()
            }),
        ))
        .await;
        let state = two_worker_state(frozen, healthy_worker().await);
        let registry = state.worker_registry.clone().expect("registry");
        let request = tokio::spawn(build_router(state).oneshot(json_request(HELLO, None)));
        arrived.notified().await;

        registry.record_probe("worker-0", false);
        registry.record_probe("worker-0", false);
        let response = tokio::time::timeout(Duration::from_secs(5), request)
            .await
            .expect("the request moved on")
            .expect("request task")
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn an_error_reply_to_a_probe_still_shows_a_live_worker() {
        let registry = Arc::new(WorkerRegistry::new());
        registry.register(WorkerSpec::new("alive", healthy_worker().await));
        registry.register(WorkerSpec::new("gone", "http://127.0.0.1:0"));
        let probes = tokio::spawn(probe_workers(
            Arc::downgrade(&registry),
            reqwest::Client::new(),
            Duration::from_millis(5),
        ));
        tokio::time::timeout(Duration::from_secs(5), registry.wait_until_lost("gone"))
            .await
            .expect("silent worker is removed");
        // The live one has no version route, so its probes return 404.
        assert_eq!(registry.routable_workers().len(), 1);
        probes.abort();
    }

    #[tokio::test]
    async fn recovery_probe_readmits_a_worker_once_it_answers() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use stratum_router::worker_registry::WorkerHealth;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local worker fixture");
        let address = listener.local_addr().expect("worker fixture address");
        let up = Arc::new(AtomicBool::new(false));
        let up_in_worker = Arc::clone(&up);
        let worker_app = Router::new().route(
            "/api/version",
            axum::routing::get(move || {
                let up = up_in_worker.load(Ordering::Relaxed);
                async move {
                    if up {
                        StatusCode::OK
                    } else {
                        StatusCode::SERVICE_UNAVAILABLE
                    }
                }
            }),
        );
        let worker = tokio::spawn(async move { axum::serve(listener, worker_app).await });

        let registry = Arc::new(WorkerRegistry::new());
        registry.register(WorkerSpec::new("worker-0", format!("http://{address}")));
        registry.set_health("worker-0", WorkerHealth::Unavailable);
        let probe = tokio::spawn(probe_workers(
            Arc::downgrade(&registry),
            reqwest::Client::new(),
            Duration::from_millis(10),
        ));

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(registry.health("worker-0"), Some(WorkerHealth::Unavailable));

        up.store(true, Ordering::Relaxed);
        tokio::time::timeout(Duration::from_secs(5), async {
            while registry.health("worker-0") != Some(WorkerHealth::Degraded) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("worker readmitted after it answers");

        drop(registry);
        tokio::time::timeout(Duration::from_secs(5), probe)
            .await
            .expect("probe stops with the registry")
            .expect("probe does not panic");
        worker.abort();
    }

    #[tokio::test]
    async fn client_errors_leave_worker_healthy_while_server_errors_degrade_it() {
        use stratum_router::worker_registry::WorkerHealth;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local worker fixture");
        let address = listener.local_addr().expect("worker fixture address");
        let worker_app = Router::new().route(
            "/api/generate",
            post(|Json(request): Json<serde_json::Value>| async move {
                if request["model"] == "missing" {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::INTERNAL_SERVER_ERROR
                }
            }),
        );
        let worker = tokio::spawn(async move { axum::serve(listener, worker_app).await });
        let log_path = std::env::temp_dir().join(format!(
            "stratum-gateway-client-error-{}.redb",
            uuid::Uuid::new_v4()
        ));
        let state = AppState::with_semantic_router(
            "test-node",
            &log_path,
            vec![WorkerSpec::new("worker-0", format!("http://{address}"))],
            "http://127.0.0.1:0",
        );
        let registry = state.worker_registry.as_ref().expect("worker registry");

        for (model, requests, expected) in [
            ("missing", 20, WorkerHealth::Healthy),
            ("broken", 3, WorkerHealth::Degraded),
        ] {
            let body = json!({"model": model, "messages": [{"role": "user", "content": "hi"}]});
            for _ in 0..requests {
                let response = build_router(state.clone())
                    .oneshot(json_request(&body.to_string(), None))
                    .await
                    .expect("gateway response");
                assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
                // The worker did start on it, so nothing says that a later try helps.
                assert!(!response.headers().contains_key(header::RETRY_AFTER));
            }
            assert_eq!(registry.health("worker-0"), Some(expected), "{model}");
        }

        worker.abort();
        drop(state);
        std::fs::remove_file(log_path).expect("remove temporary fixture log");
    }

    #[tokio::test]
    async fn invalid_worker_replies_degrade_worker_until_a_valid_completion() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use stratum_router::worker_registry::WorkerHealth;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local worker fixture");
        let address = listener.local_addr().expect("worker fixture address");
        let reply_number = Arc::new(AtomicUsize::new(0));
        let worker_app = Router::new().route(
            "/api/generate",
            post(move |Json(request): Json<serde_json::Value>| {
                let reply = reply_number.fetch_add(1, Ordering::Relaxed);
                async move {
                    if request["options"]["num_predict"] != 17 || request["stream"] != true {
                        return "invalid worker options";
                    }
                    match reply {
                        0 => "invalid response",
                        1 => r#"{"error":"worker did not complete"}"#,
                        2 => r#"{"response":"partial","done":false}"#,
                        _ => r#"{"response":"hello","done":true}"#,
                    }
                }
            }),
        );
        let worker = tokio::spawn(async move { axum::serve(listener, worker_app).await });

        let log_path = std::env::temp_dir().join(format!(
            "stratum-gateway-invalid-reply-{}.redb",
            uuid::Uuid::new_v4()
        ));
        let state = AppState::with_semantic_router(
            "test-node",
            &log_path,
            vec![WorkerSpec::new("worker-0", format!("http://{address}"))],
            "http://127.0.0.1:0",
        );
        let registry = state.worker_registry.as_ref().expect("worker registry");
        let body =
            r#"{"model":"fixture","max_tokens":17,"messages":[{"role":"user","content":"hi"}]}"#;

        for _ in 0..3 {
            let result = build_router(state.clone())
                .oneshot(json_request(body, None))
                .await
                .expect("gateway response");
            assert_eq!(result.status(), StatusCode::BAD_GATEWAY);
        }
        assert_eq!(registry.health("worker-0"), Some(WorkerHealth::Degraded));

        let result = build_router(state.clone())
            .oneshot(json_request(body, None))
            .await
            .expect("gateway response");
        assert_eq!(result.status(), StatusCode::OK);
        assert_eq!(registry.health("worker-0"), Some(WorkerHealth::Healthy));

        worker.abort();
        let _ = worker.await;
        drop(state);
        std::fs::remove_file(log_path).expect("remove temporary fixture log");
    }
}
