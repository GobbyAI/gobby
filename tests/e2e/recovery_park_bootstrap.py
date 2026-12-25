"""Park or raise one recovery step of the genuine runner, and observe its wake seams.

The full-daemon harness runs this script in the backend argv in place of
``readiness_bootstrap.py``, which it then runs unchanged. At process entry it writes
``<home>/recovery-booted`` and appends ``{"pid": <pid>}`` to ``<home>/recovery-boots.jsonl``, so
the file counts every worker the supervisor spawns. It reads ``<home>/recovery-park.json``:

- ``step`` and ``action`` (``park``, ``raise`` or ``fail_run_lookup``). A park or a raise replaces
  the slot's target on its defining module or class, on every loaded module attribute that is the
  original, and on every ``init_subsystems`` keyword default that is the original. A parked target
  writes ``<home>/recovery-parked`` and waits; a raising one writes ``<home>/recovery-raised`` and
  raises, and with ``once`` it raises only while that file is absent and otherwise calls the
  original, so a replacement worker runs the step. ``fail_run_lookup`` wraps the classification
  so that its lookup of ``run_id`` raises and writes ``<home>/recovery-lookup-failed``; with
  ``once`` it fails only while that file is absent.
- ``transport: record`` replaces the web chat registry's wake with a fake that appends to
  ``<home>/recovery-transport.jsonl`` and answers delivered, and appends the live-wake and
  subscriber-removal acknowledgements to ``<home>/recovery-acks.jsonl`` before calling the
  originals.

- ``drain`` records the stop: each run of the installed signal handlers' shutdown callback, the
  shutdown sequence's entry with the runner's intent, and the process's clean exit, as
  ``{"pid", "event": "signal" | "shutdown" | "exit"}`` lines in ``<home>/recovery-drain.jsonl``,
  and every frame the worker's serve loop reads, as ``{"pid", "command", "op", "stopping"}`` lines
  in ``<home>/recovery-frames.jsonl``. Its ``park`` names one drain point (``step``), a ``mode``
  (``block`` sleeps on the calling thread, ``yield`` on the event loop) and ``release``: the first
  call there writes ``<home>/recovery-parked`` and waits, until ``<home>/recovery-release`` exists
  when ``release`` is set and otherwise until the process ends; then it calls the original.
  ``session_end`` gives the stopping WebSocket server one chat session and records each
  SESSION_END it fires as a ``session_end`` event. ``frame_wait`` replaces the seconds the stop
  waits for the frame in flight.

The test removes the park file before it relaunches a killed daemon, so the fakes every worker
start installs, that relaunch included, come from ``<home>/recovery-fakes.json``:

- ``probe: idle_empty`` makes every session's activity read an idle, empty composer.
- ``panes`` lists ``{"session_id", "run_id", "project_id", "command"}`` entries. Once the runner's
  terminal host has started, each pane without a pending or live row (its run's terminal when
  ``run_id`` is set, otherwise its session's) is opened on that host as a real pane running
  ``command``, and a run's pane becomes that run's terminal. Each start appends
  ``{"pid", "session_id", "opened", "state", ...}`` to ``<home>/recovery-panes.jsonl``, so a later
  start records the state the host's reconcile left the row in. Each pane opens once the host
  event reader has recovered the started host's events, whose settlement kills a pane still
  mid-spawn.
- ``agent_cli`` names an agent CLI: a link by that name to the panes' program, in
  ``<home>/recovery-agent-bin`` at the front of the worker's PATH, makes the pane's program the
  CLI's installed build, so a wake's target check admits the pane.

In every case ``gobby.worker.recovery._set_restart_recovery_ready`` is wrapped to write
``<home>/recovery-ready.json`` with the ``failed_steps`` it was called with. Under
``transport: record`` it also appends, per pid, the sessions that hold a live-wake variable and
the completion subscriber rows at that moment to ``<home>/recovery-ready.jsonl``.
"""

from __future__ import annotations

import asyncio
import atexit
import functools
import importlib
import inspect
import json
import os
import sys
import time
from collections.abc import Callable
from pathlib import Path
from typing import Any

