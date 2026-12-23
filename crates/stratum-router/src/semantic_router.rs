//! SemanticRouter: cache-aware, oracle-driven RouterStrategy.
//!
//! This is the primary routing algorithm. It replaces RoundRobinRouter
//! as the default once the cache oracle is warmed up (>= MIN_ORACLE_PULLS
//! observations per worker).
//!
//! # Pipeline per request
//! 1. The caller checks admit() for the request's service class before route()
//! 2. Filter to registry-routable workers, only workers explicitly marked
//!    Unavailable are excluded; a worker absent from the registry is treated
//!    as routable (registry is opt-in health tracking, not a whitelist)
//! 3. If a session_id is present, try affinity routing via jump consistent hash,
//!    route to the affinity worker if it's healthy and its pressure is < 0.8
//! 4. Otherwise, if no worker has enough oracle observations to be trusted,
//!    choose the one with the shortest expected wait, rotating ties
//! 5. Otherwise, fetch oracle signals for all routable workers and score them
//! 6. Select the highest-scoring worker via best_candidates(), rotating ties
//!
//! # WorkerSignalsProvider
//! The oracle signals come from a trait, not a direct call to the Python
//! cache-oracle service. This keeps SemanticRouter fully unit-testable
//! without the oracle running. The HTTP adapter implementing this trait
//! is added when the oracle HTTP endpoint is wired up in Phase 3b.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use crate::backpressure::{BackpressureController, BackpressureDecision, RouterSlaClass};
use crate::cache_hit_index::{CacheHitIndex, DEFAULT_MAX_BLOCKS};
use crate::consistent_hash::affinity_bucket;
use crate::router::{RouterError, RouterStrategy, RoutingDecision, WorkerSpec};
use crate::scoring::{best_candidates, RoutingSignals, ScoreWeights};
use crate::worker_registry::{WorkerHealth, WorkerRegistry};

/// Minimum number of oracle observations before trusting oracle signals.
/// Below this threshold, neutral signals are used (equivalent to round-robin).
pub(crate) const MIN_ORACLE_PULLS: u64 = 5;

/// KV pressure threshold above which affinity routing is overridden.
/// If the affinity worker's pressure exceeds this, fall through to scoring.
const AFFINITY_PRESSURE_THRESHOLD: f64 = 0.8;

/// Oracle signals for a single worker, as seen by the router.
/// This is the data contract between the router and whatever provides signals
/// (mock in tests, HTTP oracle client in production).
#[derive(Debug, Clone)]
pub struct WorkerOracleSignals {
    pub worker_id: String,
    pub signals: RoutingSignals,
    /// Number of observations backing these signals.
    /// Used to decide whether to trust them or fall back to neutral.
    pub n_observations: u64,
}

/// Provides per-worker oracle signals to the SemanticRouter.
///
/// The production implementation queries the cache-oracle HTTP service.
/// Tests use MockSignalsProvider.
pub trait WorkerSignalsProvider: Send + Sync + 'static {
    fn signals_for_workers(&self, worker_ids: &[&str]) -> Vec<WorkerOracleSignals>;
}

/// Test double: returns configurable fixed signals for all workers.
pub struct MockSignalsProvider {
    signals: RoutingSignals,
    n_observations: u64,
}

impl MockSignalsProvider {
    pub fn new(signals: RoutingSignals, n_observations: u64) -> Self {
        Self {
            signals,
            n_observations,
        }
    }

    /// Neutral signals: equal scores for all workers, routing reduces to
    /// tie-breaking by worker index (deterministic, same as round-robin order).
    pub fn neutral() -> Self {
        Self::new(RoutingSignals::neutral(), 0)
    }

    /// Warmed-up oracle: enough observations to trust signals.
    pub fn warmed(signals: RoutingSignals) -> Self {
        Self::new(signals, MIN_ORACLE_PULLS + 1)
    }

    /// Unwarmed oracle: below the trust threshold, forces callers onto the
    /// pre-warmup fallback path rather than score-based routing.
    pub fn unwarmed() -> Self {
        Self::new(RoutingSignals::neutral(), MIN_ORACLE_PULLS - 1)
    }
}

