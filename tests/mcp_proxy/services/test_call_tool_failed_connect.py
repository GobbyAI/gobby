"""A tool call to an external MCP server that cannot connect.

The first call answers the connect failure, not the open breaker, and the
breaker opens after its threshold of failed connect attempts made by real
tool calls. Only the server start is replaced: the manager, its lazy connector,
its circuit breaker and the proxy's argument pre-validation all run as shipped.
"""

from __future__ import annotations

import json
import logging
import traceback
from contextlib import AsyncExitStack
from types import SimpleNamespace
from typing import Any, cast

import pytest
from mcp.client import Transport

from gobby.mcp_proxy.lazy import CircuitState
from gobby.mcp_proxy.manager import MCPClientManager
from gobby.mcp_proxy.models import MCPError, MCPServerConfig, ToolProxyErrorCode
from gobby.mcp_proxy.services.fallback import ToolFallbackResolver
from gobby.mcp_proxy.services.tool_proxy import ToolProxyService
from gobby.mcp_proxy.transports.base import OwnerTaskTransportConnection
from gobby.storage.projects import GLOBAL_PROJECT_ID

pytestmark = pytest.mark.unit

SERVER_NAME = "refusing-server"
TOOL_NAME = "echo"
START_FAILURE = "server process exited before the handshake"
BREAKER_OPEN = f"Circuit breaker open for '{SERVER_NAME}'"
CONNECT_FAILED = f"Failed to connect to '{SERVER_NAME}'"
SENTINEL = "sentinel-credential-7f3a"
SECRET_FAILURE = f"connect to https://operator:{SENTINEL}@mcp.internal/rpc?token={SENTINEL} refused"


class CredentialEchoingError(Exception):
    """A third-party transport failure whose text echoes the request URL, as httpx's do."""

    def __init__(self, status_code: int | None = None) -> None:
        super().__init__(SECRET_FAILURE)
        if status_code is not None:
            self.response = SimpleNamespace(status_code=status_code)


class EchoingTransport(OwnerTaskTransportConnection):
    """A real owner-task transport whose SDK transport fails to open.

    The leaf failure is wrapped the way the SDK's task groups wrap it, and the HTTP
    status sits on its cause.
    """

    _TRANSPORT_LABEL = "HTTP"

    async def _open_transport(self, stack: AsyncExitStack) -> Transport:
        try:
            raise CredentialEchoingError(status_code=401)
        except CredentialEchoingError as status_error:
            leaf = CredentialEchoingError()
            leaf.__cause__ = status_error
            raise ExceptionGroup("unhandled errors in a TaskGroup", [leaf]) from None


def assert_no_record_names_the_secret(caplog: pytest.LogCaptureFixture) -> None:
    """Every captured record, formatted with its traceback, is free of the secret."""
    formatter = logging.Formatter("%(name)s %(funcName)s %(message)s")
    leaked = [
        (record.name, record.funcName)
        for record in caplog.records
        if SENTINEL in formatter.format(record)
    ]
    assert not leaked, leaked


class RefusingStart:
    """Stand-in for ``MCPClientManager._connect_server`` that always fails.

    Each definition fails with its own message, so an answer names the
    definition that was started.
    """

    def __init__(self, failure: str = START_FAILURE, error: type[Exception] = MCPError) -> None:
        self.failure = failure
        self.error = error
        self.attempts = 0
        self.attempts_by_project: dict[str | None, int] = {}

    async def __call__(self, config: MCPServerConfig) -> None:
        self.attempts += 1
        self.attempts_by_project[config.project_id] = (
            self.attempts_by_project.get(config.project_id, 0) + 1
        )
        raise self.error(f"{self.failure} ({config.project_id})")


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
    start_error: type[Exception] = MCPError,
    metrics_manager: RecordedCalls | None = None,
    manager_project: str = "test-project",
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
        project_id=manager_project,
        max_connection_retries=max_connection_retries,
        metrics_manager=metrics_manager,
    )
    # Retries keep their count; only the backoff sleep between them is removed.
    monkeypatch.setattr(manager._lazy_connector.retry_config, "initial_delay", 0.0)
    start = RefusingStart(start_failure, start_error)
    monkeypatch.setattr(manager, "_connect_server", start)
    proxy = ToolProxyService(mcp_manager=manager, validate_arguments=True)
    return proxy, manager, config, start


