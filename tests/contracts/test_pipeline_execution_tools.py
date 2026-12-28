"""Record the pipeline execution tools: schemas, exposed pipelines, refusals and queries."""

from __future__ import annotations

import asyncio
import json
import os
import re
from contextlib import nullcontext
from copy import deepcopy
from pathlib import Path
from typing import Any, cast
from unittest.mock import AsyncMock
from urllib.parse import quote

import httpx
import pytest
from fastapi.encoders import jsonable_encoder
from mcp.types import CallToolResult, TextContent

from gobby.mcp_proxy.manager import MCPClientManager
from gobby.mcp_proxy.server import GobbyDaemonTools
from gobby.mcp_proxy.tools.internal import InternalRegistryManager, InternalToolRegistry
from gobby.mcp_proxy.tools.workflows import create_workflows_registry
from gobby.mcp_proxy.tools.workflows._pipeline_execution import _background_tasks_by_execution
from gobby.servers.websocket.handlers.core import HandlerMixin
from gobby.storage.definitions.pipelines import PipelineDefinitionManager
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.pipelines import LocalPipelineExecutionManager
from gobby.storage.sessions import SessionManager
from gobby.utils.project_context import reset_project_context, set_project_context
from gobby.utils.session_context import session_context_for_test
from gobby.workflows.pipeline_executor import PipelineExecutor
from gobby.workflows.pipeline_loader import PipelineLoader
from gobby.workflows.pipeline_state import ExecutionStatus, StepStatus
from gobby.workflows.templates import TemplateEngine
from tests.fixtures.postgres import TEST_USER_ID
from tests.mcp_proxy.caller_principal_support import operator_caller
from tests.servers.conftest import create_http_server

PYTHON_SHA = "ef73f6c22d47e47879ce148d0a729b1482872503"
FIXTURE = Path(__file__).with_name("pipeline_execution") / "tools.json"
PROJECT = "44450000-0000-4000-8000-000000000001"
OTHER_PROJECT = "44450000-0000-4000-8000-000000000002"
MACHINE = "44450000-0000-4000-8000-000000000003"
MISSING = "44450000-0000-4000-8000-000000000004"
UUID_TEXT = re.compile(r"[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}")
TIMESTAMP = re.compile(r"\d{4}-\d\d-\d\d[T ]\d\d:\d\d:\d\d(?:\.\d+)?(?:Z|[+-]\d\d:\d\d)")
# Each tool, with the argument that names its target.
TOOLS: dict[str, str | None] = {
    "run_pipeline": "name",
    "resume_pipeline": "execution_id",
    "cancel_pipeline": "execution_id",
    "fail_pipeline": "message",
    "approve_pipeline": "token",
    "reject_pipeline": "token",
    "get_pipeline_status": "execution_id",
    "get_step_status": None,
    "list_pipeline_executions": None,
    "search_pipeline_executions": "query",
    "clear_pipeline_execution_history": "pipeline_name",
    "evaluate_pipeline": "name",
    "pipeline_eval": "data",
}
EXPOSED = "pipeline:"
STEPS = [{"id": "produce", "exec": "synthetic echo"}]
# Calls sent through every route: each case is a tool and its arguments.
ROUTE_CALLS: dict[str, tuple[str, dict[str, Any]]] = {
    "integer": ("list_pipeline_executions", {"limit": 2}),
    "text_integer": ("list_pipeline_executions", {"limit": "2"}),
    "text_boolean": ("list_pipeline_executions", {"brief": "false"}),
    "exposed_text_integer": (
        "pipeline:synthetic-exposed-inputs",
        {"needed": "7", "untyped": "synthetic"},
    ),
    "missing_argument": ("pipeline:synthetic-exposed-inputs", {"needed": 7}),
    # Its definition has changed since the start: the list still asks for `before`.
    "changed_old_input": ("pipeline:synthetic-exposed-change", {"before": 7}),
    "changed_new_input": ("pipeline:synthetic-exposed-change", {"after": 7}),
    "unlisted_argument": ("pipeline:synthetic-exposed-plain", {"unlisted": 1}),
    "unknown_type": ("pipeline:synthetic-exposed-untyped", {"odd": {"nested": 1}, "count": 7}),
    "beside_unknown_type": ("pipeline:synthetic-exposed-untyped", {"odd": 1, "count": "text"}),
    "missing_beside_unknown_type": ("pipeline:synthetic-exposed-untyped", {"odd": 1}),
    "odd_name": ("pipeline:synthetic exposed/odd", {}),
}
COERCED = (
    "true",
    "FALSE",
    "7",
    " 7 ",
    "-0",
    "+7",
    "1_000",
    "1__0",
    "007",
    "0x10",
    "1.50",
    "1e3",
    ".5",
    "5.",
    "1_0.5",
    "inf",
    "-Infinity",
    "nan",
    "",
    " ",
    "\u0663",
    "123456789012345678901234567890",
    "synthetic",
)


