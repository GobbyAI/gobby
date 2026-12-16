"""Synthetic resumable runbook: child identity, adoption, cancellation and refusal."""

from __future__ import annotations

import asyncio
import json
from typing import TYPE_CHECKING, Any
from unittest.mock import MagicMock

import pytest
from fastapi import FastAPI
from httpx import ASGITransport, AsyncClient

from gobby.mcp_proxy.tools.spawn_agent._seat_adoption import (
    authorize_pipeline_invocation,
    reconcile_pipeline_invocation,
)
from gobby.mcp_proxy.tools.workflows._pipeline_execution import (
    RUNBOOK_RESUME_REFUSED,
    _background_tasks_by_execution,
    cancel_pipeline,
    resume_interrupted_pipelines,
    resume_pipeline,
    run_pipeline,
)
from gobby.servers.routes.pipelines import create_pipelines_router
from gobby.storage.agents import LocalAgentRunManager
from gobby.storage.definitions.pipelines import PipelineDefinitionManager
from gobby.storage.pipelines import LocalPipelineExecutionManager
from gobby.storage.sessions import SessionManager, system_session_id
from gobby.utils.project_context import get_project_context
from gobby.utils.session_context import get_current_session_id
from gobby.workflows.definitions import PipelineDefinition
from gobby.workflows.pipeline_executor import PipelineExecutor, step_invocation_id
from gobby.workflows.pipeline_loader import PipelineLoader
from gobby.workflows.pipeline_state import ExecutionStatus, StepStatus
from gobby.workflows.templates import TemplateEngine

if TYPE_CHECKING:
    from gobby.storage.hub.protocol import HubDatabase

pytestmark = pytest.mark.integration

PROJECT_ID = "00000000-0000-0000-0000-000000000000"


class RunbookAgentsProxy:
    """Stub gobby-agents proxy: records each call and answers spawns like a placed reply."""

    def __init__(
        self, fail_agents: frozenset[str] = frozenset(), *, refuse_layout: bool = False
    ) -> None:
        self.calls: list[dict[str, Any]] = []
        self.fail_agents = fail_agents
        self.refuse_layout = refuse_layout

    async def get_tool_schema(
        self, server: str, tool: str, *, session_id: str | None
    ) -> dict[str, Any]:
        return {"success": True, "tool": {"inputSchema": {}}}

    async def call_tool(
        self,
        server: str,
        tool: str,
        arguments: dict[str, Any],
        *,
        session_id: str | None,
        enforce_workflow: bool,
    ) -> dict[str, Any]:
        project = get_project_context() or {}
        self.calls.append(
            {
                "tool": f"{server}:{tool}",
                "arguments": arguments,
                "session_id": session_id,
                "ambient_session_id": get_current_session_id(),
                "ambient_project_id": project.get("id"),
            }
        )
        if tool == "check_fixture_seats":
            return {
                "success": True,
                "launch": arguments["requested"].split(","),
                "live": {},
                "tab_exists": False,
                "workspace_id": "ws-1",
                "tab_title": TAB_TITLE,
            }
        if tool == "rebalance_tab" and self.refuse_layout:
            return {"success": False, "code": "forbidden", "error": "Skipped alpha: layout refused"}
        if tool == "list_tasks":
            return {"success": True, "tasks": [], "open_count": 0}
        # Non-spawn tools succeed without a spawn payload.
        if tool != "spawn_agent":
            return {"success": True}
        if arguments["agent"] in self.fail_agents:
            return {"success": False, "error": "spawn refused"}
        # Ids number spawns, so the plan writer is run-1 whatever steps launch before it.
        index = len(self.spawns())
        return {
            "success": True,
            "run_id": f"run-{index}",
            "pane_ref": f"pane-{index}",
            "tab_ref": f"tab-{index}",
        }

    def spawns(self) -> list[dict[str, Any]]:
        return [call["arguments"] for call in self.calls if call["tool"].endswith("spawn_agent")]


