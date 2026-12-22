# ADR-014: Send a Lost Request to Another Worker, and Probe Every Worker

**Status**: Accepted
**Date**: 2026-12-22

## Context

With one of two workers stopped, about half of all new requests still went to it and failed with a 502, until ten failures in a row removed it. The gateway had already accepted those requests, and the other worker was idle enough to answer them.

A frozen worker was worse. It accepts connections and never replies, so nothing counted as a failure and requests waited until the client gave up.

## Decision

- **One second try.** If a worker cannot be reached, answers with a server error or returns an unfinished generation, the request goes once to a worker it has not tried. Client errors such as an unknown model are returned as they are.
- **Probes.** The gateway asks every worker for its version every two seconds, with a two second timeout. Two silent probes in a row make a worker unavailable. Any reply counts as alive, and only a successful one brings an unavailable worker back.
- **Release.** Requests that wait on a worker when it becomes unavailable are dropped there and take their second try.
- **Refusals carry `Retry-After`.** A 429 or 503 from the gateway means the work was not started, and says when to ask again.
- **Fewest unfinished requests first.** Until the scored strategy has cache data, requests go to the worker with the fewest unfinished calls. Before, they alternated regardless of how busy each worker was.

## Consequences

- A generation can run twice, once on each worker. That is safe here because a generation changes nothing outside the worker. It would not be safe for a request with side effects.
- Each try is a separate decision in the event log, so the log shows the failover.
- A frozen worker holds its requests for up to about eight seconds before they move.
- A probe shows that a worker's HTTP server answers. It does not show that the model generates at a normal speed, so a slow worker stays in service.
- There is no hedging: a slow request is never sent to a second worker while the first still works on it.
- Streaming replies are not supported by the gateway. Once they are, a second try is only safe before the first token has been sent.
