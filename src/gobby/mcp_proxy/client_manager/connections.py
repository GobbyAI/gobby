"""Connection lifecycle helpers for the MCP client manager facade."""

from __future__ import annotations

import asyncio
import logging
import time
from collections.abc import Callable
from typing import Any, cast

from mcp import ClientSession

from gobby.mcp_proxy.connection_cleanup import (
    clear_connection_state,
    describe_connect_failure,
    disconnect_connection,
    finalize_disconnect_all,
)
from gobby.mcp_proxy.lazy import CircuitBreakerOpen
from gobby.mcp_proxy.models import (
    ConnectionState,
    MCPAuthorizationRequired,
    MCPConnectFailed,
    MCPConnectionHealth,
    MCPError,
    MCPServerConfig,
)
from gobby.mcp_proxy.transports.base import BaseTransportConnection

CreateConnection = Callable[[MCPServerConfig], BaseTransportConnection]


def _exception_type_tree(exc: BaseException) -> str:
    exception_type = type(exc).__name__
    if isinstance(exc, BaseExceptionGroup):
        nested_types = ", ".join(_exception_type_tree(nested) for nested in exc.exceptions)
        return f"{exception_type}[{nested_types}]"
    return exception_type


def _dedupe_configs_by_id(configs: list[MCPServerConfig]) -> list[MCPServerConfig]:
    deduped: dict[str, MCPServerConfig] = {}
    for config in configs:
        deduped.setdefault(config.id, config)
    return list(deduped.values())


async def _acquire_connection_lock(manager: Any, server_id: str) -> asyncio.Lock:
    lock = cast(asyncio.Lock, manager._lazy_connector.get_connection_lock(server_id))
    config = manager._configs.get(server_id)
    timeout = config.connect_timeout if config is not None else manager.connection_timeout
    label = config.name if config is not None else server_id
    # No lock budget: a waiter queues behind the holder and reuses its outcome instead of
    # failing and counting against the breaker. The holder's connect bound limits the hold.
    # Past connect_timeout, one WARNING fires while the waiter is still queued.
    warn = asyncio.get_running_loop().call_later(
        timeout,
        logging.getLogger("gobby.mcp.manager").warning,
        "Still waiting for connection lock for '%s' after %ss",
        label,
        timeout,
    )
    try:
        await lock.acquire()
    finally:
        warn.cancel()
    return lock


def _require_connection_attempt(manager: Any, server_id: str) -> None:
    if manager._lazy_connector.can_attempt_connection(server_id):
        return
    state = manager._lazy_connector.get_state(server_id)
    config = manager._configs.get(server_id)
    label = config.name if config is not None else server_id
    if state and state.circuit_breaker.last_failure_time:
        elapsed = time.time() - state.circuit_breaker.last_failure_time
        recovery_in = max(0, state.circuit_breaker.recovery_timeout - elapsed)
        raise CircuitBreakerOpen(label, recovery_in)
    raise MCPError(f"Circuit breaker open for '{label}'")


async def _connect_with_retries(
    manager: Any,
    server_id: str,
    config: MCPServerConfig,
) -> ClientSession:
    retry_config = manager._lazy_connector.retry_config
    last_reason = ""
    label = config.name
    deadline = time.monotonic() + config.connect_timeout
    attempts = 0

    for attempt in range(retry_config.max_retries + 1):
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            break
        attempts += 1
        try:
            state = manager._lazy_connector.get_state(server_id)
            if state:
                state.record_connection_attempt()

            session = await asyncio.wait_for(
                manager._connect_server(config),
                timeout=remaining,
            )

            if session:
                manager._lazy_connector.mark_connected(server_id)
                return cast(ClientSession, session)
            raise MCPError(f"Connection returned no session for '{label}'")
        except MCPError as exc:
            if exc.missing_secrets or isinstance(exc, MCPAuthorizationRequired):
                raise
            last_reason = describe_connect_failure(exc)
            manager._lazy_connector.mark_failed(server_id, last_reason)
        except TimeoutError:
            last_reason = f"Connection timeout after {config.connect_timeout}s"
            manager._lazy_connector.mark_failed(server_id, last_reason)
            break
        except Exception as exc:
            # A third-party failure's text can carry the URL's credentials; the log and
            # the connector state keep only its type and status.
            last_reason = describe_connect_failure(exc)
            manager._lazy_connector.mark_failed(server_id, last_reason)

        if attempt < retry_config.max_retries:
            delay = retry_config.get_delay(attempt)
            if delay >= deadline - time.monotonic():
                break
            logging.getLogger("gobby.mcp.manager").warning(
                "Connection to '%s' failed (attempt %s/%s), retrying in %.1fs: %s",
                label,
                attempt + 1,
                retry_config.max_retries + 1,
                delay,
                last_reason,
            )
            await asyncio.sleep(delay)

    # Each attempt's error was logged by mark_failed above. The typed failure leaves
    # it off both its message and its chain, because a formatted traceback (a span's
    # recorded exception) prints every chained cause.
    raise MCPConnectFailed(label, attempts) from None


