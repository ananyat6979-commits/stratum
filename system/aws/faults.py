# /// script
# requires-python = ">=3.11"
# dependencies = ["httpx==0.28.1"]
# ///
"""Break the system in AWS on purpose while questions arrive.

../bench.py sends the questions and counts the replies, exactly as it does on one
machine. The workflow runs this, because it is signed in to AWS. It first raises the
load until questions are refused, and then breaks parts at a load that one worker can
carry alone.

From outside only the public address can be seen, so nothing here is about the time
that the gateways take.
"""

from __future__ import annotations

import argparse
import asyncio
import json
import os
import ssl
import sys
from collections.abc import Awaitable, Callable
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
import bench  # noqa: E402

SERVICES = ("worker-0", "worker-1", "gateway-0", "gateway-1", "api")
DATABASE = ("--db-instance-identifier", "stratum")
bench.API = os.environ["API_URL"]
bench.HEADERS = {"X-API-Key": os.environ["API_KEY"]}
bench.TLS = ssl.create_default_context(cafile=os.environ["SSL_CERT_FILE"])
bench.GATEWAYS = ()  # not reachable from outside

Action = Callable[[], Awaitable[None]]


async def run(*command: str) -> str:
    process = await asyncio.create_subprocess_exec(
        *command, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE
    )
    out, error = await process.communicate()
    if process.returncode:
        raise SystemExit(f"{' '.join(command[:4])} failed:\n{error.decode()[-2000:]}")
    return out.decode().strip()


async def aws(*arguments: str, query: str) -> Any:
    return json.loads(await run("aws", *arguments, "--query", query, "--output", "json"))


async def everything_runs() -> None:
    """Wait until every part has all its copies, and the database its standby."""
    await run(
        "aws", "ecs", "wait", "services-stable", "--cluster", "stratum", "--services", *SERVICES
    )
    await run("aws", "rds", "wait", "db-instance-available", *DATABASE)


def stop(service: str) -> Action:
    """Stop one container. AWS starts another one by itself."""

    async def change() -> None:
        cluster = ("--cluster", "stratum")
        running = await aws(
            "ecs", "list-tasks", *cluster, "--service-name", service, query="taskArns"
        )
        await aws("ecs", "stop-task", *cluster, "--task", running[0], query="task.lastStatus")

    return change


async def roll_out() -> None:
    """What a release does: every part gets a new version, all at the same time."""
    version = f"image_tag={os.environ['NEXT_IMAGE_TAG']}"
    await run("terraform", f"-chdir={HERE}", "apply", "-auto-approve", "-var", version)


async def fail_over() -> None:
    """Make the standby the main database, as AWS does when the main one is lost."""
    failover = ("--force-failover",)
    await aws(
        "rds", "reboot-db-instance", *DATABASE, *failover, query="DBInstance.DBInstanceStatus"
    )


async def connect(zones: list[str], access_list: str) -> None:
    """Decide what may enter and leave these zones, by the access list of their networks."""
    networks = json.loads(await run("terraform", f"-chdir={HERE}", "output", "-json", "networks"))
    subnets = [subnet for zone in zones for subnet in networks["subnets"][zone]]
    chosen = f"Name=association.subnet-id,Values={','.join(subnets)}"
    links = await aws(
        "ec2", "describe-network-acls", "--filters", chosen, query="NetworkAcls[].Associations[]"
    )
    await asyncio.gather(
        *(
            aws(
                *("ec2", "replace-network-acl-association"),
                *("--association-id", link["NetworkAclAssociationId"]),
                *("--network-acl-id", networks[access_list]),
                query="NewAssociationId",
            )
            for link in links
            if link["SubnetId"] in subnets
        )
    )


async def lose_a_zone() -> None:
    """Cut the zone with the main database off, with everything that runs there."""
    zone = await aws(
        "rds", "describe-db-instances", *DATABASE, query="DBInstances[0].AvailabilityZone"
    )
    await asyncio.gather(connect([zone], "closed"), fail_over())


