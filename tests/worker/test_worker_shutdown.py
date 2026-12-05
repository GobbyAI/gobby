"""Tests for the marked worker's stop: Python's SIGTERM shutdown, armed at READY.

Before READY (the handshake, every initialize frame and the gaps between them) SIGTERM keeps
Python's default action and the worker dies with -15, as in Python mode's create window. At
READY the worker installs Python's signal handlers and one shutdown task that takes the frame
lock (waiting at most 1.0 s), logs ``worker stop: shutdown entry`` and runs
``shutdown_daemon_services`` with ``run_daemon``'s callbacks, a no-op PID cleanup and supervised
PID ownership, then closes the channel so the worker exits 0.

Tests that deliver a real SIGTERM run a child worker process through the ``spawn_child``
fixture; the child and its wire helpers live in ``tests.worker.worker_child``.
"""

from __future__ import annotations

import asyncio
import json
import os
import signal
import socket
import subprocess
import sys
from collections.abc import Callable, Coroutine, Iterator, Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from unittest.mock import AsyncMock, MagicMock

import pytest

from gobby.config.bootstrap import BootstrapConfig
from gobby.runner import GobbyRunner, run_gobby
from gobby.shutdown_intent import ShutdownIntent, write_shutdown_intent
from gobby.worker import channel as channel_module
from gobby.worker.channel import WorkerBoot, serve_worker
from gobby.worker.facade import WorkerFacade
from gobby.worker.gate import phase_scope
from gobby.worker.phase_ids import InitPhase
from gobby.worker.phases import PhaseDriver
from tests.worker.worker_child import (
    BIND_OP,
    CHILD_SCRIPT,
    CREDENTIAL,
    FRAME,
    GENERATION,
    PHASES,
    REPO_ROOT,
    SERVING_MODE,
    SLOW_OP,
    SLOW_SHUTDOWN_SECONDS,
    STALLED_OP,
    START_OP,
    UVICORN_DRAIN_SECONDS,
    _Child,
    _child_env,
    _frame,
    _handler_label,
    _handshake,
    _initialize,
    _invoke,
    _qualified,
    _ServingCase,
)

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(sys.platform == "win32", reason="the worker channel is unix-only"),
]

# A whole sequence child imports the worker chain and the runner modules before it runs, which
# takes 20 s or more on a loaded host, so its wait is generous.
SEQUENCE_CHILD_SECONDS = 180.0
IN_PROCESS_SECONDS = 5.0
SHUTDOWN_ENTRY = "worker stop: shutdown entry"
# The stop task waits at most 1.0 s for the frame lock; the test allows 0.2 s on top.
FRAME_LOCK_BOUND_SECONDS = 1.2
HTTP_SERVE_OP = "services.start.http_serve"
SERVER_EXITED_UNEXPECTEDLY = "HTTP server exited unexpectedly"


def _run_sequence_child(tmp_path: Path, gobby_home: Path, mode: str) -> list[dict[str, Any]]:
    record_path = tmp_path / f"record-{mode}.jsonl"
    completed = subprocess.run(
        [sys.executable, "-c", CHILD_SCRIPT, mode, str(record_path), "-"],
        cwd=REPO_ROOT,
        env=_child_env(gobby_home),
        stdin=subprocess.DEVNULL,
        capture_output=True,
        timeout=SEQUENCE_CHILD_SECONDS,
        check=False,
    )
    assert completed.returncode == 0, completed.stderr.decode("utf-8", "replace")
    lines = record_path.read_text(encoding="utf-8").splitlines()
    return [json.loads(line) for line in lines if line]


def _log_messages(records: Sequence[Mapping[str, Any]]) -> list[str]:
    return [str(item["message"]) for item in records if item["event"] == "log"]


def _event_index(records: Sequence[Mapping[str, Any]], predicate: Callable[[Any], bool]) -> int:
    for index, item in enumerate(records):
        if predicate(item):
            return index
    return -1


# ---------------------------------------------------------------------------
# In-process helpers
# ---------------------------------------------------------------------------


class _InProcessRunner:
    """The runner a synthetic in-process create returns."""

    def __init__(self) -> None:
        self.worker_form = True
        self._shutdown_requested = False
        self.request_shutdown = MagicMock(name="request_shutdown")


