"""Agent MCP calls enforce rules while operator calls retain their own boundary."""

from __future__ import annotations

import json
from collections.abc import Collection, Iterator, Mapping
from dataclasses import dataclass
from datetime import UTC, datetime
from pathlib import Path
from types import SimpleNamespace
from typing import Any, cast
from unittest.mock import MagicMock, patch

import pytest
from fastapi.testclient import TestClient

from gobby.config.values import ConfigValuesService
from gobby.hooks.events import HookEvent, HookEventType, SessionSource
from gobby.hooks.hook_manager import HookManager
from gobby.mcp_proxy.manager import MCPClientManager
from gobby.mcp_proxy.server import GobbyDaemonTools
from gobby.mcp_proxy.services.tool_proxy import ToolProxyService
from gobby.mcp_proxy.tools.config import create_config_registry
from gobby.mcp_proxy.tools.internal import InternalRegistryManager, InternalToolRegistry
from gobby.mcp_proxy.wait_tools import (
    MCP_WRAPPER_PROTOCOL_VERSION,
    MCP_WRAPPER_PROTOCOL_VERSION_HEADER,
)
from gobby.servers.auth_service import AuthService
from gobby.servers.http import HTTPServer
from gobby.storage.agents import LocalAgentRunManager
from gobby.storage.definitions.rules import RuleDefinitionManager
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.sessions import SessionManager
from gobby.utils.local_token import issue_agent_api_token
from gobby.utils.project_context import get_project_context
from gobby.utils.session_context import get_current_session_id
from gobby.workflows.engine.core import RuleEngine
from gobby.workflows.evaluation_runtime import WorkflowEvaluationRuntime
from gobby.workflows.hooks import WorkflowHookHandler
from gobby.workflows.pipeline.handlers import execute_mcp_step
from gobby.workflows.pipeline_models import MCPStepConfig, PipelineStep
from gobby.workflows.state_manager import SessionVariableManager
from tests.fixtures.isolated_checkout import install_isolated_checkout_project
from tests.servers.conftest import create_http_server

pytestmark = pytest.mark.integration
BRIDGE_HEADERS = {MCP_WRAPPER_PROTOCOL_VERSION_HEADER: MCP_WRAPPER_PROTOCOL_VERSION}
SERVER = "gobby-boundary"


@dataclass
class EchoTarget:
    calls: list[dict[str, Any]]
    failing: bool = False

    def echo(self, value: str, session_id: str) -> dict[str, Any]:
        self.calls.append(
            {
                "value": value,
                "session_id": session_id,
                "context": get_current_session_id(),
                "project": get_project_context(),
            }
        )
        if self.failing:
            return {"success": False, "error": "target failed"}
        return {"value": value, "session_id": session_id}


@dataclass
class Boundary:
    client: TestClient
    http_server: HTTPServer
    agent: bool
    proxy: ToolProxyService
    variables: SessionVariableManager
    hooks: WorkflowHookHandler
    headers: dict[str, str]
    session_id: str
    project_id: str
    target: EchoTarget
    message_calls: list[str]
    config_patches: list[tuple[int, dict[str, object], list[str]]]
    metrics: MagicMock

    def call(self, route: str, arguments: Any, *, bridge: bool = False) -> dict[str, Any]:
        body = (
            {"server_name": SERVER, "tool_name": "echo", "arguments": arguments}
            if route == "/api/mcp/tools/call"
            else arguments
        )
        response = self.client.post(
            route, json=body, headers=self.headers | (BRIDGE_HEADERS if bridge else {})
        )
        assert response.status_code == 200, response.text
        result = response.json()
        assert isinstance(result, dict)
        return result


