"""Status transitions cross the worker boundary for communications and held wakes."""

from __future__ import annotations

import asyncio
import json
from collections.abc import Callable
from datetime import UTC, datetime
from types import SimpleNamespace
from typing import Any, cast

import pytest

from gobby.events.wake_recovery import WakeReplayCoordinator
from gobby.sessions.status_events import SessionStatusTransition
from gobby.storage.inter_session_messages import InterSessionMessageManager
from gobby.storage.sessions import SessionManager
from gobby.worker import gate
from gobby.worker.facade import WorkerFacade
from gobby.worker.gate import phase_scope
from gobby.worker.phase_ids import InitPhase
from gobby.worker.session_status import session_status_transition
from tests._timing import drain_asyncio_tasks

pytestmark = pytest.mark.unit


@pytest.mark.asyncio
async def test_session_status_transition_op_rebuilds_exact_event() -> None:
    received: list[SessionStatusTransition] = []
    fail_notification = False

    async def handle_session_status_transition(transition: SessionStatusTransition) -> None:
        received.append(transition)
        if fail_notification:
            raise RuntimeError("synthetic communications fault")

    def dispatch_python_transition(*_args: object, **_kwargs: object) -> None:
        pytest.fail("the worker must not re-dispatch the native transition through Python")

    runner = SimpleNamespace(
        communications_manager=SimpleNamespace(
            handle_session_status_transition=handle_session_status_transition,
        ),
        session_manager=SimpleNamespace(_notify_status_transition=dispatch_python_transition),
    )

    async def create() -> object:
        for phase in InitPhase:
            async with phase_scope(phase, runner):
                pass
        return runner

    credential = "synthetic-worker-credential"
    facade = WorkerFacade(credential=credential, create=create)

    sequence = 0

    async def request(command: str, body: dict[str, object]) -> dict[str, Any]:
        nonlocal sequence
        sequence += 1
        envelope = json.dumps(
            {
                "protocol_version": 1,
                "generation": 1,
                "operation_id": f"1:{sequence}",
                "command": command,
                "body": body,
            }
        ).encode()
        reply: dict[str, Any] = json.loads(await facade.handle(envelope))
        return reply

    assert "result" in await request("handshake", {"credential": credential})
    for phase in InitPhase:
        reply = await request("initialize", {"phase": phase.value})
        assert reply.get("result", {}).get("status") == "ready", reply

    transitioned_at = datetime(2026, 1, 2, 3, 4, 5, 678, tzinfo=UTC)
    invocation: dict[str, object] = {
        "op": "communications.session_status_transition",
        "params": {
            "session_id": "status-session",
            "project_id": "status-project",
            "agent_run_id": None,
            "status": "expired",
            "transitioned_at": transitioned_at.isoformat(),
            "seq_num": 42,
            "source": "codex",
            "session_ref": "status#42",
        },
    }
    expected = SessionStatusTransition(
        session_id="status-session",
        project_id="status-project",
        agent_run_id=None,
        status="expired",
        transitioned_at=transitioned_at,
        seq_num=42,
        source="codex",
        session_ref="status#42",
    )

    reply = await request("invoke", invocation)
    assert "result" in reply, reply
    assert received == [expected]

    fail_notification = True
    failure = await request("invoke", invocation)
    assert failure.get("error", {}).get("code") == "op_failed", failure
    assert received == [expected, expected]

    fail_notification = False
    after_failure = await request("invoke", invocation)
    assert "result" in after_failure, after_failure
    assert received == [expected, expected, expected]


class _Replay:
    """A real replay coordinator over one seat with an undelivered wake message."""

    def __init__(self) -> None:
        self.dispatched: list[str] = []
        self.coordinator = WakeReplayCoordinator(
            message_manager=cast(
                InterSessionMessageManager,
                SimpleNamespace(
                    get_undelivered_wake_recipients=lambda: [],
                    get_undelivered_wake_messages=lambda _session_id: ["held message"],
                ),
            ),
            session_manager=cast(
                SessionManager,
                SimpleNamespace(register_status_transition_listener=lambda _listener: None),
            ),
            dispatcher=self,
            run_db=self._run_db,
        )

    @staticmethod
    async def _run_db(func: Callable[..., Any], *args: Any) -> Any:
        return func(*args)

    async def dispatch_live_wake(self, session_id: str) -> dict[str, Any]:
        self.dispatched.append(session_id)
        return {"delivered": True}

    async def open(self) -> None:
        self.coordinator.bind_owner_loop(asyncio.get_running_loop())
        await self.coordinator.open()


async def _relay(status: str) -> None:
    await session_status_transition(
        session_id="held-seat",
        project_id="status-project",
        agent_run_id=None,
        status=status,
        transitioned_at=datetime(2026, 1, 2, tzinfo=UTC).isoformat(),
        seq_num=7,
        source="claude",
        session_ref="status#7",
    )
    await drain_asyncio_tasks(cycles=5)


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("status", "replayed"),
    [
        ("idle", ["held-seat"]),
        ("paused", ["held-seat"]),
        ("waiting", ["held-seat"]),
        ("active", []),
    ],
)
async def test_native_turn_end_replays_held_wakes_once_without_communications(
    monkeypatch: pytest.MonkeyPatch, status: str, replayed: list[str]
) -> None:
    replay = _Replay()
    await replay.open()
    runner = SimpleNamespace(wake_replay_coordinator=replay.coordinator)
    monkeypatch.setattr(gate, "current_owner", lambda: runner)

    await _relay(status)

    assert replay.dispatched == replayed


@pytest.mark.asyncio
async def test_replay_failure_keeps_the_communications_notice(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    attempts: list[str] = []
    received: list[str] = []

    def failing_replay(transition: SessionStatusTransition) -> None:
        attempts.append(transition.session_id)
        raise OSError("synthetic replay fault")

    async def notice(transition: SessionStatusTransition) -> None:
        received.append(transition.session_id)

    runner = SimpleNamespace(
        wake_replay_coordinator=SimpleNamespace(on_status_transition=failing_replay),
        communications_manager=SimpleNamespace(handle_session_status_transition=notice),
    )
    monkeypatch.setattr(gate, "current_owner", lambda: runner)

    await _relay("idle")

    assert attempts == ["held-seat"]
    assert received == ["held-seat"]


@pytest.mark.asyncio
async def test_replay_stays_silent_until_its_recovery_step_opens_it(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A native replay owner suppresses the op that opens this one, so only one replays."""
    replay = _Replay()
    runner = SimpleNamespace(wake_replay_coordinator=replay.coordinator)
    monkeypatch.setattr(gate, "current_owner", lambda: runner)

    await _relay("idle")
    assert replay.dispatched == []

    await replay.open()
    assert replay.dispatched == ["held-seat"]
