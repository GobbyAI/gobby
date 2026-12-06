"""Progressive subsystem initialization for the daemon lifecycle."""

from __future__ import annotations

import asyncio
import logging
from collections.abc import Awaitable, Callable
from typing import TYPE_CHECKING, Any, cast

from gobby.config.bootstrap import DEFAULT_WEBSOCKET_PORT
from gobby.config.logging import UI_LOG_FILENAME, resolved_log_path
from gobby.config.ui import effective_ui_host
from gobby.hooks.background_tasks import create_background_task
from gobby.hooks.terminal_handoff_delivery import (
    resume_dead_handoff_dispatches,
    resume_unconfirmed_compact_expiries,
)
from gobby.runner_hook_replay import _run_agent_hook_replay_barrier
from gobby.runner_lifecycle_agents import (
    _reap_orphaned_srt_runners_on_startup,
    _recover_agent_completion_subscribers_on_startup,
    _retry_parked_non_task_resumes,
)
from gobby.runner_lifecycle_callbacks import reconcile_agent_lifecycle_state
from gobby.runner_lifecycle_reconcile import _reconcile_agent_runs_after_restart
from gobby.runner_lifecycle_startup import StartupTracker, timed_startup_phase
from gobby.runner_maintenance.isolation import deleting_worktree_recovery
from gobby.runner_startup_code_index import (
    _repair_code_index_bm25 as _repair_code_index_bm25,
)
from gobby.runner_startup_code_index import (
    _start_code_index_tasks as _start_code_index_tasks,
)
from gobby.storage.sessions import SessionManager
from gobby.utils.machine_id import require_machine_id

if TYPE_CHECKING:
    from gobby.runner import GobbyRunner
    from gobby.servers.websocket.native_publish import NativePublisher

logger = logging.getLogger("gobby.runner_lifecycle")

AgentLifecycleOperation = Callable[[Any], Awaitable[int]]

_PROJECT_ENUMERATION_PAGE_SIZE = 100
_PIPELINE_EXECUTION_PAGE_SIZE = 100

# Startup phases that repair, sweep, or start loops over shared hub rows; a `node`
# runner skips them. Skipping `code_index_bm25` also skips the code-index tasks.
HUB_ONLY_STARTUP_PHASES = frozenset(
    {
        "code_index_bm25",
        "metrics_cleanup",
        "expansion_cleanup",
        "vector_store",
        "core_services",
        "communications_start",
        "cron_scheduler",
        "pipeline_recovery",
        "system_automation_start",
    }
)


async def _run_db(
    runner: GobbyRunner,
    operation: Callable[..., Any],
    *args: Any,
    **kwargs: Any,
) -> Any:
    db_executor = getattr(runner, "db_executor", None)
    if db_executor is not None:
        return await db_executor.run(operation, *args, **kwargs)
    return await asyncio.to_thread(operation, *args, **kwargs)


async def _connect_mcp_servers(runner: GobbyRunner, tracker: StartupTracker | None) -> None:
    try:
        await asyncio.wait_for(runner.mcp_proxy.connect_all(), timeout=10.0)
        if tracker:
            tracker.complete("MCP servers connected")
    except TimeoutError:
        logger.error("MCP connection timed out")
        if tracker:
            tracker.error("MCP servers", "connection timed out")
    except Exception as e:
        logger.error("MCP connection failed: %s", e)
        if tracker:
            tracker.error("MCP servers", str(e))


async def _check_embedding_service(runner: GobbyRunner, tracker: StartupTracker | None) -> None:
    config = runner.config_runtime.capture().snapshot.active
    emb_cfg = config.embeddings
    if not emb_cfg.api_base:
        return

    from gobby.cli.services import (
        ensure_local_embedding_service_ready,
        get_local_embedding_service_failure_reason,
    )

    healthy = await ensure_local_embedding_service_ready(
        model=emb_cfg.model,
        api_base=emb_cfg.api_base,
        api_key=emb_cfg.api_key,
        expected_dim=emb_cfg.dim,
    )
    if healthy:
        if tracker:
            tracker.complete("Embeddings healthy")
        return

    failure_reason = get_local_embedding_service_failure_reason()
    if failure_reason:
        logger.warning(
            "Embedding readiness failed at %s (model: %s): %s",
            emb_cfg.api_base,
            emb_cfg.model,
            failure_reason,
        )
    else:
        failure_reason = f"unreachable at {emb_cfg.api_base}"
        logger.warning(
            "Embedding endpoint unreachable at %s (model: %s) — semantic search will fall back to keyword search",
            emb_cfg.api_base,
            emb_cfg.model,
        )
    if tracker:
        tracker.error("Embeddings", failure_reason)


