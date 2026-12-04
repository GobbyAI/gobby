"""A marked child worker process and the fixtures that start it.

``spawn_child`` starts a child worker over an inherited socket. The child imports this module
and runs ``child_main``: it serves the real ``serve_worker`` loop with a synthetic create,
synthetic ops and a recording stand-in for ``shutdown_daemon_services``, and appends one JSON
line per event to a record file the test reads. ``tests/worker/conftest.py`` exposes
``gobby_home`` and ``spawn_child`` as fixtures; this module defines no tests.
"""

from __future__ import annotations

import asyncio
import json
import logging
import os
import signal
import socket
import struct
import subprocess
import sys
import time
from collections.abc import Callable, Coroutine, Iterator, Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

from gobby.runner import run_standalone
from gobby.shutdown_intent import ShutdownIntent
from gobby.worker import channel as channel_module
from gobby.worker.channel import (
    WORKER_CHANNEL_FD_ENV,
    WORKER_CREDENTIAL_FD_ENV,
    WORKER_MARKER_ENV,
    WorkerBoot,
    serve_worker,
)
from gobby.worker.facade import WorkerFacade
from gobby.worker.gate import current_owner, phase_scope
from gobby.worker.ops import OPS, DomainOp
from gobby.worker.phase_ids import InitPhase

CREDENTIAL = "shutdown-test-credential"
GENERATION = 7
PHASES: tuple[str, ...] = tuple(phase.value for phase in InitPhase)
FRAME = struct.Struct(">I")
REPO_ROOT = Path(__file__).resolve().parents[2]
CHILD_SCRIPT = (
    "import sys\nfrom tests.worker.worker_child import child_main\nchild_main(sys.argv[1:])\n"
)
# A child imports the worker chain and the runner modules before its first reply, which takes
# 20 s or more on a loaded host, so a reply wait is generous. A wait that bounds a behaviour
# (the lock bound, the shutdown window) has its own constant.
CHILD_REPLY_SECONDS = 120.0
CHILD_EXIT_SECONDS = 15.0
SLOW_OP_SECONDS = 0.3
STALLED_OP_SECONDS = 5.0
SLOW_SHUTDOWN_SECONDS = 2.0
SLOW_OP = "test.slow"
STALLED_OP = "test.stalled"
START_OP = "test.start"
BIND_OP = "test.bind"
# Starts a long-lived child of the worker in its own session, as daemon git runs, so only the
# worker's child reap can end it.
SPAWN_OP = "test.spawn_session_child"
SESSION_CHILD_SECONDS = 600
# The child serves the real http_serve op on an ephemeral loopback port, with a recording
# terminal host, and its shutdown runs Python's real sequence.
SERVING_MODE = "serve_http"
# The child runs Python's real sequence directly on a serving runner with the same recorders.
SEQUENCE_SERVING_MODE = "sequence_serving"
# The real sequence on a host whose SRT install verifies. A stop preserves the SRT monitor, and
# the reap leaves every child alone when the install cannot be verified, as in a bare test home;
# this mode stands in a verified install, so the reap runs as it does on an installed machine.
REAPING_MODE = "real_shutdown_reaping"
# Modes whose shutdown runs Python's real sequence, with its side effects recorded.
REAL_SEQUENCE_MODES = ("real_shutdown", SERVING_MODE, REAPING_MODE)
# Python's own uvicorn drain budget, which the worker's http_serve stores (gobby.worker.services).
UVICORN_DRAIN_SECONDS = 15


# ---------------------------------------------------------------------------
# Wire helpers shared by the in-process and child tests
# ---------------------------------------------------------------------------


def _envelope(command: str, body: object, operation_id: str) -> bytes:
    obj = {
        "protocol_version": 1,
        "generation": GENERATION,
        "operation_id": operation_id,
        "command": command,
        "body": body,
    }
    return json.dumps(obj, separators=(",", ":")).encode("utf-8")


def _handshake() -> bytes:
    return _envelope("handshake", {"credential": CREDENTIAL}, f"{GENERATION}:0")


