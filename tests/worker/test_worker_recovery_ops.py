"""The session reconciliation, dead handoff and wake replay recovery ops.

Each op is called under the worker owner scope with the runner it reads, as the facade
calls it. A runner that can wake carries a real ``WakeDispatcher`` as ``wake_dispatcher``,
so the turn-end idle hold is observed on the instance every wake source uses.
"""

from __future__ import annotations

import asyncio
import logging
from collections.abc import Awaitable, Callable
from types import SimpleNamespace
from typing import Any
from unittest.mock import AsyncMock, MagicMock, patch

import pytest

from gobby.events.live_wake import TerminalActivity
from gobby.events.wake import WakeDispatcher
from gobby.events.wake_recovery import WakeReplayCoordinator
from gobby.worker import recovery
from gobby.worker.gate import owner_scope
from gobby.worker.recovery import _TurnEndIdleHold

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
