"""Multi-recipient wake orchestration for the native terminal host."""

from __future__ import annotations

import asyncio
import logging
from collections.abc import Awaitable, Callable, Collection, Coroutine, Iterator
from contextlib import AsyncExitStack, contextmanager
from contextvars import ContextVar
from dataclasses import dataclass, field
from datetime import datetime
from functools import partial
from typing import TYPE_CHECKING, Any, cast
from weakref import WeakKeyDictionary

from gobby.config.terminal_host import (
    DEFAULT_WAKE_DISPATCH_TIMEOUT_MS,
    MAX_WAKE_DISPATCH_TIMEOUT_MS,
    MIN_WAKE_DISPATCH_TIMEOUT_MS,
)
from gobby.events.live_wake import normalize_live_wake_result, wake_debounced_result, wake_failure
from gobby.events.wake import NativeWakeTarget, WakeDispatcher
from gobby.events.wake_target import target_gate
from gobby.terminals.composer_lock import composer_action_lock
from gobby.utils.datetime import utc_now

if TYPE_CHECKING:
    from gobby.events.wake import NativeBatchSender
    from gobby.sessions.mailbox_delivery import WakeDispatcherProtocol

logger = logging.getLogger(__name__)


@dataclass
class _NoticeMarker:
    active: bool = True


# Set while a daemon notice dispatches its wakes. A task the notice spawns copies the
# context, so the marker is a shared object that the notice turns off when it ends.
_NOTICE: ContextVar[_NoticeMarker | None] = ContextVar("wake_batch_notice", default=None)


@dataclass
class _DispatchAttempt:
    recipients: Collection[str]
    started: set[str] = field(default_factory=set)
    terminal_acks: dict[str, dict[str, Any]] = field(default_factory=dict)
    except_retry: asyncio.Task[Any] | None = None


_ATTEMPT: ContextVar[_DispatchAttempt | None] = ContextVar("wake_dispatch_attempt", default=None)
_OWNED_WORK: set[asyncio.Task[Any]] = set()
_TIMEOUTS: WeakKeyDictionary[WakeDispatcher, int] = WeakKeyDictionary()


def bind_wake_dispatch_timeout(dispatcher: WakeDispatcher, value: object) -> None:
    """Bind the active startup setting to this dispatcher for its lifetime."""
    if isinstance(value, int) and not isinstance(value, bool):
        if MIN_WAKE_DISPATCH_TIMEOUT_MS <= value <= MAX_WAKE_DISPATCH_TIMEOUT_MS:
            _TIMEOUTS[dispatcher] = value
            return
    _TIMEOUTS[dispatcher] = DEFAULT_WAKE_DISPATCH_TIMEOUT_MS


def wake_dispatch_timeout_seconds(dispatcher: WakeDispatcher) -> float:
    return _TIMEOUTS.get(dispatcher, DEFAULT_WAKE_DISPATCH_TIMEOUT_MS) / 1_000


def mark_wake_dispatch(recipients: Collection[str] | None = None) -> None:
    """Mark the host exchange or a single recipient's first write boundary."""
    attempt = _ATTEMPT.get()
    if attempt is not None:
        attempt.started.update(attempt.recipients if recipients is None else recipients)


def _deadline_result(session_id: str, *, started: bool = False) -> dict[str, Any]:
    if started:
        return {
            "session_id": session_id,
            "delivered": False,
            "method": "live_wake",
            "indeterminate": True,
            "error_message": "Wake dispatch deadline elapsed after a write may have started",
        }
    return {
        "session_id": session_id,
        "delivered": False,
        "method": "live_wake",
        "skipped": "wake_dispatch_deadline",
    }


def _cancel_pending_retries(
    dispatcher: WakeDispatcher, session_id: str, *, except_task: asyncio.Task[Any] | None = None
) -> None:
    # A previous withheld result may already have queued a retry for this
    # unread mailbox. It must not replay a write whose outcome is unknown.
    for retries in (dispatcher._composer_retries, dispatcher._deferred_refreshes):
        task = retries.get(session_id)
        if task is not None and task is not except_task:
            task.cancel()