class _Rig:
    def __init__(self, db: HubDatabase, monkeypatch: pytest.MonkeyPatch) -> None:
        self.db = db
        self.sessions = SessionManager(db)
        self.session = self.sessions.register(
            "synthetic-tools-session", MACHINE, "codex", PROJECT
        ).id
        self.stores = {
            project: LocalPipelineExecutionManager(db, project_id=project)
            for project in (PROJECT, OTHER_PROJECT)
        }
        self.definitions = PipelineDefinitionManager(db)
        self.loader = PipelineLoader(db)
        self.executors = {
            project: PipelineExecutor(
                db, store, None, TemplateEngine(), loader=self.loader, session_manager=self.sessions
            )
            for project, store in self.stores.items()
        }
        for executor in self.executors.values():
            executor.renderer.allowed_env_keys = frozenset()

        async def execute(_command: str, _context: dict[str, Any]) -> dict[str, Any]:
            return {"stdout": "synthetic\n", "stderr": "", "exit_code": 0}

        monkeypatch.setattr("gobby.workflows.pipeline_executor.execute_exec_step", execute)
        self.registry = self.build()

    def build(self) -> InternalToolRegistry:
        """Build the registry as a daemon start does."""
        return create_workflows_registry(
            loader=self.loader,
            session_manager=self.sessions,
            db=self.db,
            pipeline_executor_resolver=self.executors.get,
        )

    async def call(
        self,
        tool: str,
        arguments: dict[str, Any],
        *,
        session: bool = True,
        project: str | None = PROJECT,
    ) -> Any:
        # An empty context means no project. None would fall back to the working directory's.
        token = set_project_context({} if project is None else {"id": project})
        try:
            with session_context_for_test(self.session) if session else nullcontext():
                reply = await self.registry.call(tool, arguments)
        except Exception as error:
            return {"raised": type(error).__name__}
        finally:
            reset_project_context(token)
        execution = reply.get("execution_id") if isinstance(reply, dict) else None
        task = _background_tasks_by_execution.get(execution) if execution else None
        if task is not None:
            await asyncio.gather(task, return_exceptions=True)
        return reply

    def rows(self) -> list[dict[str, Any]]:
        return [
            dict(row)
            for row in self.db.fetchall(
                "SELECT id, project_id, pipeline_name, status, inputs_json, continuation_prompt "
                "FROM pipeline_executions ORDER BY created_at, id"
            )
        ]


def _exposed_tools(registry: InternalToolRegistry) -> list[dict[str, Any] | None]:
    names = [tool["name"] for tool in registry.list_tools()]
    return [registry.get_schema(name) for name in names if name.startswith(EXPOSED)]


def _exposed_names(registry: InternalToolRegistry) -> list[str]:
    return [tool["name"] for tool in registry.list_tools() if tool["name"].startswith(EXPOSED)]


def _schemas(registry: InternalToolRegistry) -> dict[str, Any]:
    briefs = {tool["name"]: tool["brief"] for tool in registry.list_tools()}
    recorded: dict[str, Any] = {}
    for name in TOOLS:
        metadata = registry.get_tool_metadata(name)
        assert metadata is not None
        recorded[name] = {
            "schema": registry.get_schema(name),
            "brief": briefs[name],
            "read_only": metadata.read_only,
        }
    return recorded