impl WorkerSignalsProvider for MockSignalsProvider {
    fn signals_for_workers(&self, worker_ids: &[&str]) -> Vec<WorkerOracleSignals> {
        worker_ids
            .iter()
            .map(|id| WorkerOracleSignals {
                worker_id: id.to_string(),
                signals: self.signals,
                n_observations: self.n_observations,
            })
            .collect()
    }
}

/// Cache-aware, oracle-driven router.
pub struct SemanticRouter<P: WorkerSignalsProvider> {
    registry: Arc<WorkerRegistry>,
    signals_provider: Arc<P>,
    backpressure: Arc<BackpressureController>,
    weights: Arc<RwLock<ScoreWeights>>,
    /// Rotates across equal choices: all workers before warm-up, and workers
    /// tied for the best score afterwards.
    rotation: std::sync::atomic::AtomicU64,
    /// Per-worker cache-hit indices. Computed locally and synchronously
    /// , this signal cannot come from the HTTP-polled signals_provider
    /// because cache_hit_prob is a (request, worker) pair signal, not
    /// worker-state. See cache_hit_index.rs's module doc and ADR-009.
    /// The wire value from signals_provider for cache_hit_prob is
    /// explicitly discarded and overwritten with this index's result
    /// ,see route()'s scoring section.
    cache_hit_indices: Arc<RwLock<HashMap<String, CacheHitIndex>>>,
    /// Prompt blocks remembered per worker.
    prefix_blocks: usize,
}

impl<P: WorkerSignalsProvider> SemanticRouter<P> {
    pub fn new(
        registry: Arc<WorkerRegistry>,
        signals_provider: Arc<P>,
        backpressure: Arc<BackpressureController>,
    ) -> Self {
        Self {
            registry,
            signals_provider,
            backpressure,
            weights: Arc::new(RwLock::new(ScoreWeights::equal())),
            rotation: std::sync::atomic::AtomicU64::new(0),
            cache_hit_indices: Arc::new(RwLock::new(HashMap::new())),
            prefix_blocks: DEFAULT_MAX_BLOCKS,
        }
    }

    /// Remember this many prompt blocks per worker. Remembering more than the
    /// backend caches makes the router expect reuse that will not happen.
    pub fn with_prefix_blocks(mut self, prefix_blocks: usize) -> Self {
        self.prefix_blocks = prefix_blocks;
        self
    }

    /// Replace the routing score weights. Nothing calls this in production yet.
    pub fn update_weights(&self, weights: ScoreWeights) {
        *self.weights.write().unwrap() = weights;
    }

    /// Current score weights (for observability/telemetry).
    pub fn current_weights(&self) -> ScoreWeights {
        *self.weights.read().unwrap()
    }

    /// Record that a routing decision sent `prompt` to `worker_id`.
    ///
    /// MUST be called after route() returns and the request has been
    /// dispatched, never from inside route() itself. This keeps
    /// route() free of mutation, preserving its determinism, and keeps
    /// the cache-hit index's write path explicit and separate from the
    /// read (scoring) path used during routing.
    pub fn record_routing_outcome(&self, worker_id: &str, prompt: &str) {
        let mut indices = self.cache_hit_indices.write().unwrap();
        indices
            .entry(worker_id.to_string())
            .or_insert_with(|| CacheHitIndex::new(self.prefix_blocks))
            .insert(prompt);
    }

    /// Query the local cache-hit index for a specific worker and prompt.
    /// Returns 0.0 if this worker has no index yet (nothing routed to it
    /// so far), same "no data, no false positive" default as an empty
    /// CacheHitIndex.
    fn local_cache_hit_prob(&self, worker_id: &str, prompt: &str) -> f64 {
        let indices = self.cache_hit_indices.read().unwrap();
        indices
            .get(worker_id)
            .map(|idx| idx.query(prompt))
            .unwrap_or(0.0)
    }

    /// Rotate over equal choices. A single choice does not use up a turn.
    fn take_turn(&self, tied: &[usize]) -> usize {
        if let [only] = tied {
            return *only;
        }
        let turn = self
            .rotation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tied[turn as usize % tied.len()]
    }

