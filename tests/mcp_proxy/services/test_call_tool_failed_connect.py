"""A tool call to an external MCP server that cannot connect.

The first call answers the connect failure, not the open breaker, and the
breaker opens after its threshold of failed connect attempts made by real
tool calls. Only the server start is replaced: the manager, its lazy connector,
its circuit breaker and the proxy's argument pre-validation all run as shipped.
"""

from __future__ import annotations

from typing import Any

import pytest

from gobby.mcp_proxy.lazy import CircuitState
from gobby.mcp_proxy.manager import MCPClientManager
from gobby.mcp_proxy.models import MCPError, MCPServerConfig
from gobby.mcp_proxy.services.tool_proxy import ToolProxyService
from gobby.storage.projects import GLOBAL_PROJECT_ID

pytestmark = pytest.mark.unit

SERVER_NAME = "refusing-server"
TOOL_NAME = "echo"
START_FAILURE = "server process exited before the handshake"
BREAKER_OPEN = f"Circuit breaker open for '{SERVER_NAME}'"
CONNECT_FAILED = f"Failed to connect to '{SERVER_NAME}'"


class RefusingStart:
    """Stand-in for ``MCPClientManager._connect_server`` that always fails.

    Each definition fails with its own message, so an answer names the
    definition that was started.
    """

    def __init__(self, failure: str = START_FAILURE) -> None:
        self.failure = failure
        self.attempts = 0
        self.attempts_by_project: dict[str | None, int] = {}

    async def __call__(self, config: MCPServerConfig) -> None:
        self.attempts += 1
        self.attempts_by_project[config.project_id] = (
            self.attempts_by_project.get(config.project_id, 0) + 1
        )
        raise MCPError(f"{self.failure} ({config.project_id})")


class RecordedCalls:
    """Stand-in for the tool-call metrics store that keeps each recorded call."""

    def __init__(self) -> None:
        self.calls: list[dict[str, Any]] = []

    def record_call(self, **call: Any) -> None:
        self.calls.append(call)


def make_proxy(
    monkeypatch: pytest.MonkeyPatch,
    *,
    max_connection_retries: int,
    start_failure: str = START_FAILURE,
    metrics_manager: RecordedCalls | None = None,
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
        metrics_manager=metrics_manager,
    )
    # Retries keep their count; only the backoff sleep between them is removed.
    monkeypatch.setattr(manager._lazy_connector.retry_config, "initial_delay", 0.0)
    start = RefusingStart(start_failure)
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


@pytest.mark.asyncio
async def test_a_connect_failure_that_reads_as_an_argument_error_connects_once(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    proxy, manager, config, start = make_proxy(
        monkeypatch,
        max_connection_retries=0,
        start_failure="unknown option --bogus",
    )

    result = await proxy.call_tool(SERVER_NAME, TOOL_NAME, {"text": "hello"})

    assert result["success"] is False
    assert CONNECT_FAILED in result["error"], result["error"]
    assert "unknown option --bogus" in result["error"], result["error"]
    assert start.attempts == 1
    assert breaker_of(manager, config) == (CircuitState.CLOSED, 1)


@pytest.mark.asyncio
async def test_a_call_whose_lookup_failed_to_connect_records_one_failed_call(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    recorded = RecordedCalls()
    proxy, manager, config, _start = make_proxy(
        monkeypatch, max_connection_retries=0, metrics_manager=recorded
    )

    result = await proxy.call_tool(SERVER_NAME, TOOL_NAME, {"text": "hello"})

    assert result["success"] is False
    assert CONNECT_FAILED in result["error"], result["error"]
    assert [
        (call["server_name"], call["tool_name"], call["success"]) for call in recorded.calls
    ] == [(SERVER_NAME, TOOL_NAME, False)]
    assert manager.health[config.id].consecutive_failures == 1


@pytest.mark.asyncio
async def test_the_lookup_and_the_dispatch_start_the_request_projects_definition(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr("gobby.utils.project_context.get_project_context", lambda: None)
    request_project = "request-project"
    definitions = [
        MCPServerConfig(
            name=SERVER_NAME,
            project_id=project_id,
            transport="stdio",
            command="unused",
            connect_timeout=10.0,
        )
        for project_id in (GLOBAL_PROJECT_ID, request_project)
    ]
    manager = MCPClientManager(
        server_configs=definitions,
        project_id="ambient-project",
        max_connection_retries=0,
    )
    monkeypatch.setattr(manager._lazy_connector.retry_config, "initial_delay", 0.0)
    start = RefusingStart()
    monkeypatch.setattr(manager, "_connect_server", start)
    proxy = ToolProxyService(mcp_manager=manager, validate_arguments=True)

    result = await proxy.call_tool(
        SERVER_NAME, TOOL_NAME, {"text": "hello"}, project_id=request_project
    )

    assert result["success"] is False
    assert f"{START_FAILURE} ({request_project})" in result["error"], result["error"]
    assert start.attempts_by_project == {request_project: 1}
