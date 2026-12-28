"""Throwaway composer ledger ops for native turn handlers; S3-DELETE deletes them.

At flip A Python's ComposerLedger is authoritative. Each op mirrors one hook-path call
in ``gobby.hooks.event_handlers._base``: it runs the eight-check guard, resolves the
ledger and the live terminal itself, makes its one ledger call off the owner loop and
replies with a bool. No param names a terminal.
"""

from __future__ import annotations

import asyncio
from collections.abc import Callable
from datetime import datetime
from typing import TYPE_CHECKING, Any, cast

if TYPE_CHECKING:
    from gobby.terminals.composer_ledger import ComposerLedger, UnsafeReason, WaitOutcome

_PURPOSE = "composer op"


async def _apply(
    *,
    session_id: str,
    machine_id: str,
    project_id: str,
    source: str,
    external_id: str,
    call: Callable[[ComposerLedger, Any], None],
    needs_open_wait: bool = False,
) -> bool:
    """Guard, then make ``call(ledger, terminal)``; False when there is nothing to apply."""
    from gobby.runner_lifecycle_agents import _run_db
    from gobby.worker.gate import current_owner
    from gobby.worker.hook_ops import require_live_terminal_session

    runner = current_owner()

    def apply() -> bool:
        require_live_terminal_session(
            runner,
            session_id=session_id,
            machine_id=machine_id,
            project_id=project_id,
            source=source,
            external_id=external_id,
            purpose=_PURPOSE,
        )
        ledger = _composer_ledger()
        if ledger is None or (needs_open_wait and not ledger.has_open_waits):
            return False
        manager = getattr(runner, "terminal_manager", None)
        if manager is None:
            return False
        try:
            terminal = manager.resolve_live_for_session_id(session_id)
        except Exception:
            if needs_open_wait:
                # False would read as "no wait is open", and the wait would be left open.
                raise RuntimeError("composer terminal lookup failed") from None
            # The hook path treats a failed lookup as no terminal; no ids are logged here.
            return False
        if terminal is None:
            return False
        call(ledger, terminal)
        return True

    return bool(await _run_db(runner, apply))


def _composer_ledger() -> ComposerLedger | None:
    from gobby import app_context

    app = app_context.get_app_context()
    coordinator = getattr(app, "write_coordinator", None) if app is not None else None
    return None if coordinator is None else coordinator.composer_ledger


def _record_submit(ledger: ComposerLedger, terminal: Any) -> None:
    """As ``_record_composer_submit``: adopt only a native seat, and let its stream catch up."""
    native = terminal.backend == "native"
    input_timeout = 0.0
    if native:
        try:
            asyncio.get_running_loop()
        except RuntimeError:
            input_timeout = 1.0
    ledger.record_submit(terminal.id, adopt=native, input_timeout=input_timeout)


async def record_submit(
    *,
    session_id: str,
    machine_id: str,
    project_id: str,
    source: str,
    external_id: str,
    submitted_at: datetime | None = None,
) -> bool:
    """A provider submit record: the composer input up to now was consumed.

    A record that waited for this worker carries its aware ``submitted_at`` and settles
    only an Enter no newer than that.
    """
    if submitted_at is None:
        call = _record_submit
    elif submitted_at.tzinfo is None or submitted_at.utcoffset() is None:
        raise ValueError("late submit requires an aware submitted_at")
    else:
        late_at = submitted_at

        def call(ledger: ComposerLedger, terminal: Any) -> None:
            ledger.record_late_submit(terminal.id, submitted_at=late_at)

    return await _apply(
        session_id=session_id,
        machine_id=machine_id,
        project_id=project_id,
        source=source,
        external_id=external_id,
        call=call,
    )


async def record_queued_submit(
    *,
    session_id: str,
    machine_id: str,
    project_id: str,
    source: str,
    external_id: str,
    consumed_at: datetime,
) -> bool:
    """Settle a transcript-proven queued submit at its aware ``consumed_at``."""
    if consumed_at.tzinfo is None or consumed_at.utcoffset() is None:
        raise ValueError("queued submit requires an aware consumed_at")
    return await _apply(
        session_id=session_id,
        machine_id=machine_id,
        project_id=project_id,
        source=source,
        external_id=external_id,
        call=lambda ledger, terminal: ledger.record_queued_submit(
            terminal.id, consumed_at=consumed_at
        ),
    )


async def open_wait(
    *, session_id: str, machine_id: str, project_id: str, source: str, external_id: str
) -> bool:
    """Open a dialog wait on the session's composer."""
    return await _apply(
        session_id=session_id,
        machine_id=machine_id,
        project_id=project_id,
        source=source,
        external_id=external_id,
        call=lambda ledger, terminal: ledger.open_wait(terminal.id),
    )


async def close_wait(
    *,
    session_id: str,
    machine_id: str,
    project_id: str,
    source: str,
    external_id: str,
    outcome: str,
) -> bool:
    """Close the dialog wait; skipped, and False, when no wait is open anywhere."""
    resolved = cast("WaitOutcome", outcome)
    return await _apply(
        session_id=session_id,
        machine_id=machine_id,
        project_id=project_id,
        source=source,
        external_id=external_id,
        call=lambda ledger, terminal: ledger.close_wait(terminal.id, resolved),
        needs_open_wait=True,
    )


async def block(
    *,
    session_id: str,
    machine_id: str,
    project_id: str,
    source: str,
    external_id: str,
    reason: str,
) -> bool:
    """Hold automatic writes to the composer until a submit record or release."""
    unsafe = cast("UnsafeReason", reason)
    return await _apply(
        session_id=session_id,
        machine_id=machine_id,
        project_id=project_id,
        source=source,
        external_id=external_id,
        call=lambda ledger, terminal: ledger.block(terminal.id, unsafe),
    )
