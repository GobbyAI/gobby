"""Service start ops a worker serves to the native start list.

Each start op reads its runner from the worker owner context and starts one entry of the
compiled worker start list (``tests/contracts/worker_start_list.json``) by calling the
Python function that starts it in Python mode. Every domain module is imported at call
time inside the op that uses it, so importing this module loads no other gobby module.

An op returns ``{"entry": <id>, "ran": <bool>, "result": <value>}``. A failure is swallowed
only where Python mode degrades it: the tracked starts (``_run_tracked_start``,
``_run_tracked_start_async`` and ``_start_tracked_service``) and the message processor's
start, which logs, clears the processor and returns ``ran`` false. Any other raise reaches
the facade as ``op_failed``. A node runner skips the hub-only phases
(``HUB_ONLY_STARTUP_PHASES``) as Python mode's ``hub_only_phase`` does.

``communications_send`` is no start op: it carries the native communications family's
adapter sends and answers with its own tagged outcome.
"""

from __future__ import annotations

import asyncio
import inspect
import logging
import time
import weakref
from contextlib import nullcontext
from typing import TYPE_CHECKING, Any

if TYPE_CHECKING:
    import uvicorn

    from gobby.runner_lifecycle_startup import StartupTracker

logger = logging.getLogger(__name__)

# The bound on the message processor's start, as activate() bounds it in Python mode.
PROCESSOR_START_TIMEOUT_SECONDS = 4.5
# The poll interval of the wait for the listener, as run_daemon polls it.
_BIND_POLL_SECONDS = 0.01
# uvicorn's graceful drain bound, as run_daemon sets it.
UVICORN_DRAIN_TIMEOUT_SECONDS = 15

# Serve tasks that http_serve cancelled because their listener ended unannounced.
_LISTENER_LOST: weakref.WeakSet[asyncio.Task[Any]] = weakref.WeakSet()


def _ran(entry: str, result: object = None) -> dict[str, Any]:
    return {"entry": entry, "ran": True, "result": result}


def _not_run(entry: str, result: object = None) -> dict[str, Any]:
    return {"entry": entry, "ran": False, "result": result}


def _skips_hub_only(runner: Any, name: str) -> bool:
    """Whether a node runner skips the hub-only phase ``name``, as hub_only_phase does."""
    from gobby.runner_lifecycle_subsystems import HUB_ONLY_STARTUP_PHASES

    if name in HUB_ONLY_STARTUP_PHASES and runner.bootstrap_config.run_mode() == "node":
        logger.info("skipping hub-only %s in node mode", name)
        return True
    return False


def _runner() -> Any:
    from gobby.worker.gate import current_owner

    return current_owner()


def _tracker() -> StartupTracker | None:
    from gobby import runner_lifecycle

    return runner_lifecycle.get_startup_tracker()


def _op_tracker() -> StartupTracker:
    """A tracker for one start op, so its reply can name a failure the tracked start recorded."""
    from gobby.runner_lifecycle_startup import StartupTracker

    return StartupTracker()


def _reported(reply: dict[str, Any], tracker: StartupTracker, error_id: str) -> dict[str, Any]:
    """Name ``error_id`` in the reply when ``tracker`` recorded an error; the text stays in the log."""
    if tracker.errors:
        reply["errors"] = [error_id]
    return reply


def _http_services(runner: Any) -> Any:
    return getattr(getattr(runner, "http_server", None), "services", None)


def listener_lost(task: asyncio.Task[Any]) -> bool:
    """Whether http_serve cancelled ``task`` because its bound listener ended unannounced."""
    return task in _LISTENER_LOST


async def start_message_processor() -> dict[str, Any]:
    """Admit and start the current message processor on the owner loop.

    The admission flag is set before the processor is read, and activate() publishes its
    processor before it reads the flag, so a revision racing this op is started by one of
    the two. A failed start degrades as Python mode's activation does: the processor is
    cleared if it is still current, the failure is logged, and the list continues.
    """
    runner = _runner()
    runner.processor_start_admitted = True
    processor = runner.message_processor
    if processor is None:
        return _not_run("message_processor")
    try:
        await asyncio.wait_for(processor.start(), PROCESSOR_START_TIMEOUT_SECONDS)
    except Exception as exc:
        if runner.message_processor is processor:
            runner.message_processor = None
        error = str(exc) or type(exc).__name__
        logger.warning("Message processor start failed; tracking stays off: %s", error)
        return {"entry": "message_processor", "ran": False, "result": None, "error": error}
    return _ran("message_processor")


