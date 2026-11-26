"""Tests for the worker's lifecycle ops: the DAEMON BACK notice.

The op sends BACK only, through Python's own ``send_daemon_notice``, within the caller's budget
capped at 4.5 s, and it gives way to the worker's shutdown request: once SIGTERM sets that
request, the op answers ``{"aborted": True}`` at once, so the frame is free and Python's
shutdown sequence keeps its whole budget. In-process tests run the op under a synthetic owner;
the marked-worker test starts a child worker through the ``spawn_child`` fixture.
"""

from __future__ import annotations

import asyncio
import logging
import select
import sys
import time
from collections.abc import Callable
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

from gobby.sessions import daemon_notices
from gobby.sessions.daemon_notices import BACK_NOTICE
from gobby.worker import lifecycle_ops, ops, stop
from gobby.worker.decode import DecodeError
from gobby.worker.gate import owner_scope
from tests.worker import worker_child
from tests.worker.worker_child import (
    CHILD_REPLY_SECONDS,
    GENERATION,
    SERVING_MODE,
    _Child,
    _invoke,
)

pytestmark = [pytest.mark.unit]

OP = "restart_notice"
NOTICE_CAP_SECONDS = 4.5
# Python's shutdown sequence has 27 s from SIGTERM in the marked worker.
WORKER_STOP_SECONDS = 27.0
ABORT_BOUND_SECONDS = 0.1
HTTP_SERVE_OP = "services.start.http_serve"
BLOCKED_MARKER = "notice-blocked"
RELEASED_MARKER = "notice-released"

# The child runs the shared marked-worker child with its BACK notice blocked until cancelled,
# marking both moments in its home. The serving mode installs its own notice recorder, so the
# block wraps that recorder once it is installed; other notices are recorded as before.
_BLOCKED_NOTICE_SCRIPT = f"""
import asyncio
import os
import sys
from pathlib import Path

from gobby.sessions import daemon_notices
from tests.worker import worker_child

home = Path(os.environ["GOBBY_HOME"])
install_recorders = worker_child._install_sequence_recorders


def install_with_blocked_back(record):
    install_recorders(record)
    recorded = daemon_notices.send_daemon_notice

    async def blocked(runner, content, **kwargs):
        if content != daemon_notices.BACK_NOTICE:
            return await recorded(runner, content, **kwargs)
        (home / {BLOCKED_MARKER!r}).write_text(str(kwargs.get("timeout_seconds")), encoding="utf-8")
        try:
            await asyncio.Event().wait()
        finally:
            (home / {RELEASED_MARKER!r}).touch()

    vars(daemon_notices)["send_daemon_notice"] = blocked


vars(worker_child)["_install_sequence_recorders"] = install_with_blocked_back
worker_child.child_main(sys.argv[1:])
"""


class _Notices:
    """A stand-in for ``send_daemon_notice`` that records each call."""

    def __init__(self, error: Exception | None = None) -> None:
        self.calls: list[tuple[object, str, float]] = []
        self._error = error

    async def __call__(self, runner: object, content: str, *, timeout_seconds: float) -> None:
        self.calls.append((runner, content, timeout_seconds))
        if self._error is not None:
            raise self._error


class _ShutdownRequest:
    """The shutdown request the op races against, and the owners it was asked for."""

    def __init__(self) -> None:
        self.event = asyncio.Event()
        self.owners: list[object] = []

    def __call__(self, runner: object) -> asyncio.Event:
        self.owners.append(runner)
        return self.event


@pytest.fixture
def owner() -> SimpleNamespace:
    return SimpleNamespace(name="synthetic-owner")


@pytest.fixture
def shutdown_request(monkeypatch: pytest.MonkeyPatch) -> _ShutdownRequest:
    request = _ShutdownRequest()
    monkeypatch.setattr(stop, "shutdown_requested_event", request)
    return request


async def _restart_notice(owner: object, notice: str, timeout_seconds: str) -> object:
    with owner_scope(owner):
        return await lifecycle_ops.restart_notice(notice, timeout_seconds)


@pytest.mark.parametrize(("given", "sent"), [("3.0", 3.0), ("9", NOTICE_CAP_SECONDS)])
async def test_restart_notice_sends_back_with_the_caller_timeout(
    monkeypatch: pytest.MonkeyPatch,
    owner: SimpleNamespace,
    shutdown_request: _ShutdownRequest,
    given: str,
    sent: float,
) -> None:
    notices = _Notices()
    monkeypatch.setattr(daemon_notices, "send_daemon_notice", notices)

    result = await _restart_notice(owner, "back", given)

    assert notices.calls == [(owner, BACK_NOTICE, sent)]
    assert result is None
    assert shutdown_request.owners == [owner]


def test_restart_notice_refuses_hold() -> None:
    op = ops.OPS.get(OP)
    assert op is not None, f"{OP} is not registered"
    notice = op.params["notice"]

    assert notice.decode("back") == "back"
    with pytest.raises(DecodeError):
        notice.decode("hold")
    # No float decoder exists, so the budget travels as decimal text.
    assert op.params["timeout_seconds"].decode("4.5") == "4.5"


