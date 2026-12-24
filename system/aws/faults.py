# /// script
# requires-python = ">=3.11"
# dependencies = ["httpx==0.28.1"]
# ///
"""Break the system in AWS on purpose while questions arrive.

The workflow runs this, because it is signed in to AWS.
"""

from __future__ import annotations

import asyncio
import json
import os
import ssl
import sys
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
import bench  # noqa: E402
from cluster_test import Action, Fault, main, run  # noqa: E402

SERVICES = ("worker-0", "worker-1", "gateway-0", "gateway-1", "api")
DATABASE = ("--db-instance-identifier", "stratum")
bench.API = os.environ["API_URL"]
bench.HEADERS = {"X-API-Key": os.environ["API_KEY"]}
bench.TLS = ssl.create_default_context(cafile=os.environ["SSL_CERT_FILE"])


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


FAULTS = {
    "worker_stopped": Fault(stop("worker-0")),
    "gateway_stopped": Fault(stop("gateway-0")),
    "api_copy_stopped": Fault(stop("api")),
    "new_version": Fault(roll_out, watched_seconds=360.0),
}
NEED_A_STANDBY = {
    "database_failover": Fault(fail_over, watched_seconds=300.0),
    "zone_lost": Fault(lose_a_zone, zone_returns, 300.0),
}


if __name__ == "__main__":
    setup = json.loads(os.environ["SETUP"])
    faults = {**FAULTS, **NEED_A_STANDBY} if setup["database_standby"] else FAULTS
    main(faults, everything_runs, {**setup, "note": "the questions come over the internet"})
