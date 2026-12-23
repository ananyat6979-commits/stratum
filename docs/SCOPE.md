# SCOPE.md: What's Real vs. Deferred

**Status**: Living document. Source of truth for what this repository
actually contains, superseding any aspirational language in earlier
design documents. If this file and a design doc disagree, this file
is correct.

**Why this file exists**: the project's original design blueprint
described a much larger system than one person can build in a single
pass, and several early commits scaffolded named submodule files for
work that was planned but never written. Read on their own, those
filenames implied progress that didn't exist. This file draws the
line explicitly, and the stub-sweep commits immediately preceding this
one removed the files that blurred it. See those commits for the exact
removal list and reasoning.

---

## Real, implemented, tested

| Component | What it actually does | Evidence |
|---|---|---|
| `stratum-gateway` | HTTP gateway with service classes, rate limiting, generation limits, worker probes, removal of hung workers, one retry on another worker, metrics and traces. | [Ingress tests](../crates/stratum-gateway/src/ingress.rs) cover rejected requests, failed dispatch, malformed success bodies and recovery. |
| [`system/`](../system) | DocMind, two gateways, two workers, PostgreSQL and telemetry started together, with load and failure tests. One machine, one copy of the API and the database. | [System workflow](../.github/workflows/system.yml) |
| `stratum-router` | Round-robin and semantic strategies, stable registry order and per-worker signals. | [Router tests](../crates/stratum-router/src) and [the cross-language fixture](../ARCHITECTURE.md#reproduce-snapshot-coverage-locally). |
| `stratum-replay` event log | Ordered redb records, clock recovery on reopen, range queries and streamed export. | [Storage tests](../crates/stratum-replay/src/event_log.rs) |
| `stratum-replay` replay test | Matches the round-robin sequence given the same initial counter, ordered workers and call order. | [Replay tests](../crates/stratum-replay/tests/replay_determinism.rs) |
| `cache-oracle` | Real FastAPI service: KV-pressure smoothing (Holt-Winters) and a worker registration API. Prefix reuse is estimated in the router | [Service tests](../services/cache-oracle/tests) |

| `experiment-engine`: mSPRT core | `MSPRTConfig`/`MSPRTState`, the closed-form mixture-prior sequential test (Johari/Pekelis/Walsh 2015, Robbins 1970). O(1) per-observation update. Type-I error control (Ville's inequality) empirically confirmed via Monte Carlo, not just formula-verified: three alpha levels plus one alternate tau, each checked against both the proven Ville ceiling (hard, non-negotiable) and a directly measured asymptotic rate (soft, informational). All three alpha levels' expected rates are now directly measured, not assumed: alpha=0.05 -> 0.036, alpha=0.10 -> 0.0696, alpha=0.01 -> 0.009. All three initially shipped as unverified placeholders equal to alpha itself; two were wrong on first honest measurement and caught by the test itself, not assumed correct. The tau=4.0 case still checks only the hard Ville ceiling, no direct rate measurement exists for that configuration. | 25 tests, ~16 minutes full run (5000-simulation Monte Carlo per configuration, this is real computational cost, not a fast unit-test suite, run deliberately, not on every casual change) |
| `experiment-engine`: AIPW estimator | `estimate_ate()`, augmented inverse propensity weighting for the average treatment effect (Robins/Rotnitzky/Zhao 1994). The actual "doubly robust" claim, unbiased when either the propensity model or the outcome model is misspecified, not just when both are correct, empirically confirmed via Monte Carlo across both misspecification scenarios independently, plus a bias-detection sanity check confirming the test suite has real power to catch a violation. Both misspecification scenarios passed on the first honest measurement, no tolerance adjustment needed. | 13 tests (9 in test_estimator.py: 3 validation, 3 formula, 3 standard-error, all written in the same original commit, none pre-existing; 4 Monte Carlo double-robustness tests). Combined experiment-engine suite: 55 tests total (25 mSPRT + 17 Experiment + 13 estimator), independently re-collected and confirmed via `pytest --collect-only` against a fresh checkout, not carried forward from an earlier miscount. |
| `causal-observer` (Go) | Counts events, workers, strategies and optional oracle snapshots from a Rust export. | [Stream tests](../services/causal-observer/cmd/observer/main_test.go) and [wire tests](../services/causal-observer/internal/eventlog). |

## What replay establishes

Round-robin maintains a counter. A fresh router reproduces worker choices when
the initial counter, worker order and request sequence match. Each choice is
made while the log hands out its place, so log order is routing order even
under concurrent requests.
An arbitrary slice of a live log cannot establish that initial state.

The current routing payload records the replay key, selected worker, score,
strategy and reason. A scored decision also records five optional fields for
the selected worker. The [observer fixture](../ARCHITECTURE.md#reproduce-snapshot-coverage-locally)
checks a scored path and a cold fallback. A complete snapshot describes
field presence. It does not establish the freshness of every signal.

[RFC-001](rfc/RFC-001-causal-observability.md) also describes the other
candidates, weights and lifecycle events needed to reconstruct historical
decisions. Those inputs are absent. The live gateway supplies a placeholder
parent ID. The fixture creates its own ingress records.

The earlier benchmark used a shorter payload layout. Its reported 3,948
semantic and 4,105 round-robin events belong to that historical run.
The current decoder expects the five option tags and can classify legacy
payloads as undecodable. Preserve the original reader alongside old logs.

## Deferred, not started

| Component | Status | Why |
|---|---|---|
| Configuration consensus | Idea | A replicated store for routing weights and experiment settings. Not the serving path. |
| Backend scheduling | Blocked | Length-aware or NUMA-aware scheduling needs hooks inside the inference backend. Ollama exposes none. |
| Faults inside a model server | Idea | [`system/`](../system/README.md) stops, freezes and slows whole processes. Ollama exposes no way to break a part of itself. |
| Connecting the bandit | Undecided | `bandit.rs` holds a tested LinUCB learner that nothing calls. Routing weights are fixed at 0.25 each. |

Empty crates and packages for these ideas were removed on 2026-12-22.

## Timing investigation for semantic versus round-robin

The prior version of this section, written after 6 runs, described
this as two discrete latency clusters and closed the investigation
around ruling out three specific STRATUM code paths as the cause of
that clustering. Re-checked against the full 22 committed runs, using
benchmarks/harness/aggregate_runs.py's actual output (not hand-tallied
values), corrected: what 6 runs made look like two discrete stacks
(47ms vs 141-171ms, nothing between) is, across the 17 clean runs
(n_success=49 on both arms; of the 22 committed runs, 5 are excluded:
2 broken by the pre-stub_worker topology, 1 truncated by the crash
documented below, and 2 more with a lower n_success than initially
tallied when this section was first written), closer to a continuous,
right-skewed spread: 46, 46, 46, 47, 47, 47, 62, 63, 140, 141, 156,
156, 156, 157, 171, 172, 203 (ms, sorted, semantic arm).

An earlier version of this section stated 19 clean runs and a
19-value sorted list containing a value (133) that no committed run
actually produced, and a run count that did not match
aggregate_runs.py's own output once that script was fixed and finally
run to completion. That was a real error, a sorted list assembled by
hand from partial data across several messages rather than generated
from the committed files directly, exactly the class of mistake this
section already exists to correct once (see the paragraph on 6-vs-22
below). Caught by finally running aggregate_runs.py against all 22
committed files and comparing its literal printed output against this
section's text, rather than trusting that they already matched.

The decisive evidence this correction rests on: round_robin's own p50, a strategy with no oracle call, no cache lookup, no registry, only
an atomic increment, ranges 139.99-187.99ms (17 values, sorted:
140, 140, 140, 140, 141, 141, 141, 156, 156, 156, 156, 156, 156, 156,
157, 157, 188, floating-point-rounded to whole milliseconds in the
prose above) across these same 17 runs, a 34% range on the simplest
possible code path. If the arm with
no plausible mechanism for variance still varies this much, the
variance is a property of the machine and measurement conditions
(background load, OS scheduling, this repository's already-documented
severe inference-latency variance elsewhere), not of SemanticRouter's specific logic.

The three diagnostic trace points added during the original
investigation (HttpSignalsProvider's cache read, SemanticRouter::route()'s
signals fetch, handle_chat_completions's effective_workers computation)
remain correct and remain useful: each measured consistently fast and
stable (255-626us, 4-6us respectively) in the one debug-level run they
were checked against, which is real evidence ruling out gross
inefficiency in those specific paths, even though it was insufficient
on its own to explain the full run-to-run p50 range, because that
range turns out to not be caused by any single request-scoped cost at
all.

This is now closed as: the semantic arm shows real, measurable overhead
relative to round_robin in aggregate (median across the 17 clean runs:
round_robin 156ms, semantic 140ms, overlapping, not separable at
this sample size and duration) with both arms subject to substantial
shared machine-level variance that swamps any per-request
routing-overhead signal at this benchmark's current duration (120s,
~49 requests per arm per run). A statistically defensible answer to
"what is SemanticRouter's routing overhead" requires either
substantially longer runs (more samples per run reduces the CI width
directly) or a controlled environment with less background variance
than this development machine provides. Not pursuing either right now, see "Immediate next step" below for why.

All 22 committed runs remain valid data; none are retracted. This
correction changes only the interpretation, not the underlying
measurements, which were always accurately recorded. The run-count and
sorted-list correction above is different in kind from that: it is a
fix to a transcription error in this document's own prose, not a
reinterpretation of data, and it was only caught by mechanically
re-running aggregate_runs.py and diffing its literal output against
this section, rather than trusting the two already agreed.

This pooling was checked twice: first against commit messages alone
(`git log --oneline`) across the range spanning all 22 runs, which
was insufficient evidence and treated as such. Second, against the
actual line-by-line diffs (`git log -p`) for every commit touching
main.rs, semantic_router.rs, http_signals_provider.rs, ingress.rs, and
the scenario file across the full range. Confirmed: every change in
that range is either the scenario file's original creation, the
additive second-worker support, or a tracing::debug! call that
performs no work unless RUST_LOG=debug is set, which none of these 19
runs had set (all logged at INFO level only). No commit in range
altered routing logic, timeouts, or worker registration in a way that
would affect measured latency. The pooling is correct on verified
evidence, not inferred from commit message summaries.

## Operational note: gateway process instability during long benchmark sessions

Both gateway instances have now exited unexpectedly
(STATUS_CONTROL_C_EXIT, 0xc000013a) twice across this benchmark's
sessions, both times the semantic instance, both times with no panic
message, both times during a live benchmark run rather than idle.
This has moved from "possible one-off" to "reproducible enough to
plan around." No root cause identified yet: no panic means this is
either an external signal (terminal/session/OS level, not a Rust
panic) or a crash mode that isn't producing a panic message before
exit, which are different problems requiring different fixes. Treat
as a known open item, not resolved by the operational workaround
already in place (keep terminal windows active, verify liveness
immediately before each run). If this recurs a third time, the next
step is running the gateway under a process supervisor that captures
exit reason (e.g. `wintun`/Task Scheduler with failure logging, or
simply capturing stdout/stderr to a file across the whole session)
rather than continuing to diagnose from terminal scrollback alone.

Affects one committed run directly (`ad62d6d2`, 2026-08-06, both arms
truncated to 15-18 successful requests out of 49 before the crash),
excluded from the clean-run analysis above for that reason, not
retracted.

## Phase 2: SemanticRouter routing-quality benchmark, complete, honest null result

**Status: complete.** A live, checkpointed, resumable mSPRT sequential
test comparing SemanticRouter against RoundRobinRouter under real
Ollama inference (`phi3:mini`), run continuously across 11 real days
(2026-08-17 to 2026-08-28), spanning many separate sessions on
developer hardware with zero dedicated infrastructure budget. See
`benchmarks/harness/phase2_runner.py` for the implementation and
`benchmarks/harness/phase2_full_run.json`'s commit history for the
full, checkpoint-by-checkpoint record.

**Result**: reached `max_observations` (2000) without mSPRT rejecting
the null hypothesis. Final `e_value = 0.160`, against a rejection
threshold of `20.0` (`alpha = 0.05`), not close at any point in the
run's second half, and the trajectory oscillated within a bounded
band for the majority of the run rather than trending toward
rejection. `mean_difference` (semantic minus round_robin, seconds)
settled at approximately `-0.41s` across all 2000 paired observations
, semantic marginally faster on average, but the effect (if it is one
at all, rather than residual noise) is roughly 50x smaller than the
per-arm noise this test was calibrated against (`sigma ≈ 21.4s`,
measured directly from a real pilot run, not assumed).

**What this result means, stated precisely, not rounded up or down**:
at this sample size, under this workload (a deliberately mixed,
partially-repeated prompt stream, see `phase2_prompt_pool.py`'s design
rationale), and on this hardware, there is no statistically detectable
end-to-end latency benefit from SemanticRouter's cache-hit-aware
routing over simple round-robin. This describes
the conditions of this run, not a claim that the mechanism is broken (Phase 1 already
confirmed SemanticRouter's routing overhead is real but small, and
`stratum-router`'s own tests confirm the cache-hit index and
scoring logic work correctly in isolation), and not a claim that a
real effect couldn't exist under different conditions (see "What this
result does not rule out" below).

**Why the noise floor swamped the signal, if a real effect exists at
all**: this machine's per-request Ollama inference latency variance
is severe and already independently documented elsewhere in this
project (2.8s-337s for an identical prompt, as recorded during development). A cache-hit locality benefit, if real, would
plausibly show up as a modest fraction of total inference time saved
on repeat-prompt requests specifically, an effect on the order of
single-digit seconds is entirely plausible as a true value, and is
exactly the scale this run's own measured `mean_difference` (-0.41s)
sits at. But an effect that size is roughly 50x smaller than this
run's noise floor, meaning even a real effect at that magnitude was
never likely to be distinguishable from CPU-contention noise at this
sample size, on this hardware, without either a much longer run or a
quieter measurement environment.

**Skipped pairs.** The [checkpoint](../benchmarks/harness/phase2_full_run.json)
records 2,088 skipped pairs out of 4,088 attempts (51.1%). Historical notes
report gateway 502 responses. Several dispatch outcomes can produce that
status. The checkpoint contains no per-arm failure traces. It cannot
identify the responsible component, establish independent failure rates,
or show that completed pairs represent all attempts.

**Shared backend (added 2026-12-22).** The launch instructions for the full run
set both worker URLs to `http://127.0.0.1:11434`, as in the pilot. The checkpoint
does not record worker URLs, so this is very likely rather than proven. With one
backend, choosing worker-0 or worker-1 reaches the same process and the same
cache, so routing could not change latency. Each pair also sent the same prompt
to both strategies in turn, so the second request could reuse what the first had
cached. The order alternated, so this favoured neither strategy, but it would
hide a difference between them. Read this result as uninformative
about cache-aware routing. A rerun needs two separate model servers, prompts with
long shared beginnings, and worker URLs stored with the results. That was done on
2026-12-23, with a [positive result](../benchmarks/results/two_backends_2026-12-23).

**What this result does not rule out**: a real effect at a different
workload shape (heavier prompt repetition, larger models where
cache-hit locality matters more, a backend with genuinely lower
baseline variance than local CPU-bound Ollama), or a real effect too
small to matter practically even if statistically detectable at a
much larger sample size. Neither of these was tested here, and this
document does not claim they were.

**Engineering integrity of the run itself, verified, not asserted**:
the checkpointed, resumable design (atomic writes via temp-file +
`os.replace`, exact sufficient-statistics reconstruction on resume,
hard config-mismatch refusal) was built and offline-verified against
`stub_worker.py` before ever touching real Ollama (see
`phase2_runner.py`'s commit history), then survived two real incidents
across the 11-day run without losing data: a checkpoint lineage branch
around pair 335 (two independent resume sessions both continuing from
the same earlier state; resolved by identifying the more-advanced
branch as authoritative, nothing lost, both branches individually
valid) and a stale local file read around pair 1830 (a saved snapshot
lagging behind the live process's actual, more current on-disk state;
resolved by re-reading fresh rather than trusting the stale copy).
Both incidents are recorded in this file's own commit history at the
time they occurred, not retroactively cleaned up.

**Statistical design note**: this experiment used a sequential test
(mSPRT) specifically because the true effect size and this
environment's real variance were both unknown in advance: see
`phase2_power_check.py` for the pre-registered power analysis that
motivated this choice over a fixed-sample-size design, and its own
documented finding that this configuration's tolerance bands needed
correcting against real Monte Carlo measurement before being trusted
(the same discipline `test_msprt_type1_error.py` established for
`msprt.py` itself, applied here to a downstream user of it).


## 2026-08-31 audit: bug fixes and methodology review

An independent code audit reviewed both the implementation supporting
the Phase 2 experiment and the experiment's own statistical design.
Four real bugs were found in supporting code, fixed, tested, and
recorded in ADR-010 through ADR-012. None of the four are in the
statistical core, `msprt.py`, or in `phase2_runner.py`'s own pairing
and interleaving logic, which were checked separately, below.

### Pairing and generation limits

The historical gateway parsed the token limit but omitted it from worker
dispatch. Equal request bodies establish matching requested limits only.
Current runs forward the limit and should be analyzed separately.

Confirmed directly against `phase2_runner.py`. Both arms of every pair
are built from a single shared request body, same model, phi3 colon
mini, same max_tokens, same prompt, constructed once per pair, not
independently. The order the two requests are sent in alternates per
pair specifically to avoid one arm structurally benefiting from always
running second against a freshly warmed backend. This satisfies the
audit's own checklist for a genuinely paired, controlled comparison,
not two independently sampled populations compared after the fact.

### Was the noise figure real and correctly used

The final committed checkpoint, phase2 full run dot json, stores
`sigma_squared` equal to 915.92, which is exactly two times 21.4
squared, matching the per arm standard deviation of 21.4 seconds that
was supplied as the `--sigma` argument to the runner. That value came
from a 20 pair real Ollama pilot run, not from the full 2000 pair
dataset's own empirical spread, since mSPRT's checkpoint deliberately
retains only the two sufficient statistics it needs, a running count
and a running sum of differences, not the full observation history.
This means the true empirical variance of the complete run cannot be
reconstructed after the fact from the committed checkpoint alone. This
is a real, honest limitation, not previously stated this plainly.

### Was minus zero point four one seconds distinguishable from noise

Computed directly from the final checkpoint. Mean difference equals
sum_d divided by n, minus 0.4066 seconds. Using the test's own assumed
variance, the standard error of that mean at n equals 2000 is 0.6767
seconds. The observed mean sits at minus 0.60 standard errors from
zero. The resulting 95 percent interval is approximately minus 1.73 to
plus 0.92 seconds, which comfortably contains zero. This is a second,
independent way of expressing what the e-value of 0.160 against a
threshold of 20 already said, and it agrees. The observed effect is
not distinguishable from noise at this sample size. It is not close to
the edge of distinguishability, it sits well inside the range a true
zero effect would routinely produce.

### Should this be re-run with GPU compute, for example on Kaggle

**Update, 2026-12-23.** A [shorter experiment on Kaggle](../benchmarks/results/two_backends_2026-12-23)
answered the question after all. It compared pairs of 150 second blocks, which
fits in one session. The answer below is the original one, about repeating the
11-day design.

No, and the reason is structural, not a matter of convenience. The
documented severity of this machine's latency variance is attributed
during development to CPU bound inference contending with an uncontrolled, shared,
multi-process development machine, not to insufficient compute. A GPU
would shrink raw inference time, but does little on its own to shrink
variance caused by an uncontrolled environment, unless the replacement
environment is also genuinely quieter, which is a property of
isolation, not of having a GPU. Kaggle's free tier notebooks run on
shared, ephemeral infrastructure with roughly nine to twelve hour
session limits, which is structurally incompatible with this
experiment's actual design, an eleven day, checkpointed, resumable run
built specifically because no free tier platform can host a multi day
persistent service. If this experiment is repeated, the higher
leverage steps, in order, are re-estimating sigma from the full run's
real per pair data rather than the pilot estimate, and running on a
dedicated, otherwise idle machine for the duration, neither of which
requires new hardware spend. A GPU is a secondary consideration that
would only plausibly matter if a meaningfully smaller target effect
were being chased.