async def test_restart_notice_failure_is_logged_not_raised(
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
    owner: SimpleNamespace,
    shutdown_request: _ShutdownRequest,
) -> None:
    notices = _Notices(error=RuntimeError("mailbox unavailable"))
    monkeypatch.setattr(daemon_notices, "send_daemon_notice", notices)
    caplog.set_level(logging.WARNING, logger=lifecycle_ops.__name__)

    result = await _restart_notice(owner, "back", "4.5")

    assert result is None
    assert len(notices.calls) == 1, notices.calls
    warnings = [
        record.getMessage()
        for record in caplog.records
        if record.name == lifecycle_ops.__name__ and record.levelno == logging.WARNING
    ]
    assert len(warnings) == 1, warnings
    assert "restart notice failed" in warnings[0]
    assert "mailbox unavailable" in warnings[0]
    assert shutdown_request.owners == [owner]


async def test_restart_notice_aborts_on_shutdown_request(
    monkeypatch: pytest.MonkeyPatch,
    owner: SimpleNamespace,
    shutdown_request: _ShutdownRequest,
) -> None:
    entered = asyncio.Event()
    released = asyncio.Event()

    async def blocked(runner: object, content: str, *, timeout_seconds: float) -> None:
        entered.set()
        try:
            await asyncio.Event().wait()
        finally:
            released.set()

    monkeypatch.setattr(daemon_notices, "send_daemon_notice", blocked)
    with owner_scope(owner):
        task = asyncio.create_task(lifecycle_ops.restart_notice("back", "4.5"))
    try:
        await _until(lambda: entered.is_set() or task.done(), 1.0)
        assert entered.is_set(), f"the notice never started; the op returned {_outcome(task)}"

        shutdown_request.event.set()
        done, _ = await asyncio.wait({task}, timeout=ABORT_BOUND_SECONDS)

        assert task in done, f"the op did not return within {ABORT_BOUND_SECONDS} s"
        assert task.result() == {"aborted": True}
        await _until(released.is_set, 1.0)
        assert released.is_set(), "the blocked notice was not cancelled"
        assert shutdown_request.owners == [owner]
    finally:
        task.cancel()


async def _until(condition: Callable[[], bool], timeout: float) -> None:
    deadline = time.monotonic() + timeout
    while not condition() and time.monotonic() < deadline:
        await asyncio.sleep(0.01)


def _outcome(task: asyncio.Task[Any]) -> object:
    return task.result() if task.done() else "nothing yet"


def _wait_for_blocked_notice(child: _Child, marker: Path) -> dict[str, Any] | None:
    """Wait until the child's BACK notice blocks; a reply that comes first is returned."""
    deadline = time.monotonic() + CHILD_REPLY_SECONDS
    while time.monotonic() < deadline and not marker.exists():
        readable, _, _ = select.select([child.sock], [], [], 0.05)
        if readable:
            return child.read_reply()
    return None


@pytest.mark.skipif(sys.platform == "win32", reason="the worker channel is unix-only")
def test_initialized_worker_with_blocked_notice_finishes_python_sequence_inside_27_s(
    monkeypatch: pytest.MonkeyPatch,
    spawn_child: Callable[[str], _Child],
    gobby_home: Path,
) -> None:
    monkeypatch.setattr(worker_child, "CHILD_SCRIPT", _BLOCKED_NOTICE_SCRIPT)
    child = spawn_child(SERVING_MODE)
    child.reach_ready()
    bound = child.request(_invoke(HTTP_SERVE_OP, f"{GENERATION}:http", {"lifespan": []}))
    assert bound is not None and bound.get("result", {}).get("ran") is True, bound
    operation_id = f"{GENERATION}:back"
    child.send(_invoke(OP, operation_id, {"notice": "back", "timeout_seconds": "4.5"}))

    early = _wait_for_blocked_notice(child, gobby_home / BLOCKED_MARKER)
    assert early is None, f"the op replied before its notice blocked: {early}"
    assert (gobby_home / BLOCKED_MARKER).exists(), "the BACK notice never started"
    assert (gobby_home / BLOCKED_MARKER).read_text(encoding="utf-8") == str(NOTICE_CAP_SECONDS)

    sent_at = child.sigterm()

    reply = child.read_reply(timeout=WORKER_STOP_SECONDS)
    assert reply is not None, "no reply came for the blocked op"
    assert reply.get("operation_id") == operation_id, reply
    assert reply.get("result") == {"aborted": True}, reply
    remaining = max(0.0, WORKER_STOP_SECONDS - (time.monotonic() - sent_at))
    assert child.wait(timeout=remaining) == 0, f"the worker did not exit 0: {child.stderr()}"
    assert (gobby_home / RELEASED_MARKER).exists(), "the blocked notice was not cancelled"
    assert len(child.records("shutdown_entered")) == 1, child.records("shutdown_entered")
    assert child.records("shutdown_returned"), "Python's shutdown sequence did not finish"
