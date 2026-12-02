"""Tests for MCP registry endpoints (embed, status, refresh)."""

from __future__ import annotations

import asyncio
from typing import Any, cast
from unittest.mock import AsyncMock, MagicMock, patch

import pytest
from fastapi import FastAPI
from fastapi.testclient import TestClient
from httpx import ASGITransport, AsyncClient

from gobby.config.persistence import DEFAULT_EMBEDDING_DIM
from gobby.mcp_proxy.client_manager import server_registry as server_registry_mod
from gobby.mcp_proxy.manager import MCPClientManager
from gobby.mcp_proxy.models import (
    ConnectionState,
    HealthState,
    MCPConnectionHealth,
    MCPServerConfig,
)
from gobby.mcp_proxy.schema_hash import SchemaHashManager, compute_schema_hash
from gobby.mcp_proxy.semantic_search import SemanticToolSearch
from gobby.mcp_proxy.services.server_mgmt import ServerManagementService
from gobby.servers.routes.dependencies import get_metrics_manager, get_server
from gobby.servers.routes.mcp.tools import create_mcp_router
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.mcp import LocalMCPManager
from gobby.storage.projects import GLOBAL_PROJECT_ID

pytestmark = pytest.mark.unit


class TestMCPRegistryRoutes:
    @pytest.fixture
    def mock_server(self) -> MagicMock:
        server = MagicMock()
        server.mcp_manager = None
        server._internal_manager = None
        server._tools_handler = None
        server._mcp_db_manager = None
        server.resolve_project_id.return_value = "proj-1"
        return server

    @pytest.fixture
    def client(self, mock_server: MagicMock) -> TestClient:
        app = FastAPI()
        router = create_mcp_router()
        app.include_router(router)

        async def override_server() -> MagicMock:
            return mock_server

        async def override_metrics() -> None:
            return None

        app.dependency_overrides[get_server] = override_server
        app.dependency_overrides[get_metrics_manager] = override_metrics
        return TestClient(app)

    # -----------------------------------------------------------------
    # POST /mcp/tools/embed
    # -----------------------------------------------------------------

    def test_embed_no_semantic_search(self, client: TestClient, mock_server: MagicMock) -> None:
        response = client.post("/api/mcp/tools/embed", json={"cwd": "/tmp/proj"})
        assert response.status_code == 200
        data = response.json()
        assert data["success"] is False
        assert "not configured" in data["error"]

    def test_embed_project_resolve_fail(self, client: TestClient, mock_server: MagicMock) -> None:
        mock_server.resolve_project_id.side_effect = ValueError("No project")

        response = client.post("/api/mcp/tools/embed", json={"cwd": "/tmp"})
        assert response.status_code == 200
        data = response.json()
        assert data["success"] is False
        assert "No project" in data["error"]

    def test_embed_success(self, client: TestClient, mock_server: MagicMock) -> None:
        semantic_search = MagicMock()
        semantic_search.embed_all_tools = AsyncMock(
            return_value={"tools_embedded": 5, "servers_processed": 2}
        )
        mock_server._tools_handler = MagicMock()
        mock_server._tools_handler._semantic_search = semantic_search

        response = client.post("/api/mcp/tools/embed", json={"cwd": "/tmp/proj", "force": True})
        assert response.status_code == 200
        data = response.json()
        assert data["success"] is True
        assert data["stats"]["tools_embedded"] == 5

    def test_embed_failure(self, client: TestClient, mock_server: MagicMock) -> None:
        semantic_search = MagicMock()
        semantic_search.embed_all_tools = AsyncMock(side_effect=RuntimeError("LLM down"))
        mock_server._tools_handler = MagicMock()
        mock_server._tools_handler._semantic_search = semantic_search

        response = client.post("/api/mcp/tools/embed", json={"cwd": "/tmp"})
        assert response.status_code == 200
        data = response.json()
        assert data["success"] is False
        assert "LLM down" in data["error"]

    def test_embed_tools_handler_no_semantic(
        self, client: TestClient, mock_server: MagicMock
    ) -> None:
        """tools_handler exists but _semantic_search is None."""
        mock_server._tools_handler = MagicMock()
        mock_server._tools_handler._semantic_search = None

        response = client.post("/api/mcp/tools/embed", json={"cwd": "/tmp"})
        assert response.status_code == 200
        data = response.json()
        assert data["success"] is False
        assert "not configured" in data["error"]

    def test_embed_general_exception(self, client: TestClient, mock_server: MagicMock) -> None:
        """Outer exception handler for embed_mcp_tools."""
        # Make request.json() work but resolve_project_id blow up with non-ValueError
        mock_server.resolve_project_id.side_effect = RuntimeError("catastrophic")

        response = client.post("/api/mcp/tools/embed", json={"cwd": "/tmp"})
        assert response.status_code == 200
        data = response.json()
        assert data["success"] is False
        assert "catastrophic" in data["error"]

    # -----------------------------------------------------------------
    # GET /mcp/status
    # -----------------------------------------------------------------

    def test_status_empty(self, client: TestClient) -> None:
        response = client.get("/api/mcp/status")
        assert response.status_code == 200
        data = response.json()
        assert data["success"] is True
        assert data["total_servers"] == 0
        assert data["connected_servers"] == 0
        assert data["cached_tools"] == 0

    def test_status_with_internal_servers(self, client: TestClient, mock_server: MagicMock) -> None:
        registry = MagicMock()
        registry.name = "gobby-tasks"
        registry.list_tools.return_value = [
            {"name": "t1"},
            {"name": "t2"},
        ]
        mock_server._internal_manager = MagicMock()
        mock_server._internal_manager.get_all_registries.return_value = [registry]

        response = client.get("/api/mcp/status")
        assert response.status_code == 200
        data = response.json()
        assert data["total_servers"] == 1
        assert data["connected_servers"] == 1
        assert data["cached_tools"] == 2
        assert data["server_health"]["gobby-tasks"]["state"] == "connected"
        assert data["server_health"]["gobby-tasks"]["health"] == "healthy"
        assert data["server_health"]["gobby-tasks"]["failures"] == 0

    def test_status_with_external_connected(
        self, client: TestClient, mock_server: MagicMock
    ) -> None:
        config = MagicMock()
        config.name = "github"
        config.id = "github-id"
        health = MagicMock()
        health.state.value = "connected"
        health.health.value = "healthy"
        health.consecutive_failures = 0

        mock_server.mcp_manager = MagicMock()
        mock_server.mcp_manager.server_configs = [config]
        mock_server.mcp_manager.health = {"github-id": health}
        mock_server.mcp_manager.connections = {"github-id": MagicMock()}

        response = client.get("/api/mcp/status")
        assert response.status_code == 200
        data = response.json()
        assert data["total_servers"] == 1
        assert data["connected_servers"] == 1
        assert data["server_health"]["github"]["state"] == "connected"

    def test_status_disconnected_external(self, client: TestClient, mock_server: MagicMock) -> None:
        config = MagicMock()
        config.name = "github"
        config.id = "github-id"
        health = MagicMock()
        health.state.value = "disconnected"
        health.health.value = "unhealthy"
        health.consecutive_failures = 3

        mock_server.mcp_manager = MagicMock()
        mock_server.mcp_manager.server_configs = [config]
        mock_server.mcp_manager.health = {"github-id": health}
        mock_server.mcp_manager.connections = {}  # Not connected

        response = client.get("/api/mcp/status")
        assert response.status_code == 200
        data = response.json()
        assert data["total_servers"] == 1
        assert data["connected_servers"] == 0
        assert data["server_health"]["github"]["failures"] == 3

    def test_status_failed_transport_is_not_reported_connected(
        self, client: TestClient, mock_server: MagicMock
    ) -> None:
        config = MCPServerConfig(
            name="failed-server",
            project_id="test-project",
            transport="http",
            url="http://localhost:8001",
        )
        manager = MCPClientManager(server_configs=[config])
        failed_connection = MagicMock()
        failed_connection.is_connected = False
        manager._connections[config.id] = failed_connection
        mock_server.mcp_manager = manager

        response = client.get("/api/mcp/status")

        assert response.status_code == 200
        data = response.json()
        assert data["total_servers"] == 1
        assert data["connected_servers"] == 0

    def test_status_reads_health_and_connection_by_server_id(
        self, client: TestClient, mock_server: MagicMock
    ) -> None:
        """The manager keys health and connections by config.id; status reports them by name."""
        config = MCPServerConfig(
            name="id-keyed-server",
            project_id="test-project",
            transport="http",
            url="http://localhost:8001",
        )
        manager = MCPClientManager(server_configs=[config])
        live_connection = MagicMock()
        live_connection.is_connected = True
        manager._connections[config.id] = live_connection
        manager.health[config.id] = MCPConnectionHealth(
            name=config.name,
            state=ConnectionState.CONNECTED,
            health=HealthState.HEALTHY,
            consecutive_failures=2,
        )
        mock_server.mcp_manager = manager

        response = client.get("/api/mcp/status")

        assert response.status_code == 200
        data = response.json()
        assert data["connected_servers"] == 1
        assert data["server_health"]["id-keyed-server"] == {
            "state": "connected",
            "health": "healthy",
            "failures": 2,
        }

    def test_status_reports_unknown_health_for_a_server_nothing_has_observed(
        self, client: TestClient, mock_server: MagicMock
    ) -> None:
        config = MCPServerConfig(
            name="never-connected",
            project_id="test-project",
            transport="http",
            url="http://localhost:8001",
        )
        manager = MCPClientManager(server_configs=[config])
        manager.health[config.id] = MCPConnectionHealth(
            name=config.name, state=ConnectionState.PENDING
        )
        mock_server.mcp_manager = manager

        response = client.get("/api/mcp/status")

        assert response.status_code == 200
        assert response.json()["server_health"]["never-connected"] == {
            "state": "pending",
            "health": "unknown",
            "failures": 0,
        }

    def test_status_external_no_health(self, client: TestClient, mock_server: MagicMock) -> None:
        """External server with no health data."""
        config = MagicMock()
        config.name = "unknown-server"

        mock_server.mcp_manager = MagicMock()
        mock_server.mcp_manager.server_configs = [config]
        mock_server.mcp_manager.health = {}  # No health for this server
        mock_server.mcp_manager.connections = {}

        response = client.get("/api/mcp/status")
        assert response.status_code == 200
        data = response.json()
        assert data["server_health"]["unknown-server"]["state"] == "unknown"
        assert data["server_health"]["unknown-server"]["health"] == "unknown"
        assert data["server_health"]["unknown-server"]["failures"] == 0

    def test_status_mixed_servers(self, client: TestClient, mock_server: MagicMock) -> None:
        """Internal and external servers together."""
        # Internal
        registry = MagicMock()
        registry.name = "gobby-tasks"
        registry.list_tools.return_value = [{"name": "t1"}]
        mock_server._internal_manager = MagicMock()
        mock_server._internal_manager.get_all_registries.return_value = [registry]

        # External
        ext_config = MagicMock()
        ext_config.name = "github"
        ext_config.id = "github-id"
        health = MagicMock()
        health.state.value = "connected"
        health.health.value = "healthy"
        health.consecutive_failures = 0
        mock_server.mcp_manager = MagicMock()
        mock_server.mcp_manager.server_configs = [ext_config]
        mock_server.mcp_manager.health = {"github-id": health}
        mock_server.mcp_manager.connections = {"github-id": MagicMock()}

        response = client.get("/api/mcp/status")
        assert response.status_code == 200
        data = response.json()
        assert data["total_servers"] == 2
        assert data["connected_servers"] == 2
        assert data["cached_tools"] == 1

    def test_status_error(self, client: TestClient, mock_server: MagicMock) -> None:
        mock_server._internal_manager = MagicMock()
        mock_server._internal_manager.get_all_registries.side_effect = RuntimeError("boom")

        response = client.get("/api/mcp/status")
        assert response.status_code == 200
        data = response.json()
        assert data["success"] is False

    # -----------------------------------------------------------------
    # POST /mcp/refresh
    # -----------------------------------------------------------------

    def test_refresh_no_db_manager(self, client: TestClient, mock_server: MagicMock) -> None:
        response = client.post("/api/mcp/refresh", json={"cwd": "/tmp"})
        assert response.status_code == 200
        data = response.json()
        assert data["success"] is False
        assert "not configured" in data["error"]

    def test_refresh_project_resolve_fail(self, client: TestClient, mock_server: MagicMock) -> None:
        response = client.post("/api/mcp/refresh", json={"scope": "project"})
        assert response.status_code == 400
        data = response.json()
        detail = data.get("detail", data)
        assert detail.get("error") == "project_scope_unresolved"

    def test_refresh_no_servers(self, client: TestClient, mock_server: MagicMock) -> None:
        mock_server._mcp_db_manager = MagicMock()
        mock_server._mcp_db_manager.db = MagicMock()

        response = client.post("/api/mcp/refresh", json={"cwd": "/tmp"})
        assert response.status_code == 200
        data = response.json()
        assert data["success"] is True
        assert data["stats"]["servers_processed"] == 0

    def test_refresh_internal_server_force_mode(
        self, client: TestClient, mock_server: MagicMock
    ) -> None:
        """Refresh internal server with force=True (all tools treated as new)."""
        mock_server._mcp_db_manager = MagicMock()
        mock_server._mcp_db_manager.db = MagicMock()

        # Internal registry
        registry = MagicMock()
        registry.name = "gobby-tasks"
        registry.list_tools.return_value = [
            {"name": "create_task", "description": "Create a task"},
            {"name": "list_tasks", "description": "List tasks"},
        ]
        registry.get_schema.return_value = {"type": "object", "properties": {}}

        mock_server._internal_manager = MagicMock()
        mock_server._internal_manager.get_all_registries.return_value = [registry]
        mock_server._internal_manager.is_internal.return_value = True
        mock_server._internal_manager.get_registry.return_value = registry

        # No semantic search (no embeddings)
        mock_server._tools_handler = None

        with (
            patch("gobby.mcp_proxy.schema_hash.SchemaHashManager") as MockSHM,
            patch("gobby.mcp_proxy.schema_hash.compute_schema_hash") as mock_hash,
        ):
            mock_shm_instance = MockSHM.return_value
            mock_shm_instance.cleanup_stale_hashes.return_value = 0
            mock_hash.return_value = "abc123"

            response = client.post(
                "/api/mcp/refresh",
                json={"cwd": "/tmp", "force": True},
            )

        assert response.status_code == 200
        data = response.json()
        assert data["success"] is True
        assert data["force"] is True
        stats = data["stats"]
        assert stats["servers_processed"] == 1
        assert stats["tools_new"] == 2
        assert stats["tools_changed"] == 0

        # Verify by_server
        assert "gobby-tasks" in stats["by_server"]
        assert stats["by_server"]["gobby-tasks"]["new"] == 2

    def test_refresh_internal_server_check_changes(
        self, client: TestClient, mock_server: MagicMock
    ) -> None:
        """Refresh internal server with force=False (schema change detection)."""
        mock_server._mcp_db_manager = MagicMock()
        mock_server._mcp_db_manager.db = MagicMock()

        registry = MagicMock()
        registry.name = "gobby-tasks"
        registry.list_tools.return_value = [
            {"name": "create_task", "description": "Create"},
            {"name": "unchanged_tool", "description": "Unchanged"},
        ]
        registry.get_schema.return_value = {"type": "object"}

        mock_server._internal_manager = MagicMock()
        mock_server._internal_manager.get_all_registries.return_value = [registry]
        mock_server._internal_manager.is_internal.return_value = True
        mock_server._internal_manager.get_registry.return_value = registry

        with (
            patch("gobby.mcp_proxy.schema_hash.SchemaHashManager") as MockSHM,
            patch("gobby.mcp_proxy.schema_hash.compute_schema_hash") as mock_hash,
        ):
            mock_shm_instance = MockSHM.return_value
            mock_shm_instance.check_tools_for_changes.return_value = {
                "new": ["create_task"],
                "changed": [],
                "unchanged": ["unchanged_tool"],
            }
            mock_shm_instance.cleanup_stale_hashes.return_value = 1
            mock_hash.return_value = "newhash"

            response = client.post(
                "/api/mcp/refresh",
                json={"cwd": "/tmp", "force": False},
            )

        assert response.status_code == 200
        data = response.json()
        assert data["success"] is True
        assert data["force"] is False
        stats = data["stats"]
        assert stats["tools_new"] == 1
        assert stats["tools_unchanged"] == 1
        assert stats["tools_removed"] == 1

    def test_refresh_with_server_filter(self, client: TestClient, mock_server: MagicMock) -> None:
        """Refresh only processes servers matching the filter."""
        mock_server._mcp_db_manager = MagicMock()
        mock_server._mcp_db_manager.db = MagicMock()

        # Two internal registries
        reg1 = MagicMock()
        reg1.name = "gobby-tasks"
        reg2 = MagicMock()
        reg2.name = "gobby-memory"

        mock_server._internal_manager = MagicMock()
        mock_server._internal_manager.get_all_registries.return_value = [reg1, reg2]
        mock_server._internal_manager.is_internal.return_value = True

        # Filter to only gobby-tasks
        reg1.list_tools.return_value = [{"name": "t1", "description": "Tool 1"}]
        reg1.get_schema.return_value = {}
        mock_server._internal_manager.get_registry.return_value = reg1

        with (
            patch("gobby.mcp_proxy.schema_hash.SchemaHashManager") as MockSHM,
            patch("gobby.mcp_proxy.schema_hash.compute_schema_hash"),
        ):
            mock_shm_instance = MockSHM.return_value
            mock_shm_instance.check_tools_for_changes.return_value = {
                "new": [],
                "changed": [],
                "unchanged": ["t1"],
            }
            mock_shm_instance.cleanup_stale_hashes.return_value = 0

            response = client.post(
                "/api/mcp/refresh",
                json={"cwd": "/tmp", "server": "gobby-tasks"},
            )

        assert response.status_code == 200
        data = response.json()
        stats = data["stats"]
        assert stats["servers_processed"] == 1
        assert "gobby-tasks" in stats["by_server"]
        assert "gobby-memory" not in stats["by_server"]

    def test_refresh_external_server(self, client: TestClient, mock_server: MagicMock) -> None:
        """Refresh processes external MCP servers."""
        mock_server._mcp_db_manager = MagicMock()
        mock_server._mcp_db_manager.db = MagicMock()

        ext_config = MagicMock()
        ext_config.name = "github-mcp"
        ext_config.id = "ext-github-1"
        ext_config.project_id = GLOBAL_PROJECT_ID
        ext_config.enabled = True
        ext_config.tools = []
        mock_server.mcp_manager = MagicMock()
        mock_server.mcp_manager.server_configs = [ext_config]

        async def list_tools(_server_id: str) -> dict[str, list[dict[str, object]]]:
            ext_config.tools = [{"name": "list_repos", "brief": "List GitHub repos"}]
            return {
                "github-mcp": [
                    {
                        "name": "list_repos",
                        "description": "List GitHub repos",
                        "inputSchema": {
                            "type": "object",
                            "properties": {"org": {"type": "string"}},
                        },
                    }
                ]
            }

        mock_server.mcp_manager.list_tools = AsyncMock(side_effect=list_tools)
        mock_server.mcp_manager.refresh_server = AsyncMock()

        with (
            patch("gobby.mcp_proxy.schema_hash.SchemaHashManager") as MockSHM,
            patch("gobby.mcp_proxy.schema_hash.compute_schema_hash") as mock_hash,
        ):
            mock_shm_instance = MockSHM.return_value
            mock_shm_instance.check_tools_for_changes.return_value = {
                "new": ["list_repos"],
                "changed": [],
                "unchanged": [],
            }
            mock_shm_instance.cleanup_stale_hashes.return_value = 0
            mock_hash.return_value = "hash123"

            response = client.post(
                "/api/mcp/refresh",
                json={"cwd": "/tmp"},
            )

        assert response.status_code == 200
        data = response.json()
        assert data["success"] is True
        assert data["stats"]["servers_processed"] == 1
        assert "ext-github-1" in data["stats"]["by_server"]
        mock_server.mcp_manager.refresh_server.assert_called()
        mock_server.mcp_manager.list_tools.assert_awaited_once_with("ext-github-1")

        inventory_response = client.get("/api/mcp/tools")

        assert inventory_response.status_code == 200
        assert inventory_response.json()["tools"]["github-mcp"] == [
            {"name": "list_repos", "brief": "List GitHub repos"}
        ]
        mock_server.mcp_manager.list_tools.assert_awaited_once_with("ext-github-1")

    def test_refresh_server_id_filter_loads_row_absent_from_manager(
        self, client: TestClient, mock_server: MagicMock
    ) -> None:
        """A server_id refresh reaches a DB row the manager has not loaded yet."""
        from gobby.storage.projects import GLOBAL_PROJECT_ID

        row = MagicMock()
        row.id = "row-1"
        row.name = "lightspeed"
        row.enabled = True
        row.project_id = GLOBAL_PROJECT_ID
        row.to_config.return_value = {
            "id": "row-1",
            "name": "lightspeed",
            "transport": "stdio",
            "command": "uvx",
            "args": [],
            "env": {},
            "enabled": True,
            "project_id": GLOBAL_PROJECT_ID,
        }
        mock_server._mcp_db_manager = MagicMock()
        mock_server._mcp_db_manager.get_server_by_id.return_value = row
        mock_server.mcp_manager = MagicMock()
        mock_server.mcp_manager.server_configs = []
        mock_server.mcp_manager.refresh_server = AsyncMock()
        mock_server.mcp_manager.get_server_config.return_value = None

        mock_server.mcp_manager.list_tools = AsyncMock(
            return_value={
                "lightspeed": [
                    {
                        "name": "listPets",
                        "description": "List pets",
                        "inputSchema": {"type": "object"},
                    }
                ]
            }
        )

        with (
            patch("gobby.mcp_proxy.schema_hash.SchemaHashManager") as MockSHM,
            patch("gobby.mcp_proxy.schema_hash.compute_schema_hash", return_value="h"),
        ):
            shm = MockSHM.return_value
            shm.check_tools_for_changes.return_value = {
                "new": ["listPets"],
                "changed": [],
                "unchanged": [],
            }
            shm.cleanup_stale_hashes.return_value = 0

            response = client.post("/api/mcp/refresh", json={"server_id": "row-1"})

        assert response.status_code == 200
        data = response.json()
        assert data["success"] is True
        assert data["stats"]["servers_processed"] == 1
        mock_server._mcp_db_manager.get_server_by_id.assert_called_once_with("row-1")
        mock_server.mcp_manager.refresh_server.assert_awaited_once_with("row-1")
        mock_server.mcp_manager.list_tools.assert_awaited_once_with("row-1")

    def test_refresh_name_filter_loads_row_absent_from_manager(
        self, client: TestClient, mock_server: MagicMock
    ) -> None:
        """A --server refresh finds a scoped DB row the manager has not loaded."""
        from gobby.storage.projects import GLOBAL_PROJECT_ID

        row = MagicMock()
        row.id = "row-2"
        row.name = "lightspeed"
        row.enabled = True
        row.project_id = GLOBAL_PROJECT_ID
        row.to_config.return_value = {
            "id": "row-2",
            "name": "lightspeed",
            "transport": "stdio",
            "command": "uvx",
            "args": [],
            "env": {},
            "enabled": True,
            "project_id": GLOBAL_PROJECT_ID,
        }
        mock_server._mcp_db_manager = MagicMock()
        mock_server._mcp_db_manager.get_server.return_value = row
        mock_server.mcp_manager = MagicMock()
        mock_server.mcp_manager.server_configs = []
        mock_server.mcp_manager.refresh_server = AsyncMock()
        mock_server.mcp_manager.get_server_config.return_value = None

        mock_server.mcp_manager.list_tools = AsyncMock(
            return_value={
                "lightspeed": [
                    {
                        "name": "listPets",
                        "description": "List pets",
                        "inputSchema": {"type": "object"},
                    }
                ]
            }
        )

        with (
            patch("gobby.mcp_proxy.schema_hash.SchemaHashManager") as MockSHM,
            patch("gobby.mcp_proxy.schema_hash.compute_schema_hash", return_value="h"),
        ):
            shm = MockSHM.return_value
            shm.check_tools_for_changes.return_value = {
                "new": ["listPets"],
                "changed": [],
                "unchanged": [],
            }
            shm.cleanup_stale_hashes.return_value = 0

            response = client.post("/api/mcp/refresh", json={"server": "lightspeed"})

        assert response.status_code == 200
        data = response.json()
        assert data["success"] is True
        assert data["stats"]["servers_processed"] == 1
        mock_server._mcp_db_manager.get_server.assert_called_once_with(
            "lightspeed", project_id=GLOBAL_PROJECT_ID
        )
        mock_server.mcp_manager.refresh_server.assert_awaited_once_with("row-2")
        mock_server.mcp_manager.list_tools.assert_awaited_once_with("row-2")

    def test_refresh_unknown_filter_returns_unknown_server_error(
        self, client: TestClient, mock_server: MagicMock
    ) -> None:
        """An explicit filter matching nothing anywhere is an error, not a silent zero."""
        mock_server._mcp_db_manager = MagicMock()
        mock_server._mcp_db_manager.get_server.return_value = None
        mock_server._mcp_db_manager.get_server_by_id.return_value = None
        mock_server.mcp_manager = MagicMock()
        mock_server.mcp_manager.server_configs = []

        response = client.post("/api/mcp/refresh", json={"server": "ghost"})

        assert response.status_code == 200
        data = response.json()
        assert data["success"] is False
        assert data["error_code"] == "unknown_server"
        assert "ghost" in data["error"]
        assert "global scope" in data["error"]

    def test_refresh_external_server_connection_error(
        self, client: TestClient, mock_server: MagicMock
    ) -> None:
        """External server connection failure records error in stats."""
        mock_server._mcp_db_manager = MagicMock()
        mock_server._mcp_db_manager.db = MagicMock()

        ext_config = MagicMock()
        ext_config.name = "broken-server"
        ext_config.enabled = True
        mock_server.mcp_manager = MagicMock()
        mock_server.mcp_manager.server_configs = [ext_config]
        mock_server.mcp_manager.list_tools = AsyncMock(side_effect=ConnectionError("refused"))

        with patch("gobby.mcp_proxy.schema_hash.SchemaHashManager"):
            response = client.post(
                "/api/mcp/refresh",
                json={"cwd": "/tmp"},
            )

        assert response.status_code == 200
        data = response.json()
        assert data["success"] is True
        assert "broken-server" in data["stats"]["by_server"]
        assert data["stats"]["by_server"]["broken-server"]["error"] == "refused"
        mock_server.mcp_manager.list_tools.assert_awaited_once_with("broken-server")

    def test_refresh_with_semantic_search_embeddings(
        self, client: TestClient, mock_server: MagicMock
    ) -> None:
        """Refresh generates embeddings for new/changed tools when semantic search available."""
        mock_server._mcp_db_manager = MagicMock()
        mock_server._mcp_db_manager.db = MagicMock()

        registry = MagicMock()
        registry.name = "gobby-tasks"
        registry.list_tools.return_value = [
            {"name": "new_tool", "description": "New tool"},
        ]
        registry.get_schema.return_value = {"type": "object"}

        mock_server._internal_manager = MagicMock()
        mock_server._internal_manager.get_all_registries.return_value = [registry]
        mock_server._internal_manager.is_internal.return_value = True
        mock_server._internal_manager.get_registry.return_value = registry

        # Set up semantic search
        semantic_search = MagicMock()
        semantic_search.embed_tool = AsyncMock()
        mock_server._tools_handler = MagicMock()
        mock_server._tools_handler._semantic_search = semantic_search

        with (
            patch("gobby.mcp_proxy.schema_hash.SchemaHashManager") as MockSHM,
            patch("gobby.mcp_proxy.schema_hash.compute_schema_hash") as mock_hash,
        ):
            mock_shm_instance = MockSHM.return_value
            mock_shm_instance.check_tools_for_changes.return_value = {
                "new": ["new_tool"],
                "changed": [],
                "unchanged": [],
            }
            mock_shm_instance.cleanup_stale_hashes.return_value = 0
            mock_hash.return_value = "newhash"

            response = client.post(
                "/api/mcp/refresh",
                json={"cwd": "/tmp"},
            )

        assert response.status_code == 200
        data = response.json()
        assert data["success"] is True
        assert data["stats"]["embeddings_generated"] == 1
        assert data["stats"]["by_server"]["gobby-tasks"]["embeddings"] == 1
        semantic_search.embed_tool.assert_called_once()

    def test_refresh_embedding_error_does_not_fail(
        self, client: TestClient, mock_server: MagicMock
    ) -> None:
        """Embedding failure is logged but doesn't fail the refresh."""
        mock_server._mcp_db_manager = MagicMock()
        mock_server._mcp_db_manager.db = MagicMock()

        registry = MagicMock()
        registry.name = "gobby-tasks"
        registry.list_tools.return_value = [
            {"name": "tool1", "description": "Tool"},
        ]
        registry.get_schema.return_value = {}

        mock_server._internal_manager = MagicMock()
        mock_server._internal_manager.get_all_registries.return_value = [registry]
        mock_server._internal_manager.is_internal.return_value = True
        mock_server._internal_manager.get_registry.return_value = registry

        semantic_search = MagicMock()
        semantic_search.embed_tool = AsyncMock(side_effect=RuntimeError("embed failed"))
        mock_server._tools_handler = MagicMock()
        mock_server._tools_handler._semantic_search = semantic_search

        with (
            patch("gobby.mcp_proxy.schema_hash.SchemaHashManager") as MockSHM,
            patch("gobby.mcp_proxy.schema_hash.compute_schema_hash"),
        ):
            mock_shm_instance = MockSHM.return_value
            mock_shm_instance.check_tools_for_changes.return_value = {
                "new": ["tool1"],
                "changed": [],
                "unchanged": [],
            }
            mock_shm_instance.cleanup_stale_hashes.return_value = 0

            response = client.post(
                "/api/mcp/refresh",
                json={"cwd": "/tmp"},
            )

        assert response.status_code == 200
        data = response.json()
        assert data["success"] is True
        # Embedding failed - should be 0
        assert data["stats"]["embeddings_generated"] == 0

    def test_refresh_changed_tools_schema_update(
        self, client: TestClient, mock_server: MagicMock
    ) -> None:
        """Changed tools get schema hash updated."""
        mock_server._mcp_db_manager = MagicMock()
        mock_server._mcp_db_manager.db = MagicMock()

        registry = MagicMock()
        registry.name = "gobby-tasks"
        registry.list_tools.return_value = [
            {"name": "changed_tool", "description": "Changed"},
            {"name": "same_tool", "description": "Same"},
        ]
        registry.get_schema.return_value = {"type": "object"}

        mock_server._internal_manager = MagicMock()
        mock_server._internal_manager.get_all_registries.return_value = [registry]
        mock_server._internal_manager.is_internal.return_value = True
        mock_server._internal_manager.get_registry.return_value = registry

        with (
            patch("gobby.mcp_proxy.schema_hash.SchemaHashManager") as MockSHM,
            patch("gobby.mcp_proxy.schema_hash.compute_schema_hash") as mock_hash,
        ):
            mock_shm_instance = MockSHM.return_value
            mock_shm_instance.check_tools_for_changes.return_value = {
                "new": [],
                "changed": ["changed_tool"],
                "unchanged": ["same_tool"],
            }
            mock_shm_instance.cleanup_stale_hashes.return_value = 0
            mock_hash.return_value = "changed_hash"

            response = client.post(
                "/api/mcp/refresh",
                json={"cwd": "/tmp"},
            )

        assert response.status_code == 200
        data = response.json()
        stats = data["stats"]
        assert stats["tools_changed"] == 1
        assert stats["tools_unchanged"] == 1

        # Verify store_hash was called for changed tool
        mock_shm_instance.store_hash.assert_called_once()
        # Verify update_verification_time was called for unchanged tool
        mock_shm_instance.update_verification_time.assert_called_once()

    def test_refresh_server_processing_error(
        self, client: TestClient, mock_server: MagicMock
    ) -> None:
        """Exception while processing a specific server records error in stats."""
        mock_server._mcp_db_manager = MagicMock()
        mock_server._mcp_db_manager.db = MagicMock()

        registry = MagicMock()
        registry.name = "broken-registry"
        mock_server._internal_manager = MagicMock()
        mock_server._internal_manager.get_all_registries.return_value = [registry]
        mock_server._internal_manager.is_internal.return_value = True
        mock_server._internal_manager.get_registry.return_value = registry
        registry.list_tools.side_effect = RuntimeError("registry boom")

        with patch("gobby.mcp_proxy.schema_hash.SchemaHashManager"):
            response = client.post(
                "/api/mcp/refresh",
                json={"cwd": "/tmp"},
            )

        assert response.status_code == 200
        data = response.json()
        assert data["success"] is True
        assert "broken-registry" in data["stats"]["by_server"]
        assert "error" in data["stats"]["by_server"]["broken-registry"]

    def test_refresh_general_exception(self, client: TestClient, mock_server: MagicMock) -> None:
        """Outer exception handler."""
        mock_server._mcp_db_manager = MagicMock()
        mock_server._mcp_db_manager.db = MagicMock()
        mock_server._internal_manager = MagicMock()
        mock_server._internal_manager.get_all_registries.side_effect = RuntimeError(
            "registry error"
        )

        response = client.post("/api/mcp/refresh", json={"cwd": "/tmp"})
        assert response.status_code == 200
        data = response.json()
        assert data["success"] is False
        assert "registry error" in data["error"]

    def test_refresh_external_disabled_servers_skipped(
        self, client: TestClient, mock_server: MagicMock
    ) -> None:
        """Disabled external servers are skipped during refresh."""
        mock_server._mcp_db_manager = MagicMock()
        mock_server._mcp_db_manager.db = MagicMock()

        ext_config = MagicMock()
        ext_config.name = "disabled-server"
        ext_config.enabled = False
        mock_server.mcp_manager = MagicMock()
        mock_server.mcp_manager.server_configs = [ext_config]

        with patch("gobby.mcp_proxy.schema_hash.SchemaHashManager"):
            response = client.post(
                "/api/mcp/refresh",
                json={"cwd": "/tmp"},
            )

        assert response.status_code == 200
        data = response.json()
        assert data["stats"]["servers_processed"] == 0

    def test_refresh_external_tool_with_model_dump_schema(
        self, client: TestClient, mock_server: MagicMock
    ) -> None:
        """External tool with inputSchema that has model_dump()."""
        mock_server._mcp_db_manager = MagicMock()
        mock_server._mcp_db_manager.db = MagicMock()

        ext_config = MagicMock()
        ext_config.name = "ext-server"
        ext_config.enabled = True
        mock_server.mcp_manager = MagicMock()
        mock_server.mcp_manager.server_configs = [ext_config]

        # Tool with inputSchema that has model_dump
        mock_tool = MagicMock()
        mock_tool.name = "tool_with_pydantic_schema"
        mock_tool.description = "Has pydantic schema"
        mock_input_schema = MagicMock()
        mock_input_schema.model_dump.return_value = {
            "type": "object",
            "properties": {"x": {"type": "string"}},
        }
        mock_tool.input_schema = mock_input_schema
        mock_server._mcp_db_manager.get_cached_tools.return_value = [mock_tool]

        with (
            patch("gobby.mcp_proxy.schema_hash.SchemaHashManager") as MockSHM,
            patch("gobby.mcp_proxy.schema_hash.compute_schema_hash") as mock_hash,
        ):
            mock_shm_instance = MockSHM.return_value
            mock_shm_instance.check_tools_for_changes.return_value = {
                "new": ["tool_with_pydantic_schema"],
                "changed": [],
                "unchanged": [],
            }
            mock_shm_instance.cleanup_stale_hashes.return_value = 0
            mock_hash.return_value = "schema_hash"

            response = client.post(
                "/api/mcp/refresh",
                json={"cwd": "/tmp"},
            )

        assert response.status_code == 200
        data = response.json()
        assert data["success"] is True
        assert data["stats"]["tools_new"] == 1

    def test_refresh_external_tool_with_dict_schema(
        self, client: TestClient, mock_server: MagicMock
    ) -> None:
        """External tool with inputSchema that is a plain dict."""
        mock_server._mcp_db_manager = MagicMock()
        mock_server._mcp_db_manager.db = MagicMock()

        ext_config = MagicMock()
        ext_config.name = "ext-server"
        ext_config.enabled = True
        mock_server.mcp_manager = MagicMock()
        mock_server.mcp_manager.server_configs = [ext_config]

        mock_tool = MagicMock()
        mock_tool.name = "tool_with_dict_schema"
        mock_tool.description = "Has dict schema"
        # inputSchema is a plain dict (no model_dump)
        mock_tool.input_schema = {"type": "object", "properties": {}}
        mock_server._mcp_db_manager.get_cached_tools.return_value = [mock_tool]

        with (
            patch("gobby.mcp_proxy.schema_hash.SchemaHashManager") as MockSHM,
            patch("gobby.mcp_proxy.schema_hash.compute_schema_hash") as mock_hash,
        ):
            mock_shm_instance = MockSHM.return_value
            mock_shm_instance.check_tools_for_changes.return_value = {
                "new": [],
                "changed": [],
                "unchanged": ["tool_with_dict_schema"],
            }
            mock_shm_instance.cleanup_stale_hashes.return_value = 0
            mock_hash.return_value = "dict_hash"

            response = client.post(
                "/api/mcp/refresh",
                json={"cwd": "/tmp"},
            )

        assert response.status_code == 200
        data = response.json()
        assert data["success"] is True
        assert data["stats"]["tools_unchanged"] == 1


