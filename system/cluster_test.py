"""Load and failure tests for the system on several machines, as seen from outside.

aws/faults.py and kubernetes/faults.py say how to break each part, and call main().
bench.py sends the questions and counts the replies, exactly as it does on one machine.
First the load is raised until questions are refused. Then parts are broken, at a load
that one worker can carry alone.

The gateways cannot be reached from outside, so nothing here is about the time they take.
"""

from __future__ import annotations

import argparse
import asyncio
import json
from collections.abc import Awaitable, Callable
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

import bench

bench.GATEWAYS = ()

Action = Callable[[], Awaitable[None]]


async def nothing() -> None:
    """For a fault that is repaired without anybody's help."""


@dataclass(frozen=True)
class Fault:
    cause: Action
    end: Action = nothing
    watched_seconds: float = 120.0


async def run(*command: str) -> str:
    process = await asyncio.create_subprocess_exec(
        *command, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE
    )
    out, error = await process.communicate()
    if process.returncode:
        raise SystemExit(f"{' '.join(command[:6])} failed:\n{error.decode()[-2000:]}")
    return out.decode().strip()


def trouble_seconds(rows: list[bench.Row]) -> float:
    """From the first question that got no answer to the last one, by when they were asked."""
    bad = [row.at for row in rows if row.kind != "answered"]
    return round(max(bad) - min(bad), 1) if bad else 0.0


async def test(
    faults: dict[str, Fault],
    everything_runs: Action,
    rates: list[float],
    step_seconds: float,
    seed: int,
) -> dict[str, Any]:
    ramp = await bench.ramp(rates, step_seconds)
    capacity = ramp["highest_rate_held"]
    if capacity is None:
        raise SystemExit("the lowest rate was already too much")
    rate = round(0.7 * capacity / 2, 3)
    results, questions = [], {}
    for name, fault in faults.items():
        await everything_runs()
        started = datetime.now(timezone.utc).isoformat(timespec="seconds")
        phases = (20.0, fault.watched_seconds, 60.0)
        report, rows = await bench.run_fault(name, fault.cause, fault.end, rate, phases, 0, seed)
        results.append({"started_at": started, **report, "trouble_seconds": trouble_seconds(rows)})
        questions[name] = [[round(row.at, 2), round(row.latency, 2), row.kind] for row in rows]
        print(json.dumps(results[-1]), flush=True)
    return {"ramp": ramp, "faults": results, "questions": questions}


def table(result: dict[str, Any]) -> None:
    print("| Load | Asked | Answered | Refused | Failed | Half within | 95% within |")
    print("| --- | --- | --- | --- | --- | --- | --- |")
    for step in result["ramp"]["steps"]:
        times = step["answer_seconds"]
        print(
            f"| {step['rate_per_second']:g}/s | {step['offered']} | {step['answered']} "
            f"| {step['refused']} | {step['failed']} "
            f"| {bench.seconds(times['p50'])} | {bench.seconds(times['p95'])} |"
        )
    print("\n| Fault | Load | Asked | Answered | Refused | Failed | 95% within | Trouble lasted |")
    print("| --- | --- | --- | --- | --- | --- | --- | --- |")
    for fault in result["faults"]:
        during = fault["during"]
        print(
            f"| {fault['fault']} | {fault['rate_per_second']:g}/s | {during['offered']} "
            f"| {during['answered']} | {during['refused']} | {during['failed']} "
            f"| {bench.seconds(during['answer_seconds']['p95'])} | {fault['trouble_seconds']} s |"
        )


def main(faults: dict[str, Fault], everything_runs: Action, setup: dict[str, Any]) -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--rates", type=float, nargs="+", required=True)
    parser.add_argument("--step-seconds", type=float, required=True)
    parser.add_argument("--only", nargs="*", choices=faults, default=list(faults))
    parser.add_argument("--seed", type=int, default=7, help="decides when questions arrive")
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    chosen = {name: faults[name] for name in args.only}
    result = asyncio.run(test(chosen, everything_runs, args.rates, args.step_seconds, args.seed))
    measured_at = datetime.now(timezone.utc).isoformat(timespec="seconds")
    environment = {"measured_at": measured_at, "setup": setup}
    args.out.write_text(json.dumps({"environment": environment, **result}) + "\n")
    table(result)
