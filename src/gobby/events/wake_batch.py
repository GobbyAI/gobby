"""Multi-recipient wake orchestration for the native terminal host."""

from __future__ import annotations

import asyncio
import logging
from collections.abc import Awaitable, Callable, Iterator
from contextlib import AsyncExitStack, contextmanager
from contextvars import ContextVar
from dataclasses import dataclass
from datetime import datetime
from typing import TYPE_CHECKING, Any, cast

from gobby.events.live_wake import wake_debounced_result, wake_failure
from gobby.events.wake import NativeWakeTarget
from gobby.events.wake_target import target_gate
from gobby.terminals.composer_lock import composer_action_lock
from gobby.utils.datetime import utc_now

if TYPE_CHECKING:
    from gobby.events.wake import NativeBatchSender, WakeDispatcher

logger = logging.getLogger(__name__)


@dataclass
class _NoticeMarker:
    active: bool = True


# Set while a daemon notice dispatches its wakes. A task the notice spawns copies the
# context, so the marker is a shared object that the notice turns off when it ends.
_NOTICE: ContextVar[_NoticeMarker | None] = ContextVar("wake_batch_notice", default=None)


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


@dataclass
class _Fallback:
    """A recipient that takes the single-recipient path."""

    session: Any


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
        return _Fallback(session)
    if (
        getattr(session, "agent_depth", 0) != 0
        or dispatcher._terminal_manager is None
        or dispatcher._terminal_sender is None
        or dispatcher._native_batch_sender is None
    ):
        return _Fallback(session)
    terminal_route = await dispatcher._terminal_route_for_session(session)
    terminal = terminal_route.managed_terminal
    if terminal is None or getattr(terminal, "backend", None) != "native":
        return _Fallback(session)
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
    concurrent = in_notice_dispatch()

    locks: list[asyncio.Lock] = []
    for session_id in sorted(set(session_ids)):
        lock = dispatcher._live_wake_locks.get(session_id)
        if lock is None:
            lock = asyncio.Lock()
            dispatcher._live_wake_locks[session_id] = lock
        locks.append(lock)

    async with AsyncExitStack() as stack:
        for lock in locks:
            await stack.enter_async_context(lock)

        lookups = await _in_order(
            session_ids,
            lambda session_id: _read_session(dispatcher, session_id),
            concurrent=concurrent,
        )

        async def lock_composer(prepared: _Prepared) -> None:
            # Hold the shared composer lock across this terminal's probe and its
            # batch send so a handoff cannot stage text between the empty read
            # and the wake write. The stack releases it after the batch lands.
            # The lock is reentrant per task, so this task takes every one.
            if isinstance(prepared, _Candidate):
                await stack.enter_async_context(composer_action_lock(str(prepared.terminal.id)))

        pairs = list(zip(session_ids, lookups, strict=True))
        prepared: list[_Prepared | None] = []
        if concurrent:
            unlocked = await _in_order(
                pairs, lambda pair: _before_lock(dispatcher, *pair), concurrent=True
            )
            for step in unlocked:
                await lock_composer(step)
            prepared[:] = await _in_order(
                list(zip(session_ids, unlocked, strict=True)),
                lambda pair: _after_lock(dispatcher, *pair),
                concurrent=True,
            )
        else:
            # A repeated recipient that already has a result keeps it (None).
            resolved = {session_id for session_id, lookup in pairs if lookup.failure is not None}
            for session_id, lookup in pairs:
                if session_id in resolved:
                    prepared.append(None if lookup.failure is None else lookup.failure)
                    continue
                step = await _before_lock(dispatcher, session_id, lookup)
                await lock_composer(step)
                step = await _after_lock(dispatcher, session_id, step)
                if isinstance(step, dict):
                    resolved.add(session_id)
                prepared.append(step)

        results: dict[str, dict[str, Any]] = {}
        fallback: list[tuple[str, Any]] = []
        native_targets: list[NativeWakeTarget] = []
        for session_id, outcome in zip(session_ids, prepared, strict=True):
            if isinstance(outcome, NativeWakeTarget):
                native_targets.append(outcome)
            elif isinstance(outcome, _Fallback):
                fallback.append((session_id, outcome.session))
            elif isinstance(outcome, dict):
                results[session_id] = outcome

        async with asyncio.TaskGroup() as group:
            native_task = (
                group.create_task(_send_native(dispatcher, native_targets))
                if native_targets
                else None
            )
            fallback_tasks = {
                session_id: group.create_task(_send_fallback(dispatcher, session_id, session))
                for session_id, session in fallback
            }
        if native_task is not None:
            for result in native_task.result():
                session_id = str(result["session_id"])
                results[session_id] = result
        for session_id, task in fallback_tasks.items():
            results[session_id] = task.result()
        return [results[session_id] for session_id in session_ids]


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
            submitted_at = result.get("submit_dispatched_at")
            await dispatcher._record_live_wake(
                target.session_id,
                datetime.fromisoformat(submitted_at)
                if isinstance(submitted_at, str)
                else completed_at,
            )
        normalized.append(result)
    return normalized


async def _send_fallback(
    dispatcher: WakeDispatcher,
    session_id: str,
    session: Any,
) -> dict[str, Any]:
    try:
        return await dispatcher._dispatch_live_wake_unlocked(
            session_id,
            session=session,
        )
    except asyncio.CancelledError:
        raise
    except Exception as exc:
        logger.warning("Wake dispatch failed for session %s", session_id, exc_info=True)
        return wake_failure(
            session_id,
            method=None,
            error_code="wake_dispatch_failed",
            error_message=str(exc) or type(exc).__name__,
        )
