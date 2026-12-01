"""WebSocket tool calls answer tool results in the REST route's shape."""

from __future__ import annotations

import json
from typing import Any, cast
from unittest.mock import AsyncMock, MagicMock

import pytest
from fastapi.encoders import jsonable_encoder
from mcp.types import CallToolResult, TextContent

from gobby.mcp_proxy.manager import MCPClientManager
from gobby.mcp_proxy.models import MCPServerConfig
from gobby.servers.routes.mcp.endpoints.execution import _process_tool_proxy_result
from gobby.servers.websocket.handlers.core import HandlerMixin
from gobby.storage.projects import GLOBAL_PROJECT_ID

pytestmark = pytest.mark.unit

SERVER_ID = "fixture-server-id"


class _ExternalManager:
    """One external server whose tool answers an MCP CallToolResult."""

    def __init__(self, result: CallToolResult) -> None:
        self._config = MCPServerConfig(
            name="fixture",
            project_id=GLOBAL_PROJECT_ID,
            url="http://127.0.0.1:1/mcp",
            id=SERVER_ID,
        )
        self._result = result
        self.calls: list[tuple[str, str, Any]] = []

    @property
    def server_configs(self) -> list[MCPServerConfig]:
        return [self._config]

    def get_server_config(self, server_id: str) -> MCPServerConfig | None:
        return self._config if server_id == SERVER_ID else None

    async def call_tool(
        self,
        server_id: str,
        tool_name: str,
        arguments: dict[str, Any] | None = None,
        **kwargs: Any,
    ) -> CallToolResult:
        self.calls.append((server_id, tool_name, arguments))
        return self._result


class _Handler(HandlerMixin):
    def __init__(self, manager: _ExternalManager) -> None:
        self.mcp_manager = cast(MCPClientManager, manager)
        self.internal_manager = None
        self.project_id: str | None = None

    async def broadcast_autonomous_event(self, event: str, session_id: str, **kwargs: Any) -> None:
        return None


@pytest.mark.asyncio
async def test_external_tool_call_answers_the_rest_route_result_shape() -> None:
    result = CallToolResult(
        content=[TextContent(type="text", text="pong")],
        structuredContent={"echo": "pong"},
        isError=False,
    )
    manager = _ExternalManager(result)
    handler = _Handler(manager)
    websocket = MagicMock()
    websocket.send = AsyncMock()

    await handler._handle_tool_call(
        websocket,
        {"request_id": "req-1", "mcp": "fixture", "tool": "echo", "args": {"text": "pong"}},
    )

    assert manager.calls == [(SERVER_ID, "echo", {"text": "pong"})]
    websocket.send.assert_awaited_once()
    frame = json.loads(websocket.send.await_args.args[0])
    assert frame["type"] == "tool_result", frame
    assert frame["request_id"] == "req-1"
    rest_body = jsonable_encoder(_process_tool_proxy_result(result, "fixture", "echo"))
    assert rest_body["success"] is True
    assert frame["result"] == rest_body["result"]
    assert frame["result"]["content"] == [
        {"type": "text", "text": "pong", "annotations": None, "_meta": None}
    ]
    assert frame["result"]["structuredContent"] == {"echo": "pong"}
    assert frame["result"]["isError"] is False
    assert frame["result"]["_meta"] is None
