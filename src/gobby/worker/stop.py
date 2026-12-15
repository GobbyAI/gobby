"""Worker stop: Python's SIGTERM shutdown, armed when a marked worker reaches READY.

Before READY, SIGTERM keeps Python's default action, as in Python mode's create window. At
READY, ``serve_worker`` arms the stop: Python's signal handlers, one shutdown task and the event
that worker ops race their work against. This module is imported only by a marked worker, and
it imports the runner modules only inside the functions that need them.
"""

from __future__ import annotations

import asyncio
import contextlib
import importlib
import logging
import weakref
from collections.abc import Callable
from dataclasses import dataclass, field
from typing import Any, Final

from gobby.worker.mailbox import close_wake_jobs

__all__ = [
    "arm_stop",
    "frame_abandoned",
    "is_stopping",
    "settle_stop",
    "shutdown_requested_event",
]

logger = logging.getLogger(__name__)

SHUTDOWN_ENTRY: Final = "worker stop: shutdown entry"
# How long the stop waits for the frame in flight before it abandons that frame's reply.
FRAME_WAIT_SECONDS: Final = 1.0
# How often the stop checks the runner's shutdown flag, as run_daemon's wait loop does.
REQUEST_POLL_SECONDS: Final = 0.5
# The logged source when the channel ends with no stop requested.
CHANNEL_EOF_SOURCE: Final = "worker_channel_eof"


@dataclass
class _StopState:
    """One runner's stop: the request event, the stop task and how far the stop has gone."""

    event: asyncio.Event = field(default_factory=asyncio.Event)
    stopping: bool = False
    abandoned: bool = False
    task: asyncio.Task[None] | None = None


_STATES: weakref.WeakKeyDictionary[object, _StopState] = weakref.WeakKeyDictionary()


def _state(runner: object) -> _StopState:
    state = _STATES.get(runner)
    if state is None:
        state = _StopState()
        _STATES[runner] = state
    return state


def shutdown_requested_event(runner: object) -> asyncio.Event:
    """The event the armed SIGTERM handler sets for ``runner``.

    Worker ops race their work against it, so an op in flight gives up the frame lock as soon as
    a stop is requested. ``runner._shutdown_requested`` stays the plain flag.
    """
    return _state(runner).event


def is_stopping(runner: object) -> bool:
    """Whether the stop task for ``runner`` has begun; the serve loop refuses frames from then."""
    return _state(runner).stopping


def frame_abandoned(runner: object) -> bool:
    """Whether the stop stopped waiting for the frame in flight, so its reply is not written."""
    return _state(runner).abandoned


def arm_stop(runner: object, frame_lock: asyncio.Lock, close_channel: Callable[[], None]) -> None:
    """Arm Python's SIGTERM shutdown for ``runner``; ``frame_lock`` guards each served frame.

    Installs Python's signal handlers, whose intent callback is ``runner.request_shutdown`` and
    whose shutdown callback sets ``shutdown_requested_event(runner)``, and starts the one task
    that runs the shutdown once that event is set. ``close_channel`` ends the serve loop.
    """
    from gobby import runner_maintenance

    target: Any = runner
    state = _state(runner)
    if state.task is not None:
        return
    # Load the shutdown chain now, so a SIGTERM spends none of its budget on imports.
    _load_shutdown_modules()
    runner_maintenance.setup_signal_handlers(
        state.event.set, shutdown_intent_callback=target.request_shutdown
    )
    state.task = asyncio.get_running_loop().create_task(
        _stop_when_requested(target, state, frame_lock, close_channel), name="worker-stop"
    )


async def settle_stop(runner: object, *, channel_ended: bool = False) -> None:
    """Settle the stop task when the serve loop ends.

    A requested stop runs to its end. A request is the event or the runner's shutdown flag,
    which an HTTP stop sets before the stop's poll sees it. ``channel_ended`` means the serve
    loop ended on its own (end of stream, a broken frame or a lost peer), not by a cancel. An
    unrequested end runs the same stop locally: it logs the source, calls ``request_shutdown``
    and runs the shutdown sequence with its child reap and existing budget. It writes no shared
    intent marker, because the end does not prove gdaemon died. An unrequested stop under a
    cancel is cancelled.
    """
    state = _state(runner)
    task = state.task
    try:
        if task is None or task.done():
            return
        if getattr(runner, "_shutdown_requested", False):
            state.event.set()
        if not state.event.is_set() and channel_ended:
            from gobby.shutdown_intent import ShutdownIntent

            target: Any = runner
            # A channel end does not prove gdaemon died, so the stop stays local: the shared
            # intent marker belongs to the supervisor, whose crash handling decides what follows.
            logger.warning(
                "worker stop: %s with no stop requested; stopping locally", CHANNEL_EOF_SOURCE
            )
            target.request_shutdown(ShutdownIntent.STOP)
            state.event.set()
        if not state.event.is_set():
            task.cancel()
        await asyncio.wait({task})
    finally:
        await close_wake_jobs(runner)


