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
from datetime import UTC, datetime
from types import SimpleNamespace
from typing import Any, Literal, cast
from unittest.mock import AsyncMock, MagicMock, call, patch

import pytest

from gobby.agents.idle_detector import ComposerRead
from gobby.config.terminal_host import DEFAULT_WAKE_DISPATCH_TIMEOUT_MS, TerminalHostConfig
from gobby.events import wake_batch
from gobby.events.live_wake import RETRYABLE_WAKE_SKIPS, TerminalActivity
from gobby.events.wake import NativeWakeTarget, WakeDispatcher
from gobby.sessions import daemon_notices
from gobby.terminals.composer_lock import composer_action_lock
from tests.terminals.fakes import MemoryTerminalStore, make_memory_terminal

pytestmark = pytest.mark.unit

READY_ID = "9264a39c-68db-5eed-917c-6f7babb8e6b1"
SLOW_ID = "2a1b0639-bb96-56bf-9dfa-e28194dbab4b"
NATIVE_TERMINAL_CONTEXT = {"parent_pid": 4242, "term_program": "gterm"}
SHORT_DISPATCH = TerminalHostConfig(wake_dispatch_timeout_ms=800)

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
    project_id: str | None = None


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
    store = MemoryTerminalStore()
    for sid in session_ids:
        row = replace(make_memory_terminal(backend="native"), session_id=sid)
        store.rows[row.id] = row
    return _dispatcher_with_store(sessions, store, probe)


def _dispatcher_with_store(
    sessions: dict[str, _Session], store: MemoryTerminalStore, probe: Probe
) -> tuple[WakeDispatcher, AsyncMock]:
    session_manager = MagicMock()
    session_manager.get.side_effect = sessions.get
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


class _ComposerLocks:
    def __init__(self) -> None:
        self.locks: dict[str, asyncio.Lock] = {}

    def logical_action_lock(self, terminal_id: str) -> asyncio.Lock:
        return self.locks.setdefault(terminal_id, asyncio.Lock())


class _ObservedLock(asyncio.Lock):
    def __init__(self) -> None:
        super().__init__()
        self.waiting = asyncio.Event()

    async def acquire(self) -> Literal[True]:
        if self.locked():
            self.waiting.set()
        await super().acquire()
        return True


def _track_deliveries(dispatcher: WakeDispatcher, monkeypatch: pytest.MonkeyPatch) -> None:
    sent: set[str] = set()

    async def should_send(session_id: str) -> bool:
        return session_id not in sent

    async def record(session_id: str, _submitted_at: object) -> None:
        sent.add(session_id)

    monkeypatch.setattr(dispatcher, "_should_send_live_wake", should_send)
    monkeypatch.setattr(dispatcher, "_record_live_wake", record)


async def _empty_composer(_session: Any, _terminal: Any) -> TerminalActivity:
    return TerminalActivity(ComposerRead("empty"))


