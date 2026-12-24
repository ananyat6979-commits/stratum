# Stratum

Stratum is a gateway that sits in front of Ollama-compatible LLM workers and picks which one gets each request. It writes the choice and the reason to an ordered log before the answer leaves, and a separate tool reads the log back. I built it to compare routing strategies on a local machine.

[Architecture](ARCHITECTURE.md) · [Engineering review](docs/ENGINEERING_REVIEW.md) · [Scope](docs/SCOPE.md) · [Decision records](docs/adr) · [CI](https://github.com/ananyat6979-commits/Stratum/actions/workflows/ci.yml)

## Two ways to pick a worker

I sent eight conversations through two workers, one request at a time and in random order. Each row is a conversation and each square is one of its turns.

<picture>
  <source media="(max-width: 600px) and (prefers-color-scheme: dark)" srcset="docs/figures/conversations-small-dark.svg">
  <source media="(max-width: 600px)" srcset="docs/figures/conversations-small-light.svg">
  <source media="(prefers-color-scheme: dark)" srcset="docs/figures/conversations-dark.svg">
  <img src="docs/figures/conversations-light.svg" alt="Worker chosen for each turn of eight conversations. Under round-robin, 29 of 56 follow-up turns went to a different worker than the turn before. Under the scored strategy, none did." width="100%">
</picture>

Round-robin alternates workers, so a conversation often lands on one that has not seen it. The scored strategy, called `semantic` in the code, compares the start of each prompt with what every worker recently completed and prefers the longest match. It also counts unfinished requests and memory pressure.

The workers here were stubs that return a fixed reply, so the figure shows where requests went and nothing about speed. A [separate run on two GPUs](benchmarks/results/two_backends_2026-12-23) measured speed: with long shared beginnings, the scored strategy cut mean latency by 22% against round robin, and with none it gained nothing. [Rows](docs/figures/conversations.json) · [Script](benchmarks/harness/conversation_routing.py) · [Matching rule](docs/adr/ADR-013-prefix-block-matching.md)

## Try it without a model

You need Rust stable, Go and Python 3. This uses the same stub workers.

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

## Running a real application through it

[`system/`](system) starts [DocMind](https://github.com/ananyat6979-commits/DocMind), my document question answering app, with its model calls going through Stratum to two model servers. One command starts it with traces and a dashboard, and another adds load and breaks a part on purpose. Here one of two simulated model servers froze for 45 seconds. Each line is one question, from the moment it was asked to the moment it ended. Pink ones got no answer.

<picture>
  <source media="(max-width: 600px) and (prefers-color-scheme: dark)" srcset="docs/figures/worker-frozen-small-dark.svg">
  <source media="(max-width: 600px)" srcset="docs/figures/worker-frozen-small-light.svg">
  <source media="(prefers-color-scheme: dark)" srcset="docs/figures/worker-frozen-dark.svg">
  <img src="docs/figures/worker-frozen-light.svg" alt="Every question of one test as a line from the moment it was asked to the moment it ended. First version: 194 of 247 answered during the fault, with up to 71 open at once. Now: 246 of 246 answered, with up to 15 open at once." width="100%">
</picture>

Over all tests with one of them down, the first version answered 85% of the questions, and the current one answers all of them. With a model of 7 billion parameters on two GPUs it answered 3,546 of 3,547. The [failure report](docs/postmortems/2026-12-22-one-worker-down.md) has the measurements, what broke and what I changed. [Rows](docs/figures/worker-frozen.json)

## What is in the repository

| Path | Language | What it does |
| --- | --- | --- |
| [`crates/stratum-gateway`](crates/stratum-gateway) | Rust | HTTP entry point, admission by service class, worker health |
| [`crates/stratum-router`](crates/stratum-router) | Rust | Round-robin and scored routing |
| [`crates/stratum-replay`](crates/stratum-replay) | Rust | Ordered event log on redb, with streamed export |
| [`services/cache-oracle`](services/cache-oracle) | Python | Polls workers and smooths a memory pressure signal |
| [`services/causal-observer`](services/causal-observer) | Go | Reads the log and reports what was decided |
| [`services/experiment-engine`](services/experiment-engine) | Python | Sequential test and doubly robust effect estimator |
| [`benchmarks`](benchmarks) | Python | Workloads, runner and recorded runs |
| [`system`](system) | Compose, Python | DocMind and the gateway as one system, with load and failure tests |

## Bugs and measurements

**Checking an experiment while it runs.** Looking at an ordinary t-test every few minutes inflates false positives. The experiment engine uses a mixture sequential test, and [Monte Carlo tests](services/experiment-engine/tests/test_msprt_type1_error.py) check that its false positive rate stays below the stated limit.

**Broken replies counted as healthy.** A worker could return HTTP 200 with a malformed body, and the gateway would record a success and remember the prompt as cached there. It now waits for a completed reply before it records either. [Test](crates/stratum-gateway/src/ingress.rs)

**Log records overwritten after a restart.** The event clock started again at zero, so a new record could replace an old one. It now resumes from the highest stored key. [Test](crates/stratum-replay/src/event_log.rs)

**Memory use of the log report.** The report used to load every event at once. Streaming one record at a time cut allocated bytes by 96.9% on 10,000 events. Timings were too noisy to claim a speedup. [Measurements](docs/ENGINEERING_REVIEW.md#replay-performance)

## Limits

- Scored routing is the default, but it needs the cache oracle running. Until the oracle has taken five measurements, about 75 seconds, the gateway picks the worker with the shortest expected wait.
- Two of the four score inputs, predicted latency and service class, are still [constants](services/cache-oracle/src/stratum_oracle/api.py). The weights are fixed, and the LinUCB learner in the router crate is not connected.
- Prompt matching works on 64-byte blocks, so a prompt shorter than that never matches. The gateway cannot see when a worker drops something from its cache.
- Several gateways can share the same workers, but they do not see each other's load, so a client should use one at a time.
- The gateway listens on loopback unless `STRATUM_BIND_ADDRESS` says otherwise, and does not validate tokens.
- [Scope](docs/SCOPE.md) lists what is deferred.

### The 11-day experiment

I compared the two strategies over 11 days and 2,000 completed request pairs and detected no latency difference. The run cannot say whether cache-aware routing helps, because both workers appear to have shared one Ollama instance, and either choice would have reached the same cache. The saved checkpoint does not record worker addresses, so I cannot confirm that from the data. Another 2,088 pairs were skipped after failed requests. [Checkpoint](benchmarks/harness/phase2_full_run.json) · [Earlier analysis](docs/ENGINEERING_REVIEW.md#interpreting-the-cpu-experiment)

The [replacement experiment](benchmarks/harness/two_backend.py) refuses to start unless the two workers have separate caches. On two T4 GPUs, with eight long shared beginnings, semantic routing cut mean latency by 22% against round robin (95% interval 18% to 26%, ten pairs of runs). A second run of 40 pairs on other GPUs measured 23% (20% to 25%). With no shared beginnings there was no gain. The setup was chosen so that caching could matter. [Result and limits](benchmarks/results/two_backends_2026-12-23)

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
