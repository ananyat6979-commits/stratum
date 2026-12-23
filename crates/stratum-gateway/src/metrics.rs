//! Prometheus metrics for the request path, served at `GET /metrics`.
//!
//! Label values come from fixed sets or from the configured workers, so a
//! client cannot grow the number of series.

use std::time::{Duration, Instant};

use prometheus::{
    Encoder, Histogram, HistogramOpts, HistogramTimer, HistogramVec, IntCounterVec, IntGauge,
    IntGaugeVec, Opts, Registry, TextEncoder,
};
use stratum_router::worker_registry::{WorkerHealth, WorkerRegistry};

/// Gateway time is measured in fractions of a millisecond.
const OVERHEAD_BUCKETS: &[f64] = &[
    0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 1.0,
];
/// A generation takes from milliseconds on a stub to minutes on a CPU.
const GENERATION_BUCKETS: &[f64] = &[
    0.05, 0.1, 0.25, 0.5, 1.0, 2.0, 4.0, 8.0, 15.0, 30.0, 60.0, 120.0,
];
/// Every way a call to a worker can end.
const OUTCOMES: &[&str] = &[
    "completed",
    "abandoned",
    "unreachable",
    "error_status",
    "incomplete",
    "lost",
];

pub struct Metrics {
    registry: Registry,
    requests: IntCounterVec,
    duration: HistogramVec,
    overhead: HistogramVec,
    decision: Histogram,
    dispatches: IntCounterVec,
    dispatch_duration: HistogramVec,
    first_token: HistogramVec,
    waiting: IntGauge,
    in_flight: IntGaugeVec,
    routable: IntGaugeVec,
}

impl Default for Metrics {
    fn default() -> Self {
        let registry = Registry::new();
        let counter = |name: &str, help: &str, labels: &[&str]| {
            let metric = IntCounterVec::new(Opts::new(name, help), labels).expect("valid metric");
            registry
                .register(Box::new(metric.clone()))
                .expect("unique metric");
            metric
        };
        let histogram = |name: &str, help: &str, labels: &[&str], buckets: &[f64]| {
            let options = HistogramOpts::new(name, help).buckets(buckets.to_vec());
            let metric = HistogramVec::new(options, labels).expect("valid metric");
            registry
                .register(Box::new(metric.clone()))
                .expect("unique metric");
            metric
        };
        let gauge = |name: &str, help: &str| {
            let metric =
                IntGaugeVec::new(Opts::new(name, help), &["worker"]).expect("valid metric");
            registry
                .register(Box::new(metric.clone()))
                .expect("unique metric");
            metric
        };
        let decision = Histogram::with_opts(
            HistogramOpts::new(
                "stratum_decision_seconds",
                "Time to choose a worker and commit the choice to the event log.",
            )
            .buckets(OVERHEAD_BUCKETS.to_vec()),
        )
        .expect("valid metric");
        registry
            .register(Box::new(decision.clone()))
            .expect("unique metric");
        let waiting = IntGauge::new(
            "stratum_requests_waiting",
            "Requests in line, because every worker is busy.",
        )
        .expect("valid metric");
        registry
            .register(Box::new(waiting.clone()))
            .expect("unique metric");
        Self {
            decision,
            waiting,
            requests: counter(
                "stratum_requests_total",
                "Requests by HTTP status, or `cancelled` if the client left first.",
                &["status"],
            ),
            duration: histogram(
                "stratum_request_duration_seconds",
                "Time from request to reply.",
                &["status"],
                GENERATION_BUCKETS,
            ),
            overhead: histogram(
                "stratum_gateway_overhead_seconds",
                "Request time not spent waiting for a worker.",
                &["status"],
                OVERHEAD_BUCKETS,
            ),
            dispatches: counter(
                "stratum_worker_dispatches_total",
                "Calls to a worker by outcome.",
                &["worker", "outcome"],
            ),
            dispatch_duration: histogram(
                "stratum_worker_duration_seconds",
                "Time spent on one call to a worker.",
                &["worker", "outcome"],
                GENERATION_BUCKETS,
            ),
            first_token: histogram(
                "stratum_first_token_seconds",
                "Time from the call to a worker to the first part of its answer.",
                &["worker"],
                GENERATION_BUCKETS,
            ),
            in_flight: gauge(
                "stratum_worker_in_flight",
                "Calls to a worker that have not finished.",
            ),
            routable: gauge(
                "stratum_worker_routable",
                "1 if the router may choose this worker, otherwise 0.",
            ),
            registry,
        }
    }
}

impl Metrics {
    /// Times one worker choice until the returned timer is dropped.
    pub fn time_decision(&self) -> HistogramTimer {
        self.decision.start_timer()
    }