@pytest.mark.asyncio
async def test_fallback_can_use_the_same_terminal_after_native_batch(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    terminal = make_memory_terminal()
    context = {**NATIVE_TERMINAL_CONTEXT, "gobby_terminal_id": terminal.id}
    sessions = {
        READY_ID: _Session(READY_ID, context, project_id=terminal.project_id),
        SLOW_ID: _Session(SLOW_ID, context, agent_depth=1, project_id=terminal.project_id),
    }
    store = MemoryTerminalStore(terminal)
    assert [store.resolve_live_for_session(session) for session in sessions.values()] == [
        terminal,
        terminal,
    ]
    locks = _ComposerLocks()
    probed: list[str] = []

    async def probe(session: _Session, row: Any) -> TerminalActivity:
        assert row.id == terminal.id
        assert locks.logical_action_lock(terminal.id).locked()
        probed.append(session.id)
        return await _empty_composer(session, row)

    dispatcher, sender = _dispatcher_with_store(sessions, store, probe)
    wake_batch.bind_wake_dispatch_timeout(dispatcher, SHORT_DISPATCH.wake_dispatch_timeout_ms)
    fallback_entered = asyncio.Event()
    release_fallback = asyncio.Event()

    async def write_fallback(*_args: Any, **_kwargs: Any) -> None:
        fallback_entered.set()
        await release_fallback.wait()

    fallback = AsyncMock(side_effect=write_fallback)
    gate = AsyncMock(return_value=None)
    recipient_lock = _ObservedLock()
    dispatcher._live_wake_locks[SLOW_ID] = recipient_lock
    _track_deliveries(dispatcher, monkeypatch)
    monkeypatch.setattr("gobby.terminals.composer_lock._coordinator", locks)
    monkeypatch.setattr("gobby.events.wake_batch.target_gate", gate)
    monkeypatch.setattr("gobby.events.wake.target_gate", gate)
    monkeypatch.setattr(dispatcher, "_terminal_sender", fallback)

    batch = asyncio.create_task(dispatcher.dispatch_live_wakes([READY_ID, SLOW_ID]))
    competing = None
    try:
        await asyncio.wait_for(fallback_entered.wait(), 2)
        assert recipient_lock.locked()
        competing = asyncio.create_task(dispatcher.dispatch_live_wake(SLOW_ID))
        await asyncio.wait_for(recipient_lock.waiting.wait(), 2)
        assert not competing.done()
        release_fallback.set()
        results, repeated = await asyncio.wait_for(asyncio.gather(batch, competing), 2)
    finally:
        release_fallback.set()
        if not batch.done():
            batch.cancel()
            await asyncio.gather(batch, return_exceptions=True)
        if competing is not None and not competing.done():
            competing.cancel()
            await asyncio.gather(competing, return_exceptions=True)

    assert [(result["session_id"], result["delivered"]) for result in results] == [
        (READY_ID, True),
        (SLOW_ID, True),
    ]
    assert probed == [READY_ID, SLOW_ID]
    assert [call.args[0] for call in gate.await_args_list] == [READY_ID, SLOW_ID]
    assert _sent_session_ids(sender) == [READY_ID]
    assert repeated["delivered"] is False
    fallback.assert_awaited_once()


@pytest.mark.asyncio
@pytest.mark.parametrize("hold_fallback", [False, True], ids=["ready", "pre-write-stall"])
async def test_independent_fallback_runs_while_native_ack_is_held(
    monkeypatch: pytest.MonkeyPatch,
    hold_fallback: bool,
) -> None:
    native = replace(make_memory_terminal(backend="native"), session_id=READY_ID)
    fallback = replace(make_memory_terminal(backend="native"), session_id=SLOW_ID)
    sessions = {
        READY_ID: _Session(READY_ID, NATIVE_TERMINAL_CONTEXT, project_id=native.project_id),
        SLOW_ID: _Session(
            SLOW_ID, NATIVE_TERMINAL_CONTEXT, agent_depth=1, project_id=fallback.project_id
        ),
    }
    store = MemoryTerminalStore(native)
    store.rows[fallback.id] = fallback
    dispatcher, sender = _dispatcher_with_store(sessions, store, _empty_composer)
    wake_batch.bind_wake_dispatch_timeout(dispatcher, SHORT_DISPATCH.wake_dispatch_timeout_ms)
    release_ack = asyncio.Event()
    locks = _ComposerLocks()
    fallback_sender = AsyncMock()
    retry = MagicMock()

    async def write(targets: list[NativeWakeTarget]) -> list[dict[str, Any]]:
        wake_batch.mark_wake_dispatch([target.session_id for target in targets])
        await release_ack.wait()
        return await _deliver(targets)

    async def gate(_session_id: str, *_args: Any) -> None:
        if hold_fallback:
            await release_ack.wait()

    sender.side_effect = write
    _track_deliveries(dispatcher, monkeypatch)
    monkeypatch.setattr("gobby.terminals.composer_lock._coordinator", locks)
    monkeypatch.setattr("gobby.events.wake_batch.target_gate", AsyncMock(return_value=None))
    fallback_gate = AsyncMock(side_effect=gate)
    monkeypatch.setattr("gobby.events.wake.target_gate", fallback_gate)
    monkeypatch.setattr(dispatcher, "_terminal_sender", fallback_sender)
    monkeypatch.setattr(dispatcher, "_schedule_composer_retry", retry)

    try:
        native_result, fallback_result = await asyncio.wait_for(
            dispatcher.dispatch_live_wakes([READY_ID, SLOW_ID]), 4
        )
        assert native_result["indeterminate"] is True
        assert fallback_result["delivered"] is not hold_fallback
        assert not fallback_result.get("indeterminate")
        assert locks.logical_action_lock(native.id).locked()
    finally:
        release_ack.set()
        async with asyncio.timeout(2), composer_action_lock(native.id):
            pass

    assert _sent_session_ids(sender) == [READY_ID]
    fallback_gate.assert_awaited_once()
    if hold_fallback:
        assert fallback_result["decline_reason"] == "wake_dispatch_deadline"
        fallback_sender.assert_not_awaited()
        retry.assert_called_once_with(SLOW_ID)
    else:
        fallback_sender.assert_awaited_once()
        retry.assert_not_called()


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


@pytest.mark.asyncio
async def test_stuck_probe_is_withheld_and_releases_other_recipient(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    held = _HeldBatch()
    wake_batch.bind_wake_dispatch_timeout(held.dispatcher, SHORT_DISPATCH.wake_dispatch_timeout_ms)
    monkeypatch.setattr("gobby.events.wake_batch.target_gate", held.gate)
    monkeypatch.setattr("gobby.events.wake.target_gate", held.gate)
    monkeypatch.setattr(held.dispatcher, "_schedule_composer_retry", MagicMock())
    direct_sender = AsyncMock()
    monkeypatch.setattr(held.dispatcher, "_terminal_sender", direct_sender)
    _track_deliveries(held.dispatcher, monkeypatch)
    batch = held.start()
    try:
        await asyncio.wait_for(held.entered.wait(), 2)
        later, results = await asyncio.wait_for(
            asyncio.gather(held.dispatcher.dispatch_live_wake(READY_ID), asyncio.shield(batch)), 6
        )
    finally:
        held.release.set()
        await asyncio.wait_for(batch, 2)

    slow, ready = results
    assert slow["session_id"] == SLOW_ID
    assert slow["delivered"] is False
    assert slow["skipped"] in RETRYABLE_WAKE_SKIPS
    assert not slow.get("indeterminate")
    assert (later["delivered"], ready["delivered"]) in {(True, False), (False, True)}
    sent = _sent_session_ids(held.sender)
    assert SLOW_ID not in sent
    assert sent.count(READY_ID) + direct_sender.await_count == 1


@pytest.mark.asyncio
async def test_deadline_followup_also_releases_the_session_lock(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    dispatcher, _ = _dispatcher([SLOW_ID], _empty_composer)
    wake_batch.bind_wake_dispatch_timeout(dispatcher, SHORT_DISPATCH.wake_dispatch_timeout_ms)
    lock = asyncio.Lock()
    dispatcher._live_wake_locks[SLOW_ID] = lock
    retry_probe_cancelled = asyncio.Event()
    retry_backoff = asyncio.Event()
    wait_for_probe = asyncio.Event()

    async def stuck_probe(
        _session_id: str, *, require_unread: bool = False, **_kwargs: Any
    ) -> dict[str, Any]:
        try:
            await wait_for_probe.wait()
        finally:
            if require_unread:
                retry_probe_cancelled.set()
        raise AssertionError("the stuck probe should be cancelled")

    async def wait_for_retry(_delay: float) -> None:
        if probe.await_count >= 2:
            await retry_backoff.wait()

    probe = AsyncMock(side_effect=stuck_probe)
    monkeypatch.setattr(dispatcher, "_dispatch_live_wake_unlocked", probe)
    monkeypatch.setattr(dispatcher, "_composer_retry_wait", wait_for_retry)
    outcome = await asyncio.wait_for(wake_batch.dispatch_mailbox_wake(dispatcher, SLOW_ID), 4)
    retry = dispatcher._composer_retries[SLOW_ID]
    try:
        assert outcome["skipped"] == "wake_dispatch_deadline"
        assert outcome["decline_reason"] == "wake_dispatch_deadline"
        await asyncio.wait_for(retry_probe_cancelled.wait(), 4)
        assert not lock.locked()
        assert probe.await_count == 2
        probe.assert_awaited_with(SLOW_ID, require_unread=True)
    finally:
        retry.cancel()
        await asyncio.gather(retry, return_exceptions=True)


@pytest.mark.asyncio
async def test_deferred_refresh_releases_the_session_lock_at_the_dispatch_deadline(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    dispatcher, _ = _dispatcher([SLOW_ID], _empty_composer)
    wake_batch.bind_wake_dispatch_timeout(dispatcher, SHORT_DISPATCH.wake_dispatch_timeout_ms)
    lock = asyncio.Lock()
    dispatcher._live_wake_locks[SLOW_ID] = lock
    cancelled = asyncio.Event()
    wait_for_probe = asyncio.Event()

    async def stuck_probe(_session_id: str, *, require_unread: bool) -> dict[str, Any]:
        assert require_unread
        try:
            await wait_for_probe.wait()
        finally:
            cancelled.set()
        raise AssertionError("the stuck probe should be cancelled")

    probe = AsyncMock(side_effect=stuck_probe)
    refresh = AsyncMock()
    followup = MagicMock()
    monkeypatch.setattr(dispatcher, "_dispatch_live_wake_unlocked", probe)
    monkeypatch.setattr(dispatcher, "_lifecycle_refresh", refresh)
    monkeypatch.setattr(dispatcher, "_reconcile_idle_prompt", AsyncMock(return_value="idle"))
    monkeypatch.setattr(dispatcher, "_schedule_wake_followup", followup)

    await asyncio.wait_for(dispatcher._refresh_and_retry_wake(SLOW_ID), 4)
    await asyncio.wait_for(cancelled.wait(), 2)

    assert not lock.locked()
    refresh.assert_awaited_once_with(SLOW_ID)
    probe.assert_awaited_once_with(SLOW_ID, require_unread=True)
    followup.assert_called_once()
    assert followup.call_args.args[1]["skipped"] == "wake_dispatch_deadline"


@pytest.mark.asyncio
async def test_retry_stops_after_recording_a_started_write_fails(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    dispatcher, _ = _dispatcher([SLOW_ID], _empty_composer)
    wake_batch.bind_wake_dispatch_timeout(dispatcher, SHORT_DISPATCH.wake_dispatch_timeout_ms)
    retry_result: list[dict[str, Any]] = []
    dispatch_retry = wake_batch.dispatch_mailbox_retry

    async def write(*_args: Any, **_kwargs: Any) -> None:
        wake_batch.mark_wake_dispatch([SLOW_ID])

    async def retry(dispatcher: WakeDispatcher, session_id: str) -> dict[str, Any]:
        result = await dispatch_retry(dispatcher, session_id)
        retry_result.append(result)
        return result

    sender = AsyncMock(side_effect=write)
    record = AsyncMock(side_effect=RuntimeError("wake record failed"))
    backoff = AsyncMock(side_effect=[None, AssertionError("a started write cannot retry")])
    monkeypatch.setattr(dispatcher, "_terminal_sender", sender)
    monkeypatch.setattr(dispatcher, "_record_live_wake", record)
    monkeypatch.setattr(dispatcher, "_should_send_live_wake", AsyncMock(return_value=True))
    monkeypatch.setattr(dispatcher, "_composer_retry_wait", backoff)
    monkeypatch.setattr("gobby.events.wake.target_gate", AsyncMock(return_value=None))
    monkeypatch.setattr(wake_batch, "dispatch_mailbox_retry", retry)

    await asyncio.wait_for(dispatcher._retry_withheld_wake(SLOW_ID), 4)

    (outcome,) = retry_result
    assert outcome["session_id"] == SLOW_ID
    assert outcome["delivered"] is False
    assert outcome["method"] == "live_wake"
    assert outcome["indeterminate"] is True
    sender.assert_awaited_once()
    record.assert_awaited_once()
    backoff.assert_awaited_once()


@pytest.mark.asyncio
async def test_native_ack_survives_record_failure_and_retires_old_retry(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    dispatcher, sender = _dispatcher([SLOW_ID, READY_ID], _empty_composer)
    retry_waiting = asyncio.Event()
    retry_sender = AsyncMock()
    submitted_at = datetime(2026, 12, 27, 20, 0, tzinfo=UTC)
    next_submit = submitted_at.replace(second=1)
    slow_ack, ready_ack = (
        {
            "session_id": session_id,
            "delivered": True,
            "method": "terminal",
            "submit_dispatched_at": submitted_at.isoformat(),
        }
        for session_id in (SLOW_ID, READY_ID)
    )
    next_ack = {**slow_ack, "submit_dispatched_at": next_submit.isoformat()}
    sender.side_effect = [[slow_ack, ready_ack], [next_ack]]

    async def record_wake(session_id: str, timestamp: datetime) -> None:
        if session_id == SLOW_ID and timestamp == submitted_at:
            # A new withheld wake can be scheduled after ACK, even before the
            # retired retry's done callback gets a turn on the loop.
            dispatcher._schedule_composer_retry(session_id)
            raise RuntimeError("wake timestamp write failed")

    record = AsyncMock(side_effect=record_wake)

    async def wait_for_retry(_delay: float) -> None:
        retry_waiting.set()
        await asyncio.Future[None]()

    monkeypatch.setattr(dispatcher, "_composer_retry_wait", wait_for_retry)
    monkeypatch.setattr(dispatcher, "_terminal_sender", retry_sender)
    monkeypatch.setattr(dispatcher, "_record_live_wake", record)
    monkeypatch.setattr(dispatcher, "_should_send_live_wake", AsyncMock(return_value=True))
    monkeypatch.setattr(wake_batch, "target_gate", AsyncMock(return_value=None))
    monkeypatch.setattr("gobby.events.wake.target_gate", AsyncMock(return_value=None))

    dispatcher._schedule_composer_retry(SLOW_ID)
    old_retry = dispatcher._composer_retries[SLOW_ID]
    try:
        await asyncio.wait_for(retry_waiting.wait(), 2)
        results = await dispatcher.dispatch_live_wakes([SLOW_ID, READY_ID])

        assert results == [slow_ack, ready_ack]
        assert record.await_args_list == [call(SLOW_ID, submitted_at), call(READY_ID, submitted_at)]
        await asyncio.wait_for(asyncio.gather(old_retry, return_exceptions=True), 2)
        assert old_retry.cancelled()
        replacement = dispatcher._composer_retries[SLOW_ID]
        assert replacement is not old_retry
        assert not replacement.done()
        retry_sender.assert_not_awaited()

        # New work for the same seat can still enter the native batch path.
        assert await dispatcher.dispatch_live_wakes([SLOW_ID]) == [next_ack]
        assert _sent_session_ids(sender) == [SLOW_ID, READY_ID, SLOW_ID]
        assert record.await_args_list == [
            call(SLOW_ID, submitted_at),
            call(READY_ID, submitted_at),
            call(SLOW_ID, next_submit),
        ]
    finally:
        retries = {old_retry}
        pending = dispatcher._composer_retries.get(SLOW_ID)
        if pending is not None:
            retries.add(pending)
        for retry in retries:
            retry.cancel()
        await asyncio.gather(*retries, return_exceptions=True)


@pytest.mark.asyncio
async def test_single_terminal_ack_survives_record_failure(
    monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    dispatcher, _ = _dispatcher([SLOW_ID], _empty_composer)
    submitted_at = datetime(2026, 12, 27, 20, 0, tzinfo=UTC)

    async def send_terminal(*_args: Any, **_kwargs: Any) -> datetime:
        wake_batch.mark_wake_dispatch([SLOW_ID])
        return submitted_at

    sender = AsyncMock(side_effect=send_terminal)
    record = AsyncMock(side_effect=RuntimeError("wake timestamp write failed"))
    monkeypatch.setattr(dispatcher, "_terminal_sender", sender)
    monkeypatch.setattr(dispatcher, "_record_live_wake", record)
    monkeypatch.setattr(dispatcher, "_should_send_live_wake", AsyncMock(return_value=True))
    monkeypatch.setattr("gobby.events.wake.target_gate", AsyncMock(return_value=None))

    result = await wake_batch.dispatch_mailbox_wake(dispatcher, SLOW_ID)

    sender.assert_awaited_once()
    record.assert_awaited_once_with(SLOW_ID, submitted_at)
    assert result["session_id"] == SLOW_ID
    assert result["method"] == "terminal"
    assert result["delivered"] is True
    assert any(
        entry.levelname == "WARNING" and SLOW_ID in entry.message for entry in caplog.records
    )


@pytest.mark.asyncio
@pytest.mark.parametrize("route", ["focus-release", "completion"])
async def test_singleton_followup_routes_release_the_lock_at_deadline(
    monkeypatch: pytest.MonkeyPatch, route: str
) -> None:
    dispatcher, _ = _dispatcher([SLOW_ID], _empty_composer)
    wake_batch.bind_wake_dispatch_timeout(dispatcher, SHORT_DISPATCH.wake_dispatch_timeout_ms)
    lock = asyncio.Lock()
    dispatcher._live_wake_locks[SLOW_ID] = lock
    cancelled = asyncio.Event()
    wait_for_probe = asyncio.Event()

    async def stuck_probe(_session_id: str, **_kwargs: Any) -> dict[str, Any]:
        try:
            await wait_for_probe.wait()
        finally:
            cancelled.set()
        raise AssertionError("the stuck probe should be cancelled")

    probe = AsyncMock(side_effect=stuck_probe)
    followup = MagicMock()
    monkeypatch.setattr(dispatcher, "_dispatch_live_wake_unlocked", probe)
    monkeypatch.setattr(dispatcher, "_schedule_wake_followup", followup)

    if route == "focus-release":
        dispatcher._focus_holds["terminal"] = {SLOW_ID}
        dispatcher.release_focus_hold("terminal")
        (task,) = dispatcher._focus_releases
        await asyncio.wait_for(task, 4)
        awaited = probe.await_args
        assert awaited is not None
        assert awaited.kwargs["require_unread"] is True
    else:
        persist = AsyncMock(return_value=True)
        monkeypatch.setattr("gobby.events.wake.persist_completion_notification", persist)
        result = await asyncio.wait_for(
            dispatcher.wake(
                SLOW_ID, "completed", {}, bypass_debounce=True, prompt="Review completion"
            ),
            4,
        )
        assert result["ism_persisted"] is True
        assert result["decline_reason"] == "wake_dispatch_deadline"
        awaited = probe.await_args
        assert awaited is not None
        assert awaited.kwargs["bypass_debounce"] is True
        assert awaited.kwargs["prompt"] == "Review completion"
        persist.assert_awaited_once()

    await asyncio.wait_for(cancelled.wait(), 2)
    assert not lock.locked()
    probe.assert_awaited_once()
    followup.assert_called_once()
    assert followup.call_args.args[1]["skipped"] == "wake_dispatch_deadline"


@pytest.mark.asyncio
@pytest.mark.parametrize("cancel", [False, True], ids=["deadline", "caller-cancelled"])
async def test_inflight_write_keeps_composer_locked_until_settlement(
    monkeypatch: pytest.MonkeyPatch, cancel: bool
) -> None:
    dispatcher, sender = _dispatcher([READY_ID], _empty_composer)
    wake_batch.bind_wake_dispatch_timeout(dispatcher, SHORT_DISPATCH.wake_dispatch_timeout_ms)
    competitor_waiting = asyncio.Event()
    competitor_entered = asyncio.Event()
    release = asyncio.Event()
    terminal_ids: asyncio.Queue[str] = asyncio.Queue()

    async def write(targets: list[NativeWakeTarget]) -> list[dict[str, Any]]:
        wake_batch.mark_wake_dispatch([target.session_id for target in targets])
        terminal_ids.put_nowait(targets[0].terminal_id)
        await release.wait()
        return await _deliver(targets)

    async def competing_writer(terminal_id: str) -> None:
        competitor_waiting.set()
        async with composer_action_lock(terminal_id):
            competitor_entered.set()

    sender.side_effect = write
    monkeypatch.setattr("gobby.terminals.composer_lock._coordinator", _ComposerLocks())
    monkeypatch.setattr("gobby.events.wake_batch.target_gate", AsyncMock(return_value=None))
    batch = asyncio.create_task(dispatcher.dispatch_live_wakes([READY_ID]))
    terminal_id = await asyncio.wait_for(terminal_ids.get(), 2)
    competitor = asyncio.create_task(competing_writer(terminal_id))
    try:
        await asyncio.wait_for(competitor_waiting.wait(), 2)
        if cancel:
            batch.cancel()
            with pytest.raises(asyncio.CancelledError):
                await asyncio.wait_for(batch, 2)
        else:
            (outcome,) = await asyncio.wait_for(batch, 6)
            assert outcome["delivered"] is False
            assert outcome["indeterminate"] is True
        for _ in range(5):
            await asyncio.sleep(0)
        assert not competitor_entered.is_set()
    finally:
        release.set()
        await asyncio.wait_for(competitor, 2)

    sender.assert_awaited_once()


@pytest.mark.parametrize("invalid", [0, -1, 4_501, float("nan"), float("inf"), True, "800"])
def test_invalid_dispatch_timeout_uses_default(invalid: object) -> None:
    dispatcher, _ = _dispatcher([READY_ID], _empty_composer)
    wake_batch.bind_wake_dispatch_timeout(dispatcher, invalid)
    default_seconds = DEFAULT_WAKE_DISPATCH_TIMEOUT_MS / 1_000
    assert wake_batch.wake_dispatch_timeout_seconds(dispatcher) == default_seconds


@pytest.mark.asyncio
async def test_duplicate_recipient_reuses_the_first_result(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    dispatcher, sender = _dispatcher([READY_ID], _empty_composer)
    _track_deliveries(dispatcher, monkeypatch)
    gate = AsyncMock(return_value=None)
    monkeypatch.setattr("gobby.events.wake_batch.target_gate", gate)

    first, duplicate = await dispatcher.dispatch_live_wakes([READY_ID, READY_ID])

    assert first["delivered"] is True
    assert duplicate == first
    assert _sent_session_ids(sender) == [READY_ID]
    gate.assert_awaited_once()


@pytest.mark.asyncio
async def test_overlapping_batches_in_reverse_order_wake_each_recipient_once(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    dispatcher, sender = _dispatcher([READY_ID, SLOW_ID], _empty_composer)
    entered = asyncio.Event()
    release = asyncio.Event()

    async def write(targets: list[NativeWakeTarget]) -> list[dict[str, Any]]:
        entered.set()
        await release.wait()
        return await _deliver(targets)

    sender.side_effect = write
    recipient_lock = _ObservedLock()
    dispatcher._live_wake_locks[SLOW_ID] = recipient_lock
    monkeypatch.setattr("gobby.terminals.composer_lock._coordinator", _ComposerLocks())
    monkeypatch.setattr("gobby.events.wake_batch.target_gate", AsyncMock(return_value=None))
    _track_deliveries(dispatcher, monkeypatch)
    first = asyncio.create_task(dispatcher.dispatch_live_wakes([READY_ID, SLOW_ID]))
    await asyncio.wait_for(entered.wait(), 2)
    second = asyncio.create_task(dispatcher.dispatch_live_wakes([SLOW_ID, READY_ID]))
    try:
        await asyncio.wait_for(recipient_lock.waiting.wait(), 2)
        assert not second.done()
    finally:
        release.set()
    results = await asyncio.wait_for(asyncio.gather(first, second), 2)

    assert [[item["session_id"] for item in batch] for batch in results] == [
        [READY_ID, SLOW_ID],
        [SLOW_ID, READY_ID],
    ]
    assert [item["delivered"] for item in results[0]] == [True, True]
    assert _sent_session_ids(sender) == [READY_ID, SLOW_ID]
    sender.assert_awaited_once()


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