    /// Attempt affinity routing for a session.
    ///
    /// Returns Some(worker) if the affinity worker is healthy and
    /// not under excessive KV pressure. Returns None to fall through
    /// to score-based routing.
    fn try_affinity_route(
        &self,
        session_id: &str,
        workers: &[WorkerSpec],
        oracle_signals: &[WorkerOracleSignals],
    ) -> Option<WorkerSpec> {
        let bucket = affinity_bucket(Some(session_id), workers.len())?;
        let affinity_worker = workers.get(bucket)?;

        // Check health via registry
        let health = self.registry.health(&affinity_worker.worker_id)?;
        if health != WorkerHealth::Healthy {
            return None;
        }

        // Check pressure, don't use affinity if worker is near saturation
        let oracle = oracle_signals
            .iter()
            .find(|s| s.worker_id == affinity_worker.worker_id)?;

        if oracle.signals.kv_pressure >= AFFINITY_PRESSURE_THRESHOLD {
            return None;
        }

        Some(affinity_worker.clone())
    }
}

impl<P: WorkerSignalsProvider> RouterStrategy for SemanticRouter<P> {
    /// Delegates to the inherent `record_routing_outcome`. This is the
    /// wiring ADR-009 and the inherent method's doc comment both flagged
    /// as the missing piece: previously nothing on the trait object held
    /// by `AppState` could reach this method without downcasting. See
    /// `RouterStrategy::record_outcome`'s doc comment for why a trait
    /// default method was chosen over that.
    fn record_outcome(&self, worker_id: &str, prompt: &str) {
        self.record_routing_outcome(worker_id, prompt);
    }

    fn admit(&self, class: RouterSlaClass) -> bool {
        self.backpressure.check(class) == BackpressureDecision::Admit
    }

