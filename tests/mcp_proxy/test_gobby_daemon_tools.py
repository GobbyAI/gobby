"""Tests for GobbyDaemonTools handler class in server.py."""

import asyncio
import json
import threading
from unittest.mock import AsyncMock, MagicMock, call, patch

import pytest

from gobby.config.app import DaemonConfig
from gobby.mcp_proxy.server import GobbyDaemonTools, create_mcp_server
from gobby.mcp_proxy.services.result_offload import ToolResultOffloader
from tests.mcp_proxy.caller_principal_support import operator_caller, session_ref_resolves_to
from tests.mcp_proxy.result_offload_test_support import TEST_MAX_ENVELOPE_CHARS

pytestmark = pytest.mark.unit


@pytest.fixture
def mock_mcp_manager():
    """Create a mock MCP client manager."""
    manager = MagicMock()
    manager.project_id = "test-project-id"
    manager.connections = {}
    manager.health = {}
    manager.server_configs = []
    return manager


@pytest.fixture
def mock_internal_manager():
    """Create a mock internal tool manager."""
    return MagicMock()


@pytest.fixture
def mock_llm_service():
    """Create a mock LLM service."""
    return MagicMock()


@pytest.fixture
def tools_handler(mock_mcp_manager, mock_internal_manager):
    """Create a GobbyDaemonTools instance for testing."""
    return GobbyDaemonTools(
        mcp_manager=mock_mcp_manager,
        daemon_port=8787,
        websocket_port=8788,
        start_time=1000.0,
        internal_manager=mock_internal_manager,
        db=MagicMock(),
    )


class TestGobbyDaemonToolsInit:
    """Tests for GobbyDaemonTools initialization."""

    def test_init_creates_services(self, mock_mcp_manager, mock_internal_manager) -> None:
        """Test that all services are initialized."""
        handler = GobbyDaemonTools(
            mcp_manager=mock_mcp_manager,
            daemon_port=8787,
            websocket_port=8788,
            start_time=1000.0,
            internal_manager=mock_internal_manager,
            db=MagicMock(),
        )

        assert handler.tool_proxy is not None
        assert handler.server_mgmt is not None
        assert handler.recommendation is not None

    def test_init_stores_mcp_manager(self, mock_mcp_manager, mock_internal_manager) -> None:
        """Test that MCP manager is stored for project_id access."""
        handler = GobbyDaemonTools(
            mcp_manager=mock_mcp_manager,
            daemon_port=8787,
            websocket_port=8788,
            start_time=1000.0,
            internal_manager=mock_internal_manager,
            db=MagicMock(),
        )

        assert handler._mcp_manager is mock_mcp_manager

    def test_init_with_semantic_search(self, mock_mcp_manager, mock_internal_manager) -> None:
        """Test initialization with semantic search service."""
        mock_semantic = MagicMock()

        handler = GobbyDaemonTools(
            mcp_manager=mock_mcp_manager,
            daemon_port=8787,
            websocket_port=8788,
            start_time=1000.0,
            internal_manager=mock_internal_manager,
            db=MagicMock(),
            semantic_search=mock_semantic,
        )

        assert handler._semantic_search is mock_semantic

    def test_init_wires_result_offloader_only_with_database(
        self, mock_mcp_manager, mock_internal_manager
    ) -> None:
        with_db = GobbyDaemonTools(
            mcp_manager=mock_mcp_manager,
            daemon_port=8787,
            websocket_port=8788,
            start_time=1000.0,
            internal_manager=mock_internal_manager,
            db=MagicMock(),
            startup_config=DaemonConfig(),
        )
        without_db = GobbyDaemonTools(
            mcp_manager=mock_mcp_manager,
            daemon_port=8787,
            websocket_port=8788,
            start_time=1000.0,
            internal_manager=mock_internal_manager,
            db=None,
            startup_config=DaemonConfig(),
        )

        assert isinstance(with_db.tool_proxy._result_offloader, ToolResultOffloader)
        assert without_db.tool_proxy._result_offloader is None