def _seed_definitions(rig: _Rig) -> dict[str, str]:
    inputs = {
        "needed": {"type": "integer", "description": "Synthetic needed input"},
        "typed": {"type": "boolean", "default": False},
        "untyped": {"description": "Synthetic untyped input"},
        "null_default": {"default": None},
        "bare": "synthetic-bare",
        "number": 7,
    }
    entries: tuple[tuple[str, str | None, bool], ...] = (
        ("synthetic-exposed-inputs", None, True),
        ("synthetic-exposed-plain", None, True),
        ("synthetic-exposed-disable", None, True),
        ("synthetic-exposed-rename", None, True),
        ("synthetic-exposed-off", None, False),
        ("synthetic-exposed-project", PROJECT, True),
        ("synthetic-exposed-other", OTHER_PROJECT, True),
        ("synthetic exposed/odd", None, True),
        ("synthetic-exposed-change", None, True),
        ("synthetic-exposed-untyped", None, True),
        ("synthetic-exposed-twice", PROJECT, True),
        ("synthetic-exposed-twice", None, True),
    )
    ids: dict[str, str] = {}
    for name, project, enabled in entries:
        body: dict[str, Any] = {"name": name, "steps": STEPS, "expose_as_tool": True}
        if name == "synthetic-exposed-inputs":
            body |= {"inputs": inputs, "description": "Synthetic exposed pipeline"}
        elif name == "synthetic-exposed-change":
            body["inputs"] = {"before": {"type": "integer"}}
        elif name == "synthetic-exposed-untyped":
            body["inputs"] = {"odd": {"type": "synthetic"}, "count": {"type": "integer"}}
        elif name == "synthetic-exposed-twice":
            body["description"] = "Synthetic project" if project else "Synthetic global"
        ids[name] = rig.definitions.create(
            name,
            body,
            project_id=project,
            description=body.get("description"),
            enabled=enabled,
        ).id
    hidden = "synthetic-not-exposed"
    ids[hidden] = rig.definitions.create(hidden, {"name": hidden, "steps": STEPS}).id
    return ids


async def _exposed(rig: _Rig, ids: dict[str, str]) -> dict[str, Any]:
    tool = f"{EXPOSED}synthetic-exposed-inputs"
    recorded: dict[str, Any] = {"at_start": _exposed_tools(rig.registry)}
    recorded["run"] = await rig.call(
        tool,
        {
            "needed": "7",
            "session_id": MISSING,
            "continuation_prompt": "Synthetic continuation",
            "unlisted": "synthetic",
        },
    )
    recorded["run_rows"] = rig.rows()
    recorded["missing_input"] = await rig.call(tool, {})
    recorded["no_session"] = await rig.call(tool, {"needed": 7}, session=False)
    recorded["no_project"] = await rig.call(tool, {"needed": 7}, project=None)
    recorded["foreign_project"] = await rig.call(f"{EXPOSED}synthetic-exposed-other", {})

    rig.definitions.toggle_enabled(ids["synthetic-exposed-disable"])
    rig.definitions.toggle_enabled(ids["synthetic-exposed-off"])
    rig.definitions.update(ids["synthetic-exposed-rename"], name="synthetic-exposed-renamed")
    change = "synthetic-exposed-change"
    rig.definitions.update(
        ids[change],
        definition_json={
            "name": change,
            "steps": STEPS,
            "expose_as_tool": True,
            "inputs": {"after": {"type": "integer"}},
        },
    )
    recorded["changed_schema"] = rig.registry.get_schema(f"{EXPOSED}{change}")
    recorded["changed_old_input"] = await rig.call(f"{EXPOSED}{change}", {"before": 7})
    recorded["changed_new_input"] = await rig.call(f"{EXPOSED}{change}", {"after": 7})
    recorded["changed_rows"] = [row for row in rig.rows() if row["pipeline_name"] == change]
    recorded["after_changes"] = _exposed_names(rig.registry)
    recorded["disabled_call"] = await rig.call(f"{EXPOSED}synthetic-exposed-disable", {})
    recorded["renamed_call"] = await rig.call(f"{EXPOSED}synthetic-exposed-rename", {})
    recorded["new_name_call"] = await rig.call(f"{EXPOSED}synthetic-exposed-renamed", {})
    recorded["enabled_call"] = await rig.call(f"{EXPOSED}synthetic-exposed-off", {})
    recorded["next_start"] = _exposed_names(rig.build())
    return recorded


def _arguments(tool: str, target: str) -> dict[str, Any]:
    argument = TOOLS[tool]
    if argument is None:
        return {}
    return {argument: {"value": target} if argument == "data" else target}


