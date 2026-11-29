"""The recovery ops a worker serves after the hook barrier.

The session reconciliation, dead handoff and wake replay ops are called under the worker
owner scope with the runner they read, as the facade calls them. The construction, agent,
sandbox, completion, monitor, pipeline and fenced-run ops are invoked through
``WorkerFacade.handle`` with the real op table, as the native recovery driver calls them.
A runner that can wake carries a real ``WakeDispatcher`` as ``wake_dispatcher``, so the
turn-end idle hold is observed on the instance every wake source uses.
"""

from __future__ import annotations

import asyncio
import inspect
import json
import logging
from collections.abc import Awaitable, Callable, Coroutine, Mapping
from datetime import UTC, datetime, timedelta
from types import SimpleNamespace
from typing import TYPE_CHECKING, Any, cast
from unittest.mock import AsyncMock, MagicMock, call, patch
from uuid import uuid4

import pytest

from gobby import runner_lifecycle_reconcile, runner_lifecycle_subsystems
from gobby.agents.lifecycle_monitor import AgentLifecycleMonitor
from gobby.events.completion_registry import CompletionEventRegistry
from gobby.events.live_wake import TerminalActivity
from gobby.events.wake import WakeDispatcher
from gobby.events.wake_recovery import WakeReplayCoordinator
from gobby.hooks.inbox import HookInboxBarrierResult
from gobby.runner_hook_replay import classify_hook_replay_barrier
from gobby.runner_lifecycle_agents import _RUN_REPLAY_PAGE_SIZE
from gobby.storage.agents import LocalAgentRunManager
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.pipeline_subscribers import CompletionSubscriberManager
from gobby.storage.sessions import SessionManager
from gobby.storage.tasks import LocalTaskManager
from gobby.storage.terminals import TerminalManager
from gobby.utils.machine_id import require_machine_id
from gobby.worker import recovery
from gobby.worker.facade import WorkerFacade
from gobby.worker.gate import owner_scope, phase_scope
from gobby.worker.ops import OPS, resolve
from gobby.worker.phase_ids import InitPhase
from gobby.worker.recovery import _hold_turn_end_idle, _TurnEndIdleHold
from tests import test_runner_lifecycle_restart_replay as restart_replay
from tests.agents.detection_test_support import BundledDetectionRegistry
from tests.agents.terminal_fixtures import make_pending_terminal

if TYPE_CHECKING:
    from gobby.runner import GobbyRunner

pytestmark = pytest.mark.unit

_HORIZON_MS = 1_700_000_000_000
_MACHINE_ID = "recovery-ops-machine"
_CHILD = "c1"
_SUBSYSTEMS = "gobby.runner_lifecycle_subsystems"
_HANDOFF_SKIPPED = "Dead handoff resume skipped: the hook replay barrier is incomplete"


class _SessionStore:
    """A session store that records every stale-session query the dispatcher makes."""

    def __init__(self) -> None:
        self.listed: list[dict[str, object]] = []
        self.listeners: list[Callable[..., object]] = []

    def list(self, **filters: object) -> list[object]:
        self.listed.append(filters)
        return []

    def register_status_transition_listener(self, listener: Callable[..., object]) -> None:
        self.listeners.append(listener)


class _NoUndeliveredWakes:
    def get_undelivered_wake_recipients(self) -> list[str]:
        return []


async def _run_db(func: Any, *args: Any, **kwargs: Any) -> Any:
    return func(*args, **kwargs)


async def _empty_probe(_session: object, _terminal: object | None) -> TerminalActivity:
    raise AssertionError("no session should be probed")


def _dispatcher(store: Any = None) -> WakeDispatcher:
    sessions: Any = _SessionStore() if store is None else store
    messages: Any = MagicMock()
    return WakeDispatcher(
        session_manager=sessions,
        ism_manager=messages,
        run_db=_run_db,
        activity_probe=_empty_probe,
    )


def _coordinator(dispatcher: WakeDispatcher) -> WakeReplayCoordinator:
    messages: Any = _NoUndeliveredWakes()
    sessions: Any = _SessionStore()
    return WakeReplayCoordinator(
        message_manager=messages,
        session_manager=sessions,
        dispatcher=dispatcher,
        run_db=_run_db,
    )


def held_now(runner: Any) -> bool:
    """Whether the runner's dispatcher reconciles turn-end idling through the hold."""
    return isinstance(runner.wake_dispatcher._reconcile_idle_prompt, _TurnEndIdleHold)


def held_scope(runner: Any) -> frozenset[str]:
    """The sessions the hold names; read only while one is held."""
    hold = runner.wake_dispatcher._reconcile_idle_prompt
    assert isinstance(hold, _TurnEndIdleHold)
    return hold._held


async def _call(runner: object, op: Callable[..., Awaitable[Any]], **params: Any) -> Any:
    with owner_scope(runner):
        return await op(**params)


def _warnings(caplog: pytest.LogCaptureFixture) -> list[str]:
    return [record.getMessage() for record in caplog.records if record.levelno >= logging.WARNING]


def _hook_manager() -> SimpleNamespace:
    handlers = SimpleNamespace(
        _session_manager=SimpleNamespace(db=object()),
        _agent_run_manager=object(),
        _terminal_runtime_registry=object(),
        terminal_manager=object(),
    )
    return SimpleNamespace(event_handlers=handlers)


async def test_session_op_passes_outcome_fields_and_horizon() -> None:
    runner = SimpleNamespace(wake_dispatcher=_dispatcher())
    reconcile = AsyncMock(return_value=())

    with patch.object(WakeDispatcher, "reconcile_restart_active_sessions", new=reconcile):
        await _call(
            runner,
            recovery.restart_session_reconciliation,
            restart_horizon_ms=_HORIZON_MS,
            excluded_session_ids=("s1", "s2"),
            recovery_safe=True,
        )

    reconcile.assert_awaited_once_with(
        restart_horizon_ms=_HORIZON_MS,
        excluded_session_ids=frozenset({"s1", "s2"}),
        recovery_safe=True,
    )
    assert reconcile.await_args is not None
    kwargs = reconcile.await_args.kwargs
    assert type(kwargs["restart_horizon_ms"]) is int
    assert type(kwargs["excluded_session_ids"]) is frozenset


async def test_session_op_returns_the_idled_ids() -> None:
    runner = SimpleNamespace(wake_dispatcher=_dispatcher())
    reconcile = AsyncMock(return_value=("idled-1", "idled-2"))

    with patch.object(WakeDispatcher, "reconcile_restart_active_sessions", new=reconcile):
        idled = await _call(
            runner,
            recovery.restart_session_reconciliation,
            restart_horizon_ms=_HORIZON_MS,
            excluded_session_ids=(),
            recovery_safe=True,
        )

    assert idled == ["idled-1", "idled-2"]


