"""The create-time OAuth keepalive start and its worker-mode gate.

``_build_mcp_manager`` (the ``mcp_manager`` configuration subscriber's builder) schedules the
OAuth keepalive task for each manager it builds. In a marked worker the periodic keepalive
group runs that pass instead, so the builder must schedule nothing there: neither at create nor
at a later subscriber rebuild. A marked start is driven for real: the boot variables are taken
by ``take_worker_boot``, ``serve_worker`` serves the facade over a socket pair, and each
initialize frame runs one phase of the real ``GobbyRunner.create``. Only the phase seams are
replaced; the services phase registers the real stateful subscribers and prepares the real
``mcp_manager`` subscriber, as the configuration runtime does at start. An unmarked create in
the same test is the positive control: there the keepalive task is scheduled.
"""

from __future__ import annotations

import asyncio
import contextlib
import json
import os
import socket
import struct
from collections.abc import AsyncIterator, Iterator
from dataclasses import dataclass, field
from types import MappingProxyType, SimpleNamespace
from typing import Any

import pytest

from gobby.app_context import clear_app_context
from gobby.config.app import DaemonConfig
from gobby.config.bootstrap import BootstrapConfig
from gobby.config.runtime_models import ConfigChange
from gobby.mcp_proxy.oauth_keepalive import cancel_oauth_keepalive
from gobby.runner import GobbyRunner
from gobby.runner_init import services
from gobby.runner_init.config_subscribers import ServiceSubscriber
from gobby.shutdown_intent import ShutdownIntent
from gobby.storage.hub.write_fence import EPOCH_ENV
from gobby.worker import gate
from gobby.worker.channel import (
    WORKER_CHANNEL_FD_ENV,
    WORKER_CREDENTIAL_FD_ENV,
    WORKER_MARKER_ENV,
    serve_worker,
    take_worker_boot,
)
from gobby.worker.phase_ids import InitPhase
from gobby.worker.protocol import WORKER_PROTOCOL_VERSION

pytestmark = pytest.mark.unit

CREDENTIAL = "keepalive-gate-credential"
GENERATION = 1
KEEPALIVE_TASK = "mcp-oauth-keepalive"
MCP_SUBSCRIBER = "mcp_manager"
FRAME = struct.Struct(">I")
REPLY_TIMEOUT_SECONDS = 30.0
CONFIG = DaemonConfig(ui={"enabled": False})


@pytest.fixture(autouse=True)
def _isolated_process_state(monkeypatch: pytest.MonkeyPatch) -> Iterator[None]:
    """A clean app context, and the worker flag restored to unset after each test."""
    monkeypatch.setattr(gate, "_IN_WORKER", False)
    clear_app_context()
    yield
    clear_app_context()


class _Runtime:
    """Stands in for ConfigRuntime: it serves ``CONFIG`` and keeps registered subscribers."""

    def __init__(self, seams: _Seams) -> None:
        self._seams = seams

    async def start(self) -> SimpleNamespace:
        return SimpleNamespace(active=CONFIG)

    async def close(self) -> None:
        return None

    async def register_subscriber(self, subscriber: ServiceSubscriber) -> None:
        self._seams.subscribers[subscriber.name] = subscriber


@dataclass
class _Seams:
    """What one create saw: the marker at storage time, its subscribers and its managers."""

    marker_at_storage: list[bool] = field(default_factory=list)
    subscribers: dict[str, ServiceSubscriber] = field(default_factory=dict)
    managers: list[object] = field(default_factory=list)

    def build_mcp_manager(self) -> object:
        """Prepare the real ``mcp_manager`` subscriber, as a start or a rebuild does."""
        change = ConfigChange(
            revision=len(self.managers) + 1,
            changed_keys=frozenset(),
            previous=None,
            desired=CONFIG,
            _desired_bindings=MappingProxyType({}),
        )
        manager = self.subscribers[MCP_SUBSCRIBER].prepare(change).value
        self.managers.append(manager)
        return manager


def _patch_create_seams(monkeypatch: pytest.MonkeyPatch, seams: _Seams) -> None:
    """Replace the phase seams; create, the subscriber table and the builder run for real."""

    def storage(
        runner: Any,
        config_path: object,
        verbose: bool,
        *,
        broadcast_loop: object = None,
    ) -> None:
        seams.marker_at_storage.append(WORKER_MARKER_ENV in os.environ)
        runner.bootstrap_config = BootstrapConfig()
        runner.config_runtime = _Runtime(seams)
        runner.mcp_db_manager = None
        runner.metrics_manager = None
        # The stop state open_storage_and_config sets, which the worker's stop reads.
        runner._shutdown_requested = False
        runner._shutdown_intent = ShutdownIntent.STOP
        runner._drain_terminals_on_shutdown = False

    async def runtime_services(runner: Any) -> None:
        await services._register_stateful_services(runner)
        seams.build_mcp_manager()

    async def rollback(_runner: Any) -> None:
        return None

    monkeypatch.setattr("gobby.runner_init.open_storage_and_config", storage)
    monkeypatch.setattr("gobby.runner_init.bundled_content_refusal", lambda _runner: None)
    monkeypatch.setattr("gobby.runner_init.init_startup_content", lambda _runner: None)
    monkeypatch.setattr("gobby.agents.build_root.configure_build_root", lambda _value: None)
    monkeypatch.setattr(GobbyRunner, "_initialize_runtime_services", runtime_services)
    monkeypatch.setattr("gobby.runner_rollback.rollback_runner_resources_async", rollback)


