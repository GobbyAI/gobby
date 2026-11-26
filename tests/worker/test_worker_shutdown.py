"""Tests for the marked worker's stop: Python's SIGTERM shutdown, armed at READY.

Before READY (the handshake, every initialize frame and the gaps between them) SIGTERM keeps
Python's default action and the worker dies with -15, as in Python mode's create window. At
READY the worker installs Python's signal handlers and one shutdown task that takes the frame
lock (waiting at most 1.0 s), logs ``worker stop: shutdown entry`` and runs
``shutdown_daemon_services`` with ``run_daemon``'s callbacks, a no-op PID cleanup and supervised
PID ownership, then closes the channel so the worker exits 0.

Tests that deliver a real SIGTERM run a child worker process. The child imports this module and
runs ``child_main``: it serves the real ``serve_worker`` loop over an inherited socket with a
synthetic create, synthetic ops and a recording stand-in for ``shutdown_daemon_services``, and
appends one JSON line per event to a record file the test reads.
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
from unittest.mock import AsyncMock, MagicMock

import pytest

from gobby.config.bootstrap import BootstrapConfig
from gobby.runner import GobbyRunner, run_gobby
from gobby.shutdown_intent import ShutdownIntent, write_shutdown_intent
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
from gobby.worker.phases import PhaseDriver

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(sys.platform == "win32", reason="the worker channel is unix-only"),
]

CREDENTIAL = "shutdown-test-credential"
GENERATION = 7
PHASES: tuple[str, ...] = tuple(phase.value for phase in InitPhase)
FRAME = struct.Struct(">I")
REPO_ROOT = Path(__file__).resolve().parents[2]
CHILD_SCRIPT = (
    "import sys\n"
    "from tests.worker.test_worker_shutdown import child_main\n"
    "child_main(sys.argv[1:])\n"
)
# A child imports the worker chain and the runner modules before its first reply, which takes
# 20 s or more on a loaded host, so a reply wait (and a whole sequence child) is generous. A
# wait that bounds a behaviour (the lock bound, the shutdown window) has its own constant.
CHILD_REPLY_SECONDS = 120.0
CHILD_EXIT_SECONDS = 15.0
SEQUENCE_CHILD_SECONDS = 180.0
IN_PROCESS_SECONDS = 5.0
SHUTDOWN_ENTRY = "worker stop: shutdown entry"
# The stop task waits at most 1.0 s for the frame lock; the test allows 0.2 s on top.
FRAME_LOCK_BOUND_SECONDS = 1.2
SLOW_OP_SECONDS = 0.3
STALLED_OP_SECONDS = 5.0
SLOW_SHUTDOWN_SECONDS = 2.0
SLOW_OP = "test.slow"
STALLED_OP = "test.stalled"
START_OP = "test.start"
BIND_OP = "test.bind"
HTTP_SERVE_OP = "services.start.http_serve"
# The child serves the real http_serve op on an ephemeral loopback port, with a recording
# terminal host, and its shutdown runs Python's real sequence.
SERVING_MODE = "serve_http"
# The child runs Python's real sequence directly on a serving runner with the same recorders.
SEQUENCE_SERVING_MODE = "sequence_serving"
# Modes whose shutdown runs Python's real sequence, with its side effects recorded.
REAL_SEQUENCE_MODES = ("real_shutdown", SERVING_MODE)
SERVER_EXITED_UNEXPECTEDLY = "HTTP server exited unexpectedly"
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
        for phase in InitPhase:
            async with phase_scope(phase, runner):
                record("phase_body", phase=phase.value, sigterm=_handler_label(signal.SIGTERM))
                if mode == "park_final" and phase is InitPhase.RUNTIME_SERVICES:
                    record("final_parked")
                    await asyncio.Event().wait()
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

    A notice is recorded instead of persisted; the text-generation cancel still runs.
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
    asyncio.run(serve_worker(WorkerBoot(channel_fd=int(channel), credential=CREDENTIAL)))
    record("served")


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
    parent, child = socket.socketpair()
    reader, writer = await asyncio.open_connection(sock=parent)
    serve = asyncio.create_task(
        serve_worker(WorkerBoot(channel_fd=child.detach(), credential=CREDENTIAL))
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

    assert child.wait() == 0, f"the worker did not exit 0: {child.stderr()}"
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

    assert child.wait() == 0, f"the worker did not exit 0: {child.stderr()}"
    records = child.records()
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