REPO = Path(__file__).resolve().parents[2]
BOOTED = "recovery-booted"
BOOTS = "recovery-boots.jsonl"
PARK = "recovery-park.json"
PARKED = "recovery-parked"
BACK_PARK_ARM = "recovery-arm-back-park.json"
RAISED = "recovery-raised"
LOOKUP_FAILED = "recovery-lookup-failed"
READY = "recovery-ready.json"
READY_LOG = "recovery-ready.jsonl"
TRANSPORT = "recovery-transport.jsonl"
ACKS = "recovery-acks.jsonl"
SUBSYSTEMS = "gobby.runner_lifecycle_subsystems"
READY_TARGET = ("gobby.worker.recovery", "_set_restart_recovery_ready")
CLASSIFICATION_STEP = "hook_barrier_classification"
CLASSIFICATION = ("gobby.runner_hook_replay", "classify_hook_replay_barrier")
PROBE_TARGET = ("gobby.runner_init.wake_activity", "probe_terminal_activity")
WAKE_TRANSPORT = (
    "gobby.servers.websocket.chat.session_registry",
    "WebChatSessionRegistry.wake_session",
)
LIVE_WAKE_ACK = ("gobby.events.wake", "WakeDispatcher._record_live_wake")
SUBSCRIBER_ACK = (
    "gobby.storage.pipeline_subscribers",
    "PipelineCompletionSubscriberMixin.remove_completion_subscribers",
)
LIVE_WAKE_VARIABLE = "live_wake_sent_at"
STAGED_HANDOFF_VARIABLE = "set_handoff_pending"
# Each pane opens on the started terminal host, so its row is live on the host's epoch.
PANE_TARGET = (SUBSYSTEMS, "_start_terminal_host")
PANES = "recovery-panes.jsonl"
FAKES = "recovery-fakes.json"
PANE_RECOVERY_WAIT_SECONDS = 30.0
AGENT_BIN = "recovery-agent-bin"
DRAIN_LOG = "recovery-drain.jsonl"
FRAMES = "recovery-frames.jsonl"
RELEASE = "recovery-release"
REQUESTS = "recovery-requests.jsonl"
REPLACEMENT_ARM = "recovery-arm-replacement"
REPLACEMENT_PARKED = "recovery-replacement-parked"
REPLACEMENT_RELEASE = "recovery-release-replacement"
ROUTES_TARGET = ("gobby.servers._app_routes", "register_routes")
HOOKS = "recovery-hooks.jsonl"
STOP_HOOK_TARGET = ("gobby.hooks.event_handlers._agent", "AgentEventHandlerMixin.handle_stop")
SHUTDOWN = "gobby.runner_lifecycle_shutdown"
FRAME_TARGET = ("gobby.worker.channel", "_Serving.serve_frame")
SIGNAL_TARGET = ("gobby.runner_maintenance.lifecycle", "setup_signal_handlers")
SHUTDOWN_TARGET = (SHUTDOWN, "shutdown_daemon_services")
WEBSOCKET = "gobby.servers.websocket.server"
CHAT_STOP_TARGET = (WEBSOCKET, "WebSocketServer.stop")
SESSION_END_TARGET = (WEBSOCKET, "WebSocketServer._fire_session_end")
PROBE_CHAT = "drain-probe"
# The drain points a ``drain`` park can name, each the call that opens it.
DRAIN_TARGETS: dict[str, tuple[str, str]] = {
    "handshake": ("gobby.worker.facade", "WorkerFacade._handshake"),
    "initialize_phase": ("gobby.runner_init", "init_startup_content"),
    "owner_loop_bindings": ("gobby.worker.services", "start_owner_loop_bindings"),
    "start_op": ("gobby.worker.services", "start_web_chat_runtime"),
    "hold_notice": ("gobby.sessions.daemon_notices", "send_hold_notice_if_restarting"),
    "stop_hook_grace": (SHUTDOWN, "_await_critical_stop_hook_grace_window"),
    # The first await after the HTTP admission close.
    "admission_closed": ("gobby.servers.http", "HTTPServer._cleanup_pending_interactions"),
    "terminal_delivery_finalizers": (SHUTDOWN, "_run_terminal_delivery_finalizers"),
}
DRAIN_MODES = ("block", "yield")
# The Python leg's readiness is an inline assignment, so its park sits after the last call
# before it; the Rust leg's readiness op calls the helper.
TARGETS: dict[str, tuple[tuple[str, str, bool], ...]] = {
    # The communications start is the first call of the Python leg's recovery task and the Rust
    # leg's own op. Both run with no communications manager configured, so the park sits at entry.
    "communications_start": (
        (SUBSYSTEMS, "_recover_after_restart", False),
        ("gobby.worker.services", "communications_start", False),
    ),
    "hook_inbox_drain": (("gobby.hooks.inbox", "drain_hook_inbox_barrier", False),),
    CLASSIFICATION_STEP: ((*CLASSIFICATION, False),),
    "restart_session_reconciliation": (
        ("gobby.events.wake", "WakeDispatcher.reconcile_restart_active_sessions", False),
    ),
    "dead_handoff_resume": ((SUBSYSTEMS, "_resume_dead_handoff_dispatches", False),),
    "wake_replay_open": (("gobby.events.wake_recovery", "WakeReplayCoordinator.open", False),),
    "feedback_orphan_mark": (
        ("gobby.feedback.storage", "FeedbackReviewStore.mark_running_interrupted", False),
    ),
    "memory_dream_reconcile": (
        ("gobby.memory.dream.cron", "reconcile_interrupted_dream_runs", False),
    ),
    # The delete recovery runs in its own task, so this park sits inside that task.
    "worktree_delete_recovery": ((SUBSYSTEMS, "_recover_deleting_worktrees_after_start", False),),
    "agent_run_reconciliation": (
        ("gobby.runner_lifecycle_reconcile", "_reconcile_agent_runs_after_restart", False),
    ),
    "sandbox_reaping": (
        ("gobby.runner_lifecycle_agents", "_reap_orphaned_srt_runners_on_startup", False),
    ),
    "completion_subscriber_recovery": (
        (
            "gobby.runner_lifecycle_agents",
            "_recover_agent_completion_subscribers_on_startup",
            False,
        ),
    ),
    # The first call of the monitor's startup half in both legs.
    "agent_lifecycle_monitor": (
        (
            "gobby.agents.lifecycle_monitor",
            "AgentLifecycleMonitor.cleanup_stale_pending_runs",
            False,
        ),
    ),
    # The worker's cron startup reconcile op, which opens the manual-run gate once it commits.
    "cron_startup_reconcile": (("gobby.worker.periodic.cron", "startup_reconcile", False),),
    "pipeline_recovery": ((SUBSYSTEMS, "_recover_pipelines", False),),
    "recovery_ready": (
        (SUBSYSTEMS, "_start_system_automation_loop", True),
        (*READY_TARGET, False),
    ),
}


