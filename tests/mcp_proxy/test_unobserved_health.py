"""A server nothing has observed reports unknown health, and the health monitor acts on it only
as it acted on the old default: no warning or reconnect before the fifth failed check."""

from unittest.mock import AsyncMock, patch

import pytest

from gobby.mcp_proxy.manager import MCPClientManager
from gobby.mcp_proxy.models import ConnectionState, MCPConnectionHealth, MCPServerConfig

pytestmark = pytest.mark.unit


def _unobserved_preconnected_manager() -> tuple[MCPClientManager, MCPServerConfig, AsyncMock]:
    config = MCPServerConfig(
        name="local", project_id="test", transport="http", url="http://127.0.0.1:1234/mcp"
    )
    manager = MCPClientManager(
        server_configs=[config], preconnect_servers=["local"], health_check_interval=60
    )
    manager.health[config.id] = MCPConnectionHealth(
        name=config.name, state=ConnectionState.CONNECTED
    )
    connection = AsyncMock()
    connection.is_connected = True
    connection.health_check.return_value = False
    manager._connections[config.id] = connection
    return manager, config, connection


async def _monitor_for(manager: MCPClientManager, intervals: int) -> None:
    ticks = 0

    async def advance(_delay: float) -> None:
        nonlocal ticks
        ticks += 1
        if ticks == intervals:
            manager._running = False

    manager._running = True
    with patch("gobby.mcp_proxy.manager.asyncio.sleep", side_effect=advance):
        await manager._monitor_health()


@pytest.mark.asyncio
async def test_failed_checks_below_five_do_not_reconnect_an_unobserved_server() -> None:
    manager, config, connection = _unobserved_preconnected_manager()

    with patch.object(manager, "_reconnect", new_callable=AsyncMock) as reconnect:
        await _monitor_for(manager, 4)

    assert connection.health_check.await_count == 4
    reconnect.assert_not_awaited()
    report = manager.get_server_health()[config.id]
    assert report["health"] == "degraded"
    assert report["failures"] == 4


@pytest.mark.asyncio
async def test_the_fifth_failed_check_reconnects_an_unobserved_server() -> None:
    manager, config, _connection = _unobserved_preconnected_manager()

    with patch.object(manager, "_reconnect", new_callable=AsyncMock) as reconnect:
        await _monitor_for(manager, 5)
        for task in list(manager._reconnect_tasks):
            await task

    reconnect.assert_awaited_once_with(config.id)
    assert manager.get_server_health()[config.id]["health"] == "unhealthy"


@pytest.mark.asyncio
async def test_a_passing_check_marks_an_unobserved_server_healthy() -> None:
    manager, config, connection = _unobserved_preconnected_manager()
    connection.health_check.return_value = True

    await _monitor_for(manager, 1)

    report = manager.get_server_health()[config.id]
    assert report["health"] == "healthy"
    assert report["last_check"] is not None
