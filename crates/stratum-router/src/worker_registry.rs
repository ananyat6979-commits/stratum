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
//! The gateway records dispatch outcomes and probes every worker in the
//! background. A frozen worker accepts requests and never answers, so only a
//! probe can tell it from a slow one. A worker can also answer probes while the
//! model behind it hangs. That shows only as unfinished requests of which none
//! moves on, see [`WorkerRegistry::remove_stalled`]. An Unavailable worker
//! returns as Degraded once a probe succeeds. A real completion then restores
//! Healthy.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use tokio::sync::futures::Notified;
use tokio::sync::{watch, Notify};

use crate::router::WorkerSpec;

/// Consecutive failures at which a worker becomes Degraded.
const DEGRADED_AFTER_FAILURES: u32 = 3;
/// Consecutive failures at which a worker becomes Unavailable.
const UNAVAILABLE_AFTER_FAILURES: u32 = 10;

/// Probes in a row without any answer at which a worker becomes Unavailable.
/// One lost probe can be a brief pause, so it is not enough.
const UNAVAILABLE_AFTER_SILENT_PROBES: u32 = 2;

/// How many times slower than the fastest a worker must be to count as slow.
/// Smaller differences are noise, and equal workers should share the load.
const SLOW_FACTOR: f64 = 1.5;

/// A measured speed is trusted for this many times the length of the call that
/// showed it. The worker then gets a full share again, so that a recovery is
/// noticed, and a worker that is still slow costs little.
const SPEED_LASTS_CALLS: u32 = 10;

/// Weight of the latest call in the average that says how long a call usually takes.
const LATEST_CALL_WEIGHT: f64 = 0.2;

/// How fast a worker produced its latest answer.
#[derive(Debug, Clone, Copy)]
struct Speed {
    seconds_per_token: f64,
    trusted_until: Instant,
}

/// What completed calls on any worker have shown.
#[derive(Debug, Clone)]
struct Usual {
    model: String,
    call_seconds: f64,
}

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
    /// Finishes its requests and gets no new ones, see [`WorkerRegistry::set_draining`].
    draining: bool,
    silent_probes: u32,
    /// The latest answer, or the start of work after an idle time.
    last_progress: Instant,
    /// After a stall: how slow it counts as, and until when.
    after_stall: Option<(f64, Instant)>,
    speed: Option<Speed>,
    /// Holds true while Unavailable, so waiting requests can leave at once.
    lost: watch::Sender<bool>,
    work: Arc<Work>,
}

/// What a worker's entry shares with the requests in progress there.
#[derive(Debug)]
struct Work {
    /// Requests dispatched to this worker that have not finished.
    in_flight: AtomicUsize,
    /// When it last sent a part of any answer.
    last_part: Mutex<Instant>,
}

/// Counts one dispatched request until dropped, including on cancellation.
#[derive(Debug)]
pub struct InFlightGuard {
    work: Arc<Work>,
    changes: Arc<Notify>,
}

