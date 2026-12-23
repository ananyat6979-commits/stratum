# ADR-017: Answers Wait for the Log, Questions Do Not

**Status**: Accepted
**Date**: 2026-12-23

## Context

The gateway used to write its choice of a worker to disk before it sent the question on, and it wrote one choice at a time. On some of GitHub's machines 5% to 13% of the writes take longer than 25 ms, which is all the time that the gateway may add to a question. There it missed that target, although nothing worked on the question during the write.

## Decision

- **A choice first gets its place in the log, in memory.** Choosing and numbering happen under one lock, so the log keeps the order in which the choices were made.
- **The question leaves while the choice is written.** The write is normally done long before the answer.
- **The answer waits until the choice is on disk.** Whoever has an answer can find its choice in the log, even after a power cut.
- **One write takes along every choice that waits.** Questions that arrive during a slow write share the next one. A choice on disk therefore means that all earlier ones are there too, and what a crash leaves behind can be replayed from the start.
- **A failed write still stops the gateway**, see [ADR-015](ADR-015-two-gateways-chosen-by-the-client.md). The question is refused at once, without waiting for the worker.

## Alternatives

- **Write later, and answer without waiting.** This is simpler still, but a power cut could then lose the choice behind an answer that somebody already has.
- **A log on a faster disk.** The gateway would still wait for every write before the work starts, and each installation would need such a disk.

## Consequences

- After a crash the log can lack the latest choices, for questions that were sent to a worker and never answered. It used to have them.
- When the disk is slower than the worker, the answer waits for the rest of the write, and that time counts as added by the gateway. `stratum_decision_seconds` shows how long it takes until a choice is on disk.
- A question counts as unfinished work of its worker until its choice is on disk, so a slow disk cannot pile up more than the limit for each worker.
- A disk that hangs for good is not noticed, because the gateway's health check does not write anything. Questions then wait until the client gives up. After `STRATUM_STALL_SECONDS` the workers are taken out of service too, although the disk is to blame.
