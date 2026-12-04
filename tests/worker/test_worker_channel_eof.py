"""An unrequested channel end runs the armed worker's graceful shutdown, child reap included.

In Rust mode the channel is the marked worker's only link to gdaemon. A worker past READY whose
channel closes or breaks framing with no stop requested calls ``runner.request_shutdown``, so the
shutdown sequence and its child reap run: a child it started in its own session, as daemon git
runs, must be gone when the worker exits. The end does not prove gdaemon died, so the worker
writes no shared intent marker; the supervisor's own crash handling decides what follows.
"""

from __future__ import annotations

import os
import signal
import sys
from collections.abc import Callable, Iterator
from pathlib import Path

import psutil
import pytest

from gobby.shutdown_intent import (
    ShutdownIntent,
    get_shutdown_marker_path,
    read_shutdown_intent,
    write_shutdown_intent,
)
from gobby.worker.channel import FRAME_PREFIX, MAX_FRAME_BYTES
from gobby.worker.stop import CHANNEL_EOF_SOURCE
from tests.worker.worker_child import (
    CHILD_EXIT_SECONDS,
    GENERATION,
    PHASES,
    REAPING_MODE,
    SPAWN_OP,
    _Child,
    _handshake,
    _initialize,
    _invoke,
)

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(sys.platform == "win32", reason="the worker channel is unix-only"),
]


@pytest.fixture
def session_children() -> Iterator[list[int]]:
    """PIDs of session children a test started; any still running is killed at teardown."""
    pids: list[int] = []
    yield pids
    for pid in pids:
        try:
            os.kill(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass


@pytest.mark.parametrize("ending", ["close", "framing"])
def test_an_unrequested_channel_end_stops_locally_and_reaps_a_session_child(
    spawn_child: Callable[[str], _Child],
    gobby_home: Path,
    session_children: list[int],
    ending: str,
) -> None:
    """A closed or broken channel does not prove gdaemon died: the worker stops and reaps its
    own children, logs the source, and publishes no shared intent, so a live supervisor keeps
    its crash and replacement handling and a dead one's successor keeps its own marker."""
    child = spawn_child(REAPING_MODE)
    child.reach_ready()
    reply = child.request(_invoke(SPAWN_OP, f"{GENERATION}:spawn"))
    assert reply is not None and isinstance(reply.get("result"), int), f"spawn reply: {reply}"
    pid = reply["result"]
    session_children.append(pid)
    grandchild = psutil.Process(pid)
    assert grandchild.ppid() == child.process.pid, "the session child is not the worker's child"
    assert os.getsid(pid) == pid, "the session child does not lead its own session"

    if ending == "framing":
        # A prefix over the limit is a framing error: the worker ends serving on its own.
        child.sock.sendall(FRAME_PREFIX.pack(MAX_FRAME_BYTES + 1))
    # The channel ends with no stop requested.
    child.sock.close()

    assert child.wait() == 0, f"the worker did not exit 0: {child.stderr()}"
    try:
        grandchild.wait(timeout=CHILD_EXIT_SECONDS)
    except psutil.TimeoutExpired:
        events = [item for item in child.records() if item["event"] != "reply_encoded"]
        pytest.fail(f"the worker's session child {pid} outlived the worker; records: {events}")
    requests = child.records("request_shutdown")
    assert [item["intent"] for item in requests] == ["stop"], f"request_shutdown: {requests}"
    assert len(child.records("shutdown_entered")) == 1, "the shutdown sequence did not run once"
    assert child.records("child_reap"), "the shutdown sequence did not reach the child reap"
    assert not get_shutdown_marker_path(gobby_home).exists(), "the channel end wrote a marker"
    sources = [
        item["message"]
        for item in child.records("log")
        if item["logger"] == "gobby.worker.stop" and CHANNEL_EOF_SOURCE in item["message"]
    ]
    assert len(sources) == 1, f"the channel end's source was not logged once: {sources}"


def test_a_requested_stop_closing_the_channel_keeps_its_own_intent_marker(
    spawn_child: Callable[[str], _Child], gobby_home: Path
) -> None:
    """The stop's own close also ends the serve loop; it must not read as an unrequested EOF."""
    child = spawn_child("plain")
    child.reach_ready()
    write_shutdown_intent(
        "shutdown-test", ShutdownIntent.RESTART, sender_pid=os.getpid(), home=gobby_home
    )

    child.sigterm()

    assert child.wait() == 0, f"the worker did not exit 0: {child.stderr()}"
    requests = child.records("request_shutdown")
    assert [item["intent"] for item in requests] == ["restart"], f"request_shutdown: {requests}"
    assert len(child.records("shutdown_entered")) == 1, "the shutdown sequence did not run once"
    marker = read_shutdown_intent(consume=False, max_age_seconds=float("inf"), home=gobby_home)
    assert (marker.intent, marker.source) == (ShutdownIntent.RESTART, "shutdown-test"), marker


def test_a_channel_eof_before_ready_cancels_create_as_python_mode_cancels_startup(
    spawn_child: Callable[[str], _Child], gobby_home: Path
) -> None:
    """Before READY there is no runner to stop: Python mode's watcher cancels the startup task,
    so create's rollback runs and no shutdown sequence or reap does. The worker matches that."""
    child = spawn_child("plain")
    bound = child.request(_handshake())
    assert bound is not None and "result" in bound, f"handshake reply: {bound}"
    for phase in PHASES[:-1]:
        reply = child.request(_initialize(phase))
        assert reply is not None and reply["result"]["status"] == "ready", reply

    child.sock.close()

    assert child.wait() == 0, f"the worker did not exit 0: {child.stderr()}"
    assert child.records("create_cancelled"), "the parked create was not cancelled"
    assert child.records("request_shutdown") == [], "a stop was requested before READY"
    assert child.records("shutdown_entered") == [], "the shutdown sequence ran before READY"
    assert not get_shutdown_marker_path(gobby_home).exists(), "an intent marker was written"