def _demo_template() -> dict[str, Any]:
    return {
        "name": "demo",
        "description": "Demo MCP template",
        "version": 1,
        "transport": "stdio",
        "command": "uvx",
        "args": ["demo"],
        "params": [
            {"name": "region", "env": "REGION", "required": True},
            {
                "name": "mode",
                "env": "MODE",
                "required": False,
                "choices": ["fast", "slow"],
            },
            {"name": "tag", "arg_flag": "--tag", "required": False},
        ],
    }


def _mcp_app(http_server: Any) -> FastAPI:
    app = FastAPI()
    app.include_router(create_mcp_router())

    async def override_server() -> Any:
        return http_server

    app.dependency_overrides[get_server] = override_server
    app.dependency_overrides[get_metrics_manager] = lambda: None
    return app


def _http_server_for(manager: Any) -> MagicMock:
    server = MagicMock()
    server.mcp_manager = manager
    server._internal_manager = None
    server._tools_handler = None
    server._mcp_db_manager = getattr(manager, "mcp_db_manager", None)
    server.session_manager = None
    server.config = MagicMock()
    server.llm_service = None
    server.tool_proxy = None
    server.services = MagicMock()
    server.services.websocket_server = None
    server.services.database = getattr(getattr(manager, "mcp_db_manager", None), "db", None)
    return server


