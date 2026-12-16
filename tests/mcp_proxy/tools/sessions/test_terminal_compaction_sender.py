"""Verified handoff command delivery: confirm the interrupt, clear, verify, then Enter."""

from __future__ import annotations

import logging
from collections.abc import Callable
from pathlib import Path
from types import SimpleNamespace
from typing import ClassVar
from unittest.mock import MagicMock, patch

import pytest

from gobby.agents.idle_detector import IdleDetector
from gobby.mcp_proxy.tools.sessions import _terminal
from gobby.mcp_proxy.tools.sessions._terminal_compaction import (
    _INTERRUPT_ATTEMPTS,
    _INTERRUPT_UNCONFIRMED_ERROR_CODE,
    NO_TERMINAL_TARGET_ERROR_CODE,
    _send_terminal_compaction_command,
)
from gobby.mcp_proxy.tools.sessions._terminal_handoff_delivery import (
    _COMPACT_BOUNDARY_TIMEOUT_REASON,
    _wait_for_compact_boundary,
    deliver_staged_compact_handoff,
)
from gobby.sessions.compact_continuation import CompactBoundaryWaiter
from gobby.sessions.transcript_cursor import CodexRolloutCursor, DroidTranscriptCursor
from gobby.terminals.composer_ledger import ComposerLedger
from gobby.terminals.pane_io import ComposerReader, RuntimePaneIO
from gobby.terminals.runtime import SnapshotMode
from tests.agents.detection_test_support import BundledDetectionRegistry

pytestmark = pytest.mark.unit

_SETTLE = 0.02
_CLAUDE_READ = IdleDetector(BundledDetectionRegistry(), "claude").composer_read
_DELIVERY = "gobby.mcp_proxy.tools.sessions._terminal_handoff_delivery"
_COMPACTION = "gobby.mcp_proxy.tools.sessions._terminal_compaction"
_RULE = "─" * 40
# The one blind wipe pass every CLI gets: one insert, then 128 (delete, ctrl_k) pairs, then 128
# (backspace, ctrl_u) pairs, whatever the composer or the ledger holds.
_WIPE_PAIRS = 128
_WIPE = ["insert"] + ["delete", "ctrl_k"] * _WIPE_PAIRS + ["backspace", "ctrl_u"] * _WIPE_PAIRS


@pytest.fixture(autouse=True)
def _tracked_seat(composer_ledger: ComposerLedger, monkeypatch: pytest.MonkeyPatch) -> None:
    """The pane is a ledger-tracked seat whose composer starts empty."""
    composer_ledger.record_spawn(_ComposerPane.target, "")
    monkeypatch.setattr(_ComposerPane, "ledger", composer_ledger, raising=False)


def _claude_frame(composer: str) -> str:
    """One Claude screen whose composer row holds ``composer``."""
    return "\n".join(["output", _RULE, f"❯ {composer}".rstrip(), _RULE, "  auto mode on"])


class _ComposerPane:
    """PaneIO fake that records keys and typed text.

    Its writes are native host batches, so the ledger records each one as daemon input.
    """

    backend = "native"
    target = "term-1"
    ledger: ClassVar[ComposerLedger]

    def __init__(self) -> None:
        self.keys: list[str] = []
        self.typed: list[str] = []

    async def send_key(self, key: str) -> tuple[bool, str | None]:
        self.keys.append(key)
        self.ledger.observe_write(self.target, origin="daemon", kind="key", payload=key)
        return True, None

    async def type_text(self, text: str) -> tuple[bool, str | None]:
        self.typed.append(text)
        self.ledger.observe_write(self.target, origin="daemon", kind="text", payload=text)
        return True, None

    async def snapshot(self, lines: int = 12, *, mode: SnapshotMode = "text") -> str | None:
        return "output\n> "


class _ConfirmModalPane(_ComposerPane):
    """Pane that redraws Droid's confirm modal over the screen once a command is submitted.

    The command submits on its own write, so the modal follows the typed text
    rather than a separate Enter key.
    """

    async def snapshot(self, lines: int = 12, *, mode: SnapshotMode = "text") -> str | None:
        if self.typed:
            return "Confirm /compress\nEnter to confirm, ESC to cancel"
        return "output\n> "


class _UnsubmittedPane(_ComposerPane):
    """Claude pane that keeps the typed command, as a busy composer does.

    The composer empties once ``recovers_after`` recovery Enters have been sent, so
    zero models a CLI that took the write's own newline and one models a CLI that
    held it behind a paste review gate; ``None`` never submits.
    """

    def __init__(self, recovers_after: int | None = None) -> None:
        super().__init__()
        self.recovers_after = recovers_after

    async def snapshot(self, lines: int = 12, *, mode: SnapshotMode = "text") -> str | None:
        enters = self.keys.count("enter")
        if not self.typed or (self.recovers_after is not None and enters >= self.recovers_after):
            return _claude_frame("")
        return _claude_frame(self.typed[-1])


class _RetypeOnlyPane(_ComposerPane):
    """Claude pane whose Enters are literal newlines until the command is retyped.

    Models the other half of the ladder: more Enters never help, and only a drained
    and retyped command submits.
    """

    async def snapshot(self, lines: int = 12, *, mode: SnapshotMode = "text") -> str | None:
        if not self.typed or len(self.typed) > 1:
            return _claude_frame("")
        return _claude_frame(self.typed[-1])