def _executor(temp_db: HubDatabase, proxy: RunbookAgentsProxy) -> PipelineExecutor:
    return PipelineExecutor(
        db=temp_db,
        execution_manager=LocalPipelineExecutionManager(temp_db, project_id=PROJECT_ID),
        llm_service=MagicMock(),
        loader=PipelineLoader(temp_db),
        tool_proxy_getter=lambda: proxy,
        template_engine=TemplateEngine(),
        session_manager=SessionManager(temp_db),
    )


async def _team_planning(temp_db: HubDatabase) -> PipelineDefinition:
    manager = PipelineDefinitionManager(temp_db)
    if manager.get_by_name("fixture-runbook") is None:
        manager.create(
            "fixture-runbook",
            {
                "name": "fixture-runbook",
                "type": "pipeline",
                "tags": ["runbook"],
                "resume_on_restart": True,
                "inputs": {key: {"default": value} for key, value in RUN_INPUTS.items()},
                "steps": [
                    {
                        "id": "admit",
                        "mcp": {
                            "server": "fixture-admission",
                            "tool": "check_fixture_seats",
                            "arguments": {"requested": "${{ inputs.seats }}"},
                        },
                    },
                    {
                        "id": "child_count",
                        "mcp": {
                            "server": "gobby-tasks",
                            "tool": "list_tasks",
                            "arguments": {"parent_task_id": "${{ inputs.task }}", "limit": 1},
                        },
                    },
                    {
                        "id": "children",
                        "mcp": {
                            "server": "gobby-tasks",
                            "tool": "list_tasks",
                            "arguments": {
                                "parent_task_id": "${{ inputs.task }}",
                                "limit": "${{ steps.child_count.output.open_count or 1 }}",
                            },
                        },
                    },
                    *[
                        {
                            "id": seat,
                            "condition": "${{ '" + seat + "' in steps.admit.output.launch }}",
                            "mcp": {
                                "server": "gobby-agents",
                                "tool": "spawn_agent",
                                "arguments": {
                                    "agent": seat,
                                    "reserved_run_id": "${{ invocation_id }}",
                                    "prompt": "${{ ([child['ref'] for child in steps.children.output.get('tasks', []) "
                                    "if child.get('category') == 'planning'] or [inputs.task])[0] }}",
                                },
                            },
                        }
                        for seat in SEATS
                    ],
                    {
                        "id": "notify",
                        "mcp": {
                            "server": "gobby-agents",
                            "tool": "send_message",
                            "arguments": {"content": "Fixture completed"},
                        },
                    },
                    {
                        "id": "arrange",
                        "mcp": {
                            "server": "gobby-workspaces",
                            "tool": "rebalance_tab",
                            "on_refused": "record",
                            "arguments": {},
                        },
                    },
                ],
            },
            tags=["runbook"],
        )
    pipeline = await PipelineLoader(temp_db).load_pipeline("fixture-runbook")
    assert pipeline is not None
    return pipeline


def _latest_execution_id(temp_db: HubDatabase) -> str:
    row = temp_db.fetchone(
        "SELECT id FROM pipeline_executions WHERE pipeline_name = %s "
        "ORDER BY created_at DESC LIMIT 1",
        ("fixture-runbook",),
    )
    assert row is not None
    return str(row["id"])


SEATS = ("alpha", "beta", "gamma")
SEATS_INPUT = ",".join(SEATS)
TAB_TITLE = "Team Planning - #25223"
RUN_INPUTS = {
    "workspace": "ws-1",
    "task": "#25223",
    "project_path": "/pilot/shared-checkout",
    "report_to": "gobby#14972",
    "seats": SEATS_INPUT,
}


