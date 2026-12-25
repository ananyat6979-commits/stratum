# /// script
# requires-python = ">=3.11"
# dependencies = ["httpx==0.28.1"]
# ///
"""Break the system in Kubernetes on purpose while questions arrive.

    uv run system/kubernetes/faults.py --rates 4 8 12 16 20 --step-seconds 40 --out faults.json

It works on the machines that start.sh makes, which are containers, and on those in AWS.
"""

from __future__ import annotations

import base64
import json
import os
import re
import ssl
import statistics
import subprocess
import sys
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
import bench  # noqa: E402
import httpx  # noqa: E402
from cluster_test import Action, Fault, main, run  # noqa: E402

VARIANT = HERE / os.environ.get("VARIANT", "stand-in")
KUBECTL = ("kubectl", "--namespace", "stratum")
MAIN_DATABASE = "cnpg.io/instanceRole=primary"
IN_AWS = os.environ.get("CLOUD") == "aws"


async def kubectl(*arguments: str) -> str:
    return await run(*KUBECTL, *arguments)


def get(*arguments: str) -> Any:
    found = subprocess.run(
        [*KUBECTL, "get", *arguments, "-o", "json"], capture_output=True, check=True
    )
    return json.loads(found.stdout)


async def everything_runs() -> None:
    """Wait until every machine is back and every part has all its copies."""
    await run("kubectl", "wait", "node", "--all", "--for=condition=Ready", "--timeout=5m")
    for part in ("statefulset/worker", "statefulset/gateway", "deployment/api"):
        await kubectl("rollout", "status", part, "--timeout=5m")
    await kubectl("wait", "cluster/database", "--for=condition=Ready", "--timeout=15m")


async def pods(selector: str = "", field: str = "metadata.name") -> list[str]:
    path = f"jsonpath={{range .items[*]}}{{.{field}}}{{'\\n'}}{{end}}"
    return (await kubectl("get", "pods", "--selector", selector, "-o", path)).splitlines()


def stop(selector: str) -> Action:
    """Stop one copy, with one second to end what it does. Kubernetes starts another one."""

    async def change() -> None:
        await kubectl("delete", "pod", (await pods(selector))[0], "--now", "--wait=false")

    return change


async def roll_out() -> None:
    """What a release does: every part gets a new version, all at the same time."""
    files = await run("kubectl", "kustomize", str(VARIANT))
    release = Path("/tmp/release.yaml")
    release.write_text(re.sub(r"( image: \S+)", r"\1-next", files))
    await kubectl("apply", "-f", str(release))


class Machine:
    """One machine is chosen when the fault begins: the one with the main database, or the
    busiest of the others."""

    def __init__(self, with_main_database: bool) -> None:
        self.with_main_database = with_main_database
        self.name = ""

    async def choose(self) -> None:
        main_one = (await pods(MAIN_DATABASE, "spec.nodeName"))[0]
        others = [name for name in await pods("app", "spec.nodeName") if name != main_one]
        self.name = main_one if self.with_main_database else max(others, key=others.count)
        held = await kubectl(
            *("get", "pods", "--field-selector", f"spec.nodeName={self.name}"),
            *("-o", "jsonpath={.items[*].metadata.name}"),
        )
        print(f"{self.name} runs {held}", flush=True)

    async def lose(self) -> None:
        """Without a warning, as when somebody pulls the plug."""
        await self.choose()
        if IN_AWS:
            machine = get("node", self.name)["spec"]["providerID"].split("/")[-1]
            command = ("aws", "ec2", "terminate-instances", "--skip-os-shutdown")
            await run(*command, "--instance-ids", machine)
        else:
            await run("docker", "kill", self.name)

    async def give_back(self) -> None:
        if not IN_AWS:  # which starts a new one by itself
            await run("docker", "start", self.name)

    async def empty(self) -> None:
        """What one does before an update of the machine itself."""
        await self.choose()
        keep = ("--ignore-daemonsets", "--delete-emptydir-data", "--timeout=10m")
        await run("kubectl", "drain", self.name, *keep)

    async def use_again(self) -> None:
        await run("kubectl", "uncordon", self.name)


def machine_faults() -> dict[str, Fault]:
    emptied, lost, lost_main = Machine(True), Machine(False), Machine(True)
    return {
        "machine_emptied": Fault(emptied.empty, emptied.use_again, 240.0),
        "machine_lost": Fault(lost.lose, lost.give_back, 180.0),
        "main_database_machine_lost": Fault(lost_main.lose, lost_main.give_back, 240.0),
    }


FAULTS = {
    "worker_stopped": Fault(stop("app=worker")),
    "gateway_stopped": Fault(stop("app=gateway")),
    "api_copy_stopped": Fault(stop("app=api")),
    "database_stopped": Fault(stop(MAIN_DATABASE)),
    "new_version": Fault(roll_out, watched_seconds=300.0),
    **machine_faults(),
}


def round_trip_ms() -> float:
    """How far away the API is: half of its health checks come back faster than this."""
    with httpx.Client(base_url=bench.API, verify=bench.TLS, trust_env=False) as client:
        client.get("/health")  # opens the connection
        times = [client.get("/health").elapsed.total_seconds() for _ in range(21)]
    return round(1000 * statistics.median(times), 1)


def setup() -> dict[str, Any]:
    nodes = get("nodes", "--selector", "!node-role.kubernetes.io/control-plane")["items"]
    images = {
        status["image"].split("/")[-1]
        for pod in get("pods")["items"]
        for status in pod["status"].get("containerStatuses", [])
    }
    found = {
        "kubernetes": nodes[0]["status"]["nodeInfo"]["kubeletVersion"],
        "images": sorted(images),
        "machines": [node["status"]["capacity"]["cpu"] + " CPUs" for node in nodes],
        "round_trip_ms": round_trip_ms(),
    }
    if IN_AWS:
        labels = [node["metadata"]["labels"] for node in nodes]
        found["zones"] = [label["topology.kubernetes.io/zone"] for label in labels]
        found["machine_type"] = labels[0]["node.kubernetes.io/instance-type"]
    else:
        found["note"] = "the machines are containers that share the CPUs of one computer"
    return found


if __name__ == "__main__":
    key = base64.b64decode(get("secret", "docmind")["data"]["api-key"]).decode()
    bench.HEADERS = {"X-API-Key": key}
    if IN_AWS:
        bench.API = os.environ["API_URL"]
        bench.TLS = ssl.create_default_context(cafile=os.environ["SSL_CERT_FILE"])
    else:
        address = get("service", "api")["status"]["loadBalancer"]["ingress"][0]["ip"]
        bench.API = f"http://{address}"
    main(FAULTS, everything_runs, setup())