async def _cleanup_metrics_on_startup(runner: GobbyRunner) -> None:
    try:
        deleted = await _run_db(runner, runner.metrics_manager.cleanup_old_metrics)
        if deleted > 0:
            logger.info("Startup metrics cleanup: removed %s old entries", deleted)
    except Exception as e:
        logger.warning("Metrics cleanup failed: %s", e)


async def _cleanup_stale_expansion_runs_on_startup(runner: GobbyRunner) -> int:
    services = getattr(getattr(runner, "http_server", None), "services", None)
    task_manager = getattr(services, "task_manager", None)
    if task_manager is None:
        return 0

    try:
        from gobby.storage.expansion_runs import LocalExpansionRunManager

        run_manager = LocalExpansionRunManager(task_manager.db)
        cleaned = int(await _run_db(runner, run_manager.cleanup_stale_runs))
        if cleaned > 0:
            logger.info("Startup expansion cleanup: failed %s stale runs", cleaned)
        return cleaned
    except Exception as e:
        logger.warning("Expansion run cleanup failed: %s", e)
        return 0


async def _initialize_vector_store(
    runner: GobbyRunner,
    rebuild_vector_store: Any,
    tracker: StartupTracker | None,
) -> None:
    config = runner.config_runtime.capture().snapshot.active
    if not runner.vector_store:
        return

    try:
        await runner.vector_store.initialize()
        from gobby.mcp_proxy.semantic_search import SemanticToolSearch

        # tool_embeddings is derived index data. Recreate only this collection on
        # mismatch; search/discovery and explicit embedding routes repopulate it lazily.
        await runner.vector_store.ensure_collection(
            SemanticToolSearch.TOOL_COLLECTION,
            config.embeddings.dim,
            recreate_on_mismatch=True,
        )
        qdrant_count = await runner.vector_store.count()
        if qdrant_count == 0 and runner.memory_manager:
            memory_manager = runner.memory_manager
            hub_memories = memory_manager.storage.list_memories(limit=10000)
            if hub_memories:
                embed_fn = memory_manager.embed_fn
                if embed_fn:
                    logger.info(
                        "Qdrant empty, scheduling background rebuild from %s hub memories...",
                        len(hub_memories),
                    )

                    def memory_dicts() -> list[dict[str, str]]:
                        current_memories = memory_manager.storage.list_memories(limit=10000)
                        return [
                            {"id": m.id, "content": m.content, "project_id": m.project_id}
                            for m in current_memories
                        ]

                    runner._vector_rebuild_task = asyncio.create_task(
                        rebuild_vector_store(runner.vector_store, memory_dicts, embed_fn),
                        name="vector-store-rebuild",
                    )
                    if tracker:
                        tracker.schedule(f"Vector store rebuild ({len(hub_memories)} memories)")
                else:
                    logger.warning("No embed_fn configured, skipping VectorStore rebuild")
        if tracker:
            tracker.complete("Vector store initialized")
    except Exception as e:
        logger.warning("VectorStore initialization failed; lazy retry will continue: %s", e)


async def _start_tracked_service(
    service: Any,
    subsystem: str,
    tracker: StartupTracker | None,
    **start_kwargs: Any,
) -> None:
    if service is None:
        return
    try:
        await service.start(**start_kwargs)
    except Exception as e:
        logger.exception("%s start failed: %s", subsystem, e)
        if tracker:
            tracker.error(subsystem, str(e))
        return
    if tracker:
        tracker.complete(subsystem)


