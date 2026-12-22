"""
Tests for collector.py: what a scrape reports when it works and when it fails.

httpx.MockTransport stands in for the workers. See ADR-010 for why a failed
scrape must never look like an idle worker.
"""

import asyncio

import httpx
import pytest

from stratum_oracle.collector import MetricsCollector


def run(coro):
    """Run an async test body without requiring pytest-asyncio, which
    is not a declared dependency of this project."""
    return asyncio.run(coro)


def _client_with_transport(transport: httpx.MockTransport) -> httpx.AsyncClient:
    return httpx.AsyncClient(transport=transport)


def test_connection_failure_is_recorded_as_high_pressure_not_zero():
    def handler(request: httpx.Request) -> httpx.Response:
        raise httpx.ConnectError("connection refused", request=request)

    async def body():
        collector = MetricsCollector()
        collector.register_worker("worker-0", "http://fake-ollama:11434", "ollama")
        async with _client_with_transport(httpx.MockTransport(handler)) as client:
            await collector._scrape_worker(
                client, "worker-0", "http://fake-ollama:11434", "ollama"
            )
        return collector.get_metrics("worker-0")

    metrics = run(body())

    assert metrics is not None, "a metrics entry must be recorded even on the first-ever failed scrape"
    assert metrics.scrape_success is False, (
        "a connection failure must be marked as a failed scrape"
    )
    assert metrics.kv_utilization == 1.0, (
        "a failed scrape must be recorded as high pressure (1.0), not a "
        "clean 0.0 that is indistinguishable from a genuinely idle worker"
    )


def test_timeout_is_recorded_as_high_pressure_not_zero():
    def handler(request: httpx.Request) -> httpx.Response:
        raise httpx.TimeoutException("timed out", request=request)

    async def body():
        collector = MetricsCollector()
        collector.register_worker("worker-0", "http://fake-ollama:11434", "ollama")
        async with _client_with_transport(httpx.MockTransport(handler)) as client:
            await collector._scrape_worker(
                client, "worker-0", "http://fake-ollama:11434", "ollama"
            )
        return collector.get_metrics("worker-0")

    metrics = run(body())

    assert metrics.scrape_success is False
    assert metrics.kv_utilization == 1.0


def test_malformed_json_is_recorded_as_high_pressure_not_zero():
    def handler(request: httpx.Request) -> httpx.Response:
        return httpx.Response(200, content=b"not json at all {{{")

    async def body():
        collector = MetricsCollector()
        collector.register_worker("worker-0", "http://fake-ollama:11434", "ollama")
        async with _client_with_transport(httpx.MockTransport(handler)) as client:
            await collector._scrape_worker(
                client, "worker-0", "http://fake-ollama:11434", "ollama"
            )
        return collector.get_metrics("worker-0")

    metrics = run(body())

    assert metrics.scrape_success is False
    assert metrics.kv_utilization == 1.0


def test_http_500_is_recorded_as_high_pressure_not_zero():
    def handler(request: httpx.Request) -> httpx.Response:
        return httpx.Response(500, content=b"internal server error")

    async def body():
        collector = MetricsCollector()
        collector.register_worker("worker-0", "http://fake-ollama:11434", "ollama")
        async with _client_with_transport(httpx.MockTransport(handler)) as client:
            await collector._scrape_worker(
                client, "worker-0", "http://fake-ollama:11434", "ollama"
            )
        return collector.get_metrics("worker-0")

    metrics = run(body())

    assert metrics.scrape_success is False
    assert metrics.kv_utilization == 1.0


def test_genuinely_idle_worker_still_reports_a_real_zero():
    """
    The critical distinction this fix must preserve in both
    directions: a REAL idle worker (successful scrape, zero models
    loaded) must still report scrape_success=True and kv_utilization
    0.0. The fix must not turn every 0.0 into a failure; it must only
    stop treating failures as a 0.0.
    """

    def handler(request: httpx.Request) -> httpx.Response:
        return httpx.Response(200, json={"models": []})

    async def body():
        collector = MetricsCollector()
        collector.register_worker("worker-0", "http://fake-ollama:11434", "ollama")
        async with _client_with_transport(httpx.MockTransport(handler)) as client:
            await collector._scrape_worker(
                client, "worker-0", "http://fake-ollama:11434", "ollama"
            )
        return collector.get_metrics("worker-0")

    metrics = run(body())

    assert metrics.scrape_success is True
    assert metrics.kv_utilization == 0.0


def test_loaded_model_reports_real_nonzero_utilization():
    def handler(request: httpx.Request) -> httpx.Response:
        return httpx.Response(
            200,
            json={"models": [{"name": "llama3", "size_vram": 4 * 1024 * 1024 * 1024}]},
        )

    async def body():
        collector = MetricsCollector()
        collector.register_worker("worker-0", "http://fake-ollama:11434", "ollama")
        async with _client_with_transport(httpx.MockTransport(handler)) as client:
            await collector._scrape_worker(
                client, "worker-0", "http://fake-ollama:11434", "ollama"
            )
        return collector.get_metrics("worker-0")

    metrics = run(body())

    assert metrics.scrape_success is True
    # 4GB / 8GB conservative max = 0.5
    assert metrics.kv_utilization == pytest.approx(0.5)