@pytest.fixture(params=["operator", "agent"])
def boundary(
    request: pytest.FixtureRequest,
    temp_db: HubDatabase,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> Iterator[Boundary]:
    machine_id = "21000000-0000-4000-8000-000000000001"
    monkeypatch.setattr("gobby.utils.machine_id._cached_machine_id", machine_id)
    checkout = install_isolated_checkout_project(
        temp_db, tmp_path / "checkout", machine_id=machine_id
    )
    project_id = checkout.project.id
    sessions = SessionManager(temp_db)
    session = sessions.register(
        external_id="programmatic-boundary",
        machine_id=machine_id,
        source="codex",
        project_id=project_id,
        agent_depth=1,
    )
    run = LocalAgentRunManager(temp_db).create(
        parent_session_id=session.id,
        child_session_id=session.id,
        provider="codex",
        prompt="isolated boundary test",
    )
    sessions.update_terminal_pickup_metadata(session.id, agent_run_id=run.id)
    variables = SessionVariableManager(temp_db)
    rules = RuleDefinitionManager(temp_db)
    # The unmarked session resolves the default agent, which selects rules by tag:default.
    rules.create(
        name="boundary-schema-gate",
        tags=["default"],
        definition_json={
            "event": "before_tool",
            "when": (
                "event.metadata.get('_cli_internal_request') is not True and "
                "tool_input.get('server_name') == 'gobby-boundary' and "
                "'gobby-boundary:echo' not in variables.get('unlocked_tools', [])"
            ),
            "effects": [{"type": "block", "reason": "Fetch the echo schema first"}],
        },
        priority=1,
    )
    rules.create(
        name="boundary-message-gate",
        tags=["default"],
        definition_json={
            "event": "before_tool",
            "when": "tool_input.get('server_name') == 'gobby-agents' and tool_input.get('tool_name') == 'send_message'",
            "effects": [{"type": "block", "reason": "Messaging blocked by workflow"}],
        },
        priority=1,
    )
    for event in ("before_tool", "after_tool"):
        rules.create(
            name=f"boundary-{event}",
            tags=["default"],
            definition_json={
                "event": event,
                "effects": [{"type": "set_variable", "variable": f"saw_{event}", "value": True}],
            },
        )
    hooks = WorkflowHookHandler(
        rule_engine=RuleEngine(temp_db),
        enabled=True,
        evaluation_runtime=WorkflowEvaluationRuntime(),
    )
    hook_manager = cast(
        HookManager,
        SimpleNamespace(_database=temp_db, _session_manager=sessions, _workflow_handler=hooks),
    )
    target = EchoTarget([])
    registry = InternalToolRegistry(SERVER)
    registry.register(
        "echo",
        "Echo a value with caller attribution",
        {
            "type": "object",
            "properties": {"value": {"type": "string"}, "session_id": {"type": "string"}},
            "required": ["value", "session_id"],
        },
        target.echo,
    )
    internal = InternalRegistryManager()
    internal.add_registry(registry)
    message_calls: list[str] = []

    def send_message(content: str) -> dict[str, Any]:
        message_calls.append(content)
        return {"success": True}

    messages = InternalToolRegistry("gobby-agents")
    messages.register(
        "send_message",
        "Record an isolated message",
        {"type": "object", "properties": {"content": {"type": "string"}}, "required": ["content"]},
        send_message,
    )
    internal.add_registry(messages)
    config_patches: list[tuple[int, dict[str, object], list[str]]] = []

    async def record_config_patch(
        *, expected_revision: int, values: Mapping[str, object], unset: Collection[str]
    ) -> dict[str, object]:
        config_patches.append((expected_revision, dict(values), list(unset)))
        return {"committed": True, "revision": expected_revision + 1}

    config_service = cast(ConfigValuesService, SimpleNamespace(patch=record_config_patch))
    internal.add_registry(create_config_registry(lambda: config_service))
    metrics = MagicMock()
    manager = MagicMock(spec=MCPClientManager)
    manager.session_manager = sessions
    manager.project_id = project_id
    manager.metrics_manager = metrics
    proxy = ToolProxyService(
        manager, internal_manager=internal, hook_manager_resolver=lambda: hook_manager
    )
    server = create_http_server(
        database=temp_db,
        session_manager=sessions,
        project_id=project_id,
        authenticated_requests=False,
    )
    server.app.state.server = server
    server._internal_manager = internal
    server._tools_handler = cast(GobbyDaemonTools, SimpleNamespace(tool_proxy=proxy))
    server.auth_service = AuthService(
        lambda: temp_db,
        bootstrap_file=_managed_bootstrap(tmp_path / "bootstrap.yaml", "boundary-operator-token"),
        break_glass_file=tmp_path / "missing-break-glass",
    )
    server.auth_service.bind_runtime(
        grant_service=None,
        local_machine_id=None,
        clock=None,
        front_door_secret="boundary-front-door",
    )
    token = "boundary-operator-token"
    if request.param == "agent":
        token = issue_agent_api_token(
            cast(bytes, server.auth_service.managed_signing_key()),
            agent_run_id=run.id,
            session_id=session.id,
            project_id=project_id,
        )
    headers = {
        "Authorization": f"Bearer {token}",
        "X-Gobby-Project-Id": project_id,
    }
    if request.param == "agent":
        # Only a managed agent names its own session and run. The operator's terminal
        # presents the machine key with no session selector.
        headers |= {"X-Gobby-Session-Id": session.id, "X-Gobby-Agent-Run-Id": run.id}
    if request.param == "operator":
        headers.update(
            {
                "X-Gobby-Front-Door": "boundary-front-door",
                "X-Gobby-User-Id": "boundary-user",
                "X-Gobby-Machine-Id": "boundary-machine",
                "X-Gobby-Key-Id": "boundary-key",
            }
        )
    client = TestClient(server.app)
    try:
        yield Boundary(
            client,
            server,
            request.param == "agent",
            proxy,
            variables,
            hooks,
            headers,
            session.id,
            project_id,
            target,
            message_calls,
            config_patches,
            metrics,
        )
    finally:
        client.close()
        hooks.shutdown()


@pytest.mark.parametrize("boundary", ["operator"], indirect=True)
@pytest.mark.parametrize("route", ["/api/mcp/tools/call", f"/api/mcp/{SERVER}/tools/echo"])
def test_machine_key_naming_a_session_is_refused_before_the_programmatic_path(
    boundary: Boundary, route: str
) -> None:
    # The machine key names no session, even through the front door. The call is refused
    # before rules, attribution or the target, so nothing runs as that session.
    body: Any = {"value": "hello"}
    if route == "/api/mcp/tools/call":
        body = {"server_name": SERVER, "tool_name": "echo", "arguments": body}
    response = boundary.client.post(
        route,
        json=body,
        headers=boundary.headers | {"X-Gobby-Session-Id": boundary.session_id},
    )
    assert response.status_code == 403
    assert response.json()["code"] == "session_requires_bound_credential"
    assert boundary.target.calls == []
    boundary.metrics.record_call.assert_not_called()


@pytest.mark.parametrize("boundary", ["agent"], indirect=True)
@pytest.mark.parametrize("route", ["/api/mcp/tools/call", f"/api/mcp/{SERVER}/tools/echo"])
def test_unmarked_agent_call_obeys_workflow_rules(boundary: Boundary, route: str) -> None:
    listed = boundary.client.get(f"/api/mcp/{SERVER}/tools", headers=boundary.headers)
    assert listed.status_code == 200
    assert SERVER in boundary.variables.get_variables(boundary.session_id)["listed_servers"]

    blocked = boundary.call(route, {"value": "hello"})
    assert blocked["success"] is False
    assert blocked["error_code"] == "TOOL_BLOCKED"
    assert "Fetch the echo schema" in blocked["error"]
    assert boundary.target.calls == []

    schema = boundary.client.post(
        "/api/mcp/tools/schema",
        headers=boundary.headers,
        json={"server_name": SERVER, "tool_name": "echo"},
    )
    assert schema.status_code == 200
    assert schema.json()["inputSchema"]["required"] == ["value", "session_id"]
    with patch.object(
        boundary.proxy,
        "_apply_after_tool_workflow",
        wraps=boundary.proxy._apply_after_tool_workflow,
    ) as after_tool:
        allowed = boundary.call(route, {"value": "hello"})
    assert after_tool.await_count == 1
    assert allowed["success"] is True
    assert allowed["result"] == {"value": "hello", "session_id": boundary.session_id}
    state = boundary.variables.get_variables(boundary.session_id)
    assert state["saw_before_tool"] is True
    assert state["saw_after_tool"] is True


@pytest.mark.parametrize("boundary", ["agent"], indirect=True)
@pytest.mark.parametrize("route", ["/api/mcp/tools/call", f"/api/mcp/{SERVER}/tools/echo"])
def test_cli_internal_agent_call_exempts_only_the_guarded_schema_gate(
    boundary: Boundary, route: str
) -> None:
    boundary.headers["X-Gobby-CLI-Internal"] = "1"
    allowed = boundary.call(route, {"value": "hello"})
    assert allowed["success"] is True
    assert allowed["result"] == {"value": "hello", "session_id": boundary.session_id}
    state = boundary.variables.get_variables(boundary.session_id)
    assert "unlocked_tools" not in state
    assert state["saw_before_tool"] is True
    assert state["saw_after_tool"] is True

    message_route = (
        "/api/mcp/tools/call"
        if route == "/api/mcp/tools/call"
        else "/api/mcp/gobby-agents/tools/send_message"
    )
    body: dict[str, Any] = {"content": "must remain blocked"}
    if message_route == "/api/mcp/tools/call":
        body = {"server_name": "gobby-agents", "tool_name": "send_message", "arguments": body}
    response = boundary.client.post(message_route, json=body, headers=boundary.headers)
    assert response.status_code == 200
    blocked = response.json()
    assert blocked["success"] is False
    assert blocked["error_code"] == "TOOL_BLOCKED"
    assert "Messaging blocked by workflow" in blocked["error"]
    assert boundary.message_calls == []

    del boundary.headers["X-Gobby-CLI-Internal"]
    blocked_direct = boundary.call(route, {"value": "direct"})
    assert blocked_direct["success"] is False
    assert "Fetch the echo schema" in blocked_direct["error"]

    boundary.headers["X-Gobby-CLI-Internal"] = "1"
    blocked_wrapper = boundary.call(route, {"value": "wrapper"}, bridge=True)
    assert blocked_wrapper["success"] is False
    assert "boundary-schema-gate" in blocked_wrapper["error"]


@pytest.mark.parametrize("boundary", ["agent"], indirect=True)
@pytest.mark.parametrize("route", ["/api/mcp/tools/call", f"/api/mcp/{SERVER}/tools/echo"])
def test_unmarked_agent_failure_updates_error_bookkeeping(boundary: Boundary, route: str) -> None:
    schema = boundary.client.post(
        "/api/mcp/tools/schema",
        headers=boundary.headers,
        json={"server_name": SERVER, "tool_name": "echo"},
    )
    assert schema.status_code == 200
    boundary.target.failing = True
    failed = boundary.call(route, {"value": "hello"})
    assert failed["success"] is False
    assert "target failed" in failed["error"]
    state = boundary.variables.get_variables(boundary.session_id)
    assert len(state["open_tool_errors"]) == 1
    assert state["saw_after_tool"] is True


@pytest.mark.parametrize("boundary", ["agent"], indirect=True)
@pytest.mark.parametrize("route", ["/api/mcp/tools/call", f"/api/mcp/{SERVER}/tools/echo"])
def test_unmarked_agent_call_requires_bound_session(boundary: Boundary, route: str) -> None:
    body: dict[str, Any] = {"value": "hello"}
    if route == "/api/mcp/tools/call":
        body = {"server_name": SERVER, "tool_name": "echo", "arguments": body}

    missing = boundary.headers.copy()
    del missing["X-Gobby-Session-Id"]
    response = boundary.client.post(route, json=body, headers=missing)
    assert response.status_code == 401

    mismatched = boundary.headers | {"X-Gobby-Session-Id": "00000000-0000-4000-8000-000000000002"}
    response = boundary.client.post(route, json=body, headers=mismatched)
    assert response.status_code == 401
    assert boundary.target.calls == []


@pytest.mark.parametrize("boundary", ["agent"], indirect=True)
@pytest.mark.parametrize("route", ["/api/mcp/tools/call", f"/api/mcp/{SERVER}/tools/echo"])
def test_marked_agent_call_emits_one_after_tool(boundary: Boundary, route: str) -> None:
    schema = boundary.client.post(
        "/api/mcp/tools/schema",
        headers=boundary.headers | BRIDGE_HEADERS,
        json={"server_name": SERVER, "tool_name": "echo"},
    )
    assert schema.status_code == 200
    with patch.object(
        boundary.proxy,
        "_apply_after_tool_workflow",
        wraps=boundary.proxy._apply_after_tool_workflow,
    ) as after_tool:
        allowed = boundary.call(route, {"value": "hello"}, bridge=True)
    assert allowed["success"] is True
    assert after_tool.await_count == 1


@pytest.mark.parametrize("boundary", ["agent"], indirect=True)
@pytest.mark.parametrize(
    "route", ["/api/mcp/tools/call", "/api/mcp/gobby-agents/tools/send_message"]
)
@pytest.mark.parametrize("bridge", [False, True])
def test_agent_message_rule_blocks_marked_and_unmarked_calls(
    boundary: Boundary, route: str, bridge: bool
) -> None:
    body: dict[str, Any] = {"content": "isolated message"}
    if route == "/api/mcp/tools/call":
        body = {"server_name": "gobby-agents", "tool_name": "send_message", "arguments": body}
    headers = boundary.headers | (BRIDGE_HEADERS if bridge else {})
    response = boundary.client.post(route, json=body, headers=headers)
    assert response.status_code == 200
    result = response.json()
    assert result["success"] is False
    assert result["error_code"] == "TOOL_BLOCKED"
    assert "Messaging blocked by workflow" in result["error"]
    assert boundary.message_calls == []


@pytest.mark.parametrize("boundary", ["operator"], indirect=True)
@pytest.mark.parametrize(
    "route", ["/api/mcp/tools/call", "/api/mcp/gobby-agents/tools/send_message"]
)
def test_operator_message_call_retains_programmatic_path(boundary: Boundary, route: str) -> None:
    body: dict[str, Any] = {"content": "isolated message"}
    if route == "/api/mcp/tools/call":
        body = {"server_name": "gobby-agents", "tool_name": "send_message", "arguments": body}
    response = boundary.client.post(route, json=body, headers=boundary.headers)
    assert response.status_code == 200
    assert response.json()["success"] is True
    assert boundary.message_calls == ["isolated message"]


@pytest.mark.parametrize("boundary", ["agent", "operator"], indirect=True)
@pytest.mark.parametrize(
    "route", ["/api/mcp/tools/call", "/api/mcp/gobby-config/tools/patch_config_values"]
)
def test_config_patch_requires_operator_authority(boundary: Boundary, route: str) -> None:
    if boundary.agent:
        schema = boundary.client.post(
            "/api/mcp/tools/schema",
            json={"server_name": "gobby-config", "tool_name": "patch_config_values"},
            headers=boundary.headers,
        )
        assert schema.status_code == 200
    patch_args = {
        "expected_revision": 4,
        "values": {
            "agent_sandbox": {"enabled": False},
            "rules": {"enforcement_enabled": False},
        },
    }
    body = (
        {"server_name": "gobby-config", "tool_name": "patch_config_values", "arguments": patch_args}
        if route == "/api/mcp/tools/call"
        else patch_args
    )
    response = boundary.client.post(route, json=body, headers=boundary.headers)
    assert response.status_code == 200
    result = response.json()
    if boundary.agent:
        assert result["success"] is False
        assert result["error"]["code"] == "forbidden"
        assert boundary.config_patches == []
    else:
        assert result["success"] is True
        assert boundary.config_patches == [(4, patch_args["values"], [])]


@pytest.mark.parametrize("boundary", ["agent"], indirect=True)
def test_agent_token_cannot_patch_config_through_rest(boundary: Boundary) -> None:
    response = boundary.client.patch(
        "/api/config/values",
        json={"expected_revision": 4, "values": {"agent_sandbox": {"enabled": False}}},
        headers=boundary.headers,
    )
    assert response.status_code == 401
    assert boundary.config_patches == []


def _patch_request(route: str) -> dict[str, Any]:
    patch_args = {"expected_revision": 4, "values": {"agent_sandbox": {"enabled": False}}}
    if route == "/api/mcp/tools/call":
        return {
            "server_name": "gobby-config",
            "tool_name": "patch_config_values",
            "arguments": patch_args,
        }
    return patch_args


@pytest.mark.parametrize("boundary", ["agent"], indirect=True)
@pytest.mark.parametrize(
    "route", ["/api/mcp/tools/call", "/api/mcp/gobby-config/tools/patch_config_values"]
)
def test_patch_rejected_after_admission_refused_without_write(
    boundary: Boundary, route: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    schema = boundary.client.post(
        "/api/mcp/tools/schema",
        json={"server_name": "gobby-config", "tool_name": "patch_config_values"},
        headers=boundary.headers,
    )
    assert schema.status_code == 200
    auth = boundary.http_server.auth_service
    admit = auth.authenticate

    def admit_then_end_run(request: Any) -> Any:
        # The run ends after the middleware admitted the request and before the tool
        # resolves its caller, so the lazily resolved principal reads as rejected.
        decision = admit(request)
        if decision.allowed:
            monkeypatch.setattr(auth, "_agent_run_is_live", lambda _run_id: False)
        return decision

    monkeypatch.setattr(auth, "authenticate", admit_then_end_run)

    response = boundary.client.post(route, json=_patch_request(route), headers=boundary.headers)

    assert response.status_code == 200, response.text
    result = response.json()
    assert result["success"] is False
    assert result["error"]["code"] == "forbidden"
    assert boundary.config_patches == []


@pytest.mark.parametrize("boundary", ["agent"], indirect=True)
@pytest.mark.parametrize(
    "route", ["/api/mcp/tools/call", "/api/mcp/gobby-config/tools/patch_config_values"]
)
def test_patch_bearer_rejected_at_middleware_is_401_without_write(
    boundary: Boundary, route: str
) -> None:
    response = boundary.client.post(
        route,
        json=_patch_request(route),
        headers=boundary.headers | {"Authorization": "Bearer revoked-or-forged"},
    )

    assert response.status_code == 401
    assert boundary.config_patches == []


@pytest.mark.parametrize("boundary", ["agent", "operator"], indirect=True)
@pytest.mark.parametrize(
    "route", ["/api/mcp/tools/call", "/api/mcp/gobby-agents/tools/send_message"]
)
def test_proxy_unavailable_refuses_agent_but_preserves_operator_fallback(
    boundary: Boundary, route: str
) -> None:
    boundary.http_server._tools_handler = cast(GobbyDaemonTools, SimpleNamespace(tool_proxy=None))
    body: dict[str, Any] = {"content": "isolated message"}
    if route == "/api/mcp/tools/call":
        body = {"server_name": "gobby-agents", "tool_name": "send_message", "arguments": body}
    response = boundary.client.post(route, json=body, headers=boundary.headers)
    if boundary.agent:
        assert response.status_code == 503
        assert boundary.message_calls == []
    else:
        assert response.status_code == 200
        assert response.json()["success"] is True
        assert boundary.message_calls == ["isolated message"]


@pytest.mark.parametrize("boundary", ["operator"], indirect=True)
@pytest.mark.parametrize("route", ["/api/mcp/tools/call", f"/api/mcp/{SERVER}/tools/echo"])
def test_machine_key_session_calls_leave_agent_state_untouched(
    boundary: Boundary, route: str
) -> None:
    # A machine-key call that names a session is refused before the target runs. Discovery
    # without a session selector still answers, and the named session's state is unchanged.
    initial = boundary.variables.get_variables(boundary.session_id)
    boundary.target.failing = True
    body: Any = {"value": "hello", "session_id": boundary.session_id}
    if route == "/api/mcp/tools/call":
        body = {"server_name": SERVER, "tool_name": "echo", "arguments": body}
    refused = boundary.client.post(
        route,
        json=body,
        headers=boundary.headers | {"X-Gobby-Session-Id": boundary.session_id},
    )
    assert refused.status_code == 403
    assert refused.json()["code"] == "session_requires_bound_credential"
    assert boundary.target.calls == []
    schema = boundary.client.post(
        "/api/mcp/tools/schema",
        headers=boundary.headers,
        json={"server_name": SERVER, "tool_name": "echo"},
    )
    assert schema.status_code == 200
    listed = boundary.client.get(f"/api/mcp/{SERVER}/tools", headers=boundary.headers)
    assert listed.status_code == 200
    assert boundary.variables.get_variables(boundary.session_id) == initial


@pytest.mark.parametrize("route", ["/api/mcp/tools/call", f"/api/mcp/{SERVER}/tools/echo"])
def test_programmatic_calls_still_reject_bad_auth_and_identity(
    boundary: Boundary, route: str
) -> None:
    body: dict[str, Any] = {"value": "hello"}
    if route == "/api/mcp/tools/call":
        body = {"server_name": SERVER, "tool_name": "echo", "arguments": body}
    invalid_headers = boundary.headers | {"Authorization": "Bearer invalid"}
    invalid_headers.pop("X-Gobby-Front-Door", None)
    invalid_auth = boundary.client.post(route, json=body, headers=invalid_headers)
    assert invalid_auth.status_code == 401
    invalid_run = boundary.client.post(
        route, json=body, headers=boundary.headers | {"X-Gobby-Agent-Run-Id": "invalid"}
    )
    assert invalid_run.status_code in {401, 403}
    assert boundary.target.calls == []


@pytest.mark.asyncio
async def test_shell_rule_can_deny_agent_cli_access(boundary: Boundary) -> None:
    RuleDefinitionManager(boundary.variables.db).create(
        name="deny-gobby-cli",
        tags=["default"],
        definition_json={
            "event": "before_tool",
            "when": "event.data.get('tool_name') == 'Bash' and 'gobby mcp-proxy' in tool_input.get('command', '')",
            "effects": [{"type": "block", "reason": "CLI access denied"}],
        },
    )
    response = await boundary.hooks.evaluate_async(
        HookEvent(
            event_type=HookEventType.BEFORE_TOOL,
            source=SessionSource.CODEX,
            timestamp=datetime.now(UTC),
            session_id=boundary.session_id,
            metadata={"_platform_session_id": boundary.session_id},
            project_id=boundary.project_id,
            data={"tool_name": "Bash", "tool_input": {"command": "gobby mcp-proxy call-tool"}},
        )
    )
    assert response.decision == "block"
    assert response.reason == "Rule enforced by Gobby: [deny-gobby-cli]\nCLI access denied"


@pytest.mark.asyncio
async def test_pipeline_calls_need_no_discovery_and_keep_session(boundary: Boundary) -> None:
    before = boundary.variables.get_variables(boundary.session_id)
    step = PipelineStep(
        id="echo", mcp=MCPStepConfig(server=SERVER, tool="echo", arguments={"value": "pipeline"})
    )
    result = await execute_mcp_step(
        step,
        {"session_id": boundary.session_id, "project_id": boundary.project_id},
        lambda: boundary.proxy,
        SessionManager(boundary.variables.db),
    )
    assert result == {"value": "pipeline", "session_id": boundary.session_id}
    assert boundary.target.calls[0]["context"] == boundary.session_id
    listed = await boundary.proxy.list_tools(SERVER, session_id=boundary.session_id)
    assert listed["tools"][0]["name"] == "echo"
    assert boundary.variables.get_variables(boundary.session_id) == before


def _managed_bootstrap(bootstrap: Path, api_key: str) -> Path:
    bootstrap.write_text(json.dumps({"api_key": api_key}))
    return bootstrap