def _run_tracked_start(
    operation: Callable[[], None],
    subsystem: str,
    tracker: StartupTracker | None,
) -> None:
    try:
        operation()
    except Exception as e:
        logger.exception("%s start failed: %s", subsystem, e)
        if tracker:
            tracker.error(subsystem, str(e))


async def _run_tracked_start_async(
    operation: Callable[[], Awaitable[None]],
    subsystem: str,
    tracker: StartupTracker | None,
) -> None:
    try:
        await operation()
    except Exception as e:
        logger.exception("%s start failed: %s", subsystem, e)
        if tracker:
            tracker.error(subsystem, str(e))


async def _start_core_services(runner: GobbyRunner, tracker: StartupTracker | None) -> None:
    services = getattr(getattr(runner, "http_server", None), "services", None)
    if services is not None and services.shutdown_in_progress:
        return
    await _start_tracked_service(
        runner.lifecycle_manager,
        "Session lifecycle manager",
        tracker,
    )


async def _start_machine_local_lifecycle(
    runner: GobbyRunner, tracker: StartupTracker | None
) -> None:
    """Start a node's own transcript processing and local file maintenance."""
    await _start_tracked_service(
        runner.lifecycle_manager,
        "Session lifecycle manager",
        tracker,
        machine_local_only=True,
    )


async def _start_terminal_host(runner: GobbyRunner, tracker: StartupTracker | None) -> None:
    from gobby.runner_init.services import mark_service_degraded
    from gobby.terminals.composer_ledger import composer_ledger_path, persist_ledger

    host = getattr(runner, "terminal_host_manager", None)
    if host is None:
        return
    runner._composer_ledger_task = asyncio.create_task(
        persist_ledger(host.composer_ledger, composer_ledger_path()),
        name="composer-ledger-persist",
    )
    try:
        await host.start()
        if not host.native_available:
            mark_service_degraded(runner, "gterm_host")
            if tracker:
                tracker.error("gterm_host", host.last_error or "unavailable")
            return
        if tracker:
            tracker.complete("gterm host")
    except Exception as e:
        mark_service_degraded(runner, "gterm_host")
        logger.warning("gterm host start failed on startup: %s", e)
        if tracker:
            tracker.error("gterm_host", str(e))


async def _start_agent_lifecycle_monitor(
    runner: GobbyRunner,
    tracker: StartupTracker | None,
) -> None:
    monitor = runner.agent_lifecycle_monitor
    if not monitor:
        return

    startup_errors: list[str] = []
    try:
        try:
            await monitor.cleanup_stale_pending_runs()
        except Exception as e:
            startup_errors.append(f"cleanup failed: {e}")
            logger.exception("Agent stale pending cleanup failed during startup")

        try:
            await monitor.start()
        except Exception as e:
            startup_errors.append(f"start failed: {e}")
            logger.exception("Agent lifecycle monitor start failed during startup")
            # Fail closed: without the running monitor there is no serialized
            # reclassification owner, so fenced runs would never resolve.
            raise RuntimeError(
                "Agent lifecycle monitor failed to start; agent lifecycle "
                "startup cannot continue without its reconciliation owner"
            ) from e
    finally:
        if tracker:
            if startup_errors:
                tracker.error("Agent lifecycle monitor", "; ".join(startup_errors))
            else:
                tracker.complete("Agent lifecycle monitor")


async def _start_cron_scheduler(runner: GobbyRunner, tracker: StartupTracker | None) -> None:
    await _start_tracked_service(runner.cron_scheduler, "Cron scheduler", tracker)


async def _start_system_automation_loop(
    runner: GobbyRunner,
    tracker: StartupTracker | None,
) -> None:
    automation_loop = getattr(runner, "system_automation_loop", None)
    await _start_tracked_service(automation_loop, "System automation loop", tracker)


