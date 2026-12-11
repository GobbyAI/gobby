"""Status transitions cross the worker boundary only for communications."""

from __future__ import annotations

import json
from datetime import UTC, datetime
from types import SimpleNamespace
from typing import Any

import pytest

from gobby.sessions.status_events import SessionStatusTransition
from gobby.worker.facade import WorkerFacade
from gobby.worker.gate import phase_scope
from gobby.worker.phase_ids import InitPhase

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