async def test_session_op_with_recovery_safe_false_idles_nothing() -> None:
    store = _SessionStore()
    runner = SimpleNamespace(wake_dispatcher=_dispatcher(store))
    original = WakeDispatcher.reconcile_restart_active_sessions
    calls: list[dict[str, Any]] = []

    async def spy(self: WakeDispatcher, **kwargs: Any) -> tuple[str, ...]:
        calls.append(kwargs)
        return await original(self, **kwargs)

    with patch.object(WakeDispatcher, "reconcile_restart_active_sessions", new=spy):
        idled = await _call(
            runner,
            recovery.restart_session_reconciliation,
            restart_horizon_ms=_HORIZON_MS,
            excluded_session_ids=("s1",),
            recovery_safe=False,
        )

    assert calls == [
        {
            "restart_horizon_ms": _HORIZON_MS,
            "excluded_session_ids": frozenset({"s1"}),
            "recovery_safe": False,
        }
    ]
    assert idled == []
    assert store.listed == []


async def test_handoff_op_resumes_a_staged_dispatch_with_bound_handlers() -> None:
    hook_manager = _hook_manager()
    handlers = hook_manager.event_handlers
    runner = SimpleNamespace(http_server=SimpleNamespace(_hook_manager=hook_manager))
    calls: list[tuple[str, tuple[object, ...], dict[str, object]]] = []

    def dead(*args: object, **kwargs: object) -> None:
        calls.append(("dead", args, kwargs))

    def compact(*args: object, **kwargs: object) -> None:
        calls.append(("compact", args, kwargs))

    with (
        patch(f"{_SUBSYSTEMS}.resume_dead_handoff_dispatches", new=dead),
        patch(f"{_SUBSYSTEMS}.resume_unconfirmed_compact_expiries", new=compact),
        patch(f"{_SUBSYSTEMS}.require_machine_id", return_value=_MACHINE_ID),
    ):
        loop = asyncio.get_running_loop()
        await _call(
            runner, recovery.dead_handoff_resume, barrier_complete=True, held_session_ids=()
        )

    assert calls == [
        (
            "dead",
            (_MACHINE_ID,),
            {
                "session_manager": handlers._session_manager,
                "agent_run_manager": handlers._agent_run_manager,
                "event_loop": loop,
                "terminal_manager": handlers.terminal_manager,
                "terminal_runtime_registry": handlers._terminal_runtime_registry,
            },
        ),
        ("compact", (_MACHINE_ID, handlers._session_manager.db), {"event_loop": loop}),
    ]


async def test_handoff_op_without_a_hook_manager_returns_silently(
    caplog: pytest.LogCaptureFixture,
) -> None:
    runner = SimpleNamespace(http_server=SimpleNamespace())
    dead = MagicMock()
    compact = MagicMock()

    with (
        caplog.at_level(logging.DEBUG),
        patch(f"{_SUBSYSTEMS}.resume_dead_handoff_dispatches", new=dead),
        patch(f"{_SUBSYSTEMS}.resume_unconfirmed_compact_expiries", new=compact),
    ):
        returned = await _call(
            runner, recovery.dead_handoff_resume, barrier_complete=True, held_session_ids=()
        )

    assert returned is None
    dead.assert_not_called()
    compact.assert_not_called()
    assert _warnings(caplog) == []


async def test_wake_op_binds_the_owner_loop_then_opens() -> None:
    dispatcher = _dispatcher()
    coordinator = _coordinator(dispatcher)
    runner = SimpleNamespace(wake_dispatcher=dispatcher, wake_replay_coordinator=coordinator)

    await _call(runner, recovery.wake_replay_open, held_session_ids=())

    assert coordinator._owner_loop is asyncio.get_running_loop()
    assert coordinator._ready is True


async def test_wake_op_without_a_coordinator_is_a_no_op() -> None:
    runner = SimpleNamespace(wake_dispatcher=_dispatcher())

    returned = await _call(runner, recovery.wake_replay_open, held_session_ids=())

    assert returned is None
    assert held_now(runner) is False


async def test_wake_op_without_a_coordinator_still_sets_the_hold() -> None:
    runner = SimpleNamespace(wake_dispatcher=_dispatcher())

    returned = await _call(runner, recovery.wake_replay_open, held_session_ids=(_CHILD,))

    assert returned is None
    assert held_now(runner) is True
    assert held_scope(runner) == frozenset({_CHILD})


def _recording_open(
    runner: Any, seen: list[tuple[bool, frozenset[str]]]
) -> Callable[[WakeReplayCoordinator], Awaitable[None]]:
    async def opened(_self: WakeReplayCoordinator) -> None:
        held = held_now(runner)
        seen.append((held, held_scope(runner) if held else frozenset()))

    return opened


async def test_wake_op_with_no_queued_child_opens_with_no_hold(
    caplog: pytest.LogCaptureFixture,
) -> None:
    dispatcher = _dispatcher()
    runner = SimpleNamespace(
        wake_dispatcher=dispatcher, wake_replay_coordinator=_coordinator(dispatcher)
    )
    seen: list[tuple[bool, frozenset[str]]] = []

    with (
        caplog.at_level(logging.DEBUG),
        patch.object(WakeReplayCoordinator, "open", new=_recording_open(runner, seen)),
    ):
        await _call(runner, recovery.wake_replay_open, held_session_ids=())

    assert seen == [(False, frozenset())]
    assert _warnings(caplog) == []


async def test_wake_op_after_a_complete_barrier_with_a_queued_run_holds_only_its_session(
    caplog: pytest.LogCaptureFixture,
) -> None:
    dispatcher = _dispatcher()
    runner = SimpleNamespace(
        wake_dispatcher=dispatcher, wake_replay_coordinator=_coordinator(dispatcher)
    )
    seen: list[tuple[bool, frozenset[str]]] = []

    with (
        caplog.at_level(logging.DEBUG),
        patch.object(WakeReplayCoordinator, "open", new=_recording_open(runner, seen)),
    ):
        await _call(runner, recovery.wake_replay_open, held_session_ids=(_CHILD,))

    assert seen == [(True, frozenset({_CHILD}))]
    assert _warnings(caplog) == []


async def _handoff_records(
    *, barrier_complete: bool, held_session_ids: tuple[str, ...]
) -> tuple[list[bool], bool]:
    """Run the handoff op on a fresh runner; the hold state its body saw, and after."""
    runner = SimpleNamespace(wake_dispatcher=_dispatcher())
    seen: list[bool] = []

    async def resume(owner: Any) -> None:
        seen.append(held_now(owner))

    with patch(f"{_SUBSYSTEMS}._resume_dead_handoff_dispatches", new=resume):
        await _call(
            runner,
            recovery.dead_handoff_resume,
            barrier_complete=barrier_complete,
            held_session_ids=held_session_ids,
        )
    return seen, held_now(runner)


