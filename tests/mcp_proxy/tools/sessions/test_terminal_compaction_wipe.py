"""set_handoff wipes whatever the composer holds before it submits the command."""

from __future__ import annotations

from collections.abc import Callable
from types import SimpleNamespace
from typing import Any
from unittest.mock import AsyncMock, MagicMock, patch

import pytest

from gobby.agents.idle_detector import IdleDetector
from gobby.mcp_proxy.tools.sessions._terminal_compaction import (
    _send_terminal_compaction_command,
)
from gobby.mcp_proxy.tools.sessions._terminal_handoff_delivery import (
    deliver_staged_compact_handoff,
)
from gobby.terminals.composer_ledger import ComposerLedger
from gobby.terminals.pane_io import ComposerReader
from gobby.terminals.runtime import SnapshotMode
from tests.agents.detection_test_support import BundledDetectionRegistry

pytestmark = pytest.mark.unit

_TARGET = "term-wipe"
_DELIVERY = "gobby.mcp_proxy.tools.sessions._terminal_handoff_delivery"
_COMPACTION = "gobby.mcp_proxy.tools.sessions._terminal_compaction"
_RULE = "─" * 40
_CLAUDE_READ = IdleDetector(BundledDetectionRegistry(), "claude").composer_read
_CODEX_READ = IdleDetector(BundledDetectionRegistry(), "codex").composer_read
_CONTINUATION = "Continue from your set_handoff: read get_handoff and resume the plan"
# The stated blind-clear bound: (single key, line kill) pairs a wipe sends on each side
# of the cursor on every CLI, so logical lines it removes there whatever their length.
_WIPE_PAIRS = 128
# One insert key leads the pairs, to bring a Codex composer out of Vim Normal mode.
_WIPE = ["insert"] + ["delete", "ctrl_k"] * _WIPE_PAIRS + ["backspace", "ctrl_u"] * _WIPE_PAIRS


class _WipePane:
    """A composer with a cursor that keys edit like the CLI does and Enter submits whole.

    Backspace removes the character before the cursor and delete the one at it, so
    together they join lines. ctrl_u kills to the line start and ctrl_k to the line end.
    Codex's kills (textarea.rs, 0.171.0) also take the adjacent line break when the
    cursor already sits at that edge; Claude's stop at the break. Typed text is inserted
    at the cursor, and Enter or the text's trailing newline submits the whole buffer:
    ``submitted`` records a buffer that was exactly the command, ``dirty`` one that
    carried other text with it. ``events`` orders every key, text write and snapshot.
    """

    kills_bound = True
    expected_command = "/compact"

    backend = "native"
    target = _TARGET

    def __init__(
        self, ledger: ComposerLedger, cli: str, composer: str, cursor: int | None = None
    ) -> None:
        self.ledger = ledger
        self.cli = cli
        self.composer = composer
        self.cursor = len(composer) if cursor is None else cursor
        self.keys: list[str] = []
        self.typed: list[str] = []
        self.submitted: list[str] = []
        self.dirty: list[str] = []
        self.events: list[str] = []

    async def send_key(self, key: str) -> tuple[bool, str | None]:
        self.keys.append(key)
        self.events.append(key)
        self.ledger.observe_write(self.target, origin="daemon", kind="key", payload=key)
        if key == "enter":
            self._submit()
        else:
            self._edit(key)
        return True, None

    def _edit(self, key: str) -> None:
        text, at = self.composer, self.cursor
        if key == "backspace" and at > 0:
            self.composer, self.cursor = text[: at - 1] + text[at:], at - 1
        elif key == "delete":
            self.composer = text[:at] + text[at + 1 :]
        elif key == "ctrl_u" and self.kills_bound:
            start = text.rfind("\n", 0, at) + 1
            if start == at and at > 0 and self.cli == "codex":
                start = at - 1
            self.composer, self.cursor = text[:start] + text[at:], start
        elif key == "ctrl_k" and self.kills_bound:
            end = text.find("\n", at)
            end = len(text) if end < 0 else end
            if end == at and at < len(text) and self.cli == "codex":
                end = at + 1
            self.composer = text[:at] + text[end:]

    def _submit(self) -> None:
        if not self.composer:
            return
        bucket = self.submitted if self.composer == self.expected_command else self.dirty
        bucket.append(self.composer)
        self.composer, self.cursor = "", 0
        self.ledger.record_submit(self.target)

    async def type_text(self, text: str) -> tuple[bool, str | None]:
        self.typed.append(text)
        self.events.append("text")
        self.ledger.observe_write(self.target, origin="daemon", kind="text", payload=text)
        body = text.rstrip("\n")
        at = self.cursor
        self.composer, self.cursor = self.composer[:at] + body + self.composer[at:], at + len(body)
        if text.endswith("\n"):
            self._submit()
        return True, None

    def wipe_window(self) -> list[str]:
        """Events from the first key to the first text write: the wipe, when nothing interrupts."""
        first_key = next(index for index, event in enumerate(self.events) if event != "snapshot")
        return self.events[first_key : self.events.index("text")]

    async def snapshot(self, lines: int = 12, *, mode: SnapshotMode = "text") -> str:
        self.events.append("snapshot")
        return self._frame()

    def _frame(self) -> str:
        if self.cli == "codex":
            prompt = (
                "› " + self.composer.replace("\n", "\n  ")
                if self.composer
                else "\x1b[1m›\x1b[0m \x1b[2mAsk Codex to do anything\x1b[0m"
            )
            return (
                f"done\n{prompt}\n\n"
                "\x1b[2m  GPT-6-Sol xhigh · ~/Projects/gobby · 0.5.0\n"
                "  ← for agents · ? for shortcuts\x1b[0m"
            )
        return "\n".join(["output", _RULE, f"❯ {self.composer}".rstrip(), _RULE, "  auto mode"])


