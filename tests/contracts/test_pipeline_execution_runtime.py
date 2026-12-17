"""Record the observed Python PIPE-2 runtime and cron dispatch contracts."""

from __future__ import annotations

import asyncio
import json
import os
import re
from collections.abc import Callable
from dataclasses import dataclass, field
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from unittest.mock import AsyncMock, MagicMock

import httpx
import pytest
from fastapi import FastAPI
from fastapi.encoders import jsonable_encoder

from gobby.config.cron import CronConfig
from gobby.hub.caller_scope import bind_caller, reset_caller
from gobby.mcp_proxy.tools.internal import InternalToolRegistry
from gobby.mcp_proxy.tools.workflows import create_workflows_registry
from gobby.mcp_proxy.tools.workflows._pipeline_execution import _background_tasks_by_execution
from gobby.scheduler.executor import CronExecutor
from gobby.scheduler.scheduler import CronScheduler
from gobby.servers.routes.pipelines import create_pipelines_router
from gobby.storage.cron import CronJobStorage
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.pipelines import LocalPipelineExecutionManager
from gobby.storage.project_checkouts import LocalProjectCheckoutManager
from gobby.storage.sessions import SessionManager
from gobby.utils.project_context import reset_project_context, set_project_context
from gobby.utils.session_context import session_context_for_test
from gobby.worker import cron_actions
from gobby.worker.gate import owner_scope
from gobby.workflows.pipeline_executor import PipelineExecutor
from gobby.workflows.pipeline_loader import PipelineLoader
from gobby.workflows.pipeline_models import PipelineApproval, PipelineDefinition, PipelineStep
from gobby.workflows.pipeline_state import ExecutionStatus, StepStatus
from gobby.workflows.templates import TemplateEngine
from tests.config_runtime_helpers import static_cron_capture
from tests.fixtures.postgres import TEST_USER_ID

BASE = "5e989bbb82c5e7dc4bea84f0f69c4c06e6308ad2"
FIXTURE = Path(__file__).with_name("pipeline_execution") / "runtime.json"
PROJECT = "44090000-0000-4000-8000-000000000001"
MACHINE = "44090000-0000-4000-8000-000000000002"
OTHER_USER = "44090000-0000-4000-8000-000000000003"
UUID_TEXT = re.compile(r"[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}")
UUID_PREFIX = re.compile(r"\b[0-9a-f]{8}\b")
TIMESTAMP = re.compile(r"\d{4}-\d\d-\d\d[T ]\d\d:\d\d:\d\d(?:\.\d+)?(?:Z|[+-]\d\d:\d\d)")


async def _inline_db[Result](operation: Callable[..., Result], *args: Any, **kwargs: Any) -> Result:
    return operation(*args, **kwargs)


def _definitions() -> dict[str, PipelineDefinition]:
    entries = (
        PipelineDefinition(
            name="synthetic-runtime-success",
            inputs={"label": {"type": "string", "default": "default-label"}},
            steps=[
                PipelineStep(id="produce", exec="synthetic echo ${{ inputs.label }}"),
                PipelineStep(
                    id="skip",
                    exec="synthetic must-not-execute",
                    condition="inputs.label == 'never'",
                ),
            ],
            outputs={"result": "${{ steps.produce.output.stdout }}"},
        ),
        PipelineDefinition(
            name="synthetic-runtime-resume",
            steps=[
                PipelineStep(id="before", exec="synthetic echo before"),
                PipelineStep(id="retry", exec="synthetic retry"),
                PipelineStep(id="after", exec="synthetic echo after"),
            ],
        ),
        PipelineDefinition(
            name="synthetic-runtime-approval",
            steps=[
                PipelineStep(
                    id="gate",
                    exec="synthetic echo approved",
                    approval=PipelineApproval(
                        required=True, message="Synthetic decision", timeout_seconds=30
                    ),
                )
            ],
        ),
    )
    return {entry.name: entry for entry in entries}


