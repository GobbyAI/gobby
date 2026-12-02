"""Additional coverage tests for ToolProxyService in services/tool_proxy.py.

Targets uncovered lines: 97-104, 125, 133, 183, 188-220, 250-278, 280-309
"""

import inspect
from collections.abc import Iterator
from typing import Any
from unittest.mock import AsyncMock, MagicMock, patch

import pytest

from gobby.config.features import ToolResultOffloadConfig
from gobby.mcp_proxy.manager import MCPClientManager
from gobby.mcp_proxy.models import MCPError, MCPServerConfig
from gobby.mcp_proxy.services.result_offload import ToolResultOffloader
from gobby.mcp_proxy.services.tool_discovery import get_tool_schema as get_tool_schema_impl
from gobby.mcp_proxy.services.tool_proxy import ToolProxyService, safe_truncate
from gobby.mcp_proxy.tools.internal import InternalRegistryManager, InternalToolRegistry
from gobby.mcp_proxy.tools.results import create_results_registry
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.sessions import SessionManager
from gobby.storage.tool_results import ToolResultStore
from tests.mcp_proxy.result_offload_test_support import TEST_MAX_ENVELOPE_CHARS

pytestmark = pytest.mark.unit

LOCAL_MACHINE_ID = "21000000-0000-4000-8000-000000000001"


def _attach_named_server(
    manager: Any,
    name: str,
    *,
    project_id: str = "test-project",
    tools: list[Any] | None = None,
) -> MCPServerConfig:
    config = MCPServerConfig(
        name=name,
        project_id=project_id,
        url="https://example.test",
        id=name,
        tools=tools,
    )
    manager.server_configs = [config]
    manager._configs = {config.id: config}
    manager.project_id = project_id
    manager.get_server_config.side_effect = lambda sid: manager._configs.get(sid)
    manager.has_server.side_effect = lambda sid: sid in manager._configs
    return config


@pytest.fixture(autouse=True)
def _local_machine_identity() -> Iterator[None]:
    with patch("gobby.utils.machine_id._cached_machine_id", LOCAL_MACHINE_ID):
        yield


@pytest.mark.asyncio
async def test_wrapper_originated_internal_list_is_offloaded_and_retrievable(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    session_manager: SessionManager,
) -> None:
    config = ToolResultOffloadConfig(
        threshold_chars=3_000,
        max_envelope_chars=TEST_MAX_ENVELOPE_CHARS,
        preview_chars=200,
        chunk_chars=200,
        max_stored_chars=10_000,
    )
    project_id = sample_project["id"]
    payload = [{"needle": "retrievable", "content": "x" * 4_000}]
    large_registry = InternalToolRegistry("gobby-large")
    large_registry.register(
        name="list_large",
        description="Return one oversized list.",
        input_schema={"type": "object", "properties": {}},
        func=lambda: payload,
    )
    manager = InternalRegistryManager()
    manager.add_registry(large_registry)
    manager.add_registry(create_results_registry(temp_db, config, default_project_id=project_id))
    store = ToolResultStore(temp_db, config)
    offloader = ToolResultOffloader(
        store,
        temp_db,
        config,
        lambda: None,
    )
    # sample_project pins its own isolated machine as local (#21453); absent
    # ingress identity resolves to it.
    session_id = session_manager.register_session(
        external_id="offload-session",
        machine_id=None,
        source="codex",
        project_id=project_id,
    )
    mcp_manager = MagicMock()
    mcp_manager.project_id = None
    mcp_manager.session_manager = session_manager
    proxy = ToolProxyService(
        mcp_manager=mcp_manager,
        internal_manager=manager,
        validate_arguments=False,
        result_offloader=offloader,
    )

    envelope = await proxy.call_tool(
        "gobby-large",
        "list_large",
        {},
        session_id=session_id,
        wrapper_originated=True,
    )
    full_result = await proxy.call_tool(
        "gobby-results",
        "get_tool_result",
        {"result_id": envelope["result_id"]},
        wrapper_originated=True,
    )

    assert envelope["offloaded"] is True
    assert envelope["retrieval_available"] is True
    assert "retrievable" in full_result["content"]


@pytest.mark.parametrize(
    ("server_name", "tool_name", "payload"),
    [
        (
            "gobby-skills",
            "get_skill",
            {
                "success": True,
                "skill": {
                    "name": "long-skill",
                    "content": "skill-body-" + ("x" * 4_000),
                },
            },
        ),
        (
            "gobby-skills",
            "get_skill_file",
            {"success": True, "content": "skill-file-" + ("x" * 4_000)},
        ),
        (
            "gobby-agents",
            "get_inter_session_message",
            {"success": True, "message": {"content": "message-" + ("x" * 4_000)}},
        ),
    ],
)
@pytest.mark.asyncio
async def test_wrapper_originated_single_item_retrieval_is_never_offloaded(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    server_name: str,
    tool_name: str,
    payload: dict[str, Any],
) -> None:
    config = ToolResultOffloadConfig(
        threshold_chars=3_000,
        max_envelope_chars=TEST_MAX_ENVELOPE_CHARS,
        preview_chars=200,
        chunk_chars=200,
        max_stored_chars=10_000,
        exempt_tools=[],
    )
    registry = InternalToolRegistry(server_name)
    registry.register(
        name=tool_name,
        description="Return one oversized item.",
        input_schema={"type": "object", "properties": {}},
        func=lambda: payload,
    )
    manager = InternalRegistryManager()
    manager.add_registry(registry)
    project_id = sample_project["id"]
    offloader = ToolResultOffloader(
        ToolResultStore(temp_db, config),
        temp_db,
        config,
        lambda: project_id,
    )
    mcp_manager = MagicMock()
    mcp_manager.project_id = project_id
    proxy = ToolProxyService(
        mcp_manager=mcp_manager,
        internal_manager=manager,
        validate_arguments=False,
        result_offloader=offloader,
    )

    result = await proxy.call_tool(
        server_name,
        tool_name,
        {},
        wrapper_originated=True,
    )

    assert result == {key: value for key, value in payload.items() if key != "success"}
    assert "offloaded" not in result
    if tool_name == "get_skill":
        assert result["skill"]["content"] == payload["skill"]["content"]


