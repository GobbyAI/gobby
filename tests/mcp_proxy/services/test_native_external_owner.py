"""Workers use one external MCP owner for discovery and dispatch."""

from __future__ import annotations

import asyncio
import json
from datetime import UTC, datetime
from types import SimpleNamespace
from typing import TYPE_CHECKING, cast
from unittest.mock import AsyncMock, MagicMock

import httpx
import pytest
from mcp.types import CallToolResult, TextContent

from gobby.config.bootstrap import BootstrapConfig
from gobby.hooks.events import HookEvent, HookEventType, SessionSource
from gobby.mcp_proxy import native_external
from gobby.mcp_proxy.models import MCPServerConfig
from gobby.mcp_proxy.services.tool_proxy import ToolProxyService
from gobby.scheduler.executor import CronExecutor
from gobby.servers.websocket.chat._lifecycle import ChatLifecycleMixin
from gobby.storage.cron import CronJobStorage
from gobby.storage.pipelines import LocalPipelineExecutionManager
from gobby.storage.projects import GLOBAL_PROJECT_ID
from gobby.storage.sessions import SessionManager
from gobby.workflows.definitions import MCPStepConfig, PipelineDefinition, PipelineStep
from gobby.workflows.pipeline.handlers import execute_mcp_step
from gobby.workflows.pipeline_executor import PipelineExecutor

if TYPE_CHECKING:
    from gobby.storage.hub.protocol import HubDatabase


@pytest.fixture
def worker_requests(monkeypatch: pytest.MonkeyPatch) -> list[httpx.Request]:
    monkeypatch.setenv("GOBBY_NATIVE_EXTERNAL_MCP", "1")
    monkeypatch.setattr(native_external, "front_door_secret", lambda: "pair-fixture")
    monkeypatch.setattr(native_external, "supervisor_write_token", lambda: "worker-fixture")
    monkeypatch.setattr(native_external, "supervisor_fd", lambda: 3)

    requests: list[httpx.Request] = []

    def respond(request: httpx.Request) -> httpx.Response:
        requests.append(request)
        return httpx.Response(200, json={"success": True, "tool": SCHEMA})

    client = httpx.AsyncClient

    def make_client(*, trust_env: bool, timeout: float) -> httpx.AsyncClient:
        return client(transport=httpx.MockTransport(respond), trust_env=trust_env, timeout=timeout)

    monkeypatch.setattr(httpx, "AsyncClient", make_client)
    return requests


@pytest.mark.parametrize(
    ("address", "host"), [("127.0.0.2:60887", "127.0.0.2"), ("[::1]:60887", "::1")]
)
async def test_worker_owner_uses_bound_loopback(
    monkeypatch: pytest.MonkeyPatch,
    worker_requests: list[httpx.Request],
    address: str,
    host: str,
) -> None:
    monkeypatch.setenv("GOBBY_NATIVE_EXTERNAL_MCP_ADDR", address)
    owner = native_external.NativeExternalOwner.for_worker(BootstrapConfig(daemon_port=60887))
    assert owner is not None
    schema = await owner.get_tool_schema(
        server_id=SERVER_ID,
        server_name=SERVER,
        tool_name=TOOL,
        session_id=SESSION_ID,
        project_id=GLOBAL_PROJECT_ID,
    )
    assert schema["tool"] == SCHEMA
    assert len(worker_requests) == 1
    request = worker_requests[0]
    assert request.url.host == host
    assert request.url.port == 60887
    assert request.url.path == native_external.PATH
    assert request.headers["x-gobby-front-door"] == "pair-fixture"
    assert request.headers["x-gobby-backend-token"] == "worker-fixture"


@pytest.mark.parametrize("address", ["", "192.0.2.10:60887", "127.0.0.1:60888", "[::1%lo0]:60887"])
async def test_worker_owner_refuses_invalid_supervised_address(
    monkeypatch: pytest.MonkeyPatch, worker_requests: list[httpx.Request], address: str
) -> None:
    monkeypatch.setenv("GOBBY_NATIVE_EXTERNAL_MCP_ADDR", address)
    owner = native_external.NativeExternalOwner.for_worker(BootstrapConfig(daemon_port=60887))
    assert owner is not None
    with pytest.raises(native_external.NativeExternalUnavailable):
        await owner.get_tool_schema(
            server_id=SERVER_ID,
            server_name=SERVER,
            tool_name=TOOL,
            session_id=SESSION_ID,
            project_id=GLOBAL_PROJECT_ID,
        )
    assert worker_requests == []


