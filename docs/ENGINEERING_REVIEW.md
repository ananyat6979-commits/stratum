# Stratum engineering review

Stratum lets an operator compare two ways to route generation requests and inspect the decisions afterward. It is suitable for local routing experiments. The current log cannot reconstruct a historical semantic decision from scratch or verify that an inference completed.

[Architecture and setup](../ARCHITECTURE.md) · [Scope](SCOPE.md) · [Experiment checkpoint](../benchmarks/harness/phase2_full_run.json) · [Change set](https://github.com/ananyat6979-commits/stratum/pull/2)

## How to read the evidence

This review starts at [f254d01](https://github.com/ananyat6979-commits/stratum/tree/f254d0117b90967b70e69219aa40821c81c1c000). Source links below point to the revised implementation. A loopback worker and deterministic oracle signals exercise the request and storage contracts. Those fixtures do not run a language model. The CPU experiment predates these fixes. Its checkpoint is the source for the historical figures.

## Findings and fixes

| Priority | Boundary | Failure and change | Evidence |
| --- | --- | --- | --- |
| High | [Gateway feedback](../crates/stratum-gateway/src/ingress.rs#L497) | A successful HTTP status with an invalid body could register a cache success and clear a worker's failure streak. Require a completed non-streaming reply. Return 502 and record a failure otherwise. | The original code returned 200 on the first invalid reply. The [loopback test](../crates/stratum-gateway/src/ingress.rs#L1156) checks malformed JSON, a worker error, an unfinished reply, degradation and recovery. |
| High | [Token budget](../crates/stratum-gateway/src/ingress.rs#L354) | The client limit reached the internal request and disappeared at dispatch. Forward it as [a generation option](https://docs.ollama.com/modelfile#valid-parameters-and-values). Reject zero and negative limits before routing. | The fixture requires 17 tokens in the outbound request. The rejection test checks that the log stays empty. Actual generated token counts still depend on the worker. |
| High | [Restart ordering](../crates/stratum-replay/src/event_log.rs#L209) | A reopened log started again at zero. A repeated timestamp and event ID could replace a prior record. Seed the next clock value from the highest ordered key, including across gaps. | [Restart test](../crates/stratum-replay/src/event_log.rs#L558) exercises both open modes, a repeated ID and a sparse clock. Existing overwritten data cannot be recovered by this fix. |
| High | [Worker registry](../crates/stratum-router/src/worker_registry.rs#L158) | A repeated registration retained the old endpoint. Update the spec while preserving health. Enumerate by worker ID so ties and cold starts have a stable order for fixed membership. | [Registry test](../crates/stratum-router/src/worker_registry.rs#L325) registers in reverse order, degrades a worker, rotates its address and checks both entries. |
| High | [Dependency verification](../.github/workflows/security.yml) | A suppressed command failure produced a green Python audit without a successful scan. The Rust baseline reported 18 findings. Restoring the Python check exposed four reports across two oracle dependencies. | See [baseline](https://github.com/ananyat6979-commits/stratum/actions/runs/50667169302), [restored scan](https://github.com/ananyat6979-commits/stratum/actions/runs/50854337015) and [recheck](https://github.com/ananyat6979-commits/stratum/actions/runs/51042757171). Keep the shared binary format under review when changing bincode. |
| Medium | [Signal refresh](../crates/stratum-router/src/http_signals_provider.rs#L99) | The poller retained its cache after the provider went away. A failed HTTP status could reach JSON decoding. Use a weak reference, bound a poll by the freshness window and require an acceptable status. | A drop test checks cache ownership. Cached signal tests cover stale and unknown workers. A pending request may still finish before the task exits. |
| Medium | [Scoring](../crates/stratum-router/src/scoring.rs#L173) | The semantic router repeated the maximum latency scan and recomputed the winner's score for logging. Return the tied candidates and their score together. | A normalized tie test checks every tie, score 0.75 and compatibility with the index-only API. No end-to-end speed claim follows from removing this pass. |
| Medium | [Event export](../crates/stratum-replay/src/bin/dump_events.rs#L96) and [reporting](../services/causal-observer/cmd/observer/main.go#L90) | Both programs accumulated every event. Export validated bytes from one read snapshot. Bound each read to one frame, update counters immediately and close the pipe before waiting on a decode error. | [Stream tests](../services/causal-observer/cmd/observer/main_test.go) cover empty, mixed and truncated input. The Rust visitor test checks ordering, byte equality and early exit. |
| Medium | [Snapshot coverage](../services/causal-observer/internal/eventlog/decode.go) | A single present field could count as a complete snapshot. Check all five fields and distinguish partial data from absence. | [Cross-language CI](https://github.com/ananyat6979-commits/stratum/actions/runs/51042757199) verifies one cold and one scored decision from the Rust fixture. Partial snapshots are exercised separately with decoder tests. |

### Verification record

At [d6f5821](https://github.com/ananyat6979-commits/stratum/tree/d6f582162eb4e97701166de7be90df835eca4286), the [Rust job](https://github.com/ananyat6979-commits/stratum/actions/runs/51043997714/job/157599010521) passed 156 unit and integration tests plus two distinct doctests. The [oracle suite](https://github.com/ananyat6979-commits/stratum/actions/runs/51043997714/job/157599009956) passed 49 tests and the [experiment suite](https://github.com/ananyat6979-commits/stratum/actions/runs/51043997714/job/157599010696) passed 55. The [Go job](https://github.com/ananyat6979-commits/stratum/actions/runs/51043997714/job/157599010608) passed its build, vet, package tests and Rust fixture. The separate Protobuf job hit an anonymous download rate limit during setup. The workflow now uses a read-only job token for [Buf setup](https://github.com/bufbuild/buf-setup-action/blob/v1/action.yml). Check [current runs](https://github.com/ananyat6979-commits/stratum/actions) for the complete status.

## Replay performance

The comparison runs [BenchmarkReport](../services/causal-observer/cmd/observer/main_test.go) on 10,000 identical 126-byte frames, one worker and one strategy. It checks both the worker count and the absent-snapshot count. The input is prepared outside the timed loop. The baseline uses the buffered reader and decoder at [476cb6b](https://github.com/ananyat6979-commits/stratum/tree/476cb6ba51bead35789352afdc72456654834410), with the same fixture and the original decode-then-summarize calls. The revised path uses [e59c918](https://github.com/ananyat6979-commits/stratum/tree/e59c918560ed62fe52cfa535ab2e15c251d2732a).

From `services/causal-observer`, using Go 1.26.3 on Windows amd64, Intel Core i5-8250U, one Go scheduler processor, five samples with five reports per sample.

```sh
go test ./cmd/observer -run '^$' -bench '^BenchmarkReport$' -benchmem -count=5 -benchtime=5x -cpu=1
```

| Median per report | Buffered | Streaming |
| --- | ---: | ---: |
| Bytes allocated | 91,824,572 | 2,884,801 |
| Allocations | 320,027 | 250,009 |
| Elapsed time, separate runs | 73.33 ms | 502.55 ms |

The measured allocation volume dropped 96.9%. These are cumulative Go allocations, not peak memory. The first streaming timings were substantially slower and varied from 320 to 1,526 ms. The buffered range was 69 to 88 ms. A second comparison compiled both implementations into the same Go test binary. The baseline used its original decoder in a separate package. With the same input and one scheduler processor, five samples of three reports each, the streaming median was 29.87 ms (16.05 to 34.92 ms) and the buffered median was 67.18 ms (49.61 to 115.28 ms). The streaming group ran first. The timing order reversed across experiments, so the defensible result is the reduction in allocation volume. A repeat on an idle machine with randomized run order would be needed for a latency claim.

The input excludes subprocess startup, redb reads, Rust deserialization, report printing and inference. The exporter keeps a read transaction open for the duration of the scan. The Go report retains the current event and counters proportional to distinct worker and strategy names. High-cardinality names, large payloads and slow readers still matter. The library's explicit `load_all` API still collects a vector for callers that request it.

## Interpreting the CPU experiment

The [checkpoint](../benchmarks/harness/phase2_full_run.json) has 2,000 completed and 2,088 skipped pairs. The sum of semantic minus round-robin times is -813.243 seconds. Dividing by the completed count gives -0.4066 seconds per completed pair. The final e-value of 0.1601 falls below 20 at alpha 0.05. The run found no statistically detectable benefit. It also cannot establish equal performance. Both worker URLs very likely pointed at one Ollama, so routing had nothing to change. See [the shared backend note](SCOPE.md#phase-2-semanticrouter-routing-quality-benchmark-complete-honest-null-result).

The two arms shared request bodies and alternated submission order. The historical gateway did not forward the requested generation cap. The checkpoint cannot reconstruct actual token counts, the full variance, individual failure causes or the missing pairs. Skipping 51.1% of attempts makes any inference about all traffic particularly uncertain. Keep new runs separate. Record per-arm status, prompt family, worker, ordering, generated token count and latency before reducing observations to a checkpoint.

## Remaining risks and acceptance tests

1. **Medium, availability.** [Ten failures](../crates/stratum-router/src/worker_registry.rs#L125) exclude a worker. The gateway probes it every five seconds and [readmits](../crates/stratum-router/src/worker_registry.rs#L216) it as degraded. The probe checks that the server answers, not that a model can generate. Client errors no longer count against a worker. Exercise recovery with a real backend before unattended use.
2. **High, replay interpretation.** The [gateway](../crates/stratum-gateway/src/ingress.rs#L453) passes a placeholder ingress ID. The fixture writes its own ingress events. The selected worker's snapshot omits competing candidates, weights and outcomes. Test a versioned transition against retained logs before expanding the wire format. An undecodable payload can also mean a different event type or a legacy record.
3. **Medium, contention.** [Append](../crates/stratum-replay/src/event_log.rs#L231) routes and commits under one lock, so decisions are serialized by disk speed. The commit runs on a blocking thread and still precedes dispatch. In a local release-build test with 16 concurrent callers and two async threads, the worst delay seen by an unrelated task fell from 40.6 ms to 1.9 ms, while the median commit wait rose from 0.20 to 4.62 ms. Those are single runs on one Linux machine. No throughput limit was established here.
4. **Medium, routing policy.** [Affinity](../crates/stratum-router/src/semantic_router.rs#L266) expects a session prefix that the normal HTTP path does not supply. Degraded workers can still win ordinary scoring. Equal scores now rotate, and in-flight requests count as load. The cap of 64 unfinished requests per worker is a safety bound, not a tuned value. The ordered registry trades average constant-time lookup for logarithmic lookup. Test membership changes and realistic fleet sizes before generalizing the two-worker results.
5. **Medium, deployment scope.** Loopback fixtures verify protocol handling. They do not establish backend cache eviction behavior, distributed recovery, GPU throughput, full chat template compatibility or production authentication. See [deferred work](SCOPE.md#deferred-not-started).