def _signal(home: Path, name: str) -> None:
    (home / name).write_text(str(os.getpid()), encoding="utf-8")


def _append(home: Path, name: str, record: dict[str, Any]) -> None:
    with (home / name).open("a", encoding="utf-8") as log:
        log.write(json.dumps(record) + "\n")


def _park_sync(home: Path) -> None:
    _signal(home, PARKED)
    while True:
        time.sleep(0.1)


async def _park_async(home: Path) -> None:
    _signal(home, PARKED)
    while True:
        await asyncio.sleep(0.1)


def _directive(home: Path, action: str, after: bool, once: bool) -> Callable[[Any], Any]:
    """A wrapper factory: park before the call (or after it), or raise instead of it.

    With ``once`` a raise happens only while ``recovery-raised`` is absent; afterwards, in this
    worker or a replacement, the original runs.
    """

    def raised_before() -> bool:
        return once and (home / RAISED).exists()

    def wrap(original: Any) -> Any:
        if inspect.iscoroutinefunction(original):

            @functools.wraps(original)
            async def directed_async(*args: Any, **kwargs: Any) -> Any:
                if action == "raise":
                    if raised_before():
                        return await original(*args, **kwargs)
                    _signal(home, RAISED)
                    raise RuntimeError("recovery park raise")
                if after:
                    await original(*args, **kwargs)
                await _park_async(home)

            return directed_async

        @functools.wraps(original)
        def directed(*args: Any, **kwargs: Any) -> Any:
            if action == "raise":
                if raised_before():
                    return original(*args, **kwargs)
                _signal(home, RAISED)
                raise RuntimeError("recovery park raise")
            if after:
                original(*args, **kwargs)
            _park_sync(home)

        return directed

    return wrap


def _fail_run_lookup(home: Path, run_id: str, once: bool) -> Callable[[Any], Any]:
    """Wrap the classification so that, during each call, the lookup of ``run_id`` raises."""

    def wrap(original: Any) -> Any:
        @functools.wraps(original)
        async def classified(runner: Any, result: Any) -> Any:
            if once and (home / LOOKUP_FAILED).exists():
                return await original(runner, result)
            storage = runner.agent_runner.run_storage
            lookup = storage.get

            def failing(candidate: str) -> Any:
                if candidate == run_id:
                    _signal(home, LOOKUP_FAILED)
                    raise RuntimeError("recovery park lookup failure")
                return lookup(candidate)

            storage.get = failing
            try:
                return await original(runner, result)
            finally:
                storage.get = lookup

        return classified

    return wrap


def _idle_empty_probe(_original: Any) -> Any:
    from gobby.agents.idle_detector import ComposerRead
    from gobby.events.live_wake import TerminalActivity

    async def probe(_session: Any, _terminal: Any | None) -> TerminalActivity:
        return TerminalActivity(ComposerRead("empty"))

    return probe


