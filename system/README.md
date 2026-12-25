# DocMind on Stratum

This folder runs two projects as one system. [DocMind](https://github.com/ananyat6979-commits/DocMind) answers questions about documents with quoted passages. Its model calls go through the Stratum gateway, which shares them between two model servers. A second gateway takes over when the first one is lost.

```mermaid
flowchart LR
    Person --> UI[DocMind app] --> API[DocMind API]
    API --> DB[(PostgreSQL + pgvector)]
    API -->|prompt and trace ID| GW[Stratum gateway 0]
    API -. when gateway 0 is lost .-> GW1[Stratum gateway 1]
    GW & GW1 --> W0[Worker 0] & W1[Worker 1]
    GW --> Log[(Decision log)]
    GW1 --> Log1[(Decision log)]
    API & GW & GW1 -. traces, metrics .-> T[Grafana]
```

What broke under load, what was changed and the measured limits are in the [failure report](../docs/postmortems/2026-12-22-one-worker-down.md).

## Start it

You need Docker with Compose 2.24 or later and about 10 GB of disk. From the repository root:

```sh
docker compose -f system/compose.yml up --build --wait
```

The first start builds DocMind and the gateway and downloads a 400 MB model, so it takes several minutes. Then open:

| Address | What it is |
| --- | --- |
| http://127.0.0.1:8501 | The DocMind app. Sign in with the key `local-demo-key`. |
| http://127.0.0.1:3000/d/stratum-docmind | The dashboard. Each slow question links to its trace. Three [alerts](telemetry/alerts.yaml) are listed there too, but notify nobody. |
| http://127.0.0.1:8080/metrics | The first gateway's raw metrics. The second one's are on port 8081. |

This repository's own design documents are loaded as the library, so ask about those. An answer takes 20 to 40 seconds on four cores. The model is Qwen2.5 0.5B, chosen because two copies fit on a laptop CPU. It is too small to judge answer quality.

To test the software without waiting for a model, replace both workers with stand-ins that take half a second per answer:

```sh
docker compose -f system/compose.yml -f system/compose.stand-in.yml up --build --wait
```

Stop with `docker compose -f system/compose.yml down`. Add `-v` to delete the data too.

## Load it and break it

Needs [uv](https://docs.astral.sh/uv/). With the stand-ins running:

```sh
uv run system/bench.py ramp   --mode stand-in --rates 4 8 12 14 16 20 --seconds 40 --out ramp.json
uv run system/bench.py faults --mode stand-in --capacity 16 --out faults.json
uv run system/bench.py table  ramp.json faults.json
uv run system/bench.py check  faults.json
```

`ramp` raises the rate until fewer than 99% of questions are answered. `check` exits with an error if a [service target](../docs/postmortems/2026-12-22-one-worker-down.md#results) was missed, and every pull request that touches this system has to pass it. `faults` sends a steady load that one worker can carry alone, then:

| Fault | What is done |
| --- | --- |
| `rolling_restart` | Both gateways and both workers are [restarted one after the other](#update-it) |
| `worker_stopped` | One worker is killed, then started again |
| `worker_frozen` | One worker is paused. It accepts connections and never replies |
| `worker_slow` | One worker takes ten times as long |
| `worker_hung` | One worker answers its health checks and never finishes an answer |
| `workers_stopped` | Both workers are killed, then started again |
| `gateway_stopped`, `gateway_frozen` | The first gateway is killed or paused |
| `api_process_killed` | One of the API's two server processes is killed |
| `database_away`, `database_frozen` | PostgreSQL is killed or paused |
| `telemetry_away` | The service that collects traces and metrics is killed |
| `overload` | Three times the questions the workers can answer |

Where one worker is broken it is the first, which gets more of the questions. Pick some faults with `--only`, and change when questions arrive with `--seed`. All of them take about 18 minutes. Given several result files, `table` adds their runs up. `--questions FILE` writes down every single question of a test.

`ramp` and `faults` repeat 12 questions, so a model server soon has the passages for them in its cache. With `--new-questions` it has to read them every time.

Questions arrive at random times whether or not earlier ones have finished, and each wait is counted from the planned arrival. A test that waited for a reply before asking again would slow down with the system and hide the worst delays.

The same measurement runs on GitHub's machines from the [System workflow](../.github/workflows/system.yml), under "Run workflow".

## Run it on GPUs

[two_gpus.ipynb](two_gpus.ipynb) runs the same tests on Kaggle's free machine with two T4 GPUs. Each worker has its own, with a model of 7 billion parameters. Docker cannot run there, so [without_docker.py](without_docker.py) starts the services of `compose.yml` as plain processes, which only that machine can reach. The report has [the results](../docs/postmortems/2026-12-22-one-worker-down.md#with-a-larger-model-on-two-gpus).

## Run it on several machines

[kubernetes](kubernetes/README.md) has the same system on Kubernetes: three machines, two copies of every part and three of the database. The tests there also take a whole machine away, or roll out a new version, while questions arrive.

## Update it

Restart one part at a time, and wait until it is healthy before the next one.

- **A gateway** that is asked to stop finishes its answers and takes no new questions. DocMind uses the other one meanwhile.
- **A worker** would cut its answers off, so first tell both gateways to send it nothing new. The command returns once the worker has finished what it had:

  ```sh
  docker compose -f system/compose.yml exec gateway-0 stratum-gateway drain worker-0
  docker compose -f system/compose.yml exec gateway-1 stratum-gateway drain worker-0
  ```

  Restart the worker, and then run the same two commands with `resume` in place of `drain`.
- **DocMind's API and the database** have no second copy, so updating them interrupts the service.

## Settings

| Variable | Default | Meaning |
| --- | --- | --- |
| `MODEL` | `qwen2.5:0.5b` | Any Ollama model |
| `WORKER_SLOTS` | 1, or 4 with stand-ins | Answers a worker produces at once. The gateway sends it no more than that |
| `WORKER_QUEUE` | 2, or 12 with stand-ins | Questions per worker that may wait in the gateway before it refuses |
| `STALL_SECONDS` | 50, or 3 with stand-ins | A worker with unfinished calls that sends no part of an answer for this long is taken out of service. Must exceed the longest time to a first word |
| `ACTIVE_QUERIES` | 4, or 16 with stand-ins | Questions each of DocMind's two server processes works on before it refuses |
| `WARM_UP` | empty | A question that each worker answers before it counts as healthy. On a GPU, give it one as long as a real question: the driver compiles the GPU programs during the first answer, which took about a minute on a T4 after the model had been loaded |
| `WORKER_THREADS` | 2 | Threads per model server. More than its cores makes it nearly stop |
| `WORKER_0_CPUS`, `WORKER_1_CPUS` | `0,1` and `2,3` | Cores of each model server |
| `QUERY_TIMEOUT_SECONDS` | 170, or 30 with stand-ins | Longest a question may take |
| `DOCMIND_SOURCE` | a fixed DocMind commit | Path or address to build DocMind from |

## Limits

- Everything runs on one machine, so losing the machine stops the system. [On Kubernetes](kubernetes/README.md) it does not.
- DocMind's API and the database have no second copy. While one of them is away, questions are refused or fail.
- Docker restarts a process that stops, but not one that hangs. A frozen gateway is only bypassed until someone restarts it.
- The keys and passwords in these files are public, and the ports listen on loopback only. Do not expose them.
- With this setup the gateway chooses the worker with the shortest expected wait. The experimental cache-based scoring is not used.
- Each gateway accepts at most 50 interactive requests a second, from all clients together. That limit is fixed in the code.