async def _add_templated_instance(
    temp_db: HubDatabase,
    project_id: str,
    *,
    values: dict[str, str] | None = None,
    name: str = "demo-instance",
) -> tuple[MCPClientManager, dict[str, Any]]:
    storage = LocalMCPManager(temp_db)
    storage.upsert_template(
        name="demo",
        project_id=project_id,
        owner="user",
        definition=_demo_template(),
        enabled=True,
    )
    manager = MCPClientManager(
        server_configs=[],
        project_id=project_id,
        mcp_db_manager=storage,
        lazy_connect=True,
    )
    service = ServerManagementService(manager, config_manager=MagicMock())
    added = await service.add_server(
        name,
        template="demo",
        values=values or {"region": "us", "mode": "fast", "tag": "alpha"},
        scope="project",
        project_id=project_id,
        enabled=False,
    )
    assert added["success"] is True
    return manager, added


def _detail(response: Any) -> dict[str, Any]:
    payload = response.json()
    if isinstance(payload, dict) and isinstance(payload.get("detail"), dict):
        return cast(dict[str, Any], payload["detail"])
    return cast(dict[str, Any], payload if isinstance(payload, dict) else {})


def _storage(manager: MCPClientManager) -> LocalMCPManager:
    db = manager.mcp_db_manager
    assert isinstance(db, LocalMCPManager)
    return db