async def _recover_pipelines(runner: GobbyRunner, tracker: StartupTracker | None) -> None:
    if runner.workflow_loader is None:
        if tracker:
            tracker.error("Pipeline recovery", "skipped: workflow loader unavailable")
        return

    try:
        from gobby.mcp_proxy.tools.workflows._pipeline_execution import (
            resume_interrupted_pipelines,
        )
        from gobby.runner_pipeline_runtime import build_pipeline_runtime
        from gobby.storage.pipelines import LocalPipelineExecutionManager

        discovery_manager = LocalPipelineExecutionManager(runner.database, project_id=None)
        after_project_id: str | None = None
        failed_projects = 0
        while True:
            project_ids = await _run_db(
                runner,
                discovery_manager.list_recovery_project_ids,
                limit=_PROJECT_ENUMERATION_PAGE_SIZE,
                after_project_id=after_project_id,
            )
            if not project_ids:
                break

            for project_id in project_ids:
                if bool(getattr(runner, "_shutdown_requested", False)):
                    if tracker:
                        tracker.error("Pipeline recovery", "stopped: daemon shutdown requested")
                    return
                try:
                    if (
                        runner.project_id == project_id
                        and runner.pipeline_execution_manager is not None
                        and runner.pipeline_executor is not None
                    ):
                        execution_manager = runner.pipeline_execution_manager
                        executor = runner.pipeline_executor
                    else:
                        execution_manager, executor = build_pipeline_runtime(runner, project_id)

                    resumed_ids = await resume_interrupted_pipelines(
                        loader=runner.workflow_loader,
                        executor=executor,
                        execution_manager=execution_manager,
                        project_id=project_id,
                        created_before=runner.started_at,
                        run_db=lambda operation, *args, **kwargs: _run_db(
                            runner,
                            operation,
                            *args,
                            **kwargs,
                        ),
                    )
                    if resumed_ids:
                        logger.info(
                            "Resumed %d pipeline(s) for project %s after restart: %s",
                            len(resumed_ids),
                            project_id,
                            resumed_ids,
                        )

                    stale_count = await _run_db(
                        runner,
                        execution_manager.interrupt_stale_running_executions,
                        exclude_ids=set(resumed_ids),
                        created_before=runner.started_at,
                    )
                    if stale_count > 0:
                        logger.info(
                            "Interrupted %d non-resumable stale pipeline execution(s) "
                            "for project %s",
                            stale_count,
                            project_id,
                        )

                    if runner.completion_registry is not None:
                        await _wake_interrupted_pipeline_subscribers(
                            runner,
                            execution_manager,
                            runner.completion_registry,
                        )
                except Exception as e:
                    failed_projects += 1
                    logger.warning("Pipeline recovery failed for project %s: %s", project_id, e)
                    if tracker:
                        tracker.error(f"Pipeline recovery ({project_id})", str(e))

            after_project_id = project_ids[-1]
            if len(project_ids) < _PROJECT_ENUMERATION_PAGE_SIZE:
                break

        if runner.completion_registry is None and tracker:
            tracker.error(
                "Pipeline recovery", "subscriber notifications skipped: registry unavailable"
            )
        elif failed_projects == 0 and tracker:
            tracker.complete("Pipeline recovery")
    except Exception as e:
        logger.warning("Pipeline recovery after restart failed: %s", e)
        if tracker:
            tracker.error("Pipeline recovery", str(e))


async def _wake_interrupted_pipeline_subscribers(
    runner: GobbyRunner,
    execution_manager: Any,
    completion_registry: Any,
) -> int:
    try:
        from gobby.workflows.pipeline_state import ExecutionStatus as _ES

        notified = 0
        offset = 0
        while True:
            interrupted = await _run_db(
                runner,
                execution_manager.list_executions,
                status=_ES.INTERRUPTED,
                limit=_PIPELINE_EXECUTION_PAGE_SIZE,
                offset=offset,
            )
            for exe in interrupted:
                if exe.created_at >= runner.started_at:
                    continue
                subs = await _run_db(
                    runner,
                    execution_manager.get_completion_subscribers,
                    exe.id,
                )
                if not subs:
                    continue
                completion_registry.register(exe.id, subscribers=subs)
                await completion_registry.notify(
                    exe.id,
                    result={
                        "status": "interrupted",
                        "pipeline_name": exe.pipeline_name,
                        "error": "Daemon restarted while execution was in progress",
                    },
                    message=(
                        f'[Completion Notification] Pipeline "{exe.pipeline_name}" '
                        f"({exe.id}) was interrupted.\n"
                        f"Status: interrupted (daemon restarted)\n"
                        f"You may retry with run_pipeline."
                    ),
                )
                await _run_db(
                    runner,
                    execution_manager.remove_completion_subscribers,
                    exe.id,
                )
                completion_registry.cleanup(exe.id)
                notified += 1
            offset += len(interrupted)
            if len(interrupted) < _PIPELINE_EXECUTION_PAGE_SIZE:
                break
        logger.info("Notified subscribers of %d interrupted pipeline(s)", notified)
        return notified
    except Exception as e:
        logger.warning("Failed to wake subscribers of interrupted pipelines: %s", e)
        raise


