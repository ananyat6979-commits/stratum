"""Tests for the open-loop load generator."""

import asyncio
import math

import httpx
import pytest

from coordinated_omission import LoadConfig, poisson_arrivals, run_load_async


def config(**overrides) -> LoadConfig:
    values = dict(
        target_url="http://test/",
        request_body="{}",
        arrival_rate_rps=200.0,
        duration_seconds=2,
        warmup_seconds=0,
    )
    return LoadConfig(**{**values, **overrides})


def test_arrivals_follow_a_poisson_process():
    arrivals = poisson_arrivals(rate_rps=50.0, duration_s=2_000.0, seed=1)
    gaps = [b - a for a, b in zip([0.0] + arrivals, arrivals)]
    mean = sum(gaps) / len(gaps)
    deviation = math.sqrt(sum((g - mean) ** 2 for g in gaps) / len(gaps))
    assert mean == pytest.approx(1 / 50, rel=0.02)
    # Exponential gaps have equal mean and deviation. Even spacing gives zero.
    assert deviation == pytest.approx(mean, rel=0.02)
    # An exponential gap exceeds its mean with probability 1/e.
    assert sum(g > mean for g in gaps) / len(gaps) == pytest.approx(math.exp(-1), abs=0.01)


def test_a_seed_reproduces_the_schedule():
    assert poisson_arrivals(20.0, 10.0, seed=7) == poisson_arrivals(20.0, 10.0, seed=7)
    assert poisson_arrivals(20.0, 10.0, seed=7) != poisson_arrivals(20.0, 10.0, seed=8)


def test_a_stall_is_measured_once_by_each_request_that_arrives_during_it():
    stall_from, stall_to = 0.5, 1.0
    load = config()

    async def go():
        loop = asyncio.get_running_loop()
        start = loop.time()

        async def handler(request: httpx.Request) -> httpx.Response:
            elapsed = loop.time() - start
            if stall_from <= elapsed < stall_to:
                await asyncio.sleep(stall_to - elapsed)
            return httpx.Response(200)

        return await run_load_async(load, transport=httpx.MockTransport(handler))

    result = asyncio.run(go())
    arrivals = poisson_arrivals(load.arrival_rate_rps, load.duration_seconds, load.arrival_seed)
    expected = sorted(1000 * (stall_to - a) if stall_from <= a < stall_to else 0 for a in arrivals)
    measured = sorted(result.latencies_ms)

    assert len(measured) == len(arrivals)
    for quantile in (0.5, 0.8, 0.9, 0.99):
        index = int(quantile * len(arrivals))
        assert measured[index] == pytest.approx(expected[index], abs=60)


def test_slow_replies_do_not_delay_later_requests():
    async def handler(request: httpx.Request) -> httpx.Response:
        await asyncio.sleep(0.2)
        return httpx.Response(200)

    load = config(arrival_rate_rps=100.0, duration_seconds=1)
    result = asyncio.run(run_load_async(load, transport=httpx.MockTransport(handler)))
    # Sent one at a time, only five would fit and the rest would queue.
    assert result.n_success > 60
    assert max(result.latencies_ms) < 400


def test_warmup_is_excluded_and_failures_count_as_errors():
    def handler(request: httpx.Request) -> httpx.Response:
        raise httpx.ConnectError("refused", request=request)

    load = config(warmup_seconds=1, duration_seconds=1)
    result = asyncio.run(run_load_async(load, transport=httpx.MockTransport(handler)))
    scheduled = poisson_arrivals(200.0, 2.0, load.arrival_seed)
    assert result.n_requests_sent == sum(a >= 1.0 for a in scheduled)
    assert result.error_rate == 1.0
    assert result.latencies_ms == []