impl InFlightGuard {
    /// Record that the worker sent a part of this request's answer.
    pub fn record_part(&self) {
        *self.work.last_part.lock().unwrap() = Instant::now();
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.work.in_flight.fetch_sub(1, Ordering::Relaxed);
        self.changes.notify_waiters();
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
            draining: false,
            silent_probes: 0,
            last_progress: now,
            after_stall: None,
            speed: None,
            lost: watch::Sender::new(false),
            work: Arc::new(Work {
                in_flight: AtomicUsize::new(0),
                last_part: Mutex::new(now),
            }),
        }
    }

    /// Whether new requests may go to this worker.
    pub fn is_routable(&self) -> bool {
        self.health.is_routable() && !self.draining
    }

    fn set_health(&mut self, health: WorkerHealth) {
        self.health = health;
        self.last_health_update = Instant::now();
        self.lost.send_replace(!health.is_routable());
    }

    /// Dispatches to this worker that have not finished.
    pub fn in_flight(&self) -> usize {
        self.work.in_flight.load(Ordering::Relaxed)
    }

    /// Record a successful routing outcome. Resets failure counter and
    /// unconditionally refreshes last_health_update. Transitions
    /// Degraded → Healthy after a success.
    pub fn record_success(&mut self) {
        self.consecutive_failures = 0;
        self.last_health_update = Instant::now();
        self.last_progress = self.last_health_update;
        if self.health == WorkerHealth::Degraded {
            self.set_health(WorkerHealth::Healthy);
        }
    }

    /// Record a routing failure. Escalates health state after thresholds.
    ///
    /// Thresholds (configurable in production; hardcoded for Phase 3):
    /// - 3 consecutive failures → Degraded
    /// - 10 consecutive failures → Unavailable
    pub fn record_failure(&mut self) {
        self.consecutive_failures += 1;
        if self.health == WorkerHealth::Unavailable {
            // A late failure must not bring back a worker that probes removed.
            return;
        }
        let new_health = if self.consecutive_failures >= UNAVAILABLE_AFTER_FAILURES {
            WorkerHealth::Unavailable
        } else if self.consecutive_failures >= DEGRADED_AFTER_FAILURES {
            WorkerHealth::Degraded
        } else {
            self.health
        };
        if new_health != self.health {
            self.set_health(new_health);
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
    usual: RwLock<Option<Usual>>,
    stall_limit: OnceLock<Duration>,
    /// Signalled when a worker may have become free.
    changes: Arc<Notify>,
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
        self.changes.notify_waiters();
    }

    /// Resolves once a worker may have become free after this call.
    pub fn next_change(&self) -> Notified<'_> {
        self.changes.notified()
    }

    /// Deregister a worker by ID. Removes it from routing immediately.
    pub fn deregister(&self, worker_id: &str) {
        let mut workers = self.workers.write().unwrap();
        workers.remove(worker_id);
    }

    /// Stop sending new requests to a worker, or start again. Unfinished ones go on,
    /// so once there are none, a restart cuts nothing off. False if it is unknown.
    pub fn set_draining(&self, worker_id: &str, draining: bool) -> bool {
        let mut workers = self.workers.write().unwrap();
        let Some(entry) = workers.get_mut(worker_id) else {
            return false;
        };
        entry.draining = draining;
        self.changes.notify_waiters();
        true
    }

    /// Return all routable workers (Healthy or Degraded) as `WorkerSpec`s.
    /// Unavailable and draining workers are excluded. Worker ID order keeps tie-breaking
    /// and cold-start rotation stable across restarts for the same membership.
    pub fn routable_workers(&self) -> Vec<WorkerSpec> {
        let workers = self.workers.read().unwrap();
        workers
            .values()
            .filter(|e| e.is_routable())
            .map(|e| e.spec.clone())
            .collect()
    }

    /// Return the routable workers with fewer than `max_in_flight` unfinished
    /// dispatches, in worker ID order. One that is slow is left out if a busy worker
    /// would answer sooner, even after the `waiting` requests in line for one. `None`
    /// means that there is no line to wait in.
    pub fn free_workers(&self, max_in_flight: usize, waiting: Option<usize>) -> Vec<WorkerSpec> {
        let routable = self.routable_workers();
        let ids: Vec<&str> = routable.iter().map(|w| w.worker_id.as_str()).collect();
        let slowness = self.slowness(&ids);
        let (free, busy): (Vec<_>, Vec<_>) = routable
            .iter()
            .zip(slowness)
            .partition(|(w, _)| self.in_flight(&w.worker_id) < max_in_flight);
        // Times are counted in answers of the fastest worker. In the time of one
        // answer, the busy workers together free this many places.
        let places = (busy.len() * max_in_flight) as f64;
        let after_the_line = waiting.map_or(f64::INFINITY, |n| 1.0 + n as f64 / places);
        let at_a_busy_worker = busy
            .iter()
            .map(|(_, slowness)| slowness * after_the_line)
            .fold(f64::INFINITY, f64::min);
        free.into_iter()
            .filter(|(_, slowness)| *slowness <= at_a_busy_worker)
            .map(|(worker, _)| worker.clone())
            .collect()
    }

    /// Count a dispatch to this worker until the returned guard is dropped.
    pub fn track_dispatch(&self, worker_id: &str) -> Option<InFlightGuard> {
        let mut workers = self.workers.write().unwrap();
        workers.get_mut(worker_id).map(|entry| {
            if entry.work.in_flight.fetch_add(1, Ordering::Relaxed) == 0 {
                entry.last_progress = Instant::now();
            }
            InFlightGuard {
                work: Arc::clone(&entry.work),
                changes: Arc::clone(&self.changes),
            }
        })
    }

    /// Unfinished dispatches to this worker, 0 if it is not registered.
    pub fn in_flight(&self, worker_id: &str) -> usize {
        let workers = self.workers.read().unwrap();
        workers.get(worker_id).map_or(0, WorkerEntry::in_flight)
    }

    /// How long a new request would wait at each worker, counted in answers of
    /// the fastest one: the unfinished requests and the new one, times how much
    /// slower the worker is.
    pub fn expected_waits(&self, worker_ids: &[&str]) -> Vec<f64> {
        let slowness = self.slowness(worker_ids);
        worker_ids
            .iter()
            .zip(slowness)
            .map(|(id, slowness)| (self.in_flight(id) + 1) as f64 * slowness)
            .collect()
    }

    /// How many times slower than the fastest one each worker is. Three things show
    /// that: the speed of its latest answer, a time without any answer that is
    /// longer than a call usually takes, and a recent stall. A worker that shows none
    /// of them counts as fast.
    fn slowness(&self, worker_ids: &[&str]) -> Vec<f64> {
        let usual_seconds = self.usual_call_time().map(|time| time.as_secs_f64());
        let workers = self.workers.read().unwrap();
        let now = Instant::now();
        let speeds: Vec<Option<f64>> = worker_ids
            .iter()
            .map(|id| {
                let speed = workers.get(*id)?.speed?;
                (now < speed.trusted_until).then_some(speed.seconds_per_token)
            })
            .collect();
        let fastest = speeds.iter().flatten().copied().fold(f64::MAX, f64::min);
        worker_ids
            .iter()
            .zip(speeds)
            .map(|(id, speed)| {
                let Some(entry) = workers.get(*id) else {
                    return 1.0;
                };
                let measured = speed.map_or(1.0, |seconds| seconds / fastest);
                let overdue = match usual_seconds {
                    Some(usual) if entry.in_flight() > 0 => {
                        (now - entry.last_progress).as_secs_f64() / usual
                    }
                    _ => 1.0,
                };
                let after_stall = match entry.after_stall {
                    Some((slowness, until)) if now < until => slowness,
                    _ => 1.0,
                };
                let slowness = measured.max(overdue).max(after_stall);
                Some(slowness).filter(|&s| s >= SLOW_FACTOR).unwrap_or(1.0)
            })
            .collect()
    }

    /// Wait until this worker is Unavailable. Never returns for a worker that
    /// is not registered.
    pub async fn wait_until_lost(&self, worker_id: &str) {
        let receiver = {
            let workers = self.workers.read().unwrap();
            workers.get(worker_id).map(|entry| entry.lost.subscribe())
        };
        match receiver {
            // An error means the entry was removed, which also loses the worker.
            Some(mut lost) => drop(lost.wait_for(|lost| *lost).await),
            None => std::future::pending().await,
        }
    }

    /// Record whether a worker gave any answer to a probe. Returns true when
    /// silence makes it Unavailable.
    pub fn record_probe(&self, worker_id: &str, answered: bool) -> bool {
        let mut workers = self.workers.write().unwrap();
        let Some(entry) = workers.get_mut(worker_id) else {
            return false;
        };
        entry.silent_probes = if answered { 0 } else { entry.silent_probes + 1 };
        let lost =
            entry.health.is_routable() && entry.silent_probes >= UNAVAILABLE_AFTER_SILENT_PROBES;
        if lost {
            entry.set_health(WorkerHealth::Unavailable);
        }
        lost
    }

    /// Longest time a worker may hold unfinished requests without sending a part
    /// of any answer. A worker is silent while it reads a prompt, so the limit must
    /// exceed the longest valid time to a first token. Unset, no worker is removed
    /// for this.
    pub fn set_stall_limit(&self, limit: Duration) {
        // A second call would silently change a running system, so it is ignored.
        let _ = self.stall_limit.set(limit);
    }

    /// Make a worker Unavailable if it is stalled. Returns true if it was. It may
    /// answer a probe and still stall on a real prompt, so once it is back it counts
    /// as slow, by the time that one more stall would cost a request.
    pub fn remove_stalled(&self, worker_id: &str) -> bool {
        let Some(limit) = self.stall_limit.get() else {
            return false;
        };
        let usual = self.usual_call_time();
        let mut workers = self.workers.write().unwrap();
        let Some(entry) = workers.get_mut(worker_id) else {
            return false;
        };
        let last_sign = entry
            .last_progress
            .max(*entry.work.last_part.lock().unwrap());
        let stalled =
            entry.health.is_routable() && entry.in_flight() > 0 && last_sign.elapsed() >= *limit;
        if stalled {
            entry.set_health(WorkerHealth::Unavailable);
            entry.after_stall = usual.map(|usual| {
                let slowness = 1.0 + limit.as_secs_f64() / usual.as_secs_f64();
                (slowness, Instant::now() + usual * SPEED_LASTS_CALLS)
            });
        }
        stalled
    }

    /// How long a call usually takes. A busy worker is free again within about that
    /// time.
    pub fn usual_call_time(&self) -> Option<Duration> {
        let usual = self.usual.read().unwrap();
        usual
            .as_ref()
            .map(|usual| Duration::from_secs_f64(usual.call_seconds))
    }

    /// The model of the latest completed generation, on any worker.
    pub fn last_model(&self) -> Option<String> {
        let usual = self.usual.read().unwrap();
        usual.as_ref().map(|usual| usual.model.clone())
    }

    /// Readmit an Unavailable worker as Degraded after a successful probe.
    /// The failure count restarts at the Degraded threshold: answering a probe
    /// is weaker evidence than completing a generation. `probed` must match
    /// the current spec, so a probe of a replaced endpoint is ignored.
    pub fn readmit(&self, probed: &WorkerSpec) -> bool {
        let mut workers = self.workers.write().unwrap();
        match workers.get_mut(&probed.worker_id) {
            Some(entry) if entry.health == WorkerHealth::Unavailable && entry.spec == *probed => {
                entry.set_health(WorkerHealth::Degraded);
                entry.consecutive_failures = DEGRADED_AFTER_FAILURES;
                entry.last_progress = entry.last_health_update;
                self.changes.notify_waiters();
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

    /// Record a completed generation. `seconds_per_token` is `None` if the worker
    /// did not report it.
    pub fn record_completion(
        &self,
        worker_id: &str,
        model: &str,
        call_time: Duration,
        seconds_per_token: Option<f64>,
    ) {
        let mut workers = self.workers.write().unwrap();
        if let Some(entry) = workers.get_mut(worker_id) {
            entry.record_success();
            entry.after_stall = None;
            entry.speed = seconds_per_token.map(|seconds_per_token| Speed {
                seconds_per_token,
                trusted_until: entry.last_progress + call_time * SPEED_LASTS_CALLS,
            });
        }
        let mut usual = self.usual.write().unwrap();
        let latest = call_time.as_secs_f64();
        let before = usual.as_ref().map_or(latest, |usual| usual.call_seconds);
        *usual = Some(Usual {
            model: model.to_string(),
            call_seconds: before + LATEST_CALL_WEIGHT * (latest - before),
        });
    }

    /// Record a reply that says nothing about the worker's health, such as a
    /// refusal of an invalid request. It still shows that the worker works.
    pub fn record_reply(&self, worker_id: &str) {
        let mut workers = self.workers.write().unwrap();
        if let Some(entry) = workers.get_mut(worker_id) {
            entry.last_progress = Instant::now();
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
            entry.set_health(health);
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

    #[tokio::test]
    async fn silent_probes_lose_the_worker_and_release_waiting_requests() {
        let registry = WorkerRegistry::new();
        let worker = WorkerSpec::new("worker-0", "http://127.0.0.1:0");
        registry.register(worker.clone());

        assert!(!registry.record_probe("worker-0", false));
        assert!(!registry.record_probe("worker-0", true));
        assert!(!registry.record_probe("worker-0", false));
        assert_eq!(registry.health("worker-0"), Some(WorkerHealth::Healthy));

        let (lost, ()) = tokio::join!(
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                registry.wait_until_lost("worker-0"),
            ),
            async {
                assert!(registry.record_probe("worker-0", false));
            }
        );
        lost.expect("waiting request is released");
        (0..3).for_each(|_| registry.record_failure("worker-0"));
        assert!(registry.routable_workers().is_empty());

        assert!(registry.readmit(&worker));
        assert_eq!(registry.routable_workers(), vec![worker]);
    }

    #[test]
    fn a_worker_that_sends_nothing_is_removed_while_others_stay() {
        let registry = WorkerRegistry::new();
        let limit = Duration::from_millis(40);
        let ids = ["hung", "idle", "busy", "refusing", "long-answer"];
        ids.iter().for_each(|id| registry.register(spec(id)));
        let calls =
            ["hung", "busy", "refusing", "long-answer"].map(|id| registry.track_dispatch(id));
        std::thread::sleep(limit);
        assert!(!registry.remove_stalled("hung"), "no limit is set");

        registry.set_stall_limit(limit);
        registry.record_completion("busy", "m", limit, None);
        registry.record_reply("refusing");
        calls[3].as_ref().expect("registered").record_part();
        let removed = ids.map(|id| registry.remove_stalled(id));
        assert_eq!(removed, [true, false, false, false, false]);
        assert_eq!(registry.health("hung"), Some(WorkerHealth::Unavailable));
        assert_eq!(registry.last_model().as_deref(), Some("m"));

        assert!(registry.readmit(&spec("hung")));
        assert!(!registry.remove_stalled("hung"), "the time starts again");
    }

    #[test]
    fn a_slow_worker_costs_more_until_its_measurement_is_old() {
        let registry = WorkerRegistry::new();
        let ids = ["fast", "similar", "slow", "unknown"];
        ids.iter().for_each(|id| registry.register(spec(id)));
        let minute = Duration::from_secs(60);
        registry.record_completion("fast", "m", minute, Some(0.02));
        registry.record_completion("similar", "m", minute, Some(0.025));
        registry.record_completion("slow", "m", minute, Some(0.2));
        let _one_each = ids.map(|id| registry.track_dispatch(id));
        let waits = registry.expected_waits(&ids);
        assert_eq!(waits[..2], [2.0, 2.0]);
        assert!((waits[2] - 20.0).abs() < 1e-9);
        assert_eq!(waits[3], 2.0);

        registry.record_completion("slow", "m", Duration::ZERO, Some(0.2));
        assert_eq!(registry.expected_waits(&ids), [2.0; 4]);
    }

    #[test]
    fn a_slow_worker_is_left_out_while_a_busy_one_would_answer_sooner() {
        let registry = WorkerRegistry::new();
        ["fast", "slow"]
            .iter()
            .for_each(|id| registry.register(spec(id)));
        let minute = Duration::from_secs(60);
        registry.record_completion("fast", "m", minute, Some(0.02));
        registry.record_completion("slow", "m", minute, Some(0.1));
        assert_eq!(registry.free_workers(2, Some(0)).len(), 2, "both are idle");

        let _calls = [(); 2].map(|()| registry.track_dispatch("fast"));
        assert!(registry.free_workers(2, Some(1)).is_empty());
        assert_eq!(registry.free_workers(2, None), vec![spec("slow")]);
        // Five answers take the fast worker as long as one takes the slow one. Two
        // at once, it is through a line of eight after four and answers in one more.
        assert!(registry.free_workers(2, Some(7)).is_empty());
        assert_eq!(registry.free_workers(2, Some(8)), vec![spec("slow")]);
    }

    #[tokio::test]
    async fn a_free_place_and_a_returned_worker_are_announced() {
        let registry = WorkerRegistry::new();
        registry.register(spec("worker-0"));
        let call = registry.track_dispatch("worker-0");
        let freed = registry.next_change();
        drop(call);
        freed.await;

        registry.set_health("worker-0", WorkerHealth::Unavailable);
        let returned = registry.next_change();
        assert!(registry.readmit(&spec("worker-0")));
        returned.await;
    }

    #[test]
    fn a_worker_that_stalled_is_the_second_choice_until_it_answers() {
        let registry = WorkerRegistry::new();
        let ids = ["worker-0", "worker-1"];
        ids.iter().for_each(|id| registry.register(spec(id)));
        let limit = Duration::from_millis(100);
        registry.set_stall_limit(limit);
        registry.record_completion("worker-0", "m", limit / 2, None);
        let call = registry.track_dispatch("worker-1");
        std::thread::sleep(limit);
        assert!(registry.remove_stalled("worker-1"));
        drop(call);

        assert!(registry.readmit(&spec("worker-1")));
        assert_eq!(registry.expected_waits(&ids), [1.0, 3.0]);
        registry.record_completion("worker-1", "m", limit / 2, None);
        assert_eq!(registry.expected_waits(&ids), [1.0, 1.0]);
    }

    #[test]
    fn a_worker_without_an_answer_for_longer_than_usual_costs_more() {
        let registry = WorkerRegistry::new();
        let ids = ["silent", "idle", "busy"];
        ids.iter().for_each(|id| registry.register(spec(id)));
        let _calls = ["silent", "busy"].map(|id| registry.track_dispatch(id));
        let usual = Duration::from_millis(20);
        std::thread::sleep(usual * 3);
        registry.record_completion("busy", "m", usual, None);
        assert_eq!(registry.usual_call_time(), Some(usual));
        let waits = registry.expected_waits(&ids);
        assert!(waits[0] >= 6.0, "three times the usual wait: {waits:?}");
        assert_eq!(waits[1..], [1.0, 2.0]);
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
    fn a_draining_worker_gets_nothing_new_and_keeps_what_it_has() {
        let registry = WorkerRegistry::new();
        registry.register(spec("worker-0"));
        registry.register(spec("worker-1"));
        let _unfinished = registry.track_dispatch("worker-0");
        assert!(registry.set_draining("worker-0", true));
        assert_eq!(registry.routable_workers(), [spec("worker-1")]);
        assert_eq!(registry.in_flight("worker-0"), 1);
        // A restart may take long enough for the probes to notice.
        registry.set_health("worker-0", WorkerHealth::Unavailable);
        assert!(registry.set_draining("worker-0", false));
        assert_eq!(registry.routable_workers(), [spec("worker-1")]);
        registry.set_health("worker-0", WorkerHealth::Degraded);
        assert_eq!(registry.routable_workers().len(), 2);
        assert!(!registry.set_draining("unknown", true));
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
        assert_eq!(registry.health("worker-0"), Some(WorkerHealth::Unavailable));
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