def make_transport_proxy(
    monkeypatch: pytest.MonkeyPatch,
) -> tuple[ToolProxyService, MCPClientManager, MCPServerConfig]:
    """A proxy whose manager starts the server through the shipped connect path.

    Only the transport factory is replaced, by one that builds an
    ``EchoingTransport``; ``connect_server``, the retries, the lazy connector and
    the transport's owner task all run as shipped.
    """
    config = MCPServerConfig(
        name=SERVER_NAME,
        project_id="test-project",
        transport="http",
        url="https://mcp.internal/rpc",
        connect_timeout=10.0,
    )
    manager = MCPClientManager(
        server_configs=[config],
        project_id="test-project",
        max_connection_retries=1,
        preconnect_servers=[SERVER_NAME],
    )
    monkeypatch.setattr(manager._lazy_connector.retry_config, "initial_delay", 0.0)

    def build(resolved: MCPServerConfig, **_kwargs: Any) -> EchoingTransport:
        return EchoingTransport(resolved)

    monkeypatch.setattr("gobby.mcp_proxy.manager.create_transport_connection", build)
    proxy = ToolProxyService(mcp_manager=manager, validate_arguments=True)
    return proxy, manager, config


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
    assert first["error"] == f"{CONNECT_FAILED} after 4 attempts", first["error"]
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
    assert result["error"] == f"{CONNECT_FAILED} after 1 attempts", result["error"]
    assert result["error_code"] == ToolProxyErrorCode.CONNECTION_ERROR.value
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
    assert result["error"] == f"{CONNECT_FAILED} after 1 attempts", result["error"]
    assert start.attempts_by_project == {request_project: 1}


class RecordingFallback:
    """Stand-in for the fallback resolver that keeps each search it is asked for."""

    def __init__(self) -> None:
        self.searches: list[dict[str, Any]] = []

    async def find_alternatives_for_error(self, **search: Any) -> list[dict[str, Any]]:
        self.searches.append(search)
        return []


