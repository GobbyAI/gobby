"""A disposable Qdrant in docker and a holdable loopback proxy in front of it.

``QdrantContainer`` runs one container per run from ``QDRANT_IMAGE`` (pinned by digest), named
``CONTAINER_PREFIX`` plus the run token, with Qdrant's HTTP port published on loopback at an
ephemeral host port that is never one of ``FORBIDDEN_PORTS``. The container is removed on exit,
also when the block raises. ``docker_precondition`` says whether such a container can start here
(the docker binary, a reachable docker daemon, the pinned image present locally) without pulling
anything; a fixture skips with its reason when it cannot.

``HoldableProxy`` forwards HTTP requests on loopback to an upstream. ``hold(method, prefix, nth)``
pins the nth matching request: it arrives at the proxy and waits there, unforwarded, until the
hold is released (forwarded then) or dropped (its connection closed, never forwarded), so a test
can stop a daemon at exactly that point.
"""

from __future__ import annotations

import subprocess
from collections.abc import Callable, Sequence
from dataclasses import dataclass
from pathlib import Path
from types import TracebackType
from typing import Any, Self

from tests.contracts.catalog.fakes.provider_http import LOOPBACK_HOST

DOCKER = Path("/usr/local/bin/docker")
QDRANT_IMAGE = ""
QDRANT_HTTP_PORT = 6333
CONTAINER_PREFIX = "gobby-corpus-qdrant-"
# Qdrant's default ports, the operator's alternate Qdrant port and the test hub's port.
FORBIDDEN_PORTS = frozenset({6333, 6334, 26333, 60891})

Runner = Callable[[Sequence[str]], subprocess.CompletedProcess[str]]


@dataclass(frozen=True)
class DockerPrecondition:
    """Whether a disposable Qdrant container can start here, and why not when it cannot."""

    available: bool
    reason: str


def docker_precondition(
    *, docker: Path = DOCKER, image: str = QDRANT_IMAGE, run: Runner | None = None
) -> DockerPrecondition:
    """Check the docker binary, the docker daemon and the local pinned image; never pull.

    ``run`` executes one docker argv (``subprocess.run`` with captured text output by default).
    """
    return DockerPrecondition(available=True, reason="")


class QdrantContainer:
    """One disposable Qdrant container; ``port`` is 0 until it is started."""

    def __init__(self, *, run_token: str, docker: Path = DOCKER, image: str = QDRANT_IMAGE) -> None:
        self.run_token = run_token
        self.docker = docker
        self.image = image
        self.port = 0

    @property
    def name(self) -> str:
        """The container name: the prefix and the run token."""
        return ""

    @property
    def url(self) -> str:
        """The container's HTTP origin on loopback."""
        return f"http://{LOOPBACK_HOST}:{self.port}"

    def __enter__(self) -> Self:
        return self

    def __exit__(
        self,
        kind: type[BaseException] | None,
        error: BaseException | None,
        trace: TracebackType | None,
    ) -> None:
        return None


class Hold:
    """One pinned request at a holdable proxy."""

    def wait_arrived(self, timeout: float) -> bool:
        """Whether the pinned request reached the proxy within ``timeout`` seconds."""
        return False

    def release(self) -> None:
        """Forward the held request and answer its client."""
        return None

    def drop(self) -> None:
        """Close the held request's connection without forwarding it."""
        return None


class HoldableProxy:
    """A loopback HTTP proxy to ``upstream`` that can hold chosen requests; ``port`` is 0 until
    it is started."""

    def __init__(self, upstream: str) -> None:
        self.upstream = upstream
        self.port = 0

    @property
    def host(self) -> str:
        """The address the proxy is bound to."""
        return LOOPBACK_HOST

    @property
    def base_url(self) -> str:
        """The proxy's origin, for a configuration to point at instead of the upstream."""
        return f"http://{LOOPBACK_HOST}:{self.port}"

    def hold(self, method: str, path_prefix: str, *, nth: int = 1) -> Hold:
        """Pin the ``nth`` request whose method is ``method`` and path starts with the prefix."""
        return Hold()

    def forwarded(self) -> list[dict[str, Any]]:
        """Each forwarded request as ``{method, path, status}``, in forwarding order."""
        return []

    def __enter__(self) -> Self:
        return self

    def __exit__(
        self,
        kind: type[BaseException] | None,
        error: BaseException | None,
        trace: TracebackType | None,
    ) -> None:
        return None