class TestGobbyDaemonToolsStatus:
    """Tests for status tool."""

    @pytest.mark.asyncio
    async def test_status_returns_daemon_info(self, mock_mcp_manager, mock_internal_manager):
        """Test that status returns daemon status info."""
        handler = GobbyDaemonTools(
            mcp_manager=mock_mcp_manager,
            daemon_port=8787,
            websocket_port=8788,
            start_time=1000.0,
            internal_manager=mock_internal_manager,
            db=MagicMock(),
        )

        result = await handler.status()

        assert "running" in result
        assert "http_port" in result
        assert "websocket_port" in result
        assert result["running"] is True
        assert result["http_port"] == 8787
        assert result["websocket_port"] == 8788

    @pytest.mark.asyncio
    async def test_status_includes_uptime(self, mock_mcp_manager, mock_internal_manager):
        """Test that status includes uptime information."""
        handler = GobbyDaemonTools(
            mcp_manager=mock_mcp_manager,
            daemon_port=8787,
            websocket_port=8788,
            start_time=1000.0,
            internal_manager=mock_internal_manager,
            db=MagicMock(),
        )

        result = await handler.status()

        assert "uptime_seconds" in result
        assert result["uptime_seconds"] > 0


class TestGobbyDaemonToolsListMcpServers:
    """Tests for list_mcp_servers tool."""

    @pytest.mark.asyncio
    async def test_list_mcp_servers_empty(self, mock_mcp_manager, mock_internal_manager):
        """Test listing when no servers configured."""
        mock_internal_manager.get_all_registries.return_value = []
        mock_mcp_manager.server_configs = []
        mock_mcp_manager.connections = {}
        mock_mcp_manager.health = {}

        handler = GobbyDaemonTools(
            mcp_manager=mock_mcp_manager,
            daemon_port=8787,
            websocket_port=8788,
            start_time=1000.0,
            internal_manager=mock_internal_manager,
            db=MagicMock(),
        )

        result = await handler.list_mcp_servers()

        assert "servers" in result
        assert "total" in result
        assert "connected" in result
        assert result["total"] == 0
        assert result["connected"] == 0

    @pytest.mark.asyncio
    async def test_list_mcp_servers_with_servers(self, mock_mcp_manager, mock_internal_manager):
        """Test listing with configured servers."""
        mock_internal_manager.get_all_registries.return_value = []

        config1 = MagicMock()
        config1.name = "server1"
        config1.id = "server1"
        config1.project_id = "test-project-id"
        config1.transport = "http"
        config1.enabled = True
        config1.template = None

        config2 = MagicMock()
        config2.name = "server2"
        config2.id = "server2"
        config2.project_id = "test-project-id"
        config2.transport = "stdio"
        config2.enabled = True
        config2.template = None

        health1 = MagicMock()
        health1.state.value = "connected"
        health2 = MagicMock()
        health2.state.value = "failed"

        mock_mcp_manager.server_configs = [config1, config2]
        mock_mcp_manager._configs = {"server1": config1, "server2": config2}
        mock_mcp_manager.connections = {
            "server1": MagicMock(),
            "server2": MagicMock(),
        }
        mock_mcp_manager.is_connected.side_effect = lambda name: name == "server1"
        mock_mcp_manager.health = {"server1": health1, "server2": health2}

        handler = GobbyDaemonTools(
            mcp_manager=mock_mcp_manager,
            daemon_port=8787,
            websocket_port=8788,
            start_time=1000.0,
            internal_manager=mock_internal_manager,
            db=MagicMock(),
        )

        result = await handler.list_mcp_servers()

        assert result["total"] == 2
        assert result["connected"] == 1

        assert [row["name"] for row in result["servers"]] == ["server1", "server2"]
        assert result["issues"] == [{"name": "server2", "state": "failed", "transport": "stdio"}]
        assert mock_mcp_manager.is_connected.call_args_list == [call("server1"), call("server2")]

    @pytest.mark.asyncio
    async def test_list_mcp_servers_does_not_emit_proxy_after_tool(self, tools_handler):
        """list_mcp_servers should record discovery without proxy AFTER_TOOL synthesis."""
        tools_handler.tool_proxy.record_servers_listed = MagicMock()
        tools_handler.internal_manager.get_all_registries.return_value = []
        tools_handler._mcp_manager.server_configs = []
        tools_handler._mcp_manager.connections = {}
        tools_handler._mcp_manager.health = {}

        with operator_caller(), session_ref_resolves_to("session-123"):
            result = await tools_handler.list_mcp_servers(session_id="session-123")

        assert result["success"] is True
        tools_handler.tool_proxy.record_servers_listed.assert_called_once_with("session-123")
        assert not hasattr(tools_handler.tool_proxy, "emit_synthetic_proxy_after_tool")


