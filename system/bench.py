# /// script
# requires-python = ">=3.11"
# dependencies = ["httpx==0.28.1"]
# ///
"""Load and failure tests for the running system. Start it first, then:

    uv run system/bench.py ramp   --mode stand-in --out ramp.json
    uv run system/bench.py faults --mode stand-in --out faults.json
    uv run system/bench.py table  ramp.json faults.json

Questions arrive at random times around a fixed average rate, whether or not
earlier ones have finished. Every time is measured from the scheduled arrival,
so a stalled system cannot hide its delays by slowing the test down.

Each question ends in one of three ways:
- answered: DocMind returned a draft
- refused:  a 429 or 503 that says when to retry
- failed:   anything else, including a 503 without a retry time
"""

from __future__ import annotations

import argparse
import asyncio
import json
import os
import platform
import random
import re
import subprocess
import time
from collections import Counter
from collections.abc import Awaitable, Callable
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

import httpx

HERE = Path(__file__).resolve().parent
API = "http://127.0.0.1:8000"
GATEWAY = "http://127.0.0.1:8080"
WORKER_1 = "http://127.0.0.1:9001"
HEADERS = {"X-API-Key": "local-demo-key"}
CLIENT_TIMEOUT_SECONDS = 150.0  # longer than any query deadline used here
SETTLE_TIMEOUT_SECONDS = 180.0

# Service targets, fixed before the first measurement.
MIN_ANSWERED = 0.99
MAX_REFUSAL_SECONDS = 1.0
MAX_OVERHEAD_SECONDS = 0.025  # also a bucket edge in the gateway's histogram
MIN_WITHIN_OVERHEAD = 0.95
MAX_RECOVERY_SECONDS = 30.0

# Every question is about a document that load_library.py loads.
QUESTIONS = (
    "Why was redb chosen over LMDB for the event log?",
    "What does the gateway sign to make a replay key?",
    "Why is protox used instead of protobuf-src?",
    "How does the registry refresh a stale worker?",
    "What happens when scraping a worker fails?",
    "How are prompt prefixes matched in blocks?",
    "Why is the cache hit probability computed locally?",
    "What is the prediction horizon for memory pressure?",
    "Why are the internal and wire service classes separate types?",
    "Which components are deferred and out of scope?",
    "How much memory did streaming the event log save?",
    "How is the gateway set up for development?",
)


@dataclass(frozen=True)
class Row:
    at: float
    latency: float
    status: str
    kind: str


@dataclass(frozen=True)
class Event:
    at: float
    name: str
    action: Callable[[], Awaitable[None]]


async def ask(client: httpx.AsyncClient, question: str, at: float, start: float) -> Row:
    await asyncio.sleep(max(0.0, start + at - time.monotonic()))
    try:
        response = await client.post(f"{API}/query", json={"question": question})
        status = str(response.status_code)
        if response.status_code == 200:
            kind = "answered"
        elif response.status_code in (429, 503) and "retry-after" in response.headers:
            kind = "refused"
        else:
            kind = "failed"
    except httpx.HTTPError as error:
        status, kind = type(error).__name__, "failed"
    return Row(at, time.monotonic() - start - at, status, kind)


async def run_load(
    rate: float, seconds: float, seed: int, events: tuple[Event, ...] = ()
) -> tuple[list[Row], dict[str, float]]:
    """Send questions, and run each event at its time. Returns when events finished."""
    rng = random.Random(seed)
    arrivals: list[float] = []
    at = rng.expovariate(rate)
    while at < seconds:
        arrivals.append(at)
        at += rng.expovariate(rate)
    finished: dict[str, float] = {}
    limits = httpx.Limits(max_connections=None, max_keepalive_connections=100)
    async with httpx.AsyncClient(
        headers=HEADERS, timeout=CLIENT_TIMEOUT_SECONDS, limits=limits, trust_env=False
    ) as client:
        start = time.monotonic()

        async def run_event(event: Event) -> None:
            await asyncio.sleep(event.at)
            await event.action()
            finished[event.name] = time.monotonic() - start

        *rows, _ = await asyncio.gather(
            *(ask(client, rng.choice(QUESTIONS), at, start) for at in arrivals),
            asyncio.gather(*(run_event(event) for event in events)),
        )
    return rows, finished


