"""The worker's turn-end idle hold over a real wake dispatcher.

Each dispatcher is built as ``tests/events/test_wake_stale_active.py`` builds one: real
session and message storage on the isolated test database, an in-memory terminal store,
an ``AsyncMock`` sender, a pass-through ``run_db`` and an activity probe that always reads
an empty composer. Every seeded session is an active row of a source with turn-end
evidence, touched two hours ago, with one unread wake-marked message.
"""

from __future__ import annotations

import asyncio
import logging
from collections.abc import Iterator
from dataclasses import dataclass, field, replace
from datetime import UTC, datetime, timedelta
from types import SimpleNamespace
from typing import Any
from unittest.mock import AsyncMock

import pytest

from gobby.agents.idle_detector import ComposerRead
from gobby.events.live_wake import TerminalActivity
from gobby.events.wake import WakeDispatcher
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.inter_session_messages import InterSessionMessageManager
from gobby.storage.sessions import SessionManager
from gobby.worker import recovery
from gobby.worker.recovery import _hold_turn_end_idle, _TurnEndIdleHold
from tests.terminal_scene import agent_target
from tests.terminals.fakes import MemoryTerminalStore, make_memory_terminal

# The shared send_keys target scene (autouse): an agent CLI in the foreground and a wired
# runtime registry, so an unheld wake reaches the sender.
__all__ = ["agent_target"]

pytestmark = pytest.mark.integration

_EMPTY = TerminalActivity(ComposerRead("empty"))
_HELD_LINE = "Turn-end idle held for session {}: its agent run is unresolved"


async def _run_db(func: Any, *args: Any, **kwargs: Any) -> Any:
    return func(*args, **kwargs)


async def _flush(_session_id: str) -> None:
    return None


@dataclass
class _Rig:
    """One dispatcher over its own terminal store, with every session seeded on it."""

    db: HubDatabase
    session_manager: SessionManager
    project_id: str
    messages: InterSessionMessageManager
    terminals: MemoryTerminalStore
    sender: AsyncMock
    dispatcher: WakeDispatcher
    probed: list[str] = field(default_factory=list)
    touched: dict[str, datetime] = field(default_factory=dict)

    def seed(self, name: str) -> str:
        """An active row touched two hours ago with one unread wake-marked message."""
        session_id = self.session_manager.register(
            external_id=f"held-{name}",
            machine_id=None,
            source="claude",
            project_id=self.project_id,
        ).id
        touched = datetime.now(UTC) - timedelta(hours=2)
        with self.session_manager.db.transaction():
            self.session_manager.db.execute(
                "UPDATE sessions SET status = 'active', updated_at = %s, last_activity = %s "
                "WHERE id = %s",
                (touched, touched, session_id),
            )
        sender_id = self.session_manager.register(
            external_id=f"wake-sender-{name}",
            machine_id=None,
            source="claude",
            project_id=self.project_id,
        ).id
        self.messages.create_message(
            from_session=sender_id,
            to_session=session_id,
            content="pending wake",
            metadata_json='{"wake_requested": true}',
        )
        terminal = replace(make_memory_terminal(backend="native"), session_id=session_id)
        self.terminals.rows[terminal.id] = terminal
        row = self.session_manager.get(session_id)
        assert row is not None
        self.touched[session_id] = row.updated_at
        return session_id

    def status(self, session_id: str) -> str:
        row = self.session_manager.get(session_id)
        assert row is not None
        return row.status

    def updated_at(self, session_id: str) -> datetime:
        row = self.session_manager.get(session_id)
        assert row is not None
        return row.updated_at

    def unread(self, session_id: str) -> int:
        return len(self.messages.get_undelivered_messages(session_id))