def _pane_terminal(runner: Any, pane: dict[str, Any]) -> Any | None:
    """The pane's terminal row in ``pending`` or ``live``, or None."""
    manager = runner.terminal_manager
    if pane.get("run_id"):
        row = runner.database.fetchone(
            "SELECT terminal_id FROM agent_runs WHERE id = %s", (pane["run_id"],)
        )
        terminal_id = row["terminal_id"] if row is not None else None
        terminal = manager.get(str(terminal_id)) if terminal_id is not None else None
        return terminal if terminal is not None and terminal.state in {"pending", "live"} else None
    return manager.get_live_for_session(pane["session_id"])


def _pane_subject(runner: Any, pane: dict[str, Any]) -> dict[str, Any]:
    """What this start found of the pane's session or run before the recovery order ran it."""
    if pane.get("run_id"):
        run = runner.database.fetchone(
            "SELECT status FROM agent_runs WHERE id = %s", (pane["run_id"],)
        )
        return {"run_status": run["status"] if run is not None else None}
    row = runner.database.fetchone(
        """
        SELECT s.status, v.variables::text AS variables
        FROM sessions s LEFT JOIN session_variables v ON v.session_id = s.id
        WHERE s.id = %s
        """,
        (pane["session_id"],),
    )
    if row is None:
        return {"session_status": None}
    variables = json.loads(row["variables"]) if row["variables"] else {}
    marker = variables.get(STAGED_HANDOFF_VARIABLE)
    owner = marker.get("dispatch_owner") if isinstance(marker, dict) else None
    subject: dict[str, Any] = {}
    if pane.get("subscriber"):
        found = runner.database.fetchone(
            "SELECT count(*) AS n FROM completion_subscribers WHERE session_id = %s",
            (pane["session_id"],),
        )
        subject["subscriptions"] = found["n"]
    return {
        **subject,
        "session_status": row["status"],
        "live_wake": LIVE_WAKE_VARIABLE in variables,
        "handoff_claim": (
            None
            if not isinstance(marker, dict)
            else "dead"
            if owner == pane.get("dead_dispatch_owner")
            else "other"
        ),
    }


async def _open_pane(home: Path, runner: Any, pane: dict[str, Any]) -> None:
    """Open the pane on the started host, once: a later start finds its row and records it."""
    from gobby.terminals.lifetime import NATIVE_FIRST_BACKEND
    from gobby.terminals.web_spawn import spawn_web_terminal

    record: dict[str, Any] = {
        "pid": os.getpid(),
        "session_id": pane.get("session_id"),
        "subject": _pane_subject(runner, pane),
    }
    found = _pane_terminal(runner, pane)
    if found is not None:
        _append(home, PANES, {**record, "opened": False, "state": found.state})
        return
    result = await spawn_web_terminal(
        manager=runner.terminal_manager,
        runtime=runner.terminal_runtime_registry.resolve(NATIVE_FIRST_BACKEND),
        project_id=pane["project_id"],
        session_id=pane.get("session_id"),
        rows=24,
        cols=80,
        cwd=str(home),
        command=list(pane["command"]),
    )
    if result.success and pane.get("run_id"):
        runner.database.execute(
            "UPDATE terminals SET agent_run_id = %s WHERE id = %s",
            (pane["run_id"], result.terminal_id),
        )
        runner.database.execute(
            "UPDATE agent_runs SET terminal_id = %s WHERE id = %s",
            (result.terminal_id, pane["run_id"]),
        )
    row = runner.terminal_manager.get(result.terminal_id) if result.terminal_id else None
    _append(
        home,
        PANES,
        {
            **record,
            "opened": result.success,
            "error": result.error,
            "detail": result.error_detail,
            "state": row.state if row is not None else None,
        },
    )


def _install_agent_cli(home: Path, cli: str, executable: str) -> None:
    """Make the panes' program the build of ``cli`` this worker's PATH resolves.

    A wake types only into a pane whose foreground executable is the build the daemon's PATH
    finds for an agent CLI, resolved through links. A link named ``cli`` to the panes' program,
    in a directory leading this process's PATH, makes the pane's program that build.
    """
    directory = home / AGENT_BIN
    directory.mkdir(exist_ok=True)
    link = directory / cli
    if not link.is_symlink():
        link.symlink_to(executable)
    os.environ["PATH"] = f"{directory}{os.pathsep}{os.environ.get('PATH', '')}"


async def _event_reader_recovered(host: Any) -> None:
    """Wait for the host event reader's first gap recovery on the started host.

    That recovery settles an indeterminate spawn: it kills a pane whose row is still pending
    while the host holds it prepared. So a pane opened before it ends can be killed mid-spawn.
    """
    deadline = time.monotonic() + PANE_RECOVERY_WAIT_SECONDS
    while host.host_epoch is None or host.last_event_epoch != host.host_epoch:
        if time.monotonic() >= deadline:
            raise RuntimeError("the host event reader did not recover the started host's events")
        await asyncio.sleep(0.1)


