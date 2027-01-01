"""Tests for CronExecutor dispatch logic."""

from __future__ import annotations

import asyncio
import json
from collections.abc import Awaitable
from pathlib import Path
from types import SimpleNamespace
from typing import TYPE_CHECKING, Any, cast
from unittest.mock import AsyncMock, MagicMock, call, create_autospec, patch

import pytest

from gobby.config.cron import CronConfig
from gobby.scheduler.executor import CronExecutor
from gobby.scheduler.scheduler import CronScheduler
from gobby.storage.agents import LocalAgentRunManager
from gobby.storage.cron import CronJobStorage
from gobby.storage.cron_children import ChildActionType
from gobby.storage.cron_models import CronJob, CronRun
from gobby.storage.pipelines import LocalPipelineExecutionManager
from gobby.storage.projects import LocalProjectManager
from gobby.storage.sessions import SessionManager, system_session_id
from gobby.utils.session_context import is_daemon_execution
from gobby.worker import cron_actions
from gobby.worker.gate import owner_scope
from gobby.worker.ops import OPS, resolve
from gobby.workflows.agent_models import AgentDefinitionBody
from gobby.workflows.pipeline_state import ExecutionStatus, StepStatus
from tests.config_runtime_helpers import static_cron_capture

if TYPE_CHECKING:
    from gobby.storage.hub.protocol import HubDatabase
    from gobby.workflows.pipeline_executor import PipelineExecutor

pytestmark = pytest.mark.unit

PROJECT_ID = "00000000-0000-0000-0000-000000000000"


@pytest.fixture
def cron_storage(temp_db: HubDatabase) -> CronJobStorage:
    return CronJobStorage(temp_db)


@pytest.fixture
def executor(cron_storage: CronJobStorage) -> CronExecutor:
    return CronExecutor(storage=cron_storage)


def _make_job(
    storage: CronJobStorage, action_type: ChildActionType, action_config: dict[str, Any]
) -> CronJob:
    return storage.create_job(
        project_id=PROJECT_ID,
        name=f"Test {action_type}",
        schedule_type="cron",
        action_type=action_type,
        action_config=action_config,
        cron_expr="0 * * * *",
    )


def _create_run(storage: CronJobStorage, job: CronJob) -> CronRun:
    run = storage.create_run(job.id)
    assert run is not None
    return run


def _agent_spawn_services(
    *,
    has_checkout: bool = True,
    completion_registry: object | None = None,
    session_manager: object | None = None,
) -> SimpleNamespace:
    git_manager = SimpleNamespace(repo_path=Path("/target/project"))
    if session_manager is None:
        # Autospec checks register's keyword arguments against SessionManager.register,
        # so a stale kwarg such as title= fails here instead of passing silently.
        autospec_manager = create_autospec(SessionManager, instance=True)
        autospec_manager.register.return_value = SimpleNamespace(
            id="cccccccc-cccc-4ccc-8ccc-cccccccc0001"
        )
        session_manager = autospec_manager

    def get_git_manager(project_id: str) -> object | None:
        assert project_id == PROJECT_ID
        return git_manager if has_checkout else None

    return SimpleNamespace(
        completion_registry=completion_registry,
        git_manager=git_manager,
        get_git_manager=get_git_manager,
        session_manager=session_manager,
    )


@pytest.mark.asyncio
async def test_shutdown_cancels_background_tasks(executor: CronExecutor) -> None:
    started = asyncio.Event()
    release = asyncio.Event()

    async def wait_forever() -> None:
        started.set()
        await release.wait()

    task = asyncio.create_task(wait_forever(), name="cron-background-test")
    executor._track_background_task(task)
    await started.wait()

    await executor.shutdown()

    assert task.cancelled()
    assert not executor._background_tasks


@pytest.mark.asyncio
async def test_execute_shell_success(cron_storage: CronJobStorage, executor: CronExecutor) -> None:
    """Shell action runs command and captures output."""
    job = _make_job(cron_storage, "shell", {"command": "echo", "args": ["hello world"]})
    run = _create_run(cron_storage, job)

    with patch("gobby.scheduler.executor.record_automation_event") as record_event:
        result = await executor.execute(job, run)

    assert result.status == "completed"
    assert "hello world" in (result.output or "")
    assert record_event.call_args_list == [
        call("cron", "fired"),
        call("cron", "succeeded"),
    ]


@pytest.mark.asyncio
async def test_execute_shell_timeout(cron_storage: CronJobStorage, executor: CronExecutor) -> None:
    """Shell action respects timeout."""
    job = _make_job(
        cron_storage,
        "shell",
        {"command": "sleep", "args": ["10"], "timeout_seconds": 1},
    )
    run = _create_run(cron_storage, job)

    result = await executor.execute(job, run)
    assert result.status == "failed"
    assert "timed out" in (result.error or "").lower()


@pytest.mark.asyncio
async def test_execute_shell_failure(cron_storage: CronJobStorage, executor: CronExecutor) -> None:
    """Shell action captures non-zero exit code."""
    job = _make_job(
        cron_storage,
        "shell",
        {"command": "false"},  # always exits with 1
    )
    run = _create_run(cron_storage, job)

    with patch("gobby.scheduler.executor.record_automation_event") as record_event:
        result = await executor.execute(job, run)

    assert result.status == "failed"
    assert result.error is not None
    assert record_event.call_args_list == [
        call("cron", "fired"),
        call("cron", "failed"),
    ]


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("action_type", "method_name"),
    [
        ("agent_spawn", "_execute_agent_spawn"),
        ("pipeline", "_execute_pipeline"),
        ("handler", "_execute_handler"),
    ],
)
async def test_execute_bounds_long_running_actions(
    cron_storage: CronJobStorage,
    executor: CronExecutor,
    monkeypatch: pytest.MonkeyPatch,
    action_type: ChildActionType,
    method_name: str,
) -> None:
    """Agent, pipeline, and handler actions are cancelled at the run timeout."""
    cancelled = asyncio.Event()

    async def hang(*args: object) -> None:
        try:
            await asyncio.Event().wait()
        finally:
            cancelled.set()

    monkeypatch.setattr(executor.config, "running_timeout_seconds", 0.01)
    monkeypatch.setattr(executor, method_name, hang)
    action_config = {
        "agent_spawn": {"prompt": "hang"},
        "pipeline": {"pipeline_name": "hang"},
        "handler": {"handler": "hang"},
    }[action_type]
    job = _make_job(cron_storage, action_type, action_config)
    run = _create_run(cron_storage, job)

    result = await executor.execute(job, run)

    assert cancelled.is_set()
    assert result.status == "failed"
    assert result.error == f"{action_type} cron action timed out after 0.01s"