class TestGobbyDaemonToolsCallTool:
    """Tests for call_tool functionality."""

    @pytest.mark.asyncio
    async def test_call_tool_delegates_to_proxy(self, tools_handler):
        """Test that call_tool delegates to tool_proxy service."""
        tools_handler.tool_proxy.call_tool = AsyncMock(
            return_value={"success": True, "result": "test output"}
        )

        result = await tools_handler.call_tool(
            server_name="test-server",
            tool_name="test-tool",
            arguments={"key": "value"},
        )

        tools_handler.tool_proxy.call_tool.assert_called_once_with(
            "test-server",
            "test-tool",
            {"key": "value"},
            None,
            enforce_workflow=True,
            wrapper_originated=True,
            intent=None,
            project_id="test-project-id",
        )
        # MCP layer strips "success" from successful responses (server.py:140-142)
        assert "success" not in result
        assert result["result"] == "test output"

    @pytest.mark.asyncio
    async def test_call_tool_final_wait_envelope_stays_within_shared_cap(
        self, tools_handler
    ) -> None:
        envelope = {
            "offloaded": True,
            "result_id": "11111111-1111-4111-8111-111111111111",
            "preview": "x" * 1_300,
        }
        tools_handler.tool_proxy.call_tool = AsyncMock(return_value=envelope)

        result = await tools_handler.call_tool(
            server_name="gobby-sessions",
            tool_name="wait_for_output",
            arguments={"timeout_seconds": 999_999},
            intent="find completion",
        )

        assert len(json.dumps(result, ensure_ascii=False, default=str)) <= TEST_MAX_ENVELOPE_CHARS
        assert result["_mcp_metadata"]["wait_timeout_capped_by_mcp_wrapper"] is True
        assert tools_handler.tool_proxy.call_tool.await_args.kwargs["wrapper_originated"] is True
        assert tools_handler.tool_proxy.call_tool.await_args.kwargs["intent"] == "find completion"

    @pytest.mark.asyncio
    async def test_call_tool_final_retrieval_response_stays_within_shared_cap(
        self, tools_handler
    ) -> None:
        retrieval = {
            "success": True,
            "result_id": "11111111-1111-4111-8111-111111111111",
            "content": "x" * 1_400,
            "offset": 0,
            "next_offset": 1_400,
            "total_chars": 4_000,
        }
        tools_handler.tool_proxy.call_tool = AsyncMock(return_value=retrieval)

        result = await tools_handler.call_tool(
            server_name="gobby-results",
            tool_name="get_tool_result",
            arguments={"result_id": retrieval["result_id"]},
        )

        assert "success" not in result
        assert len(json.dumps(result, ensure_ascii=False, default=str)) <= TEST_MAX_ENVELOPE_CHARS
        assert tools_handler.tool_proxy.call_tool.await_args.kwargs["wrapper_originated"] is True

    @pytest.mark.asyncio
    async def test_call_tool_resolves_session_context_off_event_loop(self, tools_handler):
        """A blocked session lookup must not stall another proxy request."""
        event_loop_thread = threading.get_ident()
        resolver_threads: list[int] = []
        lookup_started = threading.Event()
        release_lookup = threading.Event()

        def slow_resolver(session_ref, *_args, **_kwargs):
            resolver_threads.append(threading.get_ident())
            if session_ref == "#123":
                lookup_started.set()
                release_lookup.wait(timeout=1)
            return None, None, None, None

        tools_handler.tool_proxy.call_tool = AsyncMock(return_value={"success": True})

        with patch(
            "gobby.utils.session_context._resolve_context_values",
            side_effect=slow_resolver,
        ):
            blocked_call = asyncio.create_task(
                tools_handler.call_tool(
                    server_name="test-server",
                    tool_name="blocked-tool",
                    session_id="#123",
                )
            )
            try:
                assert await asyncio.to_thread(lookup_started.wait, 0.5)
                await asyncio.wait_for(
                    tools_handler.call_tool(
                        server_name="test-server",
                        tool_name="responsive-tool",
                    ),
                    timeout=0.2,
                )
                assert not blocked_call.done()
            finally:
                release_lookup.set()
                await blocked_call

        assert resolver_threads
        assert all(thread_id != event_loop_thread for thread_id in resolver_threads)

    @pytest.mark.asyncio
    async def test_call_tool_passes_arguments_correctly(self, tools_handler):
        """Test that arguments are passed correctly to tool."""
        tools_handler.tool_proxy.call_tool = AsyncMock(return_value={"success": True})

        complex_args = {
            "string_arg": "value",
            "number_arg": 42,
            "bool_arg": True,
            "list_arg": [1, 2, 3],
            "nested": {"key": "nested_value"},
        }

        await tools_handler.call_tool(
            server_name="server",
            tool_name="complex-tool",
            arguments=complex_args,
        )

        call_args = tools_handler.tool_proxy.call_tool.call_args
        assert call_args[0][2] == complex_args

    @pytest.mark.asyncio
    async def test_call_tool_hoists_nested_server_and_tool_when_top_level_missing(
        self, tools_handler
    ):
        """Flattened wrapper fields are hoisted out of arguments before dispatch."""
        tools_handler.tool_proxy.call_tool = AsyncMock(return_value={"success": True})

        await tools_handler.call_tool(
            arguments={
                "server_name": "gobby-skills",
                "tool_name": "get_skill",
                "name": "brevity",
            }
        )

        tools_handler.tool_proxy.call_tool.assert_called_once_with(
            "gobby-skills",
            "get_skill",
            {"name": "brevity"},
            None,
            enforce_workflow=True,
            wrapper_originated=True,
            intent=None,
            project_id="test-project-id",
        )
        assert tools_handler.tool_proxy.call_tool.call_count == 1
        assert tools_handler.tool_proxy.call_tool.call_args is not None

    @pytest.mark.asyncio
    async def test_call_tool_with_none_arguments(self, tools_handler):
        """Test call_tool with no arguments."""
        tools_handler.tool_proxy.call_tool = AsyncMock(return_value={"success": True})

        await tools_handler.call_tool(
            server_name="server",
            tool_name="no-args-tool",
            arguments=None,
        )

        tools_handler.tool_proxy.call_tool.assert_called_once_with(
            "server",
            "no-args-tool",
            None,
            None,
            enforce_workflow=True,
            wrapper_originated=True,
            intent=None,
            project_id="test-project-id",
        )
        assert tools_handler.tool_proxy.call_tool.call_count == 1
        assert tools_handler.tool_proxy.call_tool.call_args is not None

    @pytest.mark.asyncio
    async def test_call_tool_preserves_summary_wait_timeout(self, tools_handler):
        """Summary waits retain the wrapper's blocking-wait guard."""
        tools_handler.tool_proxy.call_tool = AsyncMock(
            return_value={"success": True, "completed": False, "timeout_seconds": 300.0}
        )

        result = await tools_handler.call_tool(
            server_name="gobby-sessions",
            tool_name="get_handoff",
            arguments={"session_id": "session-123", "timeout_seconds": 300},
        )

        assert result == {"completed": False, "timeout_seconds": 300.0}
        tools_handler.tool_proxy.call_tool.assert_awaited_once_with(
            "gobby-sessions",
            "get_handoff",
            {"session_id": "session-123", "timeout_seconds": 300},
            None,
            enforce_workflow=True,
            wrapper_originated=True,
            intent=None,
            project_id="test-project-id",
        )

    @pytest.mark.asyncio
    async def test_call_tool_treats_wait_for_agent_as_ordinary(self, tools_handler):
        tools_handler.tool_proxy.call_tool = AsyncMock(
            return_value={"success": True, "completed": False}
        )
        arguments = {"run_id": "run-123", "timeout_seconds": 600}

        result = await tools_handler.call_tool(
            server_name="gobby-agents",
            tool_name="wait_for_agent",
            arguments=arguments,
        )

        assert result == {"completed": False}
        tools_handler.tool_proxy.call_tool.assert_awaited_once_with(
            "gobby-agents",
            "wait_for_agent",
            arguments,
            None,
            enforce_workflow=True,
            wrapper_originated=True,
            intent=None,
            project_id="test-project-id",
        )

    @pytest.mark.asyncio
    async def test_call_tool_returns_client_safe_timeout_for_stuck_wait_tool(self, tools_handler):
        """Nested call_tool wait tools above the wrapper cap return before client deadline."""
        release_call = asyncio.Event()
        call_finished = asyncio.Event()

        async def _block_until_released(*_args, **_kwargs):
            await release_call.wait()
            call_finished.set()
            return {"success": True, "res": "too late"}

        tools_handler.tool_proxy.call_tool = AsyncMock(side_effect=_block_until_released)

        with (
            patch("gobby.mcp_proxy.wait_tools.MCP_WRAPPER_WAIT_TOOL_TIMEOUT_SECONDS", 0.02),
            patch("gobby.mcp_proxy.wait_tools.WAIT_TOOL_WRAPPER_GRACE_SECONDS", 0.01),
        ):
            result = await asyncio.wait_for(
                tools_handler.call_tool(
                    server_name="gobby-sessions",
                    tool_name="wait_for_output",
                    arguments={"session_id": "session-123", "timeout_seconds": 600},
                ),
                timeout=0.2,
            )

        assert result == {
            "completed": False,
            "timeout_seconds": 0.02,
            "effective_timeout_seconds": 0.02,
            "mcp_wrapper_timeout": True,
            "background_call_continues": True,
            "tool_name": "wait_for_output",
            "_mcp_metadata": {
                "requested_timeout_seconds": 600.0,
                "effective_timeout_seconds": 0.02,
                "wait_timeout_capped_by_mcp_wrapper": True,
            },
        }
        tools_handler.tool_proxy.call_tool.assert_awaited_once_with(
            "gobby-sessions",
            "wait_for_output",
            {"session_id": "session-123", "timeout_seconds": 0.02},
            None,
            enforce_workflow=True,
            wrapper_originated=True,
            intent=None,
            project_id="test-project-id",
        )
        release_call.set()
        await asyncio.wait_for(call_finished.wait(), timeout=0.2)

    @pytest.mark.asyncio
    async def test_call_tool_propagates_errors(self, tools_handler):
        """Test that errors from tool_proxy are propagated."""
        tools_handler.tool_proxy.call_tool = AsyncMock(
            side_effect=ValueError("Tool not found: nonexistent")
        )

        with pytest.raises(ValueError, match="Tool not found"):
            await tools_handler.call_tool(
                server_name="server",
                tool_name="nonexistent",
                arguments={},
            )


