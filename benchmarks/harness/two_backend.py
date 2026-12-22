"""
Compare semantic routing with round robin on two separate model servers.

The recorded Phase 2 run could not show an effect of prompt cache affinity: its
two workers very likely shared one Ollama process, and so one cache. This script
refuses to start until it has shown that the two caches are separate.

Design
- Every pair runs both strategies on the same requests at the same arrival
  times, in random order. Each block gets a fresh gateway and empty caches.
- The unit of analysis is the pair, not the request. Requests inside a block
  share queues and caches, so they are not independent samples.
- The primary measure is mean latency per block, from the scheduled arrival. A
  failed request counts as the full timeout, so failing fast cannot win.
- `pilot` measures the capacity, fixes the load, and estimates how much pairs
  vary. It writes the number of pairs to `plan.json`. `confirm` then runs exactly
  that many with new seeds, and `analyze` leaves the pilot out.
- `--workload unique` gives every request its own prefix. Affinity cannot help
  there, so any difference comes from load balancing alone.

Every pair is one file, written once both of its blocks are done. Run the same
command again to continue after an interruption.
"""

from __future__ import annotations

import argparse
import asyncio
import json
import math
import os
import random
import socket
import subprocess
import sys
import tempfile
import time
from collections import Counter
from collections.abc import Iterator
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any, Optional

import httpx
import numpy as np
from scipy import stats

from coordinated_omission import poisson_arrivals

ARMS = ("round_robin", "semantic")
PHASE_SEEDS = {"pilot": 1_000_000, "confirm": 2_000_000}
CALIBRATION_SEED = 3_000_000
CALIBRATION_ROUNDS = 5
MAX_PILOT_FAILURES = 0.01
MIN_PAIRS = 6
WORDS = (
    "account amount answer balance branch budget cable change client column contract copy "
    "credit customer date delay device draft engine entry error event field file filter form "
    "group handle history index input invoice issue item label layer letter level limit line "
    "list machine manager market memory message method model month name network note number "
    "office order output owner page paper part path payment period phone plan point policy "
    "price process product profile project query question queue range rate reason record "
    "region report request result review road room rule sample schedule screen section server "
    "service session sheet signal site source stage state step storage stream summary supply "
    "system table target task team term test text ticket time title token tool total track "
    "trade unit update user value version view week window work year zone"
).split()


@dataclass(frozen=True)
class Config:
    """Everything that must stay the same across sessions of one experiment."""

    workers: tuple[str, str]
    model: str
    workload: str = "shared"
    prefixes: int = 8
    prefix_words: int = 1800
    max_tokens: int = 32
    slots_per_worker: int = 4
    warmup_s: float = 30.0
    measure_s: float = 120.0
    timeout_s: float = 120.0
    utilisation: float = 0.6
    pilot_pairs: int = 6
    max_pairs: int = 40
    min_effect: float = 0.10
    alpha: float = 0.05
    power: float = 0.90


@dataclass(frozen=True)
class Request:
    offset_s: float
    prefix_id: int
    prompt: str


@dataclass(frozen=True)
class Runtime:
    """Where things run. May differ between sessions."""

    gateway_bin: Path
    oracle_url: str


def words(rng: random.Random, count: int) -> str:
    return " ".join(rng.choices(WORDS, k=count))


def build_requests(config: Config, rate_rps: float, seed: int) -> list[Request]:
    """The same seed always gives the same prompts at the same times."""
    rng = random.Random(seed)
    shared = [words(rng, config.prefix_words) for _ in range(config.prefixes)]
    requests = []
    for number, offset in enumerate(
        poisson_arrivals(rate_rps, config.warmup_s + config.measure_s, seed)
    ):
        if config.workload == "shared":
            prefix_id = rng.randrange(config.prefixes)
            prefix = shared[prefix_id]
        else:
            prefix_id = number
            prefix = words(rng, config.prefix_words)
        requests.append(Request(offset, prefix_id, f"{prefix}\n\nQuestion: {words(rng, 12)}?"))
    return requests


