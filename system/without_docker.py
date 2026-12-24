#!/usr/bin/env -S uv run --quiet --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["pyyaml==6.0.3"]
# ///
"""Run compose.yml as plain processes on one machine, where Docker cannot run.

A GPU notebook is a container itself and cannot start others. Linked as
`docker` on the PATH, this file understands the few Docker commands that bench.py
uses, so the same tests run there unchanged. It takes every setting from
compose.yml. Data, logs and process numbers are kept in STRATUM_SYSTEM_DIR.

It leaves out Grafana and DocMind's page, gives each worker the GPU with its
number, and needs these programs in place, as two_gpus.ipynb installs them:
ollama, stratum-gateway, PostgreSQL with pgvector, and DocMind with its own
Python environment in STRATUM_SYSTEM_DIR/docmind.
"""

from __future__ import annotations

import contextlib
import fcntl
import json
import os
import re
import signal
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

import yaml

HERE = Path(__file__).resolve().parent
COMPOSE = HERE / "compose.yml"
THIS = (sys.executable, str(Path(__file__).resolve()), "compose")
ROOT = Path(os.environ.get("STRATUM_SYSTEM_DIR", "/tmp/system"))
DOCMIND = ROOT / "docmind"
LEFT_OUT = ("telemetry", "ui")
START_SECONDS = 600
THROTTLE_PERIOD_SECONDS = 0.5

# What an image starts by itself. PostgreSQL refuses to run as root.
PROGRAMS = {
    "ollama/ollama": "exec ollama serve",
    "stratum-gateway": "exec stratum-gateway",
    "pgvector/pgvector": """
        if [ ! -s "$PGDATA/PG_VERSION" ]; then
            printf %s "$POSTGRES_PASSWORD" > "$PGDATA.password"
            initdb -U postgres --encoding=UTF8 --no-locale \
                --auth-host=scram-sha-256 --pwfile="$PGDATA.password"
            echo "CREATE DATABASE $POSTGRES_DB" | postgres --single -D "$PGDATA" postgres
        fi
        rm -f "$PGDATA/postmaster.pid"
        exec postgres -D "$PGDATA" -k /tmp""",
}


