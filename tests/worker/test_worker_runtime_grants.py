"""The marked worker binds the runtime lease view and the front-door secret at READY.

Python mode binds a ``RuntimeLeaseView`` before create and calls ``_bind_runtime_grants`` once
the runner exists, so the front-door secret gdaemon handed over reaches ``AuthService``. The
marked worker must reach the same bound state by READY, before the stop is armed; otherwise
every request gdaemon authenticates and forwards fails Python's auth with 401.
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
from typing import Any
from unittest.mock import AsyncMock, MagicMock

import pytest

from gobby.runner import run_gobby
from gobby.runtime_grants.lease_view import RuntimeLeaseView, current_lease
from gobby.servers.auth_service import AuthService
from gobby.worker.channel import WorkerBoot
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
FRONT_DOOR_SECRET = "front-door-test-secret"
SIGNING_SECRET = "grant-signing-test-secret"
FENCING_EPOCH = 41
FRONT_DOOR_HEADERS = {
    "X-Gobby-Front-Door": FRONT_DOOR_SECRET,
    "X-Gobby-User-Id": "operator",
    "X-Gobby-Machine-Id": "worker-grants-test",
    "X-Gobby-Key-Id": "operator-key",
}


class _Runner:
    """The runner a synthetic create returns: an HTTP server with a real AuthService."""

    def __init__(self) -> None:
        self.worker_form = True
        self._shutdown_requested = False
        self.request_shutdown = MagicMock(name="request_shutdown")
        self.config_runtime = MagicMock(name="config_runtime")
        self.daemon_lease: RuntimeLeaseView | None = None
        self.http_server = SimpleNamespace(
            auth_service=AuthService(MagicMock(name="database_getter")), grant_service=None
        )


class _Row:
    def fetchone(self) -> tuple[int, str]:
        return (FENCING_EPOCH, SIGNING_SECRET)


class _Connection:
    """The deployment_runtime row gdaemon's lease wrote, without a database."""

    def __enter__(self) -> _Connection:
        return self

    def __exit__(self, *_exc: object) -> None:
        return None

    def execute(self, _query: str, _params: tuple[str, ...]) -> _Row:
        return _Row()


@pytest.fixture
def restore_signals() -> Iterator[None]:
    """Put SIGTERM and SIGINT back as they were after the stop armed its handlers."""
    saved = {signum: signal.getsignal(signum) for signum in (signal.SIGTERM, signal.SIGINT)}
    yield
    for signum, handler in saved.items():
        signal.signal(signum, handler)


def _create(runner: _Runner, seen: dict[str, object]) -> Callable[[], Coroutine[Any, Any, object]]:
    async def create() -> object:
        for phase in InitPhase:
            async with phase_scope(phase, runner):
                pass
        seen["lease_during_create"] = current_lease()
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


async def test_marked_worker_binds_the_lease_and_front_door_secret_by_ready(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, restore_signals: None
) -> None:
    config_path = tmp_path / "bootstrap.yaml"
    config_path.write_text(
        f"database_url: postgresql://localhost/gobby\nfiles_home: {tmp_path / 'files'}\n",
        encoding="utf-8",
    )
    config_path.chmod(0o600)
    runner = _Runner()
    seen: dict[str, object] = {}
    armed_with: list[tuple[str | None, RuntimeLeaseView | None]] = []
    from gobby.worker import stop

    real_arm = stop.arm_stop

    def recording_arm(target: object, *args: Any) -> None:
        identity = runner.http_server.auth_service.verified_front_door_identity(FRONT_DOOR_HEADERS)
        armed_with.append((identity.user_id if identity else None, current_lease()))
        real_arm(target, *args)

    def factory(
        _config_path: Path | None, _verbose: bool
    ) -> Callable[[], Coroutine[Any, Any, object]]:
        return _create(runner, seen)

    monkeypatch.setattr("gobby.worker.facade.runner_create_factory", factory)
    monkeypatch.setattr("gobby.worker.stop.arm_stop", recording_arm)
    # Closing the channel past READY runs the worker's stop. In process, the shutdown sequence
    # would reap pytest's own children, so it is a no-op here.
    monkeypatch.setattr("gobby.worker.stop._shutdown_runner", AsyncMock(name="shutdown_runner"))
    monkeypatch.setattr("gobby.runner_backend._front_door_secret", FRONT_DOOR_SECRET)
    monkeypatch.setattr(
        "gobby.runtime_grants.lease_view.psycopg.connect", lambda *_a, **_kw: _Connection()
    )
    monkeypatch.setattr("gobby.utils.machine_id.require_machine_id", lambda: "worker-grants-test")
    monkeypatch.setattr("gobby.deployment.deployment_token", lambda: "worker-grants-test")
    parent, child = socket.socketpair()
    reader, writer = await asyncio.open_connection(sock=parent)
    serve = asyncio.create_task(
        run_gobby(
            config_path=config_path,
            worker=WorkerBoot(
                channel_fd=child.detach(), fencing_epoch=FENCING_EPOCH, credential=CREDENTIAL
            ),
        )
    )
    try:
        await _exchange(reader, writer, _handshake())
        for phase in PHASES:
            reply = await _exchange(reader, writer, _initialize(phase))
            assert reply["result"]["status"] == "ready", reply
        bound_lease = current_lease()
        bound_authority = (
            (bound_lease.fencing_epoch, bound_lease.grant_signing_secret) if bound_lease else None
        )
        identity = runner.http_server.auth_service.verified_front_door_identity(FRONT_DOOR_HEADERS)
    finally:
        writer.close()
        async with asyncio.timeout(REPLY_SECONDS):
            await serve
        for signum in (signal.SIGTERM, signal.SIGINT):
            asyncio.get_running_loop().remove_signal_handler(signum)

    assert bound_lease is not None, "current_lease() was unbound at READY"
    assert bound_authority == (FENCING_EPOCH, SIGNING_SECRET)
    assert seen["lease_during_create"] is bound_lease, "create ran without the bound view"
    assert runner.daemon_lease is bound_lease
    assert identity is not None, "AuthService has no front-door secret at READY"
    assert identity.user_id == "operator"
    assert runner.http_server.grant_service is not None, "no grant service was bound"
    assert armed_with == [("operator", bound_lease)], "the stop armed before the grants bound"
    assert current_lease() is None, "the worker kept its lease view after it stopped"