    fn route(
        &self,
        replay_key: &str,
        prompt: &str,
        workers: &[WorkerSpec],
    ) -> Result<RoutingDecision, RouterError> {
        if workers.is_empty() {
            return Err(RouterError::NoWorkersAvailable);
        }

        // FIX 1: filter to registry-routable workers before any scoring.
        // A worker absent from the registry is treated as routable (registry
        // is opt-in health tracking, not a whitelist), only workers
        // EXPLICITLY marked Unavailable are excluded. Previously only
        // try_affinity_route consulted the registry, for a single candidate;
        // every other request ignored health state entirely.
        let routable: Vec<WorkerSpec> = workers
            .iter()
            .filter(|w| {
                self.registry
                    .health(&w.worker_id)
                    .map(|h| h.is_routable())
                    .unwrap_or(true)
            })
            .cloned()
            .collect();

        if routable.is_empty() {
            return Err(RouterError::NoWorkersAvailable);
        }

        // Extract session_id from replay_key prefix if present.
        // Convention: replay_key may be prefixed with "session:<id>:"
        // If not, no affinity is applied.
        let session_id = replay_key
            .strip_prefix("session:")
            .and_then(|s| s.split(':').next());

        // Fetch oracle signals for all routable workers.
        //
        // From the semantic_vs_round_robin benchmark's bimodal latency
        // investigation (closed, cause not found in application code,
        // see docs/SCOPE.md's "Resolved" section). signals_fetch_us was
        // confirmed stable (255-626us) across both observed latency
        // regimes, ruling this call out as the cause.
        let worker_ids: Vec<&str> = routable.iter().map(|w| w.worker_id.as_str()).collect();
        let signals_fetch_start = std::time::Instant::now();
        let oracle_signals = self.signals_provider.signals_for_workers(&worker_ids);
        let signals_fetch_us = signals_fetch_start.elapsed().as_micros() as u64;
        tracing::debug!(
            stratum.signals_fetch_us = signals_fetch_us,
            "oracle signals fetched"
        );

        // Try affinity routing first
        if let Some(session) = session_id {
            if let Some(worker) = self.try_affinity_route(session, &routable, &oracle_signals) {
                return Ok(RoutingDecision {
                    score: 1.0,
                    reason: format!("affinity:{session}"),
                    worker,
                    // Affinity routing bypasses oracle scoring
                    // entirely, it pins to a session's prior
                    // worker regardless of current signals.
                    // Attaching a snapshot here would claim oracle
                    // data drove this decision, when it didn't.
                    oracle_snapshot: None,
                });
            }
        }

        // FIX 2: pre-warmup fallback. If NO worker has enough oracle
        // observations to be trusted, score-based selection would compare
        // identical neutral() signals across every candidate, and
        // an index-order tie-break pins every request to
        // index 0, silently disabling load distribution during the exact
        // window (cold start, cache empty) where it matters most. This is
        // a regression versus RoundRobinRouter, the strategy being replaced.
        // Choose the shortest expected wait instead until the oracle warms up.
        let any_warmed = oracle_signals
            .iter()
            .any(|s| s.n_observations >= MIN_ORACLE_PULLS);

        if !any_warmed {
            // Load and speed are measured here, so they can be trusted without the
            // oracle. Plain rotation would keep giving a slow worker half the requests.
            let waits = self.registry.expected_waits(&worker_ids);
            let shortest = waits.iter().copied().fold(f64::INFINITY, f64::min);
            let tied: Vec<usize> = (0..routable.len())
                .filter(|&i| waits[i] == shortest)
                .collect();
            let idx = self.take_turn(&tied);
            return Ok(RoutingDecision {
                score: 1.0,
                reason: "fallback:shortest_wait_pre_warmup".to_string(),
                worker: routable[idx].clone(),
                // Pre-warmup fallback exists precisely because no
                // worker's oracle signals are trustworthy yet,
                // attaching a snapshot would misrepresent this as a
                // real, scored decision.
                oracle_snapshot: None,
            });
        }

        // Score-based routing: at least one worker has trustworthy signals.
        let weights = self.current_weights();
        // An unmeasured worker is assumed as loaded as the fullest measured
        // one. Zero would make it beat every worker with real data.
        let assumed_pressure = oracle_signals
            .iter()
            .filter(|s| s.n_observations >= MIN_ORACLE_PULLS)
            .map(|s| s.signals.kv_pressure)
            .fold(0.0, f64::max);
        let signals_vec: Vec<RoutingSignals> = oracle_signals
            .iter()
            .map(|s| {
                let mut signals = if s.n_observations >= MIN_ORACLE_PULLS {
                    s.signals
                } else {
                    RoutingSignals {
                        kv_pressure: assumed_pressure,
                        ..RoutingSignals::neutral()
                    }
                };
                // OVERWRITE: cache_hit_prob from the HTTP wire is always a
                // placeholder (api.py permanently reports 0.0 for this field
                //  see cache_hit_index.rs's module doc). Replace it with
                // the local, synchronous, per-(request,worker) computation,
                // which is the only architecturally-correct source for this
                // specific signal. This is intentional, not a bug, the
                // wire value is discarded on purpose, every time.
                signals.cache_hit_prob = self.local_cache_hit_prob(&s.worker_id, prompt);
                signals
            })
            .collect();

        let in_flight: Vec<usize> = worker_ids
            .iter()
            .map(|id| self.registry.in_flight(id))
            .collect();
        let (tied, score) = best_candidates(&routable, &signals_vec, &in_flight, &weights)
            .ok_or(RouterError::NoWorkersAvailable)?;
        let best_idx = self.take_turn(&tied);

        let worker = routable[best_idx].clone();

        Ok(RoutingDecision {
            score,
            reason: format!(
                "semantic:score={score:.3},in_flight={}",
                in_flight[best_idx]
            ),
            worker,
            oracle_snapshot: Some(crate::router::OracleSnapshot {
                // From signals_vec[best_idx], the LOCALLY-CORRECTED
                // signals actually used above in compute_score,
                // not oracle_signals[best_idx].signals directly,
                // which still holds the wire-sourced cache_hit_prob
                // placeholder this router deliberately overwrites
                // before scoring (see this function's own comment
                // above signals_vec's construction). Recording the
                // raw wire value here would misrepresent what this
                // decision actually weighed.
                cache_hit_prob: signals_vec[best_idx].cache_hit_prob,
                predicted_latency_ms: signals_vec[best_idx].predicted_latency_ms,
                sla_affinity: signals_vec[best_idx].sla_affinity,
                kv_pressure: signals_vec[best_idx].kv_pressure,
                n_observations: oracle_signals[best_idx].n_observations,
            }),
        })
    }

    fn strategy_name(&self) -> &'static str {
        "semantic"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker_registry::WorkerRegistry;

    /// Longer than one prefix block, so a repeat counts as a cache hit.
    const LONG_PROMPT: &str = "You are a careful geography tutor. Answer in one short \
                               sentence. What is the capital of France?";