async def test_partial_deploy_relaunches_missing_seat(temp_db: HubDatabase) -> None:
    pipeline = await _team_planning(temp_db)

    full = RunbookAgentsProxy()
    deployed = await _executor(temp_db, full).execute(pipeline, RUN_INPUTS, PROJECT_ID)
    assert deployed.status == ExecutionStatus.COMPLETED
    guard = full.calls[0]["arguments"]
    assert guard["requested"] == SEATS_INPUT
    writer, adversary, enhancer = full.spawns()
    for spawn, agent in zip((writer, adversary, enhancer), SEATS, strict=True):
        assert spawn["reserved_run_id"] == step_invocation_id(deployed.id, agent)

    partial = RunbookAgentsProxy(fail_agents=frozenset({"beta"}))
    with pytest.raises(RuntimeError, match="beta"):
        await _executor(temp_db, partial).execute(pipeline, RUN_INPUTS, PROJECT_ID)
    manager = LocalPipelineExecutionManager(temp_db, project_id=PROJECT_ID)
    steps = {
        step.step_id: step
        for step in manager.get_steps_for_execution(_latest_execution_id(temp_db))
    }
    assert steps["alpha"].status == StepStatus.COMPLETED
    assert json.loads(steps["alpha"].output_json or "null")["run_id"] == "run-1"
    assert steps["beta"].status == StepStatus.FAILED

    relaunch = RunbookAgentsProxy()
    result = await _executor(temp_db, relaunch).execute(
        pipeline, {**RUN_INPUTS, "seats": "beta"}, PROJECT_ID
    )
    assert result.status == ExecutionStatus.COMPLETED
    assert relaunch.calls[0]["arguments"]["requested"] == "beta"
    assert [spawn["agent"] for spawn in relaunch.spawns()] == ["beta"]


async def test_recorded_layout_refusal_completes_with_skipped_seat(temp_db: HubDatabase) -> None:
    pipeline = await _team_planning(temp_db)
    proxy = RunbookAgentsProxy(refuse_layout=True)

    result = await _executor(temp_db, proxy).execute(pipeline, RUN_INPUTS, PROJECT_ID)

    assert result.status == ExecutionStatus.COMPLETED
    steps = LocalPipelineExecutionManager(temp_db, project_id=PROJECT_ID).get_steps_for_execution(
        result.id
    )
    arrange = next(step for step in steps if step.step_id == "arrange")
    assert arrange.status == StepStatus.COMPLETED
    refusal = json.loads(arrange.output_json or "null")["refused"]
    assert refusal["code"] == "forbidden"
    assert "alpha" in refusal["error"]


LAYOUT_REFUSED = {
    "success": False,
    "error": "Workspace tools act only for a session or the operator's local token",
    "code": "forbidden",
}


def _assert_seats_parented(
    temp_db: HubDatabase, proxy: RunbookAgentsProxy, execution_id: str, parent_id: str
) -> None:
    child = SessionManager(temp_db).find_by_external_id(
        external_id=f"pipeline-{execution_id}", project_id=PROJECT_ID, source="pipeline"
    )
    assert child is not None
    assert child.parent_session_id == parent_id
    assert len(proxy.spawns()) == 3
    for call in proxy.calls:
        assert call["session_id"] == child.id
        assert call["ambient_session_id"] == child.id
        assert call["ambient_project_id"] == PROJECT_ID