async def start_owner_loop_bindings() -> dict[str, Any]:
    """Bind the owner loop fields and the loop-owned dispatch services."""
    from gobby.agents.terminal_delivery import (
        configure_terminal_delivery_offload,
        reopen_terminal_delivery_admission,
    )

    runner = _runner()
    loop = asyncio.get_running_loop()
    runner.main_loop = loop
    database = getattr(runner, "database", None)
    workspace_ops = getattr(getattr(runner, "websocket_server", None), "workspace_ops", None)
    if workspace_ops is not None and database is not None:
        from gobby.runner_broadcasting import setup_pane_label_broadcasting

        setup_pane_label_broadcasting(database, workspace_ops, loop=loop)
    http_services = _http_services(runner)
    if http_services is not None:
        http_services.main_loop = loop
    reopen_terminal_delivery_admission()
    configure_terminal_delivery_offload(
        async_offload=runner.db_executor.run,
        sync_submit=runner.db_executor.submit,
        owner_loop=loop,
    )
    runner.wake_dispatcher.bind_owner_loop(loop)
    wake_replay_coordinator = getattr(runner, "wake_replay_coordinator", None)
    if wake_replay_coordinator is not None:
        wake_replay_coordinator.bind_owner_loop(loop)
    return _ran("owner_loop_bindings")


async def start_coordination_waits() -> dict[str, Any]:
    """Build and start the coordination wait service, as run_daemon does for a hub database."""
    from gobby.events.coordination_waits import CoordinationWaitService
    from gobby.storage.coordination_waits import CoordinationWaitManager
    from gobby.storage.hub.postgres import PostgresHubDatabase
    from gobby.utils.machine_id import require_machine_id

    runner = _runner()
    database = getattr(runner, "database", None)
    if not isinstance(database, PostgresHubDatabase):
        return _not_run("coordination_waits")
    runner.coordination_wait_service = CoordinationWaitService(
        CoordinationWaitManager(database),
        runner.completion_registry,
        require_machine_id(),
        database.open_runtime_async_connection,
    )
    await runner.coordination_wait_service.start()
    return _ran("coordination_waits")


async def start_http_serve(*, lifespan: tuple[str, ...]) -> dict[str, Any]:
    """Store the lifespan start list, then serve HTTP until the listener is bound.

    The server and its serve task are kept on the runner as ``worker_http_server`` and
    ``worker_http_task``. Once bound, a listener that ends while no shutdown was requested
    cancels the serve task that ran this op, and the worker exits 1 (``run_gobby``).
    """
    from gobby import runner_lifecycle, runner_lifecycle_subsystems
    from gobby.servers.uvicorn_shutdown import install_uvicorn_shutdown_filter

    runner = _runner()
    runner.http_server.services.worker_start_list = frozenset(lifespan)
    # As run_daemon does; the worker process ends with its stop, so nothing removes it.
    install_uvicorn_shutdown_filter(
        lambda: bool(getattr(runner.http_server.services, "shutdown_in_progress", False))
    )
    server = build_worker_server(runner)
    serve_task = asyncio.current_task()
    server_task = asyncio.create_task(runner_lifecycle._serve_http(server), name="http-server")
    runner.worker_http_server = server
    runner.worker_http_task = server_task
    while not server.started and not server_task.done() and not runner._shutdown_requested:
        await asyncio.sleep(_BIND_POLL_SECONDS)
    if not server.started:
        if not server_task.done():
            server.should_exit = True
            raise RuntimeError("HTTP server shutdown was requested before it bound")
        failure = server_task.result()
        raise RuntimeError(f"HTTP server failed before binding ({failure!r})") from failure

    def observe_server_exit(task: asyncio.Task[BaseException | None]) -> None:
        if runner._shutdown_requested:
            return
        outcome = "cancelled" if task.cancelled() else repr(task.result())
        logger.error("HTTP server exited unexpectedly (%s); ending the worker", outcome)
        if serve_task is not None:
            _LISTENER_LOST.add(serve_task)
            serve_task.cancel()

    server_task.add_done_callback(observe_server_exit)
    runner.http_bound_at_ms = int(time.time() * 1000)
    # The lifespan set the hook manager before the bind. The prewarm runs in the background;
    # the ordered stop cancels and awaits it (stop_restart_recovery).
    runner._skill_prewarm_task = runner_lifecycle_subsystems._schedule_workflow_skill_prewarm(
        runner
    )
    return _ran("http_serve", {"bound": True})


async def start_web_chat_runtime() -> dict[str, Any]:
    """Start the daemon-owned web chat runtime."""
    from gobby import runner_lifecycle

    await runner_lifecycle._start_web_chat_runtime(_runner())
    return _ran("web_chat_runtime")


async def start_generation_endpoint_health() -> dict[str, Any]:
    """Start the generation endpoint health task, as the periodic start does."""
    runner = _runner()
    coordinator = getattr(_http_services(runner), "generation_endpoint_health", None)
    run = getattr(coordinator, "run", None)
    refresh_loop = run(lambda: runner._shutdown_requested) if callable(run) else None
    if not inspect.iscoroutine(refresh_loop):
        return _not_run("generation_endpoint_health")
    runner._generation_endpoint_health_task = asyncio.create_task(
        refresh_loop, name="generation-endpoint-health"
    )
    return _ran("generation_endpoint_health")