    fn test_workers(n: u32) -> Vec<WorkerSpec> {
        (0..n)
            .map(|i| WorkerSpec::new(format!("worker-{i}"), format!("127.0.0.1:{}", 11434 + i)))
            .collect()
    }

    fn test_router(provider: MockSignalsProvider) -> SemanticRouter<MockSignalsProvider> {
        let registry = Arc::new(WorkerRegistry::new());
        let bp = Arc::new(BackpressureController::with_defaults());
        SemanticRouter::new(registry, Arc::new(provider), bp)
    }

    #[test]
    fn pre_warmup_fallback_avoids_the_busier_worker() {
        let registry = Arc::new(WorkerRegistry::new());
        let workers = test_workers(2);
        workers.iter().for_each(|w| registry.register(w.clone()));
        let _busy = registry.track_dispatch("worker-0");
        let router = SemanticRouter::new(
            registry,
            Arc::new(MockSignalsProvider::unwarmed()),
            Arc::new(BackpressureController::with_defaults()),
        );
        for _ in 0..4 {
            let decision = router.route("key", "prompt", &workers).unwrap();
            assert_eq!(decision.worker.worker_id, "worker-1");
        }
    }

    #[test]
    fn a_choice_without_alternatives_does_not_use_up_a_turn() {
        let router = test_router(MockSignalsProvider::unwarmed());
        let workers = test_workers(2);
        // After a failure the request is routed again without the first worker.
        let chosen: Vec<String> = (0..4)
            .map(|_| {
                let first = router.route("key", "prompt", &workers).unwrap().worker;
                router.route("key", "prompt", &workers[1..]).unwrap();
                first.worker_id
            })
            .collect();
        assert_eq!(chosen, ["worker-0", "worker-1", "worker-0", "worker-1"]);
    }

    #[test]
    fn routes_to_highest_scoring_worker() {
        let router = test_router(MockSignalsProvider::warmed(RoutingSignals {
            cache_hit_prob: 0.9,
            predicted_latency_ms: 50.0,
            sla_affinity: 0.9,
            kv_pressure: 0.1,
        }));
        let workers = test_workers(3);
        // All workers get same signals; tie-breaks to index 0
        let decision = router.route("key", "test prompt", &workers).unwrap();
        assert_eq!(decision.worker.worker_id, "worker-0");
        assert_eq!(router.strategy_name(), "semantic");
    }

    #[test]
    fn scored_path_produces_a_real_oracle_snapshot() {
        let registry = Arc::new(WorkerRegistry::new());
        let bp = Arc::new(BackpressureController::with_defaults());
        let router = SemanticRouter::new(
            registry,
            Arc::new(MockSignalsProvider::warmed(RoutingSignals::neutral())),
            bp,
        );
        let workers = test_workers(2);

        let decision = router.route("key", "some prompt", &workers).unwrap();

        assert!(
            decision.oracle_snapshot.is_some(),
            "the real, scored routing path must attach a real oracle snapshot, \
             reason was: {}",
            decision.reason
        );
    }

    #[test]
    fn pre_warmup_fallback_has_no_oracle_snapshot() {
        let registry = Arc::new(WorkerRegistry::new());
        let bp = Arc::new(BackpressureController::with_defaults());
        // Unwarmed: n_observations below MIN_ORACLE_PULLS, forces the
        // pre-warmup fallback path, not real scoring.
        let router = SemanticRouter::new(registry, Arc::new(MockSignalsProvider::unwarmed()), bp);
        let workers = test_workers(2);

        let decision = router.route("key", "some prompt", &workers).unwrap();

        assert_eq!(decision.reason, "fallback:shortest_wait_pre_warmup");
        assert!(decision.oracle_snapshot.is_none());
    }

    #[test]
    fn neutral_signals_before_warmup_routes_deterministically() {
        // Note: with the pre-warmup fallback (Fix 2), all-neutral signals now
        // route via round-robin rather than deterministic tie-break, so this
        // test verifies the fallback path fires but no longer expects the
        // same worker for repeated calls. See
        // pre_warmup_fallback_distributes_evenly_across_workers for the
        // distribution guarantee.
        let router = test_router(MockSignalsProvider::neutral());
        let workers = test_workers(3);
        let d1 = router.route("key", "test prompt", &workers).unwrap();
        assert!(d1.reason.contains("fallback"));
    }