class TestGobbyDaemonToolsListTools:
    """Tests for list_tools functionality."""

    @pytest.mark.asyncio
    async def test_list_tools_returns_tools_for_server(self, tools_handler):
        """Test that list_tools returns tools for a specific server."""
        tools_handler.tool_proxy.list_tools = AsyncMock(
            return_value={
                "status": "success",
                "tools": [
                    {"name": "tool1", "brief": "First tool"},
                    {"name": "tool2", "brief": "Second tool"},
                ],
                "tool_count": 2,
            }
        )

        result = await tools_handler.list_tools(server_name="server1")

        assert result["status"] == "success"
        assert "tools" in result
        assert len(result["tools"]) == 2
        assert result["tool_count"] == 2

    @pytest.mark.asyncio
    async def test_list_tools_filters_by_server(self, tools_handler):
        """Test that list_tools can filter by server."""
        tools_handler.tool_proxy.list_tools = AsyncMock(
            return_value={
                "tools": [{"name": "tool1", "server": "server1"}],
                "count": 1,
            }
        )

        await tools_handler.list_tools(server_name="server1")

        tools_handler.tool_proxy.list_tools.assert_called_once_with(
            "server1", session_id=None, project_id="test-project-id", enforce_workflow=True
        )
        assert tools_handler.tool_proxy.list_tools.call_count == 1
        assert tools_handler.tool_proxy.list_tools.call_args is not None

    @pytest.mark.asyncio
    async def test_list_tools_does_not_emit_proxy_after_tool(self, tools_handler):
        """list_tools should not emit an internal proxy AFTER_TOOL event."""
        tools_handler.tool_proxy.list_tools = AsyncMock(
            return_value={"tools": [{"name": "tool1"}], "tool_count": 1}
        )

        with operator_caller(), session_ref_resolves_to("session-123"):
            result = await tools_handler.list_tools(server_name="server1", session_id="session-123")

        assert result["tool_count"] == 1
        assert not hasattr(tools_handler.tool_proxy, "emit_synthetic_proxy_after_tool")

    @pytest.mark.asyncio
    async def test_list_tools_with_session_id(self, tools_handler):
        """Test that list_tools passes session_id for workflow filtering."""
        tools_handler.tool_proxy.list_tools = AsyncMock(
            return_value={"status": "success", "tools": [], "tool_count": 0}
        )

        with operator_caller(), session_ref_resolves_to("session-123"):
            await tools_handler.list_tools(server_name="server1", session_id="session-123")

        tools_handler.tool_proxy.list_tools.assert_called_once_with(
            "server1",
            session_id="session-123",
            project_id="test-project-id",
            enforce_workflow=True,
        )
        assert tools_handler.tool_proxy.list_tools.call_count == 1
        assert tools_handler.tool_proxy.list_tools.call_args is not None