def _template_values(row: Any) -> dict[str, Any]:
    values = getattr(row, "template_values", None)
    assert isinstance(values, dict)
    return values


@pytest.mark.asyncio
async def test_stdio_server_listing_preserves_scoped_template_catalog(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
) -> None:
    project_id = sample_project["id"]
    storage = LocalMCPManager(temp_db)
    for scope, description in [
        (GLOBAL_PROJECT_ID, "Global template"),
        (project_id, "Project override"),
    ]:
        storage.upsert_template(
            name="catalog-demo",
            project_id=scope,
            owner="user",
            definition={**_demo_template(), "description": description},
            enabled=False,
        )
    manager = MCPClientManager(
        server_configs=[],
        project_id=project_id,
        mcp_db_manager=storage,
        lazy_connect=True,
    )
    client = TestClient(_mcp_app(_http_server_for(manager)))
    for query, description in [
        ({"project_id": project_id}, "Project override"),
        ({"scope": "global"}, "Global template"),
    ]:
        response = client.get("/api/mcp/servers", params=query)
        assert response.status_code == 200
        result = response.json()
        templates = result["templates"]
        template = next(row for row in templates if row["name"] == "catalog-demo")
        assert template["description"] == description
        assert template["params"]
        assert len([row for row in templates if row["name"] == "catalog-demo"]) == 1
        assert result["servers"] == []


