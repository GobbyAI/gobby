"""Record Python pipeline maintenance against an isolated database."""

from __future__ import annotations

import asyncio
import json
import os
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import TYPE_CHECKING

import pytest

from gobby.runner_maintenance import storage_hygiene
from gobby.storage.agents import LocalAgentRunManager
from gobby.storage.pipelines import LocalPipelineExecutionManager
from gobby.storage.sessions import SessionManager
from gobby.storage.tasks._manager import LocalTaskManager
from gobby.workflows import pipeline_heartbeat
from tests.fixtures.postgres import TEST_USER_ID

if TYPE_CHECKING:
    from collections.abc import Callable

    from gobby.storage.hub.protocol import HubDatabase

PROJECT = "d0274470-0000-4000-8000-000000000001"
MACHINE = "d0274470-0000-4000-8000-000000000002"
HEARTBEAT_TIME = datetime(2030, 1, 1, tzinfo=UTC)
FIXTURE = Path(__file__).parent / "pipeline_execution" / "maintenance.json"


async def _inline_db[Result, **Args](
    operation: Callable[Args, Result], *args: Args.args, **kwargs: Args.kwargs
) -> Result:
    return operation(*args, **kwargs)


async def _heartbeat_observations(
    db: HubDatabase, store: LocalPipelineExecutionManager, monkeypatch: pytest.MonkeyPatch
) -> dict[str, object]:
    sessions = SessionManager(db)
    live = sessions.register("maintenance-live", MACHINE, "codex", PROJECT).id
    dead = sessions.register("maintenance-dead", MACHINE, "codex", PROJECT).id
    db.execute("UPDATE sessions SET status = 'stopped' WHERE id = %s", (dead,))
    tasks = LocalTaskManager(db)
    agents = LocalAgentRunManager(db)
    execution_cases = (
        ("older-pending", "pending", None, 121),
        ("older-running-dead", "running", dead, 121),
        ("older-running-live", "running", live, 121),
        ("at-cutoff", "running", dead, 120),
        ("newer-running", "running", dead, 119),
    )
    execution_ids: dict[str, str] = {}
    for name, status, session, age in execution_cases:
        execution = store.create_execution(pipeline_name=name, session_id=session)
        execution_ids[name] = execution.id
        db.execute(
            "UPDATE pipeline_executions SET status = %s, updated_at = %s WHERE id = %s",
            (status, HEARTBEAT_TIME - timedelta(seconds=age), execution.id),
        )

    task_ids: dict[str, str] = {}
    for name, owner in (("live-owner", live), ("stopped-owner", dead)):
        task = tasks.create_task(title=name, task_type="task", project_id=PROJECT)
        task_ids[name] = task.id
        db.execute("UPDATE tasks SET claimed_by_session_id = %s WHERE id = %s", (owner, task.id))

    outcomes: list[str] = []

    def observe_metric(_component: str, outcome: str) -> None:
        outcomes.append(outcome)

    monkeypatch.setattr("gobby.storage.pipeline_executions.utc_now", lambda: HEARTBEAT_TIME)
    monkeypatch.setattr(pipeline_heartbeat, "record_automation_event", observe_metric)
    heartbeat = pipeline_heartbeat.PipelineHeartbeat(
        store, agents, task_manager=tasks, session_manager=sessions, run_db=_inline_db
    )
    failed = await heartbeat.check_stalled_executions()
    recovered = await heartbeat.check_stale_tasks()
    running = await heartbeat.count_running_executions()

    executions: dict[str, object] = {}
    for name, _, _, age in execution_cases:
        row = store.get_execution(execution_ids[name])
        assert row is not None
        executions[name] = {
            "status": row.status.value,
            "touched": row.updated_at != HEARTBEAT_TIME - timedelta(seconds=age),
            "outputs": json.loads(row.outputs_json) if row.outputs_json else None,
        }
    claims: dict[str, bool] = {}
    for name, task_id in task_ids.items():
        task = tasks.get_task(task_id)
        assert task is not None
        claims[name] = task.claimed_by_session_id is not None

    return {
        "stalled_failed": failed,
        "executions": executions,
        "stale_task_candidates": recovered.candidates,
        "stale_tasks_recovered": recovered.recovered,
        "claims_retained": claims,
        "running": running,
        "outcomes": sorted(outcomes),
    }


