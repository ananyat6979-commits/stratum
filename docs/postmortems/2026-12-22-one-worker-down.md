# Breaking DocMind on Stratum, one part at a time

**Dates**: 2026-12-22 to 2026-12-24. **System**: [DocMind on Stratum](../../system/README.md). **Raw results**: [system/results](../../system/results).

I connected DocMind to Stratum, wrote down what the system should achieve, and then broke one part at a time under steady load. With one worker down, the first version answered 85% of the questions, and with the gateway down 23%. The current version answers all of them in the same tests on the same machines, and also with [a larger model on two GPUs](#with-a-larger-model-on-two-gpus). While the database or both workers are gone nobody gets an answer, and 95% of people are told so within 0.2 seconds.

These are planned tests, each on a single machine. No real users were involved.

In this one, one of the two workers froze for 45 seconds. Each line is one question, from the moment it was asked to the moment it ended. Pink ones got no answer. The higher the pile, the more questions were open at once.

<picture>
  <source media="(max-width: 600px) and (prefers-color-scheme: dark)" srcset="../figures/worker-frozen-small-dark.svg">
  <source media="(max-width: 600px)" srcset="../figures/worker-frozen-small-light.svg">
  <source media="(prefers-color-scheme: dark)" srcset="../figures/worker-frozen-dark.svg">
  <img src="../figures/worker-frozen-light.svg" alt="Every question of one test as a line from the moment it was asked to the moment it ended. First version: 194 of 247 answered during the fault, with up to 71 open at once. Now: 246 of 246 answered, with up to 15 open at once." width="100%">
</picture>

[Rows](../figures/worker-frozen.json)

## Results

The targets were fixed before the first measurement and have not changed. The tables compare the first version of the joined system with the current one. Workers of known speed stand in for the model servers here. [Results with a real language model](#with-a-real-language-model) are further down.

| Target | First version | Now |
| --- | --- | --- |
| 99% of accepted questions answered at normal load | 1,973 of 1,973 | 2,023 of 2,023 |
| The same with one worker down | 2,543 of 2,994, which is 85% | 2,976 of 2,976 |
| 95% of refusals within 1 second | nothing was refused, questions waited and failed | 0.2 s or less |
| Gateway adds under 25 ms for 95% of requests | missed in 9 of 29 tests, 85% in the worst | every answered request, in every test |
| Recovery within 30 seconds of a fault ending | 3.9 s or less | 1.5 s or less |

Each fault lasted 45 seconds, at 5.6 questions a second, which one worker can carry alone. Overload offered 48 a second for 30 seconds, three times what both workers can answer. Every test ran on three machines, with different arrival times on each. Questions are added up over the three runs, and times are from the worst run.

| Fault | Answered before | Answered now | Refused now | Failed now | p95 before | p95 now |
| --- | --- | --- | --- | --- | --- | --- |
| Worker stopped | 718 of 748 | 744 of 744 | 0 | 0 | 1.34 s | 1.22 s |
| Worker frozen | 592 of 749 | 744 of 744 | 0 | 0 | 27 s | 1.48 s |
| Worker ten times slower | 647 of 748 | 744 of 744 | 0 | 0 | 24 s | 1.45 s |
| Model hung behind a live server | 586 of 749 | 744 of 744 | 0 | 0 | 24 s | 1.45 s |
| Gateway stopped | 6 of 749 | 744 of 744 | 0 | 0 | 0.68 s | 0.71 s |
| Gateway frozen | 332 of 749 | 744 of 744 | 0 | 0 | 29 s | 1.32 s |
| One of the API's two processes killed | 747 of 748 | 743 of 744 | 0 | 1 | 1.51 s | 0.63 s |
| Telemetry away | 748 of 748 | 744 of 744 | 0 | 0 | 0.87 s | 0.66 s |
| Both gateways and both workers restarted in turn | 729 of 748 | 744 of 744 | 0 | 0 | 1.16 s | 0.85 s |
| Both workers stopped | 4 of 749 | 1 of 744 | 742 | 1 | | |
| Database away | 5 of 749 | 1 of 744 | 743 | 0 | | |
| Database frozen | 123 of 749 | 2 of 745 | 743 | 0 | | |
| Overload | 61 of 4,363 | 1,501 of 4,363 | 2,862 | 0 | 30 s | 2.15 s |

A refused question gets an immediate 503 that says when to try again. It is still a question without an answer. Two questions failed. One was being answered when both workers were killed at once, and the other lost its connection when the API process handling it was killed.

## What broke in the first round

**A stopped worker kept receiving questions.** The gateway tried one worker, and returned an error if that failed. It now tries one other worker. [Decision record](../adr/ADR-014-failover-and-worker-probes.md)

**A frozen worker looked healthy.** It accepted connections and never replied, so there was no error to count, and calls waited on it until DocMind gave up. The gateway now asks each worker for a sign of life every two seconds. After two silent probes it moves the questions elsewhere. Noticing takes a few seconds, so in one run the slowest 1% still took 6.5 seconds.

**A slow worker got the same share as a fast one.** The gateway alternated between them. It now compares how fast each worker's latest answer was and how much it still has to do. In the three tests the slow worker completed 7 calls and the other one 729.

**Overload wasted almost all the work.** Every question was accepted and queued. By the time a worker finished one, DocMind had usually stopped waiting: the workers completed 1,495 calls, and 61 questions were answered. The number of questions that may wait is now limited, in the gateway and in DocMind.

**DocMind opened a new database connection for every step.** A profile showed DocMind and PostgreSQL spending most of their processor time on opening connections. DocMind now keeps and reuses them. In a 30 second overload test on my development machine, answers rose from 333 to 513.

## What a second look found

After that round every test passed. So I reviewed the design again and asked what the tests had not covered.

**The check could not fail.** GitHub started the system on each pull request, stopped a worker, printed a table and passed, whatever was in the table. It now restarts every part that has a second copy, breaks four parts, and fails if a target is missed.

**A model can hang behind a healthy server.** The server answers every probe, so the worker stayed in service and its questions waited until they timed out. The gateway now also removes a worker that has unfinished work and sends nothing for a set time. The worker returns once it has generated a token.

**There was one gateway.** When it stopped, every question failed. DocMind now knows two, uses the first that answers, and asks a lost question again at the next. [Decision record](../adr/ADR-015-two-gateways-chosen-by-the-client.md)

**A frozen database held everyone.** Each question waited for the database until a time limit ended it, and an error could take more than 10 seconds. DocMind now checks PostgreSQL twice a second, refuses new questions while it is silent, and releases the ones that wait.

**A vanished client could block everyone.** Each request takes a short lock in PostgreSQL for its quota. When I cut the network while DocMind held that lock, PostgreSQL kept waiting for a client that was gone, for up to two hours by default, and refused every other request meanwhile. PostgreSQL now drops such a client after about ten seconds.

**The first question after a restart was slow.** DocMind said it was ready within 2 seconds, and the first question then took 7 to 11 seconds, because its models were loaded only when somebody asked. It now loads them first. It is ready after 10 to 22 seconds, and the first question takes 1.1 seconds or less.

**Every question paid for the same setup.** DocMind loaded the TLS certificates again for each question, which took about 30 ms. It now does that once per process.

**A full disk stopped the gateway for good.** After one failed write the log's storage engine refuses all later ones until it is reopened, so the gateway answered every question with an error until someone restarted it. It now stops by itself and is started again. The log can also be limited in size, because nothing ever removed old entries.

## What the real model found after that

With workers of known speed, every test now met every target. With the real model and a hung worker, [two of 17 questions still failed](../../system/results/second-round/model-faults-worker-hung.json). Two flaws in my own fix explain it. Later tests showed three more problems.

**A long answer looked like a hung worker.** The gateway counted whole answers, and removed a worker that finished none for 60 seconds. With both workers busy, a healthy one can take that long. The gateway now reads each answer in parts while the worker writes it, and removes a worker only when it sends nothing at all.

**Questions queued at the worker that hung.** They waited there until it was removed, and then queued again behind the other worker's. A worker now gets only what it can start at once. The rest wait in one line in the gateway, oldest first. [Decision record](../adr/ADR-016-requests-wait-in-the-gateway.md)

**A worker that had stalled got the next question at once.** Generating one token is enough to come back, and a very slow worker can do that. It now counts as slow until it has completed an answer, or for the time of ten answers. Until then it gets a question only when the gateway expects a longer wait at the other worker.

**The gateway waited for the disk.** It wrote its choice of a worker to disk before it sent the question on. On some of GitHub's machines 5% to 13% of small writes take longer than 25 ms, and there it missed its target. Now the question leaves at once, and only the answer waits until the choice is on disk. On one of these machines only 80% of the choices were on disk within 25 ms in one test, and every request still met the target. [Decision record](../adr/ADR-017-answers-wait-for-the-log.md)

**An update cut answers off.** To bring in a new version, each gateway and each worker has to be restarted in turn, and no test did that. A worker that restarts cuts its answers off, and they begin again at the other one. With the real model [one question](../../system/results/second-round/model-update-without-draining.json) was cut off there too, when the second worker's turn came, and failed. The gateway can now be told to let a worker finish first. [Decision record](../adr/ADR-014-failover-and-worker-probes.md)

I also gave a question 170 seconds instead of 110. That is long enough to notice a hung worker and still get the answer from the other one.

## The limit

Two workers with four slots each, at half a second per answer, can produce 16 answers a second. Each rate ran for 40 seconds on each of the three machines.

| Rate | First version: answered, p95 | Now: answered, p95 |
| --- | --- | --- |
| 4/s | 522 of 522, 1.17 s | 522 of 522, 0.72 s |
| 8/s | 927 of 927, 1.11 s | 927 of 927, 0.77 s |
| 12/s | 1,458 of 1,458, 3.11 s | 1,458 of 1,458, 0.83 s |
| 14/s | 1,536 of 1,536, 2.79 s | 1,536 of 1,536, 0.84 s |
| 16/s | 1,974 of 1,974, 21.0 s | 1,853 of 1,974, 1.67 s, 121 refused |
| 20/s | 2,070 of 2,415, 29.4 s | not run, the ramp stops below 99% |

The current version starts refusing at the workers' limit. The first one let people wait longer and longer. That is a trade I chose: a short burst above the limit now sees refusals where it used to see long waits.

## With a real language model

The same tests ran with Qwen2.5 0.5B on two Ollama servers with two cores each. An answer takes 5 to 40 seconds this way, depending on the machine and on whether the same question came before. Each fault lasted seven minutes with a question every 48 seconds on average, and overload lasted two minutes, so the counts are small and only the large differences mean anything. Both versions had 170 seconds per question.

| Fault | Answered before | Answered now | Refused now | Failed now | p95 before | p95 now |
| --- | --- | --- | --- | --- | --- | --- |
| Worker stopped | 16 of 33 | 31 of 33 | 2 | 0 | 26 s | 66 s |
| Worker frozen | 17 of 33 | 33 of 33 | 0 | 0 | 105 s | 58 s |
| Worker with a tenth of the processor time | 19 of 34 | 32 of 33 | 0 | 1 | 97 s | 139 s |
| Model process frozen | 31 of 31 | 32 of 32 | 0 | 0 | 58 s | 70 s |
| Gateway stopped | 0 of 33 | 34 of 34 | 0 | 0 | | 88 s |
| Gateway frozen | 6 of 33 | 32 of 32 | 0 | 0 | 159 s | 34 s |
| Both gateways and both workers restarted in turn | 32 of 34 | 32 of 34 | 2 | 0 | 97 s | 79 s |
| Overload | 41 of 78 | 39 of 78 | 39 | 0 | 109 s | 100 s |

The first version lost 147 of these 309 questions. The current one lost one, and refused 43 at once. Five things in this table need an explanation.

- **Some answers take longer now.** A failed question has no answer time, so the first version's times leave out the ones it lost. Now those are answered late. The longest took 139 seconds, on the slow worker.
- **The slow worker is still the hardest case.** Three times it said nothing for 50 seconds and was taken out of service, and the other worker answered the question. After the first time it counts as slow, and gets a question only when the gateway expects a longer wait at the other worker. One question failed: its words kept coming, but too slowly to finish within 170 seconds. The gateway does not move an answer that is still being written.
- **Under overload both versions answered about half.** The rest got an error after two minutes from the first version, and a refusal at once from the current one. This test varies a lot. In [an earlier run](https://github.com/ananyat6979-commits/Stratum/tree/1c597c7/system/results) the first version answered 62 of 78 and the later one 43, because a long queue helps when the burst is short.
- **Four questions were refused while one worker was gone.** The line holds two questions per worker in service. It is that short on purpose: if a worker is lost when both are busy and four wait, the other one has six answers to give, at about 25 seconds each, and people wait 170 seconds at most.
- **The frozen model process says little about the gateway.** Ollama repairs this by itself. In a separate check it noticed the frozen process when the next question came, started a new one, and answered after 21 seconds. The test with workers of known speed is the one that shows a lasting hang.

On one machine I also raised the rate step by step, five minutes each. Both versions answered all 32 questions at 0.02, 0.04 and 0.06 a second. At 0.08 the first one answered 26 of 26, and the current one 24 with 2 refused.

Two things had to change before a real model worked at all. My first run used a 30 second limit, and one answer of ten arrived in time. Then I found that each model server started four threads while sharing four cores with the other. In a trial with two cores and four threads each, none of seven questions finished within 110 seconds. With two threads each, all four trial questions finished in under 30 seconds.

## With a larger model on two GPUs

Then each worker got a T4 GPU and Qwen2.5 7B, on a free machine from Kaggle. The test program and the targets stayed the same. A worker writes up to four answers at once here, and an answer takes 1.5 to 8 seconds when nothing else is going on. Each fault lasted seven minutes at 0.35 questions a second, which one GPU can carry alone, and ran twice with different arrival times. Overload offered 3 a second for two minutes. Questions are added up over the two runs, and times are from the worse one.

| Fault | Answered | Refused | Failed | p95 | Longest |
| --- | --- | --- | --- | --- | --- |
| Worker stopped | 312 of 312 | 0 | 0 | 16.4 s | 24.5 s |
| Worker frozen | 310 of 310 | 0 | 0 | 16.9 s | 24.0 s |
| Worker about five times slower | 309 of 309 | 0 | 0 | 17.2 s | 71.8 s |
| Model process frozen | 311 of 311 | 0 | 0 | 19.5 s | 48.5 s |
| Gateway stopped | 309 of 309 | 0 | 0 | 18.6 s | 27.4 s |
| Gateway frozen | 312 of 312 | 0 | 0 | 16.7 s | 34.1 s |
| Both gateways and both workers restarted in turn | 312 of 312 | 0 | 0 | 19.4 s | 26.3 s |
| Both workers stopped | 1 of 313 | 309 | 3 | | |
| Overload | 351 of 709 | 358 | 0 | 30.5 s | 37.7 s |

The three failed questions were being answered when both workers were killed at once. 95% of refusals came within 0.21 seconds, and the gateway added less than 25 ms to every answered request.

**The first question of all had failed.** A worker counted as healthy once its model was loaded, which is enough on a processor. Ollama ships its GPU programs in a general form, and the graphics driver compiles them for the card when they are first used. Loading the model compiled one part. The first real question needed the rest, and for 54 seconds the GPU stood still while one processor core worked. The gateway heard nothing for 30 seconds and asked the other worker, which had to do the same. A worker can now be told to answer a long question before it counts as healthy. The first one on a new machine is then ready after 148 seconds, and the second after 10, because it finds the compiled programs on the disk. I had fixed the same flaw in DocMind before: it said that it was ready before it had done any work.

LIMIT

Three things make these numbers look better than they are.

- **The faults hit the worker with less to do.** When both are free the gateway takes the first one, and the faults are at the second, which gets about a third of the questions. 16 calls were lost with it, and the first worker answered all 16 questions.
- **Half of the answers are short.** 49% say that the documents do not contain the answer, which takes a second or two. Often that is wrong: for four of the six questions that get this reply, the passages in the prompt hold the answer. [DocMind's own tests](https://github.com/ananyat6979-commits/DocMind/blob/main/docs/EVALUATION.md) had shown this habit before. There a 7B model gave up on 29% of the questions that had an answer.
- **It is one machine again.** Both GPUs, the gateways, the database and the load generator share it.

## One hour of steady load

At 8 questions a second, half of what the workers can do, all 28,728 questions were answered. Half of them took 0.58 seconds or less, and 99% took 0.79 or less. From the fifth minute to the last, the memory of DocMind's API stayed at 2.3 GB and the gateway's went from 19 to 23 MB. PostgreSQL's grew from 114 to 224 MB and hardly at all after 45 minutes.

## How it was measured

- Each test ran the first version and then the current one on the same GitHub Actions runner, with 4 virtual cores and about 16.5 GB of memory. The load generator, both workers, the database and every service shared it. The runners had different processors: Intel Xeon 6973P-C, 6975P-C and Platinum 8573C, and AMD EPYC 7763, 9V45 and 9V74. Each result file names its own.
- "First version" is the gateway at commit `d559770` with DocMind at `4e5b526`, one gateway, and up to 64 unfinished calls per worker. "Now" is Stratum at `39cfed1` with DocMind at `60818dc`. The commit in the result files is that version plus the workflow that ran both.
- The update test came last. It ran at `75f1996` on other machines of the same kind. The gateway there can let a worker finish before a restart, and is otherwise the same.
- Both used the same test program and settings, and the same time limit per question: 30 seconds with workers of known speed and 170 with the model.
- The workers of known speed hold a slot for a fixed time and run no model. DocMind's real embedding model, database and quote checks did run.
- Questions arrived at random times whether or not earlier ones had finished, and waits count from the planned arrival.
- The difference between machines is large. At 16 questions a second the first version's p95 was 10 seconds on one and 21 on another, which is why both versions are compared on the same one.
- The GPU tests ran on Kaggle: two Tesla T4, 4 virtual cores of an Intel Xeon at 2.0 GHz and 33.7 GB of memory, with Ollama 0.40.25 and the 4-bit version of Qwen2.5 7B. [The notebook](../../system/two_gpus.ipynb) installs and runs everything. The faults ran at `0543b7c`, and the limit with new questions in a second session at `899177b`, where the test program can ask them. DocMind was the same.
- Restart times, disk waits, times to the first word and memory are in [log-lines.txt](../../system/results/log-lines.txt), and those of the GPU tests in [a file of their own](../../system/results/two-gpus/log-lines.txt). The hour of steady load ran the current version only.

## What this does not show

- **No lost machine.** Both gateways, both workers, DocMind's API and the database run on one computer. The API and the database have no second copy at all.
- **Little about networks.** Everything talks over one machine's loopback. I cut connections by hand on my development machine, but no test here drops or delays packets.
- **Nothing about cache-aware routing.** The cache signal was off, and the gateway used its fallback.
- **Nothing about answer quality.**

## Next

- Move an answer that comes far too slowly to the other worker.
- Find out why the larger model so often says that the documents do not contain the answer.
- Run it on a cloud, with two copies of the API behind a load balancer and a database with a standby.
