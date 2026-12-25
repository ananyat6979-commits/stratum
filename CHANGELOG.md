# Changelog

Stratum has no tagged release yet. Entries are grouped by date.

## Unreleased, 2026-12-23

### Fixed

- Client errors, such as an unknown model, no longer count against a worker's health.
- A worker marked unavailable is probed and returns to service when it answers.
- A request that loses its worker goes once to another one. Every worker is probed, so a frozen one is noticed.
- A worker whose model hangs behind a working server is taken out of service, and returns once it generates again.
- A gateway that can no longer write its event log stops, so that it is restarted, instead of refusing every request.
- Proxy settings meant for the internet no longer apply to calls to the workers.
- A request for a streamed reply is refused. Before, the client got a whole reply it could not read as a stream.
- A 502 names a retry time when no worker could be reached.
- Replies follow the OpenAI format, and system messages, temperature and stop sequences reach the worker.
- Requests are admitted by their own service class. A refused request gets 429 instead of 503.
- Semantic routing accounts for load and rotates between equal workers.
- Decisions are logged in the order they were made, under the configured node ID.
- Log commits no longer block the async threads, and a question no longer waits for them. Only its answer does.
- Failed or missing oracle measurements read as full pressure and do not count toward warm-up.
- The oracle reads the current and the older vLLM cache metric.
- The load generator counts a stall once per affected request, and arrivals follow a Poisson process.
- The treatment effect estimator rejects propensities that are not strictly between 0 and 1.

### Added

- A script and figure that record which worker gets each turn of a conversation under both strategies.
- `system/`: DocMind answering questions through one of two gateways, with load and failure tests that check fixed targets, a dashboard and alerts.
- Prometheus metrics at `/metrics`, and OpenTelemetry traces that continue the caller's trace.
- `Retry-After` on every 429 and 503. When every worker is full, it is the usual length of a call.
- `STRATUM_STALL_SECONDS`, the longest time a worker may hold unfinished requests without sending a part of an answer. After its return, a worker that stalled counts as slow until it completes one.
- `STRATUM_MAX_WAITING`, a line in the gateway for requests that find every worker busy. The oldest goes first.
- `stratum-gateway drain WORKER` lets a worker finish its requests before a restart, and `resume` puts it back in service.
- `STRATUM_EVENT_LOG_MAX_EVENTS`, to keep only the latest events. Without it the event log grows until the disk is full.
- Metrics for the time to choose a worker and log the choice, for the time to a first token, and for the length of the line.
- A two-backend routing experiment with a pilot, a fixed sample size, and a Kaggle notebook for two T4 GPUs. The [results of two runs](benchmarks/results/two_backends_2026-12-23) are included.
- A Kaggle notebook that runs `system/` and its tests with a 7B model on two T4 GPUs, without Docker.
- `system/kubernetes/`: the same system on three machines, with a second copy of every part, and tests that take a part or a whole machine away or roll out a new version while questions arrive.
- `WARM_UP` in `system/`, a question that a model server answers before it counts as healthy. The first answer on a GPU can take a minute.
- `STRATUM_PREFIX_BLOCKS` sets how many prompt blocks the router remembers per worker.
- A limit on unfinished requests per worker, `STRATUM_MAX_IN_FLIGHT`.
- `STRATUM_NODE_ID`, recorded with each logged decision.
- The gateway registers its workers with the oracle.

### Changed

- Without cache data, semantic routing picks the worker with the shortest expected wait instead of alternating. It counts unfinished requests, and how much slower than the others a worker is.
- Cache reuse is estimated from exact shared prefixes instead of letter similarity.
- Result files record the arrival seed and latency method. The `co_correction_enabled` column is gone.

### Removed

- Empty crates, packages and an outdated Nix environment.
- The unused Python similarity index, with its FAISS and NumPy dependencies.