@dataclass
class _FakeExec:
    """Replace only the subprocess boundary and retain each rendered command."""

    commands: list[str] = field(default_factory=list)
    retry_attempts: int = 0

    async def __call__(self, command: str, _context: dict[str, Any]) -> dict[str, object]:
        self.commands.append(command)
        if command == "synthetic retry":
            self.retry_attempts += 1
            if self.retry_attempts == 1:
                return {"stdout": "", "stderr": "synthetic retry failure", "exit_code": 7}
            return {"stdout": "retried", "stderr": "", "exit_code": 0}
        if not command.startswith("synthetic echo "):
            raise AssertionError(f"Unexpected synthetic command: {command!r}")
        return {"stdout": command.removeprefix("synthetic echo "), "stderr": "", "exit_code": 0}


@dataclass
class _Runtime:
    db: HubDatabase
    store: LocalPipelineExecutionManager
    executor: PipelineExecutor
    registry: InternalToolRegistry
    session_id: str
    client: httpx.AsyncClient
    approval_tokens: list[str] = field(default_factory=list)

    def snapshot(self, execution_id: str) -> dict[str, object]:
        execution = self.store.get_execution(execution_id)
        row = (
            None
            if execution is None
            else {**execution.to_dict(), "resume_token": execution.resume_token}
        )
        return {
            "execution": row,
            "steps": [step.to_dict() for step in self.store.get_steps_for_execution(execution_id)],
        }

    async def tool(self, tool_name: str, **arguments: Any) -> Any:
        return await self.registry.call(tool_name, arguments)

    async def request(self, method: str, path: str, **kwargs: Any) -> dict[str, Any]:
        response = await self.client.request(method, f"/api/pipelines{path}", **kwargs)
        return {"status_code": response.status_code, "body": response.json()}

    async def run_http(self, name: str, **inputs: Any) -> dict[str, Any]:
        return await self.request(
            "POST", "/run", json={"name": name, "project_id": PROJECT, "inputs": inputs}
        )

    def waiting_token(self, execution_id: str) -> str:
        steps = self.store.get_steps_for_execution(execution_id)
        assert len(steps) == 1 and steps[0].approval_token is not None
        token = steps[0].approval_token
        self.approval_tokens.append(token)
        return token


async def _wait_for_pipeline(execution_id: str) -> None:
    task = _background_tasks_by_execution.get(execution_id)
    if task is not None:
        await asyncio.wait_for(task, timeout=15)


async def _successful_run(runtime: _Runtime) -> dict[str, object]:
    name = "synthetic-runtime-success"
    started = await runtime.tool("run_pipeline", name=name, inputs={"label": "synthetic-label"})
    execution_id = started["execution_id"]
    await _wait_for_pipeline(execution_id)
    http_run = await runtime.run_http(name, label="http-label")
    http_id = http_run["body"]["execution_id"]
    return {
        "mcp_run": started,
        "mcp_status": await runtime.tool("get_pipeline_status", execution_id=execution_id),
        "mcp_step_status": await runtime.tool("get_step_status"),
        "mcp_list": await runtime.tool(
            "list_pipeline_executions", pipeline_name=name, include_steps=True
        ),
        "mcp_search": await runtime.tool(
            "search_pipeline_executions", query=name, status="completed"
        ),
        "http_run": http_run,
        "http_detail": await runtime.request("GET", f"/{http_id}"),
        "http_list": await runtime.request(
            "GET", "/executions", params={"project_id": PROJECT, "pipeline_name": name}
        ),
        "http_search": await runtime.request(
            "GET", "/executions/search", params={"project_id": PROJECT, "q": name}
        ),
        "mcp_database": runtime.snapshot(execution_id),
        "http_database": runtime.snapshot(http_id),
    }


async def _resume(runtime: _Runtime) -> dict[str, object]:
    started = await runtime.tool("run_pipeline", name="synthetic-runtime-resume")
    execution_id = started["execution_id"]
    await _wait_for_pipeline(execution_id)
    failed = runtime.snapshot(execution_id)
    resumed = await runtime.tool("resume_pipeline", execution_id=execution_id)
    await _wait_for_pipeline(execution_id)
    return {
        "run": started,
        "failed_database": failed,
        "resume": resumed,
        "resumed_database": runtime.snapshot(execution_id),
    }