@dataclass
class _Seen:
    """Signal handlers seen inside each phase body and after each reply."""

    sigint_baseline: object
    in_body: dict[str, tuple[str, str]]
    after_reply: dict[str, tuple[str, str]]


def _labels(sigint_baseline: object) -> tuple[str, str]:
    """SIGTERM's handler, and whether SIGINT still has the handler serving began with.

    The asyncio runner wraps SIGINT for the loop it runs (as ``asyncio.run`` does in Python
    mode), so Python's default here is the handler in place when serving began.
    """
    sigint = "unchanged" if signal.getsignal(signal.SIGINT) is sigint_baseline else "changed"
    return _handler_label(signal.SIGTERM), sigint


def _new_seen() -> _Seen:
    return _Seen(sigint_baseline=signal.getsignal(signal.SIGINT), in_body={}, after_reply={})


def _in_process_create(
    runner: _InProcessRunner, seen: _Seen
) -> Callable[[], Coroutine[Any, Any, object]]:
    async def create() -> object:
        for phase in InitPhase:
            async with phase_scope(phase, runner):
                seen.in_body[phase.value] = _labels(seen.sigint_baseline)
        return runner

    return create


@pytest.fixture
def restore_signals() -> Iterator[None]:
    """Put SIGTERM and SIGINT back as they were, whatever a test armed on its loop."""
    saved = {signum: signal.getsignal(signum) for signum in (signal.SIGTERM, signal.SIGINT)}
    yield
    for signum, handler in saved.items():
        signal.signal(signum, handler)


async def _serve_in_process(
    monkeypatch: pytest.MonkeyPatch, create: Callable[[], Coroutine[Any, Any, object]]
) -> tuple[asyncio.Task[None], asyncio.StreamReader, asyncio.StreamWriter]:
    def factory(
        config_path: Path | None, verbose: bool
    ) -> Callable[[], Coroutine[Any, Any, object]]:
        return create

    monkeypatch.setattr("gobby.worker.facade.runner_create_factory", factory)
    # Closing the channel past READY runs the worker's stop. In process, the shutdown sequence
    # would reap pytest's own children, so it is a no-op here; child tests run the real one.
    monkeypatch.setattr("gobby.worker.stop._shutdown_runner", AsyncMock(name="shutdown_runner"))
    parent, child = socket.socketpair()
    reader, writer = await asyncio.open_connection(sock=parent)
    serve = asyncio.create_task(
        serve_worker(WorkerBoot(channel_fd=child.detach(), fencing_epoch=1, credential=CREDENTIAL))
    )
    return serve, reader, writer


async def _exchange(
    reader: asyncio.StreamReader, writer: asyncio.StreamWriter, request: bytes
) -> dict[str, Any]:
    async with asyncio.timeout(IN_PROCESS_SECONDS):
        writer.write(_frame(request))
        await writer.drain()
        (size,) = FRAME.unpack(await reader.readexactly(FRAME.size))
        reply: dict[str, Any] = json.loads(await reader.readexactly(size))
    return reply


async def _close_in_process(serve: asyncio.Task[None], writer: asyncio.StreamWriter) -> None:
    writer.close()
    async with asyncio.timeout(IN_PROCESS_SECONDS):
        await serve
    for signum in (signal.SIGTERM, signal.SIGINT):
        asyncio.get_running_loop().remove_signal_handler(signum)


# ---------------------------------------------------------------------------
# Before READY, SIGTERM and SIGINT keep Python's default actions
# ---------------------------------------------------------------------------


