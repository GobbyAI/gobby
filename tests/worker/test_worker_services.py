"""Worker service start ops: one op per start-list entry, each calling Python's own start.

Each op runs under the worker owner context, as the facade runs it, and returns
``{"entry", "ran", "result"}``. The runner is a double; ``worker_form`` is set on it, never
on ``GobbyRunner``. No daemon, database or network is used. The listener tests bind a real
loopback socket.
"""

from __future__ import annotations

import asyncio
import contextlib
import logging
import socket
import threading
from collections.abc import Awaitable, Callable, Iterator
from pathlib import Path
from types import SimpleNamespace
from typing import Any, cast
from unittest.mock import AsyncMock, MagicMock, patch

import pytest
from fastapi import FastAPI

from gobby.app_context import ServiceContainer, clear_app_context, set_app_context
from gobby.config.app import DaemonConfig
from gobby.runner import GobbyRunner, run_gobby
from gobby.runner_init.services import _build_message_processor
from gobby.runner_lifecycle_shutdown import _cancel_periodic_tasks
from gobby.runner_lifecycle_startup import StartupTracker
from gobby.runtime_grants.lease_view import RuntimeLeaseView
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.workspace_pane_labels import clear_pane_label
from gobby.worker import services
from gobby.worker.channel import WorkerBoot
from gobby.worker.decode import Bool, StrArray
from gobby.worker.gate import clear_in_worker, mark_in_worker, owner_scope
from gobby.worker.ops import OPS, resolve

pytestmark = pytest.mark.unit

LIFESPAN = ("pending_interaction_expire", "interactive_attention_monitor")
# A delivery that a stub never makes is waited for this long before the test asserts.
SETTLE_SECONDS = 1.0
# The serve loop's wait for its next frame in the run_gobby tests.
SERVE_WINDOW_SECONDS = 0.5
# Far above the lowest free descriptor; the worker branch never opens it here.
UNUSED_DESCRIPTOR = 1023


@pytest.fixture(autouse=True)
def _restore_uvicorn_error_filters() -> Iterator[None]:
    """http_serve installs a process-wide uvicorn.error filter; put the original list back."""
    uvicorn_error = logging.getLogger("uvicorn.error")
    original = list(uvicorn_error.filters)
    yield
    uvicorn_error.filters[:] = original


SUBSYSTEMS = "gobby.runner_lifecycle_subsystems"
# Entries whose op wraps one Python start function unchanged: entry -> (patch target, async).
DELEGATING_ENTRIES: dict[str, tuple[str, bool]] = {
    "web_chat_runtime": ("gobby.runner_lifecycle._start_web_chat_runtime", True),
    "terminal_host": (f"{SUBSYSTEMS}._start_terminal_host", True),
    "websocket_server": (f"{SUBSYSTEMS}._start_websocket_server", False),
    "mcp_connections": (f"{SUBSYSTEMS}._connect_mcp_servers", True),
    "code_index_bm25": (f"{SUBSYSTEMS}._repair_code_index_bm25", True),
    "embedding_check": (f"{SUBSYSTEMS}._check_embedding_service", True),
    "expansion_cleanup": (f"{SUBSYSTEMS}._cleanup_stale_expansion_runs_on_startup", True),
    "vector_store": (f"{SUBSYSTEMS}._initialize_vector_store", True),
    "code_index_tasks": (f"{SUBSYSTEMS}._start_code_index_tasks", False),
    "ui_development_server": (f"{SUBSYSTEMS}._maybe_start_ui_dev_server", False),
}
START_ENTRIES = (
    "message_processor",
    "owner_loop_bindings",
    "coordination_waits",
    "http_serve",
    "web_chat_runtime",
    "generation_endpoint_health",
    "terminal_host",
    "websocket_server",
    "mcp_connections",
    "code_index_bm25",
    "embedding_check",
    "expansion_cleanup",
    "vector_store",
    "code_index_tasks",
    "ui_development_server",
    "startup_ready",
)
ENTRY_PARAMS: dict[str, dict[str, type]] = {
    "http_serve": {"lifespan": StrArray},
    "code_index_tasks": {"bm25_ready": Bool},
}
# Registered op name -> (function in gobby.worker.services, declared params and specs).
REGISTRATIONS: dict[str, tuple[str, dict[str, type]]] = {
    **{
        f"services.start.{entry}": (f"start_{entry}", ENTRY_PARAMS.get(entry, {}))
        for entry in START_ENTRIES
    },
    "services.communications_start": ("communications_start", {}),
    "services.communications_inbound_open": ("communications_inbound_open", {}),
}


def _op(entry: str) -> Any:
    return getattr(services, f"start_{entry}")


async def _invoke(runner: object, entry: str, **params: object) -> dict[str, Any]:
    with owner_scope(runner):
        outcome = await _op(entry)(**params)
    assert isinstance(outcome, dict)
    return outcome


