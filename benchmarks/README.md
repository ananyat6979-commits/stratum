# STRATUM Benchmark Methodology

## Core Principle

Every benchmark result in `results/` is a falsifiable claim with a stated
null hypothesis, open-loop load, bootstrap confidence intervals, and hardware fingerprint. A number without a confidence interval
is an anecdote. A benchmark without a stated hypothesis is unfalsifiable.

## Load Generation

Requests arrive as a Poisson process. The harness draws the arrival times from
a recorded seed before the run and sends each request at its own time, even if
earlier ones are still waiting.

Standard closed-loop generators exhibit **coordinated omission**: when the
server is slow they send less, so slow periods are undersampled. Sending on a
fixed schedule avoids that. Latency runs from the scheduled arrival to the end
of the reply, so every request that arrives during a stall records its own wait.
No synthetic samples are added.

Failed requests are excluded from the latencies and reported as an error rate.
Read the two together.

Reference: Tene (2015), "How NOT to measure latency",
https://www.infoq.com/presentations/latency-pitfalls

**Results recorded before 2026-12-22 used an older generator.** It sent requests
one at a time at even spacing, measured from the scheduled time, and then added
synthetic samples as well. That counted stalls twice and inflated the tail. In a
simulation of 3,000 requests with one 2 second stall, it reported a p99 of
1,360 ms where the true value was 20 ms. Do not compare those percentiles with
new runs.

## Statistical Reporting

Every latency summary includes:
- Point estimate (sample percentile)
- 95% bootstrap confidence interval (non-parametric, no normality assumption)
- Sample size (number of successful requests)

Every A/B comparison includes:
- Welch's t-test (not Student's, no equal-variance assumption)
- Bootstrap CI on the absolute difference
- Bootstrap CI on the relative difference (%)
- Cohen's d effect size with conventional interpretation
- p-value with explicitly stated alpha and null hypothesis

## Result Files

Each benchmark run produces two files in `benchmarks/results/`:

| File | Contents |
|------|----------|
| `<name>_<date>_<run_id>.parquet` | One row per successful request, with metadata columns for reproducibility |
| `<name>_<date>_<run_id>_meta.json` | Human-readable summary: config, percentiles with CIs, hardware fingerprint, git SHA |

Parquet files use Snappy compression. They can be read with DuckDB,
pandas, or any Parquet reader.

## Reproducing a Result

1. Check out the git SHA from the `meta.json` file
2. Start `stratum-gateway` on `127.0.0.1:8080`
3. Run the scenario with the same config

```powershell
# Install harness dependencies
cd benchmarks\harness
uv sync --locked

# Run the baseline scenario
uv run python runner.py run `
    --config ..\scenarios\gateway_baseline.yaml `
    --output ..\results\
```

## Comparing Routing on Two Backends

`harness/two_backend.py` compares semantic routing with round robin on two model
servers, and refuses to start if they share a cache. It works in pairs of blocks
and treats the pair as the sample. A pilot fixes the load and the number of
pairs, then the main run uses new seeds. The reasoning is in the file's header.

[`notebooks/two_backend_experiment.ipynb`](notebooks/two_backend_experiment.ipynb)
runs all of it on Kaggle with one server on each of two T4 GPUs. The
[two runs of 2026-12-23](results/two_backends_2026-12-23) found semantic routing
22% and 23% faster with shared beginnings, and no gain without them.

### Recorded commit IDs

Author details were corrected across the history on 2026-12-22, which gave
later commits new IDs. File contents did not change. Recorded results keep
their original `git_sha`. Use this table to find the matching commit. IDs
not listed are unchanged.

| Recorded | Current |
|----------|---------|
| `91b0715` | `0cd5138` |
| `e72b5e2` | `e204874` |
| `eb1e0e3` | `613cbda` |
| `f04bbea` | `8a3b66b` |

## Benchmark Phases

| Phase | Benchmark | Compares |
|-------|-----------|----------|
| 0/1 | `gateway_baseline_round_robin` | Absolute gateway overhead, no inference |
| 1 | `semantic_vs_round_robin` | Routing overhead of the two strategies, with a stub worker |
| 2 | `phase2_runner.py` | End-to-end latency of the two strategies with real inference |

## What These Benchmarks Do NOT Measure (Yet)

- Inference latency (no model running in Phase 0/1)
- Multi-worker load balancing effectiveness (no workers)
- KV cache hit rate improvement (the recorded runs did not measure it)
- NUMA memory bandwidth effects (no NUMA hardware / emulation configured)

These are explicitly deferred and documented here so the scope of each
benchmark's claims is unambiguous.
