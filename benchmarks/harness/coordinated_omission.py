"""
Open-loop HTTP load generator that avoids coordinated omission.

A closed-loop generator waits for each reply before sending the next request.
When the server stalls, it stops sending, so the requests that would have
suffered most are never measured (Tene 2015).

This generator draws Poisson arrival times in advance and sends each request at
its own time, whether or not earlier ones have finished. Latency runs from the
scheduled arrival to the end of the reply. A stall is therefore seen by every
request that arrives during it, and no synthetic samples are added. Adding them
here would count each stall twice.

Failed requests, including timeouts, are excluded from the latencies and counted
in the error rate. Read the two together: a high error rate makes the latencies
look better than the service was.

Reference: Tene, G. (2015). "How NOT to measure latency."
https://www.infoq.com/presentations/latency-pitfalls
"""

from __future__ import annotations

import asyncio
import platform
import random
import socket
import time
from dataclasses import dataclass, field
from typing import Optional

import httpx

LATENCY_METHOD = "open_loop_from_scheduled_arrival"


@dataclass
class RawMeasurement:
    """A single HTTP request measurement.

    intended_issue_time_s: when the Poisson schedule called for the request.
    actual_response_time_s: when the response actually completed.
    status_code: HTTP response status.
    error: if set, the request failed with this message (no status_code).
    expected_status_codes: if set, overrides the default is_success check
        so a benchmark can deliberately measure a non-2xx outcome (e.g.
        dispatch-failure latency, where every response is a legitimate,
        expected 502).
    """

    intended_issue_time_s: float
    actual_response_time_s: float
    status_code: Optional[int]
    error: Optional[str] = None
    expected_status_codes: Optional[set[int]] = None

    @property
    def observed_latency_ms(self) -> float:
        """Time from the scheduled arrival to the end of the reply."""
        return (self.actual_response_time_s - self.intended_issue_time_s) * 1000.0

    @property
    def is_success(self) -> bool:
        """
        True if this measurement should be included in latency statistics.

        Default: any status code < 500 (standard "not a server error").
        Overridden per-scenario via LoadConfig.expected_status_codes when
        a benchmark is deliberately measuring a non-2xx outcome (e.g.
        dispatch-failure latency, where every response is a legitimate,
        expected 502, see gateway_dispatch_round_robin_baseline.yaml).
        """
        if self.status_code is None:
            return False
        if self.expected_status_codes is not None:
            return self.status_code in self.expected_status_codes
        return self.status_code < 500


@dataclass
class LoadResult:
    """All measurements from a single load generation run, without warmup."""

    config: "LoadConfig"
    raw_measurements: list[RawMeasurement] = field(default_factory=list)
    start_wall_time: float = 0.0
    end_wall_time: float = 0.0

    @property
    def latencies_ms(self) -> list[float]:
        """Latencies of the successful requests, used for all statistics."""
        return [m.observed_latency_ms for m in self.raw_measurements if m.is_success]

    @property
    def duration_s(self) -> float:
        return self.end_wall_time - self.start_wall_time

    @property
    def n_requests_sent(self) -> int:
        return len(self.raw_measurements)

    @property
    def n_success(self) -> int:
        return sum(1 for m in self.raw_measurements if m.is_success)

    @property
    def error_rate(self) -> float:
        if not self.raw_measurements:
            return 0.0
        return 1.0 - self.n_success / self.n_requests_sent

    @property
    def actual_rps(self) -> float:
        return self.n_requests_sent / self.config.duration_seconds


@dataclass
class LoadConfig:
    """Fully specifies a single load generation run.

    Every field that affects results is captured here so the config
    can be committed alongside benchmark results for reproduction.
    """

    target_url: str
    request_body: str
    arrival_rate_rps: float
    duration_seconds: int
    warmup_seconds: int
    auth_header: Optional[str] = None
    content_type: str = "application/json"
    timeout_s: float = 10.0
    expected_status_codes: Optional[set[int]] = None
    arrival_seed: int = 0
    # Derived/populated automatically at run time
    hostname: str = field(default_factory=socket.gethostname)
    os_platform: str = field(default_factory=platform.platform)
    python_version: str = field(default_factory=platform.python_version)


def poisson_arrivals(rate_rps: float, duration_s: float, seed: int) -> list[float]:
    """Arrival offsets in seconds, with exponentially distributed gaps."""
    rng = random.Random(seed)
    arrivals: list[float] = []
    offset = rng.expovariate(rate_rps)
    while offset < duration_s:
        arrivals.append(offset)
        offset += rng.expovariate(rate_rps)
    return arrivals


async def run_load_async(
    config: LoadConfig, transport: Optional[httpx.AsyncBaseTransport] = None
) -> LoadResult:
    """Send the whole schedule and wait for every reply or timeout."""
    result = LoadResult(config=config)
    headers = {"content-type": config.content_type}
    if config.auth_header:
        headers["authorization"] = config.auth_header

    arrivals = poisson_arrivals(
        config.arrival_rate_rps,
        config.warmup_seconds + config.duration_seconds,
        config.arrival_seed,
    )
    # A pool limit would make requests wait inside the generator.
    limits = httpx.Limits(max_connections=None)

    async with httpx.AsyncClient(
        timeout=config.timeout_s, limits=limits, transport=transport
    ) as client:

        async def send(intended: float) -> RawMeasurement:
            await asyncio.sleep(intended - time.monotonic())
            status_code: Optional[int] = None
            error: Optional[str] = None
            try:
                response = await client.post(
                    config.target_url, content=config.request_body, headers=headers
                )
                status_code = response.status_code
            except httpx.HTTPError as e:
                error = f"{type(e).__name__}: {e}"
            return RawMeasurement(
                intended_issue_time_s=intended,
                actual_response_time_s=time.monotonic(),
                status_code=status_code,
                error=error,
                expected_status_codes=config.expected_status_codes,
            )

        result.start_wall_time = time.monotonic()
        measurements = await asyncio.gather(
            *(send(result.start_wall_time + offset) for offset in arrivals)
        )
        result.end_wall_time = time.monotonic()

    warmup_end = result.start_wall_time + config.warmup_seconds
    warmup = [m for m in measurements if m.intended_issue_time_s < warmup_end]
    result.raw_measurements = list(measurements[len(warmup) :])
    print(
        f"  Warmup: {len(warmup)} requests, {sum(m.is_success for m in warmup)} succeeded "
        f"({config.warmup_seconds}s excluded from results)"
    )
    return result


def run_load(config: LoadConfig) -> LoadResult:
    """Run a load generation session in a new event loop."""
    return asyncio.run(run_load_async(config))