def test_multiple_loaded_models_sum_vram_not_just_the_first():
    """
    Regression test for the stale comment bug found alongside the main
    fix: the code already summed size_vram across all loaded models,
    but the comment claimed it only used the first model. This test
    pins down the real, correct behavior (sum across all models) so a
    future edit cannot silently narrow it to match the old, incorrect
    comment.
    """

    def handler(request: httpx.Request) -> httpx.Response:
        return httpx.Response(
            200,
            json={
                "models": [
                    {"name": "llama3", "size_vram": 2 * 1024 * 1024 * 1024},
                    {"name": "mistral", "size_vram": 2 * 1024 * 1024 * 1024},
                ]
            },
        )

    async def body():
        collector = MetricsCollector()
        collector.register_worker("worker-0", "http://fake-ollama:11434", "ollama")
        async with _client_with_transport(httpx.MockTransport(handler)) as client:
            await collector._scrape_worker(
                client, "worker-0", "http://fake-ollama:11434", "ollama"
            )
        return collector.get_metrics("worker-0")

    metrics = run(body())

    # (2GB + 2GB) / 8GB conservative max = 0.5, not 2GB / 8GB = 0.25
    # (which is what "only the first model" would have produced)
    assert metrics.kv_utilization == pytest.approx(0.5)


def test_failure_followed_by_recovery_reports_real_reading_again():
    """
    A worker that fails once and then recovers must go back to
    reporting real, honest readings, the high-pressure fallback must
    not stick permanently after a single failure.
    """
    call_count = {"n": 0}

    def handler(request: httpx.Request) -> httpx.Response:
        call_count["n"] += 1
        if call_count["n"] == 1:
            raise httpx.ConnectError("connection refused", request=request)
        return httpx.Response(200, json={"models": []})

    async def body():
        collector = MetricsCollector()
        collector.register_worker("worker-0", "http://fake-ollama:11434", "ollama")
        async with _client_with_transport(httpx.MockTransport(handler)) as client:
            await collector._scrape_worker(
                client, "worker-0", "http://fake-ollama:11434", "ollama"
            )
            first = collector.get_metrics("worker-0")
            await collector._scrape_worker(
                client, "worker-0", "http://fake-ollama:11434", "ollama"
            )
            second = collector.get_metrics("worker-0")
        return first, second

    first, second = run(body())

    assert first.scrape_success is False
    assert first.kv_utilization == 1.0
    assert second.scrape_success is True
    assert second.kv_utilization == 0.0


def scrape_vllm(body: str, times: int = 1):
    """Scrape a fake vLLM worker and return its metrics and predictor."""

    async def go():
        collector = MetricsCollector()
        collector.register_worker("worker-0", "http://fake-vllm:8000", "vllm")
        transport = httpx.MockTransport(lambda request: httpx.Response(200, text=body))
        async with _client_with_transport(transport) as client:
            for _ in range(times):
                await collector._scrape_all(client)
        return collector.get_metrics("worker-0"), collector._predictors["worker-0"]

    return run(go())


@pytest.mark.parametrize("name", ["vllm:kv_cache_usage_perc", "vllm:gpu_cache_usage_perc"])
def test_both_vllm_metric_names_are_read(name):
    body = (
        f"# TYPE {name} gauge\n"
        f'{name}{{engine="0",model_name="m"}} 0.25\n'
        f'{name}{{engine="1",model_name="m"}} 0.97\n'
        "vllm:num_requests_running 3.0\n"
    )
    metrics, predictor = scrape_vllm(body)
    assert metrics.scrape_success is True
    assert metrics.kv_utilization == pytest.approx(0.97)
    assert predictor.n_observations == 1


@pytest.mark.parametrize(
    "body",
    [
        "vllm:num_requests_running 3.0\n",
        "vllm:kv_cache_usage_perc_created 1.7e9\n",
        "vllm:kv_cache_usage_perc NaN\n",
        "vllm:kv_cache_usage_perc not-a-number\n",
        "",
    ],
)
def test_missing_or_unusable_vllm_metric_is_a_failed_scrape(body):
    metrics, predictor = scrape_vllm(body)
    assert metrics.scrape_success is False
    assert metrics.kv_utilization == 1.0
    assert predictor.n_observations == 0


@pytest.mark.parametrize("backend", ["ollama", "vllm"])
def test_an_unreachable_worker_reports_high_pressure_and_never_warms_up(backend):
    def refuse(request: httpx.Request) -> httpx.Response:
        raise httpx.ConnectError("connection refused", request=request)

    async def go():
        collector = MetricsCollector()
        collector.register_worker("worker-0", "http://down", backend)
        async with _client_with_transport(httpx.MockTransport(refuse)) as client:
            for _ in range(6):
                await collector._scrape_all(client)
        return collector.get_metrics("worker-0"), collector._predictors["worker-0"]

    metrics, predictor = run(go())
    assert metrics.predicted_utilization == 1.0
    assert predictor.is_warmed_up is False


def test_an_outage_does_not_distort_the_prediction_after_recovery():
    up = {"value": True}

    def handler(request: httpx.Request) -> httpx.Response:
        if not up["value"]:
            return httpx.Response(503)
        return httpx.Response(200, text="vllm:kv_cache_usage_perc 0.2\n")

    async def go():
        collector = MetricsCollector()
        collector.register_worker("worker-0", "http://fake-vllm:8000", "vllm")
        readings = []
        async with _client_with_transport(httpx.MockTransport(handler)) as client:
            for up["value"] in [True] * 5 + [False] * 5 + [True]:
                await collector._scrape_all(client)
                readings.append(collector.get_metrics("worker-0").predicted_utilization)
        return readings

    readings = run(go())
    assert readings[5:10] == [1.0] * 5
    assert readings[-1] == pytest.approx(0.2)
