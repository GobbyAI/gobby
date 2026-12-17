"""Prove the managed service containers healthy before anything stops the daemon.

The start half runs ``docker compose up --wait``, which fails on an unhealthy container
after the daemon is already stopped. This asks Docker the same question first.
"""

from __future__ import annotations

import subprocess  # nosec B404 # its timeout error and the docker guard's runner identity

from gobby.cli.installers.docker_guard import ensure_docker_allowed
from gobby.utils import spawn

_SERVICES = ("postgres", "qdrant", "falkordb")
_QUERY_TIMEOUT_SECONDS = 10
_MAX_DETAIL_CHARS = 200
# Compose matches its containers by project name, so this does too. The installed services
# directory is always named "services", and one-off `compose run` containers are not services.
_QUERY = [
    "docker",
    "ps",
    "-a",
    "--filter",
    "label=com.docker.compose.project=services",
    "--filter",
    "label=com.docker.compose.oneoff=False",
    "--format",
    '{{.Label "com.docker.compose.service"}}\t{{.State}}\t{{.Status}}',
]


def managed_services_refusal() -> str | None:
    """Name each managed service that would fail the start half, or None.

    Anything Docker cannot answer, or answers in a form this cannot read, refuses: the start
    half depends on the same Docker. The text reaches the daemon log, so Docker's error output
    is never quoted: only a managed service's name and its container status are.
    """
    ensure_docker_allowed("managed service health check", runner=subprocess.run)
    try:
        # The admin restart route asks inside the daemon, which must not fork.
        result = spawn.run(
            _QUERY, capture_output=True, text=True, timeout=_QUERY_TIMEOUT_SECONDS, check=False
        )
    except subprocess.TimeoutExpired:
        return f"the docker service health check timed out after {_QUERY_TIMEOUT_SECONDS} seconds"
    except (OSError, UnicodeDecodeError) as exc:
        return f"the docker service health check could not run: {type(exc).__name__}"
    if result.returncode != 0:
        return f"the docker service health check failed: exit status {result.returncode}"

    containers: dict[str, tuple[str, str]] = {}
    for line in result.stdout.splitlines():
        fields = line.split("\t")
        if len(fields) != 3:
            return "the docker service health check gave an unreadable line"
        service, state, status = fields
        if service not in _SERVICES:
            continue
        if service in containers:
            return f"docker lists more than one {service} service container"
        containers[service] = (state, status)

    failing = []
    for service in _SERVICES:
        if service not in containers:
            failing.append(f"{service} (no container)")
            continue
        state, status = containers[service]
        if state != "running" or not status.endswith("(healthy)"):
            failing.append(f"{service} ({_printable(status)})")
    if not failing:
        return None
    return (
        f"managed services are not healthy: {', '.join(failing)}. "
        "`gobby restart --docker` restarts them"
    )


def _printable(text: str) -> str:
    """One bounded line with no control characters, safe for a terminal and a log."""
    line = " ".join(text.split())
    return "".join(char for char in line if char.isprintable())[:_MAX_DETAIL_CHARS]