def _record_websocket_startup_result(
    task: asyncio.Future[None], runner: GobbyRunner, tracker: StartupTracker | None
) -> None:
    """Report background WebSocket startup failures as soon as they happen."""
    from gobby.runner_init.services import mark_service_degraded

    if task.cancelled():
        return

    error = task.exception()
    if error is None:
        return

    # /api/health lists the failed bind in degraded_services, the gdaemon form included,
    # until a scheduled native rebind binds a generation.
    mark_service_degraded(runner, "websocket_server")
    server = runner.websocket_server
    publisher = server.native_publisher if server is not None else None
    rebind = publisher.rebind_task if publisher is not None else None
    if publisher is not None and rebind is not None:
        rebind.add_done_callback(lambda done: _clear_websocket_degraded(done, runner, publisher))
    logger.error(
        "WebSocket server startup failed",
        exc_info=(type(error), error, error.__traceback__),
    )
    if tracker:
        tracker.error("WebSocket server", str(error))


def _clear_websocket_degraded(
    rebind: asyncio.Future[None], runner: GobbyRunner, publisher: NativePublisher
) -> None:
    """Clear the failed-bind mark once the rebind loop has bound a generation."""
    # The loop also returns when the publisher stops, which leaves no generation bound.
    if rebind.cancelled() or publisher.generation is None:
        return
    runner.degraded_services.discard("websocket_server")


async def _resume_dead_handoff_dispatches(runner: GobbyRunner) -> None:
    """Redeliver staged handoffs whose dispatch died with the previous daemon."""
    hook_manager = getattr(getattr(runner, "http_server", None), "_hook_manager", None)
    handlers = getattr(hook_manager, "event_handlers", None)
    if handlers is None or handlers._session_manager is None:
        return
    if handlers._agent_run_manager is None:
        return
    try:
        await asyncio.to_thread(
            resume_dead_handoff_dispatches,
            require_machine_id(),
            session_manager=cast(SessionManager, handlers._session_manager),
            agent_run_manager=handlers._agent_run_manager,
            event_loop=asyncio.get_running_loop(),
            terminal_manager=getattr(handlers, "terminal_manager", None),
            terminal_runtime_registry=handlers._terminal_runtime_registry,
        )
        # After the dead dispatches settle, so their unconfirmed compacts are owned too.
        await asyncio.to_thread(
            resume_unconfirmed_compact_expiries,
            require_machine_id(),
            handlers._session_manager.db,
            event_loop=asyncio.get_running_loop(),
        )
    except Exception:
        logger.warning("Failed resuming dead handoff dispatches", exc_info=True)


def _schedule_workflow_skill_prewarm(runner: GobbyRunner) -> asyncio.Task[None] | None:
    server = getattr(runner, "http_server", None)
    services = getattr(server, "services", None)
    hook_manager = getattr(server, "_hook_manager", None)
    handler = getattr(hook_manager, "_workflow_handler", None)
    engine = getattr(handler, "rule_engine", None)
    if services is None or engine is None:
        logger.debug(
            "Skipping workflow skill prewarm: services=%s rule_engine=%s",
            services is not None,
            engine is not None,
        )
        return None

    task = create_background_task(engine.prewarm_skill_scripts(project_id=services.project_id))

    def report(completed: asyncio.Task[None]) -> None:
        if completed.cancelled():
            return
        exception = completed.exception()
        if exception is not None:
            logger.warning(
                "Workflow skill prewarm failed for project %s",
                services.project_id,
                exc_info=(type(exception), exception, exception.__traceback__),
            )

    task.add_done_callback(report)
    return task