async def test_sigterm_and_sigint_keep_default_actions_through_every_phase_before_ready(
    monkeypatch: pytest.MonkeyPatch, gobby_home: Path, restore_signals: None
) -> None:
    monkeypatch.setenv("GOBBY_HOME", str(gobby_home))
    seen = _new_seen()
    serve, reader, writer = await _serve_in_process(
        monkeypatch, _in_process_create(_InProcessRunner(), seen)
    )
    try:
        bound = await _exchange(reader, writer, _handshake())
        assert "result" in bound, bound
        seen.after_reply["handshake"] = _labels(seen.sigint_baseline)
        for phase in PHASES[:-1]:
            reply = await _exchange(reader, writer, _initialize(phase))
            assert reply["result"]["status"] == "ready", reply
            seen.after_reply[phase] = _labels(seen.sigint_baseline)
        final = await _exchange(reader, writer, _initialize(PHASES[-1]))
        assert final["result"]["status"] == "ready", final
    finally:
        await _close_in_process(serve, writer)

    defaults = ("SIG_DFL", "unchanged")
    assert seen.in_body == dict.fromkeys(PHASES, defaults), "a phase body saw a handler"
    assert seen.after_reply == dict.fromkeys(("handshake", *PHASES[:-1]), defaults), (
        "a handler was installed before READY"
    )


# ---------------------------------------------------------------------------
# A SIGTERM before READY kills the worker with -15 and unwinds nothing
# ---------------------------------------------------------------------------


@pytest.mark.parametrize("kill_point", ["after_handshake", "between_phases", "during_final_frame"])
def test_sigterm_before_ready_ends_the_worker_with_the_default_action(
    spawn_child: Callable[[str], _Child], kill_point: str
) -> None:
    child = spawn_child("park_final" if kill_point == "during_final_frame" else "plain")
    bound = child.request(_handshake())
    assert bound is not None and "result" in bound, f"handshake reply: {bound}"
    if kill_point == "between_phases":
        for phase in PHASES[:2]:
            reply = child.request(_initialize(phase))
            assert reply is not None and reply["result"]["status"] == "ready", reply
    if kill_point == "during_final_frame":
        for phase in PHASES[:-1]:
            reply = child.request(_initialize(phase))
            assert reply is not None and reply["result"]["status"] == "ready", reply
        child.send(_initialize(PHASES[-1]))
        assert child.wait_for_record("final_parked"), "the final phase never parked"

    child.sigterm()

    assert child.wait() == -signal.SIGTERM, f"{kill_point}: {child.stderr()}"
    assert child.records("shutdown_entered") == [], "a pre-READY SIGTERM ran the shutdown"
    assert child.records("request_shutdown") == [], "a pre-READY SIGTERM read an intent"


def test_relaunch_after_a_pre_ready_kill_reaches_ready_and_stops_cleanly(
    spawn_child: Callable[[str], _Child],
) -> None:
    first = spawn_child("plain")
    assert first.request(_handshake()) is not None, "the first worker never answered"
    first.sigterm()
    assert first.wait() == -signal.SIGTERM, first.stderr()

    second = spawn_child("plain")
    second.reach_ready()
    second.sigterm()

    assert second.wait() == 0, (
        f"the relaunched worker did not stop through the armed shutdown: {second.stderr()}"
    )
    assert len(second.records("shutdown_entered")) == 1, "the relaunched worker never shut down"


# ---------------------------------------------------------------------------
# The stop is armed at READY, before the final reply is written
# ---------------------------------------------------------------------------


async def test_facade_calls_on_ready_with_the_runner_before_the_final_reply() -> None:
    runner = _InProcessRunner()
    seen = _new_seen()
    called: list[object] = []
    facade = WorkerFacade(
        credential=CREDENTIAL, create=_in_process_create(runner, seen), on_ready=called.append
    )
    bound = json.loads(await facade.handle(_handshake()))
    assert "result" in bound, bound
    for phase in PHASES[:-1]:
        reply = json.loads(await facade.handle(_initialize(phase)))
        assert reply["result"]["status"] == "ready", reply
        assert called == [], f"on_ready ran after {phase}, before READY"

    final = json.loads(await facade.handle(_initialize(PHASES[-1])))

    assert final["result"]["status"] == "ready", final
    assert called == [runner], "on_ready was not called once with the runner at READY"


async def test_phase_driver_runner_is_the_create_result_once_ready() -> None:
    runner = _InProcessRunner()
    driver = PhaseDriver(_in_process_create(runner, _new_seen()))
    for phase in InitPhase:
        assert driver.runner is None, f"runner was set before {phase.value} ran"
        await driver.initialize(phase)

    assert driver.ready, "the driver did not reach READY"
    assert driver.runner is runner, "PhaseDriver.runner is not the create task's result"