class TestGobbyDaemonToolsGetToolSchema:
    """Tests for get_tool_schema functionality."""

    @pytest.mark.asyncio
    async def test_get_tool_schema_returns_complete_schema(self, tools_handler):
        """Test that get_tool_schema returns complete schema with inputSchema."""
        expected_schema = {
            "name": "test-tool",
            "description": "A test tool",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "param1": {"type": "string"},
                    "param2": {"type": "integer"},
                },
                "required": ["param1"],
            },
        }

        tools_handler.tool_proxy.get_tool_schema = AsyncMock(return_value=expected_schema)

        result = await tools_handler.get_tool_schema("server1", "test-tool")

        assert result["name"] == "test-tool"
        assert result["description"] == "A test tool"
        assert "inputSchema" in result
        assert result["inputSchema"]["type"] == "object"
        assert "param1" in result["inputSchema"]["properties"]

    @pytest.mark.asyncio
    async def test_get_tool_schema_delegates_to_proxy(self, tools_handler):
        """Test that get_tool_schema delegates to tool_proxy."""
        tools_handler.tool_proxy.get_tool_schema = AsyncMock(return_value={"name": "tool"})

        await tools_handler.get_tool_schema("my-server", "my-tool")

        tools_handler.tool_proxy.get_tool_schema.assert_called_once_with(
            "my-server",
            "my-tool",
            project_id="test-project-id",
            session_id=None,
        )
        assert tools_handler.tool_proxy.get_tool_schema.call_count == 1
        assert tools_handler.tool_proxy.get_tool_schema.call_args is not None

    @pytest.mark.asyncio
    async def test_get_tool_schema_does_not_emit_proxy_after_tool(self, tools_handler):
        """get_tool_schema should not emit an internal proxy AFTER_TOOL event."""
        tools_handler.tool_proxy.get_tool_schema = AsyncMock(return_value={"name": "tool"})

        with operator_caller(), session_ref_resolves_to("session-123"):
            result = await tools_handler.get_tool_schema(
                "my-server",
                "my-tool",
                session_id="session-123",
            )

        assert result == {"name": "tool"}
        tools_handler.tool_proxy.get_tool_schema.assert_awaited_once_with(
            "my-server",
            "my-tool",
            project_id="test-project-id",
            session_id="session-123",
        )
        assert not hasattr(tools_handler.tool_proxy, "emit_synthetic_proxy_after_tool")


