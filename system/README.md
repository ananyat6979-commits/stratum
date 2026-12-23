# DocMind on Stratum

This folder runs two projects as one system. [DocMind](https://github.com/ananyat6979-commits/DocMind) answers questions about documents with quoted passages. Its model calls go through the Stratum gateway, which shares them between two model servers.

```mermaid
flowchart LR
    Person --> UI[DocMind app] --> API[DocMind API]
    API --> DB[(PostgreSQL + pgvector)]
    API -->|prompt and trace ID| GW[Stratum gateway]
    GW --> W0[Worker 0]
    GW --> W1[Worker 1]
    GW --> Log[(Decision log)]
    API -. traces, metrics .-> T[Grafana]
    GW -. traces, metrics .-> T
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
| http://127.0.0.1:3000/d/stratum-docmind | The dashboard. Each slow question links to its trace. |
| http://127.0.0.1:8080/metrics | The gateway's raw metrics. |

This repository's own design documents are loaded as the library, so ask about those. An answer takes 20 to 30 seconds on four cores. The model is Qwen2.5 0.5B, chosen because two copies fit on a laptop CPU. It is too small to judge answer quality.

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
```

`ramp` raises the rate until fewer than 99% of questions are answered. `faults` sends a steady load that one worker can carry alone, then:

| Fault | What is done |
| --- | --- |
| `worker_stopped` | One worker is killed, then started again |
| `worker_frozen` | One worker is paused. It accepts connections and never replies |
| `worker_slow` | One worker takes ten times as long |
| `database_away` | PostgreSQL is killed, then started again |
| `overload` | Three times the questions the workers can answer |

Questions arrive at random times whether or not earlier ones have finished, and each wait is counted from the planned arrival. A test that waited for a reply before asking again would slow down with the system and hide the worst delays.

The same measurement runs on GitHub's machines from the [System workflow](../.github/workflows/system.yml), under "Run workflow".

## Settings

| Variable | Default | Meaning |
| --- | --- | --- |
| `MODEL` | `qwen2.5:0.5b` | Any Ollama model |
| `WORKER_SLOTS` | 1, or 4 with stand-ins | Answers a worker produces at once |
| `WORKER_QUEUE` | 3, or 16 with stand-ins | Unfinished calls allowed per worker before the gateway refuses |
| `ACTIVE_QUERIES` | 4, or 16 with stand-ins | Questions each of DocMind's two server processes works on before it refuses |
| `WORKER_THREADS` | 2 | Threads per model server. More than its cores makes it nearly stop |
| `WORKER_0_CPUS`, `WORKER_1_CPUS` | `0,1` and `2,3` | Cores of each model server |
| `QUERY_TIMEOUT_SECONDS` | 110, or 30 with stand-ins | Longest a question may take |
| `DOCMIND_SOURCE` | a fixed DocMind commit | Path or address to build DocMind from |

## Limits

- Everything runs on one machine. The gateway, the API and the database have no second copy, so losing any of them stops the system.
- The keys and passwords in these files are public, and the ports listen on loopback only. Do not expose them.
- With this setup the gateway chooses the worker with the fewest unfinished calls. The experimental cache-based scoring is not used.