def accept_terminal_wake(dispatcher: WakeDispatcher, result: dict[str, Any]) -> None:
    """Retire the retries covered by a positive ACK before awaiting bookkeeping."""
    session_id = str(result["session_id"])
    attempt = _ATTEMPT.get()
    if attempt is not None:
        attempt.terminal_acks[session_id] = result
    except_task = attempt.except_retry if attempt is not None else asyncio.current_task()
    for retries in (dispatcher._composer_retries, dispatcher._deferred_refreshes):
        task = retries.pop(session_id, None)
        if task is not None and task is not except_task:
            task.cancel()


async def record_terminal_wake(
    dispatcher: WakeDispatcher, session_id: str, submitted_at: datetime | str
) -> None:
    """Persist the debounce and recovery timestamp for an acknowledged write."""
    try:
        timestamp = (
            datetime.fromisoformat(submitted_at) if isinstance(submitted_at, str) else submitted_at
        )
        await dispatcher._record_live_wake(session_id, timestamp)
    except Exception:
        logger.warning(
            "Could not record acknowledged terminal wake for session %s", session_id, exc_info=True
        )


def _finish_owned_work(task: asyncio.Task[Any]) -> None:
    _OWNED_WORK.discard(task)
    if not task.cancelled() and (error := task.exception()) is not None:
        logger.warning("Wake owner failed", exc_info=error)


async def _await_dispatch[T](
    work: Coroutine[Any, Any, T], attempt: _DispatchAttempt, deadline: float
) -> T | None:
    """Stop waiting at the deadline. Only cancel work that can still safely stop."""
    loop = asyncio.get_running_loop()
    remaining = deadline - loop.time()
    if remaining <= 0:
        work.close()
        return None
    token = _ATTEMPT.set(attempt)
    try:
        owner = loop.create_task(work)
    finally:
        _ATTEMPT.reset(token)
    _OWNED_WORK.add(owner)
    owner.add_done_callback(_finish_owned_work)
    try:
        done, _ = await asyncio.wait({owner}, timeout=remaining)
        if done:
            return owner.result()
        return None
    finally:
        # No await separates checking the phase and cancelling. An owner that
        # reached a writer must keep the locks until the write has settled.
        if not owner.done() and not attempt.started:
            owner.cancel()


async def dispatch_mailbox_wake(
    dispatcher: WakeDispatcherProtocol, session_id: str
) -> dict[str, Any]:
    return normalize_live_wake_result(await dispatcher.dispatch_live_wake(session_id))


@contextmanager
def notice_dispatch() -> Iterator[None]:
    """Mark the batch wakes dispatched inside this block as a daemon notice's."""
    marker = _NoticeMarker()
    token = _NOTICE.set(marker)
    try:
        yield
    finally:
        marker.active = False
        _NOTICE.reset(token)


def in_notice_dispatch() -> bool:
    """Whether the current batch wake belongs to a daemon notice."""
    marker = _NOTICE.get()
    return marker is not None and marker.active


@dataclass
class _Lookup:
    session: Any
    failure: dict[str, Any] | None = None


class _Fallback:
    """A recipient that takes the single-recipient path."""


@dataclass
class _Candidate:
    """A native recipient that passed the checks made before its composer lock."""

    session: Any
    terminal: Any


# A recipient's preparation ends in a wake result, a fallback, a candidate or a native target.
_Prepared = dict[str, Any] | _Fallback | _Candidate | NativeWakeTarget


async def _in_order[T, R](
    items: list[T], step: Callable[[T], Awaitable[R]], *, concurrent: bool
) -> list[R]:
    """Run ``step`` over ``items`` in turn or together; the first error in input order raises."""
    if not concurrent:
        return [await step(item) for item in items]
    outcomes = await asyncio.gather(*(step(item) for item in items), return_exceptions=True)
    for outcome in outcomes:
        if isinstance(outcome, BaseException):
            raise outcome
    return cast(list[R], outcomes)


async def _read_session(dispatcher: WakeDispatcher, session_id: str) -> _Lookup:
    def read_session() -> Any | None:
        with dispatcher._session_manager.db.bounded_transaction():
            return dispatcher._session_manager.get(session_id)

    try:
        return _Lookup(await dispatcher._run_db(read_session))
    except Exception as exc:
        logger.warning("Session lookup failed before batch wake", exc_info=True)
        return _Lookup(
            None,
            wake_failure(
                session_id,
                method=None,
                error_code="session_lookup_failed",
                error_message=str(exc) or type(exc).__name__,
            ),
        )