def test_project_scope_precedence_and_web_legacy_payload(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
) -> None:
    project_id = sample_project["id"]
    manager = MCPClientManager(
        server_configs=[],
        project_id=project_id,
        mcp_db_manager=LocalMCPManager(temp_db),
        lazy_connect=True,
    )
    server = _http_server_for(manager)
    client = TestClient(_mcp_app(server))

    web = client.post(
        "/api/mcp/servers",
        json={
            "name": "web-tab",
            "transport": "http",
            "url": "https://web.example.test/mcp",
            "command": None,
            "args": None,
            "env": {},
            "enabled": False,
            "project_id": "",
        },
    )
    web_body = web.json()
    assert web.status_code == 200
    assert web_body["success"] is True
    listed = client.get("/api/mcp/servers")
    servers = listed.json()["servers"]
    web_row = next(row for row in servers if row["name"] == "web-tab")
    assert web_row["scope"] == "global"
    assert web_row["project_id"] == GLOBAL_PROJECT_ID
    assert "id" in web_row
    assert "missing_secrets" in web_row

    scoped = client.post(
        "/api/mcp/servers",
        json={
            "name": "project-tab",
            "transport": "http",
            "url": "https://project.example.test/mcp",
            "enabled": False,
            "project_id": project_id,
        },
    )
    assert scoped.json()["success"] is True
    assert scoped.json()["scope"] == "project"

    missing = client.post(
        "/api/mcp/servers",
        json={
            "name": "missing-project",
            "transport": "http",
            "url": "https://x.example.test/mcp",
            "enabled": False,
            "scope": "project",
        },
    )
    assert missing.status_code == 400
    assert _detail(missing)["error"] == "project_scope_unresolved"

    unknown = client.post(
        "/api/mcp/servers",
        json={
            "name": "unknown-project",
            "transport": "http",
            "url": "https://x.example.test/mcp",
            "enabled": False,
            "project_id": "00000000-0000-4000-8000-000000000099",
        },
    )
    assert unknown.status_code == 400
    assert _detail(unknown)["error"] == "project_scope_unresolved"