async def test_entrypoint_parent_chain(temp_db: HubDatabase) -> None:
    await _team_planning(temp_db)
    caller = SessionManager(temp_db).register(
        external_id="runbook-caller", machine_id=None, source="claude", project_id=PROJECT_ID
    )

    mcp_proxy = RunbookAgentsProxy()
    started = await run_pipeline(
        PipelineLoader(temp_db),
        _executor(temp_db, mcp_proxy),
        "fixture-runbook",
        RUN_INPUTS,
        PROJECT_ID,
        session_id=caller.id,
    )
    assert started["success"] is True
    await _background_tasks_by_execution[started["execution_id"]]
    _assert_seats_parented(temp_db, mcp_proxy, started["execution_id"], caller.id)

    http_proxy = RunbookAgentsProxy()
    server = MagicMock()
    server.services.workflow_loader = PipelineLoader(temp_db)
    server.services.get_pipeline_executor.return_value = _executor(temp_db, http_proxy)
    app = FastAPI()
    app.include_router(create_pipelines_router(server))
    async with AsyncClient(transport=ASGITransport(app=app), base_url="http://test") as client:
        response = await client.post(
            "/api/pipelines/run",
            json={
                "name": "fixture-runbook",
                "project_id": PROJECT_ID,
                "inputs": {**RUN_INPUTS, "workspace": "ws-2"},
            },
        )
    assert response.status_code == 200
    assert response.json()["status"] == "completed"
    _assert_seats_parented(
        temp_db, http_proxy, response.json()["execution_id"], system_session_id()
    )


class InterruptingProxy(RunbookAgentsProxy):
    """Cancels the run, as a daemon stop does, when it reaches the named agent's spawn."""

    def __init__(self, interrupt_agent: str) -> None:
        super().__init__()
        self.interrupt_agent = interrupt_agent

    async def call_tool(
        self,
        server: str,
        tool: str,
        arguments: dict[str, Any],
        *,
        session_id: str | None,
        enforce_workflow: bool,
    ) -> dict[str, Any]:
        reply = await super().call_tool(
            server, tool, arguments, session_id=session_id, enforce_workflow=enforce_workflow
        )
        if arguments.get("agent") == self.interrupt_agent:
            raise asyncio.CancelledError
        return reply


@pytest.mark.parametrize(
    ("interrupt_agent", "resumed_agents"),
    [
        ("alpha", ["alpha", "beta", "gamma"]),
        ("beta", ["beta", "gamma"]),
    ],
)
async def test_restart_reruns_on_same_child(
    temp_db: HubDatabase, interrupt_agent: str, resumed_agents: list[str]
) -> None:
    pipeline = await _team_planning(temp_db)
    caller = SessionManager(temp_db).register(
        external_id="runbook-caller", machine_id=None, source="claude", project_id=PROJECT_ID
    )
    before = InterruptingProxy(interrupt_agent)
    with pytest.raises(asyncio.CancelledError):
        await _executor(temp_db, before).execute(
            pipeline, RUN_INPUTS, PROJECT_ID, session_id=caller.id
        )
    execution_id = _latest_execution_id(temp_db)
    interrupted = before.spawns()[-1]

    after = RunbookAgentsProxy()
    manager = LocalPipelineExecutionManager(temp_db, project_id=PROJECT_ID)
    resumed = await resume_interrupted_pipelines(
        PipelineLoader(temp_db), _executor(temp_db, after), manager
    )
    assert resumed == [execution_id]
    await _background_tasks_by_execution[execution_id]

    finished = manager.get_execution(execution_id)
    assert finished is not None
    assert finished.status == ExecutionStatus.COMPLETED
    # The writer's adversary/enhancer notice runs once the resumed seats have launched; the
    # arrange step tiles the tab after that. Planning-child steps completed before the restart.
    assert [call["tool"] for call in after.calls] == [
        *["gobby-agents:spawn_agent"] * len(resumed_agents),
        "gobby-agents:send_message",
        "gobby-workspaces:rebalance_tab",
    ]
    assert [spawn["agent"] for spawn in after.spawns()] == resumed_agents
    assert after.spawns()[0]["reserved_run_id"] == interrupted["reserved_run_id"]
    assert after.calls[0]["session_id"] == before.calls[-1]["session_id"]
    _assert_child_parent(temp_db, execution_id, caller.id, after.calls[0]["session_id"])
    writer = {step.step_id: step for step in manager.get_steps_for_execution(execution_id)}["alpha"]
    # The writer is the first spawn of either attempt, so its run is run-1 in both.
    assert json.loads(writer.output_json or "null")["run_id"] == "run-1"