async def _before_lock(dispatcher: WakeDispatcher, session_id: str, lookup: _Lookup) -> _Prepared:
    if lookup.failure is not None:
        return lookup.failure
    session = lookup.session
    if session is None:
        return wake_failure(
            session_id,
            method=None,
            error_code="session_not_found",
            error_message=f"Session {session_id} not found",
        )
    # A pending compact needs its own continuation prompt and receipt
    # rechecks, so use the single-recipient path instead of the batch's
    # common check-messages payload.
    status = getattr(session, "status", None)
    if status in {"active", "awaiting_handoff"}:
        return _Fallback()
    if (
        getattr(session, "agent_depth", 0) != 0
        or dispatcher._terminal_manager is None
        or dispatcher._terminal_sender is None
        or dispatcher._native_batch_sender is None
    ):
        return _Fallback()
    terminal_route = await dispatcher._terminal_route_for_session(session)
    terminal = terminal_route.managed_terminal
    if terminal is None or getattr(terminal, "backend", None) != "native":
        return _Fallback()
    if not await dispatcher._should_send_live_wake(session_id):
        return wake_debounced_result(session_id, method="terminal")
    return _Candidate(session, terminal)


async def _after_lock(
    dispatcher: WakeDispatcher, session_id: str, prepared: _Prepared
) -> _Prepared:
    if not isinstance(prepared, _Candidate):
        return prepared
    session, terminal = prepared.session, prepared.terminal
    current, state_failure = await dispatcher._preflight_live_side_effect(session_id)
    if state_failure is not None:
        return state_failure
    if current is not None:
        session = current
    # No prompt: a stranded wake stays withheld here, and its composer
    # retry submits it through the single-recipient path, which can
    # press Enter alone while this batch holds every target's lock.
    blocked, composer = await dispatcher._composer_blocks_wake(
        session_id, session, terminal, method="terminal"
    )
    if blocked is not None:
        return blocked
    refused = await target_gate(session_id, terminal, getattr(session, "terminal_context", None))
    if refused is not None:
        return refused
    # target_gate withheld every node terminal above, so each target here is local.
    return NativeWakeTarget(
        session_id=session_id,
        terminal_id=str(terminal.id),
        cli_source=getattr(session, "source", None),
        drain=composer != "empty",
    )


async def dispatch_live_wakes(
    dispatcher: WakeDispatcher,
    session_ids: list[str],
) -> list[dict[str, Any]]:
    """Use one host exchange for native targets and existing paths for the rest.

    A daemon notice prepares its recipients together, so one slow recipient does not hold
    the others' preparation; every other batch prepares them in turn. Either way each
    recipient passes its checks in the same order, and the native targets go to the host
    in one request in input order.
    """
    if not session_ids:
        return []
    timeout = wake_dispatch_timeout_seconds(dispatcher)
    loop = asyncio.get_running_loop()
    deadline = loop.time() + timeout
    unique_sessions = list(dict.fromkeys(session_ids))
    results: dict[str, dict[str, Any]] = {}
    attempt = _DispatchAttempt(unique_sessions)
    fallback_ready: asyncio.Future[dict[str, None]] = loop.create_future()

    async def dispatch_fallback(session_id: str) -> None:
        try:
            results[session_id] = await dispatch_bounded_wake(
                dispatcher,
                session_id,
                partial(dispatcher._dispatch_live_wake_unlocked, session_id),
                deadline=deadline,
            )
        except Exception as exc:
            logger.warning("Wake dispatch failed for session %s", session_id, exc_info=True)
            results[session_id] = wake_failure(
                session_id,
                method=None,
                error_code="wake_dispatch_failed",
                error_message=str(exc) or type(exc).__name__,
            )

    async def start_fallbacks(group: asyncio.TaskGroup) -> None:
        for session_id in await fallback_ready:
            group.create_task(dispatch_fallback(session_id))

    async with asyncio.TaskGroup() as group:
        group.create_task(start_fallbacks(group))
        try:
            await _await_dispatch(
                _dispatch_native(dispatcher, unique_sessions, results, timeout / 4, fallback_ready),
                attempt,
                deadline,
            )
        finally:
            if not fallback_ready.done():
                fallback_ready.set_result({})
    for session_id in unique_sessions:
        if session_id not in results:
            if acknowledged := attempt.terminal_acks.get(session_id):
                results[session_id] = acknowledged
                continue
            started = session_id in attempt.started
            results[session_id] = _deadline_result(session_id, started=started)
            if started:
                _cancel_pending_retries(dispatcher, session_id)
    return [results[session_id] for session_id in session_ids]


