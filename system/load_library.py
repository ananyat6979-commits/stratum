"""Upload every Markdown file under a folder to DocMind and wait until it is searchable."""

from __future__ import annotations

import json
import os
import sys
import time
import urllib.request
import uuid
from pathlib import Path

API = os.environ["DOCMIND_API_URL"]
KEY = os.environ.get("DOCMIND_KEY", "local-demo-key")
TIMEOUT_SECONDS = 300


def call(path: str, data: bytes | None = None, content_type: str = "") -> dict[str, str]:
    headers = {"X-API-Key": KEY}
    if data is not None:
        headers["Content-Type"] = content_type
    request = urllib.request.Request(API + path, data=data, headers=headers)
    with urllib.request.urlopen(request, timeout=60) as response:
        return json.load(response)


def upload(path: Path) -> str:
    boundary = uuid.uuid4().hex
    body = (
        f'--{boundary}\r\nContent-Disposition: form-data; name="file"; '
        f'filename="{path.name}"\r\nContent-Type: text/markdown\r\n\r\n'
    ).encode()
    body += path.read_bytes() + f"\r\n--{boundary}--\r\n".encode()
    job = call(
        "/uploads/jobs?expected_language=en", body, f"multipart/form-data; boundary={boundary}"
    )
    return job["job_id"]


def main() -> None:
    deadline = time.monotonic() + TIMEOUT_SECONDS
    documents = sorted(p for p in Path(sys.argv[1]).rglob("*.md") if p.stat().st_size)
    for document in documents:
        job = upload(document)
        while (state := call(f"/ingest/jobs/{job}"))["status"] in ("queued", "running"):
            if time.monotonic() > deadline:
                raise SystemExit(f"{document.name} was not ready after {TIMEOUT_SECONDS} s")
            time.sleep(0.5)
        if state["status"] != "completed":
            raise SystemExit(f"{document.name}: {state.get('error')}")
        print(f"loaded {document.name}", flush=True)
    print(f"{len(documents)} documents are searchable")


if __name__ == "__main__":
    main()
