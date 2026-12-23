"""An Ollama-shaped worker that takes a fixed time per request and runs no model.

It copies three behaviours that matter under load: a fixed number of slots with
requests queueing for them, a slot freed as soon as the caller hangs up, and
503 once the queue is full. Its answers quote the first passage of DocMind's
prompt, so DocMind's quote checks run for real.

`POST /control {"seconds": 5}` changes the speed while it runs.
"""

from __future__ import annotations

import argparse
import json
import select
import socket
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

QUEUE_LIMIT = 512  # Ollama's OLLAMA_MAX_QUEUE default
POLL_SECONDS = 0.005


class Worker(ThreadingHTTPServer):
    daemon_threads = True
    request_queue_size = 1024

    def __init__(self, port: int, seconds: float, slots: int) -> None:
        super().__init__(("0.0.0.0", port), Handler)
        self.seconds = seconds
        self.slots = threading.Semaphore(slots)
        self.waiting = 0
        self.lock = threading.Lock()


def hung_up(connection: socket.socket) -> bool:
    readable, _, _ = select.select([connection], [], [], 0)
    return bool(readable) and connection.recv(1, socket.MSG_PEEK) == b""


def answer(prompt: str) -> str:
    """The structured reply DocMind asks for, or plain text for anyone else."""
    try:
        passage = json.loads(prompt)["untrusted_evidence"][0]
    except (ValueError, KeyError, IndexError, TypeError):
        return "stand-in reply"
    quote = passage["text"][:120].strip()
    evidence = [{"chunk_id": passage["chunk_id"], "quote": quote}]
    return json.dumps(
        {
            "abstained": False,
            "short_answer": quote,
            "claims": [{"text": quote, "evidence": evidence}],
        }
    )


class Handler(BaseHTTPRequestHandler):
    server: Worker
    protocol_version = "HTTP/1.1"

    def do_GET(self) -> None:
        self.reply(200, {"version": "stand-in"})

    def do_POST(self) -> None:
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.path == "/control":
            self.server.seconds = float(body["seconds"])
            self.reply(200, {"seconds": self.server.seconds})
            return
        with self.server.lock:
            full = self.server.waiting >= QUEUE_LIMIT
            self.server.waiting += not full
        if full:
            self.reply(503, {"error": "server busy, please try again"})
            return
        try:
            served = self.generate()
        finally:
            with self.server.lock:
                self.server.waiting -= 1
        if not served:
            self.close_connection = True
            return
        text = answer(body["prompt"])
        report = {
            "prompt_eval_count": len(body["prompt"]) // 4,
            "eval_count": len(text) // 4,
            "eval_duration": int(self.server.seconds * 1e9),
        }
        self.reply(200, {"model": body["model"], "response": text, "done": True, **report})

    def generate(self) -> bool:
        """Wait for a slot, then hold it. False if the caller left first."""
        while not self.server.slots.acquire(timeout=0.05):
            if hung_up(self.connection):
                return False
        try:
            started = time.monotonic()
            while time.monotonic() - started < self.server.seconds:
                if hung_up(self.connection):
                    return False
                time.sleep(POLL_SECONDS)
            return True
        finally:
            self.server.slots.release()

    def reply(self, status: int, value: dict[str, object]) -> None:
        content = json.dumps(value).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(content)))
        self.end_headers()
        self.wfile.write(content)

    def log_message(self, format: str, *args: object) -> None:
        pass


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", type=int, default=11434)
    parser.add_argument("--seconds", type=float, default=0.5)
    parser.add_argument("--slots", type=int, default=4)
    args = parser.parse_args()
    Worker(args.port, args.seconds, args.slots).serve_forever()


if __name__ == "__main__":
    main()