def _open_panes(home: Path, panes: list[dict[str, Any]]) -> Callable[[Any], Any]:
    def wrap(original: Any) -> Any:
        @functools.wraps(original)
        async def started(runner: Any, *args: Any, **kwargs: Any) -> Any:
            result = await original(runner, *args, **kwargs)
            await _event_reader_recovered(runner.terminal_host_manager)
            for pane in panes:
                await _open_pane(home, runner, pane)
            return result

        return started

    return wrap


def _live_wake_holders(runner: Any) -> list[str]:
    rows = runner.session_manager.db.fetchall(
        "SELECT session_id FROM session_variables WHERE variables ? %s",
        (LIVE_WAKE_VARIABLE,),
    )
    return sorted(str(row["session_id"]) for row in rows)


def _subscriber_rows(runner: Any) -> list[dict[str, str]]:
    rows = runner.session_manager.db.fetchall(
        "SELECT completion_id, session_id FROM completion_subscribers"
    )
    return [
        {"completion_id": str(row["completion_id"]), "session_id": str(row["session_id"])}
        for row in rows
    ]


def _record_ready(home: Path, transport: bool) -> Callable[[Any], Any]:
    def wrap(original: Any) -> Any:
        @functools.wraps(original)
        def recorded(runner: Any, failed_steps: tuple[str, ...]) -> Any:
            pid = os.getpid()
            payload = {"pid": pid, "failed_steps": list(failed_steps)}
            temporary_ready = home / f"{READY}.{pid}.tmp"
            temporary_ready.write_text(json.dumps(payload), encoding="utf-8")
            os.replace(temporary_ready, home / READY)
            if transport:
                observed = {
                    "live_wake": _live_wake_holders(runner),
                    "subscribers": _subscriber_rows(runner),
                }
                _append(home, READY_LOG, {**payload, **observed})
            return original(runner, failed_steps)

        return recorded

    return wrap


def _fake_transport(home: Path) -> Callable[[Any], Any]:
    def wrap(_original: Any) -> Any:
        async def wake_session(_registry: Any, session_id: str, *_args: Any) -> dict[str, Any]:
            _append(home, TRANSPORT, {"pid": os.getpid(), "session_id": session_id})
            return {
                "session_id": session_id,
                "conversation_id": "r3-probe",
                "delivered": True,
                "method": "web_chat",
                "queued": True,
            }

        return wake_session

    return wrap


def _live_wake_ack(home: Path) -> Callable[[Any], Any]:
    def wrap(original: Any) -> Any:
        @functools.wraps(original)
        async def acknowledged(dispatcher: Any, session_id: str, submitted_at: Any) -> None:
            record = {"pid": os.getpid(), "ack": "live_wake", "session_id": session_id}
            _append(home, ACKS, record)
            await original(dispatcher, session_id, submitted_at)

        return acknowledged

    return wrap


def _subscriber_ack(home: Path) -> Callable[[Any], Any]:
    def wrap(original: Any) -> Any:
        @functools.wraps(original)
        def acknowledged(
            manager: Any, completion_id: str, *, session_ids: list[str] | None = None
        ) -> None:
            record = {
                "pid": os.getpid(),
                "ack": "subscriber_removed",
                "completion_id": completion_id,
                "session_ids": session_ids,
            }
            _append(home, ACKS, record)
            original(manager, completion_id, session_ids=session_ids)

        return acknowledged

    return wrap


def _drain_event(home: Path, event: str, **detail: Any) -> None:
    _append(home, DRAIN_LOG, {"pid": os.getpid(), "event": event, **detail})


def _released(home: Path, release: bool) -> bool:
    return release and (home / RELEASE).exists()


def _drain_park(
    home: Path, mode: str, release: bool, *, on_park: Callable[[], None] | None = None
) -> Callable[[Any], Any]:
    """Park the first call: ``block`` sleeps on the calling thread, ``yield`` on the event loop.

    With ``release`` the parked call goes on to the original once ``recovery-release`` exists;
    without it, it parks until the process ends. Later calls run the original at once.
    """
    first = [True]

    def take() -> bool:
        if not first[0]:
            return False
        first[0] = False
        if on_park is None:
            _signal(home, PARKED)
        else:
            on_park()
        return True

    def wrap(original: Any) -> Any:
        if inspect.iscoroutinefunction(original):

            @functools.wraps(original)
            async def parked_async(*args: Any, **kwargs: Any) -> Any:
                if take():
                    while not _released(home, release):
                        if mode == "block":
                            time.sleep(0.1)
                        else:
                            await asyncio.sleep(0.1)
                return await original(*args, **kwargs)

            return parked_async
        if mode != "block":
            raise RuntimeError(f"a synchronous drain point parks only in block mode, not {mode!r}")

        @functools.wraps(original)
        def parked(*args: Any, **kwargs: Any) -> Any:
            if take():
                while not _released(home, release):
                    time.sleep(0.1)
            return original(*args, **kwargs)

        return parked

    return wrap