async def _refusals(rig: _Rig) -> dict[str, Any]:
    other = rig.stores[OTHER_PROJECT]
    foreign = other.create_execution("synthetic-foreign")
    other.update_execution_status(foreign.id, ExecutionStatus.RUNNING)
    held = other.create_execution("synthetic-foreign-held")
    step = other.create_step_execution(held.id, "gate")
    token = "synthetic-foreign-token"
    other.update_step_execution(step.id, StepStatus.WAITING_APPROVAL, approval_token=token)
    other.update_execution_status(held.id, ExecutionStatus.WAITING_APPROVAL, resume_token=token)
    before = rig.rows()
    recorded: dict[str, Any] = {}
    for tool, argument in TOOLS.items():
        missing = _arguments(tool, MISSING)
        recorded[tool] = {
            "no_session": await rig.call(tool, missing, session=False),
            "no_project": await rig.call(tool, missing, project=None),
            "neither": await rig.call(tool, missing, session=False, project=None),
            "missing": await rig.call(tool, missing),
            "malformed": await rig.call(tool, _arguments(tool, "synthetic-malformed")),
            "foreign": await rig.call(
                tool, _arguments(tool, token if argument == "token" else foreign.id)
            ),
            "unknown_argument": await rig.call(tool, {**missing, "synthetic_unknown": 1}),
        }
    assert rig.rows() == before
    assert other.get_steps_for_execution(held.id)[0].status is StepStatus.WAITING_APPROVAL
    recorded["unknown_session"] = await rig.call(
        "get_step_status", {"session_id": "synthetic-unknown-session"}
    )
    return recorded


async def _queries(rig: _Rig) -> dict[str, Any]:
    store = rig.stores[PROJECT]
    reviewed = ""
    for index, status in enumerate(
        (ExecutionStatus.COMPLETED, ExecutionStatus.FAILED, ExecutionStatus.RUNNING)
    ):
        execution = store.create_execution(
            f"synthetic-query-{index}", inputs_json='{"count": 7}', session_id=rig.session
        )
        step = store.create_step_execution(execution.id, "query-step")
        failed = status is ExecutionStatus.FAILED
        store.update_step_execution(
            step.id,
            StepStatus.FAILED if failed else StepStatus.COMPLETED,
            output_json='{"stdout": "synthetic-needle"}',
            error="synthetic-haystack" if failed else None,
        )
        store.update_execution_status(execution.id, status, outputs_json='{"result": [1, null]}')
        if index == 0:
            store.store_review(execution.id, '{"verdict": "synthetic"}')
            reviewed = execution.id
    lists: dict[str, dict[str, Any]] = {
        "default": {},
        "full_with_steps": {"brief": False, "include_steps": True},
        "status": {"status": "failed"},
        "name": {"pipeline_name": "synthetic-query-1", "status": "running"},
        "session": {"session_id": rig.session, "limit": 1, "offset": 1},
        "parent": {"parent_execution_id": MISSING},
        "text_numbers": {"limit": "2", "offset": "1", "brief": "false"},
        "invalid_status": {"status": "synthetic"},
        "blank_status": {"status": ""},
        "zero_limit": {"limit": 0},
        "negative_offset": {"offset": -1},
        "malformed_session": {"session_id": "synthetic-malformed"},
    }
    searches: dict[str, dict[str, Any]] = {
        "name": {"query": "  synthetic-query  "},
        "wildcard": {"query": "%"},
        "error": {"query": "haystack", "include_steps": True},
        "error_off": {"query": "haystack", "search_errors": False},
        "output": {"query": "needle", "search_outputs": True},
        "output_off": {"query": "needle"},
        "status": {"query": "synthetic", "status": "completed", "limit": 1},
        "blank": {"query": "   "},
        "invalid_status": {"query": "synthetic", "status": "synthetic"},
        "zero_limit": {"query": "synthetic", "limit": 0},
        "negative_offset": {"query": "synthetic", "offset": -1},
    }
    return {
        "status": await rig.call("get_pipeline_status", {"execution_id": reviewed}),
        "list": {
            name: await rig.call("list_pipeline_executions", arguments)
            for name, arguments in lists.items()
        },
        "search": {
            name: await rig.call("search_pipeline_executions", arguments)
            for name, arguments in searches.items()
        },
    }