def prefix_blocks(config: Config) -> int:
    """Router memory that covers as many prefixes as a worker has slots."""
    longest = max(len(words(random.Random(s), config.prefix_words)) for s in range(20))
    return config.slots_per_worker * (longest // 64 + 2)


def generate(client: httpx.Client, config: Config, worker: str, prompt: str) -> dict[str, Any]:
    response = client.post(
        f"{worker}/api/generate",
        json={
            "model": config.model,
            "prompt": prompt,
            "stream": False,
            "options": {"num_predict": config.max_tokens},
        },
    )
    response.raise_for_status()
    return response.json()


def cached_fraction(reply: dict[str, Any]) -> float:
    if "prompt_eval_cached_count" not in reply:
        raise SystemExit("this Ollama does not report cached prompt tokens; use 0.40.23 or newer")
    return reply["prompt_eval_cached_count"] / reply["prompt_eval_count"]


def clear_caches(client: httpx.Client, config: Config) -> None:
    """Unload and reload the model, which drops every cached prompt."""
    for worker in config.workers:
        url = f"{worker}/api/generate"
        client.post(url, json={"model": config.model, "keep_alive": 0}).raise_for_status()
        deadline = time.monotonic() + 60
        while client.get(f"{worker}/api/ps").json()["models"]:
            if time.monotonic() > deadline:
                raise SystemExit(f"{worker} did not unload its model within 60 s")
            time.sleep(0.2)
        client.post(url, json={"model": config.model, "keep_alive": -1}).raise_for_status()


def check_separate_caches(client: httpx.Client, config: Config) -> dict[str, float]:
    """Warm one worker and prove that the other did not get warm with it."""
    first, second = config.workers
    if first.rstrip("/") == second.rstrip("/"):
        raise SystemExit("both workers have the same address, so they share one cache")
    clear_caches(client, config)
    prompt = words(random.Random(time.time_ns()), config.prefix_words)
    fractions = {
        "first_cold": cached_fraction(generate(client, config, first, prompt)),
        "first_warm": cached_fraction(generate(client, config, first, prompt)),
        "second_cold": cached_fraction(generate(client, config, second, prompt)),
    }
    if fractions["first_warm"] < 0.9:
        raise SystemExit(f"a repeated prompt was not served from the cache: {fractions}")
    if max(fractions["first_cold"], fractions["second_cold"]) > 0.5:
        raise SystemExit(f"the workers share a cache: {fractions}")
    return fractions


def calibrate(client: httpx.Client, config: Config) -> dict[str, float]:
    """Find how many uncached requests both workers finish per second when full.

    Both run at once because they share the CPU, the load generator and the
    gateway host, so timing one idle worker would overstate the capacity.
    """
    rng = random.Random(CALIBRATION_SEED)
    streams = [
        (worker, [words(rng, config.prefix_words) for _ in range(CALIBRATION_ROUNDS)])
        for worker in config.workers
        for _ in range(config.slots_per_worker)
    ]

    def drain(stream: tuple[str, list[str]]) -> None:
        worker, prompts = stream
        for prompt in prompts:
            generate(client, config, worker, prompt)

    started = time.monotonic()
    with ThreadPoolExecutor(len(streams)) as pool:
        list(pool.map(drain, streams))
    capacity = len(streams) * CALIBRATION_ROUNDS / (time.monotonic() - started)
    return {"cold_capacity_rps": capacity, "rate_rps": config.utilisation * capacity}


def free_port() -> int:
    """A new port each time, so a gateway left by a killed run is never reused."""
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return int(probe.getsockname()[1])


@contextmanager
def gateway(config: Config, runtime: Runtime, arm: str) -> Iterator[str]:
    """Run a fresh gateway, and wait until it makes the kind of decision under test."""
    port = free_port()
    url = f"http://127.0.0.1:{port}/v1/chat/completions"
    with tempfile.TemporaryDirectory() as scratch:
        env = os.environ | {
            "STRATUM_GATEWAY_PORT": str(port),
            "STRATUM_ROUTING_STRATEGY": arm,
            "STRATUM_WORKER_0_URL": config.workers[0],
            "STRATUM_WORKER_1_URL": config.workers[1],
            "STRATUM_CACHE_ORACLE_URL": runtime.oracle_url,
            "STRATUM_EVENT_LOG_PATH": str(Path(scratch) / "events.redb"),
            "STRATUM_PREFIX_BLOCKS": str(prefix_blocks(config)),
        }
        with open(Path(scratch) / "gateway.log", "w+") as log:
            process = subprocess.Popen([runtime.gateway_bin], env=env, stdout=log, stderr=log)
            try:
                reason = "semantic:score" if arm == "semantic" else "round-robin"
                wait_for_decision(config, url, process, reason)
                yield url
            except BaseException:
                log.seek(0)
                sys.stderr.write(log.read()[-2000:])
                raise
            finally:
                process.terminate()
                process.wait(timeout=30)


def wait_for_decision(
    config: Config, url: str, process: subprocess.Popen[bytes], reason: str
) -> None:
    body = {
        "model": config.model,
        "messages": [{"role": "user", "content": "ready"}],
        "max_tokens": 1,
    }
    seen = "no reply"
    deadline = time.monotonic() + 240
    with httpx.Client(timeout=config.timeout_s, trust_env=False) as client:
        while time.monotonic() < deadline:
            if process.poll() is not None:
                raise SystemExit("the gateway stopped while starting")
            try:
                reply = client.post(url, json=body)
                seen = reply.json().get("routing_reason", reply.text)
                if seen.startswith(reason):
                    return
            except httpx.TransportError as error:
                seen = repr(error)
            time.sleep(1)
    raise SystemExit(f"the gateway never decided by {reason!r}; last answer: {seen}")


async def send_all(config: Config, url: str, requests: list[Request]) -> list[dict[str, Any]]:
    async with httpx.AsyncClient(
        timeout=config.timeout_s, limits=httpx.Limits(max_connections=None), trust_env=False
    ) as client:
        started = time.monotonic()

        async def send(request: Request) -> dict[str, Any]:
            await asyncio.sleep(started + request.offset_s - time.monotonic())
            record: dict[str, Any] = {
                "offset_s": round(request.offset_s, 6),
                "prefix_id": request.prefix_id,
                "status": None,
            }
            try:
                response = await client.post(
                    url,
                    json={
                        "model": config.model,
                        "messages": [{"role": "user", "content": request.prompt}],
                        "max_tokens": config.max_tokens,
                    },
                )
                record["status"] = response.status_code
                reply = response.json()
                worker_reply = reply.get("worker_response", {})
                record |= {
                    "worker": reply.get("routed_to_worker"),
                    "reason": reply.get("routing_reason"),
                    "prompt_tokens": worker_reply.get("prompt_eval_count"),
                    "cached_tokens": worker_reply.get("prompt_eval_cached_count"),
                    "prompt_eval_ns": worker_reply.get("prompt_eval_duration"),
                    "output_tokens": worker_reply.get("eval_count"),
                }
            except (httpx.HTTPError, json.JSONDecodeError) as error:
                record["error"] = repr(error)
            elapsed_ms = (time.monotonic() - started - request.offset_s) * 1000
            record["latency_ms"] = round(elapsed_ms, 3)
            return record

        return list(await asyncio.gather(*(send(request) for request in requests)))


def summarise(config: Config, records: list[dict[str, Any]]) -> dict[str, Any]:
    measured = [r for r in records if r["offset_s"] >= config.warmup_s]
    if not measured:
        raise SystemExit("no request fell inside the measured window; raise --measure-s")
    done = [r for r in measured if r["status"] == 200]
    latencies = [
        r["latency_ms"] if r["status"] == 200 else config.timeout_s * 1000 for r in measured
    ]
    prompt_tokens = sum(r["prompt_tokens"] or 0 for r in done)
    return {
        "requests": len(measured),
        "failed": len(measured) - len(done),
        "mean_ms": float(np.mean(latencies)),
        "p95_ms": float(np.percentile(latencies, 95)),
        "cached_share": sum(r["cached_tokens"] or 0 for r in done) / max(prompt_tokens, 1),
        "worker_requests": dict(Counter(r["worker"] for r in done)),
    }


def write_json(path: Path, value: Any) -> None:
    """Write in one step, so that an interrupted run leaves no half file."""
    path.parent.mkdir(parents=True, exist_ok=True)
    partial = path.with_suffix(".partial")
    partial.write_text(json.dumps(value, indent=1))
    partial.replace(path)


def output_of(*command: str) -> Optional[str]:
    try:
        return subprocess.run(command, capture_output=True, text=True, check=True).stdout.strip()
    except (OSError, subprocess.CalledProcessError):
        return None


def environment(client: httpx.Client, config: Config) -> dict[str, Any]:
    models = client.get(f"{config.workers[0]}/api/tags").json()["models"]
    return {
        "commit": output_of("git", "-C", str(Path(__file__).parent), "rev-parse", "HEAD"),
        "gpus": output_of("nvidia-smi", "--query-gpu=index,name,uuid", "--format=csv,noheader"),
        "ollama": [client.get(f"{w}/api/version").json()["version"] for w in config.workers],
        "model_digest": next((m["digest"] for m in models if m["name"] == config.model), None),
        "cache_ram_mib": os.environ.get("LLAMA_ARG_CACHE_RAM", "default"),
    }


def run_pair(
    client: httpx.Client, config: Config, runtime: Runtime, rate_rps: float, seed: int
) -> dict[str, Any]:
    requests = build_requests(config, rate_rps, seed)
    order = list(ARMS)
    random.Random(-seed).shuffle(order)
    pair: dict[str, Any] = {"seed": seed, "order": order, "arms": {}}
    for arm in order:
        clear_caches(client, config)
        with gateway(config, runtime, arm) as url:
            records = asyncio.run(send_all(config, url, requests))
        pair["arms"][arm] = {"summary": summarise(config, records), "requests": records}
    pair["finished_at"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    return pair


def pair_paths(out: Path, phase: str) -> list[Path]:
    return sorted((out / phase).glob("pair_*.json"))


def run_pairs(
    client: httpx.Client,
    config: Config,
    runtime: Runtime,
    out: Path,
    phase: str,
    count: int,
    rate_rps: float,
    stop_at: float,
) -> bool:
    """Run the pairs that have no file yet. False when time ran out first."""
    todo = [n for n in range(count) if not (out / phase / f"pair_{n:03}.json").exists()]
    if not todo:
        return True
    checks = {
        "separate_caches": check_separate_caches(client, config),
        "environment": environment(client, config),
    }
    longest = 2 * (config.warmup_s + config.measure_s)
    for number in todo:
        if time.monotonic() + longest > stop_at:
            print(f"stopping before {phase} pair {number + 1} of {count}: out of time")
            return False
        started = time.monotonic()
        pair = run_pair(client, config, runtime, rate_rps, PHASE_SEEDS[phase] + number)
        write_json(out / phase / f"pair_{number:03}.json", pair | checks)
        longest = max(longest, time.monotonic() - started)
        means = {arm: round(pair["arms"][arm]["summary"]["mean_ms"]) for arm in ARMS}
        print(f"{phase} pair {number + 1} of {count}: mean ms {means}", flush=True)
    return True


def load_means(out: Path, phase: str) -> np.ndarray:
    """One row per pair: round robin mean, semantic mean."""
    pairs = [json.loads(p.read_text()) for p in pair_paths(out, phase)]
    return np.array([[p["arms"][a]["summary"]["mean_ms"] for a in ARMS] for p in pairs])


def pairs_needed(sd: float, effect: float, alpha: float, power: float) -> int:
    """Smallest number of pairs that gives a two-sided paired t-test this power."""
    for n in range(MIN_PAIRS, 100_000):
        shift = effect / sd * math.sqrt(n)
        critical = stats.t.ppf(1 - alpha / 2, n - 1)
        if 1 - stats.nct.cdf(critical, n - 1, shift) >= power:
            return n
    raise SystemExit("the pilot is too noisy to plan from")


def check_not_overloaded(out: Path) -> None:
    """A saturated run measures the length of the queue, not the routing."""
    for path in pair_paths(out, "pilot"):
        for arm, block in json.loads(path.read_text())["arms"].items():
            summary = block["summary"]
            if summary["failed"] > MAX_PILOT_FAILURES * summary["requests"]:
                raise SystemExit(
                    f"{path.name}: {summary['failed']} of {summary['requests']} {arm} requests "
                    "failed. Start again in a new directory with a lower --utilisation"
                )


def make_plan(config: Config, means: np.ndarray, calibration: dict[str, float]) -> dict[str, Any]:
    """Size the main run from the spread of the pilot, not from its effect."""
    differences = means[:, 1] - means[:, 0]
    n = len(differences)
    sd = float(np.std(differences, ddof=1))
    # A small pilot often underestimates the spread, so plan with the upper end
    # of its one-sided 80% interval.
    planning_sd = sd * math.sqrt((n - 1) / stats.chi2.ppf(0.20, n - 1))
    effect = config.min_effect * float(means[:, 0].mean())
    needed = pairs_needed(planning_sd, effect, config.alpha, config.power)
    pairs = min(needed, config.max_pairs)
    pair_minutes = 2 * (config.warmup_s + config.measure_s + 30) / 60
    return {
        "calibration": calibration,
        "pilot_sd_ms": sd,
        "planning_sd_ms": planning_sd,
        "smallest_effect_ms": effect,
        "pairs_needed": needed,
        "pairs": pairs,
        "underpowered": needed > pairs,
        "estimated_hours": round(pairs * pair_minutes / 60, 1),
    }


def analyse(config: Config, means: np.ndarray) -> dict[str, Any]:
    differences = means[:, 1] - means[:, 0]
    n = len(differences)
    mean = float(differences.mean())
    error = float(stats.sem(differences))
    margin = float(stats.t.ppf(1 - config.alpha / 2, n - 1)) * error
    rng = np.random.default_rng(0)
    resampled = means[rng.integers(0, n, size=(10_000, n))].mean(axis=1)
    relative = resampled[:, 1] / resampled[:, 0] - 1
    tails = [100 * config.alpha / 2, 100 * (1 - config.alpha / 2)]
    return {
        "pairs": n,
        "round_robin_mean_ms": float(means[:, 0].mean()),
        "semantic_mean_ms": float(means[:, 1].mean()),
        "difference_ms": mean,
        "difference_ci_ms": [mean - margin, mean + margin],
        "p_value": float(stats.ttest_rel(means[:, 1], means[:, 0]).pvalue),
        "relative_difference": float(means[:, 1].mean() / means[:, 0].mean() - 1),
        "relative_bootstrap_ci": [float(x) for x in np.percentile(relative, tails)],
    }


def secondary(out: Path) -> dict[str, dict[str, float]]:
    pairs = [json.loads(p.read_text()) for p in pair_paths(out, "confirm")]
    measures = ("p95_ms", "cached_share", "failed", "requests")
    return {
        arm: {m: float(np.mean([p["arms"][arm]["summary"][m] for p in pairs])) for m in measures}
        for arm in ARMS
    }


def lock_config(out: Path, config: Config) -> None:
    """Refuse to add pairs to a directory that was made with other settings."""
    path = out / "config.json"
    current = json.loads(json.dumps(asdict(config)))
    if not path.exists():
        write_json(path, current)
        return
    saved = json.loads(path.read_text())
    changed = {k: (saved.get(k), v) for k, v in current.items() if saved.get(k) != v}
    if changed:
        raise SystemExit(f"{out} was made with other settings (saved, now): {changed}")


def run_pilot(
    client: httpx.Client, config: Config, runtime: Runtime, out: Path, stop_at: float
) -> None:
    calibration_path = out / "calibration.json"
    if not calibration_path.exists():
        check_separate_caches(client, config)
        write_json(calibration_path, calibrate(client, config))
    calibration = json.loads(calibration_path.read_text())
    rate_rps = calibration["rate_rps"]
    if run_pairs(
        client, config, runtime, out, "pilot", config.pilot_pairs, rate_rps, stop_at
    ):
        check_not_overloaded(out)
        if not (out / "plan.json").exists():
            write_json(out / "plan.json", make_plan(config, load_means(out, "pilot"), calibration))
        print((out / "plan.json").read_text())


def run_confirm(
    client: httpx.Client, config: Config, runtime: Runtime, out: Path, stop_at: float
) -> None:
    if not (out / "plan.json").exists():
        raise SystemExit("run the pilot first: it decides the load and the number of pairs")
    plan = json.loads((out / "plan.json").read_text())
    run_pairs(
        client,
        config,
        runtime,
        out,
        "confirm",
        plan["pairs"],
        plan["calibration"]["rate_rps"],
        stop_at,
    )


def report(config: Config, out: Path) -> None:
    plan = json.loads((out / "plan.json").read_text())
    done = len(pair_paths(out, "confirm"))
    if done < plan["pairs"]:
        raise SystemExit(f"{done} of {plan['pairs']} pairs are done; finish them before looking")
    result = analyse(config, load_means(out, "confirm")) | {"secondary": secondary(out)}
    result["underpowered"] = plan["underpowered"]
    write_json(out / "result.json", result)
    print(json.dumps(result, indent=1))


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("command", choices=["pilot", "confirm", "analyze"])
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--workers", nargs=2, required=True, metavar="URL")
    parser.add_argument("--model", required=True)
    parser.add_argument("--workload", choices=["shared", "unique"], default="shared")
    parser.add_argument("--gateway-bin", type=Path, required=True)
    parser.add_argument("--oracle-url", default="http://127.0.0.1:8001")
    parser.add_argument("--stop-after-hours", type=float, default=11.0)
    for name in ("prefixes", "prefix_words", "slots_per_worker", "pilot_pairs", "max_pairs"):
        parser.add_argument(f"--{name.replace('_', '-')}", type=int, default=getattr(Config, name))
    for name in ("warmup_s", "measure_s", "timeout_s", "utilisation"):
        parser.add_argument(
            f"--{name.replace('_', '-')}", type=float, default=getattr(Config, name)
        )
    args = parser.parse_args()
    if args.pilot_pairs < 2:
        parser.error("--pilot-pairs must be at least 2")

    config = Config(
        workers=(args.workers[0], args.workers[1]),
        model=args.model,
        workload=args.workload,
        prefixes=args.prefixes,
        prefix_words=args.prefix_words,
        slots_per_worker=args.slots_per_worker,
        warmup_s=args.warmup_s,
        measure_s=args.measure_s,
        timeout_s=args.timeout_s,
        utilisation=args.utilisation,
        pilot_pairs=args.pilot_pairs,
        max_pairs=args.max_pairs,
    )
    lock_config(args.out, config)
    if args.command == "analyze":
        report(config, args.out)
        return
    runtime = Runtime(gateway_bin=args.gateway_bin.resolve(), oracle_url=args.oracle_url)
    stop_at = time.monotonic() + args.stop_after_hours * 3600
    phase = run_pilot if args.command == "pilot" else run_confirm
    with httpx.Client(timeout=600, trust_env=False) as client:
        phase(client, config, runtime, args.out, stop_at)


if __name__ == "__main__":
    main()