@pytest.mark.asyncio
async def test_handler_timeout_override_outlives_global_budget(
    cron_storage: CronJobStorage,
    executor: CronExecutor,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    seen_timeouts: list[float | None] = []

    async def capture_wait_for(action: Any, *, timeout: float | None) -> object:
        seen_timeouts.append(timeout)
        return await action

    async def long_recap(_job: CronJob) -> str:
        return "recap complete"

    monkeypatch.setattr(executor.config, "running_timeout_seconds", 0.01)
    monkeypatch.setattr(asyncio, "wait_for", capture_wait_for)
    executor.register_handler("wiki:recap:project:alpha", long_recap)
    job = _make_job(
        cron_storage,
        "handler",
        {
            "handler": "wiki:recap:project:alpha",
            "timeout_seconds": 0.1,
        },
    )
    run = _create_run(cron_storage, job)

    result = await executor.execute(job, run)

    assert result.status == "completed"
    assert result.output == "recap complete"
    assert seen_timeouts == [0.1]


@pytest.mark.asyncio
@pytest.mark.parametrize("timeout", [0, -1, True, "60"])
async def test_handler_timeout_override_rejects_invalid_values(
    cron_storage: CronJobStorage,
    executor: CronExecutor,
    timeout: object,
) -> None:
    called = False

    async def handler(_job: CronJob) -> str:
        nonlocal called
        called = True
        return "unexpected"

    executor.register_handler("wiki:recap:project:alpha", handler)
    job = _make_job(
        cron_storage,
        "handler",
        {
            "handler": "wiki:recap:project:alpha",
            "timeout_seconds": timeout,
        },
    )
    run = _create_run(cron_storage, job)

    result = await executor.execute(job, run)

    assert result.status == "failed"
    assert result.error == "action_config.timeout_seconds must be a positive finite number"
    assert called is False


@pytest.mark.asyncio
async def test_execute_agent_spawn_no_runner(
    cron_storage: CronJobStorage, executor: CronExecutor
) -> None:
    """agent_spawn without agent_runner raises error."""
    job = _make_job(
        cron_storage,
        "agent_spawn",
        {"prompt": "test", "provider": "claude"},
    )
    run = _create_run(cron_storage, job)

    result = await executor.execute(job, run)
    assert result.status == "failed"
    assert "not configured" in (result.error or "")


@pytest.mark.asyncio
@pytest.mark.parametrize("provider_override", [None, "claude"])
async def test_execute_agent_spawn_forwards_definition(
    cron_storage: CronJobStorage,
    temp_db: HubDatabase,
    provider_override: str | None,
) -> None:
    """Cron preserves the definition's identity and restrictions at the spawn boundary."""
    body = AgentDefinitionBody.model_validate(
        {
            "name": "fixture-definition-41d6d532",
            "provider": "codex",
            "timeout": 900,
            "prompts": {"agent": "Deliver the status report."},
            "workflows": {
                "rule_selectors": {"include": ["tag:worker-safety"]},
                "rules": ["reporting-rule"],
                "variables": {"status_only": True},
            },
            "send_message_targets": ["session"],
            "blocked_tools": ["Write"],
        }
    )
    session_manager = SessionManager(temp_db)
    executor = CronExecutor(
        storage=cron_storage,
        agent_runner=MagicMock(),
        services=_agent_spawn_services(session_manager=session_manager),
    )
    config: dict[str, Any] = {
        "prompt": "Report mode: delta",
        "agent_definition": "fixture-definition-41d6d532",
        "timeout_seconds": 900,
    }
    if provider_override is not None:
        config["provider"] = provider_override
    job = _make_job(cron_storage, "agent_spawn", config)
    run = _create_run(cron_storage, job)
    agent_runs = LocalAgentRunManager(temp_db)

    async def spawn_agent(**kwargs: Any) -> dict[str, object]:
        child = agent_runs.create(
            parent_session_id=str(kwargs["parent_session_id"]),
            provider=str(kwargs["provider"]),
            prompt=str(kwargs["prompt"]),
        )
        return {"success": True, "run_id": child.id}

    with (
        patch("gobby.workflows.agent_resolver.resolve_agent", return_value=body) as resolve,
        patch(
            "gobby.mcp_proxy.tools.spawn_agent._implementation.spawn_agent_impl",
            new_callable=AsyncMock,
            side_effect=spawn_agent,
        ) as spawn,
    ):
        result = await executor.execute(job, run)

    assert result.status == "dispatched"
    resolve.assert_called_once_with(
        "fixture-definition-41d6d532", temp_db, project_id=job.project_id
    )
    spawn.assert_awaited_once()
    assert spawn.call_args is not None
    kwargs = spawn.call_args.kwargs
    assert kwargs.get("agent_body") is body
    assert kwargs.get("agent_lookup_name") == "fixture-definition-41d6d532"
    assert kwargs.get("initial_variables") == {
        "_agent_type": "fixture-definition-41d6d532",
        "_agent_rules": ["reporting-rule"],
        "status_only": True,
    }
    assert kwargs["prompt"] == "Report mode: delta"
    assert kwargs["provider"] == (provider_override or "codex")
    assert kwargs["timeout"] == 900


@pytest.mark.asyncio
async def test_execute_agent_spawn_with_mock_runner(
    cron_storage: CronJobStorage,
    temp_db: HubDatabase,
) -> None:
    """agent_spawn uses project cron lineage and retains durable completion state."""
    mock_runner = MagicMock()
    session_manager = SessionManager(temp_db)
    services = _agent_spawn_services(session_manager=session_manager)
    executor = CronExecutor(storage=cron_storage, agent_runner=mock_runner, services=services)

    job = _make_job(
        cron_storage,
        "agent_spawn",
        {"prompt": "say hello", "provider": "claude", "timeout_seconds": 30},
    )
    run = _create_run(cron_storage, job)
    assert run is not None

    temp_db.execute("DELETE FROM sessions WHERE id = %s", (system_session_id(),))
    assert temp_db.fetchone("SELECT id FROM sessions WHERE id = %s", (system_session_id(),)) is None

    agent_run_id = "dddddddd-dddd-4ddd-8ddd-dddddddd0abc"
    agent_runs = LocalAgentRunManager(temp_db)

    async def spawn_agent(**kwargs: Any) -> dict[str, object]:
        agent_runs.create(
            parent_session_id=str(kwargs["parent_session_id"]),
            provider="claude",
            prompt="say hello",
            run_id=agent_run_id,
        )
        return {"success": True, "run_id": agent_run_id}

    with patch(
        "gobby.mcp_proxy.tools.spawn_agent._implementation.spawn_agent_impl",
        new_callable=AsyncMock,
        side_effect=spawn_agent,
    ) as mock_spawn:
        result = await executor.execute(job, run)

    assert result.status == "dispatched"
    assert result.agent_run_id == agent_run_id
    assert f"run_id={agent_run_id}" in (result.output or "")
    mock_spawn.assert_called_once()
    spawn_call = mock_spawn.call_args
    assert spawn_call is not None
    parent_session_id = spawn_call.kwargs["parent_session_id"]
    assert parent_session_id != job.project_id
    assert spawn_call.kwargs["project_path"] == "/target/project"
    assert spawn_call.kwargs["target_project_id"] == job.project_id
    assert spawn_call.kwargs["git_manager"] is services.git_manager
    assert spawn_call.kwargs["session_manager"] is session_manager

    cron_session = temp_db.fetchone(
        "SELECT source, project_id, parent_session_id FROM sessions WHERE id = %s",
        (parent_session_id,),
    )
    assert cron_session is not None
    assert cron_session["source"] == "cron"
    assert cron_session["project_id"] == job.project_id
    assert cron_session["parent_session_id"] == system_session_id()
    assert temp_db.fetchone("SELECT id FROM sessions WHERE id = %s", (system_session_id(),))

    assert agent_runs.complete(agent_run_id, result="done") is not None
    completed = cron_storage.get_run(run.id)
    assert completed is not None
    assert completed.child is not None
    assert completed.child.id == agent_run_id
    assert completed.child.status == "success"
    assert completed.child.terminal is True


@pytest.mark.asyncio
@pytest.mark.parametrize("held", [False, True])
async def test_execute_agent_spawn_default_overlap_skips_active_child(
    cron_storage: CronJobStorage,
    temp_db: HubDatabase,
    held: bool,
) -> None:
    """agent_spawn skips before creating cron lineage when a child remains active."""
    job = _make_job(cron_storage, "agent_spawn", {"prompt": "say hello"})
    previous = _create_run(cron_storage, job)
    assert previous is not None

    parent = SessionManager(temp_db).register(
        external_id=f"cron-{job.id}-{previous.id}-agent-spawn",
        machine_id=previous.machine_id,
        source="cron",
        project_id=job.project_id,
    )
    agent_runs = LocalAgentRunManager(temp_db)
    active = agent_runs.create(
        parent_session_id=parent.id,
        provider="claude",
        prompt="still working",
        run_id="dddddddd-dddd-4ddd-8ddd-dddddddd0abd",
    )
    assert agent_runs.start(active.id) is not None
    cron_storage.update_run(
        previous.id,
        status="failed" if held else "dispatched",
        agent_run_id=None if held else active.id,
        error=f"cron_spawn_identity_held:no_terminal:{active.id}" if held else None,
        completed_at="2026-09-09T00:00:00+00:00",
    )
    run = _create_run(cron_storage, job)
    assert run is not None

    services = _agent_spawn_services()
    executor = CronExecutor(
        storage=cron_storage,
        agent_runner=MagicMock(),
        services=services,
    )
    with patch(
        "gobby.mcp_proxy.tools.spawn_agent._implementation.spawn_agent_impl",
        new_callable=AsyncMock,
    ) as mock_spawn:
        result = await executor.execute(job, run)

    assert result.status == "skipped"
    assert f"active child agent_run {active.id} is running" in (result.output or "")
    services.session_manager.register.assert_not_called()
    mock_spawn.assert_not_called()


@pytest.mark.asyncio
async def test_execute_agent_spawn_fails_without_project_checkout(
    cron_storage: CronJobStorage,
) -> None:
    """agent_spawn fails closed when the cron job's project has no checkout."""
    executor = CronExecutor(
        storage=cron_storage,
        agent_runner=MagicMock(),
        services=_agent_spawn_services(has_checkout=False),
    )
    job = _make_job(cron_storage, "agent_spawn", {"prompt": "say hello"})
    run = _create_run(cron_storage, job)
    assert run is not None

    with patch(
        "gobby.mcp_proxy.tools.spawn_agent._implementation.spawn_agent_impl",
        new_callable=AsyncMock,
    ) as mock_spawn:
        result = await executor.execute(job, run)

    assert result.status == "failed"
    assert result.error == f"No Git manager available for project '{PROJECT_ID}'"
    mock_spawn.assert_not_called()


@pytest.mark.asyncio
async def test_execute_agent_spawn_skips_when_daemon_not_ready(
    cron_storage: CronJobStorage,
) -> None:
    """agent_spawn cron does not spawn while daemon startup is incomplete."""
    mock_runner = MagicMock()
    services = MagicMock(startup_ready=False, shutdown_in_progress=False)
    executor = CronExecutor(storage=cron_storage, agent_runner=mock_runner, services=services)
    job = _make_job(cron_storage, "agent_spawn", {"prompt": "say hello"})
    run = _create_run(cron_storage, job)

    with patch(
        "gobby.mcp_proxy.tools.spawn_agent._implementation.spawn_agent_impl",
        new_callable=AsyncMock,
    ) as mock_spawn:
        result = await executor.execute(job, run)

    assert result.status == "skipped"
    assert result.output == "Agent spawn skipped: daemon_startup_not_ready"
    mock_spawn.assert_not_called()


@pytest.mark.asyncio
async def test_execute_agent_spawn_failure_records_failed_run(
    cron_storage: CronJobStorage,
) -> None:
    """agent_spawn success=false becomes a failed cron run."""
    mock_runner = MagicMock()
    executor = CronExecutor(
        storage=cron_storage,
        agent_runner=mock_runner,
        services=_agent_spawn_services(),
    )
    job = _make_job(cron_storage, "agent_spawn", {"prompt": "say hello"})
    run = _create_run(cron_storage, job)

    with patch(
        "gobby.mcp_proxy.tools.spawn_agent._implementation.spawn_agent_impl",
        new_callable=AsyncMock,
        return_value={"success": False, "error": "terminal unavailable"},
    ):
        result = await executor.execute(job, run)

    assert result.status == "failed"
    assert result.error == "Agent spawn failed: terminal unavailable"


@pytest.mark.asyncio
async def test_execute_agent_spawn_success_without_run_id_fails(
    cron_storage: CronJobStorage,
) -> None:
    """agent_spawn success requires a structured run_id."""
    mock_runner = MagicMock()
    executor = CronExecutor(
        storage=cron_storage,
        agent_runner=mock_runner,
        services=_agent_spawn_services(),
    )
    job = _make_job(cron_storage, "agent_spawn", {"prompt": "say hello"})
    run = _create_run(cron_storage, job)

    with patch(
        "gobby.mcp_proxy.tools.spawn_agent._implementation.spawn_agent_impl",
        new_callable=AsyncMock,
        return_value={"success": True},
    ):
        result = await executor.execute(job, run)

    assert result.status == "failed"
    assert "structured run_id" in (result.error or "")


@pytest.mark.asyncio
async def test_execute_pipeline_no_executor(
    cron_storage: CronJobStorage, executor: CronExecutor
) -> None:
    """pipeline without pipeline_executor raises error."""
    job = _make_job(
        cron_storage,
        "pipeline",
        {"pipeline_name": "test-pipeline"},
    )
    run = _create_run(cron_storage, job)

    result = await executor.execute(job, run)
    assert result.status == "failed"
    assert "not configured" in (result.error or "")


@pytest.mark.asyncio
async def test_execute_pipeline_disabled_is_skipped_without_side_effects(
    cron_storage: CronJobStorage,
    caplog: pytest.LogCaptureFixture,
) -> None:
    pipeline = SimpleNamespace(name="disabled-pipeline", enabled=False)
    load_pipeline = AsyncMock(return_value=pipeline)
    session_manager = MagicMock()
    execution_manager = MagicMock()
    execute_pipeline = AsyncMock()
    pipeline_executor = SimpleNamespace(
        loader=SimpleNamespace(load_pipeline=load_pipeline),
        session_manager=session_manager,
        execution_manager=execution_manager,
        execute=execute_pipeline,
    )
    executor = CronExecutor(
        storage=cron_storage, pipeline_executor=cast("PipelineExecutor", pipeline_executor)
    )
    job = _make_job(
        cron_storage,
        "pipeline",
        {"pipeline_name": "disabled-pipeline"},
    )
    run = _create_run(cron_storage, job)

    result = await executor.execute(job, run)

    assert result.status == "skipped"
    assert result.output == "Skipped: pipeline 'disabled-pipeline' is disabled"
    assert result.error is None
    assert result.pipeline_execution_id is None
    load_pipeline.assert_awaited_once_with("disabled-pipeline", job.project_id)
    session_manager.register.assert_not_called()
    execution_manager.create_execution.assert_not_called()
    execute_pipeline.assert_not_awaited()
    assert not executor._background_tasks
    assert all(record.levelname != "ERROR" for record in caplog.records)


@pytest.mark.asyncio
async def test_execute_pipeline_missing_target_still_fails(
    cron_storage: CronJobStorage,
) -> None:
    load_pipeline = AsyncMock(return_value=None)
    pipeline_executor = SimpleNamespace(
        loader=SimpleNamespace(load_pipeline=load_pipeline),
        session_manager=MagicMock(),
        execution_manager=MagicMock(),
        execute=AsyncMock(),
    )
    executor = CronExecutor(
        storage=cron_storage, pipeline_executor=cast("PipelineExecutor", pipeline_executor)
    )
    job = _make_job(
        cron_storage,
        "pipeline",
        {"pipeline_name": "missing-pipeline"},
    )
    run = _create_run(cron_storage, job)

    result = await executor.execute(job, run)

    assert result.status == "failed"
    assert result.error == "Pipeline 'missing-pipeline' not found"


@pytest.mark.asyncio
async def test_execute_pipeline_resolves_executor_for_job_project(
    cron_storage: CronJobStorage, temp_db: HubDatabase
) -> None:
    pipeline = SimpleNamespace(
        name="cron-test-pipeline",
        enabled=True,
        model_dump_json=lambda: '{"name":"cron-test-pipeline"}',
    )
    load_pipeline = AsyncMock(return_value=pipeline)
    create_execution = MagicMock(
        return_value=SimpleNamespace(id="eeeeeeee-eeee-4eee-8eee-eeeeeeee0200")
    )
    execute_pipeline = AsyncMock(return_value=None)
    pipeline_executor = SimpleNamespace(
        loader=SimpleNamespace(load_pipeline=load_pipeline),
        session_manager=SessionManager(temp_db),
        execution_manager=SimpleNamespace(create_execution=create_execution),
        execute=execute_pipeline,
    )

    resolved_projects: list[str] = []

    def get_pipeline_executor(project_id: str) -> SimpleNamespace:
        resolved_projects.append(project_id)
        return pipeline_executor

    services = SimpleNamespace(get_pipeline_executor=get_pipeline_executor)
    executor = CronExecutor(storage=cron_storage, services=services)
    job = _make_job(
        cron_storage,
        "pipeline",
        {"pipeline_name": "cron-test-pipeline"},
    )
    run = _create_run(cron_storage, job)

    result = await executor.execute(job, run)
    if executor._background_tasks:
        await asyncio.gather(*list(executor._background_tasks), return_exceptions=True)

    assert result.status == "dispatched"
    assert resolved_projects == [job.project_id]
    load_pipeline.assert_awaited_once_with("cron-test-pipeline", job.project_id)
    execute_pipeline.assert_awaited_once()


@pytest.mark.asyncio
async def test_execute_pipeline_recreates_missing_system_session(
    cron_storage: CronJobStorage, temp_db: HubDatabase
) -> None:
    """Pipeline cron runs repair the root system session before creating cron sessions."""
    pipeline = MagicMock()
    pipeline.name = "cron-test-pipeline"
    pipeline.model_dump_json.return_value = '{"name":"cron-test-pipeline"}'

    pipeline_executor = MagicMock()
    pipeline_executor.loader = MagicMock()
    pipeline_executor.loader.load_pipeline = AsyncMock(return_value=pipeline)
    pipeline_executor.session_manager = SessionManager(temp_db)

    execution = MagicMock()
    execution.id = "eeeeeeee-eeee-4eee-8eee-eeeeeeee0201"
    pipeline_executor.execution_manager = MagicMock()
    pipeline_executor.execution_manager.create_execution.return_value = execution
    pipeline_executor.execute = AsyncMock(return_value=None)

    executor = CronExecutor(storage=cron_storage, pipeline_executor=pipeline_executor)

    temp_db.execute("DELETE FROM sessions WHERE id = %s", (system_session_id(),))
    assert temp_db.fetchone("SELECT id FROM sessions WHERE id = %s", (system_session_id(),)) is None

    job = _make_job(
        cron_storage,
        "pipeline",
        {"pipeline_name": "cron-test-pipeline"},
    )
    run = _create_run(cron_storage, job)

    result = await executor.execute(job, run)
    if executor._background_tasks:
        await asyncio.gather(*list(executor._background_tasks), return_exceptions=True)

    assert result.status == "dispatched"
    assert result.pipeline_execution_id == "eeeeeeee-eeee-4eee-8eee-eeeeeeee0201"
    repaired = temp_db.fetchone("SELECT id FROM sessions WHERE id = %s", (system_session_id(),))
    assert repaired is not None

    cron_session_id = pipeline_executor.execute.await_args.kwargs["session_id"]
    cron_session = temp_db.fetchone(
        "SELECT source, parent_session_id FROM sessions WHERE id = %s",
        (cron_session_id,),
    )
    assert cron_session is not None
    assert cron_session["source"] == "cron"
    assert cron_session["parent_session_id"] == system_session_id()
    pipeline_executor.loader.load_pipeline.assert_awaited_once_with(
        "cron-test-pipeline", job.project_id
    )


@pytest.mark.asyncio
async def test_execute_pipeline_background_success_completes_cron_run(
    cron_storage: CronJobStorage, temp_db: HubDatabase
) -> None:
    pipeline = MagicMock()
    pipeline.name = "cron-success"
    pipeline.model_dump_json.return_value = '{"name":"cron-success"}'

    pipeline_executor = MagicMock()
    pipeline_executor.loader = MagicMock()
    pipeline_executor.loader.load_pipeline = AsyncMock(return_value=pipeline)
    pipeline_executor.session_manager = SessionManager(temp_db)
    execution = MagicMock()
    execution.id = "eeeeeeee-eeee-4eee-8eee-eeeeeeee0205"
    pipeline_executor.execution_manager = MagicMock()
    pipeline_executor.execution_manager.create_execution.return_value = execution
    pipeline_executor.execute = AsyncMock(return_value=None)

    executor = CronExecutor(storage=cron_storage, pipeline_executor=pipeline_executor)
    job = _make_job(cron_storage, "pipeline", {"pipeline_name": "cron-success"})
    run = _create_run(cron_storage, job)

    with patch("gobby.scheduler.executor.record_automation_event") as record_event:
        dispatched = await executor.execute(job, run)
        await asyncio.gather(*list(executor._background_tasks))

    persisted = cron_storage.get_run(run.id)
    assert dispatched.status == "dispatched"
    assert persisted is not None
    assert persisted.status == "completed"
    assert persisted.error is None
    assert persisted.completed_at is not None
    assert persisted.pipeline_execution_id == execution.id
    assert record_event.call_args_list == [
        call("cron", "fired"),
        call("cron", "succeeded"),
    ]


@pytest.mark.asyncio
async def test_execute_pipeline_background_failure_fails_cron_run(
    cron_storage: CronJobStorage, temp_db: HubDatabase
) -> None:
    error = "pipeline exploded:" + "p" * 7_000
    pipeline = MagicMock()
    pipeline.name = "cron-failure"
    pipeline.model_dump_json.return_value = '{"name":"cron-failure"}'

    pipeline_executor = MagicMock()
    pipeline_executor.loader = MagicMock()
    pipeline_executor.loader.load_pipeline = AsyncMock(return_value=pipeline)
    pipeline_executor.session_manager = SessionManager(temp_db)
    execution = MagicMock()
    execution.id = "eeeeeeee-eeee-4eee-8eee-eeeeeeee0206"
    pipeline_executor.execution_manager = MagicMock()
    pipeline_executor.execution_manager.create_execution.return_value = execution
    pipeline_executor.execution_manager.get_steps_for_execution.return_value = []
    pipeline_executor.execute = AsyncMock(side_effect=RuntimeError(error))

    executor = CronExecutor(storage=cron_storage, pipeline_executor=pipeline_executor)
    job = _make_job(cron_storage, "pipeline", {"pipeline_name": "cron-failure"})
    run = _create_run(cron_storage, job)

    with patch("gobby.scheduler.executor.record_automation_event") as record_event:
        dispatched = await executor.execute(job, run)
        await asyncio.gather(*list(executor._background_tasks))

    persisted = cron_storage.get_run(run.id)
    assert dispatched.status == "dispatched"
    assert persisted is not None
    assert persisted.status == "failed"
    assert persisted.error == error
    assert persisted.completed_at is not None
    assert persisted.pipeline_execution_id == execution.id
    assert record_event.call_args_list == [
        call("cron", "fired"),
        call("cron", "failed"),
    ]


@pytest.mark.asyncio
async def test_execute_pipeline_background_timeout_fails_cron_run(
    cron_storage: CronJobStorage,
    temp_db: HubDatabase,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A hung background pipeline is cancelled and terminalizes its cron run."""
    pipeline = MagicMock()
    pipeline.name = "cron-timeout"
    pipeline.model_dump_json.return_value = '{"name":"cron-timeout"}'

    pipeline_executor = MagicMock()
    pipeline_executor.loader = MagicMock()
    pipeline_executor.loader.load_pipeline = AsyncMock(return_value=pipeline)
    pipeline_executor.session_manager = SessionManager(temp_db)
    execution = MagicMock()
    execution.id = "eeeeeeee-eeee-4eee-8eee-eeeeeeee0207"
    pipeline_executor.execution_manager = MagicMock()
    pipeline_executor.execution_manager.create_execution.return_value = execution
    pipeline_executor.execution_manager.get_steps_for_execution.return_value = []

    cancelled = asyncio.Event()

    async def hang(**kwargs: object) -> None:
        try:
            await asyncio.Event().wait()
        finally:
            cancelled.set()

    pipeline_executor.execute = AsyncMock(side_effect=hang)
    executor = CronExecutor(storage=cron_storage, pipeline_executor=pipeline_executor)
    job = _make_job(cron_storage, "pipeline", {"pipeline_name": "cron-timeout"})
    run = _create_run(cron_storage, job)

    dispatched = await executor.execute(job, run)
    # Bound only the background pipeline; the launch writes a real cron session.
    monkeypatch.setattr(executor.config, "running_timeout_seconds", 0.01)
    await asyncio.gather(*list(executor._background_tasks))

    persisted = cron_storage.get_run(run.id)
    assert cancelled.is_set()
    assert dispatched.status == "dispatched"
    assert persisted is not None
    assert persisted.status == "failed"
    assert persisted.error == "pipeline cron action timed out after 0.01s"
    assert persisted.completed_at is not None
    assert persisted.pipeline_execution_id == execution.id


@pytest.mark.asyncio
async def test_execute_pipeline_background_timeout_closes_pipeline_child(
    cron_storage: CronJobStorage,
    temp_db: HubDatabase,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A timed-out pipeline that kept its child through the cancel ends with it closed."""
    pipeline = MagicMock()
    pipeline.name = "cron-timeout"
    pipeline.model_dump_json.return_value = '{"name":"cron-timeout"}'
    sessions = SessionManager(temp_db)
    manager = LocalPipelineExecutionManager(temp_db, project_id=PROJECT_ID)
    pipeline_executor = MagicMock()
    pipeline_executor.loader = MagicMock()
    pipeline_executor.loader.load_pipeline = AsyncMock(return_value=pipeline)
    pipeline_executor.session_manager = sessions
    pipeline_executor.execution_manager = manager

    async def hang(*, execution_id: str, **kwargs: object) -> None:
        # A resumable pipeline registers its child and keeps it open through a cancel.
        sessions.register(
            external_id=f"pipeline-{execution_id}",
            machine_id=None,
            source="pipeline",
            project_id=PROJECT_ID,
        )
        await asyncio.Event().wait()

    pipeline_executor.execute = AsyncMock(side_effect=hang)
    executor = CronExecutor(storage=cron_storage, pipeline_executor=pipeline_executor)
    job = _make_job(cron_storage, "pipeline", {"pipeline_name": "cron-timeout"})
    run = _create_run(cron_storage, job)

    await executor.execute(job, run)
    monkeypatch.setattr(executor.config, "running_timeout_seconds", 0.01)
    await asyncio.gather(*list(executor._background_tasks))

    persisted = cron_storage.get_run(run.id)
    assert persisted is not None and persisted.pipeline_execution_id is not None
    failed = manager.get_execution(persisted.pipeline_execution_id)
    assert failed is not None and failed.status == ExecutionStatus.FAILED
    child = sessions.find_by_external_id(
        external_id=f"pipeline-{failed.id}", project_id=PROJECT_ID, source="pipeline"
    )
    assert child is not None
    assert child.status == "deleted"


@pytest.mark.asyncio
async def test_worker_pipeline_timeout_closes_the_execution_child(
    cron_storage: CronJobStorage,
    temp_db: HubDatabase,
) -> None:
    """The typed worker failure call uses the existing execution and session owner."""
    fixture_path = Path(__file__).parents[1] / "fixtures" / "cron_pipeline_failure.json"
    request = json.loads(fixture_path.read_text(encoding="utf-8"))
    params = request["params"]
    op = OPS.get(request["op"])
    assert op is not None, "the daemon needs an explicit pipeline failure operation"
    assert set(op.params) == set(params)
    manager = LocalPipelineExecutionManager(temp_db, project_id=PROJECT_ID)
    sessions = SessionManager(temp_db)
    execution = manager.create_execution("synthetic-timeout")
    manager.update_execution_status(execution.id, status=ExecutionStatus.RUNNING)
    step = manager.create_step_execution(execution.id, "synthetic-step")
    manager.update_step_execution(step.id, status=StepStatus.RUNNING)
    child = sessions.register(
        external_id=f"pipeline-{execution.id}",
        machine_id=None,
        source="pipeline",
        project_id=PROJECT_ID,
    )
    pipeline_executor = MagicMock()
    pipeline_executor.execution_manager = manager
    executor = CronExecutor(storage=cron_storage, pipeline_executor=pipeline_executor)
    owner = SimpleNamespace(cron_scheduler=SimpleNamespace(executor=executor))

    params["execution_id"] = execution.id
    with owner_scope(owner):
        pending = resolve(op)(**{key: spec.decode(params[key]) for key, spec in op.params.items()})
        assert isinstance(pending, Awaitable)
        await pending

    failed = manager.get_execution(execution.id)
    assert failed is not None and failed.status == ExecutionStatus.FAILED
    assert failed.outputs_json is not None
    assert json.loads(failed.outputs_json)["error"] == params["error"]
    steps = manager.get_steps_for_execution(execution.id)
    assert len(steps) == 1 and steps[0].status == StepStatus.FAILED
    closed = sessions.get(child.id)
    assert closed is not None and closed.status == "deleted"


@pytest.mark.asyncio
async def test_worker_actions_make_independent_progress_and_release_cancels_owned_work(
    cron_storage: CronJobStorage,
    executor: CronExecutor,
) -> None:
    scheduler = CronScheduler(cron_storage, executor, static_cron_capture(CronConfig()))
    owner = SimpleNamespace(cron_scheduler=scheduler)
    slow_entered = asyncio.Event()
    slow_blocked = asyncio.Event()

    async def slow_handler(job: CronJob) -> str:
        assert is_daemon_execution()
        slow_entered.set()
        await slow_blocked.wait()
        return job.name

    async def fast_handler(job: CronJob) -> str:
        assert is_daemon_execution()
        return job.name

    def claim(name: str, handler: str) -> cron_actions.NativeCronClaim:
        job = cron_storage.create_job(
            project_id=PROJECT_ID,
            name=name,
            schedule_type="cron",
            action_type="handler",
            action_config={"handler": handler},
            cron_expr="0 * * * *",
        )
        run = cron_storage.create_run(job.id, scheduler_owner=scheduler._scheduler_owner)
        assert run is not None
        return cron_actions.NativeCronClaim(
            run.id, job.project_id, run.machine_id, scheduler._scheduler_owner
        )

    executor.register_handler("code-index:nightly-repair", slow_handler)
    executor.register_handler("code-index:prune", fast_handler)
    slow = claim("Slow handler", "code-index:nightly-repair")
    fast = claim("Fast handler", "code-index:prune")

    with owner_scope(owner):
        cron_actions.code_index_nightly_repair(claim=slow)
        slow_task = cron_actions._work(executor, slow).task
        assert slow_task is not None
        ready = asyncio.create_task(slow_entered.wait())
        try:
            done, _ = await asyncio.wait((ready, slow_task), return_when=asyncio.FIRST_COMPLETED)
            assert ready in done, cron_actions.action_poll(claim=slow)
            cron_actions.code_index_prune(claim=fast)
            try:
                fast_task = cron_actions._work(executor, fast).task
                assert fast_task is not None
                await fast_task
                assert cron_actions.action_poll(claim=fast)["output"] == "Fast handler"
                assert cron_actions.action_poll(claim=slow)["status"] == "running"
            finally:
                cron_actions.action_release(claim=fast)
        finally:
            ready.cancel()
            await asyncio.gather(ready, return_exceptions=True)
            cron_actions.action_release(claim=slow)
        with pytest.raises(asyncio.CancelledError):
            await slow_task


@pytest.mark.asyncio
async def test_worker_project_purge_refuses_a_different_claim_handler(
    cron_storage: CronJobStorage,
    executor: CronExecutor,
) -> None:
    scheduler = CronScheduler(cron_storage, executor, static_cron_capture(CronConfig()))
    owner = SimpleNamespace(cron_scheduler=scheduler)
    handler_name = "test-other-handler"
    handled: list[str] = []

    async def handler(job: CronJob) -> str:
        handled.append(job.id)
        return "other action finished"

    executor.register_handler(handler_name, handler)
    job = cron_storage.create_job(
        project_id=PROJECT_ID,
        name="Purge worker fixture",
        schedule_type="cron",
        action_type="handler",
        action_config={"handler": handler_name},
        cron_expr="0 * * * *",
    )
    run = cron_storage.create_run(job.id, scheduler_owner=scheduler._scheduler_owner)
    assert run is not None
    claim = cron_actions.NativeCronClaim(
        run.id, job.project_id, run.machine_id, scheduler._scheduler_owner
    )
    invoke = resolve(OPS["cron.project_purge"])

    with owner_scope(owner):
        invoke(claim=claim)
        try:
            task = cron_actions._work(executor, claim).task
            assert task is not None
            await task
            outcome = cron_actions.action_poll(claim=claim)
            assert outcome["status"] == "failed"
            assert outcome["error"] == "cron action does not match an active unlinked claim"
            assert handled == []
        finally:
            cron_actions.action_release(claim=claim)


@pytest.mark.asyncio
async def test_worker_agent_spawn_persists_its_child_link(
    cron_storage: CronJobStorage, temp_db: HubDatabase
) -> None:
    sessions = SessionManager(temp_db)
    agents = LocalAgentRunManager(temp_db)
    executor = CronExecutor(
        storage=cron_storage,
        agent_runner=MagicMock(),
        services=_agent_spawn_services(session_manager=sessions),
    )
    scheduler = CronScheduler(cron_storage, executor, static_cron_capture(CronConfig()))
    job = _make_job(cron_storage, "agent_spawn", {"prompt": "fixture"})
    run = cron_storage.create_run(job.id, scheduler_owner=scheduler._scheduler_owner)
    assert run is not None
    claim = cron_actions.NativeCronClaim(
        run.id, job.project_id, run.machine_id, scheduler._scheduler_owner
    )

    async def spawn_agent(*, parent_session_id: str, **_kwargs: object) -> dict[str, object]:
        child = agents.create(
            parent_session_id=parent_session_id, provider="claude", prompt="fixture"
        )
        return {"success": True, "run_id": child.id}

    with (
        owner_scope(SimpleNamespace(cron_scheduler=scheduler)),
        patch(
            "gobby.mcp_proxy.tools.spawn_agent._implementation.spawn_agent_impl",
            new=spawn_agent,
        ),
    ):
        cron_actions.agent_spawn(claim=claim)
        work = cron_actions._work(executor, claim)
        assert work.task is not None
        try:
            await work.task
            result = cron_actions.action_poll(claim=claim)
            persisted = cron_storage.get_run(run.id)
            assert persisted is not None and persisted.agent_run_id is not None
            assert result["status"] == "dispatched"
            assert result["output"] == f"Agent dispatched: run_id={persisted.agent_run_id}"
            assert persisted.output == result["output"]
        finally:
            cron_actions.action_release(claim=claim)


@pytest.mark.asyncio
@pytest.mark.parametrize("overlap_policy", ["skip_if_active", "allow"])
async def test_worker_pipeline_links_its_execution_before_continuing(
    cron_storage: CronJobStorage,
    temp_db: HubDatabase,
    overlap_policy: str,
) -> None:
    manager = LocalPipelineExecutionManager(temp_db, project_id=PROJECT_ID)
    pipeline = MagicMock(name="pipeline")
    pipeline.name = "synthetic-approval"
    pipeline.model_dump_json.return_value = '{"name":"synthetic-approval"}'
    pipeline_executor = MagicMock()
    pipeline_executor.loader.load_pipeline = AsyncMock(return_value=pipeline)
    pipeline_executor.session_manager = SessionManager(temp_db)
    pipeline_executor.execution_manager = manager
    pipeline_executor.execute = AsyncMock(return_value=None)
    executor = CronExecutor(storage=cron_storage, pipeline_executor=pipeline_executor)
    scheduler = CronScheduler(cron_storage, executor, static_cron_capture(CronConfig()))
    owner = SimpleNamespace(cron_scheduler=scheduler)
    job = _make_job(
        cron_storage, "pipeline", {"pipeline_name": pipeline.name, "overlap_policy": overlap_policy}
    )
    previous = _create_run(cron_storage, job)
    active = manager.create_execution(pipeline.name)
    manager.update_execution_status(active.id, status=ExecutionStatus.RUNNING)
    cron_storage.update_run(previous.id, status="dispatched", pipeline_execution_id=active.id)
    run = cron_storage.create_run(job.id, scheduler_owner=scheduler._scheduler_owner)
    assert run is not None
    claim = cron_actions.NativeCronClaim(
        run.id, job.project_id, run.machine_id, scheduler._scheduler_owner
    )

    with owner_scope(owner):
        cron_actions.pipeline_dispatch(claim=claim)
        work = cron_actions._work(executor, claim)
        assert work.task is not None
        await work.task
        try:
            result = cron_actions.action_poll(claim=claim)
            persisted = cron_storage.get_run(run.id)
            assert persisted is not None
            pipeline_executor.execute.assert_not_awaited()
            if overlap_policy == "skip_if_active":
                assert result["status"] == "skipped"
                assert (
                    result["output"]
                    == f"Skipped: active child pipeline_execution {active.id} is running"
                )
                assert persisted.pipeline_execution_id is None
                return

            assert result["status"] == "dispatched"
            child_id = persisted.pipeline_execution_id
            assert child_id is not None and child_id != active.id
            assert result["pipeline_execution_id"] == child_id
            assert result["output"] == f"Pipeline dispatched: execution_id={child_id}"
            execution = manager.get_execution(child_id)
            assert execution is not None and execution.status == ExecutionStatus.RUNNING
            with pytest.raises(ValueError, match="dispatch did not commit"):
                await cron_actions.pipeline_continue(claim=claim)
            cron_storage.update_run(run.id, status="dispatched")
            await cron_actions.pipeline_continue(claim=claim)
            assert work.pipeline is not None
            await work.pipeline
            pipeline_executor.execute.assert_awaited_once()
        finally:
            cron_actions.action_release(claim=claim)


def test_foreign_pipeline_child_does_not_hold_the_cron_job(
    cron_storage: CronJobStorage,
    temp_db: HubDatabase,
) -> None:
    foreign_project = LocalProjectManager(temp_db).create(name="foreign-pipeline-project")
    manager = LocalPipelineExecutionManager(temp_db, project_id=foreign_project.id)
    foreign = manager.create_execution("synthetic-pipeline")
    manager.update_execution_status(foreign.id, status=ExecutionStatus.RUNNING)
    job = _make_job(cron_storage, "pipeline", {"pipeline_name": "synthetic-pipeline"})
    run = _create_run(cron_storage, job)
    cron_storage.update_run(run.id, pipeline_execution_id=foreign.id)

    summary = cron_storage.reconcile_interrupted_runs(run.machine_id)

    assert summary["dispatched"] == 0
    interrupted = cron_storage.get_run(run.id)
    assert interrupted is not None and interrupted.status == "interrupted"
    cron_storage.update_run(run.id, status="dispatched")
    assert cron_storage.active_children_for_job(job.id, "pipeline") == []
    untouched = manager.get_execution(foreign.id)
    assert untouched is not None and untouched.status == ExecutionStatus.RUNNING


@pytest.mark.asyncio
async def test_execute_pipeline_default_overlap_skips_active_child(
    cron_storage: CronJobStorage,
) -> None:
    """Pipeline cron skips when a previous dispatched child is still active."""
    job = _make_job(cron_storage, "pipeline", {"pipeline_name": "approval"})
    previous = _create_run(cron_storage, job)
    assert previous is not None
    cron_storage.db.execute(
        """
        INSERT INTO pipeline_executions (id, pipeline_name, project_id, status)
        VALUES (%s, %s, %s, %s)
        """,
        ("eeeeeeee-eeee-4eee-8eee-eeeeeeee0202", "approval", PROJECT_ID, "waiting_approval"),
    )
    cron_storage.update_run(
        previous.id,
        status="dispatched",
        pipeline_execution_id="eeeeeeee-eeee-4eee-8eee-eeeeeeee0202",
        completed_at="2026-02-10T00:00:00+00:00",
    )
    run = _create_run(cron_storage, job)
    assert run is not None
    executor = CronExecutor(storage=cron_storage)

    result = await executor.execute(job, run)

    assert result.status == "skipped"
    assert "active child pipeline_execution eeeeeeee-eeee-4eee-8eee-eeeeeeee0202" in (
        result.output or ""
    )


@pytest.mark.asyncio
async def test_execute_pipeline_overlap_allow_launches_another_child(
    cron_storage: CronJobStorage, temp_db: HubDatabase
) -> None:
    """overlap_policy=allow bypasses active child overlap checks."""
    pipeline = MagicMock()
    pipeline.name = "approval"
    pipeline.model_dump_json.return_value = '{"name":"approval"}'
    pipeline_executor = MagicMock()
    pipeline_executor.loader = MagicMock()
    pipeline_executor.loader.load_pipeline = AsyncMock(return_value=pipeline)
    pipeline_executor.session_manager = SessionManager(temp_db)
    execution = MagicMock()
    execution.id = "eeeeeeee-eeee-4eee-8eee-eeeeeeee0203"
    pipeline_executor.execution_manager = MagicMock()
    pipeline_executor.execution_manager.create_execution.return_value = execution
    pipeline_executor.execute = AsyncMock(return_value=None)
    executor = CronExecutor(storage=cron_storage, pipeline_executor=pipeline_executor)
    job = _make_job(
        cron_storage,
        "pipeline",
        {"pipeline_name": "approval", "overlap_policy": "allow"},
    )
    previous = _create_run(cron_storage, job)
    assert previous is not None
    cron_storage.db.execute(
        """
        INSERT INTO pipeline_executions (id, pipeline_name, project_id, status)
        VALUES (%s, %s, %s, %s)
        """,
        ("eeeeeeee-eeee-4eee-8eee-eeeeeeee0204", "approval", PROJECT_ID, "running"),
    )
    cron_storage.update_run(
        previous.id,
        status="dispatched",
        pipeline_execution_id="eeeeeeee-eeee-4eee-8eee-eeeeeeee0204",
        completed_at="2026-02-10T00:00:00+00:00",
    )
    run = _create_run(cron_storage, job)
    assert run is not None

    result = await executor.execute(job, run)
    if executor._background_tasks:
        await asyncio.gather(*list(executor._background_tasks), return_exceptions=True)

    assert result.status == "dispatched"
    assert result.pipeline_execution_id == "eeeeeeee-eeee-4eee-8eee-eeeeeeee0203"
    pipeline_executor.loader.load_pipeline.assert_awaited_once_with("approval", job.project_id)


@pytest.mark.asyncio
async def test_execute_agent_spawn_invalid_overlap_policy_fails(
    cron_storage: CronJobStorage,
) -> None:
    """Invalid overlap policy is recorded as a failed cron run."""
    executor = CronExecutor(storage=cron_storage, agent_runner=MagicMock())
    job = _make_job(
        cron_storage,
        "agent_spawn",
        {"prompt": "hello", "overlap_policy": "sometimes"},
    )
    run = _create_run(cron_storage, job)

    result = await executor.execute(job, run)

    assert result.status == "failed"
    assert "Invalid overlap_policy" in (result.error or "")


@pytest.mark.asyncio
async def test_execute_unknown_action_type(
    cron_storage: CronJobStorage, executor: CronExecutor
) -> None:
    """Unknown action_type returns error."""
    job = _make_job(cron_storage, "shell", {"command": "echo"})
    # Hack action_type to something invalid
    job.action_type = cast(ChildActionType, "unknown")
    run = _create_run(cron_storage, job)

    result = await executor.execute(job, run)
    assert result.status == "failed"
    assert "Unknown action_type" in (result.error or "")


@pytest.mark.asyncio
async def test_execute_updates_run_status(
    cron_storage: CronJobStorage, executor: CronExecutor
) -> None:
    """Execute updates run to 'completed' and clears stale errors."""
    job = _make_job(cron_storage, "shell", {"command": "echo", "args": ["test"]})
    run = _create_run(cron_storage, job)
    cron_storage.update_run(run.id, error="Cron run exceeded running timeout (60s)")
    assert run.status == "pending"

    await executor.execute(job, run)
    # Fetch fresh from DB
    final = cron_storage.get_run(run.id)
    assert final is not None
    assert final.status == "completed"
    assert final.started_at is not None
    assert final.completed_at is not None
    assert final.error is None


@pytest.mark.asyncio
async def test_execute_shell_missing_command(
    cron_storage: CronJobStorage, executor: CronExecutor
) -> None:
    """Shell action without command in config returns error."""
    job = _make_job(cron_storage, "shell", {"args": ["hello"]})
    run = _create_run(cron_storage, job)

    result = await executor.execute(job, run)
    assert result.status == "failed"
    assert "command" in (result.error or "").lower()


# --- Handler action type tests ---


@pytest.mark.asyncio
async def test_execute_handler_success(
    cron_storage: CronJobStorage, executor: CronExecutor
) -> None:
    """Handler action dispatches to registered callable."""

    async def my_handler(job: CronJob) -> str:
        return f"handled: {job.name}"

    executor.register_handler("test_handler", my_handler)
    job = _make_job(cron_storage, "handler", {"handler": "test_handler"})
    run = _create_run(cron_storage, job)

    result = await executor.execute(job, run)
    assert result.status == "completed"
    assert "handled: Test handler" in (result.output or "")


@pytest.mark.asyncio
async def test_execute_preserves_oversized_handler_output(
    cron_storage: CronJobStorage, executor: CronExecutor
) -> None:
    output = "output:" + "x" * 12_000

    async def oversized_handler(_job: CronJob) -> str:
        return output

    executor.register_handler("oversized_output", oversized_handler)
    job = _make_job(cron_storage, "handler", {"handler": "oversized_output"})
    run = _create_run(cron_storage, job)

    result = await executor.execute(job, run)

    assert result.status == "completed"
    assert result.output == output


@pytest.mark.asyncio
async def test_execute_handler_missing_name(
    cron_storage: CronJobStorage, executor: CronExecutor
) -> None:
    """Handler action without handler name in config returns error."""
    job = _make_job(cron_storage, "handler", {"some_key": "value"})
    run = _create_run(cron_storage, job)

    result = await executor.execute(job, run)
    assert result.status == "failed"
    assert "handler" in (result.error or "").lower()


@pytest.mark.asyncio
async def test_execute_handler_unregistered(
    cron_storage: CronJobStorage, executor: CronExecutor
) -> None:
    """Handler action with unregistered handler name returns error."""
    job = _make_job(cron_storage, "handler", {"handler": "nonexistent"})
    run = _create_run(cron_storage, job)

    result = await executor.execute(job, run)
    assert result.status == "failed"
    assert "No handler registered" in (result.error or "")
    assert "nonexistent" in (result.error or "")


@pytest.mark.asyncio
async def test_execute_handler_error_propagates(
    cron_storage: CronJobStorage, executor: CronExecutor
) -> None:
    """Handler that raises an exception results in failed run."""

    async def failing_handler(job: CronJob) -> str:
        raise RuntimeError("handler exploded")

    executor.register_handler("boom", failing_handler)
    job = _make_job(cron_storage, "handler", {"handler": "boom"})
    run = _create_run(cron_storage, job)

    result = await executor.execute(job, run)
    assert result.status == "failed"
    assert "handler exploded" in (result.error or "")


@pytest.mark.asyncio
async def test_execute_preserves_oversized_handler_error(
    cron_storage: CronJobStorage, executor: CronExecutor
) -> None:
    error = "error:" + "y" * 7_000

    async def failing_handler(_job: CronJob) -> str:
        raise RuntimeError(error)

    executor.register_handler("oversized_error", failing_handler)
    job = _make_job(cron_storage, "handler", {"handler": "oversized_error"})
    run = _create_run(cron_storage, job)

    result = await executor.execute(job, run)

    assert result.status == "failed"
    assert result.error == error


@pytest.mark.asyncio
async def test_execute_handler_mapping_failure_result_records_failed_run(
    cron_storage: CronJobStorage, executor: CronExecutor
) -> None:
    """Handler success=false mapping results fail the cron run."""

    async def failing_handler(job: CronJob) -> dict[str, object]:
        return {"success": False, "error": "handler reported failure"}

    executor.register_handler("mapping_failure", failing_handler)
    job = _make_job(cron_storage, "handler", {"handler": "mapping_failure"})
    run = _create_run(cron_storage, job)

    result = await executor.execute(job, run)

    assert result.status == "failed"
    assert result.error == "handler reported failure"


@pytest.mark.asyncio
async def test_execute_handler_json_failure_result_records_failed_run(
    cron_storage: CronJobStorage, executor: CronExecutor
) -> None:
    """Handler JSON object strings with ok=false fail the cron run."""

    async def failing_handler(job: CronJob) -> str:
        return '{"ok": false, "error": "json failure"}'

    executor.register_handler("json_failure", failing_handler)
    job = _make_job(cron_storage, "handler", {"handler": "json_failure"})
    run = _create_run(cron_storage, job)

    result = await executor.execute(job, run)

    assert result.status == "failed"
    assert result.error == "json failure"


# --- agent_definition resolution tests ---


@pytest.mark.asyncio
async def test_execute_agent_spawn_with_agent_definition(
    cron_storage: CronJobStorage,
) -> None:
    """Named cron agents delegate prompt assembly and use their configured provider."""
    mock_runner = MagicMock()
    executor = CronExecutor(
        storage=cron_storage,
        agent_runner=mock_runner,
        services=_agent_spawn_services(),
    )

    job = _make_job(
        cron_storage,
        "agent_spawn",
        {
            "prompt": "Fix the bug",
            "agent_definition": "test-agent",
        },
    )
    run = _create_run(cron_storage, job)

    mock_body = AgentDefinitionBody.model_validate(
        {
            "name": "test-agent",
            "prompts": {"agent": "## Agent\nYou are a developer"},
            "provider": "grok",
            "workflows": {"rule_selectors": {"include": []}},
        }
    )

    mock_result = {"success": True, "run_id": "dddddddd-dddd-4ddd-8ddd-dddddddd0def"}
    with (
        patch("gobby.workflows.agent_resolver.resolve_agent", return_value=mock_body),
        patch(
            "gobby.mcp_proxy.tools.spawn_agent._implementation.spawn_agent_impl",
            new_callable=AsyncMock,
            return_value=mock_result,
        ) as mock_spawn,
    ):
        result = await executor.execute(job, run)

    assert result.status == "dispatched"
    call_kwargs = mock_spawn.call_args
    assert call_kwargs is not None
    assert call_kwargs.kwargs["prompt"] == "Fix the bug"
    assert call_kwargs.kwargs["agent_body"] is mock_body
    assert call_kwargs.kwargs["initial_variables"] == {"_agent_type": "test-agent"}
    # Provider from agent definition should be used (no explicit provider in config)
    assert call_kwargs.kwargs.get("provider") == "grok"


@pytest.mark.asyncio
async def test_execute_agent_spawn_agent_definition_not_found(
    cron_storage: CronJobStorage,
) -> None:
    """agent_spawn continues without preamble if agent_definition not found."""
    mock_runner = MagicMock()
    executor = CronExecutor(
        storage=cron_storage,
        agent_runner=mock_runner,
        services=_agent_spawn_services(),
    )

    job = _make_job(
        cron_storage,
        "agent_spawn",
        {
            "prompt": "Do stuff",
            "agent_definition": "nonexistent-agent",
        },
    )
    run = _create_run(cron_storage, job)

    mock_result = {"success": True, "run_id": "dddddddd-dddd-4ddd-8ddd-dddddddd0987"}
    with (
        patch("gobby.workflows.agent_resolver.resolve_agent", return_value=None),
        patch(
            "gobby.mcp_proxy.tools.spawn_agent._implementation.spawn_agent_impl",
            new_callable=AsyncMock,
            return_value=mock_result,
        ) as mock_spawn,
    ):
        result = await executor.execute(job, run)

    assert result.status == "dispatched"
    # Prompt should be unchanged (no preamble)
    call_kwargs = mock_spawn.call_args
    assert call_kwargs.kwargs.get("prompt") == "Do stuff"


@pytest.mark.asyncio
async def test_agent_spawn_supplies_owning_completion_registry(
    cron_storage: CronJobStorage,
) -> None:
    """Plan 1.4.10: the cron surface passes its registry into spawn_agent_impl,
    so the deferred health check can wake a pre-registered waiter."""
    registry = object()
    executor = CronExecutor(
        storage=cron_storage,
        agent_runner=MagicMock(),
        services=_agent_spawn_services(completion_registry=registry),
    )
    job = _make_job(
        cron_storage,
        "agent_spawn",
        {"prompt": "say hello", "provider": "claude", "timeout_seconds": 30},
    )
    run = _create_run(cron_storage, job)
    assert run is not None

    with patch(
        "gobby.mcp_proxy.tools.spawn_agent._implementation.spawn_agent_impl",
        new_callable=AsyncMock,
        return_value={"success": True, "run_id": "dddddddd-dddd-4ddd-8ddd-dddddddd0abc"},
    ) as mock_spawn:
        result = await executor.execute(job, run)

    assert result.status == "dispatched"
    assert mock_spawn.call_args.kwargs["completion_registry"] is registry


def test_pipeline_project_context_uses_machine_checkout(  # tdd-red window
    cron_storage: CronJobStorage,
    temp_db: HubDatabase,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    from pathlib import Path as PathType

    from tests.fixtures.isolated_checkout import install_isolated_checkout_project

    isolated = install_isolated_checkout_project(
        temp_db, tmp_path / "repo", monkeypatch=monkeypatch
    )
    executor = CronExecutor(storage=cron_storage)

    ctx = executor._pipeline_project_context(isolated.project.id)

    assert ctx["id"] == isolated.project.id
    assert ctx["project_path"] == isolated.root_path
    assert PathType(ctx["project_path"]).exists()


def test_pipeline_project_context_fails_closed_without_checkout(  # tdd-red window
    cron_storage: CronJobStorage,
    temp_db: HubDatabase,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    from gobby.storage.project_checkouts import CheckoutNotFoundError
    from gobby.storage.projects import LocalProjectManager
    from tests.fixtures.isolated_checkout import insert_isolated_machine, patch_local_machine_id

    machine_id = insert_isolated_machine(temp_db)
    patch_local_machine_id(monkeypatch, machine_id)
    project = LocalProjectManager(temp_db).create(name="cron-no-checkout")
    executor = CronExecutor(storage=cron_storage)

    with pytest.raises(CheckoutNotFoundError):
        executor._pipeline_project_context(project.id)


@pytest.mark.asyncio
async def test_execute_pipeline_keeps_project_id_without_checkout(
    cron_storage: CronJobStorage, temp_db: HubDatabase
) -> None:
    """A project with no resolvable checkout root still hands its id downstream."""
    pipeline = MagicMock()
    pipeline.name = "cron-test-pipeline"
    pipeline.model_dump_json.return_value = '{"name":"cron-test-pipeline"}'

    pipeline_executor = MagicMock()
    pipeline_executor.loader = MagicMock()
    pipeline_executor.loader.load_pipeline = AsyncMock(return_value=pipeline)
    pipeline_executor.session_manager = SessionManager(temp_db)

    execution = MagicMock()
    execution.id = "eeeeeeee-eeee-4eee-8eee-eeeeeeee0202"
    pipeline_executor.execution_manager = MagicMock()
    pipeline_executor.execution_manager.create_execution.return_value = execution

    executor = CronExecutor(storage=cron_storage, pipeline_executor=pipeline_executor)
    background = AsyncMock(return_value=None)

    # PROJECT_ID is a checkout-free sentinel, so the root lookup is refused.
    job = _make_job(cron_storage, "pipeline", {"pipeline_name": "cron-test-pipeline"})
    run = _create_run(cron_storage, job)
    assert run is not None

    with patch.object(executor, "_run_pipeline_background", new=background):
        result = await executor.execute(job, run)
        if executor._background_tasks:
            await asyncio.gather(*list(executor._background_tasks), return_exceptions=True)

    assert result.status == "dispatched"
    assert background.await_args is not None
    assert background.await_args.kwargs["project_ctx"] == {"id": PROJECT_ID, "project_path": None}