async def test_serve_worker_arms_the_handler_before_writing_the_final_reply(
    monkeypatch: pytest.MonkeyPatch, gobby_home: Path, restore_signals: None
) -> None:
    from gobby import runner_maintenance
    from gobby.runner_maintenance import lifecycle

    monkeypatch.setenv("GOBBY_HOME", str(gobby_home))
    order: list[str] = []
    real_setup = lifecycle.setup_signal_handlers
    real_encode = channel_module.encode_frame

    def recording_setup(*args: Any, **kwargs: Any) -> None:
        order.append("armed")
        real_setup(*args, **kwargs)

    def recording_encode(payload: bytes) -> bytes:
        order.append(f"reply:{json.loads(payload).get('operation_id')}")
        return real_encode(payload)

    monkeypatch.setattr(lifecycle, "setup_signal_handlers", recording_setup)
    monkeypatch.setattr(runner_maintenance, "setup_signal_handlers", recording_setup)
    monkeypatch.setattr("gobby.worker.channel.encode_frame", recording_encode)
    seen = _new_seen()
    serve, reader, writer = await _serve_in_process(
        monkeypatch, _in_process_create(_InProcessRunner(), seen)
    )
    try:
        await _exchange(reader, writer, _handshake())
        for phase in PHASES:
            reply = await _exchange(reader, writer, _initialize(phase))
            assert reply["result"]["status"] == "ready", reply
        armed_after_ready = _labels(seen.sigint_baseline)[0]
    finally:
        await _close_in_process(serve, writer)

    final_reply = f"reply:{GENERATION}:init:{PHASES[-1]}"
    assert order.count("armed") == 1, f"setup_signal_handlers ran {order.count('armed')} times"
    assert order.index("armed") < order.index(final_reply), f"armed after the reply: {order}"
    assert armed_after_ready == "other", "SIGTERM had no handler after the READY reply"


# ---------------------------------------------------------------------------
# The handler reads the intent and requests shutdown before the sequence runs
# ---------------------------------------------------------------------------


def test_sigterm_at_ready_requests_the_recorded_intent_before_shutdown(
    spawn_child: Callable[[str], _Child], gobby_home: Path
) -> None:
    child = spawn_child("plain")
    child.reach_ready()
    write_shutdown_intent(
        "shutdown-test",
        ShutdownIntent.RESTART,
        sender_pid=os.getpid(),
        home=gobby_home,
        details={"drain_terminals": True},
    )

    child.sigterm()

    assert child.wait() == 0, f"the armed worker did not exit 0: {child.stderr()}"
    requests = child.records("request_shutdown")
    assert [(item["intent"], item["drain_terminals"]) for item in requests] == [
        ("restart", True)
    ], f"request_shutdown calls: {requests}"
    entered = child.records("shutdown_entered")
    assert len(entered) == 1, f"shutdown_daemon_services ran {len(entered)} times"
    assert entered[0]["shutdown_requested"] is True, "the flag was unset when shutdown began"
    assert entered[0]["event_set"] is True, "shutdown_requested_event was not set"


# ---------------------------------------------------------------------------
# The frame lock, its 1.0 s bound and the shutdown entry line
# ---------------------------------------------------------------------------


def test_sigterm_during_an_op_waits_for_its_reply_then_exits_through_eof(
    spawn_child: Callable[[str], _Child],
) -> None:
    child = spawn_child("plain")
    child.reach_ready()
    operation_id = f"{GENERATION}:slow"
    child.send(_invoke(SLOW_OP, operation_id))
    assert child.wait_for_record("op_started"), "the slow op never started"

    child.sigterm()

    reply = child.read_reply()
    assert reply is not None and reply.get("result") == "slow-done", f"op reply: {reply}"
    assert child.read_reply() is None, "the channel did not close after shutdown"
    assert child.wait() == 0, f"the worker did not exit 0: {child.stderr()}"
    records = child.records()
    op_done = _event_index(records, lambda item: item["event"] == "op_done")
    replied = _event_index(
        records,
        lambda item: item["event"] == "reply_encoded" and item["operation_id"] == operation_id,
    )
    entry = _event_index(records, lambda item: item.get("message") == SHUTDOWN_ENTRY)
    entered = _event_index(records, lambda item: item["event"] == "shutdown_entered")
    assert -1 < op_done < replied < entry < entered, (
        f"op_done={op_done} reply={replied} entry={entry} entered={entered}"
    )
    entries = [item for item in records if item.get("message") == SHUTDOWN_ENTRY]
    assert [item["level"] for item in entries] == ["INFO"], f"entry lines: {entries}"