def _start_websocket_server(runner: GobbyRunner, tracker: StartupTracker | None) -> None:
    if runner.websocket_server:
        runner._websocket_task = asyncio.create_task(
            runner.websocket_server.start(), name="websocket-server"
        )
        runner._websocket_task.add_done_callback(
            lambda task: _record_websocket_startup_result(task, runner, tracker)
        )
        if tracker:
            tracker.schedule("WebSocket server")


def _maybe_start_ui_dev_server(runner: GobbyRunner) -> None:
    config = runner.startup_config
    if not config.ui.enabled:
        return

    from gobby.cli.ui_mode import resolve_ui_mode
    from gobby.cli.utils import spawn_ui_server

    ui_resolution = resolve_ui_mode(config)
    if ui_resolution.effective != "dev":
        return

    web_dir = ui_resolution.source_web_dir
    if web_dir:
        ui_log = resolved_log_path(config.logging, UI_LOG_FILENAME)
        ui_host = effective_ui_host(config.ui.host, config.bind_host)
        ui_pid = spawn_ui_server(
            ui_host,
            config.ui.port,
            web_dir,
            ui_log,
            daemon_port=config.daemon_port,
            ws_port=config.websocket.port if config.websocket else DEFAULT_WEBSOCKET_PORT,
        )
        if ui_pid:
            logger.info(
                "UI dev server started (PID: %s) at http://%s:%s for daemon UI mode %s",
                ui_pid,
                ui_host,
                config.ui.port,
                ui_resolution.display,
            )
        else:
            logger.warning("Failed to start UI dev server")
    else:
        logger.warning("UI dev mode effective but source web/ directory not found")