class _UnreadableAfterWritePane(_ComposerPane):
    """Claude pane read empty before the write and unreadable once it is typed."""

    async def snapshot(self, lines: int = 12, *, mode: SnapshotMode = "text") -> str | None:
        return "output\n> " if self.typed else _claude_frame("")


async def _send(
    pane: _ComposerPane,
    observe: Callable[[], bool | None],
    *,
    cli_source: str = "claude",
    command: str = "/compact",
    composer_read: ComposerReader | None = None,
) -> tuple[tuple[bool, str | None, bool, dict[str, object] | None], MagicMock, MagicMock]:
    mark = MagicMock(return_value=True)
    clear = MagicMock(return_value=True)
    result = await _send_terminal_compaction_command(
        pane,
        command,
        "session-1",
        cli_source=cli_source,
        mark_continuation_pending=mark,
        clear_continuation_pending=clear,
        observe_interrupt=observe,
        settle_seconds=_SETTLE,
        composer_read=composer_read,
    )
    return result, mark, clear


@pytest.mark.asyncio
async def test_confirmed_interrupt_drains_then_submits_once() -> None:
    pane = _ComposerPane()

    result, mark, clear = await _send(pane, lambda: True)

    assert result == (True, None, True, {"submit_unverified": True})
    assert pane.keys == ["escape", *_WIPE, "enter"]
    assert pane.typed == ["/compact\n"]
    mark.assert_called_once()
    clear.assert_not_called()


@pytest.mark.asyncio
async def test_codex_uses_escape_and_the_line_drain() -> None:
    pane = _ComposerPane()

    result, _mark, _clear = await _send(pane, lambda: True, cli_source="codex")

    assert result == (True, None, True, {"submit_unverified": True})
    assert pane.keys == ["escape", *_WIPE, "enter"]
    assert pane.typed == ["/compact\n"]


@pytest.mark.asyncio
async def test_failed_followup_enter_keeps_codex_compact_attempt_pending() -> None:
    class FailedEnterPane(_ComposerPane):
        async def send_key(self, key: str) -> tuple[bool, str | None]:
            self.keys.append(key)
            return (False, "native key write failed") if key == "enter" else (True, None)

    pane = FailedEnterPane()
    mark = MagicMock(return_value=True)
    clear = MagicMock(return_value=True)
    schedule = MagicMock(return_value=True)
    result = await _send_terminal_compaction_command(
        pane,
        "/compact",
        "session-1",
        cli_source="codex",
        mark_continuation_pending=mark,
        clear_continuation_pending=clear,
        schedule_continuation_readiness=schedule,
        continuation_readiness_capture_lines=100,
        turn_settled=lambda: True,
        settle_seconds=0,
    )

    assert result == (True, None, True, {"enter_delivery_unconfirmed": True})
    assert pane.typed == ["/compact\n"]
    # The ledger reads the settled seat's composer empty; the wipe pass is sent anyway.
    assert pane.keys == [*_WIPE, "enter"]
    mark.assert_called_once()
    clear.assert_not_called()
    schedule.assert_called_once()


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("cli_source", "composer_read", "pane_type"),
    [
        ("grok", None, _ComposerPane),
        # The ledger admits the write; only the post-Enter pane read fails.
        ("claude", _CLAUDE_READ, _UnreadableAfterWritePane),
    ],
    ids=["no-reader", "unreadable"],
)
async def test_unverified_compact_submit_keeps_the_attempt_without_retyping(
    cli_source: str,
    composer_read: ComposerReader | None,
    pane_type: type[_ComposerPane],
) -> None:
    pane = pane_type()
    mark = MagicMock(return_value=True)
    clear = MagicMock(return_value=True)
    schedule = MagicMock(return_value=True)
    result = await _send_terminal_compaction_command(
        pane,
        "/compact",
        "session-1",
        cli_source=cli_source,
        mark_continuation_pending=mark,
        clear_continuation_pending=clear,
        schedule_continuation_readiness=schedule,
        turn_settled=lambda: True,
        settle_seconds=0,
        composer_read=composer_read,
    )

    assert result == (True, None, True, {"interrupted": False, "submit_unverified": True})
    assert pane.typed == ["/compact\n"]
    # Without a reader the wipe is one blind pass; a readable empty frame ends it after one.
    assert pane.keys == [*_WIPE, "enter"]
    mark.assert_called_once()
    clear.assert_not_called()
    schedule.assert_called_once()


async def _codex_boundary_wait(
    tmp_path: Path, timeout_seconds: float
) -> tuple[str | None, list[str]]:
    import asyncio

    rollout = tmp_path / "rollout.jsonl"
    rollout.write_text('{"type":"session_meta","payload":{"id":"codex-session"}}\n')
    cursor = CodexRolloutCursor.at_eof(rollout)
    with rollout.open("a") as stream:
        stream.write('{"type":"compacted","timestamp":"2026-09-27T16:00:20Z"}\n')
    waiter = CompactBoundaryWaiter(
        "attempt", "handoff", None, asyncio.Event(), asyncio.get_running_loop()
    )
    calls: list[str] = []

    def receive_boundary() -> bool:
        calls.append("compacted")
        waiter.loop.call_soon_threadsafe(waiter.event.set)
        return True

    result = await _wait_for_compact_boundary(
        waiter,
        _ComposerPane(),
        None,
        None,
        timeout_seconds=timeout_seconds,
        compact_cursor=cursor,
        on_compact_record=receive_boundary,
    )
    return result, calls