def _park_notice_wake(
    home: Path, mode: str, release: bool, stop_aware: bool, on_park: Callable[[], None]
) -> Callable[[Any], Any]:
    """Park the fixture-driven BACK wake inside a poll with cooperative or delayed shutdown."""
    from gobby.worker.gate import current_owner
    from gobby.worker.lifecycle_ops import _until_shutdown

    def wrap(original: Any) -> Any:
        async def submit(*args: Any, **kwargs: Any) -> Any:
            return original(*args, **kwargs)

        parked = _drain_park(home, mode, release, on_park=on_park)(submit)

        @functools.wraps(original)
        async def notice_wake(*args: Any, **kwargs: Any) -> Any:
            pending = parked(*args, **kwargs)
            if not stop_aware:
                return await pending
            reply = await _until_shutdown(current_owner(), pending)
            if reply.get("aborted") is True:
                _drain_event(home, "back_wake_aborted")
            return reply

        return notice_wake

    return wrap


def _drive_back_park(
    home: Path, mode: str, release: bool, stop_aware: bool
) -> Callable[[Any], Any]:
    """Enter the notice park from a live poll after the test arms this generation."""
    from gobby.worker.mailbox import submit_notice_wakes

    arm = home / BACK_PARK_ARM

    def wrap(original: Any) -> Any:
        @functools.wraps(original)
        async def poll(*args: Any, **kwargs: Any) -> Any:
            reply = await original(*args, **kwargs)
            try:
                directive = json.loads(arm.read_text(encoding="utf-8"))
                arm.unlink()
            except FileNotFoundError:
                return reply
            match directive:
                case {"attempt": str(attempt), "listener": str(listener)}:
                    pass
                case _:
                    raise ValueError("invalid BACK park arm")

            def entered() -> None:
                (home / PARKED).write_text(
                    json.dumps({"attempt": attempt, "carrier": "periodic.poll"}),
                    encoding="utf-8",
                )

            parked = _park_notice_wake(home, mode, release, stop_aware, entered)(
                submit_notice_wakes
            )
            await parked(session_ids=(listener,))
            return reply

        return poll

    return wrap


def _record_frames(home: Path) -> Callable[[Any], Any]:
    """Append each frame the serve loop reads: its arrival order, command and op, and whether
    the stop began. Once the serve loop has answered it, append an ``answer`` record naming
    whether the frame's handler ran; a frame refused once the stop began is answered
    ``worker_unusable`` without it."""
    arrived = [0]

    def wrap(original: Any) -> Any:
        @functools.wraps(original)
        async def recorded(serving: Any, handle: Any, request: bytes) -> None:
            try:
                envelope = json.loads(request.decode("utf-8"))
            except (UnicodeDecodeError, ValueError):
                envelope = None
            envelope = envelope if isinstance(envelope, dict) else {}
            body = envelope.get("body")
            arrived[0] += 1
            seq = arrived[0]
            record = {
                "pid": os.getpid(),
                "seq": seq,
                "command": envelope.get("command"),
                "op": body.get("op") if isinstance(body, dict) else None,
                "stopping": serving._stopping(),
            }
            _append(home, FRAMES, record)
            handled = [False]

            async def handled_by(frame: bytes) -> bytes:
                handled[0] = True
                reply: bytes = await handle(frame)
                return reply

            await original(serving, handled_by, request)
            _append(
                home,
                FRAMES,
                {"pid": os.getpid(), "seq": seq, "answer": True, "handled": handled[0]},
            )

        return recorded

    return wrap


def _record_signal(home: Path) -> Callable[[Any], Any]:
    """Record each run of the installed handlers' shutdown callback as a ``signal`` event."""

    def wrap(original: Any) -> Any:
        @functools.wraps(original)
        def installed(shutdown_callback: Callable[[], None], *args: Any, **kwargs: Any) -> Any:
            def signalled() -> None:
                _drain_event(home, "signal")
                shutdown_callback()

            return original(signalled, *args, **kwargs)

        return installed

    return wrap


