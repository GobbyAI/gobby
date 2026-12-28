"""A one-shot CLI without SessionEnd completes on a clean exit (#23778)."""

from __future__ import annotations

import asyncio
from typing import Any
from unittest.mock import patch
from uuid import uuid4

import pytest

from gobby.agents.lifecycle_monitor import AgentLifecycleMonitor
from gobby.events.completion_registry import CompletionEventRegistry
from gobby.hooks.session_coordinator import SessionCoordinator
from gobby.sessions.turn_lifecycle import TurnDisposition, TurnEvidence, TurnLifecycleReducer
from gobby.storage.agents import AgentRun, LocalAgentRunManager
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.machines import LocalMachineManager
from gobby.storage.sessions import SessionManager
from tests.agents.test_lifecycle_monitor import (
    DETECTION_REGISTRY,
    LOCAL_MACHINE_ID,
    LifecycleRuntime,
    _fake_terminal_services,
    _make_terminal_run,
)
from tests.fixtures.isolated_checkout import patch_local_machine_id
from tests.fixtures.postgres import TEST_USER_ID

pytestmark = pytest.mark.unit

ANSWER = "#### Command 4\nPROBE_FILE_GONE"


def _exited_run(
    temp_db: HubDatabase,
    session_manager: SessionManager,
    project_id: str,
    *,
    provider: str,
    disposition: TurnDisposition | None,
    terminal_exited: bool = True,
) -> tuple[AgentLifecycleMonitor, LocalAgentRunManager, AgentRun]:
    """A spawned run whose child answered and whose terminal may have exited."""
    parent = session_manager.register(
        external_id=f"print-parent-{uuid4()}",
        machine_id=LOCAL_MACHINE_ID,
        source="claude",
        project_id=project_id,
    )
    child = session_manager.register(
        external_id=f"print-child-{uuid4()}",
        machine_id=LOCAL_MACHINE_ID,
        source=provider,
        project_id=project_id,
        parent_session_id=parent.id,
        agent_depth=1,
    )
    runs = LocalAgentRunManager(temp_db)
    services = _fake_terminal_services(temp_db, LifecycleRuntime(backend="native"))
    run = _make_terminal_run(
        runs,
        parent.to_dict(),
        run_id=str(uuid4()),
        child_session_id=child.id,
        provider=provider,
        backend="native",
    )
    assert run.terminal_id is not None
    session_manager.update_stats(
        child.id, turn_count=1, tool_call_count=4, last_assistant_content=ANSWER
    )
    lifecycle = TurnLifecycleReducer(session_manager)
    lifecycle.begin_turn(child.id, TurnEvidence(source=provider))
    if disposition is not None:
        lifecycle.end_turn(child.id, disposition, TurnEvidence(source=provider, generation=1))

    completion = CompletionEventRegistry()
    coordinator = SessionCoordinator(agent_run_manager=runs)
    coordinator.set_completion_registry(completion)
    monitor = AgentLifecycleMonitor(
        agent_run_manager=runs,
        db=temp_db,
        detection_registry=DETECTION_REGISTRY,
        session_manager=session_manager,
        completion_registry=completion,
        terminal_services=services,
    )
    monitor.set_session_coordinator(coordinator)
    if terminal_exited:
        assert services.manager.mark_exited(run.terminal_id) is not None
    return monitor, runs, run


