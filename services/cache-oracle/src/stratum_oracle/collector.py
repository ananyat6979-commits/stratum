"""
Prometheus metrics collector for vLLM/Ollama KV block table utilization.

Scrapes the worker's /metrics endpoint and extracts KV cache utilization.
Feeds the extracted values into KvPressurePredictor instances.

METRIC DISCOVERY
================
vLLM exposes:
  vllm:kv_cache_usage_perc: fraction of KV cache blocks in use
  vllm:gpu_cache_usage_perc: the same value under its older name
  vllm:num_preemptions_total: cumulative preemptions (eviction indicator)

Ollama (our Phase 2/3 backend) does not expose KV cache metrics natively.
For Ollama workers, we use a synthetic utilization estimate based on
response latency relative to baseline (higher latency ≈ higher cache pressure).
This is a proxy, not a direct measurement. Documented as a known limitation.

SCRAPE INTERVAL
===============
Default: 15 seconds (matching Prometheus default).
The predictor's horizon calibration assumes this interval.
If you change SCRAPE_INTERVAL_S, update predictor.py accordingly.
"""

from __future__ import annotations

import asyncio
import logging
import math
import time
from dataclasses import dataclass
from typing import Optional

import httpx

from .predictor import KvPressurePredictor

logger = logging.getLogger(__name__)

SCRAPE_INTERVAL_S = 15
SCRAPE_TIMEOUT_S = 5.0
METRIC_NAMES_VLLM = ("vllm:kv_cache_usage_perc", "vllm:gpu_cache_usage_perc")

# Pressure reported while a worker cannot be measured. 0.0 would make a broken
# worker look like the best choice.
PRESSURE_ON_SCRAPE_FAILURE = 1.0



@dataclass
class WorkerMetrics:
    """Latest scraped metrics for a single worker."""
    worker_id: str
    address: str
    kv_utilization: float          # [0.0, 1.0]
    predicted_utilization: float   # [0.0, 1.0]: 100ms ahead
    last_scrape_time: float        # Unix timestamp
    scrape_success: bool
    backend_type: str              # "vllm" | "ollama"