class TestListServers:
    @pytest.mark.asyncio
    async def test_failed_transport_is_not_reported_connected(self) -> None:
        config = MCPServerConfig(
            name="failed-server",
            project_id="test-project",
            transport="http",
            url="http://localhost:8001",
        )
        manager = MCPClientManager(server_configs=[config], project_id="test-project")
        failed_connection = MagicMock()
        failed_connection.is_connected = False
        manager._connections[config.id] = failed_connection

        result = await ToolProxyService(mcp_manager=manager).list_servers()

        assert result["connected"] == 0
        assert result["servers"] == [
            {
                "name": "failed-server",
                "state": "pending",
                "enabled": True,
                "transport": "http",
                "scope": "project",
            }
        ]


class TestExternalSchemaCache:
    @pytest.mark.asyncio
    async def test_repeated_call_tool_lists_downstream_tools_once(self) -> None:
        config = MCPServerConfig(
            name="external-server",
            project_id="test-project",
            transport="http",
            url="http://localhost:8001",
        )
        manager = MCPClientManager(server_configs=[config], project_id="test-project")
        manager._list_tools_for_server = AsyncMock(
            return_value=[
                {
                    "name": "echo",
                    "description": "Echo a string",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"value": {"type": "string"}},
                        "required": ["value"],
                    },
                }
            ]
        )
        manager.call_tool = AsyncMock(return_value={"success": True})
        proxy = ToolProxyService(mcp_manager=manager, validate_arguments=True)

        first = await proxy.call_tool(
            "external-server",
            "echo",
            {"value": "one"},
            enforce_workflow=False,
        )
        second = await proxy.call_tool(
            "external-server",
            "echo",
            {"value": "two"},
            enforce_workflow=False,
        )

        assert first["success"] is True
        assert second["success"] is True
        assert manager._list_tools_for_server.await_count == 1
        assert manager.call_tool.await_count == 2


class TestSafeTruncate:
    """Tests for safe_truncate helper function."""

    def test_safe_truncate_none(self) -> None:
        """Test truncating None returns empty string."""
        assert safe_truncate(None) == ""

    def test_safe_truncate_bytes(self) -> None:
        """Test truncating bytes converts to string."""
        result = safe_truncate(b"hello world", 100)
        assert result == "hello world"

    def test_safe_truncate_short_text(self) -> None:
        """Test short text is not truncated."""
        result = safe_truncate("short text", 100)
        assert result == "short text"

    def test_safe_truncate_long_text(self) -> None:
        """Test long text is truncated with ellipsis."""
        long_text = "a" * 150
        result = safe_truncate(long_text, 100)
        assert len(result) == 100
        assert result.endswith("...")

    def test_safe_truncate_tiny_limit(self) -> None:
        """Tiny limits still return no more than the requested length."""
        assert safe_truncate("abcdef", 2) == ".."

    def test_safe_truncate_unicode_bytes(self) -> None:
        """Test truncating bytes with unicode chars."""
        result = safe_truncate("héllo wörld".encode(), 100)
        assert "héllo wörld" in result


class TestListToolsInternalServer:
    """Tests for list_tools with internal servers (lines 97-104)."""

    @pytest.fixture
    def mock_mcp_manager(self):
        """Create a mock MCP manager."""
        manager = MagicMock()
        manager.project_id = "test-project"
        manager.has_server.return_value = False
        return manager

    @pytest.fixture
    def mock_internal_manager(self):
        """Create a mock internal registry manager."""
        manager = MagicMock()
        return manager

    @pytest.mark.asyncio
    async def test_list_tools_internal_server_success(
        self, mock_mcp_manager, mock_internal_manager
    ):
        """Test listing tools from an internal server."""
        mock_internal_manager.is_internal.return_value = True
        mock_registry = MagicMock()
        mock_registry.list_tools.return_value = [
            {"name": "tool1", "brief": "First tool"},
            {"name": "tool2", "brief": "Second tool"},
        ]
        mock_internal_manager.get_registry.return_value = mock_registry

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
        )

        result = await proxy.list_tools("gobby-tasks")

        assert result["success"] is True
        assert result["tool_count"] == 2
        assert len(result["tools"]) == 2
        mock_internal_manager.get_registry.assert_called_once_with("gobby-tasks")

    @pytest.mark.asyncio
    async def test_list_tools_internal_server_not_found(
        self, mock_mcp_manager, mock_internal_manager
    ):
        """Test listing tools from non-existent internal server."""
        mock_internal_manager.is_internal.return_value = True
        mock_internal_manager.get_registry.return_value = None

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
        )

        result = await proxy.list_tools("gobby-nonexistent")

        assert result["success"] is False
        assert "not found" in result["error"]
        assert result["tools"] == []

    @pytest.mark.asyncio
    async def test_list_tools_internal_with_tool_filter(
        self, mock_mcp_manager, mock_internal_manager
    ):
        """Test listing tools with workflow phase filtering."""
        mock_internal_manager.is_internal.return_value = True
        mock_registry = MagicMock()
        mock_registry.list_tools.return_value = [
            {"name": "tool1", "brief": "First tool"},
            {"name": "tool2", "brief": "Second tool"},
            {"name": "tool3", "brief": "Third tool"},
        ]
        mock_internal_manager.get_registry.return_value = mock_registry

        mock_filter = MagicMock()
        mock_filter.filter_tools.return_value = [
            {"name": "tool1", "brief": "First tool"},
        ]

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
            tool_filter=mock_filter,
        )

        result = await proxy.list_tools(
            "gobby-tasks", session_id="session-123", enforce_workflow=True
        )

        assert result["success"] is True
        assert result["tool_count"] == 1
        mock_filter.filter_tools.assert_called_once()