def _initialize(phase: str) -> bytes:
    return _envelope("initialize", {"phase": phase}, f"{GENERATION}:init:{phase}")


def _invoke(op: str, operation_id: str, params: Mapping[str, object] | None = None) -> bytes:
    return _envelope("invoke", {"op": op, "params": dict(params or {})}, operation_id)


def _frame(payload: bytes) -> bytes:
    return FRAME.pack(len(payload)) + payload


# ---------------------------------------------------------------------------
# The child worker process
# ---------------------------------------------------------------------------


class _Recorder:
    """Appends one JSON object per event to the record file, with a monotonic stamp."""

    def __init__(self, path: Path) -> None:
        self._path = path

    def __call__(self, event: str, **fields: object) -> None:
        line = json.dumps({"event": event, "t": time.monotonic(), **fields}, default=str)
        with self._path.open("a", encoding="utf-8") as handle:
            handle.write(line + "\n")
            handle.flush()


class _RecordHandler(logging.Handler):
    """Forwards every gobby log record at INFO or above to the record file."""

    def __init__(self, record: _Recorder) -> None:
        super().__init__(level=logging.INFO)
        self._record = record

    def emit(self, record: logging.LogRecord) -> None:
        self._record("log", logger=record.name, level=record.levelname, message=record.getMessage())


_CHILD: dict[str, Any] = {}


def _child_record() -> _Recorder:
    record = _CHILD["record"]
    assert isinstance(record, _Recorder)
    return record


async def _no_op_async(*_args: object, **_kwargs: object) -> None:
    return None


class _EmptyAsgiApp:
    """An ASGI app that serves nothing, with the ``state`` the shutdown sequence writes."""

    def __init__(self) -> None:
        self.state = SimpleNamespace()

    async def __call__(self, scope: object, receive: object, send: object) -> None:
        return None


class _RecordingHost:
    """A terminal host that records the calls Python's shutdown sequence makes on it."""

    def __init__(self, record: _Recorder) -> None:
        self._record = record

    def begin_shutdown(self) -> None:
        self._record("host_begin_shutdown")

    async def stop(self, *, drain_host: bool) -> None:
        self._record("host_stop", drain_host=drain_host)

    def preserved_host_pid(self) -> int | None:
        return None


class _ChildRunner:
    """A runner double complete enough for Python's shutdown sequence to run against it.

    ``serving`` adds what the real http_serve op and the terminal host steps read: the HTTP
    server's services and a recording terminal host.
    """

    def __init__(self, record: _Recorder, *, serving: bool = False) -> None:
        self._record = record
        self.worker_form = True
        self._shutdown_requested = False
        self._shutdown_intent: ShutdownIntent | None = None
        self._drain_terminals_on_shutdown = False
        self.http_server = SimpleNamespace(
            app=_EmptyAsgiApp(),
            port=0,
            services=None,
            _terminate_streamable_http_sessions=_no_op_async,
        )
        self.bootstrap_config = SimpleNamespace(
            bind_host="127.0.0.1",
            daemon_port=0,
            websocket_port=0,
            front_door=SimpleNamespace(enabled=False),
        )
        self.communications_manager = None
        self.lifecycle_manager = SimpleNamespace(stop=_no_op_async)
        self.mcp_proxy = SimpleNamespace(disconnect_all=_no_op_async)
        self.database = SimpleNamespace(close=lambda: None)
        self.terminal_host_manager: _RecordingHost | None = None
        self.websocket_server = None
        self.agent_lifecycle_monitor = None
        self.cron_scheduler = None
        self.message_processor = None
        self.startup_config = SimpleNamespace(ui=SimpleNamespace(enabled=False))
        if serving:
            self.http_server.services = SimpleNamespace()
            self.terminal_host_manager = _RecordingHost(record)

    def request_shutdown(
        self, intent: ShutdownIntent | None = None, *, drain_terminals: bool = False
    ) -> None:
        self._record(
            "request_shutdown",
            intent=None if intent is None else str(intent),
            drain_terminals=drain_terminals,
        )
        if intent is not None:
            self._shutdown_intent = intent
        self._drain_terminals_on_shutdown = self._drain_terminals_on_shutdown or drain_terminals
        self._shutdown_requested = True