class ManyChildrenProxy(RunbookAgentsProxy):
    """Lists the task's children as the daemon does: rows up to limit, open_count in total."""

    def __init__(self, children: list[dict[str, Any]]) -> None:
        super().__init__()
        self.children = children

    async def call_tool(
        self,
        server: str,
        tool: str,
        arguments: dict[str, Any],
        *,
        session_id: str | None,
        enforce_workflow: bool,
    ) -> dict[str, Any]:
        reply = await super().call_tool(
            server, tool, arguments, session_id=session_id, enforce_workflow=enforce_workflow
        )
        if tool != "list_tasks":
            return reply
        limit = arguments.get("limit", 50)
        return {
            "success": True,
            "tasks": self.children[:limit],
            "count": min(limit, len(self.children)),
            "open_count": len(self.children),
        }


async def test_planning_child_past_the_first_fifty_children_is_reused(
    temp_db: HubDatabase,
) -> None:
    pipeline = await _team_planning(temp_db)
    children = [
        {"ref": f"#{26000 + index}", "category": "code", "title": f"Child {index}"}
        for index in range(54)
    ]
    children.append({"ref": "#26100", "category": "planning", "title": "Plan #25248"})
    proxy = ManyChildrenProxy(children)

    result = await _executor(temp_db, proxy).execute(pipeline, RUN_INPUTS, PROJECT_ID)

    assert result.status == ExecutionStatus.COMPLETED
    lookups = [
        call["arguments"] for call in proxy.calls if call["tool"] == "gobby-tasks:list_tasks"
    ]
    assert [lookup["limit"] for lookup in lookups] == [1, len(children)]
    writer = proxy.spawns()[0]
    assert "#26100" in writer["prompt"]


@pytest.mark.parametrize("run_state", ["missing", "pending", "started"])
async def test_restart_reconciles_real_reserved_run(temp_db: HubDatabase, run_state: str) -> None:
    pipeline = await _team_planning(temp_db)
    before = InterruptingProxy("beta")
    with pytest.raises(asyncio.CancelledError):
        await _executor(temp_db, before).execute(pipeline, RUN_INPUTS, PROJECT_ID)
    execution_id = _latest_execution_id(temp_db)
    interrupted = before.spawns()[-1]
    run_id = interrupted["reserved_run_id"]
    sessions = SessionManager(temp_db)
    runs = LocalAgentRunManager(temp_db)
    # Any existing session row serves as the seat's child session here.
    seat_session_id = before.calls[-1]["session_id"]
    if run_state != "missing":
        run = runs.create(
            parent_session_id=before.calls[-1]["session_id"],
            child_session_id=seat_session_id,
            provider="claude",
            prompt="Interrupted placed seat",
            run_id=run_id,
        )
        if run_state == "started":
            assert runs.start(run.id) is not None
    else:
        assert runs.get(run_id) is None

    class ReconcileProxy(RunbookAgentsProxy):
        async def call_tool(
            self,
            server: str,
            tool: str,
            arguments: dict[str, Any],
            *,
            session_id: str | None,
            enforce_workflow: bool,
        ) -> dict[str, Any]:
            if server == "gobby-agents" and tool == "spawn_agent":
                assert session_id is not None
                caller = sessions.get(session_id)
                assert caller is not None
                reserved = arguments["reserved_run_id"]
                reply = authorize_pipeline_invocation(
                    temp_db,
                    caller,
                    parent_session_id=session_id,
                    project_id=PROJECT_ID,
                    reserved_run_id=reserved,
                ) or reconcile_pipeline_invocation(temp_db, sessions, caller, reserved)
                if reply is not None:
                    replies.append(reply)
                    return reply
            return await super().call_tool(
                server,
                tool,
                arguments,
                session_id=session_id,
                enforce_workflow=enforce_workflow,
            )

    replies: list[dict[str, Any]] = []
    manager = LocalPipelineExecutionManager(temp_db, project_id=PROJECT_ID)
    after = ReconcileProxy()
    resumed = await resume_interrupted_pipelines(
        PipelineLoader(temp_db), _executor(temp_db, after), manager
    )
    assert resumed == [execution_id]
    await _background_tasks_by_execution[execution_id]
    finished = manager.get_execution(execution_id)
    assert finished is not None
    if run_state == "missing":
        assert replies == []
        replayed = [spawn for spawn in after.spawns() if spawn["reserved_run_id"] == run_id]
        assert len(replayed) == 1 and replayed[0]["agent"] == "beta"
        assert finished.status == ExecutionStatus.COMPLETED
        return

    [reply] = replies
    assert "reserved_run_id is not a step invocation" not in reply.get("error", "")
    if run_state == "started":
        assert reply["success"] is True and reply["adopted"] is True
        assert reply["run_id"] == run_id
        # An adopted seat answers with the same ids a fresh launch returns.
        assert reply["agent_run_id"] == run_id
        assert reply["child_session_id"] == seat_session_id
    else:
        assert reply["success"] is False
        assert run_id in reply["error"]
        assert "fresh" in reply["error"].lower() and "launch" in reply["error"].lower()
    assert finished.status == (
        ExecutionStatus.COMPLETED if run_state == "started" else ExecutionStatus.FAILED
    )
    assert all(spawn["reserved_run_id"] != run_id for spawn in after.spawns())