SERVER = "synthetic-external"
SERVER_ID = "a1347a27-fe02-458f-8256-c9ece842b3e2"
SESSION_ID = "18687587-a02e-46d9-92db-fe1882733a65"
TOOL = "mark"
SCHEMA = {
    "name": TOOL,
    "inputSchema": {
        "type": "object",
        "properties": {"tag": {"type": "string"}},
        "required": ["tag"],
    },
}


def tagged_result(tag: str) -> CallToolResult:
    return CallToolResult(content=[TextContent(type="text", text=tag)])


@pytest.fixture
def legacy_manager() -> MagicMock:
    config = MCPServerConfig(
        id=SERVER_ID, name=SERVER, project_id=GLOBAL_PROJECT_ID, url="https://example.test/mcp"
    )
    manager = MagicMock()
    manager.project_id = GLOBAL_PROJECT_ID
    manager.server_configs = [config]
    manager._configs = {SERVER_ID: config}
    manager.get_server_config.return_value = config
    manager.get_tool_info = AsyncMock(return_value=SCHEMA)
    manager.call_tool = AsyncMock(return_value=tagged_result("legacy"))
    manager.session_manager = MagicMock(spec=SessionManager)
    manager.session_manager.db = None
    manager.session_manager.resolve_session_reference.return_value = SESSION_ID
    manager.session_manager.get.return_value = SimpleNamespace(
        id=SESSION_ID, external_id="synthetic-session", project_id=GLOBAL_PROJECT_ID
    )
    return manager


@pytest.fixture
def proxy(legacy_manager: MagicMock) -> ToolProxyService:
    return ToolProxyService(legacy_manager)


@pytest.fixture
def native_owner(proxy: ToolProxyService, monkeypatch: pytest.MonkeyPatch) -> MagicMock:
    owner = MagicMock()
    owner.get_tool_schema = AsyncMock(return_value={"success": True, "tool": SCHEMA})
    owner.call_tool = AsyncMock(return_value=tagged_result("native"))
    # The baseline ignores the installed owner. Observe which path actually runs.
    monkeypatch.setattr(proxy, "_native_external_owner", owner, raising=False)
    return owner


@pytest.fixture
def step() -> PipelineStep:
    return PipelineStep(
        id="mark_external",
        mcp=MCPStepConfig(server=SERVER, tool=TOOL, arguments={"tag": "request"}),
    )


def assert_native_call(owner: MagicMock, legacy: MagicMock, session_id: str) -> None:
    legacy.get_tool_info.assert_not_awaited()
    legacy.call_tool.assert_not_awaited()
    owner.get_tool_schema.assert_awaited()
    owner.call_tool.assert_awaited_once()
    assert owner.call_tool.await_args.kwargs["server_id"] == SERVER_ID
    assert owner.call_tool.await_args.kwargs["session_id"] == session_id
    assert owner.call_tool.await_args.kwargs["project_id"] == GLOBAL_PROJECT_ID
    assert owner.call_tool.await_args.kwargs["tool_name"] == TOOL
    assert owner.call_tool.await_args.kwargs["arguments"] == {"tag": "request"}
    assert all(
        entry.kwargs["session_id"] == session_id for entry in owner.get_tool_schema.await_args_list
    )


@pytest.mark.asyncio
async def test_web_chat_lifecycle_external_effect_uses_native_owner(
    proxy: ToolProxyService, legacy_manager: MagicMock, native_owner: MagicMock
) -> None:
    host = cast("ChatLifecycleMixin", SimpleNamespace(tool_proxy_getter=lambda: proxy))
    event = HookEvent(
        event_type=HookEventType.BEFORE_TOOL,
        session_id="synthetic-session",
        source=SessionSource.CLAUDE,
        timestamp=datetime.now(UTC),
        data={},
        project_id=GLOBAL_PROJECT_ID,
        metadata={"_platform_session_id": SESSION_ID},
    )
    results = await ChatLifecycleMixin._dispatch_mcp_calls(
        host,
        [{"server": SERVER, "tool": TOOL, "arguments": {"tag": "request"}, "inject_result": True}],
        event,
    )
    assert len(results) == 1
    assert results[0]["success"] is True
    assert results[0]["result"] == tagged_result("native")
    assert_native_call(native_owner, legacy_manager, SESSION_ID)


@pytest.mark.asyncio
async def test_pipeline_external_step_prefetch_and_dispatch_use_native_owner(
    proxy: ToolProxyService,
    legacy_manager: MagicMock,
    native_owner: MagicMock,
    step: PipelineStep,
) -> None:
    result = await execute_mcp_step(
        step,
        {"project_id": GLOBAL_PROJECT_ID, "session_id": SESSION_ID},
        lambda: proxy,
        legacy_manager.session_manager,
    )
    assert result == {"result": "native"}
    assert_native_call(native_owner, legacy_manager, SESSION_ID)