def _handler_label(signum: signal.Signals) -> str:
    handler = signal.getsignal(signum)
    if handler is signal.SIG_DFL:
        return "SIG_DFL"
    if handler is signal.default_int_handler:
        return "default_int_handler"
    return "other"


def _child_create(record: _Recorder, mode: str) -> Callable[[], Coroutine[Any, Any, object]]:
    async def create() -> object:
        runner = _ChildRunner(record, serving=mode == SERVING_MODE)
        try:
            for phase in InitPhase:
                async with phase_scope(phase, runner):
                    record("phase_body", phase=phase.value, sigterm=_handler_label(signal.SIGTERM))
                    if mode == "park_final" and phase is InitPhase.RUNTIME_SERVICES:
                        record("final_parked")
                        await asyncio.Event().wait()
        except asyncio.CancelledError:
            # Where GobbyRunner.create runs its rollback.
            record("create_cancelled")
            raise
        return runner

    return create


async def _child_slow_op() -> str:
    _child_record()("op_started", op=SLOW_OP)
    await asyncio.sleep(SLOW_OP_SECONDS)
    _child_record()("op_done", op=SLOW_OP)
    return "slow-done"


async def _child_stalled_op() -> str:
    _child_record()("op_started", op=STALLED_OP)
    await asyncio.sleep(STALLED_OP_SECONDS)
    _child_record()("op_done", op=STALLED_OP)
    return "stalled-done"


async def _child_start_op() -> str:
    _child_record()("start_op_ran")
    return "started"


async def _child_spawn_op() -> int:
    """Start a child in its own session and return its PID; only the reap can end it."""
    process = subprocess.Popen(
        ["sleep", str(SESSION_CHILD_SECONDS)],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        start_new_session=True,
    )
    _CHILD["session_child"] = process
    _child_record()("session_child", pid=process.pid)
    return process.pid


class _BoundServer:
    """What http_serve leaves on the runner once its listener is bound."""

    started = True
    should_exit = False


async def _child_bind_op() -> str:
    """Stand in for http_serve: store a bound server and its finished serve task."""
    runner = current_owner()
    task = asyncio.create_task(_no_op_async())
    await task
    runner.worker_http_server = _BoundServer()
    runner.worker_http_task = task
    _child_record()("bound")
    return "bound"


_CHILD_OPS: Mapping[str, DomainOp] = {
    name: DomainOp(name=name, func=f"{__name__}:{function}", params={})
    for name, function in (
        (SLOW_OP, "_child_slow_op"),
        (STALLED_OP, "_child_stalled_op"),
        (START_OP, "_child_start_op"),
        (BIND_OP, "_child_bind_op"),
        (SPAWN_OP, "_child_spawn_op"),
    )
}


def _qualified(function: object) -> str:
    return f"{getattr(function, '__module__', '?')}:{getattr(function, '__qualname__', '?')}"


def _shutdown_call_fields(
    runner: Any, server: object, server_task: object, drain: object, callbacks: Mapping[str, Any]
) -> dict[str, object]:
    """What one shutdown_daemon_services call received, as plain values."""
    from gobby.worker.stop import shutdown_requested_event

    done = getattr(server_task, "done", None)
    ownership = callbacks.get("ownership_resolution")
    return {
        "shutdown_requested": getattr(runner, "_shutdown_requested", None),
        "event_set": shutdown_requested_event(runner).is_set(),
        "server_type": _qualified(type(server)),
        "server_is_stored": server is getattr(runner, "worker_http_server", None),
        "server_started": getattr(server, "started", None),
        "task_is_stored": server_task is getattr(runner, "worker_http_task", None),
        "task_done": done() if callable(done) else None,
        "drain": drain,
        "ownership": type(ownership).__name__,
        "callbacks": {
            name: _qualified(value)
            for name, value in callbacks.items()
            if name != "ownership_resolution"
        },
    }