class _StickyPane(_WipePane):
    """A composer no drain key edits."""

    def _edit(self, key: str) -> None:
        return None


def _operator_draft(ledger: ComposerLedger, text: str) -> None:
    ledger.observe_write(_TARGET, origin="operator", kind="text", payload=text)


def _ledger_empty(_ledger: ComposerLedger, _text: str) -> None:
    """Text the ledger never saw: typed before it tracked the seat."""


def _host_gap(ledger: ComposerLedger, _text: str) -> None:
    ledger.block(_TARGET, "gap")


async def _send(
    pane: _WipePane,
    composer_read: ComposerReader,
    *,
    turn_settled: Callable[[], bool] = lambda: True,
    observe_interrupt: Callable[[], bool | None] | None = None,
) -> tuple[bool, str | None, bool, dict[str, Any] | None]:
    return await _send_terminal_compaction_command(
        pane,
        "/compact",
        "session-wipe",
        cli_source=pane.cli,
        mark_continuation_pending=MagicMock(return_value=True),
        clear_continuation_pending=MagicMock(return_value=True),
        observe_interrupt=observe_interrupt,
        turn_settled=turn_settled,
        settle_seconds=0.0,
        composer_read=composer_read,
    )


_SEEDS = pytest.mark.parametrize(
    ("seed", "text"),
    [
        (_operator_draft, "half-typed operator draft"),
        (_ledger_empty, _CONTINUATION),
        (_host_gap, _CONTINUATION),
    ],
    ids=["operator-draft", "stuck-continuation-untracked", "stuck-continuation-host-gap"],
)
_CLIS = pytest.mark.parametrize(
    ("cli", "composer_read"),
    [("claude", _CLAUDE_READ), ("codex", _CODEX_READ)],
    ids=["claude", "codex"],
)


@pytest.mark.asyncio
@_SEEDS
@_CLIS
async def test_set_handoff_wipes_any_composer_text_then_compacts(
    composer_ledger: ComposerLedger,
    seed: Callable[[ComposerLedger, str], None],
    text: str,
    cli: str,
    composer_read: ComposerReader,
) -> None:
    composer_ledger.record_spawn(_TARGET, "")
    seed(composer_ledger, text)
    pane = _WipePane(composer_ledger, cli, text)

    result = await _send(pane, composer_read)

    assert result[0] is True, result
    assert pane.composer == ""
    assert pane.submitted == ["/compact"]
    assert pane.typed == ["/compact\n"]
    assert {"escape", "ctrl_c"}.isdisjoint(pane.keys)


@pytest.mark.asyncio
@_SEEDS
@_CLIS
@pytest.mark.parametrize("confirmed", [False, True], ids=["blind-interrupt", "confirmed-interrupt"])
async def test_set_handoff_during_a_live_turn_interrupts_wipes_then_compacts(
    composer_ledger: ComposerLedger,
    seed: Callable[[ComposerLedger, str], None],
    text: str,
    cli: str,
    composer_read: ComposerReader,
    confirmed: bool,
) -> None:
    """A turn that never settles is interrupted even with text in the composer."""
    composer_ledger.record_spawn(_TARGET, "")
    seed(composer_ledger, text)
    pane = _WipePane(composer_ledger, cli, text)

    result = await _send(
        pane,
        composer_read,
        turn_settled=lambda: False,
        observe_interrupt=(lambda: True) if confirmed else None,
    )

    assert result[0] is True, result
    assert pane.keys[0] == "escape"
    assert pane.composer == ""
    assert pane.submitted == ["/compact"]
    assert pane.typed == ["/compact\n"]


