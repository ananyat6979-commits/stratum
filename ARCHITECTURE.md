# Stratum architecture

Stratum is an inference gateway for comparing routing strategies against the same serving workload. The gateway sends requests to Ollama-compatible workers. A local event log makes selected workers and recorded decision inputs available for inspection. The experiment code and benchmark harness support separate, controlled comparisons.

## Request and event flow

```mermaid
flowchart LR
    Client --> Gateway["Rust gateway"]
    Gateway --> Router["Routing strategy"]
    Oracle["Cache oracle"] --> Router
    Router --> Worker["Inference worker"]
    Router --> EventLog["redb routing events"]
    EventLog --> Dump["Rust dump_events"]
    Dump --> Observer["Go observer"]
    Worker --> Gateway
```

1. **Ingress.** The Axum gateway accepts a chat completion request, applies service-class policy, and dispatches to the worker chosen by the router. In semantic mode the gateway reports dispatch outcomes to the worker registry. [Gateway source](crates/stratum-gateway/src/ingress.rs)
2. **Decision.** Round-robin supplies a baseline. The semantic strategy excludes unavailable workers and scores eligible workers using available signals. The router supports affinity for session-prefixed keys. The HTTP gateway generates its own replay keys. While the oracle has insufficient observations, it picks the worker with the shortest expected wait. The scored path can capture the cache-hit estimate, latency estimate, service-class affinity, cache pressure, and supporting observation count. [Router source](crates/stratum-router/src/semantic_router.rs)
3. **Persistence.** The routing layer appends a serialized decision to redb with a logical timestamp. The observer uses the Rust reader to open the database and reads length-prefixed events from the reader's output. The Go decoder mirrors the supported event format. [Event log](crates/stratum-replay/src/event_log.rs) · [Observer decoder](services/causal-observer/internal/eventlog/decode.go)
4. **Evaluation.** The Python harness defines scenarios and records inputs, timing, failures, and run metadata. The experiment engine contains sequential testing and effect estimation routines. The available workload results bound any claims about latency or improvement. [Benchmark harness](benchmarks/harness) · [Experiment code](services/experiment-engine)

## Boundaries