def _record_shutdown(home: Path) -> Callable[[Any], Any]:
    """Record the shutdown sequence's entry, with the runner's intent, as a ``shutdown`` event."""

    def wrap(original: Any) -> Any:
        @functools.wraps(original)
        async def entered(runner: Any, *args: Any, **kwargs: Any) -> Any:
            intent = getattr(runner, "_shutdown_intent", None)
            _drain_event(home, "shutdown", intent=getattr(intent, "value", intent))
            return await original(runner, *args, **kwargs)

        return entered

    return wrap


def _record_requests(home: Path, suffix: str) -> Callable[[Any], Any]:
    """Append each HTTP request the worker's app receives whose path ends with ``suffix``."""

    def wrap(original: Any) -> Any:
        @functools.wraps(original)
        def registered(app: Any, *args: Any, **kwargs: Any) -> Any:
            result = original(app, *args, **kwargs)
            app.add_middleware(_RequestLog, home=home, suffix=suffix)
            return result

        return registered

    return wrap


def _record_stop_hook(home: Path) -> Callable[[Any], Any]:
    """Append each Stop hook the hook manager dispatches, with its platform session id."""

    def wrap(original: Any) -> Any:
        @functools.wraps(original)
        def dispatched(handlers: Any, event: Any) -> Any:
            session_id = event.metadata.get("_platform_session_id")
            _append(home, HOOKS, {"pid": os.getpid(), "hook": "stop", "session_id": session_id})
            return original(handlers, event)

        return dispatched

    return wrap


class _ProbeChat:
    """A chat session the WebSocket server's stop ends: nothing streams in it."""

    async def interrupt(self) -> None:
        return None

    async def drain_pending_response(self) -> None:
        return None

    async def stop(self) -> None:
        return None


def _seed_chat(original: Any) -> Any:
    """Give the stopping WebSocket server one chat session, so its stop ends one."""

    @functools.wraps(original)
    async def stopped(server: Any, *args: Any, **kwargs: Any) -> Any:
        server._chat_sessions.setdefault(PROBE_CHAT, _ProbeChat())
        return await original(server, *args, **kwargs)

    return stopped


def _record_session_end(home: Path) -> Callable[[Any], Any]:
    """Record each SESSION_END the WebSocket server fires as a ``session_end`` event."""

    def wrap(original: Any) -> Any:
        @functools.wraps(original)
        async def fired(server: Any, conversation_id: str, *args: Any, **kwargs: Any) -> Any:
            _drain_event(home, "session_end", conversation_id=conversation_id)
            return await original(server, conversation_id, *args, **kwargs)

        return fired

    return wrap


class _RequestLog:
    """An ASGI middleware that records a matching request's arrival before the app runs it."""

    def __init__(self, app: Any, home: Path, suffix: str) -> None:
        self.app = app
        self.home = home
        self.suffix = suffix

    async def __call__(self, scope: Any, receive: Any, send: Any) -> None:
        if scope.get("type") == "http" and str(scope.get("path", "")).endswith(self.suffix):
            record = {"pid": os.getpid(), "method": scope.get("method"), "path": scope["path"]}
            _append(self.home, REQUESTS, record)
        await self.app(scope, receive, send)


def _park_replacement(home: Path) -> Callable[[Any], Any]:
    def wrap(original: Any) -> Any:
        @functools.wraps(original)
        async def parked(*args: Any, **kwargs: Any) -> Any:
            arm = home / REPLACEMENT_ARM
            if arm.exists():
                arm.unlink()
                _signal(home, REPLACEMENT_PARKED)
                try:
                    async with asyncio.timeout(90.0):
                        while not (home / REPLACEMENT_RELEASE).exists():
                            await asyncio.sleep(0.1)
                except TimeoutError as exc:
                    raise RuntimeError("replacement start_op park exceeded 90 seconds") from exc
            return await original(*args, **kwargs)

        return parked

    return wrap


