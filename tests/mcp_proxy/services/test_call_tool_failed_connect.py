"""A tool call to an external MCP server that cannot connect.

The first call answers the connect failure, not the open breaker, and the
breaker opens after its threshold of failed connect attempts made by real
tool calls. Only the server start is replaced: the manager, its lazy connector,
its circuit breaker and the proxy's argument pre-validation all run as shipped.
"""

from __future__ import annotations

import pytest

from gobby.mcp_proxy.lazy import CircuitState
from gobby.mcp_proxy.manager import MCPClientManager
from gobby.mcp_proxy.models import MCPError, MCPServerConfig
from gobby.mcp_proxy.services.tool_proxy import ToolProxyService

pytestmark = pytest.mark.unit

SERVER_NAME = "refusing-server"
TOOL_NAME = "echo"
START_FAILURE = "server process exited before the handshake"
BREAKER_OPEN = f"Circuit breaker open for '{SERVER_NAME}'"
CONNECT_FAILED = f"Failed to connect to '{SERVER_NAME}'"


class RefusingStart:
    """Stand-in for ``MCPClientManager._connect_server`` that always fails."""

    def __init__(self) -> None:
        self.attempts = 0

    async def __call__(self, config: MCPServerConfig) -> None:
        self.attempts += 1
        raise MCPError(START_FAILURE)


def make_proxy(
    monkeypatch: pytest.MonkeyPatch,
    *,
    max_connection_retries: int,
) -> tuple[ToolProxyService, MCPClientManager, MCPServerConfig, RefusingStart]:
    config = MCPServerConfig(
        name=SERVER_NAME,
        project_id="test-project",
        transport="stdio",
        command="unused",
        connect_timeout=10.0,
    )
    manager = MCPClientManager(
        server_configs=[config],
        project_id="test-project",
        max_connection_retries=max_connection_retries,
    )
    # Retries keep their count; only the backoff sleep between them is removed.
    monkeypatch.setattr(manager._lazy_connector.retry_config, "initial_delay", 0.0)
    start = RefusingStart()
    monkeypatch.setattr(manager, "_connect_server", start)
    proxy = ToolProxyService(mcp_manager=manager, validate_arguments=True)
    return proxy, manager, config, start


def breaker_of(manager: MCPClientManager, config: MCPServerConfig) -> tuple[CircuitState, int]:
    state = manager._lazy_connector.get_state(config.id)
    assert state is not None
    return state.circuit_breaker.state, state.circuit_breaker.failure_count


@pytest.mark.asyncio
async def test_first_call_answers_the_connect_failure_and_the_next_the_open_breaker(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    proxy, manager, config, start = make_proxy(monkeypatch, max_connection_retries=3)

    first = await proxy.call_tool(SERVER_NAME, TOOL_NAME, {"text": "hello"})

    assert first["success"] is False
    assert BREAKER_OPEN not in first["error"], first["error"]
    assert CONNECT_FAILED in first["error"], first["error"]
    assert START_FAILURE in first["error"], first["error"]
    # One call makes the retry budget's attempts, and each failed attempt counts once.
    assert start.attempts == 4
    assert breaker_of(manager, config) == (CircuitState.OPEN, 4)

    second = await proxy.call_tool(SERVER_NAME, TOOL_NAME, {"text": "hello"})

    assert second["success"] is False
    assert BREAKER_OPEN in second["error"], second["error"]
    assert start.attempts == 4


@pytest.mark.asyncio
async def test_breaker_opens_after_its_threshold_of_failed_calls(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    proxy, manager, config, start = make_proxy(monkeypatch, max_connection_retries=0)
    threshold = 3

    for call in range(1, threshold + 1):
        result = await proxy.call_tool(SERVER_NAME, TOOL_NAME, {"text": "hello"})

        assert result["success"] is False
        assert BREAKER_OPEN not in result["error"], (call, result["error"])
        assert CONNECT_FAILED in result["error"], (call, result["error"])
        assert start.attempts == call
        expected_state = CircuitState.OPEN if call == threshold else CircuitState.CLOSED
        assert breaker_of(manager, config) == (expected_state, call)

    refused = await proxy.call_tool(SERVER_NAME, TOOL_NAME, {"text": "hello"})

    assert refused["success"] is False
    assert BREAKER_OPEN in refused["error"], refused["error"]
    assert start.attempts == threshold