class Service:
    def __init__(self, name: str, settings: dict[str, Any], others: dict[str, Any]) -> None:
        # Nothing listens there, because the service that would is left out.
        settings.get("environment", {}).pop("OTEL_EXPORTER_OTLP_ENDPOINT", None)
        self.name = name
        self.settings = settings
        self.image = settings["image"].split(":")[0]
        self.is_docmind = self.image == "docmind"
        self.others = others
        self.pid_file = ROOT / "run" / name
        self.throttle_file = ROOT / "run" / f"{name}.throttle"

    def localize(self, text: str) -> str:
        """Turn addresses and paths inside the containers into those on this machine."""
        for name, other in self.others.items():
            for port in other.get("ports", []):
                _, outside, inside = port.split(":")
                text = text.replace(f"{name}:{inside}", f"127.0.0.1:{outside}")
        # Only this machine may connect, as with the ports that compose.yml opens.
        text = text.replace("@postgres:", "@127.0.0.1:").replace("0.0.0.0", "127.0.0.1")
        for volume in self.settings.get("volumes", []):
            source, target = volume.split(":")[:2]
            here = HERE / source if source.startswith(".") else ROOT / "data" / source
            text = re.sub(rf"(?<![\w.]){re.escape(target)}(?=/|$)", str(here.resolve()), text)
        return text

    def environment(self) -> dict[str, str]:
        own = {name: str(value) for name, value in self.settings.get("environment", {}).items()}
        port = self.settings.get("ports", ["::"])[0].split(":")[1]
        path = os.environ["PATH"]
        if self.is_docmind:
            own = {
                "DOCMIND_HOME": "/data",
                "PYTHONPATH": str(DOCMIND),
                "HF_HOME": str(ROOT / "hf"),
                "HF_HUB_OFFLINE": "1",
            } | own
            path = f"{DOCMIND}/.venv/bin:{path}"
        elif self.image == "stratum-gateway":
            own["STRATUM_GATEWAY_PORT"] = port
        elif self.image == "pgvector/pgvector":
            own["PGDATA"] = str(ROOT / "data" / "postgres-data")
        elif self.name.startswith("worker-"):
            own |= {"OLLAMA_HOST": f"127.0.0.1:{port}", "CUDA_VISIBLE_DEVICES": self.name[-1]}
        own = {name: self.localize(value) for name, value in own.items()}
        return os.environ | own | {"PATH": path}

    def described(self) -> dict[str, Any]:
        """The settings as Docker prints them."""
        environment = self.settings.get("environment", {})
        return self.settings | {"environment": {name: str(v) for name, v in environment.items()}}

    def command(self) -> list[str]:
        given = [*self.settings.get("entrypoint", []), *self.settings.get("command", [])]
        return [self.localize(part) for part in given] or ["sh", "-ec", PROGRAMS[self.image]]

    def pid(self) -> int | None:
        """The main process, or None if it is not running."""
        if not self.pid_file.exists():
            return None
        pid = int(self.pid_file.read_text())
        return pid if pid in processes() else None

    def signal(self, number: signal.Signals) -> None:
        """Signal the main process and everything it started."""
        pid = self.pid()
        send(number, family(pid) if pid else [])

    def launch(self) -> subprocess.Popen[bytes]:
        for volume in self.settings.get("volumes", []):
            if not volume.startswith("."):
                (ROOT / "data" / volume.split(":")[0]).mkdir(parents=True, exist_ok=True)
        user = "nobody" if self.image == "pgvector/pgvector" and os.getuid() == 0 else None
        if user:
            data = ROOT / "data"
            subprocess.run(["chown", user, data, data / "postgres-data"], check=True)
        with (ROOT / "logs" / f"{self.name}.log").open("ab") as log:
            process = subprocess.Popen(
                self.command(),
                env=self.environment(),
                cwd=DOCMIND if self.is_docmind else ROOT,
                stdin=subprocess.DEVNULL,
                stdout=log,
                stderr=log,
                user=user,
                start_new_session=True,
            )
        self.pid_file.write_text(str(process.pid))
        return process

    def start(self) -> None:
        if self.pid():
            return
        self.launch()
        # Docker checks the health of a new service by itself. For a worker that
        # check also loads the model.
        in_background("wait", self.name)

    def stop(self) -> None:
        pid = self.pid()
        if pid is None:
            return
        members = family(pid)
        send(signal.SIGTERM, [pid])
        deadline = time.monotonic() + (120 if "stop_grace_period" in self.settings else 10)
        while self.pid() and time.monotonic() < deadline:
            time.sleep(0.1)
        send(signal.SIGKILL, members)

    def is_healthy(self) -> bool:
        check = self.settings["healthcheck"]
        kind, *test = check["test"]
        test = ["sh", "-c", *test] if kind == "CMD-SHELL" else test
        limit = int(check["timeout"][:-1]) * {"s": 1, "m": 60}[check["timeout"][-1]]
        quiet = subprocess.DEVNULL
        with (
            (ROOT / "run" / f"{self.name}.check").open("w") as lock,
            contextlib.suppress(subprocess.TimeoutExpired),
        ):
            # One check at a time, as in Docker. A second one would find the model in
            # `ollama ps` while the first still waits for its answer.
            fcntl.flock(lock, fcntl.LOCK_EX)
            env = self.environment()
            done = subprocess.run(test, env=env, cwd="/", stdout=quiet, stderr=quiet, timeout=limit)
            return done.returncode == 0
        return False

    def wait(self) -> None:
        deadline = time.monotonic() + START_SECONDS
        while not self.is_healthy():
            if time.monotonic() > deadline or not self.pid():
                sys.exit(f"{self.name} did not start, see {ROOT}/logs/{self.name}.log")
            time.sleep(1)

    def limit(self, cpus: float) -> None:
        """Let the service work only part of the time, as a limit on its cores would."""
        if self.throttle_file.exists():
            os.kill(int(self.throttle_file.read_text()), signal.SIGKILL)
            self.throttle_file.unlink()
            self.signal(signal.SIGCONT)
        share = cpus / len(self.settings["cpuset"].split(","))
        if share < 1:
            helper = in_background("throttle", self.name, str(share))
            self.throttle_file.write_text(str(helper))

    def throttle(self, share: float) -> None:
        while True:
            self.signal(signal.SIGSTOP)
            time.sleep(THROTTLE_PERIOD_SECONDS * (1 - share))
            self.signal(signal.SIGCONT)
            time.sleep(THROTTLE_PERIOD_SECONDS * share)


def processes() -> dict[int, int]:
    """Every running process and its parent."""
    found = {}
    for path in Path("/proc").glob("[0-9]*/stat"):
        try:
            state, parent = path.read_text().rpartition(")")[2].split()[:2]
        except OSError:
            continue
        if state != "Z":
            found[int(path.parent.name)] = int(parent)
    return found