@pytest.mark.asyncio
async def test_clean_print_exit_completes_with_the_answer(
    temp_db: HubDatabase,
    session_manager: SessionManager,
    sample_project: dict[str, Any],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    patch_local_machine_id(monkeypatch, LOCAL_MACHINE_ID)
    monitor, runs, run = _exited_run(
        temp_db,
        session_manager,
        sample_project["id"],
        provider="agy",
        disposition="completed",
    )

    assert await monitor.check_unhealthy_agents() == 1

    stored = runs.get(run.id)
    assert stored is not None
    assert stored.status == "success"
    assert stored.result == ANSWER
    assert stored.error is None
    assert await monitor.check_unhealthy_agents() == 0


@pytest.mark.asyncio
@pytest.mark.parametrize("terminal_exited", [False, True])
async def test_interactive_agy_turn_end_distinguishes_live_pane_from_death(
    temp_db: HubDatabase,
    session_manager: SessionManager,
    sample_project: dict[str, Any],
    monkeypatch: pytest.MonkeyPatch,
    terminal_exited: bool,
) -> None:
    patch_local_machine_id(monkeypatch, LOCAL_MACHINE_ID)
    monitor, runs, run = _exited_run(
        temp_db,
        session_manager,
        sample_project["id"],
        provider="agy",
        disposition="completed",
        terminal_exited=terminal_exited,
    )
    updated = runs.update_resume_metadata(
        run.id, {"execution_mode": "interactive", "provider_cli_mode": "terminal"}
    )
    assert updated is not None and updated.is_interactive

    assert await monitor.check_unhealthy_agents() == int(terminal_exited)

    stored = runs.get(run.id)
    assert stored is not None
    if terminal_exited:
        assert stored.status == "error"
        assert stored.error is not None
        assert stored.error.startswith("terminal session died unexpectedly")
    else:
        assert stored.status == "running"
        assert stored.error is None


@pytest.mark.asyncio
async def test_unsettled_completion_fails_on_the_next_pass(
    temp_db: HubDatabase,
    session_manager: SessionManager,
    sample_project: dict[str, Any],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    patch_local_machine_id(monkeypatch, LOCAL_MACHINE_ID)
    monitor, runs, run = _exited_run(
        temp_db,
        session_manager,
        sample_project["id"],
        provider="agy",
        disposition="completed",
    )

    # complete_agent_run swallows this, so the run stays running after the call.
    with patch.object(
        SessionCoordinator,
        "_terminate_agent_run",
        autospec=True,
        side_effect=RuntimeError("terminal delivery unavailable"),
    ) as terminate:
        assert await monitor.check_unhealthy_agents() == 0
        pending = runs.get(run.id)
        assert pending is not None
        assert pending.status == "running"
        assert await monitor.check_unhealthy_agents() == 1
        assert await monitor.check_unhealthy_agents() == 0

    assert terminate.call_count == 1
    stored = runs.get(run.id)
    assert stored is not None
    assert stored.status == "error"
    assert stored.error is not None
    assert stored.error.startswith(
        "agent exited after its last turn completed, but its completion did not settle"
    )


@pytest.mark.asyncio
async def test_completion_queued_past_the_delivery_wait_still_settles_as_success(
    temp_db: HubDatabase,
    session_manager: SessionManager,
    sample_project: dict[str, Any],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    patch_local_machine_id(monkeypatch, LOCAL_MACHINE_ID)
    monitor, runs, run = _exited_run(
        temp_db,
        session_manager,
        sample_project["id"],
        provider="agy",
        disposition="completed",
    )
    queued: list[tuple[SessionCoordinator, dict[str, Any]]] = []

    def delivery_timed_out(coordinator: SessionCoordinator, **kwargs: Any) -> None:
        # The real wait gives up after 20s and leaves the inline completion queued.
        queued.append((coordinator, kwargs))

    with patch.object(
        SessionCoordinator,
        "_terminate_agent_run",
        autospec=True,
        side_effect=delivery_timed_out,
    ):
        assert await monitor.check_unhealthy_agents() == 0
        pending = runs.get(run.id)
        assert pending is not None
        assert pending.status == "running"

        [(coordinator, kwargs)] = queued
        # The inline completion blocks on the coordinator's loop, which is this test's loop.
        await asyncio.to_thread(
            SessionCoordinator._terminate_agent_run_inline, coordinator, **kwargs
        )
        assert await monitor.check_unhealthy_agents() == 0

    stored = runs.get(run.id)
    assert stored is not None
    assert stored.status == "success"
    assert stored.result == ANSWER
    assert stored.error is None


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("provider", "disposition", "reason"),
    [
        pytest.param("agy", None, "terminal session died unexpectedly", id="agy-died-mid-turn"),
        pytest.param(
            "agy",
            "ended_non_user",
            "agent exited after its last turn ended without completing (ended_non_user)",
            id="agy-error-stop",
        ),
        # SessionEnd stays the clean-exit authority for a CLI that has the hook.
        pytest.param(
            "droid", "completed", "terminal session died unexpectedly", id="droid-no-session-end"
        ),
    ],
)
async def test_exit_without_a_completed_last_turn_still_fails(
    temp_db: HubDatabase,
    session_manager: SessionManager,
    sample_project: dict[str, Any],
    monkeypatch: pytest.MonkeyPatch,
    provider: str,
    disposition: TurnDisposition | None,
    reason: str,
) -> None:
    patch_local_machine_id(monkeypatch, LOCAL_MACHINE_ID)
    monitor, runs, run = _exited_run(
        temp_db,
        session_manager,
        sample_project["id"],
        provider=provider,
        disposition=disposition,
    )

    assert await monitor.check_unhealthy_agents() == 1

    stored = runs.get(run.id)
    assert stored is not None
    assert stored.status == "error"
    assert stored.error is not None
    assert stored.error.startswith(reason)
    assert await monitor.check_unhealthy_agents() == 0


@pytest.mark.asyncio
async def test_remote_agy_completion_counts_its_forwarded_turns(
    temp_db: HubDatabase,
    session_manager: SessionManager,
    sample_project: dict[str, Any],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A node run's completed turn came as forwarded hooks, so its reducer count completes it."""
    patch_local_machine_id(monkeypatch, LOCAL_MACHINE_ID)
    monitor, runs, run = _exited_run(
        temp_db,
        session_manager,
        sample_project["id"],
        provider="agy",
        disposition="completed",
    )
    node_machine = str(uuid4())
    LocalMachineManager(temp_db).upsert_seen(node_machine, TEST_USER_ID)
    temp_db.execute("UPDATE agent_runs SET machine_id = %s WHERE id = %s", (node_machine, run.id))
    temp_db.execute(
        "UPDATE sessions SET turn_count = 0, tool_call_count = 0 WHERE id = %s",
        (run.child_session_id,),
    )
    stored = runs.get(run.id)
    assert stored is not None

    assert await monitor._health_monitor._dead_terminal_reason(stored) is None

    completed = runs.get(run.id)
    assert completed is not None
    assert completed.status == "success"