@pytest.mark.parametrize(
    "reason",
    ["load_error", "missing", "disabled", "not_resumable", "unusable_snapshot", "new_run"],
)
async def test_restart_closes_child_only_for_skipped_old_execution(
    temp_db: HubDatabase, monkeypatch: pytest.MonkeyPatch, reason: str
) -> None:
    pipeline = await _team_planning(temp_db)
    before = InterruptingProxy("beta")
    with pytest.raises(asyncio.CancelledError):
        await _executor(temp_db, before).execute(pipeline, RUN_INPUTS, PROJECT_ID)
    execution_id = _latest_execution_id(temp_db)
    manager = LocalPipelineExecutionManager(temp_db, project_id=PROJECT_ID)
    execution = manager.get_execution(execution_id)
    assert execution is not None
    sessions = SessionManager(temp_db)
    child = sessions.find_by_external_id(
        external_id=f"pipeline-{execution_id}", project_id=PROJECT_ID, source="pipeline"
    )
    assert child is not None and child.status == "active"

    async def load(*args: object, **kwargs: object) -> PipelineDefinition | None:
        if reason == "load_error":
            raise ValueError("Definition could not be loaded")
        if reason in {"missing", "new_run"}:
            return None
        return pipeline.model_copy(
            update={"enabled": reason != "disabled", "resume_on_restart": reason != "not_resumable"}
        )

    if reason == "unusable_snapshot":
        with temp_db.transaction() as conn:
            conn.execute(
                "UPDATE pipeline_executions SET definition_json = %s WHERE id = %s",
                ("{}", execution_id),
            )
    loader = PipelineLoader(temp_db)
    monkeypatch.setattr(loader, "load_pipeline", load)
    after = RunbookAgentsProxy()
    resumed = await resume_interrupted_pipelines(
        loader,
        _executor(temp_db, after),
        manager,
        created_before=execution.created_at if reason == "new_run" else None,
    )
    assert resumed == [] and after.calls == []
    retained = sessions.get(child.id)
    assert retained is not None
    assert retained.status == ("active" if reason == "new_run" else "deleted")


class HoldingProxy(RunbookAgentsProxy):
    """Holds one seat's spawn open so a cancel lands mid-step."""

    def __init__(self, hold_agent: str) -> None:
        super().__init__()
        self.hold_agent = hold_agent
        self.held = asyncio.Event()

    async def call_tool(
        self,
        server: str,
        tool: str,
        arguments: dict[str, Any],
        *,
        session_id: str | None,
        enforce_workflow: bool,
    ) -> dict[str, Any]:
        if arguments.get("agent") == self.hold_agent:
            self.held.set()
            await asyncio.Event().wait()
        return await super().call_tool(
            server, tool, arguments, session_id=session_id, enforce_workflow=enforce_workflow
        )


