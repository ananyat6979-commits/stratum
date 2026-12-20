# Stratum

**An inference gateway for testing how routing decisions affect model-serving workloads.**

Stratum dispatches OpenAI-style chat requests from a Rust HTTP gateway to Ollama-compatible workers. It provides two routing strategies, records worker selections in a local event log, and includes a workload harness for comparing runs.

[Source and scope](docs/SCOPE.md) · [Benchmark scenarios](benchmarks/scenarios) · [Recorded runs](benchmarks/results) · [CI](https://github.com/ananyat6979-commits/stratum/actions/workflows/ci.yml)

## How a request moves through the system

```mermaid
flowchart LR
    Client --> Gateway["Rust HTTP gateway"]
    Gateway --> Routing["Round-robin or cache-aware routing"]
    Oracle["Worker and cache signals"] --> Routing
    Routing --> Worker["Inference worker"]
    Routing --> Log["redb routing event log"]
    Log --> Observer["Go observer"]
```

- **Gateway and router.** The gateway applies service-class rate limits and dispatches to the selected worker. The cache-aware strategy uses worker health, session affinity, and oracle signals. It falls back to round-robin during cold start. [Gateway](crates/stratum-gateway) · [Router](crates/stratum-router)
- **Decision history.** The replay crate records routing events with logical timestamps. The Go observer decodes routing decisions, and a Rust test checks deterministic re-derivation for a stateless router given recorded inputs. [Event log](crates/stratum-replay) · [Go observer](services/causal-observer)
- **Benchmarking.** The Python harness runs scenario configurations and records per-request data and run metadata. Read the metadata alongside the Parquet results when comparing strategies. Schedulers inside inference backends and distributed failover are deferred in the project scope. [Harness](benchmarks/harness) · [Scope](docs/SCOPE.md)

## Verify locally

Use Rust stable and run the workspace tests from the repository root.

```sh
cargo test --manifest-path crates/Cargo.toml --workspace --all-features
```

To check the Go event decoder, run its tests from the service directory.

```sh
cd services/causal-observer
go test ./...
```

The recorded CI run checked Rust format, Clippy, tests and doctests, Go build and vet, Protobuf lint, and Python environment setup. [Passing CI run](https://github.com/ananyat6979-commits/stratum/actions/runs/49234456094)
