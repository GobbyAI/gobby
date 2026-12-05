"""HTTP scope-resolution matrix for MCP execution and refresh (plan 4.3)."""

from __future__ import annotations

from datetime import UTC, datetime
from typing import Any, cast
from unittest.mock import AsyncMock, MagicMock, Mock

import pytest
from fastapi import FastAPI
from fastapi.testclient import TestClient

from gobby.mcp_proxy.manager import MCPClientManager
from gobby.mcp_proxy.models import MCPServerConfig
from gobby.servers.routes.dependencies import get_metrics_manager, get_server
from gobby.servers.routes.mcp.tools import create_mcp_router
from gobby.storage.projects import GLOBAL_PROJECT_ID
from tests.mcp_proxy.services.test_scope_resolution_matrix import (
    FOREIGN_SERVER_ID,
    GLOBAL_SERVER_ID,
    OTHER_PROJECT_ID,
    PROJECT_ID,
    PROJECT_SERVER_ID,
    RecordingManager,
    as_mcp,
    scoped_github_configs,
)

pytestmark = pytest.mark.unit


def _client(server: Any) -> TestClient:
    # The routes resolve the caller before workflow enforcement; this one is anonymous.
    server.run_db = AsyncMock(side_effect=lambda func, *args, **kwargs: func(*args, **kwargs))
    server.auth_service.request_principal = Mock(return_value=None)
    app = FastAPI()
    app.include_router(create_mcp_router())

    async def override_server() -> Any:
        return server

    app.dependency_overrides[get_server] = override_server
    app.dependency_overrides[get_metrics_manager] = lambda: None
    return TestClient(app)


def test_http_scope_resolution_matrix() -> None:
    manager = RecordingManager(scoped_github_configs(), project_id=PROJECT_ID)
    proxy = MagicMock()
    proxy.call_tool = AsyncMock(return_value={"success": True, "result": {"id": PROJECT_SERVER_ID}})
    proxy.get_tool_schema = AsyncMock(
        return_value={
            "success": True,
            "tool": {"name": "ping", "inputSchema": {"type": "object"}},
        }
    )
    server = MagicMock()
    server.mcp_manager = as_mcp(manager)
    server.tool_proxy = proxy
    server._internal_manager = None
    server._tools_handler = None
    server._mcp_db_manager = MagicMock()
    server._mcp_db_manager.db = MagicMock()

    hash_row_time = datetime.now(UTC)
    hash_row = {
        "id": 1,
        "server_name": "github",
        "tool_name": "ping",
        "project_id": PROJECT_ID,
        "schema_hash": "abc",
        "last_verified_at": hash_row_time,
        "created_at": hash_row_time,
        "updated_at": hash_row_time,
    }

    def _fetchone(query: str, *args: Any, **kwargs: Any) -> dict[str, Any] | None:
        if "tool_schema_hashes" in query:
            return hash_row
        return {"id": 1}

    server._mcp_db_manager.db.fetchone.side_effect = _fetchone
    server._mcp_db_manager.db.fetchall.return_value = []
    server._mcp_db_manager.db.execute.return_value.rowcount = 0
    cached_tool = MagicMock()
    cached_tool.name = "ping"
    cached_tool.description = "ping tool"
    cached_tool.input_schema = {"type": "object"}
    server._mcp_db_manager.get_cached_tools.return_value = [cached_tool]
    server.session_manager = None
    server.services = MagicMock()
    server.services.database = server._mcp_db_manager.db
    server.resolve_project_id.return_value = PROJECT_ID
    client = _client(server)

    called = client.post(
        "/api/mcp/tools/call",
        json={
            "server_name": "github",
            "tool_name": "ping",
            "arguments": {},
            "project_id": PROJECT_ID,
        },
    )
    assert called.status_code == 200
    assert called.json()["success"] is True
    call_kwargs = proxy.call_tool.await_args.kwargs
    assert call_kwargs["project_id"] == PROJECT_ID

    schema = client.post(
        "/api/mcp/tools/schema",
        json={
            "server_name": "github",
            "tool_name": "ping",
            "project_id": PROJECT_ID,
        },
    )
    assert schema.status_code == 200
    assert schema.json()["success"] is True

    by_id = client.post(
        "/api/mcp/tools/call",
        json={
            "server_id": PROJECT_SERVER_ID,
            "tool_name": "ping",
            "arguments": {},
            "project_id": PROJECT_ID,
        },
    )
    assert by_id.status_code == 200
    assert by_id.json()["success"] is True

    foreign = client.post(
        "/api/mcp/tools/call",
        json={
            "server_id": FOREIGN_SERVER_ID,
            "tool_name": "ping",
            "arguments": {},
            "project_id": PROJECT_ID,
        },
    )
    payload = foreign.json()
    detail = payload.get("detail", payload)
    assert foreign.status_code in {200, 404}
    assert detail.get("success") is False

    session_bound = client.post(
        "/api/mcp/tools/call",
        json={
            "server_name": "github",
            "tool_name": "ping",
            "arguments": {},
            "scope": "global",
            "project_id": PROJECT_ID,
        },
        headers={"X-Gobby-Project-Id": PROJECT_ID},
    )
    assert session_bound.status_code == 200
    global_call = [
        call
        for call in proxy.call_tool.await_args_list
        if call.kwargs.get("project_id") == GLOBAL_PROJECT_ID
    ]
    assert global_call

    refreshed = client.post(
        "/api/mcp/refresh",
        json={"server": "github", "project_id": PROJECT_ID, "force": False},
    )
    assert refreshed.status_code == 200
    body = refreshed.json()
    assert body["success"] is True
    refreshed_ids = manager.method_ids("refresh_server")
    assert PROJECT_SERVER_ID in refreshed_ids
    assert GLOBAL_SERVER_ID not in refreshed_ids
    assert FOREIGN_SERVER_ID not in refreshed_ids
    stats = body["stats"]["by_server"]
    assert set(stats) == {PROJECT_SERVER_ID}
    per_instance = stats[PROJECT_SERVER_ID]
    assert per_instance["name"] == "github"
    assert per_instance["scope"] == "project"
    assert "error" not in per_instance
    assert per_instance["new"] == 1
    assert per_instance["removed"] == 0
    _ = cast(MCPClientManager, manager)


