# /// script
# requires-python = ">=3.11"
# dependencies = ["httpx==0.28.1"]
# ///
"""Load and failure tests for the running system. Start it first, then:

    uv run system/bench.py ramp   --mode stand-in --out ramp.json
    uv run system/bench.py faults --mode stand-in --out faults.json
    uv run system/bench.py table  ramp.json faults.json
    uv run system/bench.py check  faults.json

Questions arrive at random times around a fixed average rate, whether or not
earlier ones have finished. Every time is measured from the scheduled arrival,
so a stalled system cannot hide its delays by slowing the test down.

Each question ends in one of three ways:
- answered: DocMind returned a draft, which `drafts` in the results sorts by kind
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
import ssl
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
GATEWAYS: tuple[str, ...] = ("http://127.0.0.1:8080", "http://127.0.0.1:8081")
WORKER_0 = "http://127.0.0.1:9000"
HEADERS = {"X-API-Key": "local-demo-key"}
CLIENT_TIMEOUT_SECONDS = 200.0  # longer than any query deadline used here
TLS: ssl.SSLContext | bool = True  # kubernetes/faults.py also trusts a certificate of its own
SETTLE_TIMEOUT_SECONDS = 180.0
HUNG_SECONDS = 1e6  # a stand-in this slow accepts calls and never finishes one

# Service targets, fixed before the first measurement.
MIN_ANSWERED = 0.99
MAX_REFUSAL_SECONDS = 1.0
MAX_OVERHEAD_SECONDS = 0.025  # also a bucket edge in the gateway's histogram
MIN_WITHIN_OVERHEAD = 0.95
MAX_RECOVERY_SECONDS = 30.0

# In these tests nothing that is left can answer every question, so refusing is right.
MAY_REFUSE = ("workers_stopped", "database_away", "database_frozen", "overload")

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
    draft: str = ""


@dataclass(frozen=True)
class Event:
    at: float
    name: str
    action: Callable[[], Awaitable[None]]


def draft_kind(reply: dict[str, Any]) -> str:
    """What the person sees. DocMind holds a draft back for review when a check of it fails."""
    if reply["release_state"] == "held":
        return "held"
    return "found_nothing" if reply["abstained"] else "quoted"


async def ask(
    client: httpx.AsyncClient, question: str, at: float, start: float, new: bool = False
) -> Row:
    if new:  # with its time in it, no worker can have read this prompt before
        question = f"{question} ({start + at:.3f})"
    await asyncio.sleep(max(0.0, start + at - time.monotonic()))
    draft = ""
    try:
        response = await client.post(f"{API}/query", json={"question": question})
        status = str(response.status_code)
        if response.status_code == 200:
            kind, draft = "answered", draft_kind(response.json())
        elif response.status_code in (429, 503) and "retry-after" in response.headers:
            kind = "refused"
        else:
            kind = "failed"
    except httpx.HTTPError as error:
        status, kind = type(error).__name__, "failed"
    return Row(at, time.monotonic() - start - at, status, kind, draft)


async def run_load(
    rate: float, seconds: float, seed: int, events: tuple[Event, ...] = (), new: bool = False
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
        headers=HEADERS, timeout=CLIENT_TIMEOUT_SECONDS, limits=limits, trust_env=False, verify=TLS
    ) as client:
        start = time.monotonic()

        async def run_event(event: Event) -> None:
            await asyncio.sleep(event.at)
            await event.action()
            finished[event.name] = time.monotonic() - start

        rows, _ = await asyncio.gather(
            asyncio.gather(
                *(ask(client, rng.choice(QUESTIONS), at, start, new) for at in arrivals)
            ),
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
        "drafts": dict(sorted(Counter(row.draft for row in rows if row.draft).items())),
    }


def scrape() -> dict[str, float]:
    """The counters of every gateway. One that is stopped or frozen gives none."""
    found: dict[str, float] = {}
    for gateway in GATEWAYS:
        try:
            text = httpx.get(f"{gateway}/metrics", timeout=2, trust_env=False).text
        except httpx.TransportError:
            continue
        samples = (line.rsplit(" ", 1) for line in text.splitlines() if not line.startswith("#"))
        found |= {f"{gateway} {name}": float(value) for name, value in samples}
    return found


def gateway_report(before: dict[str, float], after: dict[str, float]) -> dict[str, Any]:
    """What the gateways counted between two scrapes."""

    def total(pattern: str) -> dict[str, float]:
        # A counter lower than before belongs to a gateway that restarted at zero.
        grown = (
            (name, value - before.get(name, 0.0) if value >= before.get(name, 0.0) else value)
            for name, value in after.items()
        )
        return {name: value for name, value in grown if value and re.search(pattern, name)}

    def within_limit(histogram: str, labels: str = "") -> float | None:
        counted = sum(total(f"{histogram}_count{labels}").values())
        edge = f'.*le="{MAX_OVERHEAD_SECONDS}"'
        within = sum(total(f"{histogram}_bucket{labels}{edge}").values())
        return round(within / counted, 4) if counted else None

    dispatches: Counter[str] = Counter()
    for name, value in total("stratum_worker_dispatches_total").items():
        dispatches[re.sub(r'.*outcome="(\w+)",worker="([\w-]+)".*', r"\2 \1", name)] += int(value)
    return {
        "within_25_ms": within_limit("gateway_overhead_seconds", '{.*status="200"'),
        "decisions_within_25_ms": within_limit("stratum_decision_seconds"),
        "worker_calls": dict(sorted(dispatches.items())),
    }


def gauge(name: str) -> list[float]:
    return [value for series, value in scrape().items() if name in series]


async def settle(routes: int) -> None:
    """Wait until no worker call is left over from the last test, and until every
    gateway can use every worker again. `routes` counts those pairs."""
    deadline = time.monotonic() + SETTLE_TIMEOUT_SECONDS
    while time.monotonic() < deadline:
        if sum(gauge("stratum_worker_routable")) == routes and not any(
            gauge("stratum_worker_in_flight")
        ):
            return
        await asyncio.sleep(1)
    raise SystemExit(f"the system did not settle within {SETTLE_TIMEOUT_SECONDS:.0f} s")


async def ramp(rates: list[float], seconds: float, new: bool = False) -> dict[str, Any]:
    """Raise the rate until fewer than 99% of all questions are answered."""
    await run_load(rates[0], 5, seed=0)  # warm up, not measured
    routes = len(gauge("stratum_worker_routable"))
    steps = []
    for number, rate in enumerate(rates, start=1):
        await settle(routes)
        before = scrape()
        rows, _ = await run_load(rate, seconds, seed=number, new=new)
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
        "new_questions": new,
        "highest_rate_held": max(held, default=None),
        "limit_reached": len(held) < len(steps),
        "steps": steps,
    }


class Faults:
    """Each fault has a way to cause it and a way to end it. Those that hit one worker
    hit the first, which gets more questions: a gateway prefers it when both are free."""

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
                reply = await client.post(f"{WORKER_0}/control", json={"seconds": seconds})
                reply.raise_for_status()

        return change

    def cpus(self, count: float) -> Callable[[], Awaitable[None]]:
        async def change() -> None:
            worker = await asyncio.to_thread(output, *self.compose, "ps", "-q", "worker-0")
            await self.docker("docker", "update", "--cpus", str(count), worker)

        return change

    def child(self, service: str, signal: str) -> Callable[[], Awaitable[None]]:
        """Signal the newest child of a container's main process: the one that runs
        Ollama's model, or one of the two that serve DocMind's API."""
        newest = "grep -l '^PPid:.1$' /proc/[0-9]*/status | cut -d/ -f3 | sort -n | tail -n 1"
        return self.service("exec", "-T", service, "sh", "-c", f"kill -{signal} $({newest})")

    async def tell_gateways(self, action: str, worker: str) -> None:
        for gateway in ("gateway-0", "gateway-1"):
            command = ("stratum-gateway", action, worker)
            await self.docker(*self.compose, "exec", "-T", gateway, *command)

    async def restart_in_turn(self) -> None:
        """Restart every gateway and worker, each once the one before is back in service."""
        routes = len(await asyncio.to_thread(gauge, "stratum_worker_routable"))
        for service in ("gateway-0", "gateway-1", "worker-0", "worker-1"):
            is_worker = service.startswith("worker")
            if is_worker:
                await self.tell_gateways("drain", service)
            await self.docker(*self.compose, "restart", service)
            up = ("up", "--wait", "--no-deps", "--no-recreate")
            await self.docker(*self.compose, *up, service)
            if is_worker:
                await self.tell_gateways("resume", service)
            while sum(await asyncio.to_thread(gauge, "stratum_worker_routable")) < routes:
                await asyncio.sleep(1)

    def all(self, usual_seconds: float) -> dict[str, tuple[Any, Any]]:
        if self.mode == "stand-in":
            slow = (self.speed(usual_seconds * 10), self.speed(usual_seconds))
            hung = (self.speed(HUNG_SECONDS), self.speed(usual_seconds))
        else:
            slow = (self.cpus(0.2), self.cpus(os.cpu_count() or 1))
            hung = (self.child("worker-0", "STOP"), self.child("worker-0", "CONT"))

        async def nothing() -> None:
            """The API replaces a server process that died by itself, and a restart is over."""

        return {
            "rolling_restart": (self.restart_in_turn, nothing),
            "worker_stopped": (
                self.service("kill", "worker-0"),
                self.service("start", "worker-0"),
            ),
            "worker_frozen": (
                self.service("pause", "worker-0"),
                self.service("unpause", "worker-0"),
            ),
            "worker_slow": slow,
            "worker_hung": hung,
            "workers_stopped": (
                self.service("kill", "worker-0", "worker-1"),
                self.service("start", "worker-0", "worker-1"),
            ),
            "database_away": (
                self.service("kill", "postgres"),
                self.service("start", "postgres"),
            ),
            "database_frozen": (
                self.service("pause", "postgres"),
                self.service("unpause", "postgres"),
            ),
            "gateway_stopped": (
                self.service("kill", "gateway-0"),
                self.service("start", "gateway-0"),
            ),
            "gateway_frozen": (
                self.service("pause", "gateway-0"),
                self.service("unpause", "gateway-0"),
            ),
            "api_process_killed": (self.child("api", "KILL"), nothing),
            "telemetry_away": (
                self.service("kill", "telemetry"),
                self.service("start", "telemetry"),
            ),
        }


async def run_fault(
    name: str,
    cause: Any,
    end: Any,
    rate: float,
    phase_seconds: tuple[float, float, float],
    routes: int,
    seed: int,
    new: bool = False,
) -> tuple[dict[str, Any], list[Row]]:
    before_s, during_s, _ = phase_seconds
    await settle(routes)
    start_metrics = scrape()
    during_metrics: dict[str, dict[str, float]] = {}

    # On a thread of its own, because a frozen gateway would hold up every question.
    async def begin() -> None:
        during_metrics["start"] = await asyncio.to_thread(scrape)
        await cause()

    async def finish() -> None:
        during_metrics["end"] = await asyncio.to_thread(scrape)
        await end()

    events = (Event(before_s, "caused", begin), Event(before_s + during_s, "ended", finish))
    rows, times = await run_load(rate, sum(phase_seconds), seed, events, new)
    ended = times["ended"]
    end_s = before_s + during_s
    phases = {
        "before": [row for row in rows if row.at + row.latency < before_s],
        # Questions in progress when the fault begins are hit by it too.
        "during": [row for row in rows if row.at < end_s and row.at + row.latency >= before_s],
        "after": [row for row in rows if row.at >= end_s],
    }
    late = [row.at + row.latency for row in phases["after"] if row.kind != "answered"]
    # Measured from the moment the fault ended to the last bad reply after it.
    recovery = round(max(0.0, max(late, default=ended) - ended), 1)
    last_good = bool(phases["after"]) and phases["after"][-1].kind == "answered"
    report = {
        "fault": name,
        "seed": seed,
        "rate_per_second": rate,
        "phase_seconds": list(phase_seconds),
        "recovery_seconds": recovery if last_good else None,
        **{phase: summarize(found) for phase, found in phases.items()},
        "gateway_during": gateway_report(during_metrics["start"], during_metrics["end"]),
        "gateway_whole_test": gateway_report(start_metrics, scrape()),
    }
    return report, rows


async def run_overload(
    rate: float,
    seconds: float,
    usual_load: tuple[float, float],
    routes: int,
    seed: int,
    new: bool,
) -> tuple[dict[str, Any], list[Row]]:
    """Offer far more than the workers can do, then check normal service returns."""
    await settle(routes)
    before = scrape()
    rows, _ = await run_load(rate, seconds, seed, new=new)
    report = {
        "fault": "overload",
        "seed": seed,
        "rate_per_second": rate,
        "during": summarize(rows),
    }
    report["gateway_during"] = gateway_report(before, scrape())
    await settle(routes)
    after, _ = await run_load(*usual_load, seed, new=new)
    return {**report, "after": summarize(after)}, rows


async def faults(
    compose: list[str],
    mode: str,
    only: list[str],
    seed: int,
    capacity: float,
    usual_seconds: float,
    new: bool,
) -> tuple[dict[str, Any], dict[str, list[Row]]]:
    # One worker alone must be able to carry the load, or losing the other
    # would fail for lack of capacity and show nothing about the software.
    rate = round(0.7 * capacity / 2, 3)
    # The fault outlasts DocMind's query deadline. A shorter one would let
    # stuck questions finish afterwards and count as answered.
    phases = (10.0, 45.0, 20.0) if mode == "stand-in" else (60.0, 420.0, 120.0)
    found = Faults(compose, mode).all(usual_seconds)
    results, questions = [], {}
    await run_load(rate, 5, seed=0)  # warm up, not measured
    routes = len(gauge("stratum_worker_routable"))
    for name in only or [*found, "overload"]:
        if name == "overload":
            overload_seconds = 30.0 if mode == "stand-in" else 120.0
            result, questions[name] = await run_overload(
                round(3 * capacity, 3), overload_seconds, (rate, phases[1]), routes, seed, new
            )
        else:
            result, questions[name] = await run_fault(
                name, *found[name], rate, phases, routes, seed, new
            )
        results.append(result)
        print(json.dumps(result), flush=True)
    return {"capacity_per_second": capacity, "new_questions": new, "faults": results}, questions


def output(*arguments: str) -> str:
    return subprocess.run(arguments, capture_output=True, text=True, cwd=HERE).stdout.strip()


def environment(compose: list[str], mode: str) -> dict[str, Any]:
    """Enough to say what was measured, and on what."""
    cpu = platform.processor()
    if Path("/proc/cpuinfo").exists():
        names = re.findall(r"model name\s*: (.+)", Path("/proc/cpuinfo").read_text())
        cpu = names[0] if names else cpu
    images = json.loads(output(*compose, "config", "--format", "json"))["services"]
    # Another Compose file or shell may have started the gateway with other settings.
    gateway = output(*compose, "ps", "-q", "gateway-0")
    variables = json.loads(output("docker", "inspect", "-f", "{{json .Config.Env}}", gateway))
    gateway_environment = dict(variable.split("=", 1) for variable in variables)
    return {
        "measured_at": datetime.now(timezone.utc).isoformat(timespec="seconds"),
        "stratum_commit": output("git", "describe", "--always", "--dirty", "--abbrev=12"),
        "docmind_source": images["api"].get("build", {}).get("context"),
        "docmind_test_mode": images["api"]["environment"]["DOCMIND_TEST_MODE"] == "1",
        "mode": mode,
        "model": images["api"]["environment"]["DOCMIND_LLM_MODEL"] if mode == "model" else None,
        "worker_command": images["worker-0"].get("command"),
        "worker_environment": images["worker-0"].get("environment"),
        "gateway_environment": {
            name: gateway_environment[name] for name in images["gateway-0"]["environment"]
        },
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


def missed_targets(fault: dict[str, Any]) -> list[str]:
    """Every service target that this test missed, in words. Refusing questions that
    the rest of the system could have answered counts as a miss too."""
    missed = []
    if fault["fault"] != "overload":
        recovery = fault["recovery_seconds"]
        if recovery is None or recovery > MAX_RECOVERY_SECONDS:
            missed.append(f"recovery: {'not seen' if recovery is None else seconds(recovery)}")
    for phase in ("before", "during", "after"):
        found = fault.get(phase)
        if found is None:
            continue
        accepted = found["answered"] + found["failed"]
        due = accepted if fault["fault"] in MAY_REFUSE and phase == "during" else found["offered"]
        # Just after a fault, bad replies count against the recovery time instead.
        recovering = phase == "after" and fault["fault"] != "overload"
        if not recovering and found["answered"] < MIN_ANSWERED * due:
            missed.append(f"{phase}: {found['answered']} of {due} answered")
        refusal = found["refusal_seconds_p95"]
        if refusal is not None and refusal > MAX_REFUSAL_SECONDS:
            missed.append(f"{phase}: 95% of refusals within {seconds(refusal)}")
    within = fault["gateway_during"]["within_25_ms"]
    if within is not None and within < MIN_WITHIN_OVERHEAD:
        missed.append(f"gateway under 25 ms: {percent(within)}")
    return missed


def check(paths: list[Path]) -> None:
    """Exit with an error if any fault test missed a target."""
    failed = False
    for path in paths:
        for fault in json.loads(path.read_text())["faults"]:
            missed = missed_targets(fault)
            failed |= bool(missed)
            print(f"{fault['fault']} (seed {fault['seed']}): {'; '.join(missed) or 'targets met'}")
    raise SystemExit(failed)


def worst(values: list[float | None]) -> float | None:
    return max((value for value in values if value is not None), default=None)


def table(paths: list[Path]) -> None:
    faults: list[dict[str, Any]] = []
    for path in paths:
        result = json.loads(path.read_text())
        faults += result.get("faults", [])
        if "steps" not in result:
            continue
        print(f"\n### {path.stem}\n")
        print("| Rate | Offered | Answered | Refused | Failed | p50 | p95 | Gateway under 25 ms |")
        print("| --- | --- | --- | --- | --- | --- | --- | --- |")
        for step in result["steps"]:
            times = step["answer_seconds"]
            print(
                f"| {step['rate_per_second']:g}/s | {step['offered']} | {step['answered']} "
                f"| {step['refused']} | {step['failed']} | {seconds(times['p50'])} "
                f"| {seconds(times['p95'])} | {percent(step['gateway']['within_25_ms'])} |"
            )
    if not faults:
        return
    print("\nCounts are added up over all runs. Times are from the worst run.\n")
    print("| Fault | Runs | Answered | Refused | Failed | p95 answer | p95 refusal | Recovery |")
    print("| --- | --- | --- | --- | --- | --- | --- | --- |")
    for name in dict.fromkeys(fault["fault"] for fault in faults):
        runs = [fault for fault in faults if fault["fault"] == name]
        during = [run["during"] for run in runs]
        offered, answered, refused, failed = (
            sum(phase[kind] for phase in during)
            for kind in ("offered", "answered", "refused", "failed")
        )
        recoveries = [run["recovery_seconds"] for run in runs if "recovery_seconds" in run]
        recovery = "not seen" if None in recoveries else seconds(worst(recoveries))
        print(
            f"| {name} | {len(runs)} | {answered} of {offered} | {refused} | {failed} "
            f"| {seconds(worst([phase['answer_seconds']['p95'] for phase in during]))} "
            f"| {seconds(worst([phase['refusal_seconds_p95'] for phase in during]))} "
            f"| {recovery} |"
        )


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    commands = parser.add_subparsers(dest="command", required=True)
    shared = argparse.ArgumentParser(add_help=False)
    shared.add_argument("--mode", choices=("stand-in", "model"), required=True)
    shared.add_argument("--out", type=Path, required=True)
    shared.add_argument("--new-questions", action="store_true", help="never ask one twice")
    ramping = commands.add_parser("ramp", parents=[shared])
    ramping.add_argument("--rates", type=float, nargs="+", required=True)
    ramping.add_argument("--seconds", type=float, default=30)
    breaking = commands.add_parser("faults", parents=[shared])
    breaking.add_argument("--capacity", type=float, required=True, help="answers per second")
    breaking.add_argument("--usual-seconds", type=float, default=0.5, help="stand-in speed")
    breaking.add_argument("--only", nargs="+", default=[])
    breaking.add_argument("--seed", type=int, default=7, help="decides when questions arrive")
    breaking.add_argument("--questions", type=Path, help="write down every single question here")
    commands.add_parser("table").add_argument("results", type=Path, nargs="+")
    commands.add_parser("check").add_argument("results", type=Path, nargs="+")
    args = parser.parse_args()
    if args.command == "table":
        table(args.results)
        return
    if args.command == "check":
        check(args.results)

    compose = ["docker", "compose", "-f", str(HERE / "compose.yml")]
    if args.mode == "stand-in":
        compose += ["-f", str(HERE / "compose.stand-in.yml")]
    described = environment(compose, args.mode)
    if args.command == "ramp":
        result = asyncio.run(ramp(args.rates, args.seconds, args.new_questions))
    else:
        result, questions = asyncio.run(
            faults(
                compose,
                args.mode,
                args.only,
                args.seed,
                args.capacity,
                args.usual_seconds,
                args.new_questions,
            )
        )
        if args.questions:
            # When each one was asked, how long it took, and how it ended.
            rows = {
                fault: [[round(row.at, 2), round(row.latency, 2), row.kind] for row in asked]
                for fault, asked in questions.items()
            }
            args.questions.write_text(json.dumps(rows) + "\n")
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps({"environment": described, **result}, indent=2) + "\n")
    print(f"wrote {args.out}")


if __name__ == "__main__":
    main()