async def _history(rig: _Rig) -> dict[str, Any]:
    name = "synthetic-history"
    tool = "clear_pipeline_execution_history"
    store = rig.stores[PROJECT]
    root = store.create_execution(name)
    child = store.create_execution("synthetic-history-child", parent_execution_id=root.id)
    store.update_execution_status(root.id, ExecutionStatus.COMPLETED)
    store.update_execution_status(child.id, ExecutionStatus.RUNNING)
    for project, kept_name in ((OTHER_PROJECT, name), (PROJECT, "synthetic-history-kept")):
        kept = rig.stores[project].create_execution(kept_name)
        rig.stores[project].update_execution_status(kept.id, ExecutionStatus.COMPLETED)

    def remaining() -> list[tuple[str, str]]:
        return sorted(
            (str(row["project_id"]), row["pipeline_name"])
            for row in rig.rows()
            if row["pipeline_name"].startswith(name)
        )

    recorded: dict[str, Any] = {
        "blocked_preview": await rig.call(tool, {"pipeline_name": name}),
        "blocked": await rig.call(tool, {"pipeline_name": name, "confirm": True}),
        "after_blocked": remaining(),
    }
    store.update_execution_status(child.id, ExecutionStatus.COMPLETED)
    recorded["cleared"] = await rig.call(tool, {"pipeline_name": name, "confirm": True})
    recorded["after_cleared"] = remaining()
    recorded["nothing_left"] = await rig.call(tool, {"pipeline_name": name, "confirm": True})
    return recorded


async def _coercion(rig: _Rig) -> list[dict[str, str]]:
    """Record Python's type and text of each value: JSON has no infinity and no NaN."""
    reply = await rig.call("pipeline_eval", {"data": {text: text for text in COERCED}})
    return [
        {"input": text, "type": type(reply[text]).__name__, "value": repr(reply[text])}
        for text in COERCED
    ]


def _outcome(reply: Any) -> dict[str, Any]:
    """The part of a route's reply that tells a refusal, a tool's own answer and a run apart."""
    if isinstance(reply, CallToolResult):
        text = "".join(part.text for part in reply.content if isinstance(part, TextContent))
        return {"is_error": reply.is_error, "error": text.split("\nCorrect schema:")[0]}
    if not isinstance(reply, dict):
        return {"reply": type(reply).__name__}
    known = ("success", "error", "error_code", "detail", "message")
    fields = {key: reply[key] for key in known if key in reply}
    nested = reply.get("result")
    if isinstance(nested, dict) and "error" in nested:
        fields["result_error"] = nested["error"]
    result = nested if isinstance(nested, dict) else reply
    return fields | {key: result[key] for key in ("status", "limit", "offset") if key in result}


class _WebSocketRoute(HandlerMixin):
    def __init__(self, internal: InternalRegistryManager) -> None:
        self.mcp_manager = cast(Any, None)
        self.internal_manager = internal
        self.project_id: str | None = PROJECT


async def _routes(rig: _Rig) -> dict[str, Any]:
    """Send the same calls through each of Python's routes to an internal tool."""
    internal = InternalRegistryManager()
    internal.add_registry(rig.registry)
    server_name = rig.registry.name
    handler = GobbyDaemonTools(
        mcp_manager=MCPClientManager(server_configs=[], project_id=PROJECT),
        daemon_port=0,
        websocket_port=0,
        start_time=0.0,
        internal_manager=internal,
        db=None,
        session_manager=rig.sessions,
    )
    server = create_http_server(
        database=rig.db, session_manager=rig.sessions, project_id=PROJECT, mcp_manager=None
    )
    server._internal_manager = internal
    server._tools_handler = handler
    # The lifespan, which this in-process transport does not run, sets it.
    server.app.state.server = server
    headers = {"X-Gobby-Session-Id": rig.session, "X-Gobby-Project-Id": PROJECT}
    client = httpx.AsyncClient(
        transport=httpx.ASGITransport(app=server.app), base_url="http://localhost", headers=headers
    )

    async def settle(reply: Any) -> None:
        inner = reply.get("result", reply) if isinstance(reply, dict) else {}
        execution = inner.get("execution_id") if isinstance(inner, dict) else None
        task = _background_tasks_by_execution.get(execution) if execution else None
        if task is not None:
            await asyncio.gather(task, return_exceptions=True)

    async def mcp(tool: str, arguments: dict[str, Any]) -> dict[str, Any]:
        with operator_caller():
            reply = await handler.call_tool(server_name, tool, arguments, rig.session)
        await settle(reply)
        return _outcome(reply)

    async def rest(path: str, body: dict[str, Any]) -> dict[str, Any]:
        response = await client.post(path, json=body)
        reply = response.json()
        await settle(reply)
        return {"http_status": response.status_code, **_outcome(reply)}

    async def websocket(tool: str, arguments: dict[str, Any]) -> dict[str, Any]:
        sent = AsyncMock()
        message = {"request_id": "synthetic", "mcp": server_name, "tool": tool, "args": arguments}
        token = set_project_context({"id": PROJECT})
        try:
            with session_context_for_test(rig.session):
                await _WebSocketRoute(internal)._handle_tool_call(sent, message)
        finally:
            reset_project_context(token)
        reply = json.loads(sent.send.await_args.args[0])
        await settle(reply)
        return _outcome(reply)

    recorded: dict[str, Any] = {}
    async with client:
        for case, (tool, arguments) in ROUTE_CALLS.items():
            named = {"server_name": server_name, "tool_name": tool, "arguments": arguments}
            path = f"/api/mcp/{server_name}/tools/{quote(tool, safe='')}"
            recorded[case] = {
                "tool": tool,
                "arguments": arguments,
                "mcp": await mcp(tool, deepcopy(arguments)),
                "rest_call": await rest("/api/mcp/tools/call", named),
                "rest_path": await rest(path, arguments),
                "websocket": await websocket(tool, deepcopy(arguments)),
            }
    return recorded