async def start_terminal_host() -> dict[str, Any]:
    """Adopt or spawn the terminal host."""
    from gobby import runner_lifecycle_subsystems as subsystems
    from gobby.runner_lifecycle_startup import timed_startup_phase

    runner = _runner()
    tracker = _op_tracker()
    await timed_startup_phase("terminal_host", subsystems._start_terminal_host(runner, tracker))
    return _reported(_ran("terminal_host"), tracker, "terminal_host")


async def start_websocket_server() -> dict[str, Any]:
    """Start the WebSocket server task."""
    from gobby import runner_lifecycle_subsystems as subsystems

    runner = _runner()
    tracker = _tracker()
    subsystems._run_tracked_start(
        lambda: subsystems._start_websocket_server(runner, tracker), "WebSocket server", tracker
    )
    return _ran("websocket_server")


async def start_mcp_connections() -> dict[str, Any]:
    """Connect the configured MCP servers."""
    from gobby import runner_lifecycle_subsystems as subsystems
    from gobby.runner_lifecycle_startup import timed_startup_phase

    runner = _runner()
    tracker = _op_tracker()
    await timed_startup_phase("mcp_connections", subsystems._connect_mcp_servers(runner, tracker))
    return _reported(_ran("mcp_connections"), tracker, "mcp_servers")


async def start_code_index_bm25() -> dict[str, Any]:
    """Repair the code index BM25 projection; the result says whether it is ready."""
    from gobby import runner_lifecycle_subsystems as subsystems
    from gobby.runner_lifecycle_startup import timed_startup_phase

    runner = _runner()
    if _skips_hub_only(runner, "code_index_bm25"):
        # Not ready, so the code index tasks are skipped too.
        return _not_run("code_index_bm25", False)
    tracker = _op_tracker()
    ready = await timed_startup_phase(
        "code_index_bm25", subsystems._repair_code_index_bm25(runner, tracker)
    )
    return _reported(_ran("code_index_bm25", bool(ready)), tracker, "code_index_bm25")


async def start_embedding_check() -> dict[str, Any]:
    """Check the embedding service."""
    from gobby import runner_lifecycle_subsystems as subsystems
    from gobby.runner_lifecycle_startup import timed_startup_phase

    runner = _runner()
    tracker = _op_tracker()
    await timed_startup_phase(
        "embedding_check", subsystems._check_embedding_service(runner, tracker)
    )
    return _reported(_ran("embedding_check"), tracker, "embeddings")


async def start_expansion_cleanup() -> dict[str, Any]:
    """Clean up stale expansion runs."""
    from gobby import runner_lifecycle_subsystems as subsystems
    from gobby.runner_lifecycle_startup import timed_startup_phase

    runner = _runner()
    if _skips_hub_only(runner, "expansion_cleanup"):
        return _not_run("expansion_cleanup")
    await timed_startup_phase(
        "expansion_cleanup", subsystems._cleanup_stale_expansion_runs_on_startup(runner)
    )
    return _ran("expansion_cleanup")


async def start_vector_store() -> dict[str, Any]:
    """Initialize the vector store."""
    from gobby import runner_lifecycle_subsystems as subsystems
    from gobby.runner_lifecycle_startup import timed_startup_phase
    from gobby.runner_maintenance import rebuild_vector_store

    runner = _runner()
    if _skips_hub_only(runner, "vector_store"):
        return _not_run("vector_store")
    await timed_startup_phase(
        "vector_store",
        subsystems._initialize_vector_store(runner, rebuild_vector_store, _tracker()),
    )
    return _ran("vector_store")


async def start_code_index_tasks(*, bm25_ready: bool) -> dict[str, Any]:
    """Start the code index tasks when the BM25 projection is ready."""
    if not bm25_ready:
        return _not_run("code_index_tasks")
    from gobby import runner_lifecycle_subsystems as subsystems

    runner = _runner()
    tracker = _op_tracker()
    subsystems._run_tracked_start(
        lambda: subsystems._start_code_index_tasks(runner, tracker), "Code index tasks", tracker
    )
    return _reported(_ran("code_index_tasks"), tracker, "code_index_tasks")


async def start_ui_development_server() -> dict[str, Any]:
    """Start the UI development server when it is enabled."""
    from gobby import runner_lifecycle_subsystems as subsystems
    from gobby.runner_lifecycle_startup import timed_startup_phase

    runner = _runner()
    tracker = _op_tracker()
    await timed_startup_phase(
        "ui_development_server",
        subsystems._run_tracked_start_async(
            lambda: asyncio.to_thread(subsystems._maybe_start_ui_dev_server, runner),
            "UI development server",
            tracker,
        ),
    )
    return _reported(_ran("ui_development_server"), tracker, "ui_development_server")