async def test_handoff_op_after_an_incomplete_barrier_skips_the_delivery_and_sets_no_hold(
    caplog: pytest.LogCaptureFixture,
) -> None:
    with caplog.at_level(logging.INFO, logger=recovery.__name__):
        skipped, held_after_skip = await _handoff_records(
            barrier_complete=False, held_session_ids=()
        )
    infos = [
        record.getMessage()
        for record in caplog.records
        if record.name == recovery.__name__ and record.levelno == logging.INFO
    ]

    assert skipped == []
    assert held_after_skip is False
    assert infos == [_HANDOFF_SKIPPED]

    unheld, _ = await _handoff_records(barrier_complete=True, held_session_ids=())
    assert unheld == [False]

    held, _ = await _handoff_records(barrier_complete=True, held_session_ids=(_CHILD,))
    assert held == [True]


# The construction, agent, sandbox, completion, monitor, pipeline and fenced-run ops,
# invoked through the facade with the real op table.

_CREDENTIAL = "recovery-ops-credential"
_GENERATION = 12
_RECONCILE = "gobby.runner_lifecycle_reconcile"
_AGENTS = "gobby.runner_lifecycle_agents"
_DREAM_RECONCILE = "gobby.memory.dream.cron.reconcile_interrupted_dream_runs"
_REGISTER = "gobby.feedback.cron.register_feedback_review_cron"
_CRON_LOGGER = "gobby.runner_init.cron"
_PROJECT_ID = "r3-probe-project"
_QUEUED_RUN = "r3-probe-queued-run"
_RUNNING_RUN = "r3-probe-running-run"
_MONITOR = "Agent lifecycle monitor"
_PIPELINES = "Pipeline recovery"
_BARRIER_SKIP = "skipped: the hook replay barrier is incomplete"
_UNFENCED = {"reconciliation_pending": False, "reconciliation_blocked_reason": None}


def _create_for(runner: object) -> Callable[[], Coroutine[Any, Any, object]]:
    async def create() -> object:
        for phase in InitPhase:
            async with phase_scope(phase, runner):
                pass
        return runner

    return create


async def _send(facade: WorkerFacade, command: str, body: object) -> dict[str, Any]:
    request = {
        "protocol_version": 1,
        "generation": _GENERATION,
        "operation_id": f"{_GENERATION}:{command}",
        "command": command,
        "body": body,
    }
    envelope = json.dumps(request, separators=(",", ":")).encode("utf-8")
    reply: dict[str, Any] = json.loads(await facade.handle(envelope))
    return reply


async def _invoke(runner: object, op: str, params: Mapping[str, object]) -> dict[str, Any]:
    """Invoke one op on a fresh ready facade whose owner is ``runner``."""
    facade = WorkerFacade(credential=_CREDENTIAL, create=_create_for(runner))
    handshake = await _send(facade, "handshake", {"credential": _CREDENTIAL})
    assert "result" in handshake, handshake
    for phase in InitPhase:
        initialized = await _send(facade, "initialize", {"phase": phase.value})
        assert initialized.get("result", {}).get("status") == "ready", initialized
    return await _send(facade, "invoke", {"op": op, "params": dict(params)})


def _answer(reply: Mapping[str, Any]) -> Any:
    """The op's result; the assertion shows the whole reply when the call was refused."""
    assert "result" in reply, reply
    return reply["result"]


class _FeedbackStore:
    def __init__(self, events: list[str], *, count: int, error: Exception | None) -> None:
        self._events = events
        self._count = count
        self._error = error

    def mark_running_interrupted(self) -> int:
        self._events.append("mark")
        if self._error is not None:
            raise self._error
        return self._count


class _Registration:
    """A feedback cron registration that records its keyword arguments."""

    def __init__(self, events: list[str]) -> None:
        self._events = events
        self.calls: list[dict[str, object]] = []

    def __call__(self, **kwargs: object) -> list[str]:
        self._events.append("register")
        self.calls.append(kwargs)
        return ["r3-probe-job"]


def _feedback_runner(
    events: list[str], *, count: int = 0, error: Exception | None = None, executor: object | None
) -> SimpleNamespace:
    service = SimpleNamespace(
        store=_FeedbackStore(events, count=count, error=error), config=object()
    )
    return SimpleNamespace(
        feedback_review_service=service,
        feedback_cron_executor=executor,
        cron_storage=object(),
        project_id=_PROJECT_ID,
        degraded_services=set(),
    )


async def test_dream_reconcile_op_interrupts_orphaned_runs() -> None:
    manager = object()
    runner = SimpleNamespace(memory_manager=manager, degraded_services=set())
    received: list[object] = []

    def interrupted(memory_manager: object) -> list[str]:
        received.append(memory_manager)
        return ["r3-probe-dream-1"]

    with patch(_DREAM_RECONCILE, new=interrupted):
        reply = await _invoke(runner, "recovery.memory_dream_reconcile", {})

    assert _answer(reply) == ["r3-probe-dream-1"]
    assert received == [manager]
    assert runner.degraded_services == set()


async def test_dream_reconcile_op_swallows_and_marks_degraded() -> None:
    runner = SimpleNamespace(memory_manager=object(), degraded_services=set())

    with patch(_DREAM_RECONCILE, side_effect=RuntimeError("dream store unavailable")):
        reply = await _invoke(runner, "recovery.memory_dream_reconcile", {})

    assert _answer(reply) == []
    assert "memory_dream_reconciliation" in runner.degraded_services


def test_dream_and_feedback_ops_are_plain_functions() -> None:
    for name in ("recovery.memory_dream_reconcile", "recovery.feedback_orphan_mark"):
        op = OPS.get(name)
        assert op is not None, f"{name} is not registered"
        assert inspect.iscoroutinefunction(resolve(op)) is False


async def test_feedback_op_marks_then_registers_the_feedback_cron() -> None:
    events: list[str] = []
    executor = object()
    runner = _feedback_runner(events, count=2, executor=executor)
    service = runner.feedback_review_service
    registration = _Registration(events)

    with patch(_REGISTER, new=registration):
        reply = await _invoke(runner, "recovery.feedback_orphan_mark", {})

    assert _answer(reply) == 2
    assert events == ["mark", "register"]
    assert len(registration.calls) == 1
    registered = registration.calls[0]
    assert registered["service"] is service
    assert registered["cron_executor"] is executor
    assert registered["config"] is service.config
    assert registered["cron_storage"] is runner.cron_storage
    assert registered["project_id"] == _PROJECT_ID


