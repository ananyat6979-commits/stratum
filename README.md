# Stratum

**An inference gateway for testing how routing decisions affect model-serving workloads.**

Stratum dispatches OpenAI-style chat requests from a Rust HTTP gateway to Ollama-compatible workers. It provides two routing strategies, records worker selections in a local event log, and includes a workload harness for comparing runs.

[Architecture](ARCHITECTURE.md) · [Engineering review](docs/ENGINEERING_REVIEW.md) · [Source and scope](docs/SCOPE.md) · [Benchmark scenarios](benchmarks/scenarios) · [Recorded runs](benchmarks/results) · [CI](https://github.com/ananyat6979-commits/stratum/actions/workflows/ci.yml)

## How a request moves through the system

```mermaid
flowchart LR
    Client --> Gateway["Rust HTTP gateway"]
    Gateway --> Routing["Round-robin or cache-aware routing"]
    Oracle["Worker and cache signals"] --> Routing
    Routing --> Worker["Inference worker"]
    Routing --> Log["redb routing event log"]
    Log --> Export["Rust frame exporter"]
    Export --> Observer["Go observer"]
```

- **Gateway and router.** The gateway applies service-class rate limits and dispatches to the selected worker. The cache-aware strategy filters unavailable workers and combines local prompt history with oracle signals. It falls back to round-robin during cold start. [Gateway](crates/stratum-gateway) · [Router](crates/stratum-router)
- **Decision history.** The replay crate records routing events with logical timestamps. The Go observer decodes routing decisions, and a Rust test checks that a fresh round-robin router reproduces a recorded sequence under the same ordering. [Event log](crates/stratum-replay) · [Go observer](services/causal-observer)
- **Benchmarking.** The Python harness runs scenario configurations and records per-request data and run metadata. Read the metadata alongside the Parquet results when comparing strategies. Schedulers inside inference backends and distributed failover are deferred in the project scope. [Harness](benchmarks/harness) · [Scope](docs/SCOPE.md)

## What the measurements show

In the [CPU experiment](benchmarks/harness/phase2_full_run.json), 2,000 request pairs completed and 2,088 were skipped. The experiment found no statistically detectable latency improvement over round-robin. The [review](docs/ENGINEERING_REVIEW.md) explains the skipped pairs, the generation limit and a separate measurement of replay allocations.

## Inspect a routing decision

[Run the four-event example](ARCHITECTURE.md#reproduce-snapshot-coverage-locally) with Rust and Go. The example writes a cold-start decision and a scored decision. The observer reports one absent and one complete oracle snapshot. It runs locally without a model download.

For live traffic, follow the [gateway setup guide](docs/runbooks/gateway-dev-setup.md). The endpoint accepts a subset of chat request fields and returns a Stratum envelope containing the worker reply.

## Verify locally

Use Rust stable and run the workspace tests from the repository root.

```sh
cargo test --manifest-path crates/Cargo.toml --locked --workspace --all-features
```

To check the Go event decoder, run its tests from the service directory.

```sh
cd services/causal-observer
go test ./...
```

Run the Python tests from each of `services/cache-oracle` and `services/experiment-engine` with `uv sync --locked --dev` followed by `uv run --no-sync pytest -q`. The experiment suite includes a longer Monte Carlo check.

[CI](.github/workflows/ci.yml) runs the Rust, Go and Python suites, a cross-language log fixture and Protobuf lint. [Dependency audits](.github/workflows/security.yml) run separately.