async def _recover_after_restart(
    runner: GobbyRunner,
    tracker: StartupTracker | None,
    *,
    reconcile_agent_runs_after_restart: AgentLifecycleOperation,
    reap_orphaned_srt_runners: AgentLifecycleOperation,
    recover_agent_completion_subscribers: AgentLifecycleOperation,
) -> None:
    """Own ordered recovery without putting the retained backlog on readiness."""
    services = getattr(getattr(runner, "http_server", None), "services", None)
    node_mode = runner.bootstrap_config.run_mode() == "node"

    async def hub_only_phase[T](name: str, start: Callable[[], Awaitable[T]]) -> T | None:
        if node_mode and name in HUB_ONLY_STARTUP_PHASES:
            logger.info("skipping hub-only %s in node mode", name)
            return None
        return await timed_startup_phase(name, start())

    # Live rule/MCP sends can wait on channel startup. Initialize channels
    # before replay can call them; expiry/transcript jobs still wait for recovery.
    await hub_only_phase(
        "communications_start",
        lambda: _start_tracked_service(
            getattr(runner, "communications_manager", None), "Communications manager", tracker
        ),
    )
    if services is not None and services.shutdown_in_progress:
        return
    barrier_outcome = await timed_startup_phase(
        "hook_replay_barrier", _run_agent_hook_replay_barrier(runner)
    )
    if services is not None and services.shutdown_in_progress:
        return
    paused_sessions = await timed_startup_phase(
        "restart_session_reconciliation",
        runner.wake_dispatcher.reconcile_restart_active_sessions(
            restart_horizon_ms=getattr(runner, "http_bound_at_ms", None),
            excluded_session_ids=barrier_outcome.excluded_session_ids,
            recovery_safe=barrier_outcome.session_recovery_safe,
        ),
    )
    if paused_sessions:
        logger.info(
            "Reconciled %d restart-stale active session(s)",
            len(paused_sessions),
        )
    if services is not None and services.shutdown_in_progress:
        return
    await _resume_dead_handoff_dispatches(runner)
    if services is not None and services.shutdown_in_progress:
        return
    wake_replay_coordinator = getattr(runner, "wake_replay_coordinator", None)
    if wake_replay_coordinator is not None:
        await timed_startup_phase("wake_replay_open", wake_replay_coordinator.open())
    if services is not None and services.shutdown_in_progress:
        return
    reconciled_runs = (
        await timed_startup_phase(
            "agent_run_reconciliation", reconcile_agent_runs_after_restart(runner)
        )
        if getattr(runner, "agent_runner", None) is not None
        else 0
    )
    if reconciled_runs > 0:
        logger.info(
            "Reconciled %d active agent run(s) after daemon restart",
            reconciled_runs,
        )
    if services is not None and services.shutdown_in_progress:
        return
    try:
        await timed_startup_phase("sandbox_reaping", reap_orphaned_srt_runners(runner))
    except Exception:
        logger.exception("SRT sandbox runner cleanup failed during startup")
    if services is not None and services.shutdown_in_progress:
        return
    try:
        recovered_subscribers = await timed_startup_phase(
            "completion_subscriber_recovery", recover_agent_completion_subscribers(runner)
        )
        if recovered_subscribers > 0:
            logger.info(
                "Recovered %d agent completion subscriber notification(s)",
                recovered_subscribers,
            )
    except Exception:
        logger.exception("Agent completion subscriber recovery failed during startup")
    if services is not None and services.shutdown_in_progress:
        return
    await hub_only_phase("core_services", lambda: _start_core_services(runner, tracker))
    if services is not None and services.shutdown_in_progress:
        return
    if node_mode:
        await timed_startup_phase(
            "node_machine_local_lifecycle", _start_machine_local_lifecycle(runner, tracker)
        )
    if services is not None and services.shutdown_in_progress:
        return
    await timed_startup_phase(
        "agent_lifecycle_monitor", _start_agent_lifecycle_monitor(runner, tracker)
    )
    if services is not None and services.shutdown_in_progress:
        return
    await hub_only_phase("cron_scheduler", lambda: _start_cron_scheduler(runner, tracker))
    if services is not None and services.shutdown_in_progress:
        return
    await hub_only_phase("pipeline_recovery", lambda: _recover_pipelines(runner, tracker))
    if services is not None and services.shutdown_in_progress:
        return
    await hub_only_phase(
        "system_automation_start", lambda: _start_system_automation_loop(runner, tracker)
    )
    if services is not None and not services.shutdown_in_progress:
        services.restart_recovery_ready = True
    logger.info("Restart recovery complete")


def _observe_restart_recovery(task: asyncio.Task[None]) -> None:
    try:
        task.result()
    except asyncio.CancelledError:
        logger.debug("Restart recovery cancelled for daemon shutdown")
    except Exception:
        logger.exception("Restart recovery failed; lifecycle admission remains closed")


WORKTREE_DELETE_RECOVERY_DELAY_SECONDS = 5.0


async def _recover_deleting_worktrees_after_start(runner: GobbyRunner) -> None:
    """Finish worktree deletes a shutdown interrupted, off the readiness path (#25838)."""
    services = getattr(getattr(runner, "http_server", None), "services", None)

    def stopping() -> bool:
        return services is not None and bool(services.shutdown_in_progress)

    await asyncio.sleep(WORKTREE_DELETE_RECOVERY_DELAY_SECONDS)
    if stopping():
        return
    recover = deleting_worktree_recovery(runner.database, runner.worktree_delete_executor, stopping)
    try:
        # Each refused record logs its own id, path and reason as it is refused.
        await recover()
    except Exception:
        # Admission closes at shutdown start; a pass cut short there is the next start's to finish.
        if not stopping():
            logger.exception("Worktree delete recovery failed")
        return


