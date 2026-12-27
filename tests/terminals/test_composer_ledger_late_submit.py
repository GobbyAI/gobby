"""A submit record that waited for a Python worker settles only an Enter it can prove."""

from __future__ import annotations

from collections.abc import Callable
from datetime import UTC, datetime, timedelta

import pytest

from gobby.terminals.composer_ledger import ComposerLedger, LedgerRead, WriteReceipt
from gobby.terminals.host_events import InputActivityEvent, InterruptKind

pytestmark = pytest.mark.unit

TERMINAL = "t1"
WAKE = "[Gobby] Check messages"
EMPTY = LedgerRead("empty")
DRAFT = LedgerRead("draft")
HELD = LedgerRead("held", pending=WAKE)


def _tracked() -> ComposerLedger:
    ledger = ComposerLedger()
    ledger.release(TERMINAL)
    return ledger


def _wake(ledger: ComposerLedger) -> WriteReceipt | None:
    """The daemon types a wake and presses its Enter, as two writes."""
    ledger.observe_write(TERMINAL, origin="automatic", kind="text", payload=WAKE)
    return ledger.observe_write(TERMINAL, origin="automatic", kind="key", payload="enter")


def _wake_in_one_write(ledger: ComposerLedger) -> WriteReceipt | None:
    return ledger.observe_write(
        TERMINAL, origin="automatic", kind="text", payload=WAKE, submit=True
    )


def _typed(
    ledger: ComposerLedger,
    seq: int,
    *,
    submit: bool | None = False,
    interrupt: InterruptKind | None = None,
) -> None:
    ledger.observe_host_event(
        InputActivityEvent(
            terminal_id=TERMINAL,
            host_terminal_id="h1",
            attachment_id="a1",
            kind="input",
            bytes=1,
            interrupt=interrupt,
            epoch="e1",
            seq=seq,
            submit=submit,
            effect="edit",
        )
    )


def _after() -> datetime:
    return datetime.now(UTC) + timedelta(seconds=1)


def _before() -> datetime:
    return datetime.now(UTC) - timedelta(seconds=1)


@pytest.mark.parametrize("wake", [_wake, _wake_in_one_write])
def test_a_late_record_settles_the_wake_a_restart_left_held(
    wake: Callable[[ComposerLedger], WriteReceipt | None],
) -> None:
    """The Enter is dated when it is written, so a later confirmation does not move it."""
    ledger = _tracked()
    receipt = wake(ledger)
    submitted_at = datetime.now(UTC)
    ledger.confirm_write(receipt)
    restored = ComposerLedger.from_state(ledger.to_state())
    assert restored.read(TERMINAL) == HELD

    restored.record_late_submit(TERMINAL, submitted_at=submitted_at)

    assert restored.read(TERMINAL) == EMPTY


def test_a_late_record_settles_a_typed_prompt() -> None:
    ledger = _tracked()
    _typed(ledger, 1)
    _typed(ledger, 2, submit=True)

    ledger.record_late_submit(TERMINAL, submitted_at=_after())

    assert ledger.read(TERMINAL) == EMPTY


def test_a_draft_typed_after_the_wake_survives_its_late_record() -> None:
    ledger = _tracked()
    _wake(ledger)
    _typed(ledger, 1)

    ledger.record_late_submit(TERMINAL, submitted_at=_after())

    assert ledger.read(TERMINAL) == DRAFT


def test_a_late_record_settles_no_newer_enter() -> None:
    """The record of an earlier prompt says nothing about an Enter pressed after it."""
    ledger = _tracked()
    _wake(ledger)

    ledger.record_late_submit(TERMINAL, submitted_at=_before())

    assert ledger.read(TERMINAL) == HELD


def test_an_older_wake_does_not_date_a_newer_typed_enter() -> None:
    ledger = _tracked()
    _wake(ledger)
    ledger.record_submit(TERMINAL)
    between = datetime.now(UTC)
    _typed(ledger, 1, submit=True)

    ledger.record_late_submit(TERMINAL, submitted_at=between - timedelta(microseconds=1))

    assert ledger.read(TERMINAL) == DRAFT


def test_a_wake_saved_without_its_time_stays_held() -> None:
    """State an older daemon wrote dates no Enter of the daemon's own."""
    ledger = _tracked()
    _typed(ledger, 1, submit=True)
    ledger.record_submit(TERMINAL)
    _wake(ledger)
    state = ledger.to_state()
    entry = state["terminals"][TERMINAL]
    entry.pop("daemon_enter_at", None)

    restored = ComposerLedger.from_state(state)
    restored.record_late_submit(TERMINAL, submitted_at=_after())

    assert restored.read(TERMINAL) == HELD


def test_input_that_no_flag_proves_submitted_stays_a_draft() -> None:
    ledger = _tracked()
    _typed(ledger, 1, submit=None)

    ledger.record_late_submit(TERMINAL, submitted_at=_after())

    assert ledger.read(TERMINAL) == DRAFT


def test_an_interrupt_after_the_wake_stays_blocked() -> None:
    ledger = _tracked()
    _wake(ledger)
    _typed(ledger, 1, interrupt="esc")

    ledger.record_late_submit(TERMINAL, submitted_at=_after())

    assert ledger.read(TERMINAL) == LedgerRead("blocked", "interrupt")


def test_a_wake_before_an_input_gap_stays_blocked() -> None:
    ledger = _tracked()
    _wake(ledger)
    ledger.resume_host("e1", 5, since=None, gap=False)

    ledger.record_late_submit(TERMINAL, submitted_at=_after())

    assert ledger.read(TERMINAL) == LedgerRead("blocked", "gap")


def test_a_late_record_adopts_no_untracked_terminal() -> None:
    ledger = ComposerLedger()

    ledger.record_late_submit(TERMINAL, submitted_at=_after())

    assert ledger.read(TERMINAL) == LedgerRead("blocked", "untracked")


def test_a_late_record_leaves_an_open_dialog_wait_open() -> None:
    """The dialog may have opened after the prompt, so the record does not answer it."""
    ledger = _tracked()
    _wake(ledger)
    ledger.open_wait(TERMINAL)

    ledger.record_late_submit(TERMINAL, submitted_at=_after())

    assert ledger.has_open_waits