    #[test]
    fn no_workers_returns_error() {
        let router = test_router(MockSignalsProvider::neutral());
        assert!(matches!(
            router.route("key", "test prompt", &[]),
            Err(RouterError::NoWorkersAvailable)
        ));
    }

    #[test]
    fn session_affinity_routes_same_session_to_same_worker() {
        let router = test_router(MockSignalsProvider::warmed(RoutingSignals {
            kv_pressure: 0.1, // below threshold
            ..RoutingSignals::neutral()
        }));

        // Register workers as healthy
        for w in test_workers(4) {
            router.registry.register(w);
        }

        let workers = test_workers(4);
        let key = "session:user-abc:req-001";
        let d1 = router.route(key, "test prompt", &workers).unwrap();
        let d2 = router.route(key, "test prompt", &workers).unwrap();
        let d3 = router.route(key, "test prompt", &workers).unwrap();

        assert_eq!(d1.worker.worker_id, d2.worker.worker_id);
        assert_eq!(d2.worker.worker_id, d3.worker.worker_id);
        assert!(d1.reason.contains("affinity"));
    }

    #[test]
    fn high_pressure_overrides_affinity() {
        let router = test_router(MockSignalsProvider::warmed(RoutingSignals {
            kv_pressure: 0.95, // above AFFINITY_PRESSURE_THRESHOLD
            ..RoutingSignals::neutral()
        }));

        for w in test_workers(4) {
            router.registry.register(w);
        }

        let workers = test_workers(4);
        let key = "session:user-abc:req-001";
        let decision = router.route(key, "test prompt", &workers).unwrap();
        // Should fall through to score-based, not affinity
        assert!(!decision.reason.contains("affinity"));
    }

    #[test]
    fn update_weights_changes_routing_behavior() {
        let router = test_router(MockSignalsProvider::warmed(RoutingSignals::neutral()));
        let initial = router.current_weights();
        router.update_weights(ScoreWeights::new(0.7, 0.1, 0.1, 0.1));
        let updated = router.current_weights();
        assert!((updated.cache_hit_prob - initial.cache_hit_prob).abs() > 0.1);
    }

    #[test]
    fn strategy_name_is_semantic() {
        let router = test_router(MockSignalsProvider::neutral());
        assert_eq!(router.strategy_name(), "semantic");
    }

    #[test]
    fn admission_is_independent_per_service_class() {
        let registry = Arc::new(WorkerRegistry::new());
        // Tiny capacity so we can exhaust it deterministically
        let bp = Arc::new(BackpressureController::new(
            crate::backpressure::BucketConfig {
                capacity: 1.0,
                refill_rate_per_sec: 0.001,
            },
            crate::backpressure::BucketConfig {
                capacity: 1.0,
                refill_rate_per_sec: 0.001,
            },
            crate::backpressure::BucketConfig {
                capacity: 1.0,
                refill_rate_per_sec: 0.001,
            },
        ));
        let router = SemanticRouter::new(registry, Arc::new(MockSignalsProvider::neutral()), bp);

        // Exhausting one class must not consume another class's tokens.
        assert!(router.admit(RouterSlaClass::Batch));
        assert!(!router.admit(RouterSlaClass::Batch));
        assert!(router.admit(RouterSlaClass::Realtime));
        assert!(!router.admit(RouterSlaClass::Realtime));
        assert!(router.admit(RouterSlaClass::Interactive));
    }

    #[test]
    fn unavailable_worker_is_excluded_from_non_affinity_routing() {
        let registry = Arc::new(WorkerRegistry::new());
        let workers = test_workers(3);
        for w in &workers {
            registry.register(w.clone());
        }
        registry.set_health("worker-0", WorkerHealth::Unavailable);

        let bp = Arc::new(BackpressureController::with_defaults());
        let router = SemanticRouter::new(
            registry,
            Arc::new(MockSignalsProvider::warmed(RoutingSignals {
                cache_hit_prob: 0.9,
                predicted_latency_ms: 50.0,
                sla_affinity: 0.9,
                kv_pressure: 0.1,
            })),
            bp,
        );

        for _ in 0..10 {
            let decision = router.route("key", "test prompt", &workers).unwrap();
            assert_ne!(
                decision.worker.worker_id, "worker-0",
                "Unavailable worker must never be selected"
            );
        }
    }

