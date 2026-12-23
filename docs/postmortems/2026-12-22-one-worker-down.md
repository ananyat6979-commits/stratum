# One worker down, and four other ways to break it

**Date**: 2026-12-22. **System**: [DocMind on Stratum](../../system/README.md). **Raw results**: [system/results](../../system/results).

I connected DocMind to Stratum, wrote down what the system should achieve, and then broke one part at a time under steady load. The first version lost accepted questions under every fault. Under overload it answered 95 of 1,438 questions and left the other 1,343 to time out. After the changes below, no accepted question was lost in the same tests on the same machine.

These are planned tests on one machine, not an incident with real users.

## Results

The targets were fixed before the first measurement and were not changed. These results use stand-in workers of known speed. [Results with a real language model](#with-a-real-language-model) are further down.

| Target | Before | After |
| --- | --- | --- |
| 99% of accepted questions answered at normal load | 100% up to 16 questions a second | 100% |
| The same with a worker stopped | 96.3% | 100% |
| The same with a worker frozen | 79.9% | 100% |
| 95% of refusals within 1 second | nothing was refused, questions waited 30 seconds and failed | 0.02 s |
| Gateway adds under 25 ms for 95% of requests | met, but missed with a real model | met, but missed with a real model |
| Recovery within 30 seconds of a fault ending | 0.3 s or less | 0.2 s or less |

Each fault lasted 45 seconds. 244 questions arrived in that time at 5.6 a second, which one worker can carry alone. Overload offered 48 a second for 30 seconds, three times what both workers can answer.

| Fault | Answered before | Answered after | Refused after | Failed after | p95 answer, before to after |
| --- | --- | --- | --- | --- | --- |
| Worker stopped | 235 of 244 | 244 of 244 | 0 | 0 | 1.25 s to 1.24 s |
| Worker frozen | 195 of 244 | 244 of 244 | 0 | 0 | 28.57 s to 1.69 s |
| Worker ten times slower | 213 of 244 | 244 of 244 | 0 | 0 | 25.75 s to 5.54 s |
| Database away | 0 of 244 | 0 of 244 | 244 | 0 | |
| Overload | 95 of 1,438 | 501 of 1,438 | 937 | 0 | 28.70 s to 5.25 s |

A refused question gets an immediate 503 that says when to try again. **Refusing is not answering.** While the database is away nobody gets an answer, before or after. The change is that they learn it at once.

## What broke, and what changed

**A stopped worker kept receiving questions.** The gateway tried one worker, and returned an error if that failed. It now tries one other worker. [Decision record](../adr/ADR-014-failover-and-worker-probes.md)

**A frozen worker looked healthy.** It accepted connections and never replied, so there was no error to count, and 48 calls waited on it until DocMind gave up. The gateway now asks each worker for a sign of life every two seconds. After two silent probes it moves the waiting questions elsewhere. The slowest 1% still took over six seconds, because noticing takes that long.

**A slow worker got the same share as a fast one.** The gateway alternated between them. It now picks the worker with the fewest unfinished calls, so the slow one completed 30 calls while the other completed 211. Questions already on the slow worker still take about five seconds, and the gateway does not take a slow worker out of service.

**Overload wasted almost all the work.** Every question was accepted and queued. By the time a worker finished one, DocMind had usually stopped waiting: the workers completed 778 calls, and 95 reached the person who asked. Two limits now keep the queue short, one per worker in the gateway and one per server process in DocMind.

**DocMind opened a new database connection for every step.** My first fix for overload missed the target, with 95% of refusals within 1.52 seconds. A profile showed DocMind and PostgreSQL spending most of their processor time on opening connections. DocMind now keeps and reuses them. In a 30 second overload test on my development machine, answers rose from 333 to 513. DocMind also refuses before it searches, so a refusal costs almost nothing.

**A missing database looked like a bug.** A question in progress failed with a 500, and the others got a 503 without a retry time. Both are now a 503 with one.

## The limit

Two stand-in workers with four slots each, at half a second per answer, can produce 16 answers a second. Each rate ran for 40 seconds.

| Rate | Before: answered, p95 | After: answered, p95 |
| --- | --- | --- |
| 4/s | 174 of 174, 0.69 s | 174 of 174, 0.61 s |
| 8/s | 309 of 309, 0.79 s | 309 of 309, 0.66 s |
| 12/s | 486 of 486, 0.96 s | 486 of 486, 0.83 s |
| 14/s | 512 of 512, 0.97 s | 512 of 512, 0.81 s |
| 16/s | 658 of 658, 6.48 s | 623 of 658, 3.30 s, 35 refused |
| 20/s | 805 of 805, 16.99 s | not run, the ramp stops below 99% |

The new version starts refusing at the workers' limit. The old one answered everything at 20 a second for 40 seconds by letting people wait up to 17 seconds, and a longer test would have ended as the overload test did. That is a trade I chose: a short burst above the limit now sees refusals where it used to see long waits.

## With a real language model

The same tests ran with Qwen2.5 0.5B on two Ollama servers with two cores each. One answer takes 20 to 30 seconds this way, so the counts are small and only the large differences mean anything. The time limit per question was 110 seconds. Each fault lasted seven minutes, and overload two.

| Test | Answered before | Answered after | Refused after | Failed after |
| --- | --- | --- | --- | --- |
| 0.06 questions a second, five minutes | 17 of 17 | 17 of 17 | 0 | 0 |
| Worker stopped | 8 of 15 | 14 of 15 | 1 | 0 |
| Worker frozen | 8 of 15 | 14 of 15 | 1 | 0 |
| Three times the usual limit | 16 of 22 | 14 of 22 | 8 | 0 |

**One target was missed here.** The gateway should add under 25 ms for 95% of requests. With the real model it did so for 87% to 100%, depending on the test. In each test that missed, one or two requests were slower. The old version missed it too, with 75% to 100%. The models keep all four cores busy, so the gateway probably waits for its turn on the processor, but I have not confirmed that.

Two things had to change before a real model worked at all. My first run used a 30 second limit, and one answer of ten arrived in time. Then I found that each model server started four threads while sharing four cores with the other. In a trial with two cores and four threads each, none of seven questions finished within 110 seconds. With two threads each, all four trial questions finished in under 30 seconds.

## How it was measured

- One GitHub Actions runner ran the old version and then the new one: 4 virtual cores of an Intel Xeon Platinum 8573C and 16.8 GB of memory. The tests with a real model ran the same way on a second runner, with 4 virtual cores of an AMD EPYC 9V74. The load generator, both workers, the database and every service shared it.
- "Before" is the gateway at commit `d559770` with DocMind at `4e5b526`, and the gateway's old limit of 64 unfinished calls per worker. "After" is DocMind at `5108f65` and this branch. Both used the same test program and settings.
- The stand-in workers hold a slot for a fixed time and run no model. DocMind's real embedding model, database and quote checks did run.
- Questions arrived at random times whether or not earlier ones had finished, and waits count from the planned arrival.
- Each number is from one run with fixed random seeds. The difference between machines is large: earlier runs of the same tests on other GitHub runners gave different limits, which is why both versions are compared on one.

## What this does not show

- **No high availability.** The gateway, DocMind's API and the database each run once. Losing any of them stops the system.
- **No real network.** Everything talks over one machine's loopback, so lost packets and split networks were not tested.
- **No long runs.** No single test ran for longer than ten minutes, so slow leaks would not show.
- **Nothing about cache-aware routing.** The cache signal was off, and the gateway used its fallback.
- **Nothing about answer quality.**

## Next

- Run it with a larger model on two GPUs.
- Take a worker out of service when it is slow, not only when it is silent.
- Run a second gateway.