async def _sessions(rig: _Rig) -> dict[str, Any]:
    """Record the child session under which each kind of tool files its run."""
    recorded: dict[str, Any] = {}
    for tool, arguments in (
        ("run_pipeline", {"name": "synthetic-not-exposed"}),
        ("pipeline:synthetic-exposed-plain", {}),
    ):
        execution = (await rig.call(tool, arguments))["execution_id"]
        row = rig.db.fetchone(
            "SELECT e.project_id AS run_project, s.project_id, s.parent_session_id, s.source, "
            "s.external_id FROM pipeline_executions e JOIN sessions s ON s.id = e.session_id "
            "WHERE e.id = %s",
            (execution,),
        )
        assert row is not None
        recorded[tool] = {
            "source": row["source"],
            "external_id": row["external_id"].replace(execution, "<execution>"),
            "parent_is_caller": str(row["parent_session_id"]) == rig.session,
            "run_in_callers_project": str(row["run_project"]) == PROJECT,
            "session_in_callers_project": str(row["project_id"]) == PROJECT,
        }
    return recorded


def _normalized(observed: dict[str, Any]) -> str:
    payload = json.dumps(jsonable_encoder(observed), indent=2, sort_keys=True)
    fixed = {PROJECT, OTHER_PROJECT, MACHINE, MISSING}
    found = [value for value in dict.fromkeys(UUID_TEXT.findall(payload)) if value not in fixed]
    aliases = {value: f"<id-{index}>" for index, value in enumerate(found, 1)}
    payload = UUID_TEXT.sub(lambda match: aliases.get(match[0], match[0]), payload)
    for value, alias in aliases.items():
        payload = payload.replace(value[:8], alias)
    return TIMESTAMP.sub("<timestamp>", payload) + "\n"


@pytest.mark.integration
@pytest.mark.asyncio
async def test_python_pipeline_execution_tools(
    temp_db: HubDatabase, monkeypatch: pytest.MonkeyPatch
) -> None:
    for project, name in ((PROJECT, "Synthetic tools"), (OTHER_PROJECT, "Synthetic other")):
        temp_db.execute(
            "INSERT INTO projects (id, name, created_at, updated_at) VALUES (%s, %s, now(), now())",
            (project, name),
        )
    temp_db.execute(
        "INSERT INTO machines (id, hostname, owner_user_id) VALUES (%s, %s, %s)",
        (MACHINE, "synthetic-tools-machine", TEST_USER_ID),
    )
    monkeypatch.setattr("gobby.utils.machine_id._cached_machine_id", MACHINE)
    rig = _Rig(temp_db, monkeypatch)
    ids = _seed_definitions(rig)
    rig.registry = rig.build()
    observed = {
        "version": 1,
        "python_sha": PYTHON_SHA,
        "tools": _schemas(rig.registry),
        "exposed": await _exposed(rig, ids),
        "refusals": await _refusals(rig),
        "queries": await _queries(rig),
        "history": await _history(rig),
        "coercion": await _coercion(rig),
        "routes": await _routes(rig),
        "sessions": await _sessions(rig),
    }
    payload = _normalized(observed)
    override = os.environ.get("GOBBY_PIPELINE_TOOLS_CORPUS")
    path = Path(override) if override else FIXTURE
    if os.environ.get("GOBBY_CORPUS_RECORD") == "1":
        if override is None or not path.is_absolute():
            pytest.fail("Recording requires an absolute GOBBY_PIPELINE_TOOLS_CORPUS scratch path")
        with path.open("x", encoding="utf-8") as fixture:
            fixture.write(payload)
    else:
        assert json.loads(payload) == json.loads(path.read_text(encoding="utf-8"))
