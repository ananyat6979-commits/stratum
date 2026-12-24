# Semantic routing against round robin on two GPUs, 2026-12-23

| Run | Workload | Pairs | Round robin | Semantic | Difference | 95% interval |
|---|---|---|---|---|---|---|
| 1 | Eight shared beginnings | 10 | 837 ms | 654 ms | -183 ms (-22%) | -231 to -136 ms |
| 2 | Eight shared beginnings | 40 | 857 ms | 664 ms | -193 ms (-23%) | -219 to -168 ms |
| 1 | No shared beginning (control) | 6 | 1,353 ms | 1,354 ms | +1 ms | not a planned test |
| 2 | No shared beginning (control) | 6 | 1,352 ms | 1,374 ms | +22 ms | not a planned test |

These are mean latencies from scheduled arrival to the end of the reply.
Semantic routing was faster in all 50 pairs of the two main runs, by 8% to 41%.
No request failed in either run.

**Why it was faster.** Workers served 73% of prompt tokens from their caches
under semantic routing and 42% under round robin in run 1, and 72% and 40% in
run 2. In the control nothing could be reused, and the gain disappeared.

**Setup.** Each run was one Kaggle session with two Tesla T4s, one Ollama 0.40.25 server on
each, `qwen2.5:1.5b`, prompts of about 1,850 tokens, replies of up to 32 tokens
and 2.4 to 2.5 requests per second. The gateway was commit `6a68dd0`. In each run
a pilot of six pairs set the load and the number of pairs, before the main run
began with new random seeds. The second pilot varied more, so it asked for 40.

**How far run 2 is independent.** It used other GPUs and its own pilot, but the
same seeds. Its first ten pairs therefore repeat the prompts of run 1, and the
other 30 are new. The runs are reported side by side, not pooled.

**Limits**

- The conditions were chosen so that caching could matter. Each worker had four
  cache slots for eight shared beginnings, and Ollama's second cache in main
  memory was off. With it on, the gain should be smaller.
- It is one small model, one load level and one kind of machine. The size of the gain
  will differ elsewhere.
- Round robin ignores load as well as caches. This does not compare semantic
  routing with a strategy that only balances load.

**Files.** `result.json` is the analysis and `plan.json` is what the pilot fixed.
`records.zip` holds every request. `second-run/` holds the same three for run 2. To repeat the analysis from `benchmarks/harness`:

```sh
unzip ../results/two_backends_2026-12-23/records.zip -d /tmp/two-backends
uv run python two_backend.py analyze --out /tmp/two-backends/shared \
  --workers http://127.0.0.1:11434 http://127.0.0.1:11435 \
  --model qwen2.5:1.5b --gateway-bin unused
```
