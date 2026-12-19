"""Exactly-once pin for the D75 handoff delivery op against the real claim.

Runs on an isolated test hub (the run seat sets DATABASE_URL; never the daemon hub).
Only the final scheduler is a recording fake: ``claim_staged_handoff_delivery`` decides.
A native after_tool hop, a native stop hop, a repeated after_tool hop and the restart
pickup together schedule one delivery.
"""

import asyncio
import json
from types import SimpleNamespace
from unittest.mock import MagicMock, patch

import pytest

from gobby.hooks.terminal_handoff_delivery import resume_dead_handoff_dispatches
from gobby.sessions.handoff import (
    HANDOFF_DISPATCH_GATE_VARIABLE,
    PENDING_HANDOFF_VARIABLE,
    stage_handoff_attempt,
)
from gobby.sessions.handoff_records import build_handoff_payload
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.sessions import SessionManager
from gobby.utils import machine_id
from gobby.workflows.state_manager import SessionVariableManager
from tests.fixtures.postgres import TEST_USER_ID
from tests.worker.op_invoke import invoke_op

pytestmark = pytest.mark.unit

SESSION = "32000000-0000-4000-8000-000000000041"
PROJECT = "32000000-0000-4000-8000-000000000043"
MACHINE = "32000000-0000-4000-8000-000000000042"
EXTERNAL = "exactly-once-provider-id"
ATTEMPT = "e" * 32
_DELIVERY = "gobby.hooks.terminal_handoff_delivery"


def _stage(hub_db: HubDatabase) -> SessionManager:
    hub_db.execute(
        "INSERT INTO machines (id, hostname, owner_user_id) VALUES (%s, %s, %s)"
        " ON CONFLICT (id) DO NOTHING",
        (MACHINE, "exactly-once", TEST_USER_ID),
    )
    hub_db.execute("INSERT INTO projects (id, name) VALUES (%s, %s)", (PROJECT, "exactly-once"))
    hub_db.execute(
        "INSERT INTO sessions (id, external_id, machine_id, source, project_id, session_type, "
        "terminal_context) VALUES (%s, %s, %s, 'claude', %s, 'terminal', %s)",
        (SESSION, EXTERNAL, MACHINE, PROJECT, json.dumps({"gobby_session_id": SESSION})),
    )
    stage_handoff_attempt(
        hub_db,
        SESSION,
        attempt_id=ATTEMPT,
        handoff=build_handoff_payload(current_state="working", next_steps=["continue"]),
    )
    SessionVariableManager(hub_db).merge_variables(
        SESSION,
        {
            HANDOFF_DISPATCH_GATE_VARIABLE: {
                "handoff_staged": True,
                "delivery_pending": True,
                "attempt_id": ATTEMPT,
                "clear_session": False,
            }
        },
    )
    return SessionManager(hub_db)


def _params(entry: str) -> dict[str, object]:
    tool = entry == "after_tool"
    return {
        "entry": entry,
        "session_id": SESSION,
        "machine_id": MACHINE,
        "project_id": PROJECT,
        "source": "claude",
        "external_id": EXTERNAL,
        "mcp_server": "gobby-sessions" if tool else None,
        "mcp_tool": "set_handoff" if tool else None,
        "tool_output": (
            {
                "success": True,
                "result": {
                    "handoff_staged": True,
                    "delivery_pending": True,
                    "session_id": SESSION,
                    "attempt_id": ATTEMPT,
                    "clear_session": False,
                },
            }
            if tool
            else None
        ),
        "tool_outcome": {"status": "succeeded"} if tool else None,
    }


async def test_native_hops_and_restart_pickup_schedule_one_delivery(
    hub_db: HubDatabase, monkeypatch: pytest.MonkeyPatch
) -> None:
    session_manager = _stage(hub_db)
    owner = SimpleNamespace(
        database=hub_db,
        session_manager=session_manager,
        managed_credential_manager=None,
        main_loop=asyncio.get_running_loop(),
        terminal_manager=None,
        terminal_runtime_registry=None,
    )
    monkeypatch.setattr(machine_id, "get_machine_id", lambda: MACHINE)

    with patch(f"{_DELIVERY}._schedule_claimed_delivery", return_value=True) as schedule:
        first = await invoke_op(owner, "handoff_delivery", _params("after_tool"))
        stop = await invoke_op(owner, "handoff_delivery", _params("stop"))
        again = await invoke_op(owner, "handoff_delivery", _params("after_tool"))
        swept = resume_dead_handoff_dispatches(
            MACHINE,
            session_manager=session_manager,
            agent_run_manager=MagicMock(),
            event_loop=asyncio.get_running_loop(),
            terminal_manager=None,
            terminal_runtime_registry=None,
        )

    for response in (first, stop, again):
        assert response.error is None, response
    assert (first.result, stop.result, again.result, swept) == (True, False, False, 0)
    schedule.assert_called_once()
    claimed = schedule.call_args.args[0]
    assert claimed.session_id == SESSION
    assert claimed.attempt_id == ATTEMPT
    marker = SessionVariableManager(hub_db).get_variables(SESSION)[PENDING_HANDOFF_VARIABLE]
    assert marker["attempt_id"] == ATTEMPT
    assert marker["dispatch_started_at"] is not None
