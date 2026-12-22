"""
Record which worker gets each turn of several interleaved conversations.

Runs the gateway once per strategy against two stub workers that share a fixed
reply, and writes one row per request. Requests are sent one at a time, so load
never matters, and both workers report the same memory pressure. The rows show
where requests go. They say nothing about speed.

    cargo build --locked --manifest-path crates/Cargo.toml -p stratum-gateway
    python3 benchmarks/harness/conversation_routing.py \
        --gateway crates/target/debug/stratum-gateway --out docs/figures/conversations.json
"""

from __future__ import annotations

import argparse
import json
import os
import random
import socket
import subprocess
import tempfile
import threading
import time
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

CONVERSATIONS = 8
TURNS = 8
STRATEGIES = ("round_robin", "semantic")
SIGNAL = {
    "kv_pressure": 0.0,
    "cache_hit_prob": 0.0,
    "predicted_latency_ms": 100.0,
    "sla_affinity": 0.5,
    "n_observations": 5,
    "cache_hit_prob_is_real": False,
    "latency_sla_signals_are_real": False,
}


class Stub(BaseHTTPRequestHandler):
    """Stands in for both workers and for the oracle."""

    def reply(self, body: dict[str, Any]) -> None:
        data = json.dumps(body).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self) -> None:
        workers = [{"worker_id": f"worker-{n}", **SIGNAL} for n in range(2)]
        self.reply({"workers": workers, "scrape_interval_s": 15.0})

    def do_POST(self) -> None:
        self.rfile.read(int(self.headers.get("Content-Length", 0)))
        self.reply({"response": "Noted.", "done": True})

    def log_message(self, format: str, *args: object) -> None:
        pass


def free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def post(url: str, body: dict[str, Any]) -> dict[str, Any]:
    request = urllib.request.Request(
        url, json.dumps(body).encode(), {"Content-Type": "application/json"}
    )
    with urllib.request.urlopen(request, timeout=10) as response:
        return dict(json.load(response))


def run(gateway: Path, strategy: str, order: list[int], stub_url: str, log: Path) -> list[str]:
    """Send every turn in `order` and return the worker chosen for each."""
    port = free_port()
    env = os.environ | {
        "STRATUM_ROUTING_STRATEGY": strategy,
        "STRATUM_GATEWAY_PORT": str(port),
        "STRATUM_EVENT_LOG_PATH": str(log),
        "STRATUM_CACHE_ORACLE_URL": stub_url,
        "STRATUM_WORKER_0_URL": stub_url,
        "STRATUM_WORKER_1_URL": stub_url,
    }
    process = subprocess.Popen([gateway], env=env, stdout=subprocess.DEVNULL)
    try:
        for _ in range(100):
            try:
                socket.create_connection(("127.0.0.1", port), timeout=1).close()
                break
            except OSError:
                time.sleep(0.1)
        time.sleep(3)  # the gateway polls the oracle every two seconds
        history: dict[int, list[dict[str, str]]] = {}
        chosen = []
        for conversation in order:
            messages = history.setdefault(conversation, [])
            turn = len(messages) // 2 + 1
            text = f"Conversation {conversation}, turn {turn}. " + "Please keep this in mind. " * 4
            messages.append({"role": "user", "content": text})
            reply = post(
                f"http://127.0.0.1:{port}/v1/chat/completions",
                {"model": "stub", "messages": messages, "max_tokens": 16},
            )
            if strategy == "semantic" and not reply["routing_reason"].startswith("semantic:"):
                raise SystemExit(f"scored routing never started: {reply['routing_reason']}")
            messages.append({"role": "assistant", "content": "Noted."})
            chosen.append(str(reply["routed_to_worker"]))
        return chosen
    finally:
        process.terminate()
        process.wait()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.strip().splitlines()[0])
    parser.add_argument("--gateway", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--seed", type=int, default=0)
    args = parser.parse_args()

    order = [c for c in range(CONVERSATIONS) for _ in range(TURNS)]
    random.Random(args.seed).shuffle(order)
    server = ThreadingHTTPServer(("127.0.0.1", 0), Stub)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    stub_url = f"http://127.0.0.1:{server.server_port}"
    with tempfile.TemporaryDirectory() as folder:
        workers = {
            s: run(args.gateway, s, order, stub_url, Path(folder) / f"{s}.redb") for s in STRATEGIES
        }
    rows = [
        {"conversation": c, **{s: workers[s][n] for s in STRATEGIES}} for n, c in enumerate(order)
    ]
    args.out.parent.mkdir(parents=True, exist_ok=True)
    lines = ",\n".join("  " + json.dumps(row) for row in rows)
    args.out.write_text(f'{{"seed": {args.seed}, "requests": [\n{lines}\n]}}\n')


if __name__ == "__main__":
    main()