async def test_feedback_op_skips_the_registration_when_the_mark_fails(
    caplog: pytest.LogCaptureFixture,
) -> None:
    events: list[str] = []
    runner = _feedback_runner(events, error=RuntimeError("mark failed"), executor=object())
    registration = _Registration(events)

    with caplog.at_level(logging.DEBUG, logger=_CRON_LOGGER), patch(_REGISTER, new=registration):
        reply = await _invoke(runner, "recovery.feedback_orphan_mark", {})

    errors = [
        record
        for record in caplog.records
        if record.name == _CRON_LOGGER and record.levelno == logging.ERROR
    ]
    assert _answer(reply) == 0
    assert registration.calls == []
    assert "feedback_review_cron" in runner.degraded_services
    assert len(errors) == 1
    assert errors[0].exc_info is not None


async def test_feedback_op_without_a_kept_executor_does_nothing() -> None:
    events: list[str] = []
    runner = _feedback_runner(events, count=2, executor=None)
    registration = _Registration(events)

    with patch(_REGISTER, new=registration):
        reply = await _invoke(runner, "recovery.feedback_orphan_mark", {})

    assert _answer(reply) == 0
    assert events == []
    assert registration.calls == []


async def test_feedback_op_and_construction_share_one_helper() -> None:
    from gobby.runner_init import cron

    events: list[str] = []
    executor = object()
    runner = _feedback_runner(events, executor=executor)
    service = runner.feedback_review_service
    registration = _Registration(events)
    helper = MagicMock(return_value=0)

    with (
        patch(_REGISTER, new=registration),
        patch.object(cron, "recover_feedback_cron", new=helper, create=True),
    ):
        reply = await _invoke(runner, "recovery.feedback_orphan_mark", {})

    assert _answer(reply) == 0
    helper.assert_called_once_with(
        runner,
        service=service,
        cron_executor=executor,
        config=service.config,
        register=registration,
    )
    assert events == []


async def test_dream_op_and_construction_share_one_helper() -> None:
    from gobby.runner_init import orchestration

    manager = object()
    runner = SimpleNamespace(memory_manager=manager, degraded_services=set())
    helper = MagicMock(return_value=["r3-probe-dream-1"])

    with (
        patch(_DREAM_RECONCILE, side_effect=AssertionError("the helper owns this call")),
        patch.object(
            orchestration, "reconcile_orphaned_memory_dream_runs", new=helper, create=True
        ),
    ):
        reply = await _invoke(runner, "recovery.memory_dream_reconcile", {})

    assert _answer(reply) == ["r3-probe-dream-1"]
    helper.assert_called_once_with(runner, manager)


async def test_worktree_op_creates_the_named_task_and_returns() -> None:
    runner = SimpleNamespace()
    recovered: list[object] = []

    async def recover(owner: object) -> None:
        recovered.append(owner)

    with patch(f"{_SUBSYSTEMS}._recover_deleting_worktrees_after_start", new=recover):
        reply = await _invoke(runner, "recovery.worktree_delete_recovery", {})
        task = getattr(runner, "_worktree_recovery_task", None)
        assert isinstance(task, asyncio.Task), reply
        assert task.get_name() == "worktree-delete-recovery"
        await task

    assert _answer(reply) is None
    assert recovered == [runner]


async def test_agent_run_op_without_a_runner_returns_zero() -> None:
    runner = SimpleNamespace(agent_runner=None)
    reconcile = AsyncMock(return_value=3)

    with patch(f"{_RECONCILE}._reconcile_agent_runs_after_restart", new=reconcile):
        reply = await _invoke(
            runner,
            "recovery.agent_run_reconciliation",
            {"run_ids": None, "excluded_run_ids": []},
        )

    assert _answer(reply) == 0
    reconcile.assert_not_awaited()


async def test_agent_run_op_with_run_ids_clears_resolved_fences() -> None:
    merges: list[tuple[str, dict[str, object]]] = []
    storage = SimpleNamespace(
        merge_resume_metadata=lambda run_id, values: merges.append((run_id, values))
    )
    runner = SimpleNamespace(agent_runner=SimpleNamespace(run_storage=storage))
    calls: list[dict[str, Any]] = []

    async def reconcile(owner: object, **kwargs: Any) -> int:
        calls.append(kwargs)
        kwargs["resolved_run_ids"].add("r1")
        return 1

    with patch(f"{_RECONCILE}._reconcile_agent_runs_after_restart", new=reconcile):
        reply = await _invoke(
            runner,
            "recovery.agent_run_reconciliation",
            {"run_ids": ["r1", "r2"], "excluded_run_ids": []},
        )

    assert _answer(reply) == 1
    assert len(calls) == 1
    assert calls[0]["include_fenced"] is True
    assert calls[0]["run_ids"] == frozenset({"r1", "r2"})
    assert calls[0].get("excluded_run_ids", frozenset()) == frozenset()
    assert merges == [("r1", _UNFENCED)]


class _Registry:
    """A completion registry that remembers what it registered."""

    def __init__(self) -> None:
        self.registered: set[str] = set()

    def is_registered(self, run_id: str) -> bool:
        return run_id in self.registered

    def register(self, run_id: str, **_kwargs: object) -> bool:
        self.registered.add(run_id)
        return True


def _exited_world(*, provisional: bool = False) -> tuple[Any, SimpleNamespace, SimpleNamespace]:
    """A queued run and a running run of this machine, each with an exited terminal row."""
    queued = SimpleNamespace(
        id=_QUEUED_RUN,
        status="queued",
        terminal_id="r3-probe-queued-pane",
        task_id="r3-probe-task-1",
        is_interactive=False,
        child_session_id="r3-probe-queued-child",
        continuation_prompt=None,
        resume_metadata_json=(
            {"daemon_stop_resume_phase": "prepared", "resumed_from_run_id": "r3-probe-original"}
            if provisional
            else {}
        ),
    )
    running = SimpleNamespace(
        id=_RUNNING_RUN,
        status="running",
        terminal_id="r3-probe-running-pane",
        task_id="r3-probe-task-2",
        is_interactive=False,
        child_session_id="r3-probe-running-child",
        continuation_prompt=None,
        resume_metadata_json={},
    )
    runs = {queued.id: queued, running.id: running}
    owners = {queued.terminal_id: queued.id, running.terminal_id: running.id}
    storage = SimpleNamespace(
        db=object(),
        list_active_for_machine=lambda *args, **kwargs: list(runs.values()),
        list_provisional_daemon_resumes=lambda **kwargs: [queued] if provisional else [],
        get=runs.get,
        merge_resume_metadata=MagicMock(),
    )
    runner = restart_replay.TestAgentRestartReconciliation()._runner(storage)
    runner.terminal_manager = SimpleNamespace(
        get=lambda terminal_id: SimpleNamespace(
            id=terminal_id, backend="native", state="exited", agent_run_id=owners[terminal_id]
        )
    )
    runner.completion_registry = _Registry()
    return runner, queued, running