class _UnreadablePane(_WipePane):
    """A composer whose frame no reader can classify."""

    def _frame(self) -> str:
        return "  gobby | ~/Projects/gobby…\n✻ Crunching…\n  gobby | ~/Projects/gobby…"


@pytest.mark.asyncio
@pytest.mark.parametrize("cli", ["claude", "codex"])
async def test_wipe_clears_blind_and_compacts_when_no_frame_can_be_read(
    composer_ledger: ComposerLedger, cli: str
) -> None:
    """The handoff owns the composer: an unreadable frame gets the blind wipe and the command."""
    composer_ledger.record_spawn(_TARGET, "")
    _operator_draft(composer_ledger, "operator draft")
    pane = _UnreadablePane(composer_ledger, cli, "operator draft")

    result = await _send(pane, _CODEX_READ if cli == "codex" else _CLAUDE_READ)

    assert result[0] is True, result
    assert pane.composer == ""
    assert pane.submitted == ["/compact"]
    assert pane.typed == ["/compact\n"]


@pytest.mark.asyncio
@_CLIS
async def test_a_draft_longer_than_the_wipe_bound_on_one_side_survives(
    composer_ledger: ComposerLedger, cli: str, composer_read: ComposerReader
) -> None:
    """The stated limit of a blind clear: lines beyond the bound on one side of the cursor.

    Each backspace and ctrl_u pair removes one logical line left of the cursor, so the
    first ``overflow`` lines go out with the command, and the delivery stays pending its
    provider boundary rather than being reported delivered.
    """
    overflow = 3
    composer_ledger.record_spawn(_TARGET, "")
    draft = "\n".join(["xy"] * (_WIPE_PAIRS + overflow))
    pane = _UnreadablePane(composer_ledger, cli, draft)

    result = await _send(pane, composer_read)

    assert result == (True, None, True, {"interrupted": False, "submit_unverified": True})
    assert pane.typed == ["/compact\n"]
    assert pane.submitted == []
    assert pane.dirty == ["xy\n" * overflow + "/compact"]


@pytest.mark.asyncio
@_CLIS
async def test_wipe_clears_a_line_of_any_length_on_each_side_of_the_cursor(
    composer_ledger: ComposerLedger, cli: str, composer_read: ComposerReader
) -> None:
    """A line kill removes a whole line however long, as the 0.171.0 probe showed.

    The draft mirrors that probe: a pasted 1,555-character first line, the cursor in
    the middle of line 2, a slash line and a last line.
    """
    draft = "p" * 1555 + "\nsecond line of the draft\n/slashline MARK-S\nlast line"
    composer_ledger.record_spawn(_TARGET, "")
    _operator_draft(composer_ledger, draft)
    pane = _WipePane(composer_ledger, cli, draft, cursor=1555 + len("\nsecond li"))

    result = await _send(pane, composer_read)

    assert result[0] is True, result
    assert pane.composer == ""
    assert pane.submitted == ["/compact"]
    assert pane.dirty == []


class _UnboundKillsPane(_WipePane):
    """A seat whose keymap leaves ctrl_u and ctrl_k unbound."""

    kills_bound = False


@pytest.mark.asyncio
@_CLIS
@pytest.mark.parametrize(
    ("right", "submitted", "dirty"),
    [(_WIPE_PAIRS, ["/compact"], []), (_WIPE_PAIRS + 1, [], ["/compactb"])],
    ids=["bound-on-each-side-clears", "one-past-the-bound-survives"],
)
async def test_wipe_without_line_kills_clears_its_pair_count_on_each_side(
    composer_ledger: ComposerLedger,
    cli: str,
    composer_read: ComposerReader,
    right: int,
    submitted: list[str],
    dirty: list[str],
) -> None:
    """With the kills unbound the single-character keys alone clear 128 a side."""
    draft = "a" * _WIPE_PAIRS + "b" * right
    composer_ledger.record_spawn(_TARGET, "")
    pane = _UnboundKillsPane(composer_ledger, cli, draft, cursor=_WIPE_PAIRS)

    await _send(pane, composer_read)

    assert pane.typed == ["/compact\n"]
    assert pane.submitted == submitted
    assert pane.dirty == dirty