async def _approvals(runtime: _Runtime) -> dict[str, object]:
    name = "synthetic-runtime-approval"
    result: dict[str, object] = {}
    for surface, decision in (
        ("mcp", "approve"),
        ("mcp", "reject"),
        ("http", "approve"),
        ("http", "reject"),
    ):
        if surface == "http":
            started = await runtime.run_http(name)
            execution_id = started["body"]["execution_id"]
        else:
            started = await runtime.tool("run_pipeline", name=name)
            execution_id = started["execution_id"]
            await _wait_for_pipeline(execution_id)
        token = runtime.waiting_token(execution_id)
        before = runtime.snapshot(execution_id)
        if surface == "http":
            reply = await runtime.request("POST", f"/{decision}/{token}")
        else:
            reply = await runtime.tool(f"{decision}_pipeline", token=token)
        after = runtime.snapshot(execution_id)
        if surface == "http":
            reused = await runtime.request("POST", f"/{decision}/{token}")
        else:
            reused = await runtime.tool(f"{decision}_pipeline", token=token)
        result[f"{surface}_{decision}"] = {
            "run": started,
            "waiting_database": before,
            "decision": reply,
            "decided_database": after,
            "reused_token": reused,
            "reused_database": runtime.snapshot(execution_id),
        }
    return result


async def _approval_expiry(runtime: _Runtime) -> dict[str, object]:
    started = await runtime.run_http("synthetic-runtime-approval")
    execution_id = started["body"]["execution_id"]
    runtime.waiting_token(execution_id)
    waiting = runtime.snapshot(execution_id)
    runtime.db.execute(
        "UPDATE step_executions SET started_at = %s WHERE execution_id = %s",
        ("2000-01-01T00:00:00+00:00", execution_id),
    )
    expired = runtime.store.get_expired_approval_steps()
    assert len(expired) == 1 and expired[0].execution_id == execution_id
    runtime.store.expire_approval_timeout(
        step_execution_id=expired[0].id, execution_id=execution_id
    )
    return {
        "run": started,
        "waiting_database": waiting,
        "expired_database": runtime.snapshot(execution_id),
    }


async def _control(runtime: _Runtime) -> dict[str, object]:
    execution = runtime.store.create_execution(
        "synthetic-runtime-control", session_id=runtime.session_id
    )
    runtime.store.update_execution_status(execution.id, ExecutionStatus.RUNNING)
    step = runtime.store.create_step_execution(execution.id, "synthetic-current")
    runtime.store.update_step_execution(step.id, StepStatus.RUNNING)
    running = runtime.snapshot(execution.id)
    failed_reply = await runtime.tool("fail_pipeline", message="synthetic guard reply")
    failed_database = runtime.snapshot(execution.id)
    caller = bind_caller(OTHER_USER, runtime.db)
    try:
        refused = await runtime.tool("cancel_pipeline", execution_id=execution.id)
    finally:
        reset_caller(caller)
    refused_database = runtime.snapshot(execution.id)
    caller = bind_caller(TEST_USER_ID, runtime.db)
    try:
        cancelled = await runtime.tool("cancel_pipeline", execution_id=execution.id)
    finally:
        reset_caller(caller)
    return {
        "running_database": running,
        "fail_reply": failed_reply,
        "fail_database": failed_database,
        "foreign_cancel": refused,
        "foreign_database": refused_database,
        "owner_cancel": cancelled,
        "owner_database": runtime.snapshot(execution.id),
    }


async def _evaluation(runtime: _Runtime) -> dict[str, object]:
    valid = await runtime.tool("evaluate_pipeline", name="synthetic-runtime-success")
    invalid = await runtime.tool("evaluate_pipeline", name="synthetic-runtime-invalid")
    coerced = await runtime.tool(
        "pipeline_eval", data={"count": "7", "allow": "false", "label": "synthetic"}
    )
    with pytest.raises((TypeError, ValueError, AttributeError)) as invalid_data:
        await runtime.tool("pipeline_eval", data=["synthetic-invalid"])
    return {
        "evaluate_valid": valid,
        "evaluate_invalid": invalid,
        "pipeline_eval": coerced,
        "invalid_data": {
            "type": type(invalid_data.value).__name__,
            "message": str(invalid_data.value),
        },
    }


