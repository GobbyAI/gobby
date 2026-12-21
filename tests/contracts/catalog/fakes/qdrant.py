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

import os
import socket
import subprocess
import threading
import time
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from email.message import Message
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from io import BufferedIOBase
from pathlib import Path
from types import TracebackType
from typing import Any, Self
from urllib.parse import quote, urlsplit

import httpx

from tests.contracts.catalog.fakes.provider_http import LOOPBACK_HOST
from tests.contracts.catalog.post_answer_wait import POLL_SECONDS, PostAnswerWaitTimeout

DOCKER = Path("/usr/local/bin/docker")
QDRANT_IMAGE = (
    "qdrant/qdrant@sha256:057ee3a8da769fe7310dd3537b4dc7583bf87a95ce8ac43c0af5a46bc580d1fc"
)
QDRANT_HTTP_PORT = 6333
CONTAINER_PREFIX = "gobby-corpus-qdrant-"
# Qdrant's default and alternate ports and all live and isolated hub ports.
FORBIDDEN_PORTS = frozenset(
    {6333, 6334, 26333, 60891, 60892, 60893, 60894, 60895, 60896, 60897, 60898, 60899, 60900}
)
DOCKER_TIMEOUT_SECONDS = 60.0
READY_TIMEOUT_SECONDS = 60.0
PORT_ATTEMPTS = 5
# How long a pinned request waits for its release or drop before the proxy drops it itself.
HOLD_LIMIT_SECONDS = 300.0
_POLL_SECONDS = 0.2
# Headers the proxy never copies between its two connections.
_HOP_HEADERS = frozenset(
    {
        "connection",
        "content-encoding",
        "content-length",
        "host",
        "keep-alive",
        "proxy-connection",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    }
)

Runner = Callable[[Sequence[str]], subprocess.CompletedProcess[str]]


@dataclass(frozen=True)
class DockerPrecondition:
    """Whether a disposable Qdrant container can start here, and why not when it cannot."""

    available: bool
    reason: str


def _run_docker(argv: Sequence[str]) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        list(argv), capture_output=True, text=True, timeout=DOCKER_TIMEOUT_SECONDS, check=False
    )


def _read_body(headers: Message, stream: BufferedIOBase) -> bytes:
    """A request body framed by ``content-length`` or by chunked transfer encoding."""
    if "chunked" not in (headers.get("transfer-encoding") or "").lower():
        length = int(headers.get("content-length") or 0)
        return stream.read(length) if length else b""
    chunks: list[bytes] = []
    while True:
        size_line = stream.readline()
        if not size_line:
            raise OSError("the chunked request body ended before its last chunk")
        size = int(size_line.split(b";", 1)[0].strip(), 16)
        if size == 0:
            while stream.readline() not in (b"\r\n", b"\n", b""):
                pass
            return b"".join(chunks)
        chunks.append(stream.read(size))
        stream.readline()


def _attempt(run: Runner, argv: Sequence[str]) -> tuple[int, str]:
    """One docker call's exit status and stderr; a timeout or an exec failure is a failure."""
    try:
        result = run(argv)
    except (OSError, subprocess.TimeoutExpired) as error:
        return 1, str(error)
    return result.returncode, (result.stderr or "").strip()