def test_import_mcp_server_respects_project_and_global_scope(
    sample_project: dict[str, Any],
) -> None:
    project_id = sample_project["id"]
    importer = MagicMock()
    importer.import_from_project = AsyncMock(
        return_value={"success": True, "imported": ["context7"], "project_id": project_id}
    )
    server = MagicMock()
    server.mcp_manager = MagicMock()
    server.config = MagicMock()
    server.llm_service = None
    server.services.database = MagicMock()
    server.services.websocket_server = None
    server.session_manager = None
    client = TestClient(_mcp_app(server))

    with patch(
        "gobby.mcp_proxy.importer.MCPServerImporter",
        return_value=importer,
    ) as importer_cls:
        project = client.post(
            "/api/mcp/servers/import",
            json={"from_project": "other", "project_id": project_id},
        )
        global_scope = client.post(
            "/api/mcp/servers/import",
            json={"from_project": "other", "scope": "global"},
        )

    assert project.json()["success"] is True
    assert global_scope.json()["success"] is True
    assert importer.import_from_project.await_count == 2
    assert importer_cls.call_args_list[0].kwargs["current_project_id"] == project_id
    assert importer_cls.call_args_list[1].kwargs["current_project_id"] == GLOBAL_PROJECT_ID


@pytest.mark.asyncio
async def test_update_mcp_server_preserves_identity_and_rejects_template_owned_fields(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
) -> None:
    project_id = sample_project["id"]
    manager, added = await _add_templated_instance(temp_db, project_id)
    server_id = added["id"]
    storage = _storage(manager)
    client = TestClient(_mcp_app(_http_server_for(manager)))

    owned = client.patch(
        "/api/mcp/servers/demo-instance",
        json={
            "command": "npx",
            "project_id": project_id,
            "values": {"region": "eu"},
        },
    )
    assert owned.status_code == 400
    detail = _detail(owned)
    assert detail["error"] == "template_owned_fields"
    fields = detail.get("fields") or detail.get("template_owned_fields") or []
    assert "command" in fields

    updated = client.patch(
        "/api/mcp/servers/demo-instance",
        json={"values": {"region": "eu"}, "project_id": project_id},
    )
    assert updated.status_code == 200
    body = updated.json()
    assert body["success"] is True
    assert body.get("id") == server_id
    row = storage.get_server("demo-instance", project_id)
    assert row is not None
    assert row.id == server_id
    assert str(row.project_id) == project_id
    assert row.template == "demo"
    assert _template_values(row)["region"] == "eu"
    assert row.command == "uvx"
    refreshed = storage.refresh_template_instances(
        lambda _template, server: {
            "transport": server.transport,
            "url": server.url,
            "command": server.command,
            "args": server.args,
            "env": server.env,
            "headers": server.headers,
            "connect_timeout": server.connect_timeout,
            "runtime_hook": server.runtime_hook,
        },
        server_id=server_id,
    )
    assert refreshed["refreshed"] == 1
    after = storage.get_server_by_id(server_id)
    assert after is not None
    assert after.command == "uvx"
    assert after.env is not None
    assert after.env["REGION"] == "eu"