def percentile(values: list[float], share: float) -> float | None:
    """Nearest rank, so the result is always a time that was really measured."""
    if not values:
        return None
    ordered = sorted(values)
    rank = max(1, -(-len(ordered) * share // 1))
    return round(ordered[int(rank) - 1], 3)


def summarize(rows: list[Row]) -> dict[str, Any]:
    kinds = Counter(row.kind for row in rows)
    accepted = kinds["answered"] + kinds["failed"]
    answered = [row.latency for row in rows if row.kind == "answered"]
    refused = [row.latency for row in rows if row.kind == "refused"]
    failed = [row.latency for row in rows if row.kind == "failed"]
    return {
        "offered": len(rows),
        "answered": kinds["answered"],
        "refused": kinds["refused"],
        "failed": kinds["failed"],
        "answered_share_of_accepted": round(kinds["answered"] / accepted, 4) if accepted else None,
        "answer_seconds": {f"p{p}": percentile(answered, p / 100) for p in (50, 95, 99)},
        "refusal_seconds_p95": percentile(refused, 0.95),
        "failure_seconds_p95": percentile(failed, 0.95),
        "statuses": dict(sorted(Counter(row.status for row in rows).items())),
    }


def scrape() -> dict[str, float]:
    text = httpx.get(f"{GATEWAY}/metrics", timeout=10, trust_env=False).text
    samples = (line.rsplit(" ", 1) for line in text.splitlines() if not line.startswith("#"))
    return {name: float(value) for name, value in samples}


def gateway_report(before: dict[str, float], after: dict[str, float]) -> dict[str, Any]:
    """What the gateway counted between two scrapes."""

    def total(pattern: str) -> dict[str, float]:
        grown = ((name, after[name] - before.get(name, 0.0)) for name in after)
        return {name: value for name, value in grown if value and re.search(pattern, name)}

    replies = 'overhead_seconds_{}{{.*status="200"'
    counted = sum(total(replies.format("count")).values())
    within = sum(
        value
        for name, value in total(replies.format("bucket")).items()
        if f'le="{MAX_OVERHEAD_SECONDS}"' in name
    )
    dispatches = {
        re.sub(r'.*outcome="(\w+)",worker="([\w-]+)".*', r"\2 \1", name): int(value)
        for name, value in total(r"^stratum_worker_dispatches_total").items()
    }
    return {
        "within_25_ms": round(within / counted, 4) if counted else None,
        "worker_calls": dict(sorted(dispatches.items())),
    }


async def settle() -> None:
    """Wait until no worker call is left over from the last test."""
    deadline = time.monotonic() + SETTLE_TIMEOUT_SECONDS
    while time.monotonic() < deadline:
        busy = [v for k, v in scrape().items() if k.startswith("stratum_worker_in_flight")]
        routable = [v for k, v in scrape().items() if k.startswith("stratum_worker_routable")]
        if not any(busy) and all(routable):
            return
        await asyncio.sleep(1)
    raise SystemExit(f"the system did not settle within {SETTLE_TIMEOUT_SECONDS:.0f} s")


async def ramp(rates: list[float], seconds: float) -> dict[str, Any]:
    """Raise the rate until fewer than 99% of all questions are answered."""
    await run_load(rates[0], 5, seed=0)  # warm up, not measured
    steps = []
    for number, rate in enumerate(rates, start=1):
        await settle()
        before = scrape()
        rows, _ = await run_load(rate, seconds, seed=number)
        step = {"rate_per_second": rate, **summarize(rows)}
        step["gateway"] = gateway_report(before, scrape())
        steps.append(step)
        print(json.dumps(step), flush=True)
        if step["answered"] < MIN_ANSWERED * step["offered"]:
            break
    held = [
        step["rate_per_second"]
        for step in steps
        if step["answered"] >= MIN_ANSWERED * step["offered"]
    ]
    return {
        "seconds_per_step": seconds,
        "highest_rate_held": max(held, default=None),
        "limit_reached": len(held) < len(steps),
        "steps": steps,
    }


class Faults:
    """Each fault has a way to cause it and a way to end it."""

    def __init__(self, compose: list[str], mode: str) -> None:
        self.compose = compose
        self.mode = mode

    async def docker(self, *arguments: str) -> None:
        process = await asyncio.create_subprocess_exec(
            *arguments, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.STDOUT
        )
        output, _ = await process.communicate()
        if process.returncode:
            raise SystemExit(f"{' '.join(arguments)} failed:\n{output.decode()}")

    def service(self, *arguments: str) -> Callable[[], Awaitable[None]]:
        return lambda: self.docker(*self.compose, *arguments)

    def speed(self, seconds: float) -> Callable[[], Awaitable[None]]:
        async def change() -> None:
            async with httpx.AsyncClient(trust_env=False) as client:
                reply = await client.post(f"{WORKER_1}/control", json={"seconds": seconds})
                reply.raise_for_status()

        return change

    def cpus(self, count: float) -> Callable[[], Awaitable[None]]:
        async def change() -> None:
            shown = subprocess.check_output([*self.compose, "ps", "-q", "worker-1"], text=True)
            await self.docker("docker", "update", "--cpus", str(count), shown.strip())

        return change

    def all(self, usual_seconds: float) -> dict[str, tuple[Any, Any]]:
        slow = (
            (self.speed(usual_seconds * 10), self.speed(usual_seconds))
            if self.mode == "stand-in"
            else (self.cpus(0.2), self.cpus(os.cpu_count() or 1))
        )
        return {
            "worker_stopped": (
                self.service("kill", "worker-1"),
                self.service("start", "worker-1"),
            ),
            "worker_frozen": (
                self.service("pause", "worker-1"),
                self.service("unpause", "worker-1"),
            ),
            "worker_slow": slow,
            "database_away": (
                self.service("kill", "postgres"),
                self.service("start", "postgres"),
            ),
        }


async def run_fault(
    name: str, cause: Any, end: Any, rate: float, phase_seconds: tuple[float, float, float]
) -> dict[str, Any]:
    before_s, during_s, after_s = phase_seconds
    await settle()
    start_metrics = scrape()
    during_metrics: dict[str, dict[str, float]] = {}

    async def begin() -> None:
        during_metrics["start"] = scrape()
        await cause()

    async def finish() -> None:
        during_metrics["end"] = scrape()
        await end()

    events = (Event(before_s, "caused", begin), Event(before_s + during_s, "ended", finish))
    rows, times = await run_load(rate, sum(phase_seconds), seed=7, events=events)
    ended = times["ended"]
    phases = {
        "before": [row for row in rows if row.at < before_s],
        "during": [row for row in rows if before_s <= row.at < before_s + during_s],
        "after": [row for row in rows if row.at >= before_s + during_s],
    }
    late = [row.at + row.latency for row in phases["after"] if row.kind != "answered"]
    # Measured from the moment the fault ended to the last bad reply after it.
    recovery = round(max(0.0, max(late, default=ended) - ended), 1)
    last_good = bool(phases["after"]) and phases["after"][-1].kind == "answered"
    return {
        "fault": name,
        "rate_per_second": rate,
        "phase_seconds": list(phase_seconds),
        "recovery_seconds": recovery if last_good else None,
        **{phase: summarize(found) for phase, found in phases.items()},
        "gateway_during": gateway_report(during_metrics["start"], during_metrics["end"]),
        "gateway_whole_test": gateway_report(start_metrics, scrape()),
    }


async def run_overload(rate: float, seconds: float) -> dict[str, Any]:
    """Offer far more than the workers can do, then check normal service returns."""
    await settle()
    before = scrape()
    rows, _ = await run_load(rate, seconds, seed=8)
    report = {"fault": "overload", "rate_per_second": rate, "during": summarize(rows)}
    report["gateway_during"] = gateway_report(before, scrape())
    await settle()
    rows, _ = await run_load(1, 10, seed=9)
    return {**report, "after": summarize(rows)}


async def faults(
    compose: list[str], mode: str, only: list[str], capacity: float, usual_seconds: float
) -> dict[str, Any]:
    # One worker alone must be able to carry the load, or losing the other
    # would fail for lack of capacity and show nothing about the software.
    rate = round(0.7 * capacity / 2, 3)
    # The fault outlasts DocMind's query deadline. A shorter one would let
    # stuck questions finish afterwards and count as answered.
    phases = (10.0, 45.0, 20.0) if mode == "stand-in" else (60.0, 420.0, 120.0)
    found = Faults(compose, mode).all(usual_seconds)
    results = []
    await run_load(rate, 5, seed=0)  # warm up, not measured
    for name in only or [*found, "overload"]:
        if name == "overload":
            result = await run_overload(round(3 * capacity, 3), 30.0 if mode == "stand-in" else 120.0)
        else:
            result = await run_fault(name, *found[name], rate, phases)
        results.append(result)
        print(json.dumps(result), flush=True)
    return {"capacity_per_second": capacity, "faults": results}


def output(*arguments: str) -> str:
    return subprocess.run(arguments, capture_output=True, text=True, cwd=HERE).stdout.strip()


def environment(compose: list[str], mode: str) -> dict[str, Any]:
    """Enough to say what was measured, and on what."""
    cpu = platform.processor()
    if Path("/proc/cpuinfo").exists():
        names = re.findall(r"model name\s*: (.+)", Path("/proc/cpuinfo").read_text())
        cpu = names[0] if names else cpu
    images = json.loads(output(*compose, "config", "--format", "json"))["services"]
    return {
        "measured_at": datetime.now(timezone.utc).isoformat(timespec="seconds"),
        "stratum_commit": output("git", "describe", "--always", "--dirty", "--abbrev=12"),
        "docmind_source": images["api"].get("build", {}).get("context"),
        "docmind_test_mode": images["api"]["environment"]["DOCMIND_TEST_MODE"] == "1",
        "mode": mode,
        "model": images["api"]["environment"]["DOCMIND_LLM_MODEL"] if mode == "model" else None,
        "worker_command": images["worker-0"].get("command"),
        "worker_environment": images["worker-0"].get("environment"),
        "gateway_environment": images["gateway-0"]["environment"],
        "cpu": cpu,
        "cpu_count": os.cpu_count(),
        "memory_gb": round(os.sysconf("SC_PAGE_SIZE") * os.sysconf("SC_PHYS_PAGES") / 1e9, 1)
        if hasattr(os, "sysconf")
        else None,
        "platform": platform.platform(),
        "runner": os.environ.get("GITHUB_RUN_ID") and "GitHub Actions hosted runner",
        "note": "the load generator, every service and both workers share this one machine",
    }


def percent(value: float | None) -> str:
    # Rounded down, so 98.96% never reads as a met 99% target.
    return "-" if value is None else f"{int(value * 1000) / 10:.1f}%"


def seconds(value: float | None) -> str:
    return "-" if value is None else f"{value:.2f} s"


def table(paths: list[Path]) -> None:
    for path in paths:
        result = json.loads(path.read_text())
        print(f"\n### {path.stem}\n")
        if "steps" in result:
            print("| Rate | Offered | Answered | Refused | Failed | p50 | p95 | Gateway under 25 ms |")
            print("| --- | --- | --- | --- | --- | --- | --- | --- |")
            for step in result["steps"]:
                times = step["answer_seconds"]
                print(
                    f"| {step['rate_per_second']:g}/s | {step['offered']} | {step['answered']} "
                    f"| {step['refused']} | {step['failed']} | {seconds(times['p50'])} "
                    f"| {seconds(times['p95'])} | {percent(step['gateway']['within_25_ms'])} |"
                )
            continue
        print("| Fault | Answered, of accepted | Refused | Failed | p95 answer | p95 refusal | Recovery |")
        print("| --- | --- | --- | --- | --- | --- | --- |")
        for fault in result["faults"]:
            during = fault["during"]
            recovery = "-"
            if "recovery_seconds" in fault:
                value = fault["recovery_seconds"]
                recovery = "not seen" if value is None else f"{value:.1f} s"
            print(
                f"| {fault['fault']} | {percent(during['answered_share_of_accepted'])} "
                f"| {during['refused']} | {during['failed']} "
                f"| {seconds(during['answer_seconds']['p95'])} "
                f"| {seconds(during['refusal_seconds_p95'])} | {recovery} |"
            )


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    commands = parser.add_subparsers(dest="command", required=True)
    shared = argparse.ArgumentParser(add_help=False)
    shared.add_argument("--mode", choices=("stand-in", "model"), required=True)
    shared.add_argument("--out", type=Path, required=True)
    ramping = commands.add_parser("ramp", parents=[shared])
    ramping.add_argument("--rates", type=float, nargs="+", required=True)
    ramping.add_argument("--seconds", type=float, default=30)
    breaking = commands.add_parser("faults", parents=[shared])
    breaking.add_argument("--capacity", type=float, required=True, help="answers per second")
    breaking.add_argument("--usual-seconds", type=float, default=0.5, help="stand-in speed")
    breaking.add_argument("--only", nargs="+", default=[])
    commands.add_parser("table").add_argument("results", type=Path, nargs="+")
    args = parser.parse_args()
    if args.command == "table":
        table(args.results)
        return

    compose = ["docker", "compose", "-f", str(HERE / "compose.yml")]
    if args.mode == "stand-in":
        compose += ["-f", str(HERE / "compose.stand-in.yml")]
    described = environment(compose, args.mode)
    if args.command == "ramp":
        result = asyncio.run(ramp(args.rates, args.seconds))
    else:
        result = asyncio.run(
            faults(compose, args.mode, args.only, args.capacity, args.usual_seconds)
        )
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps({"environment": described, **result}, indent=2) + "\n")
    print(f"wrote {args.out}")


if __name__ == "__main__":
    main()