def test_sigterm_during_a_stalled_op_enters_shutdown_within_the_lock_bound(
    spawn_child: Callable[[str], _Child],
) -> None:
    child = spawn_child("plain")
    child.reach_ready()
    operation_id = f"{GENERATION}:stalled"
    child.send(_invoke(STALLED_OP, operation_id))
    assert child.wait_for_record("op_started"), "the stalled op never started"

    sent_at = child.sigterm()

    assert child.read_reply() is None, "a reply was written for the stalled frame"
    assert child.wait() == 0, f"the worker did not exit 0: {child.stderr()}"
    records = child.records()
    entries = [item for item in records if item.get("message") == SHUTDOWN_ENTRY]
    assert len(entries) == 1, f"shutdown entry lines: {entries}"
    assert entries[0]["level"] == "INFO", entries
    assert entries[0]["t"] - sent_at <= FRAME_LOCK_BOUND_SECONDS, (
        f"shutdown entry {entries[0]['t'] - sent_at:.3f} s after SIGTERM"
    )
    entry = _event_index(records, lambda item: item.get("message") == SHUTDOWN_ENTRY)
    entered = _event_index(records, lambda item: item["event"] == "shutdown_entered")
    assert -1 < entry < entered, f"entry={entry} entered={entered}"
    assert len(child.records("shutdown_entered")) == 1, "shutdown_daemon_services ran twice"
    stalled_replies = [
        item for item in child.records("reply_encoded") if item["operation_id"] == operation_id
    ]
    assert stalled_replies == [], "the stalled frame's reply was encoded"
    assert "Traceback" not in child.stderr(), child.stderr()


# ---------------------------------------------------------------------------
# The unstarted server and completed task that arming stores
# ---------------------------------------------------------------------------


def test_sigterm_before_http_serve_runs_the_sequence_with_an_unstarted_server(
    spawn_child: Callable[[str], _Child],
) -> None:
    child = spawn_child("real_shutdown")
    child.reach_ready()

    child.sigterm()

    assert child.wait() == 0, f"the worker did not exit 0: {child.stderr()}"
    entered = child.records("shutdown_entered")
    assert len(entered) == 1, f"shutdown_daemon_services ran {len(entered)} times"
    call = entered[0]
    assert call["server_type"] == "uvicorn.server:Server", call
    assert call["server_started"] is False, call
    assert call["task_done"] is True, call
    assert call["server_is_stored"] is True and call["task_is_stored"] is True, call
    assert child.records("shutdown_returned"), "the shutdown sequence did not return"
    messages = _log_messages(child.records())
    assert not [text for text in messages if "Graceful shutdown sequence failed" in text]
    assert not [text for text in messages if "timed out" in text], messages


@pytest.mark.parametrize(
    ("mode", "fails"), [("sequence_without_server", True), ("sequence_with_server", False)]
)
def test_python_sequence_fails_without_an_http_server_and_passes_with_an_unstarted_one(
    tmp_path: Path, gobby_home: Path, mode: str, fails: bool
) -> None:
    """The hazard that makes arming wait for READY, and the stored pair that removes it."""
    records = _run_sequence_child(tmp_path, gobby_home, mode)

    failed = [
        text for text in _log_messages(records) if "Graceful shutdown sequence failed" in text
    ]
    assert bool(failed) is fails, f"{mode}: {_log_messages(records)}"
    assert [item["event"] for item in records][-1] == "shutdown_returned", records


# ---------------------------------------------------------------------------
# The PID file and the intent marker survive the worker's shutdown
# ---------------------------------------------------------------------------