async def zone_returns() -> None:
    await connect(json.loads(os.environ["SETUP"])["zones"], "open")


async def nothing() -> None:
    """AWS repairs this by itself."""


# How it is caused, how it is ended, and how long to watch in between.
FAULTS: dict[str, tuple[Action, Action, float]] = {
    "worker_stopped": (stop("worker-0"), nothing, 120.0),
    "gateway_stopped": (stop("gateway-0"), nothing, 120.0),
    "api_copy_stopped": (stop("api"), nothing, 120.0),
    "new_version": (roll_out, nothing, 360.0),
    "database_failover": (fail_over, nothing, 300.0),
    "zone_lost": (lose_a_zone, zone_returns, 300.0),
}
NEED_A_STANDBY = ("database_failover", "zone_lost")


def trouble_seconds(rows: list[bench.Row]) -> float:
    """From the first question that got no answer to the last one, by when they were asked."""
    bad = [row.at for row in rows if row.kind != "answered"]
    return round(max(bad) - min(bad), 1) if bad else 0.0


async def test(rates: list[float], step_seconds: float, only: list[str], seed: int) -> Any:
    ramp = await bench.ramp(rates, step_seconds)
    capacity = ramp["highest_rate_held"]
    if capacity is None:
        raise SystemExit("the lowest rate was already too much")
    rate = round(0.7 * capacity / 2, 3)
    results, questions = [], {}
    for name in only:
        await everything_runs()
        cause, end, watched = FAULTS[name]
        started = datetime.now(timezone.utc).isoformat(timespec="seconds")
        report, rows = await bench.run_fault(name, cause, end, rate, (20.0, watched, 60.0), 0, seed)
        results.append({"started_at": started, **report, "trouble_seconds": trouble_seconds(rows)})
        questions[name] = [[round(row.at, 2), round(row.latency, 2), row.kind] for row in rows]
        print(json.dumps(results[-1]), flush=True)
    return {"ramp": ramp, "faults": results, "questions": questions}


def table(result: Any) -> None:
    print("| Load | Asked | Answered | Refused | Failed | Half within | 95% within |")
    print("| --- | --- | --- | --- | --- | --- | --- |")
    for step in result["ramp"]["steps"]:
        times = step["answer_seconds"]
        print(
            f"| {step['rate_per_second']:g}/s | {step['offered']} | {step['answered']} "
            f"| {step['refused']} | {step['failed']} "
            f"| {bench.seconds(times['p50'])} | {bench.seconds(times['p95'])} |"
        )
    print("\n| Fault | Load | Asked | Answered | Refused | Failed | 95% within | Trouble lasted |")
    print("| --- | --- | --- | --- | --- | --- | --- | --- |")
    for fault in result["faults"]:
        during = fault["during"]
        print(
            f"| {fault['fault']} | {fault['rate_per_second']:g}/s | {during['offered']} "
            f"| {during['answered']} | {during['refused']} | {during['failed']} "
            f"| {bench.seconds(during['answer_seconds']['p95'])} | {fault['trouble_seconds']} s |"
        )


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--rates", type=float, nargs="+", required=True)
    parser.add_argument("--step-seconds", type=float, required=True)
    parser.add_argument("--only", nargs="*", choices=FAULTS, default=list(FAULTS))
    parser.add_argument("--seed", type=int, default=7, help="decides when questions arrive")
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    setup = json.loads(os.environ["SETUP"])
    if not setup["database_standby"]:
        args.only = [name for name in args.only if name not in NEED_A_STANDBY]
    result = asyncio.run(test(args.rates, args.step_seconds, args.only, args.seed))
    described = {
        "measured_at": datetime.now(timezone.utc).isoformat(timespec="seconds"),
        "setup": setup,
        "note": "the questions come from a GitHub runner, over the internet",
    }
    args.out.write_text(json.dumps({"environment": described, **result}) + "\n")
    table(result)


if __name__ == "__main__":
    main()
