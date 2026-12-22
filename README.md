# Stratum

**An LLM inference gateway that records why each request went where it did.**

When a gateway sends a request to the wrong worker, the evidence is usually gone by the time anyone asks. Stratum commits each routing decision to an ordered log before the request leaves, then lets you read the log back with a separate tool. It speaks to Ollama-compatible workers and is built for local routing experiments.

[Architecture](ARCHITECTURE.md) · [Engineering review](docs/ENGINEERING_REVIEW.md) · [Scope](docs/SCOPE.md) · [Decision records](docs/adr) · [CI](https://github.com/ananyat6979-commits/Stratum/actions/workflows/ci.yml)

## Try it without a model

You need Rust stable, Go and Python 3. The stub workers return a fixed reply, so this shows the routing path and says nothing about inference speed.

```sh
git clone https://github.com/ananyat6979-commits/Stratum.git
cd Stratum
python3 benchmarks/harness/stub_worker.py --port 9000 &
python3 benchmarks/harness/stub_worker.py --port 9001 &

STRATUM_ROUTING_STRATEGY=round_robin \
STRATUM_WORKER_0_URL=http://127.0.0.1:9000 \
STRATUM_WORKER_1_URL=http://127.0.0.1:9001 \
STRATUM_EVENT_LOG_PATH=/tmp/stratum.redb \
cargo run --locked --manifest-path crates/Cargo.toml -p stratum-gateway
```

From a second terminal, send a few requests:

```sh
curl -X POST http://127.0.0.1:8080/v1/chat/completions \
  -H 'content-type: application/json' \
  -d '{"model":"phi3:mini","messages":[{"role":"user","content":"hello"}],"max_tokens":16}'
```

Stop the gateway, then read its log from the repository root:

```sh
cd services/causal-observer
go run ./cmd/observer -path /tmp/stratum.redb -stratum-replay-dir ../../crates/stratum-replay -oracle-report
```

After four requests the report shows two decisions for each worker:

```text
routing decisions by worker:
  worker-0                       2
  worker-1                       2
```

On Windows, or with a real Ollama worker, follow the [setup guide](docs/runbooks/gateway-dev-setup.md).

## How it works

```mermaid
flowchart LR
    Client --> Gateway
    Gateway --> Router
    Oracle[Cache oracle] -. memory pressure .-> Router
    Router -->|commit decision| Log[(Event log)]
    Router --> Worker
    Log --> Observer
```

| Path | Language | What it does |
| --- | --- | --- |
| [`crates/stratum-gateway`](crates/stratum-gateway) | Rust | HTTP entry point, rate limits by service class, worker health |
| [`crates/stratum-router`](crates/stratum-router) | Rust | Round-robin and an experimental scored strategy |
| [`crates/stratum-replay`](crates/stratum-replay) | Rust | Ordered event log on redb, with streamed export |
| [`services/cache-oracle`](services/cache-oracle) | Python | Polls workers and smooths a memory pressure signal |
| [`services/causal-observer`](services/causal-observer) | Go | Reads the log and reports what was decided |
| [`services/experiment-engine`](services/experiment-engine) | Python | Sequential test and doubly robust effect estimator |
| [`benchmarks`](benchmarks) | Python | Workloads, runner and recorded runs |

## Problems worth reading about

**Checking a result every few minutes without fooling yourself.** Repeatedly peeking at an ordinary t-test inflates false positives. The experiment engine uses a mixture sequential test, and [Monte Carlo tests](services/experiment-engine/tests/test_msprt_type1_error.py) check that its false positive rate stays below the stated limit.

**A health signal that lied.** A worker could return HTTP 200 with a broken body and be recorded as healthy, with a cached prompt to its name. The gateway now requires a completed reply before it learns anything. [Test](crates/stratum-gateway/src/ingress.rs)

**A log that overwrote itself.** After a restart, the event clock began again at zero, so a new record could replace an old one. It now resumes from the highest stored key. [Test](crates/stratum-replay/src/event_log.rs)

**A report that held every event in memory.** Streaming one record at a time cut allocated bytes by 96.9% on 10,000 events. Timings were too noisy to claim a speedup. [Measurements](docs/ENGINEERING_REVIEW.md#replay-performance)

## Status

Round-robin routing works as shown above. The scored strategy, called `semantic` in the code and used by default, is experimental and should not be relied on yet:

- **It can send everything to one worker.** With two equal workers, all 82 requests in a test run went to the first. The score has no term for load.
- **Two of its four inputs are [constants](services/cache-oracle/src/stratum_oracle/api.py).** Prompt similarity compares character trigrams, so unrelated text can look like a match.
- **Its weights are fixed.** The LinUCB learner in the router crate is not connected.

Other limits:

- Ten failed requests in a row remove a worker until the gateway restarts, and a misspelled model name counts as a failure.
- Concurrent requests can be logged in a different order from the one they were routed in.
- The gateway listens on loopback and does not validate tokens.
- `stratum-raft`, `stratum-scheduler` and `stratum-chaos` are empty placeholders. [Scope](docs/SCOPE.md) lists what is deferred.

### The 11-day experiment

An 11-day run compared the two strategies over 2,000 completed request pairs and detected no latency difference. **It does not answer whether cache-aware routing helps.** Both workers appear to have shared one Ollama instance, so either choice would have reached the same cache. The saved checkpoint does not record worker addresses, so this cannot be confirmed from the data. Another 2,088 pairs were skipped after failed requests. The next run needs two separate backends and a record of every request. [Checkpoint](benchmarks/harness/phase2_full_run.json) · [Earlier analysis](docs/ENGINEERING_REVIEW.md#interpreting-the-cpu-experiment)

## Run the tests

```sh
cargo test --manifest-path crates/Cargo.toml --locked --workspace --all-features
(cd services/causal-observer && go test ./...)
(cd services/cache-oracle && uv sync --locked --dev && uv run --no-sync pytest -q)
(cd services/experiment-engine && uv sync --locked --dev && uv run --no-sync pytest -q)
```

The last suite includes a Monte Carlo check that can take several minutes on a slower machine.

## Licence

[Apache-2.0](LICENSE)
