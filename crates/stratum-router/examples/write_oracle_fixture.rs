//! Write one cold-start decision and one scored decision to a fresh event log.

use std::{io, path::PathBuf, sync::Arc};

use stratum_replay::event_log::AppendOnlyEventLog;
use stratum_router::{
    backpressure::BackpressureController,
    router::{route_and_log, WorkerSpec},
    scoring::RoutingSignals,
    semantic_router::{MockSignalsProvider, SemanticRouter},
    worker_registry::WorkerRegistry,
};

fn main() -> io::Result<()> {
    let path = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "expected a new log path"))?;
    if path.try_exists()? {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "fixture log already exists",
        ));
    }

    let log = AppendOnlyEventLog::open(&path, "oracle-fixture")
        .map_err(|error| io::Error::other(format!("opening fixture log: {error:?}")))?;
    let workers = [WorkerSpec::new("fixture-worker", "127.0.0.1:11434")];
    let registry = Arc::new(WorkerRegistry::new());
    registry.register(workers[0].clone());

    let providers = [
        MockSignalsProvider::unwarmed(),
        MockSignalsProvider::warmed(RoutingSignals::neutral()),
    ];
    for (provider, key) in providers.into_iter().zip(["cold", "warm"]) {
        let router = SemanticRouter::new(
            Arc::clone(&registry),
            Arc::new(provider),
            Arc::new(BackpressureController::with_defaults()),
        );
        let ingress = log
            .append(uuid::Uuid::new_v4().as_u128(), vec![], Vec::new())
            .map_err(|error| io::Error::other(format!("writing fixture ingress: {error:?}")))?;
        route_and_log(
            &router,
            key,
            "fixture prompt",
            ingress.event_id,
            &workers,
            &log,
        )
        .map_err(|error| io::Error::other(format!("routing fixture request: {error:?}")))?;
    }
    Ok(())
}