async def _history(runtime: _Runtime) -> dict[str, object]:
    name = "synthetic-runtime-success"
    executions = runtime.store.list_executions(pipeline_name=name)
    before = [runtime.snapshot(row.id) for row in executions]
    preview = await runtime.tool("clear_pipeline_execution_history", pipeline_name=name)
    cleared = await runtime.tool(
        "clear_pipeline_execution_history", pipeline_name=name, confirm=True
    )
    after = [runtime.snapshot(row.id) for row in executions]
    return {"before": before, "preview": preview, "clear": cleared, "after": after}


async def _cron_dispatch(runtime: _Runtime) -> dict[str, object]:
    storage = CronJobStorage(runtime.db)
    executor = CronExecutor(storage=storage, pipeline_executor=runtime.executor)
    scheduler = CronScheduler(storage, executor, static_cron_capture(CronConfig()))
    job = storage.create_job(
        project_id=PROJECT,
        name="Synthetic pipeline cron",
        schedule_type="cron",
        action_type="pipeline",
        cron_expr="0 * * * *",
        timezone="UTC",
        action_config={
            "pipeline_name": "synthetic-runtime-success",
            "inputs": {"label": "cron-label"},
        },
    )
    run = storage.create_run(job.id, scheduler_owner=scheduler._scheduler_owner)
    assert run is not None
    claim = cron_actions.NativeCronClaim(
        run.id, PROJECT, run.machine_id, scheduler._scheduler_owner
    )
    before = {
        "id": run.id,
        "status": run.status,
        "pipeline_execution_id": run.pipeline_execution_id,
    }
    with owner_scope(SimpleNamespace(cron_scheduler=scheduler)):
        cron_actions.pipeline_dispatch(claim=claim)
        try:
            work = cron_actions._work(executor, claim)
            assert work.task is not None
            await asyncio.wait_for(work.task, timeout=15)
            outcome = cron_actions.action_poll(claim=claim)
            linked = storage.get_run(run.id)
            assert linked is not None and linked.pipeline_execution_id is not None, outcome
            return {
                "cron_before": before,
                "worker_reply": outcome,
                "cron_after": {
                    "id": linked.id,
                    "status": linked.status,
                    "pipeline_execution_id": linked.pipeline_execution_id,
                    "output": linked.output,
                },
                "linked_database": runtime.snapshot(linked.pipeline_execution_id),
            }
        finally:
            cron_actions.action_release(claim=claim)


def _normalize_step_ids(value: Any, aliases: dict[int, str]) -> None:
    if isinstance(value, list):
        for item in value:
            _normalize_step_ids(item, aliases)
    elif isinstance(value, dict):
        row_id = value.get("id")
        if "step_id" in value and isinstance(row_id, int):
            value["id"] = aliases.setdefault(row_id, f"<step-row-{len(aliases) + 1}>")
        for item in value.values():
            _normalize_step_ids(item, aliases)


def _normalized(observed: dict[str, object], tokens: list[str]) -> str:
    encoded = jsonable_encoder(observed)
    _normalize_step_ids(encoded, {})
    payload = json.dumps(encoded, indent=2, sort_keys=True)
    aliases = {
        value: f"<id-{index}>"
        for index, value in enumerate(dict.fromkeys(UUID_TEXT.findall(payload)), 1)
    }
    prefixes = {value[:8]: alias for value, alias in aliases.items()}
    payload = UUID_TEXT.sub(lambda match: aliases[match[0]], payload)
    payload = UUID_PREFIX.sub(lambda match: prefixes.get(match[0], match[0]), payload)
    payload = TIMESTAMP.sub("<timestamp>", payload)
    for index, token in enumerate(tokens, 1):
        payload = payload.replace(token, f"<approval-{index}>")
    return payload + "\n"