def docker_precondition(
    *, docker: Path = DOCKER, image: str = QDRANT_IMAGE, run: Runner | None = None
) -> DockerPrecondition:
    """Check the docker binary, the docker daemon and the local pinned image; never pull.

    ``run`` executes one docker argv (``subprocess.run`` with captured text output by default).
    """
    runner = run or _run_docker
    if not docker.is_file() or not os.access(docker, os.X_OK):
        return DockerPrecondition(False, f"no executable docker binary at {docker}")
    code, detail = _attempt(runner, [str(docker), "info"])
    if code != 0:
        return DockerPrecondition(False, f"the docker daemon does not answer: {detail}")
    code, detail = _attempt(runner, [str(docker), "image", "inspect", image])
    if code != 0:
        return DockerPrecondition(
            False, f"the pinned image {image} is not present locally (nothing is pulled): {detail}"
        )
    return DockerPrecondition(True, "")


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
        return CONTAINER_PREFIX + self.run_token

    @property
    def url(self) -> str:
        """The container's HTTP origin on loopback."""
        return f"http://{LOOPBACK_HOST}:{self.port}"

    def seed(self, collections: Mapping[str, int], aliases: Mapping[str, str]) -> None:
        """Populate the disposable container before the daemon connects."""
        with httpx.Client(base_url=self.url, trust_env=False, timeout=10.0) as client:
            for name, dimension in collections.items():
                client.put(
                    f"/collections/{quote(name, safe='')}",
                    json={"vectors": {"size": dimension, "distance": "Cosine"}},
                ).raise_for_status()
            if aliases:
                actions = [
                    {"create_alias": {"alias_name": alias, "collection_name": target}}
                    for alias, target in aliases.items()
                ]
                client.post("/collections/aliases", json={"actions": actions}).raise_for_status()

    def _docker(self, *args: str) -> subprocess.CompletedProcess[str]:
        return _run_docker([str(self.docker), *args])

    def _remove(self) -> None:
        """Remove the container; a failed removal raises, naming the container left behind."""
        try:
            removed = self._docker("rm", "-f", self.name)
        except (OSError, subprocess.TimeoutExpired) as error:
            raise RuntimeError(
                f"the Qdrant container {self.name} was not removed: {error}"
            ) from error
        detail = (removed.stderr or "").strip()
        if removed.returncode != 0 and "no such container" not in detail.lower():
            raise RuntimeError(f"the Qdrant container {self.name} was not removed: {detail}")
        self.port = 0

    def _start_once(self) -> int:
        """Run the container and return its published host port."""
        started = self._docker(
            "run",
            "-d",
            "--pull",
            "never",
            "--name",
            self.name,
            "-e",
            "QDRANT__TELEMETRY_DISABLED=true",
            "-p",
            f"{LOOPBACK_HOST}::{QDRANT_HTTP_PORT}",
            self.image,
        )
        if started.returncode != 0:
            raise RuntimeError(f"the Qdrant container did not start: {started.stderr.strip()}")
        published = self._docker("port", self.name, f"{QDRANT_HTTP_PORT}/tcp")
        lines = [line for line in published.stdout.splitlines() if line.strip()]
        if published.returncode != 0 or len(lines) != 1:
            raise RuntimeError(f"the Qdrant port is not published once: {published.stdout!r}")
        host, _, port = lines[0].strip().rpartition(":")
        if host != LOOPBACK_HOST or not port.isdigit():
            raise RuntimeError(f"the Qdrant port is not on loopback: {lines[0]!r}")
        return int(port)

    def _wait_ready(self) -> None:
        deadline = time.monotonic() + READY_TIMEOUT_SECONDS
        with httpx.Client(trust_env=False, timeout=2.0) as client:
            while time.monotonic() < deadline:
                try:
                    if client.get(f"{self.url}/readyz").status_code == 200:
                        return
                except httpx.TransportError:
                    pass
                time.sleep(_POLL_SECONDS)
        raise RuntimeError(f"the Qdrant container was not ready in {READY_TIMEOUT_SECONDS} s")

    def __enter__(self) -> Self:
        try:
            for _ in range(PORT_ATTEMPTS):
                port = self._start_once()
                if port not in FORBIDDEN_PORTS:
                    self.port = port
                    break
                self._remove()
            else:
                raise RuntimeError("docker kept publishing Qdrant on a forbidden port")
            self._wait_ready()
        except BaseException as failure:
            try:
                self._remove()
            except RuntimeError as removal:
                failure.add_note(str(removal))
            raise
        return self

    def __exit__(
        self,
        kind: type[BaseException] | None,
        error: BaseException | None,
        trace: TracebackType | None,
    ) -> None:
        self._remove()


