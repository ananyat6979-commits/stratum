# Breaking DocMind on Stratum, one part at a time

**Dates**: 2026-12-22 and 2026-12-23. **System**: [DocMind on Stratum](../../system/README.md). **Raw results**: [system/results](../../system/results).

I connected DocMind to Stratum, wrote down what the system should achieve, and then broke one part at a time under steady load. With one worker down, the first version answered 85% of the questions, and with the gateway down 23%. The current version answers all of them in the same tests on the same machines. While the database or both workers are gone nobody gets an answer, and 95% of people are told so within 0.12 seconds.

These are planned tests on one machine. No real users were involved.

## Results

The targets were fixed before the first measurement and have not changed. The tables compare the first version of the joined system with the current one. Workers of known speed stand in for the model servers here. [Results with a real language model](#with-a-real-language-model) are further down.

| Target | First version | Now |
| --- | --- | --- |
| 99% of accepted questions answered at normal load | 1,978 of 1,978 | 2,013 of 2,013 |
| The same with one worker down | 2,548 of 2,993, which is 85% | 2,979 of 2,979 |
| 95% of refusals within 1 second | nothing was refused, questions waited and failed | 0.12 s or less |
| Gateway adds under 25 ms for 95% of requests | met here, missed in some tests with a real model | met here, missed in some tests with a real model |
| Recovery within 30 seconds of a fault ending | 11.8 s or less | 1.2 s or less |

Each fault lasted 45 seconds, at 5.6 questions a second, which one worker can carry alone. Overload offered 48 a second for 30 seconds, three times what both workers can answer. Every test ran on three machines, with different arrival times on each. Questions are added up over the three runs, and times are from the worst run.

| Fault | Answered before | Answered now | Refused now | Failed now | p95 before | p95 now |
| --- | --- | --- | --- | --- | --- | --- |
| Worker stopped | 719 of 749 | 746 of 746 | 0 | 0 | 1.26 s | 1.22 s |
| Worker frozen | 597 of 748 | 744 of 744 | 0 | 0 | 28 s | 1.47 s |
| Worker ten times slower | 651 of 748 | 745 of 745 | 0 | 0 | 26 s | 1.46 s |
| Model hung behind a live server | 581 of 748 | 744 of 744 | 0 | 0 | 24 s | 1.46 s |
| Gateway stopped | 5 of 749 | 746 of 746 | 0 | 0 | 0.69 s | 0.64 s |
| Gateway frozen | 335 of 748 | 745 of 745 | 0 | 0 | 30 s | 1.22 s |
| One of the API's two processes killed | 748 of 748 | 744 of 745 | 0 | 1 | 1.63 s | 0.69 s |
| Telemetry away | 748 of 748 | 746 of 746 | 0 | 0 | 0.93 s | 0.63 s |
| Both workers stopped | 5 of 748 | 2 of 745 | 743 | 0 | | |
| Database away | 1 of 748 | 2 of 745 | 743 | 0 | | |
| Database frozen | 141 of 748 | 1 of 744 | 743 | 0 | | |
| Overload | 98 of 4,363 | 1,496 of 4,363 | 2,867 | 0 | 30 s | 2.22 s |

A refused question gets an immediate 503 that says when to try again. It is still a question without an answer. The one failure is a question whose connection broke when the API process handling it was killed.

## What broke in the first round

**A stopped worker kept receiving questions.** The gateway tried one worker, and returned an error if that failed. It now tries one other worker. [Decision record](../adr/ADR-014-failover-and-worker-probes.md)

**A frozen worker looked healthy.** It accepted connections and never replied, so there was no error to count, and calls waited on it until DocMind gave up. The gateway now asks each worker for a sign of life every two seconds. After two silent probes it moves the questions elsewhere. Noticing takes a few seconds, so in one run the slowest 1% still took 6.3 seconds.

**A slow worker got the same share as a fast one.** The gateway alternated between them. It now compares how fast each worker's latest answer was and how much it still has to do. In the three tests the slow worker completed 5 calls and the other one 731.

**Overload wasted almost all the work.** Every question was accepted and queued. By the time a worker finished one, DocMind had usually stopped waiting: the workers completed 1,519 calls, and 98 questions were answered. The number of questions that may wait is now limited, in the gateway and in DocMind.

**DocMind opened a new database connection for every step.** A profile showed DocMind and PostgreSQL spending most of their processor time on opening connections. DocMind now keeps and reuses them. In a 30 second overload test on my development machine, answers rose from 333 to 513.

## What a second look found

After that round every test passed. So I reviewed the design again and asked what the tests had not covered.

**The check could not fail.** GitHub started the system on each pull request, stopped a worker, printed a table and passed, whatever was in the table. It now breaks four parts and fails if a target is missed.

**A model can hang behind a healthy server.** The server answers every probe, so the worker stayed in service and its questions waited until they timed out. The gateway now also removes a worker that has unfinished work and sends nothing for a set time. The worker returns once it has generated a token.

**There was one gateway.** When it stopped, every question failed. DocMind now knows two, uses the first that answers, and asks a lost question again at the next. [Decision record](../adr/ADR-015-two-gateways-chosen-by-the-client.md)

**A frozen database held everyone.** Each question waited for the database until a time limit ended it, and in the three runs 95% of the errors took up to 10, 12 and 16 seconds. DocMind now checks PostgreSQL twice a second, refuses new questions while it is silent, and releases the ones that wait.

**A vanished client could block everyone.** Each request takes a short lock in PostgreSQL for its quota. When I cut the network while DocMind held that lock, PostgreSQL kept waiting for a client that was gone, for up to two hours by default, and refused every other request meanwhile. PostgreSQL now drops such a client after about ten seconds.

**The first question after a restart was slow.** DocMind said it was ready within 2 seconds, and the first question then took 6 to 11 seconds, because its models were loaded only when somebody asked. It now loads them first. It is ready after 9 to 15 seconds, and the first question takes under a second.

**Every question paid for the same setup.** DocMind loaded the TLS certificates again for each question, which took about 30 ms. It now does that once per process.

**A full disk stopped the gateway for good.** After one failed write the log's storage engine refuses all later ones until it is reopened, so the gateway answered every question with an error until someone restarted it. It now stops by itself and is started again. The log can also be limited in size, because nothing ever removed old entries.

## What the real model found after that

With workers of known speed, every test now met every target. With the real model and a hung worker, [two of 17 questions still failed](../../system/results/second-round/model-faults-worker-hung.json). Two flaws in my own fix explain it, and testing the repair showed a third.

**A long answer looked like a hung worker.** The gateway counted whole answers, and removed a worker that finished none for 60 seconds. With both workers busy, a healthy one can take that long. The gateway now reads each answer in parts while the worker writes it, and removes a worker only when it sends nothing at all.

**Questions queued at the worker that hung.** They waited there until it was removed, and then queued again behind the other worker's. A worker now gets only what it can start at once. The rest wait in one line in the gateway, oldest first. [Decision record](../adr/ADR-016-requests-wait-in-the-gateway.md)

**A worker that had stalled got the next question at once.** Generating one token is enough to come back, and a very slow worker can do that. It now counts as slow until it has completed an answer, or for the time of ten answers. Until then it gets a question only when the gateway expects a longer wait at the other worker.

I also gave a question 170 seconds instead of 110. That is long enough to notice a hung worker and still get the answer from the other one.

## The limit

Two workers with four slots each, at half a second per answer, can produce 16 answers a second. Each rate ran for 40 seconds on each of the three machines.

| Rate | First version: answered, p95 | Now: answered, p95 |
| --- | --- | --- |
| 4/s | 522 of 522, 0.81 s | 522 of 522, 0.64 s |
| 8/s | 927 of 927, 1.38 s | 927 of 927, 0.71 s |
| 12/s | 1,458 of 1,458, 11.9 s | 1,458 of 1,458, 0.83 s |
| 14/s | 1,536 of 1,536, 15.5 s | 1,536 of 1,536, 0.84 s |
| 16/s | 1,848 of 1,974, 29.4 s | 1,865 of 1,974, 1.94 s, 109 refused |
| 20/s | 1,375 of 1,610, 29.7 s, two machines | not run, the ramp stops below 99% |

The current version starts refusing at the workers' limit. The first one let people wait longer and longer. That is a trade I chose: a short burst above the limit now sees refusals where it used to see long waits.

## With a real language model

The same tests ran with Qwen2.5 0.5B on two Ollama servers with two cores each. An answer takes 5 to 40 seconds this way, depending on the machine and on whether the same question came before. Each fault lasted seven minutes with a question every 48 seconds on average, and overload lasted two minutes, so the counts are small and only the large differences mean anything. Both versions had 170 seconds per question.

| Fault | Answered before | Answered now | Refused now | Failed now | p95 before | p95 now |
| --- | --- | --- | --- | --- | --- | --- |
| Worker stopped | 17 of 34 | 29 of 34 | 5 | 0 | 61 s | 102 s |
| Worker frozen | 17 of 33 | 29 of 32 | 3 | 0 | 89 s | 71 s |
| Worker with a tenth of the processor time | 20 of 33 | 34 of 34 | 0 | 0 | 109 s | 158 s |
| Model process frozen | 31 of 32 | 34 of 34 | 0 | 0 | 64 s | 109 s |
| Gateway stopped | 0 of 33 | 32 of 32 | 0 | 0 | | 51 s |
| Gateway frozen | 7 of 33 | 31 of 31 | 0 | 0 | 166 s | 29 s |
| Overload | 62 of 78 | 43 of 78 | 35 | 0 | 120 s | 79 s |

Every question that was accepted got its answer. The first version lost 122 of 276. Five things in this table need an explanation.

- **Some answers take longer now.** A failed question has no answer time, so the first version's times leave out the ones it lost. Now those are answered late. The longest took 158 seconds on the slow worker, because an answer that has started stays with its worker as long as words arrive.
- **Under overload the first version answered more.** The test lasts two minutes, and without a limit the rest of the queue was worked off afterwards. The price was 16 people who got an error after two minutes. The current version refused 35 questions at once.
- **Questions were refused with one worker down.** The line holds two questions per worker in service. It is that short on purpose: if a worker is lost when both are busy and four wait, the other one has six answers to give, at about 25 seconds each, and people wait 170 seconds at most.
- **The slow worker cost some questions 50 seconds more.** Five times it said nothing for that long and was taken out of service, and the other worker answered the question. After the first time it counts as slow, and gets a question only when the gateway expects a longer wait at the other worker.
- **The frozen model process says little about the gateway.** Ollama repairs this by itself. In a separate check it noticed the frozen process when the next question came, started a new one, and answered after 21 seconds. The test with workers of known speed is the one that shows a lasting hang.

**One target was missed here.** The gateway should add under 25 ms for 95% of requests. In four of the 21 tests it did so for 80% to 92%, which is one or two slow questions each time. All of that time went into one step, in which the gateway chooses a worker and writes its choice to disk before it sends the question on. On those four machines a small program that wrote 4 KB once a second also waited more than 25 ms for 3% to 10% of its writes. The first version missed the target for the same reason.

On one machine I also raised the rate step by step, five minutes each. Both versions answered all 32 questions at 0.02, 0.04 and 0.06 a second. At 0.08 the first one answered 26 of 26, and the current one 24 with 2 refused. This machine had one of the slow disks, and both versions missed the 25 ms target in most steps.

Two things had to change before a real model worked at all. My first run used a 30 second limit, and one answer of ten arrived in time. Then I found that each model server started four threads while sharing four cores with the other. In a trial with two cores and four threads each, none of seven questions finished within 110 seconds. With two threads each, all four trial questions finished in under 30 seconds.

## One hour of steady load

At 8 questions a second, half of what the workers can do, all 28,728 questions were answered. Half of them took 0.55 seconds or less, and 99% took 0.73 or less. From the fifth minute to the last, the memory of DocMind's API stayed at 2.3 GB and the gateway's went from 10 to 15 MB. PostgreSQL's grew from 108 to 226 MB and stopped growing after 45 minutes.

## How it was measured

- Each test ran the first version and then the current one on the same GitHub Actions runner, with 4 virtual cores and about 16.5 GB of memory. The load generator, both workers, the database and every service shared it. The runners had different processors: Intel Xeon 6975P-C and Platinum 8573C, and AMD EPYC 7763, 9V45 and 9V74. Each result file names its own.
- "First version" is the gateway at commit `2c63902` with DocMind at `4e5b526`, one gateway, and up to 64 unfinished calls per worker. "Now" is Stratum at `50262ee` with DocMind at `60818dc`. The commit in the result files is that version plus the workflow that ran both.
- Both used the same test program and settings, and the same time limit per question: 30 seconds with workers of known speed and 170 with the model.
- The workers of known speed hold a slot for a fixed time and run no model. DocMind's real embedding model, database and quote checks did run.
- Questions arrived at random times whether or not earlier ones had finished, and waits count from the planned arrival.
- The difference between machines is large. At 12 questions a second the first version's p95 was 0.9 seconds on one and 11.9 on another, which is why both versions are compared on the same one.
- Restart times, disk waits, times to the first word and memory are in [log-lines.txt](../../system/results/log-lines.txt). The hour of steady load ran the current version only.
- In the result files of the first version I corrected one setting. The test program had recorded the current limit of calls per worker, and the gateway ran with 64.

## What this does not show

- **No lost machine.** Both gateways, both workers, DocMind's API and the database run on one computer. The API and the database have no second copy at all.
- **Little about networks.** Everything talks over one machine's loopback. I cut connections by hand on my development machine, but no test here drops or delays packets.
- **Nothing about cache-aware routing.** The cache signal was off, and the gateway used its fallback.
- **Nothing about answer quality.**

## Next

- Run it with a larger model on two GPUs.
- Let the gateway write its choice to disk while the model already works. That would meet the 25 ms target on slow disks, but a crash could then lose the record of a question that was sent.
- Run it on a cloud, with two copies of the API behind a load balancer and a database with a standby.