class MetricsCollector:
    """
    Async metrics collector. One instance manages all workers.

    Usage:
        collector = MetricsCollector()
        collector.register_worker("worker-0", "http://127.0.0.1:11434", "ollama")
        await collector.start()   # begins background scrape loop
        metrics = collector.get_metrics("worker-0")
    """

    def __init__(self, scrape_interval_s: float = SCRAPE_INTERVAL_S):
        self._scrape_interval_s = scrape_interval_s
        self._predictors: dict[str, KvPressurePredictor] = {}
        self._metrics: dict[str, WorkerMetrics] = {}
        self._worker_addresses: dict[str, tuple[str, str]] = {}  # id -> (address, backend_type)
        self._running = False
        self._task: Optional[asyncio.Task] = None

    def register_worker(
        self,
        worker_id: str,
        address: str,
        backend_type: str = "ollama",
    ) -> None:
        """Register a worker for metric collection."""
        self._worker_addresses[worker_id] = (address, backend_type)
        self._predictors[worker_id] = KvPressurePredictor()
        logger.info("Registered worker %s (%s) at %s", worker_id, backend_type, address)

    def deregister_worker(self, worker_id: str) -> None:
        self._worker_addresses.pop(worker_id, None)
        self._predictors.pop(worker_id, None)
        self._metrics.pop(worker_id, None)

    async def start(self) -> None:
        """Start the background scrape loop."""
        self._running = True
        self._task = asyncio.create_task(self._scrape_loop())
        logger.info(
            "MetricsCollector started, scrape interval=%ds",
            self._scrape_interval_s,
        )

    async def stop(self) -> None:
        """Stop the background scrape loop."""
        self._running = False
        if self._task:
            self._task.cancel()
            try:
                await self._task
            except asyncio.CancelledError:
                pass

    def get_metrics(self, worker_id: str) -> Optional[WorkerMetrics]:
        """Get the latest metrics for a worker. Returns None if not yet scraped."""
        return self._metrics.get(worker_id)

    def get_predicted_pressure(self, worker_id: str) -> float:
        """
        Get the predicted KV pressure for a worker.

        Returns 0.0 (no pressure assumed) if the worker hasn't been
        scraped yet or if the predictor isn't warmed up.
        This is the safe default: it prevents over-steering away from
        workers before we have data.
        """
        predictor = self._predictors.get(worker_id)
        if predictor is None or not predictor.is_warmed_up:
            return 0.0
        return predictor.predict()

    async def _scrape_loop(self) -> None:
        """Background loop: scrape all workers every scrape_interval_s seconds."""
        async with httpx.AsyncClient(timeout=SCRAPE_TIMEOUT_S) as client:
            while self._running:
                await self._scrape_all(client)
                await asyncio.sleep(self._scrape_interval_s)

    async def _scrape_all(self, client: httpx.AsyncClient) -> None:
        tasks = [
            self._scrape_worker(client, worker_id, address, backend_type)
            for worker_id, (address, backend_type) in self._worker_addresses.items()
        ]
        if tasks:
            await asyncio.gather(*tasks, return_exceptions=True)

    async def _scrape_worker(
        self,
        client: httpx.AsyncClient,
        worker_id: str,
        address: str,
        backend_type: str,
    ) -> None:
        try:
            utilization = await self._fetch_utilization(client, address, backend_type)
        except (httpx.HTTPError, httpx.InvalidURL, ValueError, TypeError, AttributeError) as e:
            # Network failure, bad status, or a body in an unexpected shape.
            logger.warning("Scrape failed for %s at %s: %s", worker_id, address, e)
            utilization = None

        # The worker may have been deregistered or replaced during the request.
        predictor = self._predictors.get(worker_id)
        if predictor is None or self._worker_addresses.get(worker_id) != (address, backend_type):
            return

        if utilization is None:
            # A failure is not a measurement. Feeding it to the predictor would
            # count toward warm-up and distort the level after recovery.
            measured = predicted = PRESSURE_ON_SCRAPE_FAILURE
        else:
            predictor.update(utilization)
            measured, predicted = utilization, predictor.predict()

        self._metrics[worker_id] = WorkerMetrics(
            worker_id=worker_id,
            address=address,
            kv_utilization=measured,
            predicted_utilization=predicted,
            last_scrape_time=time.time(),
            scrape_success=utilization is not None,
            backend_type=backend_type,
        )

    async def _fetch_utilization(
        self,
        client: httpx.AsyncClient,
        address: str,
        backend_type: str,
    ) -> Optional[float]:
        """
        Return the measured utilization, or None if the worker answered
        without a usable value. Request errors propagate to _scrape_worker.
        """
        if backend_type == "vllm":
            return await self._fetch_vllm_utilization(client, address)
        else:
            return await self._fetch_ollama_utilization(client, address)

    async def _fetch_vllm_utilization(
        self,
        client: httpx.AsyncClient,
        address: str,
    ) -> Optional[float]:
        """
        Parse vLLM's Prometheus /metrics endpoint.

        One server can report several engines. The fullest one is returned.
        """
        response = await client.get(f"{address}/metrics")
        response.raise_for_status()

        readings = [
            float(line.split()[-1])
            for line in response.text.splitlines()
            if line.partition("{")[0].split(" ")[0] in METRIC_NAMES_VLLM
        ]
        if not readings or not all(math.isfinite(r) for r in readings):
            logger.warning("No usable KV cache metric at %s", address)
            return None
        return max(readings)

    async def _fetch_ollama_utilization(
        self,
        client: httpx.AsyncClient,
        address: str,
    ) -> float:
        """
        Estimate KV utilization from Ollama's /api/ps endpoint.

        Ollama does not expose KV cache metrics directly. We use the
        ratio of in-use model memory to total model memory as a proxy.
        This correlates with KV cache pressure but is not equivalent.

        Returns 0.0 only when Ollama responded successfully and reports
        zero loaded models. This is a real, legitimate zero: the worker
        is idle, not broken. Any failure raises.
        """
        response = await client.get(f"{address}/api/ps")
        response.raise_for_status()
        models = response.json().get("models", [])
        if not models:
            return 0.0
        # Sum size_vram across every currently loaded model, not
        # just one. Multiple models can be resident in Ollama at
        # once, and pressure should reflect total VRAM committed,
        # not an arbitrary single model's share of it.
        max_vram_bytes = 8 * 1024 * 1024 * 1024
        total_vram = sum(m.get("size_vram", 0) for m in models)
        return min(1.0, total_vram / max_vram_bytes)