| Component | Evidence and limits |
| --- | --- |
| Worker dispatch | Local gateway and router code, worker registration and fallback. Use [the gateway runbook](docs/runbooks/gateway-dev-setup.md) to inspect a local run. |
| Cache signals | Ollama uses a pressure proxy. Check the signal source, observation count, and fallback condition before interpreting a routing decision. [Forecasting decision](docs/adr/ADR-007-kv-pressure-prediction-horizon.md) · [Missing scrape behavior](docs/adr/ADR-010-fail-open-scrape-failure.md) |
| Event inspection | Existing tests cover the log and payload decoder. Historical state reconstruction needs more than recorded worker selections. The tested deterministic property applies to repeating the same sequence with a fresh round-robin counter and identical worker ordering. [Replay test](crates/stratum-replay/tests/replay_determinism.rs) · [Scope](docs/SCOPE.md) |
| Routing benchmark | The documented CPU comparison reached its stopping limit without detecting a latency benefit. Both workers very likely shared one backend, so it does not test cache-aware routing. Consult the workload, timing method, and limitations before reusing an aggregate. [Methodology and results](docs/SCOPE.md#phase-2-semanticrouter-routing-quality-benchmark-complete-honest-null-result) |
| Backend internals | Custom Raft, NUMA scheduling, and backend-specific cache eviction experiments are design and follow-up topics. The runnable comparison uses the current gateway, router, and worker boundaries. [Deferred scope](docs/SCOPE.md#deferred-not-started) |

## Failure boundaries and operating assumptions

- The gateway listens on loopback. The system messages of an OpenAI-style request go to the worker apart from the others, which become one flat prompt. The gateway reads the worker's answer in parts and returns it whole.
- A positive token limit is forwarded as `options.num_predict`. The default is 256. A completed response needs a string `response`, boolean `done` set to true and no worker error. An invalid completion returns 502 without learning a successful prompt outcome.
- Three consecutive failures degrade a worker. A subsequent success clears that state. Ten failures, two silent probes in a row or a stall remove it from dispatch. The gateway probes every worker every two seconds, and readmits a removed one as degraded once it generates a token. A lost request is tried once on another worker. Before a planned restart, `stratum-gateway drain` lets a worker finish its requests. Client errors such as an unknown model do not count as failures. [Failover decision](docs/adr/ADR-014-failover-and-worker-probes.md)
- The router scores in-flight requests as load and rotates between equal workers. Each service class has its own admission budget, and an exhausted class receives 429.
- The semantic strategy scores a worker by the fraction of the prompt that matches a prefix it recently completed, plus its cache pressure and load. Text that is similar but does not share the same beginning scores zero. [Matching rule](docs/adr/ADR-013-prefix-block-matching.md)
- The gateway registers its workers with the oracle, and does so again after an oracle restart. Scored routing starts after five successful measurements, about 75 seconds at the default interval. A worker that cannot be measured reports full pressure.
- Under the semantic strategy, each worker takes at most 64 unfinished requests (`STRATUM_MAX_IN_FLIGHT`). When every worker is full, a request waits in the gateway if `STRATUM_MAX_WAITING` allows it. Otherwise it gets a 429, without a logged decision. Round-robin has no such cap. [Waiting line decision](docs/adr/ADR-016-requests-wait-in-the-gateway.md)
- The routing event is on disk before the answer leaves. The request goes to the worker while the event is written, so a crash can lose the events of requests that were not answered yet. The log records a choice, including choices followed by a failed generation. It cannot prove a completed inference. The gateway currently supplies zero for the ingress dependency. [Log decision](docs/adr/ADR-017-answers-wait-for-the-log.md)
- A gateway that can no longer write its log finishes the requests in progress and exits, so that a supervisor starts it again. Several gateways can share the same workers. They do not see each other's load, so a client should use one at a time. [Second gateway decision](docs/adr/ADR-015-two-gateways-chosen-by-the-client.md)
- The exporter reads a single ordered redb snapshot. The observer aggregates into worker and strategy maps while reading. Only accept a complete report after both the decoder and exporter succeed. See the [engineering review](docs/ENGINEERING_REVIEW.md) for measurements and open risks.

## Verify a change

Run the checks for the code boundary that changed. The [CI workflow](.github/workflows/ci.yml) lists the locked Rust commands and the Go and Python checks. The [security workflow](.github/workflows/security.yml) audits Rust, Go, and the Python environment separately. A passing benchmark, test run, and dependency scan answer different questions. Record the exact revision and workload in any published result, and retain failed or inconclusive runs with their conditions.

For a routing change, test the scored decision and the fallback, then read the resulting log. For a performance claim, compare the same requests against a fixed baseline with the routing and warmup conditions declared in advance. Use [the project scope](docs/SCOPE.md) and [decision records](docs/adr) for existing constraints and trade-offs.

### Reproduce snapshot coverage locally

Run these PowerShell commands from the repository root with Rust and Go installed. The fixture uses deterministic oracle inputs and runs without an inference worker or oracle service.

```powershell
$log = Join-Path ([IO.Path]::GetTempPath()) ("stratum-oracle-" + [guid]::NewGuid() + ".redb")
cargo run --manifest-path crates/Cargo.toml --locked -p stratum-router --example write_oracle_fixture -- $log
Push-Location services/causal-observer
go run ./cmd/observer -path $log -stratum-replay-dir ../../crates/stratum-replay -oracle-report
Pop-Location
```

The expected output includes one complete snapshot, one absent snapshot, and zero partial snapshots. The log contains two ingress records in addition to two routing decisions. The coverage denominator includes only decoded routing decisions. Remove the temporary log after inspecting it.