async def init_subsystems(
    runner: GobbyRunner,
    rebuild_vector_store: Any,
    tracker: StartupTracker | None,
    *,
    reconcile_agent_runs_after_restart: AgentLifecycleOperation = (
        _reconcile_agent_runs_after_restart
    ),
    reap_orphaned_srt_runners: AgentLifecycleOperation = (_reap_orphaned_srt_runners_on_startup),
    recover_agent_completion_subscribers: AgentLifecycleOperation = (
        _recover_agent_completion_subscribers_on_startup
    ),
) -> None:
    """Heavy initialization that runs after HTTP is already serving."""
    node_mode = runner.bootstrap_config.run_mode() == "node"

    async def hub_only_phase[T](name: str, start: Callable[[], Awaitable[T]]) -> T | None:
        if node_mode and name in HUB_ONLY_STARTUP_PHASES:
            logger.info("skipping hub-only %s in node mode", name)
            return None
        return await timed_startup_phase(name, start())

    monitor = getattr(runner, "agent_lifecycle_monitor", None)
    if monitor is None:
        if getattr(runner, "agent_runner", None) is not None:
            raise RuntimeError("Agent reconciliation owner is unavailable")
    else:
        monitor.set_reconciliation_callback(lambda: reconcile_agent_lifecycle_state(runner))
        monitor.set_non_task_resume_callback(lambda: _retry_parked_non_task_resumes(runner))
    # First: clients reconnect as soon as HTTP serves and re-attach their
    # terminals, so the surviving gterm host must be adopted (or a fresh one
    # spawned) before the slow recovery steps below (#22002).
    await timed_startup_phase("terminal_host", _start_terminal_host(runner, tracker))
    # Native admit waits on this bind. BM25 repair can run for the maintenance
    # index timeout, so schedule the bind once the terminal host is adopted.
    bridge_services = getattr(getattr(runner, "http_server", None), "services", None)
    if bridge_services is None or not bool(getattr(bridge_services, "shutdown_in_progress", False)):
        _run_tracked_start(
            lambda: _start_websocket_server(runner, tracker),
            "WebSocket server",
            tracker,
        )
    await timed_startup_phase("mcp_connections", _connect_mcp_servers(runner, tracker))
    code_index_bm25_ready = await hub_only_phase(
        "code_index_bm25", lambda: _repair_code_index_bm25(runner, tracker)
    )
    await timed_startup_phase("embedding_check", _check_embedding_service(runner, tracker))
    await hub_only_phase("metrics_cleanup", lambda: _cleanup_metrics_on_startup(runner))
    await hub_only_phase(
        "expansion_cleanup", lambda: _cleanup_stale_expansion_runs_on_startup(runner)
    )
    await hub_only_phase(
        "vector_store", lambda: _initialize_vector_store(runner, rebuild_vector_store, tracker)
    )
    if code_index_bm25_ready:
        _run_tracked_start(
            lambda: _start_code_index_tasks(runner, tracker),
            "Code index tasks",
            tracker,
        )
    services = getattr(getattr(runner, "http_server", None), "services", None)
    if services is not None and bool(getattr(services, "shutdown_in_progress", False)):
        logger.info("Subsystem initialization stopped because daemon shutdown is in progress")
        return

    await timed_startup_phase(
        "ui_development_server",
        _run_tracked_start_async(
            lambda: asyncio.to_thread(_maybe_start_ui_dev_server, runner),
            "UI development server",
            tracker,
        ),
    )
    # Shutdown can begin while the UI development server starts.
    if services is not None and bool(getattr(services, "shutdown_in_progress", False)):
        logger.info("Subsystem initialization stopped because daemon shutdown is in progress")
        return
    if services is not None:
        services.restart_recovery_ready = False
    runner._startup_recovery_task = asyncio.create_task(
        _recover_after_restart(
            runner,
            tracker,
            reconcile_agent_runs_after_restart=reconcile_agent_runs_after_restart,
            reap_orphaned_srt_runners=reap_orphaned_srt_runners,
            recover_agent_completion_subscribers=recover_agent_completion_subscribers,
        ),
        name="restart-recovery",
    )
    runner._startup_recovery_task.add_done_callback(_observe_restart_recovery)
    runner._worktree_recovery_task = asyncio.create_task(
        _recover_deleting_worktrees_after_start(runner),
        name="worktree-delete-recovery",
    )
    _schedule_workflow_skill_prewarm(runner)
    if tracker:
        tracker.finish()
    if services is not None:
        services.startup_ready = True
    logger.info("Subsystem initialization complete")