async def _expiry_observations(
    db: HubDatabase, store: LocalPipelineExecutionManager, monkeypatch: pytest.MonkeyPatch
) -> dict[str, object]:
    intervals: list[float] = []

    async def one_sleep(interval: float) -> None:
        intervals.append(interval)

    class Clock:
        sleep = staticmethod(one_sleep)
        CancelledError = asyncio.CancelledError

    monkeypatch.setattr(storage_hygiene, "asyncio", Clock)
    rows: dict[str, tuple[str, int]] = {}
    cases = (("oldest-failed-write", 62), ("older", 61), ("at-cutoff", 60), ("newer", 59))
    with db.transaction():
        for name, seconds in cases:
            execution = store.create_execution(pipeline_name=name)
            step = store.create_step_execution(execution.id, "review")
            rows[name] = (execution.id, step.id)
            db.execute(
                "UPDATE pipeline_executions SET status = 'waiting_approval' WHERE id = %s",
                (execution.id,),
            )
            db.execute(
                """UPDATE step_executions SET status = 'waiting_approval',
                       started_at = now() - make_interval(secs => %s), approval_timeout_seconds = 60
                   WHERE id = %s""",
                (seconds, step.id),
            )

        expire = store.expire_approval_timeout
        failed_id = rows["oldest-failed-write"][1]

        def expire_with_failure(*, step_execution_id: int, execution_id: str) -> None:
            if step_execution_id == failed_id:
                raise RuntimeError("synthetic expiry failure")
            expire(step_execution_id=step_execution_id, execution_id=execution_id)

        monkeypatch.setattr(store, "expire_approval_timeout", expire_with_failure)
        await storage_hygiene.expire_approval_timeouts_loop(
            store, lambda: bool(intervals), run_db=_inline_db
        )

    observations: dict[str, object] = {}
    for name, (execution_id, step_id) in rows.items():
        execution_row = store.get_execution(execution_id)
        step_row = db.fetchone(
            "SELECT status, error FROM step_executions WHERE id = %s", (step_id,)
        )
        assert execution_row is not None and step_row is not None
        observations[name] = {"execution": execution_row.status.value, "step": dict(step_row)}
    return {"intervals": intervals, "rows": observations}


@pytest.mark.integration
@pytest.mark.asyncio
async def test_python_pipeline_maintenance(
    temp_db: HubDatabase, monkeypatch: pytest.MonkeyPatch
) -> None:
    temp_db.execute("INSERT INTO projects (id, name) VALUES (%s, %s)", (PROJECT, "Maintenance"))
    temp_db.execute(
        "INSERT INTO machines (id, hostname, owner_user_id) VALUES (%s, %s, %s)",
        (MACHINE, "maintenance-host", TEST_USER_ID),
    )
    monkeypatch.setattr("gobby.utils.machine_id._cached_machine_id", MACHINE)
    store = LocalPipelineExecutionManager(temp_db, project_id=PROJECT)
    heartbeat = await _heartbeat_observations(temp_db, store, monkeypatch)
    expiry = await _expiry_observations(temp_db, store, monkeypatch)
    observed = {"version": 1, "heartbeat": heartbeat, "expiry": expiry}

    override = os.environ.get("GOBBY_PIPELINE_MAINTENANCE_CORPUS")
    path = Path(override) if override else FIXTURE
    if os.environ.get("GOBBY_CORPUS_RECORD") == "1":
        if override is None or not path.is_absolute():
            pytest.fail(
                "Recording requires an absolute GOBBY_PIPELINE_MAINTENANCE_CORPUS scratch path"
            )
        with path.open("x", encoding="utf-8") as fixture:
            fixture.write(json.dumps(observed, indent=2, sort_keys=True) + "\n")
    else:
        assert observed == json.loads(path.read_text(encoding="utf-8"))
