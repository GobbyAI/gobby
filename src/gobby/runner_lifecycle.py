"""GobbyRunner daemon lifecycle compatibility and orchestration."""

from __future__ import annotations

import asyncio
import logging
import sys
import time
from contextlib import nullcontext
from functools import partial
from typing import TYPE_CHECKING, Any

import uvicorn

from gobby.app_context import clear_app_context
from gobby.runner_backend import backend_bind
from gobby.runner_gate import acquire_runner_gate
from gobby.runner_lifecycle_agents import _recover_agent_runs_after_restart
from gobby.runner_lifecycle_periodic import start_periodic_tasks
from gobby.runner_lifecycle_processes import _reap_remaining_child_processes
from gobby.runner_lifecycle_reconcile import _reconcile_agent_runs_after_restart
from gobby.runner_lifecycle_shutdown import (
    _await_critical_stop_hook_grace_window,
    _shutdown_websocket_server,
    shutdown_daemon_services,
)
from gobby.runner_lifecycle_startup import (
    StartupTracker,
    _log_subsystem_init_result,
)
from gobby.runner_lifecycle_subsystems import init_subsystems
from gobby.runner_pid_file import (
    FailOpenPidOwnership,
    PidOwnershipResolution,
    SupervisedPidOwnership,
)
from gobby.sessions.daemon_notices import BACK_NOTICE, send_daemon_notice
from gobby.shutdown_intent import clear_active_shutdown_intent
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.telemetry import shutdown_telemetry

if TYPE_CHECKING:
    from gobby.runner import GobbyRunner

logger = logging.getLogger(__name__)

__all__ = [
    "StartupTracker",
    "_await_critical_stop_hook_grace_window",
    "_init_subsystems",
    "_log_subsystem_init_result",
    "_reap_remaining_child_processes",
    "_recover_agent_runs_after_restart",
    "_reconcile_agent_runs_after_restart",
    "_shutdown_websocket_server",
    "_start_periodic_tasks",
    "get_startup_tracker",
    "run_daemon",
    "shutdown_telemetry",
]

# Module-level state is kept here so existing admin imports and tests that
# patch gobby.runner_lifecycle._startup_tracker continue to affect runtime.
_startup_tracker: StartupTracker | None = None


def get_startup_tracker() -> StartupTracker | None:
    """Return the current startup tracker (used by admin API)."""
    return _startup_tracker


async def _init_subsystems(runner: GobbyRunner, rebuild_vector_store: Any) -> None:
    """Initialize subsystems progressively, then announce DAEMON BACK to every live session.

    Every healthy start announces once: a restart, a cutover, and a relaunch after an
    unclean exit alike. Only the daemon sends it.
    """
    await init_subsystems(
        runner,
        rebuild_vector_store,
        _startup_tracker,
        reconcile_agent_runs_after_restart=_reconcile_agent_runs_after_restart,
    )
    await send_daemon_notice(runner, BACK_NOTICE)


def _start_periodic_tasks(runner: GobbyRunner, **loops: Any) -> None:
    """Compatibility wrapper for periodic background task startup."""
    start_periodic_tasks(runner, tracker=_startup_tracker, **loops)


async def _start_web_chat_runtime(runner: GobbyRunner) -> None:
    """Start daemon-owned chat subprocesses after the HTTP socket is ready."""
    runtime_manager = getattr(runner.http_server.services, "web_chat_runtime_manager", None)
    if runtime_manager is None:
        return
    try:
        await runtime_manager.start(background=True)
        logger.debug("Web chat runtime manager startup scheduled")
    except Exception as e:
        logger.warning("Failed to start web chat runtime manager: %s", e)


async def _serve_http(server: uvicorn.Server) -> BaseException | None:
    """Run uvicorn and return failures so its task cannot terminate the event loop."""
    try:
        await server.serve()
    except BaseException as exc:
        return exc
    return None