async def test_operator_cancel_closes_resumable_child(temp_db: HubDatabase) -> None:
    pipeline = await _team_planning(temp_db)
    assert pipeline.resume_on_restart is True
    proxy = HoldingProxy("beta")
    started = await run_pipeline(
        PipelineLoader(temp_db),
        _executor(temp_db, proxy),
        "fixture-runbook",
        RUN_INPUTS,
        PROJECT_ID,
    )
    execution_id = started["execution_id"]
    await asyncio.wait_for(proxy.held.wait(), timeout=10)
    manager = LocalPipelineExecutionManager(temp_db, project_id=PROJECT_ID)

    result = await cancel_pipeline(manager, execution_id)

    assert result["success"] is True, result
    cancelled = manager.get_execution(execution_id)
    assert cancelled is not None and cancelled.status == ExecutionStatus.CANCELLED
    child = SessionManager(temp_db).find_by_external_id(
        external_id=f"pipeline-{execution_id}", project_id=PROJECT_ID, source="pipeline"
    )
    assert child is not None
    assert child.status == "deleted"


def _assert_child_parent(
    temp_db: HubDatabase, execution_id: str, parent_id: str, child_id: str
) -> None:
    child = SessionManager(temp_db).find_by_external_id(
        external_id=f"pipeline-{execution_id}", project_id=PROJECT_ID, source="pipeline"
    )
    assert child is not None
    assert child.id == child_id
    assert child.parent_session_id == parent_id


def _mutate_current_definition(temp_db: HubDatabase, mutation: str) -> None:
    manager = PipelineDefinitionManager(temp_db)
    row = manager.get_by_name("fixture-runbook")
    assert row is not None
    if mutation == "untagged":
        manager.update(row.id, tags=["gobby"])
    elif mutation == "changed":
        replacement = {
            "name": "fixture-runbook",
            "type": "pipeline",
            "steps": [{"id": "noop", "exec": "true"}],
        }
        manager.update(row.id, definition_json=json.dumps(replacement))
    elif mutation == "deleted":
        assert manager.delete(row.id)


@pytest.mark.parametrize("mutation", ["unchanged", "untagged", "changed", "deleted"])
async def test_failed_runbook_resume_refused(temp_db: HubDatabase, mutation: str) -> None:
    pipeline = await _team_planning(temp_db)
    proxy = RunbookAgentsProxy(fail_agents=frozenset({"beta"}))
    executor = _executor(temp_db, proxy)
    with pytest.raises(RuntimeError, match="beta"):
        await executor.execute(pipeline, RUN_INPUTS, PROJECT_ID)
    execution_id = _latest_execution_id(temp_db)
    manager = LocalPipelineExecutionManager(temp_db, project_id=PROJECT_ID)

    def snapshot() -> tuple[Any, ...]:
        execution = manager.get_execution(execution_id)
        assert execution is not None
        steps = manager.get_steps_for_execution(execution_id)
        return (
            execution.status,
            execution.outputs_json,
            [(step.step_id, step.status, step.output_json, step.error) for step in steps],
        )

    before = snapshot()
    _mutate_current_definition(temp_db, mutation)
    calls_before = len(proxy.calls)

    result = await resume_pipeline(
        PipelineLoader(temp_db), executor, manager, execution_id, PROJECT_ID
    )

    assert result["success"] is False
    assert result["error_code"] == RUNBOOK_RESUME_REFUSED
    assert "seats" in result["error"]
    assert execution_id not in _background_tasks_by_execution
    assert snapshot() == before
    assert before[0] == ExecutionStatus.FAILED
    assert len(proxy.calls) == calls_before