def _terminalized(runner: Any) -> list[object]:
    return [
        awaited.args[0]
        for awaited in runner.agent_lifecycle_monitor.terminalize_cancelled_run.await_args_list
    ]


def _resumed(resume: AsyncMock) -> list[object]:
    return [awaited.args[0].id for awaited in resume.await_args_list]


async def test_agent_run_op_with_an_empty_list_reconciles_nothing() -> None:
    runner, _queued, _running = _exited_world()
    runner.managed_credential_manager = MagicMock()
    resume = AsyncMock(return_value=SimpleNamespace(success=True, error=None))
    reconcile = AsyncMock(return_value=0)

    with (
        patch(f"{_RECONCILE}._reconcile_agent_runs_after_restart", new=reconcile),
        patch("gobby.agents.run_completion.bound_task_is_closed", return_value=False),
        patch("gobby.agents.resume_executor.resume_agent_run", new=resume),
    ):
        reply = await _invoke(
            runner, "recovery.agent_run_reconciliation", {"run_ids": [], "excluded_run_ids": []}
        )

    assert _answer(reply) == 0
    assert _terminalized(runner) == []
    resume.assert_not_awaited()
    runner.agent_runner.run_storage.merge_resume_metadata.assert_not_called()
    assert runner.completion_registry.registered == set()
    runner.managed_credential_manager.rotate_due.assert_not_called()
    runner.managed_credential_manager.reconcile.assert_not_called()
    reconcile.assert_not_awaited()


async def test_python_agent_run_step_terminalizes_an_unclassified_run_with_an_exited_terminal(
    temp_db: HubDatabase, sample_project: dict[str, Any]
) -> None:
    task = LocalTaskManager(temp_db).create_task(
        sample_project["id"],
        "r3 probe task with an exited terminal",
        category="code",
        validation_criteria="The run's task stays open through restart.",
        implementation_domain="backend",
    )
    parent = SessionManager(temp_db).register(
        external_id=f"r3-probe-parent-{uuid4()}",
        machine_id=require_machine_id(),
        source="test",
        project_id=sample_project["id"],
    )
    run_storage = LocalAgentRunManager(temp_db)
    created = run_storage.create(
        parent_session_id=parent.id, provider="codex", prompt="work", task_id=task.id
    )
    started = run_storage.start(created.id)
    assert started is not None
    pending = make_pending_terminal(started, db=temp_db)
    assert TerminalManager(temp_db).transition_for_test(pending.id, "pending", "exited")

    def failing_get(run_id: str) -> object:
        raise RuntimeError(f"run lookup failed for {run_id}")

    lookup_failing = SimpleNamespace(
        get=failing_get, merge_resume_metadata=run_storage.merge_resume_metadata
    )
    outcome = await classify_hook_replay_barrier(
        cast(
            "GobbyRunner", SimpleNamespace(agent_runner=SimpleNamespace(run_storage=lookup_failing))
        ),
        HookInboxBarrierResult(1, True, (started.id,), ()),
    )
    stored = run_storage.get(started.id)
    assert outcome.session_recovery_safe is False
    assert stored is not None
    assert "reconciliation_pending" not in (stored.resume_metadata_json or {})

    runner = restart_replay.TestAgentRestartReconciliation()._runner(run_storage, db=temp_db)
    runner.terminal_manager = TerminalManager(temp_db)
    resume = AsyncMock(return_value=SimpleNamespace(success=True, error=None))
    with patch("gobby.agents.resume_executor.resume_agent_run", new=resume):
        await runner_lifecycle_reconcile._reconcile_agent_runs_after_restart(runner)

    runner.agent_lifecycle_monitor.terminalize_cancelled_run.assert_awaited_once_with(
        started.id, terminal_reason="daemon_stop"
    )
    assert _resumed(resume) == [started.id]


async def test_agent_run_op_passes_the_queued_exclusion() -> None:
    runner = SimpleNamespace(
        agent_runner=SimpleNamespace(run_storage=SimpleNamespace(merge_resume_metadata=MagicMock()))
    )
    reconcile = AsyncMock(return_value=0)

    with patch(f"{_RECONCILE}._reconcile_agent_runs_after_restart", new=reconcile):
        startup = await _invoke(
            runner,
            "recovery.agent_run_reconciliation",
            {"run_ids": None, "excluded_run_ids": ["r2", "r1"]},
        )
        fenced = await _invoke(
            runner,
            "recovery.agent_run_reconciliation",
            {"run_ids": ["r1"], "excluded_run_ids": []},
        )

    assert _answer(startup) == 0
    assert _answer(fenced) == 0
    assert reconcile.await_count == 2
    startup_call, fenced_call = reconcile.await_args_list
    assert startup_call.args == (runner,)
    assert startup_call.kwargs == {"excluded_run_ids": frozenset({"r1", "r2"})}
    assert fenced_call.args == (runner,)
    assert fenced_call.kwargs["run_ids"] == frozenset({"r1"})
    assert fenced_call.kwargs.get("excluded_run_ids", frozenset()) == frozenset()


async def test_an_excluded_run_is_left_out_of_the_restart_pass() -> None:
    runner, queued, _running = _exited_world()
    before = dict(vars(queued))
    resume = AsyncMock(return_value=SimpleNamespace(success=True, error=None))

    with (
        patch("gobby.agents.run_completion.bound_task_is_closed", return_value=False),
        patch("gobby.agents.resume_executor.resume_agent_run", new=resume),
    ):
        await runner_lifecycle_reconcile._reconcile_agent_runs_after_restart(
            runner, excluded_run_ids=frozenset({_QUEUED_RUN})
        )

    assert _terminalized(runner) == [_RUNNING_RUN]
    assert _resumed(resume) == [_RUNNING_RUN]
    assert vars(queued) == before
    merged = runner.agent_runner.run_storage.merge_resume_metadata.call_args_list
    assert [written for written in merged if written.args[0] == _QUEUED_RUN] == []