class TestListToolsExternalServer:
    """Tests for list_tools with external servers (lines 125, 133)."""

    @pytest.fixture
    def mock_mcp_manager(self):
        """Create a mock MCP manager."""
        manager = MagicMock()
        manager.project_id = "test-project"
        return manager

    @pytest.fixture
    def mock_internal_manager(self):
        """Create a mock internal registry manager."""
        manager = MagicMock()
        manager.is_internal.return_value = False
        return manager

    @pytest.mark.asyncio
    async def test_list_tools_external_object_tools(self, mock_mcp_manager, mock_internal_manager):
        """Test listing tools when tools are objects not dicts."""
        _attach_named_server(mock_mcp_manager, "ext-server")
        mock_mcp_manager.has_server.return_value = True

        # Create mock tool objects (not dicts)
        mock_tool1 = MagicMock()
        mock_tool1.name = "external_tool"
        mock_tool1.description = "A tool from an external server"

        mock_tool2 = MagicMock()
        mock_tool2.name = "another_tool"
        mock_tool2.description = "Another external tool"

        mock_mcp_manager.list_tools = AsyncMock(
            return_value={"ext-server": [mock_tool1, mock_tool2]}
        )

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
        )

        result = await proxy.list_tools("ext-server")

        assert result["success"] is True
        assert result["tool_count"] == 2
        assert result["tools"][0]["name"] == "external_tool"
        assert result["tools"][1]["name"] == "another_tool"

    @pytest.mark.asyncio
    async def test_list_tools_external_with_filter(self, mock_mcp_manager, mock_internal_manager):
        """Test external tools with workflow phase filtering."""
        _attach_named_server(mock_mcp_manager, "ext-server")
        mock_mcp_manager.has_server.return_value = True
        mock_mcp_manager.list_tools = AsyncMock(
            return_value={
                "ext-server": [
                    {"name": "tool1", "description": "Tool 1"},
                    {"name": "tool2", "description": "Tool 2"},
                ]
            }
        )

        mock_filter = MagicMock()
        mock_filter.filter_tools.return_value = [
            {"name": "tool1", "brief": "Tool 1"},
        ]

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
            tool_filter=mock_filter,
        )

        result = await proxy.list_tools(
            "ext-server", session_id="session-456", enforce_workflow=True
        )

        assert result["success"] is True
        assert result["tool_count"] == 1
        mock_filter.filter_tools.assert_called_once()

    @pytest.mark.asyncio
    async def test_list_tools_server_not_found(self, mock_mcp_manager, mock_internal_manager):
        """Test listing tools from non-existent server."""
        mock_mcp_manager.has_server.return_value = False

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
        )

        result = await proxy.list_tools("nonexistent-server")

        assert result["success"] is False
        assert "not found" in result["error"]


class TestCallToolInternal:
    """Tests for call_tool with internal servers (lines 183)."""

    @pytest.fixture
    def mock_mcp_manager(self):
        """Create a mock MCP manager."""
        manager = MagicMock()
        manager.project_id = "test-project"
        return manager

    @pytest.fixture
    def mock_internal_manager(self):
        """Create a mock internal registry manager."""
        return MagicMock()

    @pytest.mark.asyncio
    async def test_call_tool_internal_not_found(self, mock_mcp_manager, mock_internal_manager):
        """Test calling tool on non-existent internal server raises MCPError."""
        mock_internal_manager.is_internal.return_value = True
        mock_internal_manager.get_registry.return_value = None

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
            validate_arguments=False,
        )

        result = await proxy.call_tool("gobby-nonexistent", "some_tool", {})

        assert result["success"] is False
        assert "not found" in result["error"]

    @pytest.mark.asyncio
    async def test_call_tool_internal_ignores_route_timeout(
        self,
        mock_mcp_manager: MagicMock,
        mock_internal_manager: MagicMock,
    ) -> None:
        """The HTTP route's timeout budget never bounds an internal registry call.

        ``_execute_tool`` returns from the internal branch before the ``timeout``
        kwarg is built, so ``_mcp_call_timeout`` only governs external MCP
        servers. A long-running internal tool must therefore get its extended
        budget from the stdio proxy's client-side policy
        (``EXTENDED_TIMEOUT_TOOL_NAMES``), never by raising the route budget
        for every external tool (#19095).
        """
        mock_internal_manager.is_internal.return_value = True
        mock_registry = MagicMock()
        mock_registry.call = AsyncMock(return_value={"success": True, "passed": True})
        mock_internal_manager.get_registry.return_value = mock_registry
        mock_mcp_manager.call_tool = AsyncMock()

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
            validate_arguments=False,
        )

        result = await proxy.call_tool(
            "gobby-tasks-ops",
            "run_expansion_qa_coverage",
            {"run_id": "run-1"},
            timeout=30.0,
        )

        assert result == {"passed": True}
        mock_mcp_manager.call_tool.assert_not_awaited()
        assert mock_registry.call.await_args.kwargs == {}
        assert mock_registry.call.await_args.args == (
            "run_expansion_qa_coverage",
            {"run_id": "run-1"},
        )