def _rig(
    temp_db: HubDatabase, session_manager: SessionManager, sample_project: dict[str, Any]
) -> _Rig:
    messages = InterSessionMessageManager(temp_db)
    terminals = MemoryTerminalStore()
    sender = AsyncMock(return_value=None)
    probed: list[str] = []

    async def probe(session: Any, _terminal: object | None) -> TerminalActivity:
        probed.append(str(session.id))
        return _EMPTY

    dispatcher = WakeDispatcher(
        session_manager=session_manager,
        ism_manager=messages,
        terminal_sender=sender,
        terminal_manager=terminals,
        run_db=_run_db,
        lifecycle_refresh=_flush,
        activity_probe=probe,
    )
    return _Rig(
        db=temp_db,
        session_manager=session_manager,
        project_id=str(sample_project["id"]),
        messages=messages,
        terminals=terminals,
        sender=sender,
        dispatcher=dispatcher,
        probed=probed,
    )


async def _cancel_followups(dispatcher: WakeDispatcher) -> None:
    """Cancel the follow-up tasks a withheld or delivered wake schedules."""
    for task in list(dispatcher._composer_retries.values()):
        task.cancel()
    for task in list(dispatcher._deferred_refreshes.values()):
        task.cancel()
    await asyncio.sleep(0)


@pytest.fixture
def rig(
    temp_db: HubDatabase, session_manager: SessionManager, sample_project: dict[str, Any]
) -> Iterator[_Rig]:
    yield _rig(temp_db, session_manager, sample_project)


def _messages(caplog: pytest.LogCaptureFixture, level: int) -> list[str]:
    return [
        record.getMessage()
        for record in caplog.records
        if record.name == recovery.__name__ and record.levelno == level
    ]


def _warnings(caplog: pytest.LogCaptureFixture) -> list[str]:
    return [
        record.getMessage()
        for record in caplog.records
        if record.name == recovery.__name__ and record.levelno >= logging.WARNING
    ]


async def test_a_dispatcher_idles_without_the_hold(rig: _Rig) -> None:
    session_id = rig.seed("control")
    try:
        assert await rig.dispatcher._reconcile_idle_prompt(session_id) == "idle"
        assert rig.status(session_id) == "idle"
    finally:
        await _cancel_followups(rig.dispatcher)


async def test_the_hold_returns_held_and_writes_nothing(
    rig: _Rig, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.INFO, logger=recovery.__name__)
    session_id = rig.seed("held")
    runner = SimpleNamespace(wake_dispatcher=rig.dispatcher)
    try:
        assert _hold_turn_end_idle(runner, frozenset({session_id})) is True
        assert await rig.dispatcher._reconcile_idle_prompt(session_id) == "held"
        assert rig.status(session_id) == "active"
        assert rig.updated_at(session_id) == rig.touched[session_id]
        assert rig.probed == []
        assert _messages(caplog, logging.INFO) == [_HELD_LINE.format(session_id)]
    finally:
        await _cancel_followups(rig.dispatcher)


async def test_a_replay_dispatch_through_the_real_dispatcher_is_held(
    rig: _Rig,
    temp_db: HubDatabase,
    session_manager: SessionManager,
    sample_project: dict[str, Any],
) -> None:
    session_id = rig.seed("dispatch")
    control = _rig(temp_db, session_manager, sample_project)
    control_id = control.seed("dispatch-control")
    runner = SimpleNamespace(wake_dispatcher=rig.dispatcher)
    try:
        assert _hold_turn_end_idle(runner, frozenset({session_id})) is True
        held = await rig.dispatcher.dispatch_live_wake(session_id)
        assert held.get("skipped") == "session_active", held
        rig.sender.assert_not_awaited()
        assert rig.status(session_id) == "active"
        assert rig.unread(session_id) == 1

        unheld = await control.dispatcher.dispatch_live_wake(control_id)
        assert unheld.get("skipped") != "session_active", unheld
        assert control.status(control_id) == "idle"
        control.sender.assert_awaited()
    finally:
        await _cancel_followups(rig.dispatcher)
        await _cancel_followups(control.dispatcher)


async def test_a_replay_scheduled_from_another_thread_is_held(rig: _Rig) -> None:
    session_id = rig.seed("thread")
    runner = SimpleNamespace(wake_dispatcher=rig.dispatcher)
    loop = asyncio.get_running_loop()

    def from_another_thread() -> str:
        future = asyncio.run_coroutine_threadsafe(
            rig.dispatcher._reconcile_idle_prompt(session_id), loop
        )
        return future.result(timeout=5)

    try:
        assert _hold_turn_end_idle(runner, frozenset({session_id})) is True
        assert await asyncio.to_thread(from_another_thread) == "held"
        assert rig.status(session_id) == "active"
    finally:
        await _cancel_followups(rig.dispatcher)