async def connect_all(manager: Any, configs: list[MCPServerConfig] | None) -> dict[str, bool]:
    """Connect configured MCP servers according to lazy/eager settings."""
    manager._running = True
    results: dict[str, bool] = {}

    configs_to_connect = configs if configs is not None else manager.server_configs

    if configs:
        configs_to_connect = configs
        for config in configs:
            manager._configs[config.id] = config
            if config.enabled:
                manager._lazy_connector.register_server(config.id)

    for config in manager.server_configs:
        if config.id not in manager.health:
            initial_state = (
                ConnectionState.PENDING
                if manager.lazy_connect and config.name not in manager.preconnect_servers
                else ConnectionState.DISCONNECTED
            )
            manager.health[config.id] = MCPConnectionHealth(
                name=config.name,
                state=initial_state,
                project_id=config.project_id,
            )

    if manager._health_check_task is None:
        manager._health_check_task = asyncio.create_task(manager._monitor_health())

    if manager.lazy_connect:
        configs_to_connect = [
            config for config in configs_to_connect if config.name in manager.preconnect_servers
        ]
        if configs_to_connect:
            logging.getLogger("gobby.mcp.manager").info(
                "Lazy mode: preconnecting %s servers (%s)",
                len(configs_to_connect),
                ", ".join(config.name for config in configs_to_connect),
            )
        else:
            logging.getLogger("gobby.mcp.manager").info(
                "Lazy mode: no preconnect servers configured, %s servers available on-demand",
                len(manager._configs),
            )

    configs_to_connect = _dedupe_configs_by_id(configs_to_connect)
    connect_tasks: list[asyncio.Task[ClientSession | None]] = []
    bound_configs: list[MCPServerConfig] = []
    for config in configs_to_connect:
        if not config.enabled:
            logging.getLogger("gobby.mcp.manager").debug(
                "Skipping disabled server: %s",
                config.name,
            )
            results[config.id] = False
            continue

        connect_tasks.append(asyncio.create_task(manager._connect_server(config)))
        bound_configs.append(config)

    if not connect_tasks:
        return results

    task_results = await asyncio.gather(*connect_tasks, return_exceptions=True)

    for config, result in zip(bound_configs, task_results, strict=True):
        if isinstance(result, Exception):
            logging.getLogger("gobby.mcp.manager").error(
                "Failed to connect to %s: %s",
                config.name,
                describe_connect_failure(result),
            )
            results[config.id] = False
        else:
            results[config.id] = bool(result)
            if result:
                manager._lazy_connector.mark_connected(config.id)

    return results


async def connect_server(
    manager: Any,
    config: MCPServerConfig,
    create_connection: CreateConnection,
) -> ClientSession | None:
    """Connect to a single server and update manager health/runtime state."""
    if config.id not in manager.health:
        manager.health[config.id] = MCPConnectionHealth(
            name=config.name,
            state=ConnectionState.DISCONNECTED,
            project_id=config.project_id,
        )

    try:
        resolved_config = await asyncio.to_thread(manager._resolve_secrets_in_config, config)

        connection = manager._connections.get(config.id)
        if connection is None:
            connection = create_connection(resolved_config)
            manager._connections[config.id] = connection
        else:
            connection.config = resolved_config

        manager.health[config.id].state = ConnectionState.CONNECTING
        manager.health[config.id].name = config.name
        manager.health[config.id].project_id = config.project_id

        session = await connection.connect()

        manager.health[config.id].state = ConnectionState.CONNECTED
        manager.health[config.id].missing_secrets = None
        manager.health[config.id].record_success()

        return cast(ClientSession | None, session)
    except MCPError as exc:
        if exc.missing_secrets or isinstance(exc, MCPAuthorizationRequired):
            from gobby.mcp_proxy.client_manager.server_registry import _set_health

            _set_health(
                manager,
                config,
                ConnectionState.NEEDS_CONFIGURATION,
                missing_secrets=list(exc.missing_secrets or []),
                last_error=str(exc),
            )
            manager._connections.pop(config.id, None)
        else:
            manager.health[config.id].state = ConnectionState.FAILED
            manager.health[config.id].record_failure(describe_connect_failure(exc))
        raise
    except Exception as exc:
        manager.health[config.id].state = ConnectionState.FAILED
        manager.health[config.id].record_failure(describe_connect_failure(exc))
        raise