@dataclass(frozen=True)
class QdrantStateCapture:
    """Read the disposable container directly, outside the held-request proxy."""

    upstream: str
    wait_for_absent: str | None = None
    deadline_seconds: float = 0.0
    case_name: str = ""
    read_graph_state: Callable[[], dict[str, Any]] | None = None

    @staticmethod
    def _result(response: httpx.Response) -> Any:
        return response.raise_for_status().json()["result"]

    def _wait_for_collection_absence(self, client: httpx.Client, name: str) -> None:
        deadline = time.monotonic() + self.deadline_seconds
        while (remaining := deadline - time.monotonic()) > 0:
            try:
                response = client.get("/collections", timeout=remaining)
            except httpx.TimeoutException:
                break
            collections = self._result(response)["collections"]
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                break
            if all(item["name"] != name for item in collections):
                return
            time.sleep(min(POLL_SECONDS, remaining))
        raise PostAnswerWaitTimeout(
            f"{self.case_name}: qdrant_state collection {name!r} did not disappear "
            f"within {self.deadline_seconds:g}s"
        )

    def drain(self) -> list[dict[str, Any]]:
        """Snapshot names, aliases and exact point counts after the case answers."""
        with httpx.Client(base_url=self.upstream, trust_env=False, timeout=10.0) as client:
            if self.wait_for_absent is not None:
                self._wait_for_collection_absence(client, self.wait_for_absent)
            aliases = self._result(client.get("/aliases"))["aliases"]
            collections = self._result(client.get("/collections"))["collections"]
            state: dict[str, Any] = {
                "aliases": [
                    {
                        "alias_name": alias["alias_name"],
                        "collection_name": alias["collection_name"],
                    }
                    for alias in sorted(aliases, key=lambda item: item["alias_name"])
                ],
                "collections": [
                    {
                        "name": name,
                        "points_count": self._result(
                            client.post(
                                f"/collections/{quote(name, safe='')}/points/count",
                                json={"exact": True},
                            )
                        )["count"],
                    }
                    for name in sorted(item["name"] for item in collections)
                ],
            }
        if self.read_graph_state is not None:
            state["graph"] = self.read_graph_state()
        return [state]


class Hold:
    """One pinned request at a holdable proxy."""

    def __init__(self, method: str, path_prefix: str, nth: int) -> None:
        self.method = method
        self.path_prefix = path_prefix
        self.nth = nth
        self.seen = 0
        self._arrived = threading.Event()
        self._decided = threading.Event()
        self._forward = False

    def matches(self, method: str, path: str) -> bool:
        """Whether a request counts toward this hold."""
        return method == self.method and path.startswith(self.path_prefix)

    def wait_arrived(self, timeout: float) -> bool:
        """Whether the pinned request reached the proxy within ``timeout`` seconds."""
        return self._arrived.wait(timeout)

    def release(self) -> None:
        """Forward the held request and answer its client."""
        self._forward = True
        self._decided.set()

    def drop(self) -> None:
        """Close the held request's connection without forwarding it."""
        self._decided.set()

    @property
    def dropped(self) -> bool:
        """Whether the owner explicitly dropped the request."""
        return self._decided.is_set() and not self._forward

    def pin(self) -> bool:
        """Park the arrived request until it is decided; whether it is forwarded."""
        self._arrived.set()
        self._decided.wait(HOLD_LIMIT_SECONDS)
        return self._forward


class _ProxyServer(ThreadingHTTPServer):
    daemon_threads = True