class _WrappedStatusPane(_WipePane):
    """An idle Codex pane whose status row wraps to two rows above the footer."""

    def __init__(self, ledger: ComposerLedger, second_row: str) -> None:
        super().__init__(ledger, "codex", "")
        self.second_row = second_row

    def _frame(self) -> str:
        prompt = (
            f"› {self.composer}"
            if self.composer
            else "\x1b[1m›\x1b[0m \x1b[2mAsk Codex to do anything\x1b[0m"
        )
        return (
            f"  Worked for 13s • 2:40 AM\n\n\n{prompt}\n\n"
            "  GPT-6.2-Sol medium · 0.9.0 · Context 63% used · 475K window ·\n"
            f"  {self.second_row}\n"
            "  ← for agents · ? for shortcuts"
        )


@pytest.mark.asyncio
@pytest.mark.parametrize("second_row", ["weekly 97% left", "weekly 97% left · Main [default]"])
async def test_wipe_compacts_an_idle_pane_whatever_its_status_rows_look_like(
    composer_ledger: ComposerLedger, second_row: str
) -> None:
    """No pane read decides the delivery, so a status layout the reader misreads still compacts."""
    composer_ledger.record_spawn(_TARGET, "")
    pane = _WrappedStatusPane(composer_ledger, second_row)

    result = await _send(pane, _CODEX_READ)

    assert result[0] is True, result
    assert pane.submitted == ["/compact"]
    assert pane.typed == ["/compact\n"]


@pytest.mark.asyncio
async def test_wipe_types_the_command_even_when_a_read_still_shows_text(
    composer_ledger: ComposerLedger,
) -> None:
    """Text that survives the wipe gets the command once, left pending its boundary.

    The leftover text goes out with the command, and the empty frame after that submit
    proves nothing about the wipe, so the delivery is never reported confirmed.
    """
    composer_ledger.record_spawn(_TARGET, "")
    _operator_draft(composer_ledger, "sticky")
    pane = _StickyPane(composer_ledger, "claude", "sticky")

    result = await _send(pane, _CLAUDE_READ)

    assert result == (True, None, True, {"interrupted": False, "submit_unverified": True})
    assert pane.typed == ["/compact\n"]
    assert pane.submitted == []
    assert pane.dirty == ["sticky/compact"]


class _StaleEmptyPane(_WipePane):
    """A Codex pane whose frame still shows the empty placeholder over a real draft."""

    def _frame(self) -> str:
        return (
            "done\n\x1b[1m›\x1b[0m \x1b[2mAsk Codex to do anything\x1b[0m\n\n"
            "\x1b[2m  GPT-6-Sol xhigh · ~/Projects/gobby · 0.5.0\n"
            "  ← for agents · ? for shortcuts\x1b[0m"
        )


@pytest.mark.asyncio
async def test_codex_wipe_clears_a_draft_a_stale_empty_frame_hides_without_reading_it(
    composer_ledger: ComposerLedger,
) -> None:
    """No read is consulted: a stale empty frame over a draft within the bound still clears."""
    draft = "an operator draft the frame has not painted yet " * 12
    assert len(draft) > 264
    assert "\n" not in draft
    composer_ledger.record_spawn(_TARGET, "")
    pane = _StaleEmptyPane(composer_ledger, "codex", draft, cursor=len(draft) // 2)

    result = await _send(pane, _CODEX_READ)

    assert result[0] is True, result
    assert "snapshot" not in pane.wipe_window()
    assert pane.submitted == ["/compact"]
    assert pane.dirty == []
    assert pane.typed == ["/compact\n"]


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("draft", "cursor"),
    [
        ("fix the failing test", 0),
        ("first line of the draft\nsecond line here\nthird", len("first line of the draft\nsec")),
    ],
    ids=["one-line-cursor-at-start", "multi-line-cursor-in-the-middle"],
)
async def test_codex_wipe_clears_a_short_draft_wherever_its_cursor_is(
    composer_ledger: ComposerLedger, draft: str, cursor: int
) -> None:
    """The kills and single-character keys work on both sides of the cursor, so any draft clears."""
    composer_ledger.record_spawn(_TARGET, "")
    _operator_draft(composer_ledger, draft)
    pane = _WipePane(composer_ledger, "codex", draft, cursor=cursor)

    result = await _send(pane, _CODEX_READ)

    assert result[0] is True, result
    assert pane.composer == ""
    assert pane.submitted == ["/compact"]
    assert pane.dirty == []
    assert pane.typed == ["/compact\n"]