def _install_sequence_recorders(record: _Recorder) -> None:
    """Record the daemon notices and the text-generation cancel Python's sequence makes.

    A notice is recorded instead of persisted; the text-generation cancel still runs. The
    stop's Stop-hook grace callback still runs but waits no time: that wait is not part of
    the order under test, and it would otherwise take five of the child's fifteen exit seconds.
    """
    from gobby import runner_lifecycle_shutdown
    from gobby.ai._text_generation_adapters import shutdown_cli_text_generation_calls
    from gobby.sessions import daemon_notices

    async def recording_notice(_runner: object, content: str, **_kwargs: object) -> None:
        record("daemon_notice", content=content)

    real_cancel = shutdown_cli_text_generation_calls

    async def recording_cancel(**kwargs: Any) -> None:
        record("text_generation_cancel")
        await real_cancel(**kwargs)

    vars(daemon_notices)["send_daemon_notice"] = recording_notice
    vars(runner_lifecycle_shutdown)["shutdown_cli_text_generation_calls"] = recording_cancel
    vars(runner_lifecycle_shutdown)["_CRITICAL_STOP_HOOK_GRACE_SECONDS"] = 0.0


def _recording_reap(record: _Recorder, reap: Callable[..., Any]) -> Callable[..., Any]:
    """Wrap the reap callback the shutdown received so its call is recorded, then run it."""

    async def recording(**kwargs: Any) -> None:
        record("child_reap")
        await reap(**kwargs)

    return recording


def _install_shutdown_double(record: _Recorder, mode: str, home: Path) -> None:
    """Replace or wrap shutdown_daemon_services in the child, recording each call."""
    from gobby import runner_lifecycle_shutdown

    real = runner_lifecycle_shutdown.shutdown_daemon_services
    if mode in REAL_SEQUENCE_MODES:
        _install_sequence_recorders(record)
    if mode == REAPING_MODE:
        from gobby.agents import srt_monitor

        # Paths no child runs, so the reap pins no monitor and keeps nothing for SRT.
        verified = (str(home / "node"), str(home / "runner.mjs"))
        vars(srt_monitor)["verified_monitor_paths"] = lambda: verified

    async def recording(
        runner: Any, server: Any, server_task: Any, drain: int, **callbacks: Any
    ) -> None:
        record(
            "shutdown_entered",
            **_shutdown_call_fields(runner, server, server_task, drain, callbacks),
        )
        if mode in REAL_SEQUENCE_MODES:
            reap = _recording_reap(record, callbacks["reap_remaining_child_processes"])
            callbacks["reap_remaining_child_processes"] = reap
            await real(runner, server, server_task, drain, **callbacks)
            record("shutdown_returned")
            return
        callbacks["cleanup_pid_file"]()
        record("pid_cleanup_ran", pid_file_exists=(home / "gobby.pid").exists())
        if mode == "slow_shutdown":
            await asyncio.sleep(SLOW_SHUTDOWN_SECONDS)
        record("shutdown_returned")

    vars(runner_lifecycle_shutdown)["shutdown_daemon_services"] = recording


def _install_facade(record: _Recorder, mode: str) -> None:
    """Make serve_worker build its facade with the synthetic create and ops."""
    from gobby.worker import facade as facade_module

    create = _child_create(record, mode)

    class ChildFacade(WorkerFacade):
        def __init__(self, **kwargs: Any) -> None:
            kwargs.pop("config_path", None)
            kwargs.pop("verbose", None)
            super().__init__(ops={**OPS, **_CHILD_OPS}, create=create, **kwargs)

    vars(facade_module)["WorkerFacade"] = ChildFacade


def _install_reply_recorder(record: _Recorder) -> None:
    """Record each reply frame as the serve loop encodes it, before its bytes are written."""
    real_encode = channel_module.encode_frame

    def recording(payload: bytes) -> bytes:
        reply = json.loads(payload)
        record("reply_encoded", operation_id=reply.get("operation_id"))
        return real_encode(payload)

    vars(channel_module)["encode_frame"] = recording