def test_worker_shutdown_keeps_the_pid_file_and_the_intent_marker(
    spawn_child: Callable[[str], _Child], gobby_home: Path
) -> None:
    from gobby.shutdown_intent import get_shutdown_marker_path

    child = spawn_child("plain")
    child.reach_ready()
    write_shutdown_intent(
        "shutdown-test", ShutdownIntent.STOP, sender_pid=os.getpid(), home=gobby_home
    )

    child.sigterm()

    assert child.wait() == 0, f"the worker did not exit 0: {child.stderr()}"
    entered = child.records("shutdown_entered")
    assert [item["ownership"] for item in entered] == ["SupervisedPidOwnership"], entered
    cleaned = child.records("pid_cleanup_ran")
    assert [item["pid_file_exists"] for item in cleaned] == [True], cleaned
    assert (gobby_home / "gobby.pid").exists(), "the PID file was removed"
    assert get_shutdown_marker_path(gobby_home).exists(), "the intent marker was removed"


# ---------------------------------------------------------------------------
# A frame after stopping is set is refused as worker_unusable
# ---------------------------------------------------------------------------


def test_a_frame_after_stopping_gets_worker_unusable_and_runs_no_op(
    spawn_child: Callable[[str], _Child],
) -> None:
    child = spawn_child("slow_shutdown")
    child.reach_ready()
    child.sigterm()
    assert child.wait_for_record("shutdown_entered"), (
        f"the shutdown never began: exit {child.process.poll()}"
    )

    reply = child.request(_invoke(START_OP, f"{GENERATION}:late"), timeout=SLOW_SHUTDOWN_SECONDS)

    assert reply is not None, "no reply arrived for the frame sent while stopping"
    assert reply.get("error", {}).get("code") == "worker_unusable", reply
    assert child.wait() == 0, f"the worker did not exit 0: {child.stderr()}"
    assert child.records("start_op_ran") == [], "a start op ran after stopping was set"


# ---------------------------------------------------------------------------
# After http_serve: the stored server, task and drain, and run_daemon's callbacks
# ---------------------------------------------------------------------------


def test_sigterm_after_http_serve_passes_the_stored_server_and_run_daemon_callbacks(
    spawn_child: Callable[[str], _Child],
) -> None:
    child = spawn_child("plain")
    child.reach_ready()
    bound = child.request(_invoke(BIND_OP, f"{GENERATION}:bind"))
    assert bound is not None and bound.get("result") == "bound", bound

    child.sigterm()

    code = child.wait()
    records = child.records()
    last = records[-1]["event"] if records else None
    assert code == 0, f"the worker did not exit 0 (last phase {last}): {child.stderr()}"
    entered = child.records("shutdown_entered")
    assert len(entered) == 1, f"shutdown_daemon_services ran {len(entered)} times"
    call = entered[0]
    assert call["server_type"].endswith(":_BoundServer"), call
    assert call["server_is_stored"] is True and call["task_is_stored"] is True, call
    assert call["drain"] == UVICORN_DRAIN_SECONDS, call
    callbacks = call["callbacks"]
    assert callbacks["await_critical_stop_hook_grace_window"] == (
        "gobby.runner_lifecycle_shutdown:_await_critical_stop_hook_grace_window"
    ), callbacks
    assert callbacks["shutdown_websocket_server"] == (
        "gobby.runner_lifecycle_shutdown:_shutdown_websocket_server"
    ), callbacks
    assert callbacks["reap_remaining_child_processes"] == (
        "gobby.runner_lifecycle_processes:_reap_remaining_child_processes"
    ), callbacks
    from gobby.telemetry import shutdown_telemetry

    assert callbacks["shutdown_telemetry"] == _qualified(shutdown_telemetry), callbacks