async def test_the_hold_is_idempotent_and_lasts_for_the_dispatchers_life(
    rig: _Rig, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.INFO, logger=recovery.__name__)
    session_id = rig.seed("lasting")
    runner = SimpleNamespace(wake_dispatcher=rig.dispatcher)
    try:
        assert _hold_turn_end_idle(runner, frozenset({session_id})) is True
        first = rig.dispatcher._reconcile_idle_prompt
        assert _hold_turn_end_idle(runner, frozenset({session_id})) is True
        assert rig.dispatcher._reconcile_idle_prompt is first
        assert _warnings(caplog) == []

        await asyncio.sleep(0)
        dispatched = await rig.dispatcher.dispatch_live_wake(session_id)
        assert dispatched.get("skipped") == "session_active", dispatched
        assert await rig.dispatcher._reconcile_idle_prompt(session_id) == "held"
        assert rig.status(session_id) == "active"
    finally:
        await _cancel_followups(rig.dispatcher)


async def test_a_scoped_hold_holds_only_its_sessions(
    rig: _Rig, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.INFO, logger=recovery.__name__)
    held_id = rig.seed("scoped")
    other_id = rig.seed("scoped-other")
    runner = SimpleNamespace(wake_dispatcher=rig.dispatcher)
    try:
        assert _hold_turn_end_idle(runner, frozenset({held_id})) is True
        assert await rig.dispatcher._reconcile_idle_prompt(held_id) == "held"
        assert _messages(caplog, logging.INFO) == [_HELD_LINE.format(held_id)]
        assert rig.status(held_id) == "active"

        assert await rig.dispatcher._reconcile_idle_prompt(other_id) == "idle"
        assert rig.status(other_id) == "idle"
        assert _warnings(caplog) == []
    finally:
        await _cancel_followups(rig.dispatcher)


async def test_a_scoped_hold_widens_and_holds_no_other_session(rig: _Rig) -> None:
    first_id = rig.seed("widen-first")
    second_id = rig.seed("widen-second")
    third_id = rig.seed("widen-third")
    runner = SimpleNamespace(wake_dispatcher=rig.dispatcher)
    try:
        assert _hold_turn_end_idle(runner, frozenset({first_id})) is True
        hold = rig.dispatcher._reconcile_idle_prompt
        assert _hold_turn_end_idle(runner, frozenset({second_id})) is True
        assert rig.dispatcher._reconcile_idle_prompt is hold

        assert await rig.dispatcher._reconcile_idle_prompt(first_id) == "held"
        assert await rig.dispatcher._reconcile_idle_prompt(second_id) == "held"
        assert await rig.dispatcher._reconcile_idle_prompt(third_id) == "idle"
        assert rig.status(third_id) == "idle"
    finally:
        await _cancel_followups(rig.dispatcher)


async def test_an_empty_hold_holds_nothing(rig: _Rig) -> None:
    session_id = rig.seed("empty")
    runner = SimpleNamespace(wake_dispatcher=rig.dispatcher)
    try:
        assert _hold_turn_end_idle(runner, frozenset()) is False
        current = rig.dispatcher._reconcile_idle_prompt
        assert not isinstance(current, _TurnEndIdleHold)
        assert getattr(current, "__self__", None) is rig.dispatcher
        assert await rig.dispatcher._reconcile_idle_prompt(session_id) == "idle"
    finally:
        await _cancel_followups(rig.dispatcher)


def test_the_hold_without_a_dispatcher_is_a_no_op(caplog: pytest.LogCaptureFixture) -> None:
    caplog.set_level(logging.INFO, logger=recovery.__name__)

    assert _hold_turn_end_idle(SimpleNamespace(), frozenset({"no-dispatcher"})) is False
    assert _warnings(caplog) == []