class TestCallToolFallback:
    """Tests for call_tool exception handling with fallback (lines 188-220)."""

    @pytest.fixture
    def mock_mcp_manager(self):
        """Create a mock MCP manager."""
        manager = MagicMock()
        manager.project_id = "test-project"
        return manager

    @pytest.fixture
    def mock_internal_manager(self):
        """Create a mock internal registry manager."""
        manager = MagicMock()
        manager.is_internal.return_value = False
        return manager

    @pytest.mark.asyncio
    async def test_call_tool_exception_with_fallback(self, mock_mcp_manager, mock_internal_manager):
        """Test that fallback suggestions are included on error."""
        _attach_named_server(mock_mcp_manager, "test-server")
        mock_mcp_manager.has_server.return_value = True
        mock_mcp_manager.call_tool = AsyncMock(side_effect=Exception("Tool failed"))

        mock_fallback = AsyncMock()
        mock_fallback.find_alternatives_for_error = AsyncMock(
            return_value=[
                {"tool": "alt_tool", "server": "other-server", "score": 0.8},
            ]
        )

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
            validate_arguments=False,
            fallback_resolver=mock_fallback,
        )

        result = await proxy.call_tool("test-server", "failing_tool", {})

        assert result["success"] is False
        assert "Tool failed" in result["error"]
        assert "fallback_suggestions" in result
        assert len(result["fallback_suggestions"]) == 1

        mock_fallback.find_alternatives_for_error.assert_called_once_with(
            server_name="test-server",
            tool_name="failing_tool",
            error_message="Tool failed",
            project_id="test-project",
            server_id="test-server",
        )

    @pytest.mark.asyncio
    async def test_call_tool_exception_no_project_id(self, mock_internal_manager):
        """With no caller or ambient project, the fallback searches the global scope."""
        mock_mcp_manager = MagicMock()
        from gobby.storage.projects import GLOBAL_PROJECT_ID

        _attach_named_server(mock_mcp_manager, "test-server", project_id=GLOBAL_PROJECT_ID)
        mock_mcp_manager.project_id = None
        mock_mcp_manager.has_server.return_value = True
        mock_mcp_manager.call_tool = AsyncMock(side_effect=Exception("Tool failed"))

        mock_fallback = AsyncMock()
        mock_fallback.find_alternatives_for_error.return_value = []

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
            validate_arguments=False,
            fallback_resolver=mock_fallback,
        )

        with patch("gobby.utils.project_context.get_project_context", return_value=None):
            result = await proxy.call_tool("test-server", "failing_tool", {})

        assert result["success"] is False
        assert result["fallback_suggestions"] == []
        # The caller's resolved scope, never an ambient project, bounds the search.
        mock_fallback.find_alternatives_for_error.assert_awaited_once()
        search = mock_fallback.find_alternatives_for_error.await_args
        assert search is not None and search.kwargs["project_id"] == GLOBAL_PROJECT_ID

    @pytest.mark.asyncio
    async def test_call_tool_fallback_fails(self, mock_mcp_manager, mock_internal_manager):
        """Test when fallback resolver itself fails."""
        _attach_named_server(mock_mcp_manager, "test-server")
        mock_mcp_manager.has_server.return_value = True
        mock_mcp_manager.call_tool = AsyncMock(side_effect=Exception("Tool failed"))

        mock_fallback = AsyncMock()
        mock_fallback.find_alternatives_for_error = AsyncMock(
            side_effect=RuntimeError("Fallback error")
        )

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
            validate_arguments=False,
            fallback_resolver=mock_fallback,
        )

        result = await proxy.call_tool("test-server", "failing_tool", {})

        assert result["success"] is False
        assert "Tool failed" in result["error"]
        assert result["fallback_suggestions"] == []

    @pytest.mark.asyncio
    async def test_call_tool_no_fallback_resolver(self, mock_mcp_manager, mock_internal_manager):
        """Test error response without fallback resolver."""
        _attach_named_server(mock_mcp_manager, "test-server")
        mock_mcp_manager.has_server.return_value = True
        mock_mcp_manager.call_tool = AsyncMock(side_effect=Exception("Tool failed"))

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
            validate_arguments=False,
            fallback_resolver=None,
        )

        result = await proxy.call_tool("test-server", "failing_tool", {})

        assert result["success"] is False
        assert result["fallback_suggestions"] == []

    @pytest.mark.asyncio
    async def test_downstream_argument_error_logs_at_debug(
        self,
        mock_mcp_manager,
        mock_internal_manager,
        caplog: pytest.LogCaptureFixture,
    ) -> None:
        _attach_named_server(mock_mcp_manager, "linear")
        mock_mcp_manager.has_server.return_value = True
        mock_mcp_manager.call_tool = AsyncMock(
            side_effect=Exception("Argument Validation Error - stateId must be a UUID.")
        )

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
            validate_arguments=False,
            fallback_resolver=None,
        )

        with caplog.at_level("DEBUG", logger="gobby.mcp.server"):
            result = await proxy.call_tool("linear", "update_issue", {})

        matching = [
            record
            for record in caplog.records
            if "Tool call failed: linear/update_issue" in record.message
        ]
        assert result["success"] is False
        assert matching
        assert all(record.levelname == "DEBUG" for record in matching)

    @pytest.mark.asyncio
    async def test_messageless_exception_reply_names_its_type(
        self, mock_mcp_manager: MagicMock, mock_internal_manager: MagicMock
    ) -> None:
        """A tool that raises without a message still returns a nonempty error naming the cause."""
        _attach_named_server(mock_mcp_manager, "linear")
        mock_mcp_manager.has_server.return_value = True
        mock_mcp_manager.call_tool = AsyncMock(side_effect=LookupError())
        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
            validate_arguments=False,
            fallback_resolver=None,
        )

        result = await proxy.call_tool("linear", "update_issue", {})

        assert result["success"] is False
        assert "LookupError" in result["error"]


class TestFindToolServer:
    """Tests for find_tool_server method (lines 250-278)."""

    @pytest.fixture
    def mock_mcp_manager(self):
        """Create a mock MCP manager."""
        manager = MagicMock()
        manager.project_id = "test-project"
        manager._configs = {}
        return manager

    @pytest.fixture
    def mock_internal_manager(self):
        """Create a mock internal registry manager."""
        return MagicMock()

    def test_find_tool_server_internal(self, mock_mcp_manager, mock_internal_manager) -> None:
        """Test finding tool in internal registry."""
        mock_internal_manager.find_tool_server.return_value = "gobby-tasks"

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
        )

        result = proxy.find_tool_server("create_task")

        assert result == "gobby-tasks"
        mock_internal_manager.find_tool_server.assert_called_once_with("create_task")

    def test_find_tool_server_external_dict_tools(
        self, mock_mcp_manager, mock_internal_manager
    ) -> None:
        """Test finding tool in external server configs with dict tools."""
        mock_internal_manager.find_tool_server.return_value = None

        _attach_named_server(
            mock_mcp_manager,
            "ext-server",
            tools=[
                {"name": "external_tool", "description": "External tool"},
                {"name": "another_tool", "description": "Another tool"},
            ],
        )

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
        )

        result = proxy.find_tool_server("external_tool")

        assert result == "ext-server"

    def test_find_tool_server_external_object_tools(
        self, mock_mcp_manager, mock_internal_manager
    ) -> None:
        """Test finding tool in external server configs with object tools."""
        mock_internal_manager.find_tool_server.return_value = None

        mock_tool = MagicMock()
        mock_tool.name = "object_tool"
        _attach_named_server(mock_mcp_manager, "ext-server", tools=[mock_tool])

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
        )

        result = proxy.find_tool_server("object_tool")

        assert result == "ext-server"

    def test_find_tool_server_not_found(self, mock_mcp_manager, mock_internal_manager) -> None:
        """Test when tool is not found anywhere."""
        mock_internal_manager.find_tool_server.return_value = None

        _attach_named_server(mock_mcp_manager, "ext-server", tools=[])

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
        )

        result = proxy.find_tool_server("nonexistent_tool")

        assert result is None

    def test_find_tool_server_no_internal_manager(self, mock_mcp_manager) -> None:
        """Test finding tool without internal manager."""
        _attach_named_server(
            mock_mcp_manager,
            "ext-server",
            tools=[{"name": "ext_tool", "description": "Ext"}],
        )

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=None,
        )

        result = proxy.find_tool_server("ext_tool")

        assert result == "ext-server"

    def test_find_tool_server_empty_configs(self, mock_mcp_manager, mock_internal_manager) -> None:
        """Test finding tool with no external server configs."""
        mock_internal_manager.find_tool_server.return_value = None
        mock_mcp_manager._configs = {}

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
        )

        result = proxy.find_tool_server("any_tool")

        assert result is None