def _session_lock(dispatcher: WakeDispatcher, session_id: str) -> asyncio.Lock:
    lock = dispatcher._live_wake_locks.get(session_id)
    if lock is None:
        lock = asyncio.Lock()
        dispatcher._live_wake_locks[session_id] = lock
    return lock


async def _dispatch_native(
    dispatcher: WakeDispatcher,
    session_ids: list[str],
    results: dict[str, dict[str, Any]],
    step_timeout: float,
    fallback_ready: asyncio.Future[dict[str, None]],
) -> None:
    concurrent = in_notice_dispatch()
    loop = asyncio.get_running_loop()
    held_sessions: dict[str, asyncio.Lock] = {}

    def release_session(session_id: str) -> None:
        lock = held_sessions.pop(session_id, None)
        if lock is not None:
            lock.release()

    async with AsyncExitStack() as stack:
        lock_deadline = loop.time() + step_timeout
        for session_id in sorted(session_ids):
            lock = _session_lock(dispatcher, session_id)
            try:
                async with asyncio.timeout_at(lock_deadline):
                    await lock.acquire()
            except TimeoutError:
                results[session_id] = _deadline_result(session_id)
                continue
            held_sessions[session_id] = lock
            stack.callback(release_session, session_id)

        async def prepare(session_id: str) -> _Prepared:
            try:
                async with asyncio.timeout(step_timeout):
                    lookup = await _read_session(dispatcher, session_id)
                    return await _before_lock(dispatcher, session_id, lookup)
            except TimeoutError:
                return _deadline_result(session_id)

        unlocked_sessions = [session_id for session_id in session_ids if session_id not in results]
        unlocked = await _in_order(unlocked_sessions, prepare, concurrent=concurrent)
        targets = {str(step.terminal.id) for step in unlocked if isinstance(step, _Candidate)}
        composer_locks: dict[str, AsyncExitStack] = {}
        busy: set[str] = set()
        lock_deadline = loop.time() + step_timeout
        for terminal_id in sorted(targets):
            try:
                async with asyncio.timeout_at(lock_deadline):
                    # The owned task keeps this lock from the probe through ACK.
                    lock_stack = await stack.enter_async_context(AsyncExitStack())
                    await lock_stack.enter_async_context(composer_action_lock(terminal_id))
                    composer_locks[terminal_id] = lock_stack
            except TimeoutError:
                busy.add(terminal_id)

        async def after_lock(pair: tuple[str, _Prepared]) -> _Prepared:
            session_id, step = pair
            if isinstance(step, _Candidate) and str(step.terminal.id) in busy:
                return _deadline_result(session_id)
            try:
                async with asyncio.timeout(step_timeout):
                    return await _after_lock(dispatcher, session_id, step)
            except TimeoutError:
                return _deadline_result(session_id)

        prepared = await _in_order(
            list(zip(unlocked_sessions, unlocked, strict=True)), after_lock, concurrent=concurrent
        )
        fallback: dict[str, None] = {}
        native_targets: list[NativeWakeTarget] = []
        for session_id, outcome in zip(unlocked_sessions, prepared, strict=True):
            if isinstance(outcome, NativeWakeTarget):
                native_targets.append(outcome)
            elif isinstance(outcome, _Fallback):
                fallback[session_id] = None
            elif isinstance(outcome, dict):
                results[session_id] = outcome

        # Let independent fallbacks proceed while the native host owes an ACK.
        # A fallback sharing a native terminal still waits on its composer lock.
        native_sessions = {target.session_id for target in native_targets}
        for session_id in unlocked_sessions:
            if session_id not in native_sessions:
                release_session(session_id)
        native_terminals = {target.terminal_id for target in native_targets}
        for terminal_id, lock_stack in composer_locks.items():
            if terminal_id not in native_terminals:
                await lock_stack.aclose()
        if not fallback_ready.done():
            fallback_ready.set_result(fallback)
        if native_targets:
            for result in await _send_native(dispatcher, native_targets):
                session_id = str(result["session_id"])
                if result.get("indeterminate") is True:
                    _cancel_pending_retries(dispatcher, session_id)
                results[session_id] = result