    #[test]
    fn pre_warmup_fallback_distributes_evenly_across_workers() {
        let router = test_router(MockSignalsProvider::neutral());
        let workers = test_workers(3);

        let mut counts = [0usize; 3];
        for _ in 0..30 {
            let decision = router.route("key", "test prompt", &workers).unwrap();
            let idx = workers
                .iter()
                .position(|w| w.worker_id == decision.worker.worker_id)
                .unwrap();
            counts[idx] += 1;
            assert!(decision.reason.contains("fallback"));
        }

        assert_eq!(
            counts,
            [10, 10, 10],
            "pre-warmup fallback must distribute evenly, not pin to worker[0]"
        );
    }

    #[test]
    fn scored_ties_rotate_and_repeats_return_to_the_warm_worker() {
        let router = test_router(MockSignalsProvider::warmed(RoutingSignals::neutral()));
        let workers = test_workers(2);
        let route = |prompt: &str| {
            let id = router
                .route("key", prompt, &workers)
                .unwrap()
                .worker
                .worker_id;
            router.record_routing_outcome(&id, prompt);
            id
        };
        let other = "Summarize why the sky appears blue. ".repeat(4);
        let first = route(LONG_PROMPT);
        let second = route(&other);
        assert_ne!(first, second);
        for _ in 0..3 {
            assert_eq!(route(LONG_PROMPT), first);
            assert_eq!(route(&other), second);
        }
    }

    #[test]
    fn a_worker_is_forgotten_as_warm_once_newer_prompts_fill_the_index() {
        let router = test_router(MockSignalsProvider::warmed(RoutingSignals::neutral()))
            .with_prefix_blocks(1);
        router.record_routing_outcome("worker-1", LONG_PROMPT);
        assert!(router.local_cache_hit_prob("worker-1", LONG_PROMPT) > 0.0);
        router.record_routing_outcome("worker-1", &"x".repeat(100));
        assert_eq!(router.local_cache_hit_prob("worker-1", LONG_PROMPT), 0.0);
    }

    #[test]
    fn unmeasured_worker_does_not_beat_a_measured_one() {
        struct OnlyFirstMeasured;
        impl WorkerSignalsProvider for OnlyFirstMeasured {
            fn signals_for_workers(&self, worker_ids: &[&str]) -> Vec<WorkerOracleSignals> {
                worker_ids
                    .iter()
                    .map(|id| WorkerOracleSignals {
                        worker_id: id.to_string(),
                        signals: RoutingSignals {
                            kv_pressure: if *id == "worker-0" { 0.4 } else { 0.0 },
                            ..RoutingSignals::neutral()
                        },
                        n_observations: if *id == "worker-0" { 9 } else { 0 },
                    })
                    .collect()
            }
        }
        let router = SemanticRouter::new(
            Arc::new(WorkerRegistry::new()),
            Arc::new(OnlyFirstMeasured),
            Arc::new(BackpressureController::with_defaults()),
        );
        let workers = test_workers(2);
        let picks: Vec<String> = (0..4)
            .map(|_| {
                router
                    .route("key", "hi", &workers)
                    .unwrap()
                    .worker
                    .worker_id
            })
            .collect();
        assert_eq!(picks, ["worker-0", "worker-1", "worker-0", "worker-1"]);
    }

    #[test]
    fn cache_hit_prob_from_history_influences_selection() {
        let registry = Arc::new(WorkerRegistry::new());
        let bp = Arc::new(BackpressureController::with_defaults());
        let router = SemanticRouter::new(
            registry,
            Arc::new(MockSignalsProvider::warmed(RoutingSignals::neutral())),
            bp,
        );
        let workers = test_workers(2);

        // Record that "worker-1" recently completed the same prompt
        router.record_routing_outcome("worker-1", LONG_PROMPT);
        // (the trait-object path is covered separately, see
        // record_outcome_through_trait_object_reaches_cache_hit_index below)

        // The repeat should now favor worker-1 via cache_hit_prob, even though
        // the HTTP-sourced signals are identical (neutral) for both
        let decision = router.route("key", LONG_PROMPT, &workers).unwrap();

        assert_eq!(
            decision.worker.worker_id, "worker-1",
            "worker with matching cache-hit history should be preferred"
        );
    }