async def start_startup_ready() -> dict[str, Any]:
    """Mark startup ready."""
    runner = _runner()
    tracker = _tracker()
    if tracker is not None:
        tracker.finish()
    services = _http_services(runner)
    if services is not None:
        services.startup_ready = True
    return _ran("startup_ready")


async def communications_start() -> dict[str, Any] | None:
    """Hold inbound communications, then start the communications manager.

    Outbound setup completes, so the barrier's replay can send; inbound polling and pushed
    deliveries wait for ``communications_inbound_open``. A start failure is logged and returns
    ``{"errors": ["communications"]}`` normally, as Python mode's tracked start does. A node
    runner skips it, as Python mode's hub_only_phase does.
    """
    from gobby import runner_lifecycle_subsystems as subsystems

    runner = _runner()
    if _skips_hub_only(runner, "communications_start"):
        return None
    manager = getattr(runner, "communications_manager", None)
    if manager is None:
        return None
    manager._lifecycle.hold_inbound()
    tracker = _op_tracker()
    await subsystems._start_tracked_service(manager, "Communications manager", tracker)
    return {"errors": ["communications"]} if tracker.errors else None


def communications_inbound_open() -> None:
    """Open inbound communications held since communications_start. Idempotent."""
    manager = getattr(_runner(), "communications_manager", None)
    if manager is None:
        return
    try:
        manager._lifecycle.open_inbound()
    except Exception as exc:
        logger.exception("Communications inbound open failed: %s", exc)
        tracker = _tracker()
        if tracker is not None:
            tracker.error("Communications inbound", str(exc))


async def communications_send(
    mode: str,
    channel_name: str,
    content: str,
    session_id: str | None,
    metadata: dict[str, Any] | None,
    conversation_id: str | None,
    content_type: str | None,
) -> dict[str, Any]:
    """Carry one native adapter send to the communications manager until COMMS-2 activates.

    ``mode`` message calls ``send_message`` and proactive calls ``send_proactive``; the op's
    decoder refuses any other mode. The reply is a tagged outcome, because a raise reaches
    the caller only as ``op_failed`` text: ``sent`` or ``failed`` with the stored message,
    ``not_found`` for ``ChannelNotFoundError``, ``invalid`` for any other ``ValueError``
    (both with the exception's text and class name), and ``unavailable`` without a manager.
    Any other exception raises.
    """
    from dataclasses import asdict

    manager = getattr(_runner(), "communications_manager", None)
    if manager is None:
        return {"outcome": "unavailable", "message": None, "error": None, "error_type": None}
    from gobby.communications.models import ChannelNotFoundError

    try:
        if mode == "message":
            message = await manager.send_message(
                channel_name, content, session_id=session_id, metadata=metadata
            )
        else:
            if conversation_id is None:
                raise ValueError("A proactive send requires a conversation_id")
            message = await manager.send_proactive(
                channel_name=channel_name,
                conversation_id=conversation_id,
                content=content,
                content_type=content_type if content_type is not None else "text",
            )
    except ChannelNotFoundError as exc:
        return _send_refusal("not_found", exc)
    except ValueError as exc:
        return _send_refusal("invalid", exc)
    return {
        "outcome": "sent" if message.status == "sent" else "failed",
        "message": asdict(message),
        "error": message.error,
        "error_type": None,
    }


def _send_refusal(outcome: str, exc: ValueError) -> dict[str, Any]:
    return {
        "outcome": outcome,
        "message": None,
        "error": str(exc),
        "error_type": type(exc).__name__,
    }


def build_worker_server(runner: Any) -> uvicorn.Server:
    """Build the worker's uvicorn server as run_daemon builds it, with signals left to Gobby."""
    import uvicorn

    from gobby.runner_backend import backend_bind
    from gobby.servers.websocket_protocol import WebSocketProtocol

    backend = backend_bind(runner.bootstrap_config)
    config = uvicorn.Config(
        runner.http_server.app,
        host=backend.host,
        port=runner.http_server.port,
        log_level="warning",
        access_log=False,
        ws=WebSocketProtocol,
        timeout_graceful_shutdown=UVICORN_DRAIN_TIMEOUT_SECONDS,
        # The front door replaces every client forwarding header with the peer it observed;
        # only a loopback caller may set request.client.
        proxy_headers=True,
        forwarded_allow_ips="127.0.0.1,::1",
    )
    server = uvicorn.Server(config)
    # Gobby owns process signals, as in run_daemon.
    object.__setattr__(server, "capture_signals", nullcontext)
    return server