@pytest.mark.integration
@pytest.mark.asyncio
async def test_python_pipeline_execution_runtime(
    temp_db: HubDatabase, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    temp_db.execute(
        "INSERT INTO projects (id, name, created_at, updated_at) VALUES (%s, %s, now(), now())",
        (PROJECT, "Synthetic runtime"),
    )
    temp_db.execute(
        "INSERT INTO machines (id, hostname, owner_user_id) VALUES (%s, %s, %s)",
        (MACHINE, "synthetic-runtime-machine", TEST_USER_ID),
    )
    LocalProjectCheckoutManager(temp_db).register(MACHINE, PROJECT, str(tmp_path.resolve()))
    monkeypatch.setattr("gobby.utils.machine_id._cached_machine_id", MACHINE)
    sessions = SessionManager(temp_db)
    session = sessions.register("synthetic-runtime-session", MACHINE, "codex", PROJECT)
    store = LocalPipelineExecutionManager(temp_db, project_id=PROJECT)
    definitions = _definitions()

    async def load(name: str, _project: str | None) -> PipelineDefinition | None:
        if name == "synthetic-runtime-invalid":
            return PipelineDefinition.model_validate({"name": name, "steps": [{"id": "invalid"}]})
        return definitions.get(name)

    loader = MagicMock(spec=PipelineLoader)
    loader.load_pipeline = AsyncMock(side_effect=load)
    executor = PipelineExecutor(
        temp_db, store, None, TemplateEngine(), loader=loader, session_manager=sessions
    )
    executor.renderer.allowed_env_keys = frozenset()
    registry = create_workflows_registry(
        loader=loader,
        session_manager=sessions,
        db=temp_db,
        pipeline_executor_resolver=lambda project: executor if project == PROJECT else None,
    )
    fake_exec = _FakeExec()
    monkeypatch.setattr("gobby.workflows.pipeline_executor.execute_exec_step", fake_exec)
    server = MagicMock()
    server.services.database = temp_db
    server.services.workflow_loader = loader
    server.services.get_pipeline_executor.side_effect = (
        lambda project: executor if project == PROJECT else None
    )
    server.run_db = _inline_db
    server.auth_service.request_principal.return_value = None
    app = FastAPI()
    app.include_router(create_pipelines_router(server))
    project_token = set_project_context({"id": PROJECT})
    try:
        async with httpx.AsyncClient(
            transport=httpx.ASGITransport(app=app), base_url="http://pipeline.test"
        ) as client:
            runtime = _Runtime(temp_db, store, executor, registry, session.id, client)
            with session_context_for_test(session.id):
                observed = {
                    "version": 1,
                    "python_sha": BASE,
                    "success": await _successful_run(runtime),
                    "resume": await _resume(runtime),
                    "approvals": await _approvals(runtime),
                    "approval_expiry": await _approval_expiry(runtime),
                    "control": await _control(runtime),
                    "evaluation": await _evaluation(runtime),
                    "history": await _history(runtime),
                    "cron": await _cron_dispatch(runtime),
                    "rendered_commands": fake_exec.commands,
                }
    finally:
        reset_project_context(project_token)
    assert fake_exec.commands[:2] == ["synthetic echo synthetic-label", "synthetic echo http-label"]
    assert fake_exec.retry_attempts == 2
    assert "synthetic must-not-execute" not in fake_exec.commands
    payload = _normalized(observed, runtime.approval_tokens)
    override = os.environ.get("GOBBY_PIPELINE_RUNTIME_CORPUS")
    path = Path(override) if override else FIXTURE
    if os.environ.get("GOBBY_CORPUS_RECORD") == "1":
        if override is None or not path.is_absolute():
            pytest.fail("Recording requires an absolute GOBBY_PIPELINE_RUNTIME_CORPUS scratch path")
        with path.open("x", encoding="utf-8") as fixture:
            fixture.write(payload)
    else:
        assert json.loads(payload) == json.loads(path.read_text(encoding="utf-8"))