@pytest.mark.asyncio
@pytest.mark.integration
async def test_cron_pipeline_uses_native_owner_under_its_own_session(
    temp_db: HubDatabase,
    proxy: ToolProxyService,
    legacy_manager: MagicMock,
    native_owner: MagicMock,
    step: PipelineStep,
) -> None:
    sessions = SessionManager(temp_db)
    legacy_manager.session_manager = sessions
    pipeline = PipelineDefinition(name="synthetic-external-cron", steps=[step])
    loader = MagicMock()
    loader.load_pipeline = AsyncMock(return_value=pipeline)
    executions = LocalPipelineExecutionManager(temp_db, project_id=GLOBAL_PROJECT_ID)
    pipeline_executor = PipelineExecutor(
        db=temp_db,
        execution_manager=executions,
        llm_service=AsyncMock(),
        loader=loader,
        session_manager=sessions,
        tool_proxy_getter=lambda: proxy,
    )
    storage = CronJobStorage(temp_db)
    cron = CronExecutor(storage=storage, pipeline_executor=pipeline_executor)
    job = storage.create_job(
        project_id=GLOBAL_PROJECT_ID,
        name=pipeline.name,
        schedule_type="cron",
        action_type="pipeline",
        action_config={"pipeline_name": pipeline.name},
        cron_expr="0 * * * *",
    )
    run = storage.create_run(job.id)
    assert run is not None

    dispatched = await cron.execute(job, run)
    await asyncio.gather(*cron._background_tasks)

    assert dispatched.status == "dispatched"
    assert dispatched.pipeline_execution_id is not None
    execution = executions.get_execution(dispatched.pipeline_execution_id)
    assert execution is not None
    assert execution.session_id is not None
    completed = storage.get_run(run.id)
    assert completed is not None
    assert completed.status == "completed"
    steps = executions.get_steps_for_execution(execution.id)
    assert len(steps) == 1
    assert json.loads(steps[0].output_json or "null") == {"result": "native"}
    assert_native_call(native_owner, legacy_manager, execution.session_id)


@pytest.mark.asyncio
async def test_native_external_owner_failure_never_falls_back(
    proxy: ToolProxyService, legacy_manager: MagicMock, native_owner: MagicMock
) -> None:
    native_owner.get_tool_schema.side_effect = ConnectionError("native owner unavailable")
    native_owner.call_tool.side_effect = ConnectionError("native owner unavailable")

    result = await proxy.call_tool(SERVER, TOOL, {"tag": "request"}, SESSION_ID)

    assert isinstance(result, dict)
    assert result["success"] is False
    assert "native owner unavailable" in result["error"]
    legacy_manager.get_tool_info.assert_not_awaited()
    legacy_manager.call_tool.assert_not_awaited()


@pytest.mark.asyncio
async def test_dormant_worker_still_uses_legacy_external_owner(
    proxy: ToolProxyService, legacy_manager: MagicMock
) -> None:
    result = await proxy.call_tool(SERVER, TOOL, {"tag": "request"}, SESSION_ID)

    assert result == tagged_result("legacy")
    legacy_manager.get_tool_info.assert_awaited_once()
    legacy_manager.call_tool.assert_awaited_once()


@pytest.mark.asyncio
async def test_internal_tool_stays_on_worker_with_native_external_owner(
    proxy: ToolProxyService,
    legacy_manager: MagicMock,
    native_owner: MagicMock,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    registry = MagicMock()
    registry.get_schema.return_value = SCHEMA
    registry.call = AsyncMock(return_value={"marker": "internal"})
    manager = MagicMock()
    manager.is_internal.return_value = True
    manager.get_registry.return_value = registry
    monkeypatch.setattr(proxy, "_internal_manager", manager)

    result = await proxy.call_tool("synthetic-internal", TOOL, {"tag": "request"})

    assert result == {"marker": "internal"}
    registry.call.assert_awaited_once()
    assert registry.call.await_args.args == (TOOL, {"tag": "request"})
    assert registry.get_schema.call_args.args == (TOOL,)
    native_owner.get_tool_schema.assert_not_awaited()
    native_owner.call_tool.assert_not_awaited()
    legacy_manager.get_tool_info.assert_not_awaited()
    legacy_manager.call_tool.assert_not_awaited()
