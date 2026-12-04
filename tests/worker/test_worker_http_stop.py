"""An HTTP stop reaches the marked worker's armed stop, as SIGTERM does.

In Python mode the admin shutdown route sets ``_shutdown_requested`` through
``runner.request_shutdown`` and ``run_daemon``'s wait loop sees the flag. A marked worker past
READY has no ``run_daemon``: its armed stop task must see the same request and run Python's
shutdown sequence once.
"""

from __future__ import annotations

import asyncio
import json
import signal
import socket
import sys
from collections.abc import Callable, Coroutine, Iterator
from pathlib import Path
from types import SimpleNamespace
from typing import Any, cast
from unittest.mock import AsyncMock, MagicMock

import httpx
import pytest
from fastapi import APIRouter, FastAPI

from gobby.runner import GobbyRunner
from gobby.servers.routes.admin import _lifecycle
from gobby.servers.routes.admin._lifecycle import register_lifecycle_routes
from gobby.shutdown_intent import ShutdownIntent
from gobby.worker.channel import WorkerBoot, serve_worker
from gobby.worker.gate import phase_scope
from gobby.worker.phase_ids import InitPhase
from tests.worker.worker_child import (
    CREDENTIAL,
    FRAME,
    PHASES,
    _frame,
    _handshake,
    _initialize,
)

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(sys.platform == "win32", reason="the worker channel is unix-only"),
]

REPLY_SECONDS = 10.0
# Python mode's run_daemon notices the flag within its 0.5 s poll; the worker gets the same
# order of bound, with room for a loaded host.
STOP_SECONDS = 5.0


class _Runner:
    """A worker-form runner with GobbyRunner's own request_shutdown."""

    request_shutdown = GobbyRunner.request_shutdown

    def __init__(self) -> None:
        self.worker_form = True
        self._shutdown_requested = False
        self._shutdown_intent: ShutdownIntent | None = None
        self._drain_terminals_on_shutdown = False
        self.cron_scheduler = None
        self.worker_http_server = MagicMock(name="worker_http_server")
        self.worker_http_task: asyncio.Task[None] | None = None


class _Server:
    """The HTTP server the admin router reads: the runner, the operator principal, run_db."""

    def __init__(self, runner: _Runner) -> None:
        self._runner = runner
        self.auth_service = SimpleNamespace(request_principal=lambda _request: None)

    def get_runner(self) -> _Runner:
        return self._runner

    async def run_db(self, func: Any, *args: Any, **kwargs: Any) -> Any:
        return func(*args, **kwargs)


@pytest.fixture
def restore_signals() -> Iterator[None]:
    """Put SIGTERM and SIGINT back as they were after the stop armed its handlers."""
    saved = {signum: signal.getsignal(signum) for signum in (signal.SIGTERM, signal.SIGINT)}
    yield
    for signum, handler in saved.items():
        signal.signal(signum, handler)


def _create(runner: _Runner) -> Callable[[], Coroutine[Any, Any, object]]:
    async def create() -> object:
        for phase in InitPhase:
            async with phase_scope(phase, runner):
                pass
        return runner

    return create


async def _exchange(
    reader: asyncio.StreamReader, writer: asyncio.StreamWriter, request: bytes
) -> dict[str, Any]:
    async with asyncio.timeout(REPLY_SECONDS):
        writer.write(_frame(request))
        await writer.drain()
        (size,) = FRAME.unpack(await reader.readexactly(FRAME.size))
        reply: dict[str, Any] = json.loads(await reader.readexactly(size))
    return reply


async def _finished() -> None:
    return None


async def test_http_shutdown_runs_the_armed_workers_shutdown_sequence_once(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, restore_signals: None
) -> None:
    monkeypatch.setenv("GOBBY_HOME", str(tmp_path))
    runner = _Runner()
    runner.worker_http_task = asyncio.create_task(_finished())
    await runner.worker_http_task
    entered = asyncio.Event()
    calls: list[object] = []

    async def recording_shutdown(target: object, *_args: object, **_kwargs: object) -> None:
        calls.append(target)
        entered.set()

    def factory(
        _config_path: Path | None, _verbose: bool
    ) -> Callable[[], Coroutine[Any, Any, object]]:
        return _create(runner)

    monkeypatch.setattr("gobby.worker.facade.runner_create_factory", factory)
    monkeypatch.setattr(
        "gobby.runner_lifecycle_shutdown.shutdown_daemon_services", recording_shutdown
    )
    monkeypatch.setattr(_lifecycle, "require_machine_id", lambda: "worker-http-stop-test")
    monkeypatch.setattr(_lifecycle, "_prepare_handoff_shutdown", AsyncMock())
    router = APIRouter(prefix="/api/admin")
    register_lifecycle_routes(router, cast(Any, _Server(runner)))
    app = FastAPI()
    app.include_router(router)

    parent, child = socket.socketpair()
    reader, writer = await asyncio.open_connection(sock=parent)
    serve = asyncio.create_task(
        serve_worker(WorkerBoot(channel_fd=child.detach(), fencing_epoch=1, credential=CREDENTIAL))
    )
    try:
        await _exchange(reader, writer, _handshake())
        for phase in PHASES:
            reply = await _exchange(reader, writer, _initialize(phase))
            assert reply["result"]["status"] == "ready", reply
        transport = httpx.ASGITransport(app=app)
        async with httpx.AsyncClient(transport=transport, base_url="http://worker") as client:
            response = await client.post("/api/admin/shutdown")
        assert response.status_code == 200, response.text
        assert response.json()["status"] == "shutting_down"
        try:
            async with asyncio.timeout(STOP_SECONDS):
                await entered.wait()
        except TimeoutError:
            pytest.fail("the HTTP stop never reached the worker's shutdown sequence")
        async with asyncio.timeout(REPLY_SECONDS):
            await serve
    finally:
        writer.close()
        if not serve.done():
            serve.cancel()
        for signum in (signal.SIGTERM, signal.SIGINT):
            asyncio.get_running_loop().remove_signal_handler(signum)

    assert calls == [runner], "the shutdown sequence did not run exactly once for the runner"
    assert runner._shutdown_intent is ShutdownIntent.STOP


async def test_a_channel_close_inside_the_poll_window_still_runs_an_http_requested_stop(
    monkeypatch: pytest.MonkeyPatch, restore_signals: None
) -> None:
    from gobby.worker import stop

    runner = _Runner()
    ran: list[object] = []
    closed = MagicMock(name="close_channel")

    async def recording_shutdown(target: object) -> None:
        ran.append(target)

    monkeypatch.setattr(stop, "_shutdown_runner", recording_shutdown)
    try:
        stop.arm_stop(runner, asyncio.Lock(), closed)
        # The route's request: the flag only, which the stop's poll has not yet seen.
        assert _lifecycle._request_runner_shutdown(cast(Any, _Server(runner)), ShutdownIntent.STOP)
        async with asyncio.timeout(REPLY_SECONDS):
            await stop.settle_stop(runner)
    finally:
        for signum in (signal.SIGTERM, signal.SIGINT):
            asyncio.get_running_loop().remove_signal_handler(signum)

    assert ran == [runner], "the serve loop's settle dropped an HTTP-requested stop"
    closed.assert_called_once_with()