@pytest.mark.asyncio
async def test_a_connect_failure_keeps_the_transport_error_out_of_every_answer(
    monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    # A third-party failure whose text echoes a credential-bearing URL.
    proxy, manager, _config, _start = make_proxy(
        monkeypatch,
        max_connection_retries=3,
        start_failure=SECRET_FAILURE,
        start_error=RuntimeError,
    )
    fallback = RecordingFallback()
    proxy._fallback_resolver = cast("ToolFallbackResolver", fallback)
    caplog.set_level(logging.DEBUG)

    first = await proxy.call_tool(SERVER_NAME, TOOL_NAME, {"text": "hello"})
    second = await proxy.call_tool(SERVER_NAME, TOOL_NAME, {"text": "hello"})

    assert first["error"] == f"{CONNECT_FAILED} after 4 attempts", first["error"]
    assert first["error_code"] == ToolProxyErrorCode.CONNECTION_ERROR.value
    assert BREAKER_OPEN in second["error"], second["error"]
    for answer in (first, second):
        assert SENTINEL not in json.dumps(answer), answer
    assert fallback.searches, "the failed call asked the fallback for no alternatives"
    assert all(SENTINEL not in json.dumps(search) for search in fallback.searches)
    assert_no_record_names_the_secret(caplog)
    assert SENTINEL not in json.dumps(manager.get_lazy_connection_states(), default=str)


@pytest.mark.asyncio
async def test_a_transport_failure_keeps_its_text_out_of_the_connect_diagnostics_and_state(
    monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    proxy, manager, config = make_transport_proxy(monkeypatch)
    caplog.set_level(logging.DEBUG)

    answer = await proxy.call_tool(SERVER_NAME, TOOL_NAME, {"text": "hello"})
    try:
        startup = await manager.connect_all([config])
    finally:
        await manager.disconnect_all()

    assert answer["error"] == f"{CONNECT_FAILED} after 2 attempts", answer["error"]
    assert startup == {config.id: False}
    assert SENTINEL not in json.dumps(answer), answer
    assert_no_record_names_the_secret(caplog)
    states = manager.get_lazy_connection_states()
    assert SENTINEL not in json.dumps(states, default=str), states
    # What stays is the failure's category: its type and the HTTP status on its cause.
    reason = "HTTP connection failed: CredentialEchoingError (HTTP 401)"
    assert manager.health[config.id].last_error == reason
    assert states[config.id]["last_error"] == reason


@pytest.mark.asyncio
async def test_a_raised_connect_failure_carries_no_transport_cause(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    proxy, _manager, _config, _start = make_proxy(
        monkeypatch, max_connection_retries=0, start_failure=SECRET_FAILURE
    )

    with pytest.raises(MCPError) as raised:
        await proxy.get_tool_schema(SERVER_NAME, TOOL_NAME, project_id="test-project")

    # A span records the formatted exception with its whole chain.
    rendered = "".join(traceback.format_exception(raised.value))
    assert CONNECT_FAILED in str(raised.value), str(raised.value)
    assert SENTINEL not in rendered, rendered


@pytest.mark.asyncio
async def test_the_fallback_searches_the_callers_project(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr("gobby.utils.project_context.get_project_context", lambda: None)
    proxy, _manager, _config, _start = make_proxy(
        monkeypatch, max_connection_retries=0, manager_project="ambient-project"
    )
    fallback = RecordingFallback()
    proxy._fallback_resolver = cast("ToolFallbackResolver", fallback)

    await proxy.call_tool(SERVER_NAME, TOOL_NAME, {"text": "hello"}, project_id="test-project")

    assert [search["project_id"] for search in fallback.searches] == ["test-project"]


class SwappingFilter:
    """Tool filter that registers a nearer definition under the name while it decides."""

    def __init__(self, manager: MCPClientManager, nearer: MCPServerConfig) -> None:
        self.manager = manager
        self.nearer = nearer

    def is_tool_allowed(self, tool_name: str, session_id: str) -> tuple[bool, str | None]:
        self.manager.add_server_config(self.nearer)
        return True, None


@pytest.mark.asyncio
async def test_the_lookup_reads_the_dispatched_definition_after_the_policy_check(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr("gobby.utils.project_context.get_project_context", lambda: None)
    request_project = "request-project"
    dispatched, nearer = (
        MCPServerConfig(
            name=SERVER_NAME,
            project_id=project_id,
            transport="stdio",
            command="unused",
            connect_timeout=10.0,
        )
        for project_id in (GLOBAL_PROJECT_ID, request_project)
    )
    manager = MCPClientManager(
        server_configs=[dispatched], project_id="ambient-project", max_connection_retries=0
    )
    monkeypatch.setattr(manager._lazy_connector.retry_config, "initial_delay", 0.0)
    start = RefusingStart()
    monkeypatch.setattr(manager, "_connect_server", start)
    proxy = ToolProxyService(
        mcp_manager=manager, validate_arguments=True, tool_filter=SwappingFilter(manager, nearer)
    )

    result = await proxy.call_tool(
        SERVER_NAME,
        TOOL_NAME,
        {"text": "hello"},
        session_id="session-1",
        enforce_workflow=True,
        project_id=request_project,
    )

    assert result["success"] is False
    assert manager.get_server_config(nearer.id) is not None, "the policy check never ran"
    assert start.attempts_by_project == {GLOBAL_PROJECT_ID: 1}


@pytest.mark.asyncio
async def test_an_oauth_server_without_a_secret_store_keeps_its_reason(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    config = MCPServerConfig(
        name=SERVER_NAME,
        project_id="test-project",
        transport="http",
        url="https://mcp.internal/rpc",
        requires_oauth=True,
        connect_timeout=10.0,
    )
    manager = MCPClientManager(
        server_configs=[config],
        project_id="test-project",
        max_connection_retries=1,
        preconnect_servers=[SERVER_NAME],
    )
    monkeypatch.setattr(manager._lazy_connector.retry_config, "initial_delay", 0.0)
    proxy = ToolProxyService(mcp_manager=manager, validate_arguments=True)

    answer = await proxy.call_tool(SERVER_NAME, TOOL_NAME, {"text": "hello"})
    try:
        startup = await manager.connect_all([config])
    finally:
        await manager.disconnect_all()

    assert answer["error"] == f"{CONNECT_FAILED} after 2 attempts", answer["error"]
    assert startup == {config.id: False}
    # The reason is Gobby's own, so it is kept in full rather than reduced to its type.
    reason = "MCP OAuth requires a database-backed secret store"
    assert manager.health[config.id].last_error == reason
    assert manager.get_lazy_connection_states()[config.id]["last_error"] == reason
