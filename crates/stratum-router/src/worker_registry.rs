//! Worker registry: tracks available inference workers and their health.
//!
//! The registry is the router's view of the serving cluster. It maintains:
//! - Which workers are currently registered and reachable
//! - Per-worker health state (healthy, degraded, unavailable)
//! - Per-worker metadata (address, model, capacity)
//!
//! # Health Model
//! Workers transition through three states:
//!   Healthy → Degraded → Unavailable → Healthy
//!
//! Degraded workers remain routable. Affinity requires a healthy worker.
//! Unavailable workers are excluded from routing until they recover.
//!
//! The gateway records dispatch outcomes. An unavailable worker receives no
//! dispatch, so the gateway probes it in the background and readmits it as
//! Degraded once it answers. A real completion then restores Healthy.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Instant;

use crate::router::WorkerSpec;

/// Consecutive failures at which a worker becomes Degraded.
const DEGRADED_AFTER_FAILURES: u32 = 3;
/// Consecutive failures at which a worker becomes Unavailable.
const UNAVAILABLE_AFTER_FAILURES: u32 = 10;

/// Health state of a single worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerHealth {
    /// Worker is responding normally. Full routing weight.
    Healthy,
    /// Worker is responding but degraded (high latency, high error rate).
    /// Still eligible for fallback and scored routing.
    Degraded,
    /// Worker is not responding. Excluded from routing.
    Unavailable,
}

impl WorkerHealth {
    pub fn is_routable(&self) -> bool {
        *self != Self::Unavailable
    }
}

/// Metadata and health state for a single registered worker.
#[derive(Debug, Clone)]
pub struct WorkerEntry {
    pub spec: WorkerSpec,
    pub health: WorkerHealth,
    /// When this worker was registered.
    pub registered_at: Instant,
    /// When the health state was last updated.
    pub last_health_update: Instant,
    /// Consecutive routing failures since last success.
    /// Used for implicit health degradation.
    pub consecutive_failures: u32,
    /// Requests dispatched to this worker that have not finished.
    in_flight: Arc<AtomicUsize>,
}

/// Counts one dispatched request until dropped, including on cancellation.
#[derive(Debug)]
pub struct InFlightGuard(Arc<AtomicUsize>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl WorkerEntry {
    pub fn new(spec: WorkerSpec) -> Self {
        let now = Instant::now();
        Self {
            spec,
            health: WorkerHealth::Healthy,
            registered_at: now,
            last_health_update: now,
            consecutive_failures: 0,
            in_flight: Arc::default(),
        }
    }

    /// Dispatches to this worker that have not finished.
    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::Relaxed)
    }

    /// Record a successful routing outcome. Resets failure counter and
    /// unconditionally refreshes last_health_update. Transitions
    /// Degraded → Healthy after a success.
    pub fn record_success(&mut self) {
        self.consecutive_failures = 0;
        self.last_health_update = Instant::now();
        if self.health == WorkerHealth::Degraded {
            self.health = WorkerHealth::Healthy;
        }
    }

    /// Record a routing failure. Escalates health state after thresholds.
    ///
    /// Thresholds (configurable in production; hardcoded for Phase 3):
    /// - 3 consecutive failures → Degraded
    /// - 10 consecutive failures → Unavailable
    pub fn record_failure(&mut self) {
        self.consecutive_failures += 1;
        let new_health = if self.consecutive_failures >= UNAVAILABLE_AFTER_FAILURES {
            WorkerHealth::Unavailable
        } else if self.consecutive_failures >= DEGRADED_AFTER_FAILURES {
            WorkerHealth::Degraded
        } else {
            self.health
        };
        if new_health != self.health {
            self.health = new_health;
            self.last_health_update = Instant::now();
        }
    }
}

/// Thread-safe registry of available inference workers.
///
/// `Arc<WorkerRegistry>` can be cloned cheaply and shared across
/// the router, health checker, and chaos injector without copying
/// the registry state.
#[derive(Debug, Default)]
pub struct WorkerRegistry {
    workers: RwLock<BTreeMap<String, WorkerEntry>>,
}