async def test_an_excluded_run_skips_the_provisional_resume_and_the_completion_rehydrate() -> None:
    runner, _queued, _running = _exited_world(provisional=True)
    resolve_row = AsyncMock(return_value=False)
    resume = AsyncMock(return_value=SimpleNamespace(success=True, error=None))

    with (
        patch(f"{_RECONCILE}._resolve_provisional_daemon_resume_row", new=resolve_row),
        patch("gobby.agents.run_completion.bound_task_is_closed", return_value=False),
        patch("gobby.agents.resume_executor.resume_agent_run", new=resume),
    ):
        await runner_lifecycle_reconcile._reconcile_agent_runs_after_restart(
            runner, excluded_run_ids=frozenset({_QUEUED_RUN})
        )

    assert [awaited.args[1].id for awaited in resolve_row.await_args_list] == []
    assert runner.completion_registry.is_registered(_QUEUED_RUN) is False
    assert runner.completion_registry.is_registered(_RUNNING_RUN) is True


class _Credentials:
    """A managed credential manager that records its startup calls in order."""

    def __init__(self) -> None:
        self.calls: list[str] = []

    def rotate_due(self) -> list[object]:
        self.calls.append("rotate_due")
        return []

    def reconcile(self) -> int:
        self.calls.append("reconcile")
        return 0


async def test_the_credential_half_runs_with_an_exclusion() -> None:
    runner, _queued, _running = _exited_world()
    credentials = _Credentials()
    runner.managed_credential_manager = credentials
    resume = AsyncMock(return_value=SimpleNamespace(success=True, error=None))

    with (
        patch("gobby.agents.run_completion.bound_task_is_closed", return_value=False),
        patch("gobby.agents.resume_executor.resume_agent_run", new=resume),
    ):
        await runner_lifecycle_reconcile._reconcile_agent_runs_after_restart(
            runner, excluded_run_ids=frozenset({_QUEUED_RUN})
        )

    assert credentials.calls == ["rotate_due", "reconcile"]
    assert _RUNNING_RUN in _terminalized(runner)


async def test_python_agent_run_step_terminalizes_a_queued_run_with_an_exited_terminal() -> None:
    runner, queued, _running = _exited_world()
    outcome = await classify_hook_replay_barrier(
        runner, HookInboxBarrierResult(1, True, (_QUEUED_RUN,), ())
    )

    assert outcome.settled is False
    assert outcome.session_recovery_safe is True
    assert queued.child_session_id in outcome.excluded_session_ids
    runner.agent_runner.run_storage.merge_resume_metadata.assert_not_called()

    resume = AsyncMock(return_value=SimpleNamespace(success=True, error=None))
    with (
        patch("gobby.agents.run_completion.bound_task_is_closed", return_value=False),
        patch("gobby.agents.resume_executor.resume_agent_run", new=resume),
    ):
        await runner_lifecycle_reconcile._reconcile_agent_runs_after_restart(runner)

    terminalize = runner.agent_lifecycle_monitor.terminalize_cancelled_run
    assert call(_QUEUED_RUN, terminal_reason="daemon_stop") in terminalize.await_args_list
    assert _QUEUED_RUN in _resumed(resume)


async def test_fenced_run_ids_op_lists_this_machines_fenced_runs() -> None:
    listed: list[dict[str, object]] = []

    def list_reconciliation_pending(**kwargs: object) -> list[SimpleNamespace]:
        listed.append(kwargs)
        return [SimpleNamespace(id="r3-probe-fenced-1"), SimpleNamespace(id="r3-probe-fenced-2")]

    storage = SimpleNamespace(list_reconciliation_pending=list_reconciliation_pending)
    runner = SimpleNamespace(agent_runner=SimpleNamespace(run_storage=storage))

    reply = await _invoke(runner, "recovery.fenced_run_ids", {})

    assert _answer(reply) == ["r3-probe-fenced-1", "r3-probe-fenced-2"]
    assert listed == [{"machine_id": require_machine_id(), "limit": _RUN_REPLAY_PAGE_SIZE}]


def _fenced_world() -> tuple[Any, dict[str, list[dict[str, object]]]]:
    """Two fenced runs: one on a live native terminal, one on an orphaned one."""
    live = SimpleNamespace(
        id="r3-probe-live-run",
        terminal_id="r3-probe-live-pane",
        pid=111,
        task_id=None,
        child_session_id="r3-probe-live-child",
        continuation_prompt=None,
        resume_metadata_json={"reconciliation_pending": True},
    )
    orphaned = SimpleNamespace(
        id="r3-probe-orphaned-run",
        terminal_id="r3-probe-orphaned-pane",
        pid=222,
        task_id=None,
        child_session_id="r3-probe-orphaned-child",
        continuation_prompt=None,
        resume_metadata_json={"reconciliation_pending": True},
    )
    merges: dict[str, list[dict[str, object]]] = {}
    storage = SimpleNamespace(
        list_reconciliation_pending=lambda **kwargs: [live, orphaned],
        list_active_for_machine=lambda *args, **kwargs: [live, orphaned],
        merge_resume_metadata=lambda run_id, values: merges.setdefault(run_id, []).append(values),
    )
    runner = restart_replay.TestAgentRestartReconciliation()._runner(storage)
    runner.terminal_manager = SimpleNamespace(
        get=lambda terminal_id: SimpleNamespace(
            id=terminal_id,
            backend="native",
            state="live" if terminal_id == live.terminal_id else "orphaned",
            agent_run_id=None,
        )
    )
    runner.http_bound_at_ms = _HORIZON_MS
    return runner, merges


async def test_fenced_reclassification_through_ops_equals_the_monitor_pass() -> None:
    monitor_runner, monitor_merges = _fenced_world()
    monitor_count = await runner_lifecycle_reconcile._reclassify_reconciliation_pending_runs(
        monitor_runner
    )
    runner, merges = _fenced_world()

    fenced = _answer(await _invoke(runner, "recovery.fenced_run_ids", {}))
    drained = _answer(
        await _invoke(
            runner, "recovery.hook_inbox_drain", {"restart_horizon_ms": runner.http_bound_at_ms}
        )
    )
    fields = {key: value for key, value in drained.items() if key != "_type"}
    classified = _answer(await _invoke(runner, "recovery.hook_barrier_classification", fields))
    assert classified["settled"] is True
    count = _answer(
        await _invoke(
            runner,
            "recovery.agent_run_reconciliation",
            {"run_ids": fenced, "excluded_run_ids": []},
        )
    )

    assert count == monitor_count
    assert merges == monitor_merges
    assert merges["r3-probe-live-run"][-1] == _UNFENCED


async def test_sandbox_op_swallows_as_the_chain_does() -> None:
    runner = SimpleNamespace(agent_runner=SimpleNamespace())
    reap = AsyncMock(side_effect=RuntimeError("process table unreadable"))

    with patch(f"{_AGENTS}._reap_orphaned_srt_runners_on_startup", new=reap):
        reply = await _invoke(runner, "recovery.sandbox_reaping", {})

    assert _answer(reply) == 0
    reap.assert_awaited_once_with(runner)