async def run_daemon(
    runner: GobbyRunner,
    *,
    ownership_resolution: PidOwnershipResolution,
) -> None:
    """Main daemon startup, event loop, and shutdown sequence.

    ``ownership_resolution`` proves singleton ownership was resolved before construction.
    """
    bootstrap_config = runner.bootstrap_config
    backend = backend_bind(bootstrap_config)
    from gobby.runner_maintenance import (
        bin_freshness_loop,
        cleanup_chat_attachments_loop,
        cleanup_comms_messages_loop,
        cleanup_expired_isolation_loop,
        cleanup_pid_file,
        cleanup_zombie_messages_loop,
        drain_hook_inbox_loop,
        expire_approval_timeouts_loop,
        loop_progress_cleanup_loop,
        memory_reconcile_loop,
        metric_snapshot_loop,
        metrics_archive_loop,
        metrics_cleanup_loop,
        purge_deleted_skills_loop,
        rebuild_vector_store,
        setup_signal_handlers,
        span_cleanup_loop,
        unmodeled_observation_cleanup_loop,
    )

    def cleanup_owned_pid_file() -> None:
        try:
            if not isinstance(ownership_resolution, SupervisedPidOwnership):
                cleanup_pid_file()
        finally:
            ownership_resolution.release()

    try:
        global _startup_tracker
        _startup_tracker = StartupTracker()

        main_loop = asyncio.get_running_loop()
        runner.main_loop = main_loop
        workspace_ops = getattr(runner.websocket_server, "workspace_ops", None)
        if workspace_ops is not None and runner.database is not None:
            from gobby.runner_broadcasting import setup_pane_label_broadcasting

            setup_pane_label_broadcasting(runner.database, workspace_ops, loop=main_loop)
        http_services = getattr(runner.http_server, "services", None)
        if http_services is not None:
            http_services.main_loop = main_loop

        setup_signal_handlers(
            runner.request_shutdown,
            shutdown_intent_callback=runner.request_shutdown,
        )

        if isinstance(ownership_resolution, FailOpenPidOwnership):
            logger.warning(
                "Running without PID-file ownership after advisory lock failure: %s",
                ownership_resolution.error,
            )

        database = getattr(runner, "database", None)
        conninfo = getattr(database, "conninfo", None)
        if isinstance(conninfo, str) and conninfo:
            try:
                application_name = getattr(database, "application_name", None)
                if not isinstance(application_name, str) or not application_name:
                    raise RuntimeError(
                        "PostgreSQL runner gate requires a lifecycle application name"
                    )
                await acquire_runner_gate(
                    conninfo,
                    successor_application_name=application_name,
                )
            except BaseException as gate_error:
                from gobby.runner_rollback import rollback_runner_resources_async

                await rollback_runner_resources_async(runner)
                cleanup_owned_pid_file()
                if isinstance(gate_error, asyncio.CancelledError):
                    raise
                raise SystemExit(1) from gate_error

        from gobby.agents.terminal_delivery import (
            configure_terminal_delivery_offload,
            reopen_terminal_delivery_admission,
        )

        reopen_terminal_delivery_admission()
        configure_terminal_delivery_offload(
            async_offload=runner.db_executor.run,
            sync_submit=runner.db_executor.submit,
            owner_loop=main_loop,
        )
        runner.wake_dispatcher.bind_owner_loop(main_loop)
        wake_replay_coordinator = getattr(runner, "wake_replay_coordinator", None)
        if wake_replay_coordinator is not None:
            wake_replay_coordinator.bind_owner_loop(main_loop)

        from gobby.runner_service_readiness import require_managed_services_ready

        await require_managed_services_ready(runner)

        from gobby.events.coordination_waits import CoordinationWaitService
        from gobby.storage.coordination_waits import CoordinationWaitManager
        from gobby.utils.machine_id import require_machine_id

        if isinstance(database, PostgresHubDatabase):
            runner.coordination_wait_service = CoordinationWaitService(
                CoordinationWaitManager(database),
                runner.completion_registry,
                require_machine_id(),
                database.open_runtime_async_connection,
            )
            await runner.coordination_wait_service.start()

        from gobby.servers.websocket_protocol import WebSocketProtocol

        uvicorn_drain_timeout = 15
        config = uvicorn.Config(
            runner.http_server.app,
            host=backend.host,
            port=runner.http_server.port,
            log_level="warning",
            access_log=False,
            ws=WebSocketProtocol,
            timeout_graceful_shutdown=uvicorn_drain_timeout,
            # The front door replaces every client forwarding header with the
            # peer it observed; only a loopback caller may set request.client.
            proxy_headers=True,
            forwarded_allow_ips="127.0.0.1,::1",
        )
        server = uvicorn.Server(config)
        # Gobby owns process signals so lifecycle events can finish before
        # Uvicorn tears down the FastAPI lifespan and workflow runtime.
        object.__setattr__(server, "capture_signals", nullcontext)
        from gobby.servers.uvicorn_shutdown import (
            install_uvicorn_shutdown_filter,
            remove_uvicorn_shutdown_filter,
        )

        shutdown_log_filter = install_uvicorn_shutdown_filter(
            lambda: bool(getattr(runner.http_server.services, "shutdown_in_progress", False))
        )
        try:
            server_task = asyncio.create_task(_serve_http(server))

            unexpected_server_exit = asyncio.Event()

            def observe_server_exit(task: asyncio.Future[BaseException | None]) -> None:
                if runner._shutdown_requested:
                    return
                unexpected_server_exit.set()
                failure_context = (
                    "HTTP server exited unexpectedly"
                    if server.started
                    else "HTTP server failed before binding"
                )
                logger.error(
                    "%s (%r); requesting daemon shutdown",
                    failure_context,
                    task.result(),
                )
                runner._shutdown_requested = True

            server_task.add_done_callback(observe_server_exit)

            while not server.started and not server_task.done() and not runner._shutdown_requested:
                await asyncio.sleep(0.01)

            if server.started and not runner._shutdown_requested:
                runner.http_bound_at_ms = int(time.time() * 1000)
                clear_active_shutdown_intent()
                await _start_web_chat_runtime(runner)
                runner._subsystem_init_task = asyncio.create_task(
                    _init_subsystems(runner, rebuild_vector_store),
                    name="subsystem-init",
                )
                runner._subsystem_init_task.add_done_callback(
                    partial(_log_subsystem_init_result, tracker=_startup_tracker)
                )

                _start_periodic_tasks(
                    runner,
                    metrics_cleanup_loop=metrics_cleanup_loop,
                    metrics_archive_loop=metrics_archive_loop,
                    span_cleanup_loop=span_cleanup_loop,
                    unmodeled_observation_cleanup_loop=unmodeled_observation_cleanup_loop,
                    loop_progress_cleanup_loop=loop_progress_cleanup_loop,
                    memory_reconcile_loop=memory_reconcile_loop,
                    cleanup_zombie_messages_loop=cleanup_zombie_messages_loop,
                    cleanup_comms_messages_loop=cleanup_comms_messages_loop,
                    purge_deleted_skills_loop=purge_deleted_skills_loop,
                    cleanup_chat_attachments_loop=cleanup_chat_attachments_loop,
                    cleanup_expired_isolation_loop=cleanup_expired_isolation_loop,
                    metric_snapshot_loop=metric_snapshot_loop,
                    bin_freshness_loop=bin_freshness_loop,
                    drain_hook_inbox_loop=drain_hook_inbox_loop,
                    expire_approval_timeouts_loop=expire_approval_timeouts_loop,
                )

            while not runner._shutdown_requested:
                await asyncio.sleep(0.5)
            server_failure = server_task.result() if unexpected_server_exit.is_set() else None

            await shutdown_daemon_services(
                runner,
                server,
                server_task,
                uvicorn_drain_timeout,
                await_critical_stop_hook_grace_window=_await_critical_stop_hook_grace_window,
                shutdown_websocket_server=_shutdown_websocket_server,
                reap_remaining_child_processes=_reap_remaining_child_processes,
                shutdown_telemetry=shutdown_telemetry,
                cleanup_pid_file=cleanup_owned_pid_file,
                ownership_resolution=ownership_resolution,
            )
            if unexpected_server_exit.is_set():
                from gobby.runner import _healthy_daemon_running

                if _healthy_daemon_running(runner.http_server.port, backend.host):
                    logger.info("Lost the HTTP bind race to a healthy daemon; exiting cleanly")
                    return
                logger.error("HTTP server exited unexpectedly: %s", server_failure)
                if server_failure is None:
                    raise SystemExit(1)
                raise SystemExit(1) from server_failure
        finally:
            remove_uvicorn_shutdown_filter(shutdown_log_filter)

    except Exception as e:
        logger.exception("Fatal error: %s", e)
        from gobby.runner_rollback import rollback_runner_resources_async

        await rollback_runner_resources_async(runner)
        cleanup_owned_pid_file()
        sys.exit(1)
    finally:
        coordination_wait_service = getattr(runner, "coordination_wait_service", None)
        if coordination_wait_service is not None:
            await coordination_wait_service.stop()
        clear_app_context()