class HoldableProxy:
    """A loopback HTTP proxy to ``upstream`` that can hold chosen requests; ``port`` is 0 until
    it is started."""

    def __init__(self, upstream: str) -> None:
        self.upstream = upstream.rstrip("/")
        self.port = 0
        self._lock = threading.Lock()
        self._holds: list[Hold] = []
        self._log: list[dict[str, Any]] = []
        self._server: _ProxyServer | None = None
        self._thread: threading.Thread | None = None
        self._client: httpx.Client | None = None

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
        if nth < 1:
            raise ValueError("a hold pins the first matching request or a later one")
        hold = Hold(method.upper(), path_prefix, nth)
        with self._lock:
            self._holds.append(hold)
        return hold

    def wait_held(self, timeout: float) -> bool:
        """Wait for the case's one armed hold to reach its configured request ordinal."""
        with self._lock:
            holds = tuple(self._holds)
        if len(holds) != 1:
            raise RuntimeError("a Qdrant restart needs exactly one armed hold")
        return holds[0].wait_arrived(timeout)

    def drop_holds(self) -> None:
        """Drop pending requests and discard all rules armed by the completed case."""
        with self._lock:
            holds, self._holds = self._holds, []
        for hold in holds:
            hold.drop()

    def forwarded(self) -> list[dict[str, Any]]:
        """Each forwarded request as ``{method, path, status}``, in forwarding order."""
        with self._lock:
            return [dict(entry) for entry in self._log]

    def _pinning(self, method: str, path: str) -> Hold | None:
        """The hold that pins this request, counting it toward every matching hold."""
        pinned: Hold | None = None
        with self._lock:
            for hold in self._holds:
                if not hold.matches(method, path):
                    continue
                hold.seen += 1
                if hold.seen == hold.nth and pinned is None:
                    pinned = hold
        return pinned

    def _forward(
        self, method: str, target: str, headers: list[tuple[str, str]], body: bytes
    ) -> httpx.Response:
        assert self._client is not None, "the proxy forwards only while it is started"
        sent = [(name, value) for name, value in headers if name.lower() not in _HOP_HEADERS]
        response = self._client.request(
            method, f"{self.upstream}{target}", headers=sent, content=body
        )
        with self._lock:
            self._log.append(
                {"method": method, "path": urlsplit(target).path, "status": response.status_code}
            )
        return response

    def _handler(self) -> type[BaseHTTPRequestHandler]:
        proxy = self

        class Handler(BaseHTTPRequestHandler):
            def _serve(self) -> None:
                body = _read_body(self.headers, self.rfile)
                hold = proxy._pinning(self.command, urlsplit(self.path).path)
                if hold is not None and not hold.pin():
                    self.close_connection = True
                    try:
                        self.connection.shutdown(socket.SHUT_RDWR)
                    except OSError:
                        pass
                    return
                try:
                    answer = proxy._forward(self.command, self.path, self.headers.items(), body)
                except httpx.HTTPError as error:
                    self.send_error(502, f"the upstream did not answer: {error}")
                    return
                payload = answer.content
                self.send_response(answer.status_code)
                for name, value in answer.headers.multi_items():
                    if name.lower() not in _HOP_HEADERS:
                        self.send_header(name, value)
                self.send_header("content-length", str(len(payload)))
                self.end_headers()
                if self.command != "HEAD":
                    self.wfile.write(payload)

            do_GET = do_POST = do_PUT = do_PATCH = do_DELETE = do_HEAD = do_OPTIONS = _serve

            def log_message(self, *args: Any) -> None:
                """The proxy's own forwarding log replaces the server's stderr lines."""

        return Handler

    def __enter__(self) -> Self:
        for _ in range(PORT_ATTEMPTS):
            server = _ProxyServer((LOOPBACK_HOST, 0), self._handler())
            if server.server_address[1] not in FORBIDDEN_PORTS:
                break
            server.server_close()
        else:
            raise RuntimeError("the holdable proxy could not bind an allowed ephemeral port")
        self._client = httpx.Client(trust_env=False, timeout=30.0)
        self._server = server
        self.port = server.server_address[1]
        self._thread = threading.Thread(
            target=server.serve_forever, name="holdable-proxy", daemon=True
        )
        self._thread.start()
        return self

    def __exit__(
        self,
        kind: type[BaseException] | None,
        error: BaseException | None,
        trace: TracebackType | None,
    ) -> None:
        self.drop_holds()
        server, thread, client = self._server, self._thread, self._client
        self._server = self._thread = self._client = None
        if server is not None:
            server.shutdown()
            server.server_close()
        if thread is not None:
            thread.join(timeout=5.0)
        if client is not None:
            client.close()
        self.port = 0