class TestCheckArguments:
    """Tests for _check_arguments method (lines 55-75)."""

    @pytest.fixture
    def proxy_service(self):
        """Create a proxy service for validation testing."""
        mock_mcp_manager = MagicMock()
        mock_mcp_manager.project_id = "test-project"
        return ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=None,
            validate_arguments=True,
        )

    def test_check_arguments_valid(self, proxy_service) -> None:
        """Test valid arguments pass validation."""
        schema = {
            "properties": {"name": {"type": "string"}, "value": {"type": "number"}},
            "required": ["name"],
        }
        errors = proxy_service._check_arguments({"name": "test", "value": 42}, schema)
        assert errors == []

    def test_check_arguments_missing_required(self, proxy_service) -> None:
        """Test missing required parameter is detected."""
        schema = {
            "properties": {"name": {"type": "string"}, "value": {"type": "number"}},
            "required": ["name", "value"],
        }
        errors = proxy_service._check_arguments({"name": "test"}, schema)
        assert len(errors) == 1
        assert "Missing required parameter 'value'" in errors[0]

    def test_check_arguments_unknown_with_similar(self, proxy_service) -> None:
        """Test unknown parameter suggests similar ones."""
        schema = {
            "properties": {"workflow_name": {"type": "string"}},
            "required": [],
        }
        errors = proxy_service._check_arguments({"name": "test"}, schema)
        assert len(errors) == 1
        assert "Did you mean 'workflow_name'" in errors[0]

    def test_check_arguments_unknown_no_similar(self, proxy_service) -> None:
        """Test unknown parameter shows valid parameters when no similar names."""
        schema = {
            "properties": {"alpha": {"type": "string"}, "beta": {"type": "number"}},
            "required": [],
        }
        errors = proxy_service._check_arguments({"xyz": "test"}, schema)
        assert len(errors) == 1
        assert "Valid parameters:" in errors[0]
        assert "alpha" in errors[0]
        assert "beta" in errors[0]


class TestCallToolWithValidation:
    """Tests for call_tool with argument validation (lines 162-168)."""

    @pytest.fixture
    def mock_mcp_manager(self):
        """Create a mock MCP manager."""
        manager = MagicMock()
        manager.project_id = "test-project"
        return manager

    @pytest.fixture
    def mock_internal_manager(self):
        """Create a mock internal registry manager."""
        manager = MagicMock()
        manager.is_internal.return_value = True
        return manager

    @pytest.mark.asyncio
    async def test_call_tool_validation_error_returns_schema(
        self, mock_mcp_manager, mock_internal_manager
    ):
        """Test that validation errors include the schema for self-correction."""
        mock_registry = MagicMock()
        mock_registry.get_schema.return_value = {
            "inputSchema": {
                "properties": {"task_id": {"type": "string"}},
                "required": ["task_id"],
            }
        }
        mock_internal_manager.get_registry.return_value = mock_registry

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
            validate_arguments=True,  # Enable validation
        )

        result = await proxy.call_tool(
            "gobby-tasks",
            "update_task",
            {"unknown_param": "value"},  # Missing required task_id
        )

        assert result["success"] is False
        assert "Invalid arguments" in result["error"]
        assert "schema" in result
        assert result["hint"] is not None


class TestReadResource:
    """Tests for read_resource method (line 224)."""

    @pytest.mark.asyncio
    async def test_read_resource_delegates_to_manager(self):
        """Test that read_resource delegates to MCP manager."""
        mock_mcp_manager = MagicMock()
        _attach_named_server(mock_mcp_manager, "ext-server")
        mock_mcp_manager.read_resource = AsyncMock(return_value={"content": "resource data"})

        proxy = ToolProxyService(mcp_manager=mock_mcp_manager)

        result = await proxy.read_resource("ext-server", "file:///path/to/resource")

        assert result == {"content": "resource data"}
        mock_mcp_manager.read_resource.assert_called_once_with(
            "ext-server", "file:///path/to/resource"
        )


