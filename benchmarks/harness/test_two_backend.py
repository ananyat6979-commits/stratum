"""Tests against fake workers that keep recent prompts in a few LRU slots."""

from __future__ import annotations

import json
import os
import subprocess
import sys
import threading
import time
from collections import OrderedDict
from collections.abc import Iterator
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

import httpx
import numpy as np
import pytest

import two_backend as tb

COLD_S = 0.12
WARM_S = 0.02


class SlotCache:
    """Prompts a server has cached, identified by their first 200 characters."""

    def __init__(self, slots: int) -> None:
        self.slots = slots
        self.entries: OrderedDict[str, None] = OrderedDict()
        self.loaded = True
        self.lock = threading.Lock()

    def use(self, prompt: str) -> bool:
        key = prompt[:200]
        with self.lock:
            hit = key in self.entries
            self.entries[key] = None
            self.entries.move_to_end(key)
            if len(self.entries) > self.slots:
                self.entries.popitem(last=False)
        return hit


class FakeOllama(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    cache: SlotCache

    def log_message(self, *args: Any) -> None:
        pass

    def reply(self, body: dict[str, Any]) -> None:
        data = json.dumps(body).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self) -> None:
        if self.path == "/api/ps":
            self.reply({"models": [{"size_vram": 2**31}] if self.cache.loaded else []})
        elif self.path == "/api/tags":
            self.reply({"models": [{"name": "fake", "digest": "abc"}]})
        else:
            self.reply({"version": "0"})

    def do_POST(self) -> None:
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if "prompt" not in body:
            self.cache.loaded = body["keep_alive"] != 0
            self.cache.entries.clear()
            self.reply({"done": True})
            return
        hit = self.cache.use(body["prompt"])
        time.sleep(WARM_S if hit else COLD_S)
        self.reply(
            {
                "response": "ok",
                "done": True,
                "prompt_eval_count": 100,
                "prompt_eval_cached_count": 95 if hit else 0,
                "prompt_eval_duration": 1,
                "eval_count": 1,
            }
        )