@pytest.mark.asyncio
async def test_codex_rollout_compact_completes_wait_without_postcompact_hook(
    tmp_path: Path,
) -> None:
    result, calls = await _codex_boundary_wait(tmp_path, timeout_seconds=0.1)

    assert result is None
    assert calls == ["compacted"]


@pytest.mark.asyncio
async def test_codex_boundary_observed_past_deadline_is_not_a_timeout(tmp_path: Path) -> None:
    # A zero budget is spent before the deadline check. The boundary this pass observes must
    # still complete the wait: its set is queued before the thread hop resumes the loop.
    result, calls = await _codex_boundary_wait(tmp_path, timeout_seconds=0)

    assert result is None
    assert calls == ["compacted"]


async def _droid_boundary_wait(
    tmp_path: Path, *, record_before_cursor: bool
) -> tuple[str | None, list[str]]:
    import asyncio

    transcript = tmp_path / "droid-session.jsonl"
    compaction = '{"type":"compaction_state","id":"c1","summaryText":"summary"}\n'
    transcript.write_text(
        '{"type":"session_start","id":"droid-session"}\n'
        + (compaction if record_before_cursor else "")
    )
    cursor = DroidTranscriptCursor.at_eof(transcript)
    if not record_before_cursor:
        with transcript.open("a") as stream:
            stream.write(compaction)
    waiter = CompactBoundaryWaiter(
        "attempt", "handoff", None, asyncio.Event(), asyncio.get_running_loop()
    )
    calls: list[str] = []

    def receive_boundary() -> bool:
        calls.append("compaction_state")
        waiter.loop.call_soon_threadsafe(waiter.event.set)
        return True

    result = await _wait_for_compact_boundary(
        waiter,
        _ComposerPane(),
        None,
        None,
        timeout_seconds=0.1,
        compact_cursor=cursor,
        on_compact_record=receive_boundary,
    )
    return result, calls


@pytest.mark.asyncio
async def test_droid_in_place_compaction_record_completes_wait_without_postcompact_hook(
    tmp_path: Path,
) -> None:
    # Droid /compress keeps its session id and has no PostCompact hook; the compaction_state
    # record it appends is the only boundary evidence.
    result, calls = await _droid_boundary_wait(tmp_path, record_before_cursor=False)

    assert result is None
    assert calls == ["compaction_state"]


@pytest.mark.asyncio
async def test_droid_compaction_record_before_the_command_is_not_this_boundary(
    tmp_path: Path,
) -> None:
    result, calls = await _droid_boundary_wait(tmp_path, record_before_cursor=True)

    assert result == _COMPACT_BOUNDARY_TIMEOUT_REASON
    assert calls == []


@pytest.mark.asyncio
async def test_codex_rollout_boundary_observed_at_deadline_completes_wait(
    tmp_path: Path,
) -> None:
    import asyncio

    rollout = tmp_path / "rollout.jsonl"
    rollout.write_text('{"type":"session_meta","payload":{"id":"codex-session"}}\n')
    cursor = CodexRolloutCursor.at_eof(rollout)
    with rollout.open("a") as stream:
        stream.write('{"type":"compacted","timestamp":"2026-09-27T16:00:20Z"}\n')
    waiter = CompactBoundaryWaiter(
        "attempt", "handoff", None, asyncio.Event(), asyncio.get_running_loop()
    )

    def receive_boundary() -> bool:
        waiter.loop.call_soon_threadsafe(waiter.event.set)
        return True

    # A zero budget puts the deadline at the moment the boundary is read: the observed
    # boundary must still complete the wait rather than report a timeout.
    result = await _wait_for_compact_boundary(
        waiter,
        _ComposerPane(),
        None,
        None,
        timeout_seconds=0.0,
        compact_cursor=cursor,
        on_compact_record=receive_boundary,
    )

    assert result is None
    assert waiter.event.is_set()


@pytest.mark.asyncio
@pytest.mark.parametrize(("command", "enters"), [("/compress", 1)])
async def test_droid_presses_enter_on_the_compress_confirm_modal_only(
    command: str, enters: int
) -> None:
    pane = _ConfirmModalPane()

    result, _mark, _clear = await _send(pane, lambda: True, cli_source="droid", command=command)

    assert result == (True, None, True, {"submit_unverified": True})
    assert pane.keys == ["escape", *_WIPE, "enter", *["enter"] * enters]
    assert pane.typed == [f"{command}\n"]


@pytest.mark.asyncio
async def test_a_composer_the_enter_empties_is_submitted_once() -> None:
    pane = _UnsubmittedPane(recovers_after=0)

    result, _mark, _clear = await _send(
        pane, lambda: True, command="/compact", composer_read=_CLAUDE_READ
    )

    # The wipe is blind, so only the provider boundary confirms the delivery.
    assert result == (True, None, True, {"submit_unverified": True})
    # Escape may restore a prompt the ledger cannot see, so a drain precedes the command.
    assert pane.keys == ["escape", *_WIPE, "enter"]
    assert pane.typed == ["/compact\n"]