impl WorkerRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a new worker. If the worker is already registered,
    /// its entry is updated with the new spec (but health state is preserved).
    pub fn register(&self, spec: WorkerSpec) {
        let mut workers = self.workers.write().unwrap();
        if let Some(entry) = workers.get_mut(&spec.worker_id) {
            entry.spec = spec;
        } else {
            workers.insert(spec.worker_id.clone(), WorkerEntry::new(spec));
        }
    }

    /// Deregister a worker by ID. Removes it from routing immediately.
    pub fn deregister(&self, worker_id: &str) {
        let mut workers = self.workers.write().unwrap();
        workers.remove(worker_id);
    }

    /// Return all routable workers (Healthy or Degraded) as `WorkerSpec`s.
    /// Unavailable workers are excluded. Worker ID order keeps tie-breaking
    /// and cold-start rotation stable across restarts for the same membership.
    pub fn routable_workers(&self) -> Vec<WorkerSpec> {
        let workers = self.workers.read().unwrap();
        workers
            .values()
            .filter(|e| e.health.is_routable())
            .map(|e| e.spec.clone())
            .collect()
    }

    /// Return the routable workers with fewer than `max_in_flight` unfinished
    /// dispatches, in worker ID order.
    pub fn workers_with_capacity(&self, max_in_flight: usize) -> Vec<WorkerSpec> {
        let workers = self.workers.read().unwrap();
        workers
            .values()
            .filter(|e| {
                e.health.is_routable() && e.in_flight.load(Ordering::Relaxed) < max_in_flight
            })
            .map(|e| e.spec.clone())
            .collect()
    }

    /// Count a dispatch to this worker until the returned guard is dropped.
    pub fn track_dispatch(&self, worker_id: &str) -> Option<InFlightGuard> {
        let workers = self.workers.read().unwrap();
        workers.get(worker_id).map(|entry| {
            entry.in_flight.fetch_add(1, Ordering::Relaxed);
            InFlightGuard(Arc::clone(&entry.in_flight))
        })
    }

    /// Unfinished dispatches to this worker, 0 if it is not registered.
    pub fn in_flight(&self, worker_id: &str) -> usize {
        let workers = self.workers.read().unwrap();
        workers
            .get(worker_id)
            .map_or(0, |entry| entry.in_flight.load(Ordering::Relaxed))
    }

    /// Return the workers that need a recovery probe.
    pub fn unavailable_workers(&self) -> Vec<WorkerSpec> {
        let workers = self.workers.read().unwrap();
        workers
            .values()
            .filter(|e| e.health == WorkerHealth::Unavailable)
            .map(|e| e.spec.clone())
            .collect()
    }

    /// Readmit an Unavailable worker as Degraded after a successful probe.
    /// The failure count restarts at the Degraded threshold: answering a probe
    /// is weaker evidence than completing a generation. `probed` must match
    /// the current spec, so a probe of a replaced endpoint is ignored.
    pub fn readmit(&self, probed: &WorkerSpec) -> bool {
        let mut workers = self.workers.write().unwrap();
        match workers.get_mut(&probed.worker_id) {
            Some(entry) if entry.health == WorkerHealth::Unavailable && entry.spec == *probed => {
                entry.health = WorkerHealth::Degraded;
                entry.consecutive_failures = DEGRADED_AFTER_FAILURES;
                entry.last_health_update = Instant::now();
                true
            }
            _ => false,
        }
    }

    /// Return all registered workers regardless of health state.
    /// Used by the chaos system and health dashboard.
    pub fn all_workers(&self) -> Vec<WorkerEntry> {
        let workers = self.workers.read().unwrap();
        workers.values().cloned().collect()
    }

    /// Record a successful routing outcome for the given worker.
    pub fn record_success(&self, worker_id: &str) {
        let mut workers = self.workers.write().unwrap();
        if let Some(entry) = workers.get_mut(worker_id) {
            entry.record_success();
        }
    }

    /// Record a routing failure for the given worker.
    pub fn record_failure(&self, worker_id: &str) {
        let mut workers = self.workers.write().unwrap();
        if let Some(entry) = workers.get_mut(worker_id) {
            entry.record_failure();
        }
    }

    /// Forcibly set a worker's health state.
    /// Used by the chaos injector to simulate failures.
    pub fn set_health(&self, worker_id: &str, health: WorkerHealth) {
        let mut workers = self.workers.write().unwrap();
        if let Some(entry) = workers.get_mut(worker_id) {
            entry.health = health;
            entry.last_health_update = Instant::now();
        }
    }

    /// Return the number of registered workers.
    pub fn len(&self) -> usize {
        self.workers.read().unwrap().len()
    }

    /// Return true if no workers are registered.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Return the health state of a specific worker, if registered.
    pub fn health(&self, worker_id: &str) -> Option<WorkerHealth> {
        self.workers
            .read()
            .unwrap()
            .get(worker_id)
            .map(|e| e.health)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn spec(id: &str) -> WorkerSpec {
        WorkerSpec::new(id, "127.0.0.1:11434".to_string())
    }

    #[test]
    fn register_and_retrieve() {
        let registry = WorkerRegistry::new();
        registry.register(spec("worker-0"));
        registry.register(spec("worker-1"));

        assert_eq!(registry.len(), 2);
        let routable = registry.routable_workers();
        assert_eq!(routable.len(), 2);
    }

    #[test]
    fn reregister_updates_endpoint_and_preserves_health_and_order() {
        let registry = WorkerRegistry::new();
        registry.register(spec("worker-1"));
        registry.register(spec("worker-0"));
        for _ in 0..3 {
            registry.record_failure("worker-0");
        }
        registry.register(WorkerSpec::new("worker-0", "http://127.0.0.1:11435"));
        let workers = registry.routable_workers();
        assert_eq!(workers.len(), 2);
        assert_eq!(workers[0].worker_id, "worker-0");
        assert_eq!(workers[0].address, "http://127.0.0.1:11435");
        assert_eq!(registry.health("worker-0"), Some(WorkerHealth::Degraded));
        assert_eq!(workers[1].worker_id, "worker-1");
    }

    #[test]
    fn deregister_removes_worker() {
        let registry = WorkerRegistry::new();
        registry.register(spec("worker-0"));
        registry.register(spec("worker-1"));
        registry.deregister("worker-0");

        assert_eq!(registry.len(), 1);
        let routable = registry.routable_workers();
        assert_eq!(routable.len(), 1);
        assert_eq!(routable[0].worker_id, "worker-1");
    }

    #[test]
    fn three_consecutive_failures_degrade_worker() {
        let registry = WorkerRegistry::new();
        registry.register(spec("worker-0"));

        for _ in 0..3 {
            registry.record_failure("worker-0");
        }

        assert_eq!(registry.health("worker-0"), Some(WorkerHealth::Degraded));
        // Degraded workers are still routable
        assert_eq!(registry.routable_workers().len(), 1);
    }

    #[test]
    fn ten_consecutive_failures_make_unavailable() {
        let registry = WorkerRegistry::new();
        registry.register(spec("worker-0"));
        registry.register(spec("worker-1"));

        for _ in 0..10 {
            registry.record_failure("worker-0");
        }

        assert_eq!(registry.health("worker-0"), Some(WorkerHealth::Unavailable));
        // Unavailable workers are excluded from routing
        let routable = registry.routable_workers();
        assert_eq!(routable.len(), 1);
        assert_eq!(routable[0].worker_id, "worker-1");
    }

    #[test]
    fn in_flight_counts_until_the_guard_is_dropped() {
        let registry = WorkerRegistry::new();
        registry.register(spec("worker-0"));
        let first = registry.track_dispatch("worker-0");
        let second = registry.track_dispatch("worker-0");
        assert_eq!(registry.in_flight("worker-0"), 2);
        drop(first);
        assert_eq!(registry.in_flight("worker-0"), 1);
        drop(second);
        assert_eq!(registry.in_flight("worker-0"), 0);
        assert!(registry.track_dispatch("unknown").is_none());
    }

    #[test]
    fn readmit_restores_only_the_probed_unavailable_endpoint() {
        let registry = WorkerRegistry::new();
        registry.register(spec("worker-0"));
        assert!(!registry.readmit(&spec("worker-0")), "worker is Healthy");

        for _ in 0..10 {
            registry.record_failure("worker-0");
        }
        assert_eq!(registry.unavailable_workers(), vec![spec("worker-0")]);
        let stale = WorkerSpec::new("worker-0", "127.0.0.1:1");
        assert!(!registry.readmit(&stale), "endpoint has changed");

        assert!(registry.readmit(&spec("worker-0")));
        assert_eq!(registry.health("worker-0"), Some(WorkerHealth::Degraded));
        for _ in 0..7 {
            registry.record_failure("worker-0");
        }
        assert_eq!(registry.health("worker-0"), Some(WorkerHealth::Unavailable));
    }

    #[test]
    fn success_after_degraded_restores_healthy() {
        let registry = WorkerRegistry::new();
        registry.register(spec("worker-0"));

        for _ in 0..5 {
            registry.record_failure("worker-0");
        }
        assert_eq!(registry.health("worker-0"), Some(WorkerHealth::Degraded));

        registry.record_success("worker-0");
        assert_eq!(registry.health("worker-0"), Some(WorkerHealth::Healthy));
    }

    #[test]
    fn set_health_works_for_chaos_injection() {
        let registry = WorkerRegistry::new();
        registry.register(spec("worker-0"));

        registry.set_health("worker-0", WorkerHealth::Unavailable);
        assert_eq!(registry.routable_workers().len(), 0);

        registry.set_health("worker-0", WorkerHealth::Healthy);
        assert_eq!(registry.routable_workers().len(), 1);
    }

    /// Regression test for the real bug: WorkerEntry::record_success
    /// used to only refresh last_health_update inside the
    /// Degraded -> Healthy branch, so calling it on an already-Healthy
    /// worker (the common, correct case) left last_health_update
    /// frozen at construction time. This test calls record_success
    /// directly on a WorkerEntry that starts and stays Healthy, and
    /// checks the timestamp actually moves forward.
    #[test]
    fn record_success_refreshes_timestamp_even_when_already_healthy() {
        let mut entry = WorkerEntry::new(spec("worker-0"));
        assert_eq!(entry.health, WorkerHealth::Healthy);
        let initial_ts = entry.last_health_update;

        std::thread::sleep(Duration::from_millis(20));
        entry.record_success();

        assert_eq!(
            entry.health,
            WorkerHealth::Healthy,
            "a success on an already-Healthy worker must not change its health state"
        );
        assert!(
            entry.last_health_update > initial_ts,
            "last_health_update must advance on every record_success call, \
             not just on a Degraded -> Healthy transition"
        );
    }
}