async def dispatch_mailbox_retry(
    dispatcher: WakeDispatcher, session_id: str, *, on_locked: Callable[[], None] | None = None
) -> dict[str, Any]:
    """Retry an unread mailbox through the same bounded dispatch as a fallback."""
    return await dispatch_bounded_wake(
        dispatcher,
        session_id,
        partial(dispatcher._dispatch_live_wake_unlocked, session_id, require_unread=True),
        except_retry=asyncio.current_task(),
        on_locked=on_locked,
    )


async def dispatch_bounded_wake(
    dispatcher: WakeDispatcher,
    session_id: str,
    send: Callable[[], Awaitable[dict[str, Any]]],
    *,
    deadline: float | None = None,
    except_retry: asyncio.Task[Any] | None = None,
    on_locked: Callable[[], None] | None = None,
) -> dict[str, Any]:
    """Bound a singleton attempt without interrupting a write that may have started."""
    if deadline is None:
        deadline = asyncio.get_running_loop().time() + wake_dispatch_timeout_seconds(dispatcher)
    attempt = _DispatchAttempt((session_id,), except_retry=except_retry)

    async def dispatch() -> dict[str, Any]:
        try:
            async with _session_lock(dispatcher, session_id):
                if on_locked is not None:
                    on_locked()
                result = await send()
        except Exception:
            if not attempt.started:
                raise
            logger.warning("Wake failed after a write for session %s", session_id, exc_info=True)
            result = {
                "session_id": session_id,
                "delivered": False,
                "method": "live_wake",
                "indeterminate": True,
                "error_message": "Wake dispatch failed after a write may have started",
            }
        if result.get("indeterminate") is True:
            _cancel_pending_retries(dispatcher, session_id, except_task=except_retry)
        return result

    result = await _await_dispatch(dispatch(), attempt, deadline)
    if result is not None:
        return result
    if acknowledged := attempt.terminal_acks.get(session_id):
        return acknowledged
    if attempt.started:
        _cancel_pending_retries(dispatcher, session_id, except_task=except_retry)
    return _deadline_result(session_id, started=bool(attempt.started))


async def _send_native(
    dispatcher: WakeDispatcher,
    targets: list[NativeWakeTarget],
) -> list[dict[str, Any]]:
    sender = dispatcher._native_batch_sender
    assert sender is not None
    return await _send_batch(dispatcher, sender, targets, failure_code="native_wake_batch_failed")


async def _send_batch(
    dispatcher: WakeDispatcher,
    sender: NativeBatchSender,
    targets: list[NativeWakeTarget],
    *,
    failure_code: str,
) -> list[dict[str, Any]]:
    try:
        raw_results = await sender(targets)
    except asyncio.CancelledError:
        raise
    except Exception as exc:
        logger.warning("Native terminal wake batch failed", exc_info=True)
        detail = str(exc) or type(exc).__name__
        raw_results = [
            wake_failure(
                target.session_id,
                method="terminal",
                error_code=failure_code,
                error_message=detail,
            )
            for target in targets
        ]

    completed_at = utc_now()
    by_session = {
        str(result.get("session_id")): result
        for result in raw_results
        if isinstance(result, dict) and result.get("session_id") is not None
    }
    normalized: list[dict[str, Any]] = []
    for target in targets:
        result = by_session.get(target.session_id)
        if result is None:
            result = wake_failure(
                target.session_id,
                method="terminal",
                error_code="native_wake_result_missing",
                error_message="Native wake batch returned no result for the recipient",
            )
        if result.get("delivered") is True:
            accept_terminal_wake(dispatcher, result)
        normalized.append(result)
    # The host acknowledged the whole batch before any record call can suspend.
    for result in normalized:
        if result.get("delivered") is True:
            submitted_at = result.get("submit_dispatched_at")
            await record_terminal_wake(
                dispatcher,
                str(result["session_id"]),
                submitted_at if isinstance(submitted_at, str) else completed_at,
            )
    return normalized