class TestGetToolSchema:
    """Tests for get_tool_schema method (lines 229-248)."""

    def test_schema_service_has_no_obsolete_discovery_parameters(self) -> None:
        """Discovery state is owned by the public AFTER_TOOL rule path."""
        service_parameters = inspect.signature(ToolProxyService.get_tool_schema).parameters
        implementation_parameters = inspect.signature(get_tool_schema_impl).parameters

        assert "session_id" not in service_parameters
        assert "record_discovery" not in service_parameters
        assert "session_id" not in implementation_parameters
        assert "record_discovery" not in implementation_parameters

    @pytest.fixture
    def mock_mcp_manager(self):
        """Create a mock MCP manager."""
        manager = MagicMock()
        manager.project_id = "test-project"
        return manager

    @pytest.fixture
    def mock_internal_manager(self):
        """Create a mock internal registry manager."""
        return MagicMock()

    @pytest.mark.asyncio
    async def test_get_tool_schema_internal_success(self, mock_mcp_manager, mock_internal_manager):
        """Test getting schema from internal server."""
        mock_internal_manager.is_internal.return_value = True
        mock_registry = MagicMock()
        mock_registry.get_schema.return_value = {
            "name": "create_task",
            "inputSchema": {"properties": {"title": {"type": "string"}}},
        }
        mock_internal_manager.get_registry.return_value = mock_registry

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
        )

        result = await proxy.get_tool_schema("gobby-tasks", "create_task")

        assert result["success"] is True
        assert result["tool"]["name"] == "create_task"

    @pytest.mark.asyncio
    async def test_get_tool_schema_internal_tool_not_found(
        self, mock_mcp_manager, mock_internal_manager
    ):
        """Test error when tool not found on internal server."""
        mock_internal_manager.is_internal.return_value = True
        mock_registry = MagicMock()
        mock_registry.get_schema.return_value = None  # Tool not found
        mock_internal_manager.get_registry.return_value = mock_registry

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
        )

        result = await proxy.get_tool_schema("gobby-tasks", "nonexistent_tool")

        assert result["success"] is False
        assert "not found" in result["error"]

    @pytest.mark.asyncio
    async def test_get_tool_schema_internal_server_not_found(
        self, mock_mcp_manager, mock_internal_manager
    ):
        """Test error when internal server not found."""
        mock_internal_manager.is_internal.return_value = True
        mock_internal_manager.get_registry.return_value = None  # Server not found

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
        )

        result = await proxy.get_tool_schema("gobby-nonexistent", "some_tool")

        assert result["success"] is False
        assert "not found" in result["error"]

    @pytest.mark.asyncio
    async def test_get_tool_schema_external_server_not_found(
        self, mock_mcp_manager, mock_internal_manager
    ):
        """Test error when external server not found."""
        mock_internal_manager.is_internal.return_value = False
        mock_mcp_manager.has_server.return_value = False

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
        )

        result = await proxy.get_tool_schema("nonexistent-server", "some_tool")

        assert result["success"] is False
        assert "not found" in result["error"]

    @pytest.mark.asyncio
    async def test_get_tool_schema_external_preserves_full_description(
        self, mock_mcp_manager, mock_internal_manager
    ) -> None:
        """Schema retrieval preserves metadata that list_tools deliberately abbreviates."""
        mock_internal_manager.is_internal.return_value = False
        _attach_named_server(mock_mcp_manager, "ext-server")
        description = "Create a consignment with every supported field.\n" + ("x" * 120)
        input_schema = {
            "type": "object",
            "properties": {"reference": {"type": "string"}},
        }
        mock_mcp_manager.list_tools = AsyncMock(
            return_value={
                "ext-server": [
                    {
                        "name": "CreateConsignment",
                        "description": description,
                        "inputSchema": input_schema,
                    }
                ]
            }
        )
        mock_mcp_manager.get_tool_info = AsyncMock(
            return_value={
                "name": "CreateConsignment",
                "description": description,
                "inputSchema": input_schema,
            }
        )
        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
        )

        listed = await proxy.list_tools("ext-server")
        schema = await proxy.get_tool_schema("ext-server", "CreateConsignment")

        assert listed["tools"] == [{"name": "CreateConsignment", "brief": description[:97] + "..."}]
        assert len(listed["tools"][0]["brief"]) == 100
        assert schema == {
            "success": True,
            "tool": {
                "name": "CreateConsignment",
                "description": description,
                "inputSchema": input_schema,
            },
        }
        mock_mcp_manager.get_tool_info.assert_awaited_once_with("ext-server", "CreateConsignment")

    @pytest.mark.asyncio
    async def test_get_tool_schema_external_omits_missing_description(
        self, mock_mcp_manager, mock_internal_manager
    ) -> None:
        """Description remains absent when the external tool does not provide one."""
        mock_internal_manager.is_internal.return_value = False
        _attach_named_server(mock_mcp_manager, "ext-server")
        mock_mcp_manager.get_tool_info = AsyncMock(
            return_value={"name": "plain_tool", "inputSchema": {"type": "object"}}
        )
        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
        )

        result = await proxy.get_tool_schema("ext-server", "plain_tool")

        assert result["success"] is True
        assert "description" not in result["tool"]
        assert result["tool"]["inputSchema"] == {"type": "object"}

    @pytest.mark.asyncio
    async def test_get_tool_schema_external_exception(
        self, mock_mcp_manager, mock_internal_manager
    ):
        """Test exception handling for external server schema request."""
        mock_internal_manager.is_internal.return_value = False
        _attach_named_server(mock_mcp_manager, "ext-server")
        mock_mcp_manager.has_server.return_value = True
        mock_mcp_manager.get_tool_info = AsyncMock(side_effect=Exception("Connection timeout"))

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
        )

        with pytest.raises(MCPError) as exc_info:
            await proxy.get_tool_schema("ext-server", "failing_tool")

        assert "Failed to get schema" in str(exc_info.value)
        assert "Connection timeout" in str(exc_info.value)


class TestCallToolByName:
    """Tests for call_tool_by_name method (lines 280-309)."""

    @pytest.fixture
    def mock_mcp_manager(self):
        """Create a mock MCP manager."""
        manager = MagicMock()
        manager.project_id = "test-project"
        manager._configs = {}
        return manager

    @pytest.fixture
    def mock_internal_manager(self):
        """Create a mock internal registry manager."""
        manager = MagicMock()
        return manager

    @pytest.mark.asyncio
    async def test_call_tool_by_name_routes_to_internal(
        self, mock_mcp_manager, mock_internal_manager
    ):
        """Test that call_tool_by_name routes to correct internal server."""
        mock_internal_manager.find_tool_server.return_value = "gobby-tasks"
        mock_internal_manager.is_internal.return_value = True

        mock_registry = MagicMock()
        mock_registry.call = AsyncMock(return_value={"id": "task-123"})
        mock_internal_manager.get_registry.return_value = mock_registry

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
            validate_arguments=False,
        )

        result = await proxy.call_tool_by_name("create_task", {"title": "Test"})

        assert result["id"] == "task-123"
        mock_internal_manager.find_tool_server.assert_called_once_with("create_task")

    @pytest.mark.asyncio
    async def test_call_tool_by_name_routes_to_external(
        self, mock_mcp_manager, mock_internal_manager
    ):
        """Test that call_tool_by_name routes to correct external server."""
        mock_internal_manager.find_tool_server.return_value = None
        mock_internal_manager.is_internal.return_value = False

        _attach_named_server(
            mock_mcp_manager,
            "ext-server",
            tools=[{"name": "ext_tool", "description": "External"}],
        )
        mock_mcp_manager.has_server.return_value = True
        mock_mcp_manager.call_tool = AsyncMock(return_value={"result": "success"})

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
            validate_arguments=False,
        )

        result = await proxy.call_tool_by_name("ext_tool", {"arg": "value"})

        assert result["result"] == "success"
        mock_mcp_manager.call_tool.assert_called_once_with(
            "ext-server",
            tool_name="ext_tool",
            arguments={"arg": "value"},
            session_id=None,
        )

    @pytest.mark.asyncio
    async def test_call_tool_by_name_not_found(self, mock_mcp_manager, mock_internal_manager):
        """Test error when tool is not found on any server."""
        mock_internal_manager.find_tool_server.return_value = None
        mock_mcp_manager._configs = {}

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
        )

        result = await proxy.call_tool_by_name("nonexistent_tool", {"arg": "value"})

        assert result["success"] is False
        assert "not found" in result["error"]
        assert result["tool_name"] == "nonexistent_tool"

    @pytest.mark.asyncio
    async def test_call_tool_by_name_with_none_arguments(
        self, mock_mcp_manager, mock_internal_manager
    ):
        """Test call_tool_by_name with None arguments."""
        mock_internal_manager.find_tool_server.return_value = "gobby-tasks"
        mock_internal_manager.is_internal.return_value = True

        mock_registry = MagicMock()
        mock_registry.call = AsyncMock(return_value={"status": "ok"})
        mock_internal_manager.get_registry.return_value = mock_registry

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
            validate_arguments=False,
        )

        result = await proxy.call_tool_by_name("list_tasks", None)

        assert result["status"] == "ok"