class TestGobbyDaemonToolsServerManagement:
    """Tests for server management tools."""

    @pytest.mark.asyncio
    async def test_add_mcp_server_delegates_to_service(self, tools_handler):
        """Test that add_mcp_server delegates to server_mgmt service."""
        tools_handler.server_mgmt.add_server = AsyncMock(
            return_value={"success": True, "name": "new-server"}
        )

        result = await tools_handler.add_mcp_server(
            name="new-server",
            transport="http",
            url="http://localhost:8080",
            enabled=True,
        )

        tools_handler.server_mgmt.add_server.assert_called_once()
        assert result["success"] is True
        assert result["name"] == "new-server"

    @pytest.mark.asyncio
    async def test_remove_mcp_server_delegates_to_service(self, tools_handler):
        """Test that remove_mcp_server delegates to server_mgmt service."""
        tools_handler.server_mgmt.remove_server = AsyncMock(return_value={"success": True})

        result = await tools_handler.remove_mcp_server("old-server")

        tools_handler.server_mgmt.remove_server.assert_called_once_with(
            "old-server", scope="project", project_id="test-project-id"
        )
        assert result["success"] is True

    @pytest.mark.asyncio
    async def test_import_mcp_server_delegates_to_service(self, tools_handler):
        """Test that import_mcp_server delegates to server_mgmt service."""
        tools_handler.server_mgmt.import_server = AsyncMock(
            return_value={"success": True, "imported": ["server1"]}
        )

        result = await tools_handler.import_mcp_server(from_project="source-project")

        tools_handler.server_mgmt.import_server.assert_called_once()
        assert result["success"] is True

    @pytest.mark.asyncio
    async def test_import_mcp_server_passes_the_caller_project_context(
        self, tools_handler: GobbyDaemonTools
    ) -> None:
        """import_mcp_server hands the caller's project to the service, as remove does."""
        with (
            patch(
                "gobby.mcp_proxy.server.project_context_utils.get_project_context",
                return_value={"id": "caller-project"},
            ),
            patch.object(
                tools_handler.server_mgmt,
                "import_server",
                new=AsyncMock(return_value={"success": True, "imported": []}),
            ) as import_server,
        ):
            await tools_handler.import_mcp_server(from_project="source-project")

        assert import_server.call_count == 1
        assert import_server.call_args.kwargs.get("project_id") == "caller-project"

    @pytest.mark.asyncio
    async def test_import_mcp_server_falls_back_to_the_manager_project(
        self, tools_handler: GobbyDaemonTools
    ) -> None:
        """With no project context, import_mcp_server uses the manager's project."""
        with (
            patch(
                "gobby.mcp_proxy.server.project_context_utils.get_project_context",
                return_value=None,
            ),
            patch.object(
                tools_handler.server_mgmt,
                "import_server",
                new=AsyncMock(return_value={"success": True, "imported": []}),
            ) as import_server,
        ):
            await tools_handler.import_mcp_server(from_project="source-project")

        assert import_server.call_count == 1
        assert import_server.call_args.kwargs.get("project_id") == "test-project-id"