async def test_completion_op_swallows_as_the_chain_does() -> None:
    runner = SimpleNamespace(wake_dispatcher=_dispatcher())
    recover = AsyncMock(side_effect=RuntimeError("subscriber store unavailable"))

    with patch(f"{_AGENTS}._recover_agent_completion_subscribers_on_startup", new=recover):
        reply = await _invoke(
            runner, "recovery.completion_subscriber_recovery", {"held_session_ids": []}
        )

    assert _answer(reply) == 0
    recover.assert_awaited_once_with(runner)


async def test_completion_op_holds_only_the_queued_children() -> None:
    seen: list[tuple[bool, frozenset[str]]] = []

    async def recover(owner: Any) -> int:
        held = held_now(owner)
        seen.append((held, held_scope(owner) if held else frozenset()))
        return 0

    unheld = SimpleNamespace(wake_dispatcher=_dispatcher())
    held = SimpleNamespace(wake_dispatcher=_dispatcher())
    with patch(f"{_AGENTS}._recover_agent_completion_subscribers_on_startup", new=recover):
        unheld_reply = await _invoke(
            unheld, "recovery.completion_subscriber_recovery", {"held_session_ids": []}
        )
        held_reply = await _invoke(
            held, "recovery.completion_subscriber_recovery", {"held_session_ids": [_CHILD]}
        )

    assert seen == [(False, frozenset()), (True, frozenset({_CHILD}))]
    assert _answer(unheld_reply) == 0
    assert _answer(held_reply) == 0


async def _pipeline_records(
    *, barrier_complete: bool, held_session_ids: list[str]
) -> tuple[list[tuple[bool, bool]], bool, dict[str, Any]]:
    """Run the pipeline op on a fresh runner; what its pass saw, the hold after, the reply."""
    runner = SimpleNamespace(wake_dispatcher=_dispatcher(), workflow_loader=object())
    seen: list[tuple[bool, bool]] = []

    async def held_in_a_task(owner: Any) -> bool:
        return held_now(owner)

    async def recover(owner: Any, _tracker: object) -> None:
        here = held_now(owner)
        seen.append((here, await asyncio.create_task(held_in_a_task(owner))))

    with patch(f"{_SUBSYSTEMS}._recover_pipelines", new=recover):
        reply = await _invoke(
            runner,
            "recovery.pipeline_recovery",
            {"barrier_complete": barrier_complete, "held_session_ids": held_session_ids},
        )
    return seen, held_now(runner), reply


async def test_pipeline_op_after_an_incomplete_barrier_skips_the_pass_and_sets_no_hold() -> None:
    skipped, held_after_skip, skip_reply = await _pipeline_records(
        barrier_complete=False, held_session_ids=[]
    )

    assert skipped == []
    assert held_after_skip is False
    assert _answer(skip_reply) == {"completed": [], "errors": [[_PIPELINES, _BARRIER_SKIP]]}

    unheld, _, _ = await _pipeline_records(barrier_complete=True, held_session_ids=[])
    assert unheld == [(False, False)]

    held, _, _ = await _pipeline_records(barrier_complete=True, held_session_ids=[_CHILD])
    assert held == [(True, True)]


async def test_completion_redelivery_reaches_the_wake_inside_a_scoped_hold(
    temp_db: HubDatabase, sample_project: dict[str, Any]
) -> None:
    sessions = SessionManager(temp_db)
    parent = sessions.register(
        external_id=f"r3-probe-parent-{uuid4()}",
        machine_id=require_machine_id(),
        source="test",
        project_id=sample_project["id"],
    )
    recipient = sessions.register(
        external_id=f"r3-probe-recipient-{uuid4()}",
        machine_id=require_machine_id(),
        source="test",
        project_id=sample_project["id"],
    )
    run_storage = LocalAgentRunManager(temp_db)
    created = run_storage.create(parent_session_id=parent.id, provider="codex", prompt="work")
    assert run_storage.complete(created.id) is not None
    subscribers = CompletionSubscriberManager(temp_db)

    async def redeliver(held_session_ids: list[str]) -> list[tuple[bool, frozenset[str]]]:
        subscribers.add_completion_subscriber(created.id, recipient.id)
        runner = SimpleNamespace(
            database=temp_db, wake_dispatcher=_dispatcher(), completion_registry=None
        )
        seen: list[tuple[bool, frozenset[str]]] = []

        async def wake(_session_id: str, _message: str, _payload: object) -> dict[str, bool]:
            held = held_now(runner)
            seen.append((held, held_scope(runner) if held else frozenset()))
            return {"ism_persisted": True}

        with patch.object(runner.wake_dispatcher, "wake", new=wake):
            reply = await _invoke(
                runner,
                "recovery.completion_subscriber_recovery",
                {"held_session_ids": held_session_ids},
            )
        assert "result" in reply, reply
        return seen

    held = await redeliver([recipient.id])
    assert held == [(True, frozenset({recipient.id}))]
    assert subscribers.get_completion_subscribers(created.id) == []

    unheld = await redeliver([])
    assert unheld == [(False, frozenset())]
    assert subscribers.get_completion_subscribers(created.id) == []


async def test_pipeline_subscriber_wake_reaches_the_callback_inside_the_hold() -> None:
    started_at = datetime.now(UTC)
    runner = SimpleNamespace(wake_dispatcher=_dispatcher(), started_at=started_at)
    assert _hold_turn_end_idle(runner, frozenset({_CHILD})) is True
    seen: list[bool] = []

    async def callback(_session_id: str, _message: str, _result: object) -> dict[str, bool]:
        seen.append(held_now(runner))
        return {"ism_persisted": True}

    execution = SimpleNamespace(
        id="r3-probe-execution",
        created_at=started_at - timedelta(hours=1),
        pipeline_name="r3-probe-pipeline",
    )
    manager = SimpleNamespace(
        list_executions=lambda **kwargs: [execution] if kwargs["offset"] == 0 else [],
        get_completion_subscribers=lambda _execution_id: ["r3-probe-subscriber"],
        remove_completion_subscribers=MagicMock(),
    )

    notified = await runner_lifecycle_subsystems._wake_interrupted_pipeline_subscribers(
        cast("GobbyRunner", runner), manager, CompletionEventRegistry(wake_callback=callback)
    )

    assert notified == 1
    assert seen == [True]
    manager.remove_completion_subscribers.assert_called_once_with("r3-probe-execution")


