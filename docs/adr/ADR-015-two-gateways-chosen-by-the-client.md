# ADR-015: Two Gateways, Chosen by the Client

**Status**: Accepted
**Date**: 2026-12-23

## Context

Workers had a spare, but the gateway in front of them did not. When it stopped, every question failed. It can also stop working without stopping: after one failed write, for example on a full disk, the event log's storage engine refuses every later write until the file is reopened, and a gateway that cannot log a choice must not dispatch it.

## Decision

- **Two gateways with the same workers.** Each has its own event log, because only one process can open a log file.
- **The client chooses.** DocMind has an ordered list of gateways and uses the first one that answers. It checks each one every second. When a gateway stops answering, the questions waiting on it are asked again at the next.
- **One at a time.** A gateway counts only its own unfinished requests. With two active at once, neither would see the other's load, and together they could exceed a worker's limit.
- **A gateway that cannot log stops itself.** It finishes the requests in progress and exits with an error, so that its supervisor starts it again with a reopened log. The client uses the other gateway in the meantime.
- **The log can be limited.** With `STRATUM_EVENT_LOG_MAX_EVENTS` a gateway keeps only its latest events, at about 540 bytes each, so that its own log cannot fill the disk. A replay can then only start at the oldest event that is left.

## Alternatives

- **A load balancer in front.** One more part to run, and it would need a second copy of its own.
- **Load shared between gateways**, in Redis or by consensus. That is needed once one gateway cannot carry the traffic, which is far from the case here: the workers are the limit.
- **Serving without the log.** The log would then miss the choices made during a failure, which are the ones most worth replaying.

## Consequences

- Work that a lost gateway had in progress is lost, and the question starts again. For a moment both workers may answer the same one.
- After a switch the decisions are spread over two logs. Each event carries its gateway's `STRATUM_NODE_ID`.
- The second gateway probes the workers itself, but it learns that one is slow or hung only once it has traffic.
- Every client has to know the list. DocMind is the only client here.
- In `system/` both gateways run on one machine, so this covers a lost process and not a lost machine. DocMind's API and the database still have no second copy.