@pytest.mark.asyncio
class TestProxyNamespaceResolution:
    """Tests for server_name='gobby' auto-resolution."""

    @pytest.fixture
    def mock_mcp_manager(self) -> MagicMock:
        """Create a mock MCP manager."""
        manager = MagicMock()
        manager.project_id = "test-project"
        manager._configs = {}
        manager.has_server.return_value = False
        return manager

    @pytest.fixture
    def mock_internal_manager(self) -> MagicMock:
        """Create a mock internal registry manager."""
        manager = MagicMock()
        manager.is_internal.return_value = False
        return manager

    async def test_list_tools_gobby_aggregates_all_internal(
        self, mock_mcp_manager, mock_internal_manager
    ) -> None:
        """Test that list_tools('gobby') aggregates tools from all internal registries."""
        registry1 = MagicMock()
        registry1.list_tools.return_value = [
            {"name": "create_task", "brief": "Create a task"},
        ]
        registry2 = MagicMock()
        registry2.list_tools.return_value = [
            {"name": "create_memory", "brief": "Create a memory"},
            {"name": "search_memories", "brief": "Search memories"},
        ]
        mock_internal_manager.get_all_registries.return_value = [registry1, registry2]

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
        )

        result = await proxy.list_tools("gobby")

        assert result["success"] is True
        assert result["tool_count"] == 3
        assert len(result["tools"]) == 3
        names = [t["name"] for t in result["tools"]]
        assert "create_task" in names
        assert "create_memory" in names
        assert "search_memories" in names

    async def test_list_tools_gobby_no_internal_manager(self, mock_mcp_manager) -> None:
        """Test list_tools('gobby') with no internal manager returns empty."""
        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=None,
        )

        result = await proxy.list_tools("gobby")

        assert result["success"] is True
        assert result["tool_count"] == 0
        assert result["tools"] == []

    async def test_list_tools_gobby_with_filter(
        self, mock_mcp_manager, mock_internal_manager
    ) -> None:
        """Test list_tools('gobby') applies workflow phase filtering."""
        registry = MagicMock()
        registry.list_tools.return_value = [
            {"name": "tool1", "brief": "Tool 1"},
            {"name": "tool2", "brief": "Tool 2"},
        ]
        mock_internal_manager.get_all_registries.return_value = [registry]

        mock_filter = MagicMock()
        mock_filter.filter_tools.return_value = [{"name": "tool1", "brief": "Tool 1"}]

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
            tool_filter=mock_filter,
        )

        result = await proxy.list_tools("gobby", session_id="session-123", enforce_workflow=True)

        assert result["success"] is True
        assert result["tool_count"] == 1
        mock_filter.filter_tools.assert_called_once()

    async def test_get_tool_schema_gobby_resolves_to_real_server(
        self, mock_mcp_manager, mock_internal_manager
    ) -> None:
        """Test get_tool_schema('gobby', 'create_task') auto-resolves to gobby-tasks."""
        mock_internal_manager.find_tool_server.return_value = "gobby-tasks"
        mock_internal_manager.is_internal.side_effect = lambda name: name.startswith("gobby-")
        mock_registry = MagicMock()
        mock_registry.get_schema.return_value = {
            "name": "create_task",
            "inputSchema": {"properties": {"title": {"type": "string"}}},
        }
        mock_internal_manager.get_registry.return_value = mock_registry

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
        )

        result = await proxy.get_tool_schema("gobby", "create_task")

        assert result["success"] is True
        assert result["tool"]["name"] == "create_task"
        mock_internal_manager.find_tool_server.assert_called_once_with("create_task")

    async def test_get_tool_schema_gobby_tool_not_found(
        self, mock_mcp_manager, mock_internal_manager
    ) -> None:
        """Test get_tool_schema('gobby', 'nonexistent') returns helpful error."""
        mock_internal_manager.find_tool_server.return_value = None

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
        )

        result = await proxy.get_tool_schema("gobby", "nonexistent_tool")

        assert result["success"] is False
        assert "not a real server" in result["error"]


class TestCallToolStringArgumentCoercion:
    """Tests for string-to-dict argument coercion in call_tool."""

    @pytest.fixture
    def mock_mcp_manager(self):
        manager = MagicMock()
        manager.project_id = "test-project"
        manager._configs = {}
        return manager

    @pytest.fixture
    def mock_internal_manager(self):
        manager = MagicMock()
        manager.is_internal.return_value = True
        return manager

    @pytest.mark.asyncio
    async def test_string_arguments_coerced_to_dict(self, mock_mcp_manager, mock_internal_manager):
        """Test that JSON string arguments are parsed to dict."""
        mock_registry = MagicMock()
        mock_registry.call = AsyncMock(return_value={"status": "ok"})
        mock_internal_manager.get_registry.return_value = mock_registry

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
            validate_arguments=False,
        )

        result = await proxy.call_tool("gobby-tasks", "create_task", '{"title": "Test task"}')

        assert result["status"] == "ok"
        mock_registry.call.assert_called_once()
        call_args = mock_registry.call.call_args
        # registry.call(tool_name, arguments, context=...)
        assert call_args[0][1] == {"title": "Test task"}

    @pytest.mark.asyncio
    async def test_string_arguments_with_special_chars(
        self, mock_mcp_manager, mock_internal_manager
    ):
        """Test string arguments with newlines and unicode are handled."""
        mock_registry = MagicMock()
        mock_registry.call = AsyncMock(return_value={"status": "ok"})
        mock_internal_manager.get_registry.return_value = mock_registry

        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
            validate_arguments=False,
        )

        json_str = '{"title": "Fix\\nbug", "desc": "Héllo wörld"}'
        result = await proxy.call_tool("gobby-tasks", "create_task", json_str)

        assert result["status"] == "ok"
        call_args = mock_registry.call.call_args
        # registry.call(tool_name, arguments, context=...)
        parsed = call_args[0][1]
        assert parsed["title"] == "Fix\nbug"
        assert "Héllo" in parsed["desc"]

    @pytest.mark.asyncio
    async def test_invalid_string_arguments_returns_error(
        self, mock_mcp_manager, mock_internal_manager
    ):
        """Test that non-JSON string arguments return validation error."""
        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
            validate_arguments=False,
        )

        result = await proxy.call_tool("gobby-tasks", "create_task", "not valid json {")

        assert result["success"] is False
        assert "Invalid arguments" in result["error"]

    @pytest.mark.asyncio
    async def test_json_array_arguments_rejected(self, mock_mcp_manager, mock_internal_manager):
        """Test that JSON array arguments (non-dict) are rejected."""
        proxy = ToolProxyService(
            mcp_manager=mock_mcp_manager,
            internal_manager=mock_internal_manager,
            validate_arguments=False,
        )

        result = await proxy.call_tool("gobby-tasks", "create_task", "[1, 2, 3]")

        assert result["success"] is False
        assert "expected dict" in result["error"]
        assert "list" in result["error"]