async def _stop_when_requested(
    runner: Any, state: _StopState, frame_lock: asyncio.Lock, close_channel: Callable[[], None]
) -> None:
    await _stop_requested(runner, state)
    state.stopping = True
    try:
        await asyncio.wait_for(frame_lock.acquire(), FRAME_WAIT_SECONDS)
    except TimeoutError:
        state.abandoned = True
    else:
        # Taken only to wait out the frame in flight; a frame queued behind it is refused.
        frame_lock.release()
    if not getattr(runner, "_shutdown_requested", False):
        # The intent callback did not record the request, so record it without an intent.
        runner.request_shutdown()
    logger.info(SHUTDOWN_ENTRY)
    try:
        await close_wake_jobs(runner)
        await _shutdown_runner(runner)
    except Exception:
        logger.exception("worker stop: the shutdown sequence raised")
    finally:
        close_channel()


async def _stop_requested(runner: Any, state: _StopState) -> None:
    """Return once SIGTERM sets the event or a request sets ``runner._shutdown_requested``.

    An HTTP stop only calls ``runner.request_shutdown``, as in Python mode, where run_daemon polls
    the flag. The stop polls it at the same interval, and sets the event when the flag is seen,
    so worker ops racing the event see that request too.
    """
    while not state.event.is_set():
        if getattr(runner, "_shutdown_requested", False):
            state.event.set()
            return
        with contextlib.suppress(TimeoutError):
            await asyncio.wait_for(state.event.wait(), REQUEST_POLL_SECONDS)


async def _not_served() -> None:
    return None


_SHUTDOWN_MODULES: Final = (
    "gobby.runner_lifecycle_processes",
    "gobby.runner_lifecycle_shutdown",
    "gobby.runner_pid_file",
    "gobby.telemetry",
    "gobby.worker.services",
    "uvicorn",
    "gobby.servers.websocket_protocol",
)


def _load_shutdown_modules() -> None:
    for name in _SHUTDOWN_MODULES:
        importlib.import_module(name)


async def _shutdown_runner(runner: Any) -> None:
    """Run Python's shutdown sequence with run_daemon's callbacks.

    The marked worker owns no PID file, so its cleanup is a no-op and its ownership is
    supervised. Before http_serve stored a server, an unstarted one and a finished task stand
    in, so the sequence's server steps return at once.
    """
    from gobby import runner_lifecycle_shutdown
    from gobby.runner_lifecycle_processes import _reap_remaining_child_processes
    from gobby.runner_pid_file import SupervisedPidOwnership
    from gobby.telemetry import shutdown_telemetry
    from gobby.worker.services import UVICORN_DRAIN_TIMEOUT_SECONDS, build_worker_server

    server = getattr(runner, "worker_http_server", None)
    server_task = getattr(runner, "worker_http_task", None)
    if server is None or server_task is None:
        server = build_worker_server(runner)
        server_task = asyncio.create_task(_not_served())
        await server_task
        runner.worker_http_server = server
        runner.worker_http_task = server_task
    await runner_lifecycle_shutdown.shutdown_daemon_services(
        runner,
        server,
        server_task,
        UVICORN_DRAIN_TIMEOUT_SECONDS,
        await_critical_stop_hook_grace_window=(
            runner_lifecycle_shutdown._await_critical_stop_hook_grace_window
        ),
        shutdown_websocket_server=runner_lifecycle_shutdown._shutdown_websocket_server,
        reap_remaining_child_processes=_reap_remaining_child_processes,
        shutdown_telemetry=shutdown_telemetry,
        cleanup_pid_file=_no_pid_file,
        ownership_resolution=SupervisedPidOwnership(),
    )


def _no_pid_file() -> None:
    """The marked worker's PID cleanup: the supervisor owns the PID file."""