@dataclass(frozen=True)
class _ServingCase:
    """The intent and terminal opt-in a serving runner shuts down with."""

    intent: ShutdownIntent
    drain_terminals: bool

    @property
    def mode(self) -> str:
        return f"{SEQUENCE_SERVING_MODE}:{self.intent.value}:{int(self.drain_terminals)}"

    @classmethod
    def from_mode(cls, mode: str) -> _ServingCase:
        _, intent, drain = mode.split(":")
        return cls(ShutdownIntent(intent), drain == "1")


async def _direct_shutdown(
    record: _Recorder, with_server: bool, serving: _ServingCase | None = None
) -> None:
    """Run Python's shutdown sequence directly on an unstarted server and a completed task.

    ``with_server`` False takes the runner's ``http_server`` away after the server is built,
    which is the state a stop armed before READY would see: no app server on the runner.
    ``serving`` runs it on a serving runner with the sequence recorders the marked worker's
    serving mode installs, under that case's intent and terminal opt-in.
    """
    from gobby.runner_lifecycle_processes import _reap_remaining_child_processes
    from gobby.runner_lifecycle_shutdown import (
        _await_critical_stop_hook_grace_window,
        _shutdown_websocket_server,
        shutdown_daemon_services,
    )
    from gobby.runner_pid_file import SupervisedPidOwnership
    from gobby.telemetry import shutdown_telemetry
    from gobby.worker.services import build_worker_server

    runner: Any = _ChildRunner(record, serving=serving is not None)
    runner._shutdown_requested = True
    reap: Callable[..., Any] = _reap_remaining_child_processes
    if serving is not None:
        _install_sequence_recorders(record)
        reap = _recording_reap(record, reap)
        runner._shutdown_intent = serving.intent
        runner._drain_terminals_on_shutdown = serving.drain_terminals
    server = build_worker_server(runner)
    task = asyncio.create_task(_no_op_async())
    await task
    if not with_server:
        runner.http_server = None
    record("shutdown_entered")
    await shutdown_daemon_services(
        runner,
        server,
        task,
        UVICORN_DRAIN_SECONDS,
        await_critical_stop_hook_grace_window=_await_critical_stop_hook_grace_window,
        shutdown_websocket_server=_shutdown_websocket_server,
        reap_remaining_child_processes=reap,
        shutdown_telemetry=shutdown_telemetry,
        cleanup_pid_file=lambda: None,
        ownership_resolution=SupervisedPidOwnership(),
    )
    record("shutdown_returned")


def child_main(argv: Sequence[str]) -> None:
    """The child worker: ``<mode> <record path> <channel descriptor or ->``."""
    mode, record_path, channel = argv
    record = _Recorder(Path(record_path))
    _CHILD["record"] = record
    gobby_logger = logging.getLogger("gobby")
    gobby_logger.setLevel(logging.INFO)
    gobby_logger.addHandler(_RecordHandler(record))
    home = Path(os.environ["GOBBY_HOME"])
    if mode in ("sequence_with_server", "sequence_without_server"):
        asyncio.run(_direct_shutdown(record, mode == "sequence_with_server"))
        return
    if mode.startswith(SEQUENCE_SERVING_MODE):
        asyncio.run(_direct_shutdown(record, True, _ServingCase.from_mode(mode)))
        return
    (home / "gobby.pid").write_text(str(os.getpid()), encoding="utf-8")
    _install_shutdown_double(record, mode, home)
    _install_facade(record, mode)
    _install_reply_recorder(record)
    record("serving")

    def serve() -> None:
        asyncio.run(
            serve_worker(
                WorkerBoot(channel_fd=int(channel), fencing_epoch=1, credential=CREDENTIAL)
            )
        )
        record("served")

    # The worker gdaemon launches ends through the runner's standalone exit, which skips
    # module finalization; the child ends the same way so its exit times the same path.
    run_standalone(serve)