@pytest.mark.asyncio
async def test_a_command_the_paste_kept_is_submitted_by_the_enter() -> None:
    pane = _UnsubmittedPane(recovers_after=1)

    result, _mark, clear = await _send(
        pane, lambda: True, command="/compact", composer_read=_CLAUDE_READ
    )

    assert result == (True, None, True, {"submit_unverified": True})
    assert pane.typed == ["/compact\n"]
    assert pane.keys == ["escape", *_WIPE, "enter"]
    clear.assert_not_called()


async def test_command_the_recovery_enter_cannot_clear_awaits_its_boundary_without_retyping(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr("gobby.terminals.pane_io.SUBMIT_HELD_RETRY_SECONDS", 0.04)
    pane = _RetypeOnlyPane()

    result, _mark, clear = await _send(
        pane, lambda: True, command="/compact", composer_read=_CLAUDE_READ
    )

    assert result == (True, None, True, {"submit_unverified": True})
    assert pane.typed == ["/compact\n"]
    assert pane.keys == ["escape", *_WIPE, "enter", "enter"]
    clear.assert_not_called()


@pytest.mark.asyncio
async def test_stale_held_frame_after_every_enter_leaves_the_command_pending_its_boundary(
    composer_ledger: ComposerLedger,
    monkeypatch: pytest.MonkeyPatch,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """A frame that still shows the command is capture-only evidence, not a provider refusal.

    The Enter retries run out, yet the write and every Enter were delivered, so only the
    provider boundary may settle the attempt: the continuation stays pending, and the
    ledger keeps the command so a retry presses Enter alone and never types it again.
    """
    monkeypatch.setattr("gobby.terminals.pane_io.SUBMIT_HELD_RETRY_SECONDS", 0.04)
    pane = _UnsubmittedPane()

    with caplog.at_level(logging.WARNING, logger=_COMPACTION):
        result, _mark, clear = await _send(
            pane, lambda: True, command="/compact", composer_read=_CLAUDE_READ
        )

    assert result == (True, None, True, {"submit_unverified": True})
    clear.assert_not_called()
    records = [
        record
        for record in caplog.records
        if getattr(record, "event", None) == "handoff_continuation_not_submitted"
    ]
    assert len(records) == 1
    assert records[0].levelno == logging.WARNING
    assert pane.typed == ["/compact\n"]
    assert pane.keys == ["escape", *_WIPE, "enter", "enter"]
    assert composer_ledger.read(pane.target).holds("/compact")

    keys_before_retry = len(pane.keys)
    retry, _mark, retry_clear = await _send(
        pane, lambda: True, command="/compact", composer_read=_CLAUDE_READ
    )

    assert retry == (True, None, True, {"interrupted": False, "submit_unverified": True})
    assert pane.typed == ["/compact\n"]
    assert set(pane.keys[keys_before_retry:]) == {"enter"}
    retry_clear.assert_not_called()


@pytest.mark.asyncio
@pytest.mark.parametrize(("source", "verb"), [("claude", "/compact"), ("droid", "/compress")])
async def test_unsubmitted_command_awaits_the_boundary_and_times_out_unconfirmed(
    monkeypatch: pytest.MonkeyPatch,
    source: str,
    verb: str,
) -> None:
    monkeypatch.setattr(f"{_COMPACTION}._SUBMIT_VERIFY_SETTLE_SECONDS", _SETTLE)
    monkeypatch.setattr(f"{_COMPACTION}._COMPACTION_CONFIRM_SETTLE_SECONDS", 0.0)
    monkeypatch.setattr(f"{_COMPACTION}._COMPACTION_REJECTION_SETTLE_SECONDS", 0.0)
    monkeypatch.setattr("gobby.terminals.pane_io.SUBMIT_HELD_RETRY_SECONDS", 0.04)
    pane = _UnsubmittedPane() if source == "claude" else _ConfirmModalPane()
    session_manager = MagicMock()
    session_manager.get.return_value = SimpleNamespace(id="session-1", source=source)
    record = MagicMock(return_value=True)
    clear_pending = MagicMock(return_value=True)
    boundary = MagicMock(return_value=_COMPACT_BOUNDARY_TIMEOUT_REASON)

    async def boundary_never_arrives(*args: object, **kwargs: object) -> str:
        return str(boundary(*args, **kwargs))

    with (
        patch(f"{_DELIVERY}._resolve_pane_io", return_value=(pane, None)),
        patch(f"{_DELIVERY}._interrupt_observer", return_value=(None, None)),
        patch(f"{_DELIVERY}._turn_settled_observer", return_value=None),
        patch(
            f"{_DELIVERY}.composer_reader",
            return_value=_CLAUDE_READ if source == "claude" else None,
        ),
        patch(f"{_DELIVERY}.mark_handoff_compact_continuation_pending", return_value=True),
        patch(f"{_DELIVERY}.clear_handoff_compact_continuation_pending", clear_pending),
        patch(f"{_DELIVERY}._wait_for_compact_boundary", boundary_never_arrives),
        patch(f"{_DELIVERY}.clear_queued_context"),
        patch("gobby.sessions.compact_continuation.record_handoff_delivery", record),
    ):
        result = await deliver_staged_compact_handoff(
            "session-1",
            "a" * 32,
            "handoff-1",
            session_manager=session_manager,
            db=MagicMock(),
            agent_run_manager=MagicMock(),
        )

    # The attempt fails only once the boundary deadline passes, as an unconfirmed compact
    # whose continuation stays pending for a late boundary to reconcile.
    boundary.assert_called_once()
    assert result["compacted"] is False
    assert result["error_code"] == "compact_unconfirmed"
    clear_pending.assert_not_called()
    record.assert_not_called()
    (submitted,) = pane.typed
    assert submitted.startswith(f"{verb} Gobby saved a structured handoff.")
    assert submitted.splitlines() == [submitted.removesuffix("\n")]
    assert "active holds" in submitted and "unsaved state" in submitted
    assert "stay paused" in submitted
    assert "handoff-1" not in submitted
    if source == "droid":
        # The modal still names the bare verb, even with summary instructions.
        assert pane.keys.count("enter") == 2


@pytest.mark.asyncio
async def test_departed_seat_gets_no_keys_and_no_retry_guidance() -> None:
    pane = _ComposerPane()
    session_manager = MagicMock()
    session_manager.get.return_value = SimpleNamespace(id="session-1", source="codex")

    with (
        patch(f"{_DELIVERY}.recorded_seat_left", return_value=True),
        patch(f"{_DELIVERY}._resolve_pane_io", return_value=(pane, None)),
    ):
        result = await deliver_staged_compact_handoff(
            "session-1",
            "a" * 32,
            "handoff-1",
            session_manager=session_manager,
            db=MagicMock(),
            agent_run_manager=MagicMock(),
        )

    assert result["compacted"] is False
    assert result["error_code"] == NO_TERMINAL_TARGET_ERROR_CODE
    assert pane.keys == []
    assert pane.typed == []


@pytest.mark.asyncio
async def test_interrupt_stops_pressing_once_the_seat_leaves() -> None:
    pane = _ComposerPane()
    mark = MagicMock(return_value=True)
    clear = MagicMock(return_value=True)

    ok, _reason, _pending, detail = await _send_terminal_compaction_command(
        pane,
        "/compact",
        "session-1",
        cli_source="claude",
        mark_continuation_pending=mark,
        clear_continuation_pending=clear,
        observe_interrupt=lambda: False,
        settle_seconds=_SETTLE,
        seat_left=lambda: len(pane.keys) > 0,
    )

    assert ok is False
    assert detail is not None
    assert detail["error_code"] == NO_TERMINAL_TARGET_ERROR_CODE
    assert pane.keys == ["escape"]
    assert pane.typed == []
    clear.assert_called_once()


async def test_seat_leaving_during_the_settle_wait_gets_no_first_interrupt() -> None:
    pane = _ComposerPane()
    clear = MagicMock(return_value=True)
    polls: list[None] = []

    def turn_settled() -> bool:
        polls.append(None)
        return False

    ok, _reason, _pending, detail = await _send_terminal_compaction_command(
        pane,
        "/compact",
        "session-1",
        cli_source="codex",
        mark_continuation_pending=MagicMock(return_value=True),
        clear_continuation_pending=clear,
        observe_interrupt=lambda: False,
        settle_seconds=_SETTLE,
        turn_settled=turn_settled,
        seat_left=lambda: len(polls) > 1,
    )

    assert ok is False
    assert detail == {"error_code": NO_TERMINAL_TARGET_ERROR_CODE, "continuation_pending": False}
    assert pane.keys == []
    assert pane.typed == []
    clear.assert_called_once()


@pytest.mark.parametrize("command", ["/compact", "/compress"])
async def test_seat_leaving_after_the_command_write_gets_no_enter(command: str) -> None:
    # A settled turn skips the interrupt; the CLI exits during the submit gap.
    pane = _ComposerPane()
    clear = MagicMock(return_value=True)

    ok, _reason, _pending, detail = await _send_terminal_compaction_command(
        pane,
        command,
        "session-1",
        cli_source="codex",
        mark_continuation_pending=MagicMock(return_value=True),
        clear_continuation_pending=clear,
        observe_interrupt=lambda: False,
        settle_seconds=_SETTLE,
        turn_settled=lambda: True,
        seat_left=lambda: bool(pane.typed),
    )

    assert ok is False
    assert detail == {"error_code": NO_TERMINAL_TARGET_ERROR_CODE, "continuation_pending": False}
    assert pane.keys == _WIPE
    assert pane.typed == [f"{command}\n"]
    clear.assert_called_once()


async def test_codex_departing_during_its_one_press_stops_delivery() -> None:
    pane = _ComposerPane()

    ok, _reason, _pending, detail = await _send_terminal_compaction_command(
        pane,
        "/compact",
        "session-1",
        cli_source="codex",
        mark_continuation_pending=MagicMock(return_value=True),
        clear_continuation_pending=MagicMock(return_value=True),
        observe_interrupt=lambda: False,
        settle_seconds=_SETTLE,
        turn_settled=lambda: False,
        seat_left=lambda: "escape" in pane.keys,
    )

    assert ok is False
    assert detail == {"error_code": NO_TERMINAL_TARGET_ERROR_CODE, "continuation_pending": False}
    assert pane.keys == ["escape"]
    assert pane.typed == []


async def test_codex_gets_one_safe_interrupt_press_when_none_is_confirmed() -> None:
    pane = _ComposerPane()
    clear = MagicMock(return_value=True)

    ok, reason, _pending, detail = await _send_terminal_compaction_command(
        pane,
        "/compact",
        "session-1",
        cli_source="codex",
        mark_continuation_pending=MagicMock(return_value=True),
        clear_continuation_pending=clear,
        observe_interrupt=lambda: False,
        settle_seconds=_SETTLE,
        turn_settled=lambda: False,
    )

    assert ok is False
    assert reason == "CLI did not confirm interruption after 1 attempts"
    assert detail is not None
    assert detail["error_code"] == _INTERRUPT_UNCONFIRMED_ERROR_CODE
    assert pane.keys == ["escape"]
    assert pane.typed == []
    clear.assert_called_once()


async def test_settled_codex_with_no_interrupt_observation_never_interrupts() -> None:
    pane = _ComposerPane()
    observe = MagicMock(return_value=False)

    ok, reason, _pending, _detail = await _send_terminal_compaction_command(
        pane,
        "/compact",
        "session-1",
        cli_source="codex",
        mark_continuation_pending=MagicMock(return_value=True),
        clear_continuation_pending=MagicMock(),
        observe_interrupt=observe,
        turn_settled=lambda: True,
        settle_seconds=0,
    )

    assert ok is True
    assert reason is None
    assert pane.typed == ["/compact\n"]
    assert pane.keys == [*_WIPE, "enter"]
    observe.assert_not_called()


async def test_codex_turn_ending_under_its_one_press_proceeds_to_the_command() -> None:
    # The press lands as the turn completes: no turn_aborted is recorded, but the
    # rollout shows the turn ended, which settles the interrupt without a second press.
    pane = _ComposerPane()

    ok, _reason, _pending, _detail = await _send_terminal_compaction_command(
        pane,
        "/compact",
        "session-1",
        cli_source="codex",
        mark_continuation_pending=MagicMock(return_value=True),
        clear_continuation_pending=MagicMock(return_value=True),
        observe_interrupt=lambda: False,
        settle_seconds=_SETTLE,
        turn_settled=lambda: "escape" in pane.keys,
    )

    assert ok is True
    assert pane.keys.count("escape") == 1
    assert pane.typed == ["/compact\n"]


@pytest.mark.asyncio
async def test_unconfirmed_interrupt_types_nothing_and_clears_the_continuation() -> None:
    pane = _ComposerPane()

    result, mark, clear = await _send(pane, lambda: False)

    ok, reason, pending, detail = result
    assert ok is False
    assert reason == f"CLI did not confirm interruption after {_INTERRUPT_ATTEMPTS} attempts"
    assert pending is False
    assert detail == {"error_code": "interrupt_unconfirmed", "continuation_pending": False}
    assert pane.keys == ["escape"] * _INTERRUPT_ATTEMPTS
    assert pane.typed == []
    mark.assert_called_once()
    clear.assert_called_once()


@pytest.mark.asyncio
async def test_lost_observation_fails_closed_before_typing() -> None:
    pane = _ComposerPane()

    result, _mark, clear = await _send(pane, lambda: None)

    ok, reason, _pending, detail = result
    assert ok is False
    assert reason == "transcript became unavailable during interrupt confirmation"
    assert detail is not None
    assert detail["error_code"] == "interrupt_observation_unavailable"
    assert pane.keys == ["escape"]
    assert pane.typed == []
    clear.assert_called_once()


def test_resolve_pane_io_prefers_the_live_terminal_row() -> None:
    from gobby.utils.machine_id import require_machine_id

    terminal = MagicMock(backend="native", id="term-1", machine_id=require_machine_id())
    terminal_manager = MagicMock()
    terminal_manager.resolve_live_for_session_id.return_value = terminal
    registry = MagicMock()

    pane, error = _terminal._resolve_pane_io(
        "session-1",
        MagicMock(),
        MagicMock(),
        terminal_manager=terminal_manager,
        terminal_runtime_registry=registry,
    )

    assert error is None
    assert isinstance(pane, RuntimePaneIO)
    assert (pane.backend, pane.target) == ("native", "term-1")
    registry.resolve.assert_called_once_with("native")


def test_resolve_pane_io_requires_a_managed_terminal() -> None:
    terminal_manager = MagicMock()
    terminal_manager.resolve_live_for_session_id.return_value = None

    pane, error = _terminal._resolve_pane_io(
        "session-1",
        MagicMock(),
        MagicMock(),
        terminal_manager=terminal_manager,
        terminal_runtime_registry=MagicMock(),
    )
    assert pane is None
    assert error == "No live managed terminal for session session-1"

    assert _terminal._resolve_pane_io(
        "session-1",
        MagicMock(),
        MagicMock(),
        terminal_manager=None,
        terminal_runtime_registry=None,
    ) == (None, error)


async def test_compact_retry_submits_its_exact_pending_command_with_bare_enter(
    composer_ledger: ComposerLedger,
) -> None:
    """A held command is the one composer state the wipe keeps: it needs only Enter."""
    composer_ledger.observe_write(
        _ComposerPane.target, origin="daemon", kind="text", payload="/compact"
    )
    draft = "/compact"

    class HeldPane(_ComposerPane):
        async def snapshot(self, lines: int = 12, *, mode: SnapshotMode = "text") -> str:
            return _claude_frame(draft)

        async def send_key(self, key: str) -> tuple[bool, str | None]:
            nonlocal draft
            self.keys.append(key)
            if len(self.keys) == 1:
                return False, "pty_busy"
            assert key == "enter"
            draft = ""
            return True, None

    pane = HeldPane()
    result, mark, clear = await _send(
        pane, lambda: True, command="/compact", composer_read=_CLAUDE_READ
    )
    assert result[0] is True
    assert pane.keys == ["enter", "enter"]
    assert pane.typed == []
    mark.assert_called_once()
    clear.assert_not_called()


class _DraftAfterInterruptPane(_ComposerPane):
    """Seat whose operator starts typing a draft once the interrupt lands."""

    async def send_key(self, key: str) -> tuple[bool, str | None]:
        result = await super().send_key(key)
        if key == "escape":
            self.ledger.observe_write(
                self.target, origin="operator", kind="text", payload="half-typed wor"
            )
        return result


@pytest.mark.asyncio
@pytest.mark.parametrize("command", ["/compact", "/compress"])
async def test_draft_typed_during_the_interrupt_is_wiped_before_the_command(command: str) -> None:
    """The empty read before the interrupt does not skip the wipe after it (#25595)."""
    pane = _DraftAfterInterruptPane()

    result, _mark, clear = await _send(pane, lambda: True, command=command)

    assert result[0] is True, result
    assert pane.keys[0] == "escape"
    assert pane.keys[1:-1] == _WIPE
    assert pane.typed == [f"{command}\n"]
    clear.assert_not_called()


class _MidTurnFramePane(_ComposerPane):
    """Claude pane whose running turn paints a frame the probe cannot trust (#23784).

    A narrow pane stacks stale status and prompt rows while a turn runs; the clean
    composer is painted again only once the turn ends.
    """

    def __init__(self, mid_turn_frame: str) -> None:
        super().__init__()
        self.settled = False
        self.mid_turn_frame = mid_turn_frame
        self.typed_while_settled: list[bool] = []

    async def type_text(self, text: str) -> tuple[bool, str | None]:
        self.typed_while_settled.append(self.settled)
        return await super().type_text(text)

    async def snapshot(self, lines: int = 12, *, mode: SnapshotMode = "text") -> str | None:
        return _claude_frame("") if self.settled else self.mid_turn_frame


_UNREADABLE_MID_TURN_FRAME = (
    "  gobby | ~/Projects/gobby…\n✻ Crunching…\n  gobby | ~/Projects/gobby…"
)
_DEBRIS_MID_TURN_FRAME = _claude_frame("gobby | ~/Projects/gobby…")


def _turn_settling_on_second_poll(pane: _MidTurnFramePane) -> Callable[[], bool]:
    polls: list[None] = []

    def turn_settled() -> bool:
        polls.append(None)
        pane.settled = len(polls) > 1
        return pane.settled

    return turn_settled


async def _send_mid_turn(
    pane: _MidTurnFramePane,
    turn_settled: Callable[[], bool | None],
) -> tuple[tuple[bool, str | None, bool, dict[str, object] | None], MagicMock, MagicMock]:
    mark = MagicMock(return_value=True)
    clear = MagicMock(return_value=True)
    result = await _send_terminal_compaction_command(
        pane,
        "/compact",
        "session-1",
        cli_source="claude",
        mark_continuation_pending=mark,
        clear_continuation_pending=clear,
        observe_interrupt=MagicMock(return_value=False),
        turn_settled=turn_settled,
        settle_seconds=_SETTLE,
        composer_read=_CLAUDE_READ,
    )
    return result, mark, clear


@pytest.mark.asyncio
@pytest.mark.parametrize("mid_turn_frame", [_UNREADABLE_MID_TURN_FRAME, _DEBRIS_MID_TURN_FRAME])
async def test_claude_compact_requested_mid_turn_is_sent_once_after_the_turn_settles(
    mid_turn_frame: str,
) -> None:
    """An unknown or draft read taken mid-turn defers /compact instead of refusing it."""
    pane = _MidTurnFramePane(mid_turn_frame)

    result, mark, clear = await _send_mid_turn(pane, _turn_settling_on_second_poll(pane))

    assert result == (True, None, True, {"interrupted": False, "submit_unverified": True})
    assert pane.typed == ["/compact\n"]
    assert pane.typed_while_settled == [True]
    assert pane.keys == [*_WIPE, "enter"]
    mark.assert_called_once_with()
    clear.assert_not_called()


@pytest.mark.asyncio
async def test_claude_draft_typed_while_the_turn_runs_is_wiped_before_the_command(
    composer_ledger: ComposerLedger,
) -> None:
    """The composer is read again once the turn settles, so a draft typed meanwhile is wiped."""
    pane = _MidTurnFramePane(_UNREADABLE_MID_TURN_FRAME)
    settle = _turn_settling_on_second_poll(pane)

    def turn_settled() -> bool:
        if not pane.settled:
            composer_ledger.observe_write(
                pane.target, origin="operator", kind="text", payload="half-typed wor"
            )
        return settle()

    result, mark, clear = await _send_mid_turn(pane, turn_settled)

    assert result == (True, None, True, {"interrupted": False, "submit_unverified": True})
    assert pane.settled is True
    assert pane.typed == ["/compact\n"]
    assert pane.typed_while_settled == [True]
    mark.assert_called_once_with()
    clear.assert_not_called()


@pytest.mark.asyncio
@pytest.mark.parametrize("cli_source", ["claude", "codex", "grok"])
async def test_unreadable_frame_no_longer_stalls_compaction(cli_source: str) -> None:
    """A frame no probe can read leaves compaction to the ledger and the transcript (#23712).

    The composer gate used to read this frame as unknown and refuse, so the seat
    sat until someone pressed keys. The ledger reads its composer empty, so the
    turn that never settles is interrupted, drained and sent /compact once.
    """
    pane = _MidTurnFramePane(_UNREADABLE_MID_TURN_FRAME)
    mark = MagicMock(return_value=True)
    clear = MagicMock(return_value=True)

    result = await _send_terminal_compaction_command(
        pane,
        "/compact",
        "session-1",
        cli_source=cli_source,
        mark_continuation_pending=mark,
        clear_continuation_pending=clear,
        observe_interrupt=lambda: True,
        turn_settled=lambda: False,
        settle_seconds=_SETTLE,
    )

    assert result == (True, None, True, {"submit_unverified": True})
    interrupt = "ctrl_c" if cli_source == "grok" else "escape"
    assert pane.keys == [interrupt, *_WIPE, "enter"]
    assert pane.typed == ["/compact\n"]
    mark.assert_called_once_with()
    clear.assert_not_called()


class _CodexPlaceholderPane(_ComposerPane):
    def __init__(
        self,
        draft: str | None = None,
        *,
        partial: bool = False,
        newline: str = "\n",
        wrapped: bool = False,
    ) -> None:
        super().__init__()
        self.draft = draft
        self.partial = partial
        self.newline = newline
        self.wrapped = wrapped

    async def snapshot(self, lines: int = 12, *, mode: SnapshotMode = "text") -> str:
        if self.partial:
            return "\n› Ask Codex to do anything"
        prompt = (
            f"› {self.draft}"
            if self.draft is not None
            else "\x1b[1m›\x1b[0m \x1b[2m"
            + ("Ask Codex\n  to do anything" if self.wrapped else "Ask Codex to do anything")
            + "\x1b[0m"
        )
        return (
            f"done\n{prompt}\n\n"
            "\x1b[2m  GPT-6-Sol xhigh · ~/Projects/gobby · 0.5.0\n"
            "  ← for agents · ? for shortcuts\x1b[0m"
        ).replace("\n", self.newline)


_CODEX_READ = IdleDetector(BundledDetectionRegistry(), "codex").composer_read


@pytest.mark.asyncio
@pytest.mark.parametrize("newline", ["\n", "\r\n"])
@pytest.mark.parametrize("wrapped", [False, True])
async def test_codex_placeholder_after_enter_ends_the_enter_retries(
    newline: str, wrapped: bool
) -> None:
    """The placeholder read stops the Enter retries; the blind wipe still leaves the boundary."""
    pane = _CodexPlaceholderPane(newline=newline, wrapped=wrapped)

    result, _, _ = await _send(
        pane, lambda: True, cli_source="codex", command="/compact", composer_read=_CODEX_READ
    )

    assert result == (True, None, True, {"submit_unverified": True})
    assert pane.typed == ["/compact\n"]
    assert pane.keys == ["escape", *_WIPE, "enter"]


@pytest.mark.asyncio
@pytest.mark.parametrize("draft", ["operator draft", "Ask Codex to do anything"])
async def test_codex_draft_that_survives_the_wipe_does_not_stop_the_command(
    composer_ledger: ComposerLedger, draft: str
) -> None:
    composer_ledger.observe_write(
        _ComposerPane.target, origin="operator", kind="text", payload=draft
    )
    pane = _CodexPlaceholderPane(draft)

    result, _, _ = await _send(
        pane, lambda: True, cli_source="codex", command="/compact", composer_read=_CODEX_READ
    )

    # The pane ignores every key, so no read ever shows an empty composer. The handoff
    # owns the composer and types its command once anyway; no read decides the delivery,
    # and only the provider boundary can prove it.
    assert result[0] is True, result
    assert result[3] == {"submit_unverified": True}
    assert pane.typed == ["/compact\n"]


@pytest.mark.asyncio
async def test_failed_enter_read_back_records_the_partial_frame_shape(
    caplog: pytest.LogCaptureFixture,
) -> None:
    class FailedEnterPane(_CodexPlaceholderPane):
        async def send_key(self, key: str) -> tuple[bool, str | None]:
            if key == "enter":
                self.keys.append(key)
                return False, "pty_busy"
            return await super().send_key(key)

        async def type_text(self, text: str) -> tuple[bool, str | None]:
            # The wipe reads a whole frame; the read-back after the write sees a partial one.
            self.partial = True
            return await super().type_text(text)

    pane = FailedEnterPane()
    with caplog.at_level(logging.WARNING, logger="gobby.terminals.pane_io"):
        result, _, _ = await _send(
            pane, lambda: True, cli_source="codex", command="/compact", composer_read=_CODEX_READ
        )
    # The newline may have submitted /compact, so the attempt stays pending.
    assert result == (True, None, True, {"enter_delivery_unconfirmed": True})
    assert pane.typed == ["/compact\n"]
    record = next(
        record
        for record in caplog.records
        if getattr(record, "event", None) == "composer_write_refused"
    )
    assert getattr(record, "snapshot_source", None) == "native"
    assert getattr(record, "snapshot_mode", None) == "ansi"
    assert getattr(record, "snapshot_row_count", None) == 2
    assert getattr(record, "snapshot_row_widths", None) == (0, 26)