class TestGobbyDaemonToolsRecommendation:
    """Tests for recommendation tools."""

    @pytest.mark.asyncio
    async def test_recommend_tools_delegates_to_service(self, tools_handler):
        """Test that recommend_tools delegates to recommendation service."""
        tools_handler.recommendation.recommend_tools = AsyncMock(
            return_value={
                "success": True,
                "recommendations": [
                    {"server": "server1", "tool": "tool1", "reason": "Best match"},
                ],
            }
        )

        result = await tools_handler.recommend_tools(
            task_description="I need to search for files",
        )

        tools_handler.recommendation.recommend_tools.assert_called_once()
        assert result["success"] is True
        assert "recommendations" in result


class TestGobbyDaemonToolsSemanticSearch:
    """Tests for semantic search tools."""

    @pytest.mark.asyncio
    async def test_search_tools_without_semantic_search(self, tools_handler):
        """Test search_tools returns error when semantic search not configured."""
        tools_handler._semantic_search = None

        result = await tools_handler.search_tools(query="find files")

        assert result["success"] is False
        assert "not configured" in result["error"]

    @pytest.mark.asyncio
    async def test_search_tools_without_project_id(self, tools_handler):
        """Test search_tools returns error when no project_id."""
        tools_handler._semantic_search = MagicMock()
        tools_handler._mcp_manager.project_id = None

        with patch("gobby.utils.project_context.get_project_context", return_value=None):
            result = await tools_handler.search_tools(query="find files")

        assert result["success"] is False
        assert "No project_id" in result["error"]

    @pytest.mark.asyncio
    async def test_search_tools_success(self, tools_handler):
        """Test successful semantic search."""
        mock_result = MagicMock()
        mock_result.to_dict.return_value = {
            "tool_name": "search_files",
            "server": "filesystem",
            "similarity": 0.85,
        }

        mock_semantic = AsyncMock()
        mock_semantic.search_tools = AsyncMock(return_value=[mock_result])

        tools_handler._semantic_search = mock_semantic
        tools_handler._mcp_manager.project_id = "test-project"

        result = await tools_handler.search_tools(
            query="find files",
            top_k=5,
            min_similarity=0.5,
        )

        assert result["success"] is True
        assert result["total_results"] == 1
        assert len(result["results"]) == 1

    @pytest.mark.asyncio
    async def test_search_tools_prefers_ambient_project_context(self, tools_handler):
        """Semantic search is scoped to the caller instead of the startup project."""
        mock_semantic = AsyncMock()
        mock_semantic.search_tools = AsyncMock(return_value=[])
        tools_handler._semantic_search = mock_semantic
        tools_handler._mcp_manager.project_id = "startup-project"

        with patch(
            "gobby.utils.project_context.get_project_context",
            return_value={"id": "caller-project"},
        ):
            result = await tools_handler.search_tools(query="find files")

        assert result["success"] is True
        assert mock_semantic.search_tools.await_args.kwargs["project_id"] == "caller-project"

    @pytest.mark.asyncio
    async def test_search_tools_with_server_filter(self, tools_handler):
        """Test semantic search with server filter."""
        mock_semantic = AsyncMock()
        mock_semantic.search_tools = AsyncMock(return_value=[])

        tools_handler._semantic_search = mock_semantic
        tools_handler._mcp_manager.project_id = "test-project"

        await tools_handler.search_tools(query="find", server_name="specific-server")

        mock_semantic.search_tools.assert_called_once()
        call_kwargs = mock_semantic.search_tools.call_args[1]
        assert call_kwargs["server_filter"] == "specific-server"