class _StartupMonitor(AgentLifecycleMonitor):
    """A real monitor whose startup steps record each call, and raise when told to."""

    def __init__(
        self,
        *,
        cleanup_error: Exception | None = None,
        termination_error: Exception | None = None,
    ) -> None:
        super().__init__(
            agent_run_manager=MagicMock(),
            db=MagicMock(),
            detection_registry=MagicMock(),
            terminal_services=MagicMock(),
        )
        self.calls: list[str] = []
        self._cleanup_error = cleanup_error
        self._termination_error = termination_error

    async def cleanup_stale_pending_runs(self) -> int:
        self.calls.append("cleanup")
        if self._cleanup_error is not None:
            raise self._cleanup_error
        return 0

    async def reconcile_pending_terminations(self) -> int:
        self.calls.append("terminations")
        if self._termination_error is not None:
            raise self._termination_error
        return 0

    async def start(self) -> None:
        self.calls.append("start")


async def test_monitor_op_runs_the_startup_half_without_a_loop_task() -> None:
    monitor = _StartupMonitor()
    runner = SimpleNamespace(agent_lifecycle_monitor=monitor)

    reply = await _invoke(runner, "recovery.agent_lifecycle_monitor", {"barrier_complete": True})

    assert "result" in reply, reply
    assert monitor.calls == ["cleanup", "terminations"]
    assert monitor._running is False
    assert monitor._task is None
    assert "agent-lifecycle-monitor" not in {task.get_name() for task in asyncio.all_tasks()}


async def test_monitor_op_with_an_incomplete_barrier_runs_neither_half() -> None:
    monitor = _StartupMonitor()
    runner = SimpleNamespace(agent_lifecycle_monitor=monitor)

    reply = await _invoke(runner, "recovery.agent_lifecycle_monitor", {"barrier_complete": False})

    assert _answer(reply) == {"completed": [], "errors": [[_MONITOR, _BARRIER_SKIP]]}
    assert monitor.calls == []


async def test_monitor_op_with_an_incomplete_barrier_records_the_skip_without_a_monitor() -> None:
    runner = SimpleNamespace(agent_lifecycle_monitor=None)

    reply = await _invoke(runner, "recovery.agent_lifecycle_monitor", {"barrier_complete": False})

    assert _answer(reply) == {"completed": [], "errors": [[_MONITOR, _BARRIER_SKIP]]}


def _sweepable_pending_run(
    temp_db: HubDatabase, sample_project: dict[str, Any]
) -> tuple[LocalAgentRunManager, str]:
    """A pending run of this machine, two hours old, with no terminal, fence or phase."""
    parent = SessionManager(temp_db).register(
        external_id=f"r3-probe-parent-{uuid4()}",
        machine_id=require_machine_id(),
        source="test",
        project_id=sample_project["id"],
    )
    run_storage = LocalAgentRunManager(temp_db)
    created = run_storage.create(
        parent_session_id=parent.id, provider="codex", prompt="work", agent_name="r3-probe-agent"
    )
    temp_db.execute(
        """
        UPDATE agent_runs
        SET created_at = NOW() - INTERVAL '2 hours', updated_at = NOW() - INTERVAL '2 hours'
        WHERE id = %s
        """,
        (created.id,),
    )
    return run_storage, created.id


def _hub_monitor(temp_db: HubDatabase, run_storage: LocalAgentRunManager) -> AgentLifecycleMonitor:
    return AgentLifecycleMonitor(
        agent_run_manager=run_storage,
        db=temp_db,
        detection_registry=BundledDetectionRegistry(),
    )


async def test_monitor_op_with_an_incomplete_barrier_leaves_a_sweepable_pending_run_pending(
    temp_db: HubDatabase, sample_project: dict[str, Any]
) -> None:
    run_storage, run_id = _sweepable_pending_run(temp_db, sample_project)
    runner = SimpleNamespace(agent_lifecycle_monitor=_hub_monitor(temp_db, run_storage))

    skipped = await _invoke(runner, "recovery.agent_lifecycle_monitor", {"barrier_complete": False})
    kept = run_storage.get(run_id)

    assert "result" in skipped, skipped
    assert kept is not None
    assert kept.status == "pending"

    swept = await _invoke(runner, "recovery.agent_lifecycle_monitor", {"barrier_complete": True})
    cleaned = run_storage.get(run_id)

    assert "result" in swept, swept
    assert cleaned is not None
    assert cleaned.status == "error"
    assert cleaned.error == "Pending run never started"


async def test_python_monitor_terminalizes_an_unclassified_run_after_a_lookup_error(
    temp_db: HubDatabase, sample_project: dict[str, Any]
) -> None:
    run_storage, run_id = _sweepable_pending_run(temp_db, sample_project)

    def failing_get(lookup_id: str) -> object:
        raise RuntimeError(f"run lookup failed for {lookup_id}")

    lookup_failing = SimpleNamespace(
        get=failing_get, merge_resume_metadata=run_storage.merge_resume_metadata
    )
    outcome = await classify_hook_replay_barrier(
        cast(
            "GobbyRunner", SimpleNamespace(agent_runner=SimpleNamespace(run_storage=lookup_failing))
        ),
        HookInboxBarrierResult(1, True, (run_id,), ()),
    )
    unfenced = run_storage.get(run_id)

    assert outcome.session_recovery_safe is False
    assert unfenced is not None
    assert "reconciliation_pending" not in (unfenced.resume_metadata_json or {})

    await _hub_monitor(temp_db, run_storage).cleanup_stale_pending_runs()
    cleaned = run_storage.get(run_id)

    assert cleaned is not None
    assert cleaned.status == "error"


async def test_monitor_op_records_a_cleanup_failure_and_continues() -> None:
    monitor = _StartupMonitor(cleanup_error=RuntimeError("boom"))
    runner = SimpleNamespace(agent_lifecycle_monitor=monitor)

    reply = await _invoke(runner, "recovery.agent_lifecycle_monitor", {"barrier_complete": True})

    assert _answer(reply)["errors"] == [[_MONITOR, "cleanup failed: boom"]]
    assert monitor.calls == ["cleanup", "terminations"]


async def test_monitor_op_swallows_a_termination_reconcile_failure_as_start_does() -> None:
    monitor = _StartupMonitor(termination_error=RuntimeError("termination store unavailable"))
    runner = SimpleNamespace(agent_lifecycle_monitor=monitor)

    reply = await _invoke(runner, "recovery.agent_lifecycle_monitor", {"barrier_complete": True})

    assert _answer(reply) == {"completed": [_MONITOR], "errors": []}
    assert monitor.calls == ["cleanup", "terminations"]


async def test_pipeline_op_returns_its_tracker_records() -> None:
    runner = SimpleNamespace(wake_dispatcher=_dispatcher(), workflow_loader=None)

    reply = await _invoke(
        runner, "recovery.pipeline_recovery", {"barrier_complete": True, "held_session_ids": []}
    )

    assert _answer(reply) == {
        "completed": [],
        "errors": [[_PIPELINES, "skipped: workflow loader unavailable"]],
    }