@pytest.mark.asyncio
async def test_update_mcp_server_merges_values_and_null_removes_parameter(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
) -> None:
    project_id = sample_project["id"]
    manager, _added = await _add_templated_instance(temp_db, project_id)
    storage = _storage(manager)
    client = TestClient(_mcp_app(_http_server_for(manager)))

    merged = client.patch(
        "/api/mcp/servers/demo-instance",
        json={"values": {"region": "eu"}, "project_id": project_id},
    )
    assert merged.status_code == 200
    row = storage.get_server("demo-instance", project_id)
    assert row is not None
    assert _template_values(row)["region"] == "eu"
    assert _template_values(row)["mode"] == "fast"
    assert row.env is not None
    assert row.env["REGION"] == "eu"
    assert row.env["MODE"] == "fast"

    removed = client.patch(
        "/api/mcp/servers/demo-instance",
        json={"values": {"tag": None}, "project_id": project_id},
    )
    assert removed.status_code == 200
    row = storage.get_server("demo-instance", project_id)
    assert row is not None
    assert "tag" not in _template_values(row)
    assert "--tag" not in (row.args or [])

    invalid = client.patch(
        "/api/mcp/servers/demo-instance",
        json={"values": {"mode": "invalid"}, "project_id": project_id},
    )
    assert invalid.status_code == 400
    assert _detail(invalid)["error"] == "template_values_invalid"
    row = storage.get_server("demo-instance", project_id)
    assert row is not None
    assert _template_values(row)["mode"] == "fast"


@pytest.mark.asyncio
async def test_project_scoped_mutations_never_fall_back_to_global(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
) -> None:
    project_id = sample_project["id"]
    storage = LocalMCPManager(temp_db)
    manager = MCPClientManager(
        server_configs=[],
        project_id=project_id,
        mcp_db_manager=storage,
        lazy_connect=True,
    )
    service = ServerManagementService(manager, config_manager=MagicMock())
    added = await service.add_server(
        "only-global",
        "http",
        url="https://global.example.test/mcp",
        enabled=False,
        scope="global",
        project_id=project_id,
    )
    assert added["success"] is True
    global_id = added["id"]
    client = TestClient(_mcp_app(_http_server_for(manager)))

    patched = client.patch(
        "/api/mcp/servers/only-global",
        json={"description": "nope", "project_id": project_id},
    )
    deleted = client.delete(
        "/api/mcp/servers/only-global",
        params={"project_id": project_id},
    )
    enabled = client.patch(
        "/api/mcp/servers/only-global",
        json={"enabled": True, "project_id": project_id},
    )
    for response in (patched, deleted, enabled):
        assert response.status_code == 404
        assert storage.get_server_by_id(global_id) is not None

    ok = client.patch(
        "/api/mcp/servers/only-global",
        json={"description": "global-ok", "scope": "global"},
    )
    assert ok.status_code == 200
    row = storage.get_server("only-global", GLOBAL_PROJECT_ID)
    assert row is not None
    assert row.description == "global-ok"


def test_refresh_preserves_schema_hash_and_embedding_pipeline(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
) -> None:
    project_id = sample_project["id"]
    storage = LocalMCPManager(temp_db)
    row = storage.insert_server(
        name="github",
        transport="http",
        project_id=project_id,
        url="https://project.example.test/mcp",
    )
    assert row is not None
    server_id = row.id

    old_schema = {"type": "object", "properties": {"q": {"type": "string"}}}
    new_schema = {
        "type": "object",
        "properties": {"q": {"type": "string"}, "page": {"type": "integer"}},
    }
    storage.cache_tools(
        server_id,
        [
            {"name": "list_repos", "description": "List repos", "inputSchema": old_schema},
            {"name": "old_tool", "description": "Dropped", "inputSchema": {"type": "object"}},
        ],
    )
    before_ids = {tool.name: tool.id for tool in storage.get_cached_tools(server_id)}

    hashes = SchemaHashManager(db=temp_db)
    hashes.store_hash(
        server_name="github",
        tool_name="list_repos",
        project_id=project_id,
        schema_hash=compute_schema_hash(old_schema, description="List repos"),
    )
    hashes.store_hash(
        server_name="github",
        tool_name="old_tool",
        project_id=project_id,
        schema_hash=compute_schema_hash({"type": "object"}, description="Dropped"),
    )

    config = MCPServerConfig(
        name="github",
        project_id=project_id,
        transport="http",
        url="https://project.example.test/mcp",
        id=server_id,
        enabled=True,
    )
    manager = MagicMock()
    manager.server_configs = [config]
    manager.get_server_config.return_value = config
    manager.mcp_db_manager = storage

    def rediscover(refreshed_id: str) -> None:
        storage.cache_tools(
            refreshed_id,
            [
                {"name": "list_repos", "description": "List repos", "inputSchema": new_schema},
                {
                    "name": "get_repo",
                    "description": "Get one repo",
                    "inputSchema": {"type": "object"},
                },
            ],
        )

    manager.refresh_server = AsyncMock(side_effect=rediscover)
    embedded: list[dict[str, Any]] = []

    async def record_embed(**kwargs: Any) -> None:
        embedded.append(kwargs)

    semantic = MagicMock()
    semantic.embed_tool = AsyncMock(side_effect=record_embed)
    server = _http_server_for(manager)
    server._tools_handler = MagicMock()
    server._tools_handler._semantic_search = semantic
    client = TestClient(_mcp_app(server))

    response = client.post(
        "/api/mcp/refresh",
        json={"server": "github", "project_id": project_id},
    )

    assert response.status_code == 200
    body = response.json()
    assert body["success"] is True
    entry = body["stats"]["by_server"][server_id]
    assert entry["name"] == "github"
    assert entry["scope"] == "project"
    assert entry["new"] == 1
    assert entry["changed"] == 1
    assert entry["unchanged"] == 0
    assert entry["removed"] == 1
    assert entry["embeddings"] == 2

    stored = {
        record.tool_name: record.schema_hash
        for record in hashes.get_hashes_for_server("github", project_id)
    }
    assert set(stored) == {"list_repos", "get_repo"}
    assert stored["list_repos"] == compute_schema_hash(new_schema, description="List repos")

    tombstoned = {
        str(change_row["source_id"])
        for change_row in temp_db.fetchall(
            "SELECT source_id FROM embedding_projection_changes "
            "WHERE source_kind = 'tool' AND is_tombstone = TRUE",
        )
    }
    assert before_ids["old_tool"] in tombstoned

    after_ids = {tool.name: tool.id for tool in storage.get_cached_tools(server_id)}
    calls = {call_kwargs["name"]: call_kwargs for call_kwargs in embedded}
    assert set(calls) == {"list_repos", "get_repo"}
    assert calls["list_repos"]["tool_id"] == after_ids["list_repos"]
    assert calls["get_repo"]["tool_id"] == after_ids["get_repo"]
    for call_kwargs in embedded:
        assert call_kwargs["server_id"] == server_id
        assert call_kwargs["project_id"] == project_id
        assert call_kwargs["server_name"] == "github"


class _RecordingVectorStore:
    """In-memory vector store: refresh-route upserts are visible to search."""

    def __init__(self) -> None:
        self.points: dict[str, tuple[list[float], dict[str, Any]]] = {}

    async def ensure_collection(
        self, name: str, dim: int, recreate_on_mismatch: bool = False
    ) -> None:
        return None

    async def get_collection_dimension(self, name: str) -> int | None:
        return None

    async def upsert(
        self,
        memory_id: str,
        embedding: list[float],
        payload: dict[str, Any],
        collection_name: str | None = None,
    ) -> None:
        self.points[memory_id] = (embedding, payload)

    async def delete(self, *, filters: Any, collection_name: str | None = None) -> None:
        from qdrant_client.local.payload_filters import check_filter

        for point_id, (_embedding, payload) in list(self.points.items()):
            if check_filter(filters, payload, point_id, {}):
                self.points.pop(point_id)

    async def search_with_payload(
        self,
        query_embedding: list[float],
        limit: int,
        filters: Any = None,
        collection_name: str | None = None,
    ) -> list[tuple[str, float, dict[str, Any]]]:
        matches = []
        from qdrant_client.local.payload_filters import check_filter
        from qdrant_client.models import Filter

        for point_id, (_embedding, payload) in self.points.items():
            if isinstance(filters, Filter):
                if check_filter(filters, payload, point_id, {}):
                    matches.append((point_id, 0.9, payload))
                continue
            if filters and any(
                str(payload.get(key)) != str(value) for key, value in filters.items()
            ):
                continue
            matches.append((point_id, 0.9, payload))
        return matches[:limit]