@dataclass
class _Child:
    """One child worker process and the parent's end of its channel."""

    process: subprocess.Popen[bytes]
    sock: socket.socket
    record_path: Path
    stderr_path: Path

    def send(self, request: bytes) -> None:
        self.sock.sendall(_frame(request))

    def read_reply(self, timeout: float = CHILD_REPLY_SECONDS) -> dict[str, Any] | None:
        """The next reply frame, or None if the channel closes or nothing arrives in time."""
        self.sock.settimeout(timeout)
        try:
            prefix = self._read_exactly(FRAME.size)
            if prefix is None:
                return None
            (size,) = FRAME.unpack(prefix)
            body = self._read_exactly(size)
        except (TimeoutError, ConnectionError):
            return None
        if body is None:
            return None
        reply: dict[str, Any] = json.loads(body)
        return reply

    def _read_exactly(self, size: int) -> bytes | None:
        chunks = bytearray()
        while len(chunks) < size:
            chunk = self.sock.recv(size - len(chunks))
            if not chunk:
                return None
            chunks.extend(chunk)
        return bytes(chunks)

    def request(self, raw: bytes, timeout: float = CHILD_REPLY_SECONDS) -> dict[str, Any] | None:
        self.send(raw)
        return self.read_reply(timeout)

    def reach_ready(self) -> None:
        bound = self.request(_handshake())
        assert bound is not None and "result" in bound, f"handshake reply: {bound}"
        for phase in PHASES:
            reply = self.request(_initialize(phase))
            assert reply is not None and reply["result"]["status"] == "ready", (
                f"initialize {phase} reply: {reply}"
            )

    def sigterm(self) -> float:
        """Send SIGTERM to the child and return the monotonic time just before it."""
        sent_at = time.monotonic()
        os.kill(self.process.pid, signal.SIGTERM)
        return sent_at

    def wait(self, timeout: float = CHILD_EXIT_SECONDS) -> int | None:
        try:
            return self.process.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            return None

    def records(self, event: str | None = None) -> list[dict[str, Any]]:
        if not self.record_path.exists():
            return []
        lines = self.record_path.read_text(encoding="utf-8").splitlines()
        found = [json.loads(line) for line in lines if line]
        return found if event is None else [item for item in found if item["event"] == event]

    def wait_for_record(self, event: str, timeout: float = CHILD_REPLY_SECONDS) -> bool:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if self.records(event):
                return True
            if self.process.poll() is not None:
                return bool(self.records(event))
            time.sleep(0.02)
        return False

    def stderr(self) -> str:
        return self.stderr_path.read_text(encoding="utf-8", errors="replace")

    def close(self) -> None:
        self.sock.close()
        if self.process.poll() is None:
            self.process.kill()
            self.process.wait(timeout=CHILD_EXIT_SECONDS)


def _child_env(home: Path) -> dict[str, str]:
    env = {
        name: value
        for name, value in os.environ.items()
        if name not in (WORKER_MARKER_ENV, WORKER_CHANNEL_FD_ENV, WORKER_CREDENTIAL_FD_ENV)
    }
    env["GOBBY_HOME"] = str(home)
    return env


@pytest.fixture
def gobby_home(tmp_path: Path) -> Path:
    home = tmp_path / "home"
    home.mkdir()
    return home


@pytest.fixture
def spawn_child(tmp_path: Path, gobby_home: Path) -> Iterator[Callable[[str], _Child]]:
    """Start child workers in a mode; every child is closed (and killed if alive) at teardown."""
    children: list[_Child] = []

    def spawn(mode: str) -> _Child:
        index = len(children)
        record_path = tmp_path / f"record-{index}.jsonl"
        stderr_path = tmp_path / f"stderr-{index}.txt"
        parent, child = socket.socketpair()
        with stderr_path.open("wb") as stderr:
            process = subprocess.Popen(
                [sys.executable, "-c", CHILD_SCRIPT, mode, str(record_path), str(child.fileno())],
                cwd=REPO_ROOT,
                env=_child_env(gobby_home),
                pass_fds=(child.fileno(),),
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=stderr,
            )
        child.close()
        spawned = _Child(process, parent, record_path, stderr_path)
        children.append(spawned)
        return spawned

    yield spawn
    for spawned in children:
        spawned.close()
