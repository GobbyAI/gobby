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
- ``probe: idle_empty`` makes every session's activity read an idle, empty composer.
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
DRAIN_LOG = "recovery-drain.jsonl"
FRAMES = "recovery-frames.jsonl"
RELEASE = "recovery-release"
SHUTDOWN = "gobby.runner_lifecycle_shutdown"
FRAME_TARGET = ("gobby.worker.channel", "_Serving.serve_frame")
SIGNAL_TARGET = ("gobby.runner_maintenance.lifecycle", "setup_signal_handlers")
SHUTDOWN_TARGET = (SHUTDOWN, "shutdown_daemon_services")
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


def _drain_park(home: Path, mode: str, release: bool) -> Callable[[Any], Any]:
    """Park the first call: ``block`` sleeps on the calling thread, ``yield`` on the event loop.

    With ``release`` the parked call goes on to the original once ``recovery-release`` exists;
    without it, it parks until the process ends. Later calls run the original at once.
    """
    first = [True]

    def take() -> bool:
        if not first[0]:
            return False
        first[0] = False
        _signal(home, PARKED)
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


def _record_frames(home: Path) -> Callable[[Any], Any]:
    """Append each frame the serve loop reads: its command, its op, and whether the stop began."""

    def wrap(original: Any) -> Any:
        @functools.wraps(original)
        async def recorded(serving: Any, handle: Any, request: bytes) -> None:
            try:
                envelope = json.loads(request.decode("utf-8"))
            except (UnicodeDecodeError, ValueError):
                envelope = None
            envelope = envelope if isinstance(envelope, dict) else {}
            body = envelope.get("body")
            record = {
                "pid": os.getpid(),
                "command": envelope.get("command"),
                "op": body.get("op") if isinstance(body, dict) else None,
                "stopping": serving._stopping(),
            }
            _append(home, FRAMES, record)
            await original(serving, handle, request)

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


def install_drain(home: Path, drain: dict[str, Any]) -> None:
    """Record the stop's signal, shutdown entry, clean exit and frames; park one drain point."""
    atexit.register(_drain_event, home, "exit")
    replace(*FRAME_TARGET, _record_frames(home))
    replace(*SIGNAL_TARGET, _record_signal(home))
    replace(*SHUTDOWN_TARGET, _record_shutdown(home))
    park = drain.get("park")
    if park is None:
        return
    step = park["step"]
    if step not in DRAIN_TARGETS:
        raise RuntimeError(f"no drain park target for {step!r}")
    mode = park.get("mode", "block")
    if mode not in DRAIN_MODES:
        raise RuntimeError(f"unknown drain park mode {mode!r}")
    replace(*DRAIN_TARGETS[step], _drain_park(home, mode, park.get("release") is True))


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
    probe = directive.get("probe")
    if probe not in {None, "idle_empty"}:
        raise RuntimeError(f"unknown recovery park probe {probe!r}")
    if probe == "idle_empty":
        replace(*PROBE_TARGET, _idle_empty_probe)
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