async def _keepalive_tasks() -> int:
    """The live keepalive tasks, once the builder's thread-safe schedule calls have run."""
    for _ in range(3):
        await asyncio.sleep(0)
    return sum(
        1 for task in asyncio.all_tasks() if task.get_name() == KEEPALIVE_TASK and not task.done()
    )


async def _stop_keepalives(seams: _Seams) -> None:
    loop = asyncio.get_running_loop()
    for manager in seams.managers:
        cancel_oauth_keepalive(manager, loop)
    for _ in range(3):
        await asyncio.sleep(0)


def _credential_descriptor(payload: bytes) -> int:
    """The read end of a pipe holding ``payload``, with its write end already closed."""
    read_fd, write_fd = os.pipe()
    os.write(write_fd, payload)
    os.close(write_fd)
    return read_fd


class _Peer:
    """The supervisor's end of the worker channel."""

    def __init__(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        self._reader = reader
        self._writer = writer
        self._operation = 0

    async def send(self, command: str, body: dict[str, object]) -> dict[str, Any]:
        self._operation += 1
        payload = json.dumps(
            {
                "protocol_version": WORKER_PROTOCOL_VERSION,
                "generation": GENERATION,
                "operation_id": f"{GENERATION}:{self._operation}",
                "command": command,
                "body": body,
            },
            separators=(",", ":"),
        ).encode()
        self._writer.write(FRAME.pack(len(payload)) + payload)
        await self._writer.drain()
        async with asyncio.timeout(REPLY_TIMEOUT_SECONDS):
            (size,) = FRAME.unpack(await self._reader.readexactly(FRAME.size))
            reply: dict[str, Any] = json.loads(await self._reader.readexactly(size))
        return reply


async def _no_shutdown(_runner: object) -> None:
    return None


@contextlib.asynccontextmanager
async def _marked_worker(monkeypatch: pytest.MonkeyPatch) -> AsyncIterator[_Peer]:
    """A marked start serving its channel, handshaken and initialized through every phase."""
    credential_fd = _credential_descriptor(CREDENTIAL.encode("utf-8"))
    channel, peer_socket = socket.socketpair()
    channel_fd = channel.detach()
    monkeypatch.setenv(WORKER_MARKER_ENV, "1")
    monkeypatch.setenv(WORKER_CHANNEL_FD_ENV, str(channel_fd))
    monkeypatch.setenv(WORKER_CREDENTIAL_FD_ENV, str(credential_fd))
    monkeypatch.setenv(EPOCH_ENV, "1")
    boot = take_worker_boot()
    assert boot is not None
    # Closing the channel past READY runs the worker's stop. In process, the shutdown sequence
    # would reap pytest's own children, so it records nothing and returns.
    monkeypatch.setattr("gobby.worker.stop._shutdown_runner", _no_shutdown)
    serving = asyncio.create_task(serve_worker(boot))
    reader, writer = await asyncio.open_connection(sock=peer_socket)
    try:
        peer = _Peer(reader, writer)
        handshake = await peer.send("handshake", {"credential": CREDENTIAL})
        assert "result" in handshake, handshake
        for phase in InitPhase:
            reply = await peer.send("initialize", {"phase": phase.value})
            assert reply["result"]["status"] == "ready", reply
        yield peer
    finally:
        writer.close()
        with contextlib.suppress(OSError):
            await writer.wait_closed()
        async with asyncio.timeout(REPLY_TIMEOUT_SECONDS):
            await serving


async def test_marked_create_schedules_no_keepalive_and_python_mode_still_does(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    unmarked = _Seams()
    _patch_create_seams(monkeypatch, unmarked)
    await GobbyRunner.create(None, False)
    python_mode_tasks = await _keepalive_tasks()
    await _stop_keepalives(unmarked)
    clear_app_context()

    marked = _Seams()
    _patch_create_seams(monkeypatch, marked)
    async with _marked_worker(monkeypatch):
        marked_tasks = await _keepalive_tasks()
        await _stop_keepalives(marked)

    assert unmarked.marker_at_storage == [False]
    assert len(unmarked.managers) == 1
    assert python_mode_tasks == 1
    assert marked.marker_at_storage == [False]
    assert len(marked.managers) == 1
    assert marked_tasks == 0


async def test_marked_mcp_subscriber_rebuild_schedules_no_keepalive(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    unmarked = _Seams()
    _patch_create_seams(monkeypatch, unmarked)
    await GobbyRunner.create(None, False)
    unmarked.build_mcp_manager()
    python_mode_tasks = await _keepalive_tasks()
    await _stop_keepalives(unmarked)
    clear_app_context()

    marked = _Seams()
    _patch_create_seams(monkeypatch, marked)
    async with _marked_worker(monkeypatch):
        marked.build_mcp_manager()
        marked_tasks = await _keepalive_tasks()
        await _stop_keepalives(marked)

    assert len(unmarked.managers) == 2
    assert python_mode_tasks == 2
    assert len(marked.managers) == 2
    assert marked_tasks == 0
