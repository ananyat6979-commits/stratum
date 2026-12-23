# ADR-014: Send a Lost Request to Another Worker, and Notice Workers That Stop or Slow Down

**Status**: Accepted
**Date**: 2026-12-22, extended 2026-12-23

## Context

With one of two workers stopped, about half of all new requests still went to it and failed with a 502, until ten failures in a row removed it. The gateway had already accepted those requests, and the other worker was idle enough to answer them.

A frozen worker was worse. It accepts connections and never replies, so nothing counted as a failure and requests waited until the client gave up.

Two more cases showed up once those were fixed. A worker's server can answer every probe while the model behind it hangs, and its requests then wait until the client gives up. And a worker that is ten times slower looked as good as any other until its queue was longer.

## Decision

- **One second try.** If a worker cannot be reached, answers with a server error or returns an unfinished generation, the request goes once to a worker it has not tried. Client errors such as an unknown model are returned as they are.
- **Probes.** The gateway asks every worker for its version every two seconds, with a two second timeout. Two silent probes in a row make a worker unavailable. Any reply counts as alive.
- **Stall limit.** The gateway reads each answer in parts while the worker writes it. A worker that has unfinished requests and sends no part of any answer for `STRATUM_STALL_SECONDS` becomes unavailable. Counting whole answers instead would mistake a long answer for a hung worker. A worker is silent while it reads a prompt, so the limit must exceed the longest time to a first token. It is off by default, because only the operator knows that time.
- **Return after a real token.** An unavailable worker comes back once it answers a probe and then generates one token with the model that was used last. One token does not show that it can read a long prompt, so a worker that stalled counts as slow until it completes an answer, for at most ten call times.
- **Release.** Requests that wait on a worker when it becomes unavailable are dropped there and take their second try.
- **Shortest expected wait first.** Until the scored strategy has cache data, a request goes to the worker with the lowest (unfinished requests + 1) × slowness. Slowness is the larger of two ratios: the worker's latest seconds per token against the fastest worker's, and its time without any answer against the usual length of a call. Below 1.5 it counts as 1, so that equal workers share the load. A measured speed expires after ten call times, so a worker that has recovered gets its share back.
- **Draining before a planned restart.** `stratum-gateway drain worker-0` stops new requests to a worker and returns once its unfinished ones are done, and `resume` ends that. Without it a restart cuts answers off. They take their second try, and are lost if the other worker is restarted before they are done, which happened to a long answer in a test. The gateway checks no tokens, so it accepts these commands only from its own machine. After a restart of the gateway itself every worker is in service again.
- **Refusals carry `Retry-After`.** Every reply with that header means the work was not started: a 429, a 503, and a 502 when no worker could be reached. When every worker is full, the suggested wait is the usual length of a call.

## Consequences

- A generation can run twice, once on each worker. That is safe here because a generation changes nothing outside the worker. It would not be safe for a request with side effects.
- Each try is a separate decision in the event log, so the log shows the failover.
- A frozen worker holds its requests for up to about eight seconds before they move, and a hung model for up to the stall limit and one probe. A slow worker keeps the requests it already has. [ADR-016](ADR-016-requests-wait-in-the-gateway.md) keeps the number of requests that this can happen to small.
- A slow worker is removed only if it is silent for longer than the stall limit. Otherwise it stays, and gets work only when the others would take longer.
- An answer may take any time while its parts arrive. The caller's own deadline ends it: when the caller leaves, the gateway drops the call and the worker stops working on it.
- There is no hedging: a slow request is never sent to a second worker while the first still works on it.
- The gateway passes an answer on only once it is complete, and refuses a request for a streamed reply. If it passed the parts on, a second try would only be safe before the first of them.