async def disconnect_all(manager: Any, logger: logging.Logger) -> None:
    """Disconnect all active connections and background health tasks."""
    manager._running = False
    authorization_tasks = list(manager._oauth_authorization_tasks.values())
    manager._oauth_authorization_tasks.clear()
    manager._oauth_authorization_versions.clear()
    for task in authorization_tasks:
        task.cancel()
    await asyncio.gather(*authorization_tasks, return_exceptions=True)
    try:
        await finalize_disconnect_all(
            connections=manager._connections,
            health=manager.health,
            lazy_connector=manager._lazy_connector,
            reconnect_tasks=manager._reconnect_tasks,
            health_check_task=manager._health_check_task,
            logger=logger,
            tool_schema_cache=manager._tool_schema_cache,
        )
    finally:
        manager._health_check_task = None


async def disconnect_server(manager: Any, server_id: str, logger: logging.Logger) -> None:
    """Best-effort disconnect of one server without removing its config."""
    await cancel_oauth_authorization(manager, server_id)
    connection = clear_connection_state(
        server_id,
        manager._connections,
        manager.health,
        manager._lazy_connector,
        tool_schema_cache=manager._tool_schema_cache,
    )
    if connection is not None:
        await disconnect_connection(server_id, connection, logger)


async def _ensure_connected_once(manager: Any, server_id: str) -> ClientSession:
    if server_id not in manager._configs:
        raise KeyError(f"Server '{server_id}' not configured")

    config = manager._configs[server_id]

    if not config.enabled:
        raise MCPError(f"Server '{config.name}' is disabled")

    if server_id in manager._connections:
        connection = manager._connections[server_id]
        if connection.is_connected and connection.session:
            return cast(ClientSession, connection.session)

    lock = await _acquire_connection_lock(manager, server_id)
    try:
        if server_id in manager._connections:
            connection = manager._connections[server_id]
            if connection.is_connected and connection.session:
                return cast(ClientSession, connection.session)

        # Checked under the lock so callers queued behind a half-open probe reuse its
        # outcome rather than being refused while it is in flight.
        _require_connection_attempt(manager, server_id)

        config = manager._configs[server_id]
        if config.template_id:
            from gobby.mcp_proxy.client_manager.server_registry import reexpand_template_config

            expanded = reexpand_template_config(manager, config, raise_on_stale=True)
            if expanded is not None:
                manager._configs[server_id] = expanded
                config = expanded

        return await _connect_with_retries(manager, server_id, config)
    finally:
        lock.release()


def _forget_oauth_authorization(manager: Any, server_id: str, task: asyncio.Task[None]) -> None:
    if manager._oauth_authorization_tasks.get(server_id) is task:
        manager._oauth_authorization_tasks.pop(server_id, None)
    if not task.cancelled():
        task.exception()


async def cancel_oauth_authorization(manager: Any, server_id: str) -> None:
    task = manager._oauth_authorization_tasks.pop(server_id, None)
    if task is None:
        return
    task.cancel()
    await asyncio.gather(task, return_exceptions=True)


async def _authorize_oauth_once(
    manager: Any,
    server_id: str,
    config: MCPServerConfig,
    required: MCPAuthorizationRequired,
    observed_version: int,
) -> None:
    if manager.oauth_authorizer is None:
        raise required

    task = manager._oauth_authorization_tasks.get(server_id)
    if task is None:
        if manager._oauth_authorization_versions.get(server_id, 0) > observed_version:
            return

        manager._oauth_authorization_versions[server_id] = observed_version + 1
        task = asyncio.create_task(
            manager._authorize_oauth(config),
            name=f"mcp-oauth:{config.name}",
        )
        manager._oauth_authorization_tasks[server_id] = task
        task.add_done_callback(lambda done: _forget_oauth_authorization(manager, server_id, done))
    try:
        await asyncio.shield(task)
    except asyncio.CancelledError:
        raise
    except Exception as exc:
        logging.getLogger("gobby.mcp.manager").warning(
            "Automatic OAuth authorization failed for '%s': %s",
            config.name,
            _exception_type_tree(exc),
        )
        raise required from exc


async def ensure_connected(manager: Any, server_id: str) -> ClientSession:
    """Ensure a server is connected, authorizing it interactively when needed."""
    observed_version = manager._oauth_authorization_versions.get(server_id, 0)
    try:
        return await _ensure_connected_once(manager, server_id)
    except MCPAuthorizationRequired as required:
        config = manager._configs[server_id]
        await _authorize_oauth_once(manager, server_id, config, required, observed_version)
        return await _ensure_connected_once(manager, server_id)


async def get_client_session(manager: Any, server_id: str) -> ClientSession:
    """Get an active MCP client session for a server."""
    return cast(ClientSession, await manager.ensure_connected(server_id))


async def reconnect(manager: Any, server_id: str, logger: logging.Logger) -> None:
    """Attempt to reconnect one server by refreshing it."""
    if server_id not in manager._configs:
        return

    try:
        await manager.refresh_server(server_id)
    except Exception as exc:
        config = manager._configs.get(server_id)
        label = config.name if config is not None else server_id
        logger.error("Reconnection failed for %s: %s", label, exc)