def test_refresh_embeddings_carry_scoped_server_identity(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
) -> None:
    project_id = sample_project["id"]
    storage = LocalMCPManager(temp_db)
    row = storage.insert_server(
        name="github",
        transport="http",
        project_id=project_id,
        url="https://project.example.test/mcp",
    )
    assert row is not None
    server_id = row.id
    storage.cache_tools(
        server_id,
        [{"name": "list_repos", "description": "List repos", "inputSchema": {"type": "object"}}],
    )

    config = MCPServerConfig(
        name="github",
        project_id=project_id,
        transport="http",
        url="https://project.example.test/mcp",
        id=server_id,
        enabled=True,
    )
    manager = MagicMock()
    manager.server_configs = [config]
    manager.refresh_server = AsyncMock()
    manager.get_server_config.return_value = config
    manager.mcp_db_manager = storage

    vector_store = _RecordingVectorStore()
    vector_store.points["foreign-tool"] = (
        [0.5] * DEFAULT_EMBEDDING_DIM,
        {
            "server_name": "github",
            "tool_name": "foreign_tool",
            "description": "Another project's tool",
            "project_id": "someone-elses-project",
            "server_id": "someone-elses-server",
        },
    )
    semantic = SemanticToolSearch(
        temp_db,
        embedding_api_key="sk-test",
        vector_store=cast(Any, vector_store),
    )
    server = _http_server_for(manager)
    server._tools_handler = MagicMock()
    server._tools_handler._semantic_search = semantic
    client = TestClient(_mcp_app(server))

    with patch.object(
        SemanticToolSearch,
        "embed_text",
        new=AsyncMock(return_value=[0.5] * DEFAULT_EMBEDDING_DIM),
    ):
        response = client.post(
            "/api/mcp/refresh",
            json={"server": "github", "project_id": project_id, "force": True},
        )
        assert response.status_code == 200
        assert response.json()["success"] is True

        cached = {tool.name: tool.id for tool in storage.get_cached_tools(server_id)}
        from gobby.mcp_proxy.semantic_search import tool_embedding_id

        canonical_id = tool_embedding_id(server_id, "list_repos")
        _embedding, payload = vector_store.points[canonical_id]
        assert payload["source_id"] == cached["list_repos"]
        assert payload["server_id"] == server_id
        assert payload["server_name"] == "github"
        assert payload["project_id"] == project_id

        results = asyncio.run(
            semantic.search_tools(query="repos", project_id=project_id, mcp_manager=manager)
        )

    assert [result.tool_id for result in results] == [canonical_id]
    assert results[0].server_name == "github"
    assert results[0].tool_name == "list_repos"


@pytest.mark.asyncio
async def test_concurrent_patches_and_delete_serialize_under_per_id_lock(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
) -> None:
    project_id = sample_project["id"]
    manager, added = await _add_templated_instance(temp_db, project_id)
    storage = _storage(manager)
    server_id = added["id"]
    app = _mcp_app(_http_server_for(manager))
    transport = ASGITransport(app=app)
    orig_patch = server_registry_mod._update_server_patch
    orig_remove = server_registry_mod.remove_server

    async def _race(count: int, left: Any, right: Any) -> tuple[Any, Any]:
        barrier = asyncio.Barrier(count)

        async def gated_patch(
            mgr: Any,
            sid: str,
            patch: Any,
            project_id: str | None = None,
        ) -> dict[str, Any]:
            await barrier.wait()
            return await orig_patch(mgr, sid, patch, project_id)

        async def gated_remove(mgr: Any, sid: str, project_id: str | None = None) -> dict[str, Any]:
            await barrier.wait()
            return await orig_remove(mgr, sid, project_id)

        with (
            patch.object(server_registry_mod, "_update_server_patch", gated_patch),
            patch.object(server_registry_mod, "remove_server", gated_remove),
        ):
            return await asyncio.gather(left, right)

    async with AsyncClient(transport=transport, base_url="http://test") as client:
        first, second = await _race(
            2,
            client.patch(
                "/api/mcp/servers/demo-instance",
                json={"values": {"region": "eu"}, "project_id": project_id},
            ),
            client.patch(
                "/api/mcp/servers/demo-instance",
                json={"values": {"mode": "slow"}, "project_id": project_id},
            ),
        )
        assert first.status_code == 200
        assert second.status_code == 200
        row = storage.get_server_by_id(server_id)
        assert row is not None
        assert _template_values(row)["region"] == "eu"
        assert _template_values(row)["mode"] == "slow"

        null_resp, other_resp = await _race(
            2,
            client.patch(
                "/api/mcp/servers/demo-instance",
                json={"values": {"tag": None}, "project_id": project_id},
            ),
            client.patch(
                "/api/mcp/servers/demo-instance",
                json={"values": {"region": "ap"}, "project_id": project_id},
            ),
        )
        assert null_resp.status_code == 200
        assert other_resp.status_code == 200
        row = storage.get_server_by_id(server_id)
        assert row is not None
        assert "tag" not in _template_values(row)
        assert _template_values(row)["region"] == "ap"
        assert _template_values(row)["mode"] == "slow"

        patch_task, delete_task = await _race(
            2,
            client.patch(
                "/api/mcp/servers/demo-instance",
                json={"values": {"mode": "fast"}, "project_id": project_id},
            ),
            client.delete(
                "/api/mcp/servers/demo-instance",
                params={"project_id": project_id},
            ),
        )
        assert delete_task.status_code in {200, 404}
        assert patch_task.status_code in {200, 404}
        if patch_task.status_code == 404:
            assert _detail(patch_task).get("success") is False
        assert storage.get_server("demo-instance", project_id) is None
        assert storage.get_server_by_id(server_id) is None


def test_listing_masks_template_values_and_ignores_name_keyed_health(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
) -> None:
    from gobby.mcp_proxy.models import ConnectionState, MCPConnectionHealth

    storage = LocalMCPManager(temp_db)
    template = storage.upsert_template(
        name="demo",
        project_id=GLOBAL_PROJECT_ID,
        owner="gobby",
        definition={
            "transport": "http",
            "url": "https://demo.example.test/mcp",
            "enabled": True,
            "params": [
                {"name": "api_name", "env": "API_NAME", "required": True},
                {
                    "name": "token",
                    "env": "DEMO_TOKEN",
                    "required": True,
                    "secret": True,
                    "default_secret": "demo_token",
                },
            ],
        },
    )
    storage.upsert(
        name="demo",
        transport="http",
        url="https://demo.example.test/mcp",
        env={"API_NAME": "pets", "DEMO_TOKEN": "$secret:demo_token"},
        project_id=GLOBAL_PROJECT_ID,
        template_id=template.id,
        template_values={"api_name": "pets", "token": "$secret:demo_token"},
    )
    manager = MCPClientManager(
        project_id=sample_project["id"],
        mcp_db_manager=storage,
        lazy_connect=True,
    )
    config = next(c for c in manager.server_configs if c.name == "demo")
    manager.health.pop(config.id, None)
    manager.health[config.name] = MCPConnectionHealth(
        name="demo",
        state=ConnectionState.CONNECTED,
        project_id=GLOBAL_PROJECT_ID,
    )
    server = _http_server_for(manager)
    client = TestClient(_mcp_app(server))

    listed = client.get("/api/mcp/servers")
    entry = next(row for row in listed.json()["servers"] if row["name"] == "demo")
    assert entry["template_values"] == {"token": "$secret:demo_token"}
    assert entry["state"] == "unknown"
    assert entry["connected"] is False