def family(pid: int) -> list[int]:
    """A process and everything it started, parents first."""
    parents = processes()
    found = [pid]
    for parent in found:
        found += [child for child, of in parents.items() if of == parent]
    return found


def in_background(*arguments: str) -> int:
    """Go on with a command of this file after this one has ended."""
    # Without the output of this one, whose reader would otherwise wait for both.
    quiet = subprocess.DEVNULL
    command = [*THIS, *arguments]
    return subprocess.Popen(command, stdout=quiet, stderr=quiet, start_new_session=True).pid


def send(number: signal.Signals, pids: list[int]) -> None:
    for pid in pids:
        with contextlib.suppress(ProcessLookupError):  # it may have ended just now
            os.kill(pid, number)


def read() -> dict[str, Service]:
    """The services of compose.yml, with the variables filled in as Compose does."""
    text = re.sub(
        r"(?<!\$)\$\{(\w+):-([^}]*)\}",
        lambda found: os.environ.get(found[1]) or found[2],
        COMPOSE.read_text(),
    )
    services = yaml.safe_load(text.replace("$$", "$"))["services"]
    return {name: Service(name, settings, services) for name, settings in services.items()}


def up(services: dict[str, Service], names: list[str], with_needed: bool) -> None:
    """Start services in the order in which they need each other."""
    done: set[str] = set()

    def start(name: str) -> None:
        if name in done:
            return
        service = services[name]
        for needed in service.settings.get("depends_on", {}) if with_needed else ():
            start(needed)
        began = time.monotonic()
        if "healthcheck" in service.settings:
            service.start()
            service.wait()
        else:
            process = service.launch()
            if process.wait():
                sys.exit(f"{name} failed, see {ROOT}/logs/{name}.log")
            # It may have left a helper running, which would end with its container.
            subprocess.run(["pkill", "-KILL", "-s", str(process.pid)])
        done.add(name)
        print(f"{name} is ready after {time.monotonic() - began:.0f} s", flush=True)

    for name in names:
        start(name)


def compose(services: dict[str, Service], arguments: list[str]) -> None:
    while arguments[0] == "-f":
        if Path(arguments[1]).resolve() != COMPOSE:
            sys.exit("only compose.yml can run without Docker")
        arguments = arguments[2:]
    verb, *rest = arguments
    if verb == "config":
        print(json.dumps({"services": {name: s.described() for name, s in services.items()}}))
        return
    if verb == "exec":
        _, name, *command = rest  # -T comes first
        # In a container, the main process has the number 1.
        main = f"^PPid:.{services[name].pid()}$"
        command = [word.replace("^PPid:.1$", main) for word in command]
        sys.exit(subprocess.run(command, env=services[name].environment()).returncode)
    if verb == "throttle":
        services[rest[0]].throttle(float(rest[1]))
    names = [word for word in rest if not word.startswith("-")]
    chosen = [services[name] for name in names]
    if verb == "ps":
        print(names[0])  # here a service's name is also its ID
    elif verb == "up":
        everything = [name for name in services if name not in LEFT_OUT]
        up(services, names or everything, with_needed="--no-deps" not in rest)
    elif verb == "down":
        for service in services.values():
            service.signal(signal.SIGCONT)
            service.stop()
    elif verb in ("kill", "pause", "unpause"):
        number = {"kill": signal.SIGKILL, "pause": signal.SIGSTOP, "unpause": signal.SIGCONT}[verb]
        for service in chosen:
            service.signal(number)
    elif verb in ("start", "restart", "wait"):
        for service in chosen:
            if verb == "restart":
                service.stop()
            service.wait() if verb == "wait" else service.start()
    else:
        sys.exit(f"docker compose {verb} is not supported here")


def main() -> None:
    for folder in ("run", "logs", "data"):
        (ROOT / folder).mkdir(parents=True, exist_ok=True)
    services = read()
    command, *rest = sys.argv[1:]
    if command == "compose":
        compose(services, rest)
    elif command == "update":  # --cpus NUMBER SERVICE
        services[rest[2]].limit(float(rest[1]))
    elif command == "inspect":  # -f FORMAT SERVICE, for the variables it runs with
        variables = Path(f"/proc/{services[rest[2]].pid()}/environ").read_text()
        print(json.dumps(variables.rstrip("\0").split("\0")))
    else:
        sys.exit(f"docker {command} is not supported here")


if __name__ == "__main__":
    main()
