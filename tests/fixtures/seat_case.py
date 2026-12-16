"""A landing case for seat tests: Gobby home and worktrees sit under the test's directory."""

from __future__ import annotations

from pathlib import Path
from unittest.mock import AsyncMock

import pytest

from gobby.code_index.gcode_gateway import GcodeGateway
from gobby.storage.agents import LocalAgentRunManager
from gobby.storage.machines import LocalMachineManager
from gobby.storage.session_models import Session
from gobby.storage.sessions import SessionManager
from gobby.utils.machine_id import require_machine_id
from gobby.workflows.state_manager import SessionVariableManager
from tests.fixtures.landing_case import LandingCase
from tests.fixtures.postgres import TEST_USER_ID


def make_seat_case(
    case: LandingCase, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> LandingCase:
    """Point HOME and the worktree root inside the test and register this machine."""
    monkeypatch.setenv("HOME", str(tmp_path / "home"))
    monkeypatch.setattr(
        "gobby.worktrees.creation.WORKTREES_ROOT", tmp_path / "home" / ".gobby" / "worktrees"
    )
    monkeypatch.setattr(GcodeGateway, "pin_project", AsyncMock())
    LocalMachineManager(case.db).upsert_seen(require_machine_id(), TEST_USER_ID, hostname="local")
    return case


def running_seat(case: LandingCase, parent: str, agent_type: str) -> Session:
    """A seat ``parent`` launched as ``agent_type``, with its running run bound to it."""
    child = case.session(agent_type, parent=parent)
    runs = LocalAgentRunManager(case.db)
    run = runs.create(
        parent_session_id=parent,
        provider="claude",
        prompt=f"Run the {agent_type} seat.",
        agent_name=agent_type,
        child_session_id=child,
    )
    started = runs.start(run.id)
    assert started is not None and started.status == "running"
    SessionVariableManager(case.db).merge_variables(child, {"_agent_type": agent_type})
    seat = SessionManager(case.db).update_terminal_pickup_metadata(child, agent_run_id=run.id)
    assert seat is not None and seat.agent_run_id == run.id
    return seat