class TestServerSuggestions:
    """Tests for _SERVER_SUGGESTIONS and _get_server_suggestion."""

    @pytest.fixture
    def proxy_service(self) -> ToolProxyService:
        manager = MagicMock()
        manager.project_id = "test-project"
        return ToolProxyService(mcp_manager=manager)

    @pytest.mark.parametrize(
        "wrong_name,expected",
        [
            # Workflows subsystems
            ("gobby-pipelines", "gobby-workflows"),
            ("gobby-pipeline", "gobby-workflows"),
            ("gobby-rules", "gobby-workflows"),
            ("gobby-rule", "gobby-workflows"),
            ("gobby-variables", "gobby-workflows"),
            ("gobby-variable", "gobby-workflows"),
            # Singular → plural
            ("gobby-task", "gobby-tasks"),
            ("gobby-session", "gobby-sessions"),
            ("gobby-agent", "gobby-agents"),
            ("gobby-workflow", "gobby-workflows"),
            ("gobby-skill", "gobby-skills"),
            ("gobby-worktree", "gobby-worktrees"),
            ("gobby-clone", "gobby-clones"),
        ],
    )
    def test_server_suggestion_mapping(
        self, proxy_service: ToolProxyService, wrong_name: str, expected: str
    ) -> None:
        """Test that misspelled server names map to correct suggestions."""
        assert proxy_service._get_server_suggestion(wrong_name) == expected

    def test_no_suggestion_for_valid_server(self, proxy_service: ToolProxyService) -> None:
        """Test that valid server names return no suggestion."""
        assert proxy_service._get_server_suggestion("gobby-tasks") is None
        assert proxy_service._get_server_suggestion("gobby-workflows") is None
        assert proxy_service._get_server_suggestion("gobby-memory") is None

    def test_no_suggestion_for_unknown_server(self, proxy_service: ToolProxyService) -> None:
        """Test that completely unknown names return no suggestion."""
        assert proxy_service._get_server_suggestion("nonexistent") is None


class TestResolvePlatformSessionId:
    """Tests for _resolve_platform_session_id silent-catch narrowing (Change 3)."""

    def _make_proxy(self, session_manager: SessionManager) -> ToolProxyService:
        hook_manager = MagicMock()
        hook_manager._session_manager = session_manager
        return ToolProxyService(
            mcp_manager=MagicMock(),
            internal_manager=MagicMock(),
            hook_manager_resolver=lambda: hook_manager,
        )

    def test_resolve_platform_session_id_raises_on_explicit_unresolvable_ref(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        """An explicit unresolved ref is logged and rejected for the caller to handle."""
        import logging as _logging

        session_manager = MagicMock()
        session_manager.resolve_session_reference.side_effect = ValueError("Session not found")
        proxy = self._make_proxy(session_manager)

        caplog.set_level(_logging.WARNING, logger="gobby.mcp.server")
        with pytest.raises(ValueError, match="Session not found"):
            proxy._resolve_platform_session_id("bogus-session-ref")

        assert any("Could not resolve session reference" in rec.message for rec in caplog.records)

    def test_resolve_platform_session_id_propagates_non_valueerror(self) -> None:
        """DB or config error propagates instead of being swallowed."""
        session_manager = MagicMock()
        session_manager.resolve_session_reference.side_effect = RuntimeError("DB unreachable")
        proxy = self._make_proxy(session_manager)

        with pytest.raises(RuntimeError, match="DB unreachable"):
            proxy._resolve_platform_session_id("session-ref")


@pytest.mark.asyncio
async def test_call_tool_resolves_project_instance_before_global() -> None:
    from tests.mcp_proxy.services.test_scope_resolution_matrix import (
        FOREIGN_SERVER_ID,
        GLOBAL_SERVER_ID,
        PROJECT_ID,
        PROJECT_SERVER_ID,
        RecordingManager,
        make_proxy,
        scoped_github_configs,
    )

    manager = RecordingManager(scoped_github_configs(), project_id=PROJECT_ID)
    proxy = make_proxy(manager)

    called = await proxy.call_tool("github", "ping", {})
    assert called["success"] is True
    assert called["id"] == PROJECT_SERVER_ID
    assert manager.method_ids("call_tool") == [PROJECT_SERVER_ID]
    assert GLOBAL_SERVER_ID not in manager.method_ids("call_tool")
    assert FOREIGN_SERVER_ID not in manager.method_ids("call_tool")

    listed = await proxy.list_tools("github")
    assert listed["success"] is True
    assert listed["tools"][0]["brief"] == f"from {PROJECT_SERVER_ID}"
    assert PROJECT_SERVER_ID in manager.method_ids("list_tools")

    schema = await proxy.get_tool_schema("github", "ping")
    assert schema["success"] is True
    assert PROJECT_SERVER_ID in manager.method_ids("get_tool_info")

    resource = await proxy.read_resource("github", "res://issue/1")
    assert resource["id"] == PROJECT_SERVER_ID
    assert manager.method_ids("read_resource") == [PROJECT_SERVER_ID]