@pytest.mark.asyncio
@_CLIS
async def test_wipe_is_one_blind_pass_of_forward_then_backward_line_kill_pairs_on_every_cli(
    composer_ledger: ComposerLedger, cli: str, composer_read: ComposerReader
) -> None:
    """Every CLI gets the same keys, and no frame is read while they are sent."""
    composer_ledger.record_spawn(_TARGET, "")
    _operator_draft(composer_ledger, "operator draft")
    pane = _WipePane(composer_ledger, cli, "operator draft")

    await _send(pane, composer_read)

    assert pane.wipe_window() == _WIPE
    assert "snapshot" not in pane.wipe_window()
    assert "ctrl_c" not in pane.keys


@pytest.mark.asyncio
@_CLIS
async def test_a_wiped_delivery_is_pending_its_boundary_even_when_every_frame_reads_empty(
    composer_ledger: ComposerLedger, cli: str, composer_read: ComposerReader
) -> None:
    """Only the provider's compact boundary confirms a delivery that needed a wipe."""
    composer_ledger.record_spawn(_TARGET, "")
    pane = _WipePane(composer_ledger, cli, "")

    result = await _send(pane, composer_read)

    assert result == (True, None, True, {"interrupted": False, "submit_unverified": True})
    assert pane.submitted == ["/compact"]


class _DeadKeyPane(_WipePane):
    """A pane whose key writes fail."""

    async def send_key(self, key: str) -> tuple[bool, str | None]:
        return False, "pane write failed"


@pytest.mark.asyncio
async def test_wipe_fails_the_delivery_only_when_a_key_cannot_be_written(
    composer_ledger: ComposerLedger,
) -> None:
    composer_ledger.record_spawn(_TARGET, "")
    _operator_draft(composer_ledger, "operator draft")
    pane = _DeadKeyPane(composer_ledger, "claude", "operator draft")

    result = await _send(pane, _CLAUDE_READ)

    assert result[0] is False
    assert result[3] is not None
    assert result[3]["error_code"] == "composer_not_clean"
    assert pane.typed == []


@pytest.mark.asyncio
@pytest.mark.parametrize("held", [False, True])
async def test_staged_compact_wipes_a_draft_but_never_retypes_held_guidance(
    composer_ledger: ComposerLedger,
    held: bool,
) -> None:
    command = (
        "/compact Gobby saved a structured handoff. Skip the recap. Keep only essential user "
        "instructions, active holds and unsaved state. If the handoff is unavailable, stay paused."
    )
    composer_ledger.record_spawn(_TARGET, "")
    if held:
        composer_ledger.observe_write(_TARGET, origin="daemon", kind="text", payload=command)
    else:
        _operator_draft(composer_ledger, "operator draft")
    pane = _WipePane(composer_ledger, "claude", command if held else "operator draft")
    pane.expected_command = command
    session_manager = MagicMock()
    session_manager.get.return_value = SimpleNamespace(id="session-1", source="claude")

    with (
        patch(f"{_DELIVERY}._resolve_pane_io", return_value=(pane, None)),
        patch(f"{_DELIVERY}.recorded_seat_left", return_value=False),
        patch(f"{_DELIVERY}._interrupt_observer", return_value=(None, None)),
        patch(f"{_DELIVERY}._turn_settled_observer", return_value=lambda: True),
        patch(f"{_DELIVERY}.composer_reader", return_value=_CLAUDE_READ),
        patch(f"{_DELIVERY}.mark_handoff_compact_continuation_pending", return_value=True),
        patch(f"{_DELIVERY}.clear_handoff_compact_continuation_pending", return_value=True),
        patch(f"{_DELIVERY}._wait_for_compact_boundary", AsyncMock(return_value=None)),
        patch(f"{_DELIVERY}.clear_queued_context"),
        patch(f"{_COMPACTION}._SUBMIT_VERIFY_SETTLE_SECONDS", 0.0),
        patch(f"{_COMPACTION}._COMPACTION_CONFIRM_SETTLE_SECONDS", 0.0),
        patch(f"{_COMPACTION}._COMPACTION_REJECTION_SETTLE_SECONDS", 0.0),
    ):
        result = await deliver_staged_compact_handoff(
            "session-1",
            "a" * 32,
            "handoff-1",
            session_manager=session_manager,
            db=MagicMock(),
            agent_run_manager=MagicMock(),
        )

    # The boundary wait is stubbed, so no receipt is written; only a refusal sets a code.
    assert "error_code" not in result, result
    assert result["compacted"] is False
    assert pane.composer == ""
    assert pane.submitted == [command]
    assert pane.typed == ([] if held else [f"{command}\n"])
    assert not pane.dirty
    if held:
        assert pane.keys == ["enter"]