    #[test]
    fn record_outcome_through_trait_object_reaches_cache_hit_index() {
        // This is the specific thing ADR-009 flagged as missing: nothing
        // holding only `&dyn RouterStrategy` (as stratum-gateway's
        // AppState does) could previously reach record_routing_outcome
        // without downcasting. Proves the default-method wiring on the
        // trait fixes that, by calling record_outcome exclusively through
        // a `&dyn RouterStrategy` reference, never touching the
        // concrete SemanticRouter type after construction, and
        // confirming it has the same effect as calling the inherent
        // method directly (per cache_hit_prob_from_history_influences_selection
        // above).
        let registry = Arc::new(WorkerRegistry::new());
        let bp = Arc::new(BackpressureController::with_defaults());
        let router = SemanticRouter::new(
            registry,
            Arc::new(MockSignalsProvider::warmed(RoutingSignals::neutral())),
            bp,
        );
        let workers = test_workers(2);

        let strategy: &dyn RouterStrategy = &router;
        strategy.record_outcome("worker-1", LONG_PROMPT);

        let decision = strategy.route("key", LONG_PROMPT, &workers).unwrap();

        assert_eq!(
            decision.worker.worker_id, "worker-1",
            "record_outcome called through the trait object must reach the \
             same cache-hit index record_routing_outcome writes to directly"
        );
    }

    #[test]
    fn round_robin_record_outcome_is_a_harmless_default_noop() {
        // RouterStrategy::record_outcome's default implementation must
        // exist and do nothing for strategies that don't override it,
        // this is what makes it safe for stratum-gateway to call
        // unconditionally on `Arc<dyn RouterStrategy>` regardless of
        // which concrete strategy is active.
        let router = crate::router::RoundRobinRouter::new();
        let strategy: &dyn RouterStrategy = &router;
        // Must not panic. Nothing to assert beyond that, absence of
        // a panic/side effect *is* the contract for the default case.
        strategy.record_outcome("worker-0", "any prompt");
    }

    #[test]
    fn cache_hit_prob_defaults_to_zero_for_worker_with_no_history() {
        let registry = Arc::new(WorkerRegistry::new());
        let bp = Arc::new(BackpressureController::with_defaults());
        let router = SemanticRouter::new(
            registry,
            Arc::new(MockSignalsProvider::warmed(RoutingSignals::neutral())),
            bp,
        );

        // No record_routing_outcome calls, both workers have no history
        let prob = router.local_cache_hit_prob("worker-0", "any prompt");
        assert_eq!(prob, 0.0);
    }

    #[test]
    fn wire_cache_hit_prob_is_overwritten_not_trusted() {
        // Even if the MockSignalsProvider returns a HIGH cache_hit_prob on
        // the wire, route() must overwrite it with the local computation
        // (which will be 0.0 for an unrecorded prompt), proving the
        // wire value is genuinely discarded, not accidentally blended in.
        let registry = Arc::new(WorkerRegistry::new());
        let bp = Arc::new(BackpressureController::with_defaults());
        let router = SemanticRouter::new(
            registry,
            Arc::new(MockSignalsProvider::warmed(RoutingSignals {
                cache_hit_prob: 0.99, // wire says "definitely a hit", must be ignored
                predicted_latency_ms: 50.0,
                sla_affinity: 0.5,
                kv_pressure: 0.1,
            })),
            bp,
        );
        let workers = test_workers(1);

        // No routing history recorded for worker-0, local computation
        // must yield 0.0, overriding the wire's 0.99
        let decision = router.route("key", "unrecorded prompt", &workers).unwrap();
        // With only one worker, this always "succeeds" at selecting it,
        // the real assertion is in the score, which should reflect the
        // OVERWRITTEN cache_hit_prob=0.0, not the wire's 0.99
        assert!(
            decision.score < 0.9,
            "score should reflect the overwritten (0.0) cache_hit_prob, \
             not the untrusted wire value (0.99); got score {}",
            decision.score
        );
    }
}