# --- registration -------------------------------------------------------------------------


@pytest.mark.parametrize("name", sorted(REGISTRATIONS))
def test_each_service_op_is_registered_with_its_declared_params(name: str) -> None:
    function_name, params = REGISTRATIONS[name]
    op = OPS.get(name)
    assert op is not None, f"{name} is not registered"
    assert {key: type(spec) for key, spec in op.params.items()} == params
    assert resolve(op) is getattr(services, function_name)


# --- delegating entries -------------------------------------------------------------------


@pytest.fixture
def start_spies() -> Iterator[dict[str, MagicMock]]:
    spies: dict[str, MagicMock] = {}
    with contextlib.ExitStack() as stack:
        for entry, (target, is_async) in DELEGATING_ENTRIES.items():
            spy = AsyncMock(return_value=None) if is_async else MagicMock(return_value=None)
            if entry == "code_index_bm25":
                spy.return_value = True
            spies[entry] = stack.enter_context(patch(target, spy))
        yield spies


def _run_mode_config(run_mode: str = "hub") -> SimpleNamespace:
    return SimpleNamespace(run_mode=lambda: run_mode)


def _delegating_runner(run_mode: str = "hub") -> SimpleNamespace:
    return SimpleNamespace(
        _shutdown_requested=False,
        http_server=SimpleNamespace(services=SimpleNamespace(shutdown_in_progress=False)),
        bootstrap_config=_run_mode_config(run_mode),
    )


@pytest.mark.asyncio
@pytest.mark.parametrize("entry", sorted(DELEGATING_ENTRIES))
async def test_each_start_op_calls_its_function_once_and_no_other(
    start_spies: dict[str, MagicMock], entry: str
) -> None:
    runner = _delegating_runner()
    params: dict[str, object] = {"bm25_ready": True} if entry == "code_index_tasks" else {}

    outcome = await _invoke(runner, entry, **params)

    assert outcome["entry"] == entry
    assert outcome["ran"] is True
    assert start_spies[entry].call_count == 1
    assert start_spies[entry].call_args.args[0] is runner
    others = {name: spy.call_count for name, spy in start_spies.items() if name != entry}
    assert others == dict.fromkeys(others, 0), "an entry that was not sent ran"
    if entry == "code_index_bm25":
        assert outcome["result"] is True


# Start ops whose tracked failure the reply reports: entry -> the declared subsystem id.
REPORTED_ENTRIES: dict[str, str] = {
    "terminal_host": "terminal_host",
    "mcp_connections": "mcp_servers",
    "code_index_bm25": "code_index_bm25",
    "embedding_check": "embeddings",
    "code_index_tasks": "code_index_tasks",
    "ui_development_server": "ui_development_server",
}
_PYTHON_TEXT = "connection refused by a private host"


def _record_failure(*args: object) -> object:
    tracker = args[1] if len(args) > 1 else None
    if isinstance(tracker, StartupTracker):
        tracker.error("Some subsystem", _PYTHON_TEXT)
    return True


@pytest.mark.asyncio
@pytest.mark.parametrize("entry", sorted(REPORTED_ENTRIES))
async def test_a_tracked_start_failure_reaches_the_reply_as_its_id_without_text(
    start_spies: dict[str, MagicMock], entry: str
) -> None:
    runner = _delegating_runner()
    params: dict[str, object] = {"bm25_ready": True} if entry == "code_index_tasks" else {}
    clean = await _invoke(runner, entry, **params)
    assert "errors" not in clean

    if entry == "ui_development_server":
        start_spies[entry].side_effect = RuntimeError(_PYTHON_TEXT)
    else:
        start_spies[entry].side_effect = _record_failure
    failed = await _invoke(runner, entry, **params)

    assert failed["ran"] is True
    assert failed.get("errors") == [REPORTED_ENTRIES[entry]]
    assert _PYTHON_TEXT not in repr(failed)


@pytest.mark.asyncio
async def test_code_index_tasks_runs_only_when_bm25_is_ready(
    start_spies: dict[str, MagicMock],
) -> None:
    runner = _delegating_runner()

    skipped = await _invoke(runner, "code_index_tasks", bm25_ready=False)
    assert skipped["ran"] is False
    start_spies["code_index_tasks"].assert_not_called()

    started = await _invoke(runner, "code_index_tasks", bm25_ready=True)
    assert started["ran"] is True
    start_spies["code_index_tasks"].assert_called_once()


@pytest.fixture
def marked_worker() -> Iterator[None]:
    mark_in_worker()
    try:
        yield
    finally:
        clear_in_worker()