def install_drain(home: Path, drain: dict[str, Any]) -> None:
    """Record the stop's signal, shutdown entry, clean exit and frames; park one drain point."""
    atexit.register(_drain_event, home, "exit")
    replace(*FRAME_TARGET, _record_frames(home))
    replace(*SIGNAL_TARGET, _record_signal(home))
    replace(*SHUTDOWN_TARGET, _record_shutdown(home))
    replace(*STOP_HOOK_TARGET, _record_stop_hook(home))
    path = drain.get("path")
    if path:
        # Directories the case puts ahead of the worker's PATH, such as the host's Node.js for
        # a restart's sandbox preflight: test-side PATH configuration only.
        os.environ["PATH"] = f"{path}{os.pathsep}{os.environ.get('PATH', '')}"
    if drain.get("session_end") is True:
        replace(*CHAT_STOP_TARGET, _seed_chat)
        replace(*SESSION_END_TARGET, _record_session_end(home))
    frame_wait = drain.get("frame_wait")
    if frame_wait is not None:
        stop: Any = importlib.import_module("gobby.worker.stop")
        stop.FRAME_WAIT_SECONDS = float(frame_wait)
    requests = drain.get("requests")
    if requests is not None:
        replace(*ROUTES_TARGET, _record_requests(home, str(requests)))
    if drain.get("park_replacement") is True:
        replace(*DRAIN_TARGETS["start_op"], _park_replacement(home))
    park = drain.get("park")
    if park is None:
        return
    step = park["step"]
    mode = park.get("mode", "block")
    if mode not in DRAIN_MODES:
        raise RuntimeError(f"unknown drain park mode {mode!r}")
    release = park.get("release") is True
    if step in ("back_notice", "notice_op"):
        replace(
            "gobby.worker.periodic.runtime",
            "periodic_poll",
            _drive_back_park(home, mode, release, stop_aware=step == "back_notice"),
        )
        return
    if step not in DRAIN_TARGETS:
        raise RuntimeError(f"no drain park target for {step!r}")
    replace(*DRAIN_TARGETS[step], _drain_park(home, mode, release))


def replace(module_name: str, qualified_name: str, make: Callable[[Any], Any]) -> None:
    """Replace a target in the three places the runner can reach it from."""
    owner: Any = importlib.import_module(module_name)
    members = qualified_name.split(".")
    for member in members[:-1]:
        owner = getattr(owner, member)
    original = getattr(owner, members[-1])
    wrapper = make(original)
    setattr(owner, members[-1], wrapper)
    for module in list(sys.modules.values()):
        namespace = getattr(module, "__dict__", None)
        if not isinstance(namespace, dict):
            continue
        for name, value in list(namespace.items()):
            if value is original:
                setattr(module, name, wrapper)
    subsystems = sys.modules.get(SUBSYSTEMS)
    defaults = getattr(getattr(subsystems, "init_subsystems", None), "__kwdefaults__", None)
    if isinstance(defaults, dict):
        for name, value in list(defaults.items()):
            if value is original:
                defaults[name] = wrapper


def install(home: Path) -> None:
    try:
        directive = json.loads((home / PARK).read_text(encoding="utf-8"))
    except FileNotFoundError:
        directive = {}
    transport = directive.get("transport")
    if transport not in {None, "record"}:
        raise RuntimeError(f"unknown recovery park transport {transport!r}")
    replace(*READY_TARGET, _record_ready(home, transport == "record"))
    if transport == "record":
        replace(*WAKE_TRANSPORT, _fake_transport(home))
        replace(*LIVE_WAKE_ACK, _live_wake_ack(home))
        replace(*SUBSCRIBER_ACK, _subscriber_ack(home))
    try:
        fakes = json.loads((home / FAKES).read_text(encoding="utf-8"))
    except FileNotFoundError:
        fakes = {}
    probe = fakes.get("probe")
    if probe not in {None, "idle_empty"}:
        raise RuntimeError(f"unknown recovery park probe {probe!r}")
    if probe == "idle_empty":
        replace(*PROBE_TARGET, _idle_empty_probe)
    panes = fakes.get("panes")
    if panes:
        replace(*PANE_TARGET, _open_panes(home, panes))
        if fakes.get("agent_cli"):
            _install_agent_cli(home, fakes["agent_cli"], panes[0]["command"][0])
    drain = directive.get("drain")
    if drain is not None:
        install_drain(home, drain)
    step = directive.get("step")
    if not step:
        return
    action = directive["action"]
    if action == "fail_run_lookup":
        if step != CLASSIFICATION_STEP:
            raise RuntimeError(f"fail_run_lookup targets {CLASSIFICATION_STEP}, not {step!r}")
        once = directive.get("once") is True
        replace(*CLASSIFICATION, _fail_run_lookup(home, directive["run_id"], once))
        return
    if action not in {"park", "raise"}:
        raise RuntimeError(f"unknown recovery park action {action!r}")
    if step not in TARGETS:
        raise RuntimeError(f"no recovery park target for step {step!r}")
    once = directive.get("once") is True
    for module_name, qualified_name, after in TARGETS[step]:
        replace(module_name, qualified_name, _directive(home, action, after, once))


def main() -> None:
    if os.environ.get("GOBBY_TEST_PROTECT") != "1":
        raise RuntimeError("The recovery park bootstrap requires an isolated test process")
    home = Path(os.environ["GOBBY_HOME"])
    _append(home, BOOTS, {"pid": os.getpid()})
    _signal(home, BOOTED)
    install(home)
    sys.path.insert(0, str(REPO))
    from tests.e2e import readiness_bootstrap

    readiness_bootstrap.main()


if __name__ == "__main__":
    main()
