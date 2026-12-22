# Changelog

Stratum has no tagged release yet. Entries are grouped by date.

## Unreleased, 2026-12-22

### Fixed

- Client errors, such as an unknown model, no longer count against a worker's health.
- A worker marked unavailable is probed and returns to service when it answers.
- A request that loses its worker goes once to another one. Every worker is probed, so a frozen one is noticed.
- Replies follow the OpenAI format, and system messages, temperature and stop sequences reach the worker.
- Requests are admitted by their own service class. A refused request gets 429 instead of 503.
- Semantic routing accounts for load and rotates between equal workers.
- Decisions are logged in the order they were made, under the configured node ID.
- Log commits no longer block the async threads.
- Failed or missing oracle measurements read as full pressure and do not count toward warm-up.
- The oracle reads the current and the older vLLM cache metric.
- The load generator counts a stall once per affected request, and arrivals follow a Poisson process.
- The treatment effect estimator rejects propensities that are not strictly between 0 and 1.

### Added

- A script and figure that record which worker gets each turn of a conversation under both strategies.
- `system/`: DocMind answering questions through the gateway, with load and failure tests.
- Prometheus metrics at `/metrics`, and OpenTelemetry traces that continue the caller's trace.
- `Retry-After` on every 429 and 503.
- A two-backend routing experiment with a pilot, a fixed sample size, and a Kaggle notebook for two T4 GPUs.
- `STRATUM_PREFIX_BLOCKS` sets how many prompt blocks the router remembers per worker.
- A limit on unfinished requests per worker, `STRATUM_MAX_IN_FLIGHT`.
- `STRATUM_NODE_ID`, recorded with each logged decision.
- The gateway registers its workers with the oracle.

### Changed

- Without cache data, semantic routing picks the worker with the fewest unfinished requests instead of alternating.
- Cache reuse is estimated from exact shared prefixes instead of letter similarity.
- Result files record the arrival seed and latency method. The `co_correction_enabled` column is gone.

### Removed

- Empty crates, packages and an outdated Nix environment.
- The unused Python similarity index, with its FAISS and NumPy dependencies.