@pytest.mark.parametrize("drain_terminals", [False, True], ids=["no_opt_in", "opt_in"])
@pytest.mark.parametrize("intent", [ShutdownIntent.STOP, ShutdownIntent.RESTART])
def test_sigterm_after_the_real_http_serve_runs_python_sequence_in_the_marked_worker(
    spawn_child: Callable[[str], _Child],
    gobby_home: Path,
    intent: ShutdownIntent,
    drain_terminals: bool,
) -> None:
    child = spawn_child(SERVING_MODE)
    child.reach_ready()
    bound = child.request(_invoke(HTTP_SERVE_OP, f"{GENERATION}:http", {"lifespan": []}))
    assert bound is not None and bound.get("result", {}).get("ran") is True, bound
    write_shutdown_intent(
        "shutdown-test",
        intent,
        sender_pid=os.getpid(),
        home=gobby_home,
        details={"drain_terminals": True} if drain_terminals else None,
    )

    child.sigterm()

    code = child.wait()
    records = child.records()
    last = records[-1]["event"] if records else None
    assert code == 0, f"the worker did not exit 0 (last phase {last}): {child.stderr()}"
    entered = child.records("shutdown_entered")
    assert len(entered) == 1, f"shutdown_daemon_services ran {len(entered)} times"
    call = entered[0]
    assert call["server_type"] == "uvicorn.server:Server", call
    assert call["server_started"] is True, call
    assert call["server_is_stored"] is True and call["task_is_stored"] is True, call
    assert call["drain"] == UVICORN_DRAIN_SECONDS, call
    _assert_python_sequence(records, _ServingCase(intent, drain_terminals))
    messages = _log_messages(records)
    assert not [text for text in messages if SERVER_EXITED_UNEXPECTEDLY in text], messages


@pytest.mark.parametrize("drain_terminals", [False, True], ids=["no_opt_in", "opt_in"])
@pytest.mark.parametrize("intent", [ShutdownIntent.STOP, ShutdownIntent.RESTART])
def test_python_sequence_on_a_serving_runner_records_its_notice_host_opt_in_and_reap_order(
    tmp_path: Path, gobby_home: Path, intent: ShutdownIntent, drain_terminals: bool
) -> None:
    """The recorders the marked worker's serving mode uses, against Python's own sequence."""
    case = _ServingCase(intent, drain_terminals)

    records = _run_sequence_child(tmp_path, gobby_home, case.mode)

    _assert_python_sequence(records, case)


def _count(records: Sequence[Mapping[str, Any]], event: str) -> int:
    return sum(1 for item in records if item["event"] == event)


def _assert_python_sequence(records: Sequence[Mapping[str, Any]], case: _ServingCase) -> None:
    """Python's sequence ran once: the hold notice only on a restart, inside the shutdown and
    before the host stopped taking work; the host drained only through the operator opt-in,
    for either intent; the text-generation cancel before the child reap; and nothing failed
    or timed out."""
    from gobby.sessions.daemon_notices import HOLD_NOTICE

    def index(event: str) -> int:
        return _event_index(records, lambda item: item["event"] == event)

    restarting = case.intent is ShutdownIntent.RESTART
    assert _count(records, "shutdown_returned") == 1, "the shutdown sequence did not return once"
    notices = [item["content"] for item in records if item["event"] == "daemon_notice"]
    assert notices == ([HOLD_NOTICE] if restarting else []), f"{case}: notices {notices}"
    if restarting:
        assert -1 < index("shutdown_entered") < index("daemon_notice"), records
        assert index("daemon_notice") < index("host_begin_shutdown"), records
    host_stops = [item["drain_host"] for item in records if item["event"] == "host_stop"]
    assert host_stops == [case.drain_terminals], f"{case}: host stop calls {host_stops}"
    assert _count(records, "host_begin_shutdown") == 1, "the host shutdown did not begin once"
    assert _count(records, "text_generation_cancel") == 1, "text generation cancel count"
    assert _count(records, "child_reap") == 1, "the child reap did not run once"
    assert -1 < index("text_generation_cancel") < index("child_reap"), records
    messages = _log_messages(records)
    assert not [text for text in messages if " failed" in text], messages
    assert not [text for text in messages if "timed out" in text], messages


# ---------------------------------------------------------------------------
# A facade with no on_ready arms nothing, and Python mode's run_gobby never arms the stop
# ---------------------------------------------------------------------------


