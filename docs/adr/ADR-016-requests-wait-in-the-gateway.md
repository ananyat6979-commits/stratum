# ADR-016: Requests Wait in the Gateway, Not at a Worker

**Status**: Accepted
**Date**: 2026-12-23

## Context

A worker runs a fixed number of requests at once. The gateway used to send it more than that, up to a limit, and the rest queued at the worker. Each of them was tied to that worker from the start. When the worker hung, they all waited until it was taken out of service, and then queued again behind the requests of the other one. With a language model on a CPU, where one answer takes half a minute, that was longer than people are allowed to wait.

## Decision

- **A worker gets only what it can start at once**, `STRATUM_MAX_IN_FLIGHT`. Everything else waits in one line in the gateway, and gets its worker when one is free. A worker that fails then takes only the requests it was working on.
- **The oldest goes first.** A request that has lost its worker keeps its age, so it is next, and it is never refused, because it was accepted long ago.
- **The line is short.** At most `STRATUM_MAX_WAITING` requests wait per worker in service. The gateway refuses the next one with a 429 and a time to retry.
- **A slow worker is left alone while a busy one would answer sooner**, even after everyone in line. Speeds come from the workers' own reports, see [ADR-014](ADR-014-failover-and-worker-probes.md).
- Unless `STRATUM_MAX_WAITING` is set, nothing waits and a request that finds every worker busy is refused, as before.

## Alternatives

- **Queues at the workers.** Nobody has to know how many requests a worker runs at once. But a failure takes the whole queue with it, and a request cannot change its mind when a better worker becomes free.
- **A message broker.** The line would survive the loss of a gateway. A person is waiting for each of these answers, and DocMind asks again at the other gateway within seconds, so there is little to save.

## Consequences

- The operator has to set how many requests a worker runs at once. A lower number leaves it partly idle, and a higher one brings back the queue at the worker.
- Between two answers a worker is idle for one decision and one network call, a few milliseconds.
- Every service class waits in the same line. The classes differ only in how many requests a second the gateway admits.
- The time in line counts as waiting for a worker and not as time that the gateway adds. `stratum_requests_waiting` shows how long the line is.
- A short line refuses requests that a longer one could still have answered after a short burst. In two minutes of overload with a language model, the version without a limit answered 62 of 78 questions and this one 43. In a second measurement it was 41 against 39. The limit there is set so that one worker can answer everything that was accepted if the other is lost.
- While the oldest request waits for the only worker that it has not tried, nobody passes it. The other worker can then be idle for up to one answer.
- With cache-based scoring, a request goes to a free worker even if a busy one has more of its prompt cached.