class TestCreateMcpServer:
    """Tests for create_mcp_server factory function."""

    def test_create_mcp_server_returns_mcpserver(self, tools_handler: GobbyDaemonTools) -> None:
        """Test that create_mcp_server returns an MCPServer advertising Gobby's version."""
        from mcp.server.mcpserver import MCPServer

        from gobby.utils.version import get_version

        mcp = create_mcp_server(tools_handler)

        assert isinstance(mcp, MCPServer)
        assert mcp.name == "gobby"
        assert mcp.version == get_version()

    @pytest.mark.asyncio
    async def test_create_mcp_server_registers_all_tools(
        self, tools_handler: GobbyDaemonTools
    ) -> None:
        """Test that all expected tools are registered."""
        mcp = create_mcp_server(tools_handler)

        tool_names = {tool.name for tool in await mcp.list_tools()}
        assert tool_names == {
            "status",
            "list_mcp_servers",
            "call_tool",
            "list_tools",
            "get_tool_schema",
            "read_mcp_resource",
            "add_mcp_server",
            "remove_mcp_server",
            "import_mcp_server",
            "recommend_tools",
            "search_tools",
            "set_variable",
            "get_variable",
        }


class TestGobbyDaemonToolsReadResource:
    """Tests for read_mcp_resource functionality."""

    @pytest.mark.asyncio
    async def test_read_mcp_resource_delegates_to_proxy(
        self, tools_handler: GobbyDaemonTools
    ) -> None:
        """Test that read_mcp_resource delegates to tool_proxy."""
        with patch.object(
            tools_handler.tool_proxy,
            "read_resource",
            new_callable=AsyncMock,
            return_value={"content": "resource content"},
        ) as read_resource:
            result = await tools_handler.read_mcp_resource(
                server_name="server1",
                resource_uri="file:///path/to/resource",
            )

        read_resource.assert_called_once_with(
            "server1", "file:///path/to/resource", project_id="test-project-id"
        )
        assert result["content"] == "resource content"