    /// Render every metric in the Prometheus text format. `waiting` is the length
    /// of the line.
    pub fn render(&self, workers: Option<&WorkerRegistry>, waiting: usize) -> String {
        self.waiting.set(waiting as i64);
        for worker in workers.map(WorkerRegistry::all_workers).unwrap_or_default() {
            let id = worker.spec.worker_id.as_str();
            self.routable
                .with_label_values(&[id])
                .set((worker.health != WorkerHealth::Unavailable).into());
            self.in_flight
                .with_label_values(&[id])
                .set(worker.in_flight() as i64);
            // Prometheus sees an increase only if it has read the zero before it.
            for outcome in OUTCOMES {
                self.dispatches.with_label_values(&[id, outcome]);
            }
        }
        let mut text = Vec::new();
        TextEncoder::new()
            .encode(&self.registry.gather(), &mut text)
            .expect("metrics encode to memory");
        String::from_utf8(text).expect("the text format is UTF-8")
    }
}

/// Times one request. Dropping it without `finish` means the client left.
pub struct RequestTimer<'a> {
    metrics: &'a Metrics,
    started: Instant,
    finished: bool,
}

impl<'a> RequestTimer<'a> {
    pub fn start(metrics: &'a Metrics) -> Self {
        Self {
            metrics,
            started: Instant::now(),
            finished: false,
        }
    }

    /// `worker_time` is the part of the request spent waiting for workers.
    pub fn finish(mut self, status: &str, worker_time: Duration) {
        self.finished = true;
        let total = self.started.elapsed();
        let own = total.saturating_sub(worker_time);
        self.observe(status, total);
        self.metrics
            .overhead
            .with_label_values(&[status])
            .observe(own.as_secs_f64());
    }

    fn observe(&self, status: &str, total: Duration) {
        self.metrics.requests.with_label_values(&[status]).inc();
        self.metrics
            .duration
            .with_label_values(&[status])
            .observe(total.as_secs_f64());
    }
}

impl Drop for RequestTimer<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.observe("cancelled", self.started.elapsed());
        }
    }
}

/// Times one call to a worker. Dropping it without `finish` means the caller
/// gave up before the worker answered.
pub struct DispatchTimer<'a> {
    metrics: &'a Metrics,
    worker: &'a str,
    started: Instant,
    outcome: &'static str,
}

impl<'a> DispatchTimer<'a> {
    pub fn start(metrics: &'a Metrics, worker: &'a str) -> Self {
        Self {
            metrics,
            worker,
            started: Instant::now(),
            outcome: "abandoned",
        }
    }

    /// Record that the worker has sent the first part of its answer.
    pub fn first_part(&self) {
        self.metrics
            .first_token
            .with_label_values(&[self.worker])
            .observe(self.started.elapsed().as_secs_f64());
    }

    pub fn finish(mut self, outcome: &'static str) -> Duration {
        debug_assert!(OUTCOMES.contains(&outcome));
        self.outcome = outcome;
        self.started.elapsed()
    }
}

impl Drop for DispatchTimer<'_> {
    fn drop(&mut self) {
        let labels = [self.worker, self.outcome];
        self.metrics.dispatches.with_label_values(&labels).inc();
        self.metrics
            .dispatch_duration
            .with_label_values(&labels)
            .observe(self.started.elapsed().as_secs_f64());
    }
}

#[cfg(test)]
mod tests {
    use stratum_router::router::WorkerSpec;

    use super::*;

    #[test]
    fn overhead_excludes_worker_time() {
        let metrics = Metrics::default();
        let timer = RequestTimer::start(&metrics);
        std::thread::sleep(Duration::from_millis(30));
        timer.finish("200", Duration::from_secs(60));
        let text = metrics.render(None, 0);
        assert!(text.contains("stratum_requests_total{status=\"200\"} 1"));
        assert!(text.contains("stratum_gateway_overhead_seconds_sum{status=\"200\"} 0\n"));
    }

    #[test]
    fn an_abandoned_request_counts_as_cancelled() {
        let metrics = Metrics::default();
        drop(RequestTimer::start(&metrics));
        assert!(metrics
            .render(None, 0)
            .contains("stratum_requests_total{status=\"cancelled\"} 1"));
    }

    #[test]
    fn every_outcome_is_shown_before_it_happens() {
        let workers = WorkerRegistry::new();
        workers.register(WorkerSpec::new("worker-0", "http://worker"));
        let text = Metrics::default().render(Some(&workers), 0);
        assert!(text
            .contains("stratum_worker_dispatches_total{outcome=\"lost\",worker=\"worker-0\"} 0"));
    }

    #[test]
    fn an_unanswered_dispatch_counts_as_abandoned() {
        let metrics = Metrics::default();
        DispatchTimer::start(&metrics, "worker-0").finish("completed");
        drop(DispatchTimer::start(&metrics, "worker-0"));
        let text = metrics.render(None, 0);
        for outcome in ["completed", "abandoned"] {
            assert!(text.contains(&format!(
                "stratum_worker_dispatches_total{{outcome=\"{outcome}\",worker=\"worker-0\"}} 1"
            )));
        }
    }
}