def serve(cache: SlotCache) -> str:
    handler = type("Handler", (FakeOllama,), {"cache": cache})
    server = ThreadingHTTPServer(("127.0.0.1", 0), handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return f"http://127.0.0.1:{server.server_port}"


@pytest.fixture
def client() -> Iterator[httpx.Client]:
    with httpx.Client(trust_env=False, timeout=30) as c:
        yield c


def config(workers: tuple[str, str], **changes: Any) -> tb.Config:
    return tb.Config(workers=workers, model="fake", prefix_words=200, **changes)


def test_same_seed_gives_same_requests_and_shared_prefixes_repeat() -> None:
    cfg = config(("a", "b"))
    requests = tb.build_requests(cfg, 5, seed=1)
    assert requests == tb.build_requests(cfg, 5, seed=1)
    assert requests != tb.build_requests(cfg, 5, seed=2)
    assert len({r.prompt[:200] for r in requests}) == cfg.prefixes
    assert len({r.prompt for r in requests}) == len(requests)


def test_unique_workload_never_repeats_a_prefix() -> None:
    requests = tb.build_requests(config(("a", "b"), workload="unique"), 5, seed=1)
    assert len({r.prompt[:200] for r in requests}) == len(requests)


def test_separate_caches_pass(client: httpx.Client) -> None:
    cfg = config((serve(SlotCache(4)), serve(SlotCache(4))))
    assert tb.check_separate_caches(client, cfg)["second_cold"] == 0


def test_two_addresses_of_one_cache_are_refused(client: httpx.Client) -> None:
    shared = SlotCache(4)
    with pytest.raises(SystemExit, match="share a cache"):
        tb.check_separate_caches(client, config((serve(shared), serve(shared))))


def test_equal_addresses_are_refused(client: httpx.Client) -> None:
    url = serve(SlotCache(4))
    with pytest.raises(SystemExit, match="same address"):
        tb.check_separate_caches(client, config((url, url + "/")))


def test_failed_requests_count_as_the_full_timeout() -> None:
    cfg = config(("a", "b"), warmup_s=0, timeout_s=10)
    ok = {"offset_s": 1, "status": 200, "latency_ms": 100.0, "worker": "worker-0"}
    ok |= {"prompt_tokens": 100, "cached_tokens": 50}
    failed = {"offset_s": 1, "status": 429, "latency_ms": 1.0}
    summary = tb.summarise(cfg, [ok, failed])
    assert summary["mean_ms"] == pytest.approx(5050)
    assert summary["failed"] == 1
    assert summary["cached_share"] == 0.5


def test_calibration_counts_both_workers_and_every_slot(client: httpx.Client) -> None:
    cfg = config((serve(SlotCache(4)), serve(SlotCache(4))))
    result = tb.calibrate(client, cfg)
    ideal = 2 * cfg.slots_per_worker / COLD_S
    assert 0.6 * ideal < result["cold_capacity_rps"] <= ideal
    assert result["rate_rps"] == pytest.approx(0.6 * result["cold_capacity_rps"])


def test_an_overloaded_pilot_is_refused(tmp_path: Path) -> None:
    fine = {"summary": {"requests": 100, "failed": 0}}
    bad = {"summary": {"requests": 100, "failed": 5}}
    tb.write_json(tmp_path / "pilot/pair_000.json", {"arms": {"round_robin": fine}})
    tb.check_not_overloaded(tmp_path)
    tb.write_json(tmp_path / "pilot/pair_001.json", {"arms": {"round_robin": bad}})
    with pytest.raises(SystemExit, match="lower --utilisation"):
        tb.check_not_overloaded(tmp_path)


def test_pairs_needed_reaches_the_promised_power() -> None:
    n = tb.pairs_needed(sd=1.0, effect=0.8, alpha=0.05, power=0.90)
    assert n == 19  # textbook value for d = 0.8
    draws = np.random.default_rng(0).normal(0.8, 1.0, size=(20_000, n))
    t = draws.mean(axis=1) / (draws.std(axis=1, ddof=1) / np.sqrt(n))
    assert np.mean(t > 2.101) == pytest.approx(0.90, abs=0.01)


def test_plan_ignores_the_size_of_the_pilot_effect() -> None:
    cfg = config(("a", "b"))
    noise = np.array([3.0, -2.0, 1.0, -4.0, 2.0, 0.0])
    means = np.column_stack([np.full(6, 100.0), 100.0 + noise])
    shifted = means - np.array([0.0, 40.0])
    calibration = {"rate_rps": 1.0}
    assert tb.make_plan(cfg, means, calibration) == tb.make_plan(cfg, shifted, calibration)


def test_analysis_finds_a_real_difference_and_not_noise() -> None:
    cfg = config(("a", "b"))
    rng = np.random.default_rng(1)
    base = rng.normal(1000, 200, 20)
    real = tb.analyse(cfg, np.column_stack([base, base - 100 + rng.normal(0, 20, 20)]))
    null = tb.analyse(cfg, np.column_stack([base, base + rng.normal(0, 20, 20)]))
    assert real["difference_ci_ms"][1] < 0
    assert null["difference_ci_ms"][0] < 0 < null["difference_ci_ms"][1]


def test_changed_settings_cannot_join_an_old_run(tmp_path: Path) -> None:
    tb.lock_config(tmp_path, config(("a", "b")))
    tb.lock_config(tmp_path, config(("a", "b")))
    with pytest.raises(SystemExit, match="other settings"):
        tb.lock_config(tmp_path, config(("a", "c")))


@pytest.mark.skipif("STRATUM_GATEWAY_BIN" not in os.environ, reason="needs a built gateway")
def test_real_gateway_wins_by_affinity_and_only_by_affinity(
    tmp_path: Path, client: httpx.Client
) -> None:
    oracle_port = tb.free_port()
    oracle_dir = Path(__file__).parents[2] / "services" / "cache-oracle"
    python = os.environ.get("STRATUM_ORACLE_PYTHON", sys.executable)
    oracle = subprocess.Popen(
        [python, "-m", "uvicorn", "stratum_oracle.api:app", "--port", str(oracle_port)],
        cwd=oracle_dir / "src",
    )
    runtime = tb.Runtime(
        Path(os.environ["STRATUM_GATEWAY_BIN"]), f"http://127.0.0.1:{oracle_port}"
    )
    gains = {}
    try:
        for workload in ("shared", "unique"):
            workers = (serve(SlotCache(4)), serve(SlotCache(4)))
            cfg = config(workers, workload=workload, warmup_s=3, measure_s=12)
            pair = tb.run_pair(client, cfg, runtime, rate_rps=10, seed=1)
            arms = {arm: pair["arms"][arm]["summary"] for arm in tb.ARMS}
            print(workload, arms)
            assert all(arm["failed"] == 0 for arm in arms.values())
            gains[workload] = arms["semantic"]["mean_ms"] / arms["round_robin"]["mean_ms"] - 1
    finally:
        oracle.terminate()
        oracle.wait()
    assert gains["shared"] < -0.2
    assert abs(gains["unique"]) < 0.1