@pytest.mark.asyncio
@pytest.mark.usefixtures("marked_worker")
async def test_code_index_tasks_start_the_sync_worker_and_no_maintenance_loop_in_a_worker(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The worker runs maintenance as its periodic group, so this entry starts no second loop."""
    started: list[str] = []

    def recording(name: str) -> Callable[..., Awaitable[None]]:
        async def loop(**_kwargs: object) -> None:
            started.append(name)

        return loop

    monkeypatch.setattr(
        "gobby.code_index.maintenance.code_index_maintenance_loop", recording("maintenance")
    )
    monkeypatch.setattr("gobby.code_index.sync_worker.sync_worker_loop", recording("sync"))
    active = DaemonConfig()
    runner = SimpleNamespace(
        _shutdown_requested=False,
        http_server=SimpleNamespace(
            services=SimpleNamespace(shutdown_in_progress=False, startup_ready=True)
        ),
        bootstrap_config=_run_mode_config(),
        config_runtime=SimpleNamespace(
            capture=lambda: SimpleNamespace(snapshot=SimpleNamespace(active=active))
        ),
        code_indexer=SimpleNamespace(storage=object(), run_db=object()),
        text_generation_service=None,
    )

    outcome = await _invoke(runner, "code_index_tasks", bm25_ready=True)
    await asyncio.gather(
        *(task for task in (runner._code_index_task, runner._sync_worker_task) if task is not None)
    )

    assert outcome["ran"] is True
    assert "errors" not in outcome
    assert started == ["sync"]
    assert runner._code_index_task is None


HUB_ONLY_ENTRIES = frozenset({"code_index_bm25", "expansion_cleanup", "vector_store"})


@pytest.mark.asyncio
@pytest.mark.parametrize("entry", sorted(DELEGATING_ENTRIES))
async def test_a_node_runner_skips_only_the_hub_only_start_ops(
    start_spies: dict[str, MagicMock], entry: str
) -> None:
    runner = _delegating_runner(run_mode="node")
    params: dict[str, object] = {"bm25_ready": True} if entry == "code_index_tasks" else {}

    outcome = await _invoke(runner, entry, **params)

    if entry in HUB_ONLY_ENTRIES:
        assert outcome["ran"] is False
        start_spies[entry].assert_not_called()
    else:
        assert outcome["ran"] is True
        assert start_spies[entry].call_count == 1
    if entry == "code_index_bm25":
        # A skipped projection is not ready, so the code index tasks are skipped too.
        assert outcome["result"] is False


@pytest.mark.asyncio
async def test_startup_ready_marks_the_services_ready() -> None:
    runner = _delegating_runner()
    runner.http_server.services.startup_ready = False

    outcome = await _invoke(runner, "startup_ready")

    assert outcome["ran"] is True
    assert runner.http_server.services.startup_ready is True


@pytest.mark.asyncio
async def test_coordination_waits_builds_and_starts_the_service() -> None:
    database = MagicMock(spec=PostgresHubDatabase)
    runner = SimpleNamespace(
        database=database, completion_registry=MagicMock(), coordination_wait_service=None
    )
    service = MagicMock()
    service.start = AsyncMock()
    with (
        patch(
            "gobby.events.coordination_waits.CoordinationWaitService", return_value=service
        ) as service_cls,
        patch("gobby.storage.coordination_waits.CoordinationWaitManager") as manager_cls,
        patch("gobby.utils.machine_id.require_machine_id", return_value="machine-a"),
    ):
        outcome = await _invoke(runner, "coordination_waits")

    assert outcome["ran"] is True
    manager_cls.assert_called_once_with(database)
    assert service_cls.call_args.args[:3] == (
        manager_cls.return_value,
        runner.completion_registry,
        "machine-a",
    )
    assert runner.coordination_wait_service is service
    service.start.assert_awaited_once_with()


# --- owner loop bindings ------------------------------------------------------------------


@pytest.fixture
def delivery_spies() -> Iterator[tuple[MagicMock, MagicMock]]:
    with (
        patch("gobby.agents.terminal_delivery.reopen_terminal_delivery_admission") as reopen,
        patch("gobby.agents.terminal_delivery.configure_terminal_delivery_offload") as offload,
    ):
        yield reopen, offload


def _loop_runner(http_services: object) -> SimpleNamespace:
    return SimpleNamespace(
        main_loop=None,
        http_server=SimpleNamespace(services=http_services),
        db_executor=SimpleNamespace(run=AsyncMock(), submit=MagicMock()),
        wake_dispatcher=MagicMock(),
        wake_replay_coordinator=MagicMock(),
    )


@pytest.mark.asyncio
async def test_owner_loop_bindings_set_both_loop_fields_and_bind_the_running_loop(
    delivery_spies: tuple[MagicMock, MagicMock],
) -> None:
    reopen, offload = delivery_spies
    http_services = SimpleNamespace(main_loop=None)
    runner = _loop_runner(http_services)
    loop = asyncio.get_running_loop()

    outcome = await _invoke(runner, "owner_loop_bindings")

    assert outcome["ran"] is True
    assert runner.main_loop is loop
    assert http_services.main_loop is loop
    reopen.assert_called_once_with()
    offload.assert_called_once_with(
        async_offload=runner.db_executor.run,
        sync_submit=runner.db_executor.submit,
        owner_loop=loop,
    )
    runner.wake_dispatcher.bind_owner_loop.assert_called_once_with(loop)
    runner.wake_replay_coordinator.bind_owner_loop.assert_called_once_with(loop)


@pytest.mark.asyncio
async def test_owner_loop_bindings_without_services_still_bind(
    delivery_spies: tuple[MagicMock, MagicMock],
) -> None:
    reopen, offload = delivery_spies
    runner = _loop_runner(None)
    loop = asyncio.get_running_loop()

    await _invoke(runner, "owner_loop_bindings")

    assert runner.main_loop is loop
    reopen.assert_called_once_with()
    assert offload.call_args.kwargs["owner_loop"] is loop
    runner.wake_dispatcher.bind_owner_loop.assert_called_once_with(loop)


@pytest.mark.asyncio
async def test_a_pane_label_cleared_after_the_bindings_is_published_on_the_worker_loop(
    delivery_spies: tuple[MagicMock, MagicMock],
) -> None:
    """Storage clears a label from an executor thread; its pane.renamed goes out on the loop."""
    _ = delivery_spies
    published: list[tuple[str, asyncio.AbstractEventLoop]] = []
    done = asyncio.Event()

    async def publish(pane_id: str) -> None:
        published.append((pane_id, asyncio.get_running_loop()))
        done.set()

    database = MagicMock()
    database.fetchone.return_value = {"id": "pane-a"}
    database.after_commit.side_effect = lambda notify: notify()
    runner = _loop_runner(None)
    runner.database = database
    runner.websocket_server = MagicMock()
    runner.websocket_server.workspace_ops._publish_pane_label = publish

    await _invoke(runner, "owner_loop_bindings")
    await asyncio.to_thread(clear_pane_label, database, "terminal-a")
    with contextlib.suppress(TimeoutError):
        await asyncio.wait_for(done.wait(), SETTLE_SECONDS)

    assert published == [("pane-a", asyncio.get_running_loop())]


@pytest.mark.asyncio
async def test_a_spawned_clear_after_the_bindings_schedules_on_the_worker_loop(
    delivery_spies: tuple[MagicMock, MagicMock],
) -> None:
    from gobby.hooks.event_handlers.clear_identity import stop_spawned_clear

    container = ServiceContainer(
        database=MagicMock(),
        session_manager=MagicMock(),
        task_manager=MagicMock(),
        agent_runner=MagicMock(),
    )
    runner = _loop_runner(container)
    loop = asyncio.get_running_loop()
    stopped_on: list[asyncio.AbstractEventLoop] = []
    stopped = asyncio.Event()

    async def record_stop(**_kwargs: object) -> dict[str, object]:
        stopped_on.append(asyncio.get_running_loop())
        stopped.set()
        return {"success": True}

    set_app_context(container)
    try:
        await _invoke(runner, "owner_loop_bindings")
        session = SimpleNamespace(agent_run_id="run-a", agent_depth=1, spawned_by_agent_id=None)
        with patch(
            "gobby.mcp_proxy.tools.agent_cancellation.stop_agent_run", side_effect=record_stop
        ):
            try:
                scheduled: object = await asyncio.to_thread(stop_spawned_clear, session)
            except RuntimeError as exc:
                scheduled = exc
            assert scheduled is True, f"spawned clear did not schedule: {scheduled!r}"
            await asyncio.wait_for(stopped.wait(), SETTLE_SECONDS)
    finally:
        clear_app_context()

    assert stopped_on == [loop]


# --- message processor --------------------------------------------------------------------


class FakeProcessor:
    """A message processor whose start is idempotent and records the loop it ran on."""

    def __init__(self, name: str) -> None:
        self.name = name
        self.starts = 0
        self.stops = 0
        self.start_loops: list[asyncio.AbstractEventLoop] = []
        self.running = False

    async def start(self) -> None:
        self.start_loops.append(asyncio.get_running_loop())
        if self.running:
            return
        self.running = True
        self.starts += 1

    async def stop(self) -> None:
        self.stops += 1
        self.running = False

    def set_hook_manager(self, hook_manager: object) -> None:
        del hook_manager


def _tracking_config(enabled: bool = True) -> MagicMock:
    config = MagicMock()
    config.message_tracking.enabled = enabled
    config.message_tracking.poll_interval = 5.0
    return config


def _processor_runner(*, worker_form: bool | None) -> SimpleNamespace:
    runner = SimpleNamespace(
        database=MagicMock(),
        session_manager=MagicMock(),
        db_executor=SimpleNamespace(run=AsyncMock()),
        websocket_server=None,
        communications_manager=None,
        http_server=SimpleNamespace(_hook_manager=None, services=None),
        message_processor=None,
        processor_start_admitted=False,
    )
    if worker_form is not None:
        runner.worker_form = worker_form
    return runner


def _prepare(runner: object, processor: FakeProcessor | None) -> Any:
    """Build one revision's message processor service for ``runner`` on the running loop."""
    loop = asyncio.get_running_loop()
    config = _tracking_config(enabled=processor is not None)
    with patch("gobby.runner_init.services.SessionMessageProcessor", return_value=processor):
        return _build_message_processor(cast(GobbyRunner, runner), config, loop)


async def _activate(prepared: Any) -> None:
    await asyncio.to_thread(prepared.activate)


async def _dispose(prepared: Any) -> None:
    await asyncio.to_thread(prepared.dispose)


@pytest.mark.asyncio
async def test_worker_form_activate_defers_the_start_until_admitted() -> None:
    python_mode = _processor_runner(worker_form=None)
    started = FakeProcessor("python-mode")
    await _activate(_prepare(python_mode, started))
    assert started.starts == 1

    mock_runner = MagicMock()
    mock_runner.message_processor = None
    mock_started = FakeProcessor("mock-runner")
    await _activate(_prepare(mock_runner, mock_started))
    assert mock_started.starts == 1

    worker = _processor_runner(worker_form=True)
    deferred = FakeProcessor("worker")
    await _activate(_prepare(worker, deferred))
    assert worker.message_processor is deferred
    assert deferred.starts == 0, "a worker-form activate() started an unadmitted processor"


def test_processor_op_awaits_the_start_on_the_owner_loop() -> None:
    runner = _processor_runner(worker_form=True)
    processor = FakeProcessor("current")
    runner.message_processor = processor
    owner_loops: list[asyncio.AbstractEventLoop] = []
    outcomes: list[dict[str, Any]] = []

    async def serve() -> None:
        owner_loops.append(asyncio.get_running_loop())
        outcomes.append(await _invoke(runner, "message_processor"))

    # A blocking .result() on the owner loop would deadlock it, so the op runs on its own
    # loop thread and the join is the bound.
    thread = threading.Thread(target=asyncio.run, args=(serve(),), daemon=True)
    thread.start()
    thread.join(timeout=5.0)

    assert not thread.is_alive(), "the processor op blocked its owner loop"
    assert runner.processor_start_admitted is True
    assert outcomes == [{"entry": "message_processor", "ran": True, "result": None}]
    assert processor.starts == 1
    assert processor.start_loops == owner_loops


@pytest.mark.asyncio
async def test_after_admission_a_revision_starts_its_replacement() -> None:
    runner = _processor_runner(worker_form=True)
    first, second = FakeProcessor("first"), FakeProcessor("second")
    revision_one = _prepare(runner, first)
    await _activate(revision_one)
    assert first.starts == 0, "a worker-form activate() started an unadmitted processor"

    outcome = await _invoke(runner, "message_processor")
    assert outcome["ran"] is True
    assert first.starts == 1

    await _activate(_prepare(runner, second))
    await _dispose(revision_one)
    assert second.starts == 1
    assert first.stops == 1
    assert runner.message_processor is second


@pytest.mark.asyncio
async def test_before_admission_the_op_starts_only_the_current_processor() -> None:
    runner = _processor_runner(worker_form=True)
    discarded, current = FakeProcessor("discarded"), FakeProcessor("current")
    revision_one = _prepare(runner, discarded)
    await _activate(revision_one)
    await _activate(_prepare(runner, current))
    await _dispose(revision_one)
    assert (discarded.starts, current.starts) == (0, 0)

    outcome = await _invoke(runner, "message_processor")

    assert outcome["ran"] is True
    assert (discarded.starts, current.starts) == (0, 1)


@pytest.mark.asyncio
async def test_a_disabled_then_enabled_tracking_revision_starts_after_admission() -> None:
    runner = _processor_runner(worker_form=True)
    first, second = FakeProcessor("first"), FakeProcessor("second")
    revision_one = _prepare(runner, first)
    await _activate(revision_one)

    outcome = await _invoke(runner, "message_processor")
    assert outcome["ran"] is True
    assert _prepare(runner, None) is None
    await _dispose(revision_one)
    assert runner.message_processor is None

    await _activate(_prepare(runner, second))
    assert second.starts == 1


@pytest.mark.asyncio
async def test_an_overlapping_op_and_activate_start_the_processor_once() -> None:
    runner = _processor_runner(worker_form=True)
    processor = FakeProcessor("shared")
    prepared = _prepare(runner, processor)
    await _activate(prepared)

    outcome, _ = await asyncio.gather(_invoke(runner, "message_processor"), _activate(prepared))

    assert outcome["ran"] is True
    assert processor.starts == 1


@pytest.mark.asyncio
@pytest.mark.parametrize("failure", ["raises", "times_out"])
@pytest.mark.parametrize("replaced", [False, True])
async def test_a_failed_processor_start_degrades_without_raising(
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
    failure: str,
    replaced: bool,
) -> None:
    monkeypatch.setattr(services, "PROCESSOR_START_TIMEOUT_SECONDS", 0.05)
    runner = _processor_runner(worker_form=True)
    replacement = FakeProcessor("replacement")
    failing = MagicMock()

    async def start() -> None:
        if replaced:
            runner.message_processor = replacement
        if failure == "raises":
            raise RuntimeError("processor start failed")
        await asyncio.Event().wait()

    failing.start = start
    runner.message_processor = failing
    caplog.set_level(logging.WARNING, logger=services.__name__)

    outcome = await _invoke(runner, "message_processor")

    assert runner.message_processor is (replacement if replaced else None)
    assert outcome["ran"] is False
    assert isinstance(outcome.get("error"), str) and outcome["error"]
    failures = [record for record in caplog.records if record.name == services.__name__]
    assert len(failures) == 1


@pytest.mark.asyncio
async def test_a_list_without_the_processor_entry_leaves_it_stopped_and_http_still_binds(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    runner = _processor_runner(worker_form=True)
    first, second = FakeProcessor("first"), FakeProcessor("second")
    revision_one = _prepare(runner, first)
    await _activate(revision_one)
    await _activate(_prepare(runner, second))
    await _dispose(revision_one)
    assert (first.starts, second.starts) == (0, 0)

    server = FakeServer()
    monkeypatch.setattr(services, "build_worker_server", lambda _runner: server)
    runner.http_server = _http_server_double()
    runner._shutdown_requested = False
    try:
        outcome = await _invoke(runner, "http_serve", lifespan=())
    finally:
        runner._shutdown_requested = True
        server.release.set()

    assert outcome["result"] == {"bound": True}
    assert (first.starts, second.starts) == (0, 0)


# --- http_serve ---------------------------------------------------------------------------


class FakeServer:
    """A uvicorn stand-in that binds at once and serves until released."""

    def __init__(self) -> None:
        self.started = False
        self.should_exit = False
        self.release = asyncio.Event()

    async def serve(self) -> None:
        self.started = True
        await self.release.wait()


def _http_server_double(port: int = 0) -> SimpleNamespace:
    return SimpleNamespace(
        app=FastAPI(),
        port=port,
        services=SimpleNamespace(worker_start_list=None, shutdown_in_progress=False),
    )


def _http_runner(port: int = 0) -> SimpleNamespace:
    return SimpleNamespace(
        _shutdown_requested=False,
        http_server=_http_server_double(port),
        bootstrap_config=SimpleNamespace(
            bind_host="127.0.0.1",
            daemon_port=port,
            websocket_port=port + 1,
            front_door=SimpleNamespace(enabled=False),
        ),
    )


def test_the_worker_server_is_built_as_run_daemon_builds_it() -> None:
    from gobby.servers.websocket_protocol import WebSocketProtocol

    runner = _http_runner(port=48123)

    server = services.build_worker_server(runner)

    assert cast(object, server.capture_signals) is contextlib.nullcontext
    config = server.config
    assert config.app is runner.http_server.app
    assert (config.host, config.port) == ("127.0.0.1", 48123)
    assert config.ws is WebSocketProtocol
    assert config.timeout_graceful_shutdown == 15
    assert config.proxy_headers is True
    assert config.forwarded_allow_ips == "127.0.0.1,::1"
    assert config.access_log is False


@pytest.mark.asyncio
async def test_http_serve_stores_the_lifespan_list_binds_and_installs_no_signal_handler(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    runner = _http_runner()
    server = FakeServer()
    monkeypatch.setattr(services, "build_worker_server", lambda _runner: server)
    loop = asyncio.get_running_loop()
    added = MagicMock()
    monkeypatch.setattr(loop, "add_signal_handler", added)
    signals = MagicMock()
    monkeypatch.setattr("signal.signal", signals)
    try:
        outcome = await _invoke(runner, "http_serve", lifespan=LIFESPAN)
    finally:
        runner._shutdown_requested = True
        server.release.set()

    assert outcome == {"entry": "http_serve", "ran": True, "result": {"bound": True}}
    assert runner.http_server.services.worker_start_list == frozenset(LIFESPAN)
    assert server.started is True
    added.assert_not_called()
    signals.assert_not_called()


@pytest.mark.asyncio
async def test_http_serve_installs_the_uvicorn_shutdown_filter_tied_to_the_shutdown_flag(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    from gobby.servers.uvicorn_shutdown import UvicornShutdownLogFilter

    uvicorn_error = logging.getLogger("uvicorn.error")
    before = list(uvicorn_error.filters)
    assert not [f for f in before if isinstance(f, UvicornShutdownLogFilter)]
    runner = _http_runner()
    server = FakeServer()
    monkeypatch.setattr(services, "build_worker_server", lambda _runner: server)
    try:
        await _invoke(runner, "http_serve", lifespan=LIFESPAN)
        added = [f for f in uvicorn_error.filters if f not in before]
        assert [type(f) for f in added] == [UvicornShutdownLogFilter]
        installed = cast(UvicornShutdownLogFilter, added[0])
        cancelled = logging.LogRecord(
            "uvicorn.error", logging.ERROR, __file__, 1, "request failed", None, None
        )
        cancelled.exc_info = (
            asyncio.CancelledError,
            asyncio.CancelledError("timeout graceful shutdown exceeded"),
            None,
        )
        assert installed.filter(cancelled) and cancelled.levelno == logging.ERROR
        runner.http_server.services.shutdown_in_progress = True
        assert installed.filter(cancelled) and cancelled.levelno == logging.INFO
    finally:
        runner._shutdown_requested = True
        server.release.set()


@pytest.mark.asyncio
async def test_http_serve_schedules_the_skill_prewarm_after_the_bind_without_waiting_on_it(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    started = asyncio.Event()
    project_ids: list[str | None] = []

    async def prewarm_skill_scripts(*, project_id: str | None) -> None:
        project_ids.append(project_id)
        started.set()
        await asyncio.Event().wait()

    runner = _http_runner()
    runner.http_server.services.project_id = "project-id"
    engine = SimpleNamespace(prewarm_skill_scripts=prewarm_skill_scripts)
    runner.http_server._hook_manager = SimpleNamespace(
        _workflow_handler=SimpleNamespace(rule_engine=engine)
    )
    server = FakeServer()
    monkeypatch.setattr(services, "build_worker_server", lambda _runner: server)
    try:
        outcome = await _invoke(runner, "http_serve", lifespan=LIFESPAN)
        await asyncio.wait_for(started.wait(), timeout=1)
        prewarm = runner._skill_prewarm_task
        assert outcome["result"] == {"bound": True}
        assert project_ids == ["project-id"]
        assert isinstance(prewarm, asyncio.Task) and not prewarm.done()
    finally:
        runner._shutdown_requested = True
        server.release.set()
        task = getattr(runner, "_skill_prewarm_task", None)
        if isinstance(task, asyncio.Task):
            task.cancel()
            await asyncio.wait({task})


@pytest.mark.asyncio
async def test_http_serve_with_the_port_held_fails_before_bind_and_arms_nothing(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    holder = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    holder.bind(("127.0.0.1", 0))
    holder.listen(1)
    port = holder.getsockname()[1]
    runner = _http_runner(port=port)
    built: list[Any] = []
    real_build = services.build_worker_server

    def build(target: object) -> Any:
        server = real_build(target)
        built.append(server)
        return server

    monkeypatch.setattr(services, "build_worker_server", build)
    try:
        try:
            await _invoke(runner, "http_serve", lifespan=())
        except Exception as exc:
            failure: Exception | None = exc
        else:
            failure = None
        await asyncio.sleep(0)
    finally:
        holder.close()

    assert failure is not None, "http_serve reported success with its port held"
    assert [server.started for server in built] == [False]
    current = asyncio.current_task()
    assert current is not None and current.cancelling() == 0, "a listener callback fired"


def _bootstrap(tmp_path: Path) -> Path:
    # run_gobby reads this temporary bootstrap before its worker branch, never the real one.
    config_path = tmp_path / "bootstrap.yaml"
    config_path.write_text(
        f"database_url: postgresql://localhost/gobby\nfiles_home: {tmp_path / 'files'}\n",
        encoding="utf-8",
    )
    config_path.chmod(0o600)
    return config_path


async def _exit_code(awaitable: Awaitable[None]) -> int | str | None:
    """0 for a normal return, the code of a SystemExit, or 'cancelled'."""
    try:
        await awaitable
    except SystemExit as exc:
        return exc.code
    except asyncio.CancelledError:
        return "cancelled"
    return 0


@pytest.mark.asyncio
async def test_listener_loss_after_bind_exits_the_worker_one_and_an_announced_stop_zero(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    config_path = _bootstrap(tmp_path)
    served: list[str] = []
    # The worker binds a view of gdaemon's lease before serving; no database is read here.
    monkeypatch.setattr(RuntimeLeaseView, "bind", lambda _self: None)

    def serving(announced: bool) -> Any:
        async def serve_worker(boot: WorkerBoot, **_kwargs: object) -> None:
            runner = _http_runner()
            server = FakeServer()
            monkeypatch.setattr(services, "build_worker_server", lambda _runner: server)
            await _invoke(runner, "http_serve", lifespan=())
            if announced:
                runner._shutdown_requested = True
            server.release.set()
            # The serve loop waits for a next frame that never comes.
            next_frame: asyncio.Future[None] = asyncio.get_running_loop().create_future()
            with contextlib.suppress(TimeoutError):
                await asyncio.wait_for(next_frame, SERVE_WINDOW_SECONDS)
            served.append("announced" if announced else "unannounced")

        return serve_worker

    boot = WorkerBoot(
        channel_fd=UNUSED_DESCRIPTOR, fencing_epoch=1, credential="services-test-credential"
    )

    # Each leg runs in its own task, as the worker's serve task, and the exit code is read
    # inside it: a SystemExit that left a task would escape the test's event loop.
    monkeypatch.setattr("gobby.worker.channel.serve_worker", serving(announced=True))
    announced_code = await asyncio.create_task(
        _exit_code(run_gobby(config_path=config_path, worker=boot))
    )
    assert announced_code == 0
    assert served == ["announced"], "an announced stop cancelled the serve task"

    monkeypatch.setattr("gobby.worker.channel.serve_worker", serving(announced=False))
    lost_code = await asyncio.create_task(
        _exit_code(run_gobby(config_path=config_path, worker=boot))
    )
    assert lost_code == 1, f"listener loss after bind ended the worker with {lost_code!r}"
    assert served == ["announced"], "the serve task outlived its lost listener"


# --- generation endpoint health -----------------------------------------------------------


@pytest.mark.asyncio
async def test_generation_endpoint_health_starts_one_task_that_shutdown_cancels() -> None:
    missing = SimpleNamespace(
        _shutdown_requested=False,
        http_server=SimpleNamespace(services=SimpleNamespace(generation_endpoint_health=None)),
    )
    skipped = await _invoke(missing, "generation_endpoint_health")
    assert skipped["ran"] is False
    assert getattr(missing, "_generation_endpoint_health_task", None) is None

    entered = asyncio.Event()

    async def run(shutdown_requested: object) -> None:
        assert callable(shutdown_requested)
        entered.set()
        await asyncio.Event().wait()

    coordinator = SimpleNamespace(run=MagicMock(side_effect=run))
    runner = SimpleNamespace(
        _shutdown_requested=False,
        http_server=SimpleNamespace(
            services=SimpleNamespace(generation_endpoint_health=coordinator)
        ),
    )

    outcome = await _invoke(runner, "generation_endpoint_health")

    assert outcome["ran"] is True
    coordinator.run.assert_called_once()
    task = getattr(runner, "_generation_endpoint_health_task", None)
    assert isinstance(task, asyncio.Task)
    await asyncio.wait_for(entered.wait(), SETTLE_SECONDS)
    await _cancel_periodic_tasks(cast(GobbyRunner, runner))
    assert task.cancelled()


# --- communications start -----------------------------------------------------------------


@pytest.mark.asyncio
async def test_communications_start_holds_inbound_before_it_starts_once() -> None:
    order: list[str] = []
    lifecycle = SimpleNamespace(hold_inbound=MagicMock(side_effect=lambda: order.append("hold")))
    manager = SimpleNamespace(
        _lifecycle=lifecycle, start=AsyncMock(side_effect=lambda: order.append("start"))
    )

    with owner_scope(
        SimpleNamespace(communications_manager=manager, bootstrap_config=_run_mode_config())
    ):
        await services.communications_start()

    assert order == ["hold", "start"]
    manager.start.assert_awaited_once_with()


@pytest.mark.asyncio
async def test_communications_start_reports_a_failure_by_id_and_a_missing_manager_is_a_no_op() -> (
    None
):
    with owner_scope(
        SimpleNamespace(communications_manager=None, bootstrap_config=_run_mode_config())
    ):
        missing = await services.communications_start()
    assert missing is None

    hold = MagicMock()
    manager = SimpleNamespace(
        _lifecycle=SimpleNamespace(hold_inbound=hold),
        start=AsyncMock(side_effect=RuntimeError("comms start failed")),
    )
    with owner_scope(
        SimpleNamespace(communications_manager=manager, bootstrap_config=_run_mode_config())
    ):
        failed = await services.communications_start()

    hold.assert_called_once_with()
    assert failed == {"errors": ["communications"]}


@pytest.mark.asyncio
async def test_a_node_runner_skips_communications_start() -> None:
    order: list[str] = []

    async def start() -> None:
        order.append("start")

    manager = SimpleNamespace(
        _lifecycle=SimpleNamespace(hold_inbound=lambda: order.append("hold")), start=start
    )
    runner = SimpleNamespace(
        communications_manager=manager, bootstrap_config=_run_mode_config("node")
    )

    with owner_scope(runner):
        await services.communications_start()

    assert order == [], "a node runner held inbound or started the manager"