async def test_a_facade_without_on_ready_reaches_ready_and_arms_nothing(
    monkeypatch: pytest.MonkeyPatch, restore_signals: None
) -> None:
    arm = MagicMock(name="arm_stop")
    seen = _new_seen()
    monkeypatch.setattr("gobby.worker.stop.arm_stop", arm)
    facade = WorkerFacade(
        credential=CREDENTIAL,
        create=_in_process_create(_InProcessRunner(), seen),
    )
    await facade.handle(_handshake())
    for phase in PHASES:
        reply = json.loads(await facade.handle(_initialize(phase)))
        assert reply["result"]["status"] == "ready", reply

    assert arm.call_count == 0, "arm_stop ran for a facade with no on_ready"
    assert _labels(seen.sigint_baseline) == ("SIG_DFL", "unchanged"), "a handler was armed"


class _ReachedPythonModeStart(BaseException):
    """Ends Python mode's run_daemon at the first step after its signal setup."""


class _PythonModeRunner:
    """A runner whose run is GobbyRunner.run, ending just after run_daemon's signal setup."""

    run = GobbyRunner.run

    def __init__(self, bootstrap: BootstrapConfig) -> None:
        self.bootstrap_config = bootstrap
        self.http_server = SimpleNamespace(services=None)
        self.websocket_server = SimpleNamespace(workspace_ops=None)
        self._shutdown_requested = False
        self.request_shutdown = MagicMock(name="request_shutdown")

    @property
    def database(self) -> object:
        raise _ReachedPythonModeStart


class _LeaseView:
    def __init__(self, *_args: object, **_kwargs: object) -> None:
        pass

    def bind(self) -> None:
        return None

    def release(self) -> None:
        return None


async def test_python_mode_run_gobby_sets_up_its_own_handlers_and_never_arms_the_worker_stop(
    monkeypatch: pytest.MonkeyPatch, gobby_home: Path
) -> None:
    monkeypatch.setenv("GOBBY_HOME", str(gobby_home))
    bootstrap = BootstrapConfig(database_url="postgresql://unused/test")
    runner = _PythonModeRunner(bootstrap)
    arm = MagicMock(name="arm_stop")
    setup = MagicMock(name="setup_signal_handlers")
    serve = AsyncMock(name="serve_worker")

    async def no_supervisor(_on_gone: object) -> None:
        return None

    monkeypatch.setattr("gobby.worker.stop.arm_stop", arm)
    monkeypatch.setattr("gobby.worker.channel.serve_worker", serve)
    monkeypatch.setattr("gobby.runner_maintenance.setup_signal_handlers", setup)
    monkeypatch.setattr("gobby.config.bootstrap.load_bootstrap", lambda *_a, **_kw: bootstrap)
    monkeypatch.setattr("gobby.utils.local_token.bind_daemon_bootstrap", lambda _path: None)
    monkeypatch.setattr(
        "gobby.utils.local_token.daemon_bootstrap_path", lambda: gobby_home / "bootstrap.yaml"
    )
    monkeypatch.setattr("gobby.runner_backend._supervisor_fd", None)
    monkeypatch.setattr("gobby.runner_backend.watch_supervisor", no_supervisor)
    monkeypatch.setattr("gobby.storage.schema_contract.verify_schema", lambda _dsn: None)
    monkeypatch.setattr("gobby.utils.break_glass.ensure_break_glass_credential", lambda _home: None)
    monkeypatch.setattr("gobby.runtime_grants.lease_view.RuntimeLeaseView", _LeaseView)
    monkeypatch.setattr("gobby.utils.machine_id.require_machine_id", lambda: "shutdown-test")
    monkeypatch.setattr("gobby.deployment.deployment_token", lambda: "shutdown-test")
    monkeypatch.setattr("gobby.providers.version_gate.probe_and_publish_agy_support", AsyncMock())
    monkeypatch.setattr("gobby.runner_init.servers._bind_runtime_grants", lambda *_args: None)
    monkeypatch.setattr(GobbyRunner, "create", AsyncMock(return_value=runner))
    # run_daemon replaces the module's startup tracker; monkeypatch puts the old one back.
    monkeypatch.setattr("gobby.runner_lifecycle._startup_tracker", None)

    with pytest.raises(_ReachedPythonModeStart):
        await run_gobby()

    setup.assert_called_once_with(
        runner.request_shutdown, shutdown_intent_callback=runner.request_shutdown
    )
    assert arm.call_count == 0, "Python mode's run_gobby armed the worker stop"
    serve.assert_not_awaited()