def test_explicit_project_is_unresolvable_when_it_cannot_be_verified() -> None:
    manager = RecordingManager(scoped_github_configs(), project_id=PROJECT_ID)
    proxy = MagicMock()
    proxy.call_tool = AsyncMock(return_value={"success": True, "result": {}})
    server = MagicMock()
    server.mcp_manager = as_mcp(manager)
    server.tool_proxy = proxy
    server._internal_manager = None
    server._tools_handler = None
    server._mcp_db_manager = None
    server.session_manager = None
    server.services = MagicMock()
    server.services.database = None
    client = _client(server)

    payload = {
        "server_name": "github",
        "tool_name": "ping",
        "arguments": {},
        "project_id": PROJECT_ID,
    }

    # No reachable database: the explicit project cannot be verified.
    no_db = client.post("/api/mcp/tools/call", json=payload)
    assert no_db.status_code == 400
    assert no_db.json()["detail"]["error_code"] == "project_scope_unresolved"
    proxy.call_tool.assert_not_awaited()

    # A database that errors on the lookup is just as unverifiable.
    failing_db = MagicMock()
    failing_db.fetchone.side_effect = RuntimeError("connection lost")
    server.services.database = failing_db
    db_error = client.post("/api/mcp/tools/call", json=payload)
    assert db_error.status_code == 400
    assert db_error.json()["detail"]["error_code"] == "project_scope_unresolved"
    proxy.call_tool.assert_not_awaited()

    # The global scope stays reachable without verification.
    server.services.database = None
    global_ok = client.post(
        "/api/mcp/tools/call",
        json={"server_name": "github", "tool_name": "ping", "arguments": {}, "scope": "global"},
    )
    assert global_ok.status_code == 200


def test_call_route_server_precheck_at_the_callers_scope() -> None:
    """The call route answers a server its scope neither resolves nor holds as internal with
    its 200 unknown body before dispatch, and dispatches a resolved server by its name."""
    name = "fixture-precheck"
    configs = [
        MCPServerConfig(
            name=name,
            project_id=GLOBAL_PROJECT_ID,
            url="https://global.example.test",
            id=GLOBAL_SERVER_ID,
        ),
        MCPServerConfig(
            name=name,
            project_id=OTHER_PROJECT_ID,
            url="https://foreign.example.test",
            id=FOREIGN_SERVER_ID,
        ),
    ]
    manager = RecordingManager(configs, project_id=PROJECT_ID)
    proxy = MagicMock()
    proxy.call_tool = AsyncMock(return_value={"success": True, "result": {}})
    internal = MagicMock()
    internal.is_internal.side_effect = lambda name: name == "internal-only"
    server = MagicMock()
    server.mcp_manager = as_mcp(manager)
    server.tool_proxy = proxy
    server._internal_manager = internal
    server._tools_handler = None
    server._mcp_db_manager = None
    server.session_manager = None
    server.services = MagicMock()
    server.services.database = None
    client = _client(server)

    def call(**names: str) -> dict[str, Any]:
        body = {**names, "tool_name": "ping", "arguments": {}, "scope": "global"}
        response = client.post("/api/mcp/tools/call", json=body)
        assert response.status_code == 200
        return cast(dict[str, Any], response.json())

    assert call(server_name="missing") == {
        "success": False,
        "error": "Unknown MCP server: 'missing'",
    }
    assert call(server_id=FOREIGN_SERVER_ID) == {
        "success": False,
        "error": f"Unknown MCP server: '{FOREIGN_SERVER_ID}'",
    }
    proxy.call_tool.assert_not_awaited()

    call(server_name="Fixture-Precheck")
    call(server_name="internal-only")
    dispatched = [(c.args[0], c.kwargs["project_id"]) for c in proxy.call_tool.await_args_list]
    assert dispatched == [(name, GLOBAL_PROJECT_ID), ("internal-only", GLOBAL_PROJECT_ID)]
