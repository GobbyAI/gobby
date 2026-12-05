"""A daemon notice's batch wake prepares its native recipients together, then sends once.

On Dec 4, 2026 two daemon notices to 48 recipients were cut at their 5 s bound before any wake
was typed: `dispatch_live_wakes` prepared every recipient in turn and sent only after the last.
Ordinary batch wakes keep that serial preparation, which the agents messaging corpus records.
"""

from __future__ import annotations

import asyncio
from collections.abc import Awaitable, Callable
from contextvars import ContextVar
from dataclasses import dataclass, replace
from types import SimpleNamespace
from typing import Any, cast
from unittest.mock import AsyncMock, MagicMock, patch

import pytest

from gobby.agents.idle_detector import ComposerRead
from gobby.events import wake_batch
from gobby.events.live_wake import TerminalActivity
from gobby.events.wake import NativeWakeTarget, WakeDispatcher
from gobby.sessions import daemon_notices
from tests.terminals.fakes import MemoryTerminalStore, make_memory_terminal

pytestmark = pytest.mark.unit

READY_ID = "9264a39c-68db-5eed-917c-6f7babb8e6b1"
SLOW_ID = "2a1b0639-bb96-56bf-9dfa-e28194dbab4b"
NATIVE_TERMINAL_CONTEXT = {"parent_pid": 4242, "term_program": "gterm"}

Probe = Callable[[Any, Any], Awaitable[TerminalActivity]]

# The test's own record of which batch a step belongs to, independent of the product marker.
_IN_TEST_NOTICE: ContextVar[bool] = ContextVar("in_test_notice", default=False)


@dataclass
class _Session:
    id: str
    terminal_context: object
    agent_depth: int = 0
    status: str = "paused"
    source: str = "claude"


async def _inline(func: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
    # Keep every step on the event loop, so the order below depends on no thread.
    return func(*args, **kwargs)


async def _deliver(targets: list[NativeWakeTarget]) -> list[dict[str, Any]]:
    return [
        {"session_id": target.session_id, "delivered": True, "method": "terminal"}
        for target in targets
    ]


def _dispatcher(session_ids: list[str], probe: Probe) -> tuple[WakeDispatcher, AsyncMock]:
    sessions = {
        sid: _Session(id=sid, terminal_context=NATIVE_TERMINAL_CONTEXT) for sid in session_ids
    }
    session_manager = MagicMock()
    session_manager.get.side_effect = sessions.get
    store = MemoryTerminalStore()
    for sid in session_ids:
        row = replace(make_memory_terminal(backend="native"), session_id=sid)
        store.rows[row.id] = row
    sender = AsyncMock(side_effect=_deliver)
    dispatcher = WakeDispatcher(
        session_manager=session_manager,
        ism_manager=MagicMock(),
        terminal_sender=AsyncMock(),
        native_batch_sender=sender,
        terminal_manager=store,
        activity_probe=probe,
        run_db=_inline,
    )
    return dispatcher, sender


def _sent_session_ids(sender: AsyncMock) -> list[str]:
    return [target.session_id for call in sender.await_args_list for target in call.args[0]]


class _HeldBatch:
    """A two-recipient batch whose first recipient's composer probe waits for release."""

    def __init__(self) -> None:
        self.entered = asyncio.Event()
        self.release = asyncio.Event()
        self.gated: list[str] = []
        self.dispatcher, self.sender = _dispatcher([SLOW_ID, READY_ID], self._probe)

    async def _probe(self, session: Any, _terminal: Any) -> TerminalActivity:
        if session.id == SLOW_ID:
            self.entered.set()
            await self.release.wait()
        return TerminalActivity(ComposerRead("empty"))

    async def gate(self, session_id: str, *_args: Any) -> None:
        self.gated.append(session_id)

    def start(self) -> asyncio.Task[list[dict[str, Any]]]:
        return asyncio.create_task(self.dispatcher.dispatch_live_wakes([SLOW_ID, READY_ID]))

    def start_notice(self) -> asyncio.Task[list[dict[str, Any]]]:
        return asyncio.create_task(self._as_notice())

    async def _as_notice(self) -> list[dict[str, Any]]:
        # As send_daemon_notice does: the marker stays set across the whole dispatch.
        _IN_TEST_NOTICE.set(True)
        with wake_batch.notice_dispatch():
            return await self.dispatcher.dispatch_live_wakes([SLOW_ID, READY_ID])

    async def prepared_while_held(self) -> list[str]:
        await self.entered.wait()
        for _ in range(50):
            await asyncio.sleep(0)
        return list(self.gated)


def _assert_one_ordered_send(held: _HeldBatch, results: list[dict[str, Any]]) -> None:
    held.sender.assert_awaited_once()
    assert _sent_session_ids(held.sender) == [SLOW_ID, READY_ID]
    assert [result["session_id"] for result in results] == [SLOW_ID, READY_ID]
    assert all(result["delivered"] is True for result in results)


@pytest.mark.asyncio
async def test_a_notice_prepares_recipients_while_one_is_held_and_sends_once_in_order() -> None:
    held = _HeldBatch()
    with patch("gobby.events.wake_batch.target_gate", held.gate):
        batch = held.start_notice()
        try:
            prepared = await held.prepared_while_held()
            sent_while_held = held.sender.await_count
        finally:
            held.release.set()
            results = await batch

    # The held recipient is first in input order, so a serial preparation never reaches the other.
    assert prepared == [READY_ID]
    assert sent_while_held == 0
    _assert_one_ordered_send(held, results)


@pytest.mark.asyncio
async def test_an_ordinary_batch_prepares_its_recipients_in_turn() -> None:
    held = _HeldBatch()
    with patch("gobby.events.wake_batch.target_gate", held.gate):
        batch = held.start()
        try:
            prepared = await held.prepared_while_held()
        finally:
            held.release.set()
            results = await batch

    assert prepared == []
    assert held.gated == [SLOW_ID, READY_ID]
    _assert_one_ordered_send(held, results)


@pytest.mark.asyncio
async def test_an_ordinary_batch_during_a_notice_still_prepares_in_turn() -> None:
    notice = _HeldBatch()
    ordinary = _HeldBatch()

    async def gate(session_id: str, *args: Any) -> None:
        await (notice.gate if _IN_TEST_NOTICE.get() else ordinary.gate)(session_id, *args)

    with patch("gobby.events.wake_batch.target_gate", gate):
        notice_task = notice.start_notice()
        try:
            await notice.entered.wait()
            ordinary_task = ordinary.start()
            prepared = await ordinary.prepared_while_held()
        finally:
            notice.release.set()
            ordinary.release.set()
            await notice_task
            results = await ordinary_task

    assert prepared == []
    _assert_one_ordered_send(ordinary, results)


@pytest.mark.asyncio
async def test_send_daemon_notice_dispatches_its_wakes_as_a_notice() -> None:
    seen: list[bool] = []

    class _Mailbox:
        def __init__(self, **_kwargs: Any) -> None:
            pass

        def persist(self, **_kwargs: Any) -> Any:
            return SimpleNamespace(recipient_session_ids=[], error_code=None)

        async def dispatch_wakes(self, _result: Any) -> list[dict[str, Any]]:
            seen.append(wake_batch.in_notice_dispatch())
            return []

    runner = SimpleNamespace(database=MagicMock(), session_manager=MagicMock())
    with patch.object(daemon_notices, "MailboxService", _Mailbox):
        await daemon_notices.send_daemon_notice(cast(Any, runner), daemon_notices.BACK_NOTICE)

    assert seen == [True]
    assert wake_batch.in_notice_dispatch() is False
