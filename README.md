# Stratum

Stratum is a gateway that sits in front of Ollama-compatible LLM workers and picks which one gets each request. It writes the choice and the reason to an ordered log before the answer leaves, and a separate tool reads the log back. I built it to compare routing strategies on a local machine.

[Architecture](ARCHITECTURE.md) · [Engineering review](docs/ENGINEERING_REVIEW.md) · [Scope](docs/SCOPE.md) · [Decision records](docs/adr) · [CI](https://github.com/ananyat6979-commits/Stratum/actions/workflows/ci.yml)

## In simple words

Picture a café with two cooks and one waiter. The cooks are copies of an AI model, and each can only handle a few orders at a time. The waiter decides who gets the next one. Stratum is the waiter.

<p>
<picture>
  <source media="(max-width: 600px)" srcset="docs/figures/cafe-small.svg">
  <img width="100%" src="docs/figures/cafe.svg" alt="A comic about a café, in three pictures. Before, a cook walks out, and 30 of 748 orders are lost. Before, a cook falls asleep at the stove while the waiter thinks everything looks fine, and 157 of 749 orders are lost. Now the waiter asks the cooks if they are awake and gives the order to the one who is, and none of 744 orders are lost, either way.">
</picture>
</p>

**A frozen server was five times worse than a stopped one.** A cook who walks out is easy to notice, because the orders start coming back. A cook who falls asleep still takes every order and never finishes one. So now Stratum asks every server every two seconds whether it's awake, and moves the questions of one that isn't. In the same tests it lost none. If both are out, nobody gets an answer, but people are told right away.

These tests ran on one machine, with stand-ins for the models. Later I repeated them with a real model of 7 billion parameters on two GPUs. With one part at a time stopped, frozen or slowed down, 3,546 of 3,547 questions were answered. Then I put the whole system on Kubernetes, which spreads it over several machines, so I could switch off an entire machine. That lost 24 of 2,062 questions. When it was the machine with the main database, nearly all questions were turned down until a copy took over, which took up to 80 seconds. My three machines were containers on one computer, with stand-ins for the models. I haven't run it in a real cloud yet. [Failure tests](docs/postmortems/2026-12-22-one-worker-down.md) · [Kubernetes tests](system/kubernetes)

### How it works, step by step

An app sends its questions to Stratum, and Stratum decides which server answers each one. A program that stands in between like this is called a gateway. The steps describe the setup in [`system/`](system). The code and the rest of this page call the servers workers.

1. The question joins one line inside Stratum, oldest first. A server only gets what it can start right away, so if it breaks, only the few questions it was working on have to start over. When the line is full, new questions are turned down at once and told when to try again. [Decision record](docs/adr/ADR-016-requests-wait-in-the-gateway.md)
2. Stratum works out how long the question would wait at each server. It counts the answers that server still has to finish, adds this one, and multiplies by how slow the server has been lately. The shortest wait wins. When I made one server ten times slower, it finished 7 answers and the other one 729. [Code](crates/stratum-router/src/worker_registry.rs)
3. The choice and the reason for it are saved to a log on disk. No answer leaves before that's done, so I can look up which server wrote it, even after a crash. [Decision record](docs/adr/ADR-017-answers-wait-for-the-log.md)
4. Every two seconds, Stratum asks each server for a sign of life. If one is silent twice in a row, or stops sending words for too long, its questions start over at the other server. This is called failover. A question gets two tries at most, because more would pile extra work onto a system that's already in trouble. [Decision record](docs/adr/ADR-014-failover-and-worker-probes.md)
5. The answer goes back once it's complete. There are two copies of Stratum too, and the app switches to the second if the first one stops. [Decision record](docs/adr/ADR-015-two-gateways-chosen-by-the-client.md)

There's another way to pick a server. A model keeps what it has just read in memory, and can skip it when the next question starts the same way. So Stratum can also remember which openings each server has read, in blocks of 64 bytes, and prefer the server with the longest match. [The next section](#two-ways-to-pick-a-worker) compares that with simply taking turns.

The gateway and the log are written in Rust, with Axum and a small database called redb. The gateway adds less than 25 milliseconds to 95% of the questions. A Go program reads the log, and the load tests are in Python. Ollama runs the models, Docker Compose starts everything with one command, and Grafana shows how long each step took. On every change to the system, GitHub starts it on one machine and on Kubernetes, breaks parts of it, and fails the check if too many questions get lost.

Here are the same five steps in the café.

<p>
<picture>
  <source media="(max-width: 600px)" srcset="docs/figures/cafe-path-small.svg">
  <img width="100%" src="docs/figures/cafe-path.svg" alt="The five steps of Stratum, drawn as a café. One: people join one line, oldest first, and when it is full the next person is told at once when to come back. Two: the waiter picks the cook who will be free first, and a spare waiter stands ready. Three: the choice is written into a book before any answer leaves. Four: one cook falls asleep, and the order moves to the other one. Every two seconds the cooks are asked if they are awake. Five: the finished order goes out to the person who asked.">
</picture>
</p>

The rest of this page goes into detail. To start it yourself, go to [Try it without a model](#try-it-without-a-model).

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
