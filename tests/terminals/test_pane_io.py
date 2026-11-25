"""PaneIO adapters over the native terminal runtime, the composer drain, and
the verified-submit ladder every daemon-driven injection presses Enter through."""

from __future__ import annotations

import logging
from typing import Any, Literal, cast
from unittest.mock import AsyncMock

import pytest

from gobby.agents.detection.matcher import CompiledManifest, compile_manifest
from gobby.agents.idle_detector import ComposerRead, IdleDetector
from gobby.terminals.composer import composer_clear_sequence
from gobby.terminals.composer_ledger import ComposerLedger
from gobby.terminals.key_bytes import encode_named_key, normalize_named_key
from gobby.terminals.native_runtime import (
    NativeBatchFailure,
    NativeBatchResult,
    NativeTerminalRuntime,
)
from gobby.terminals.pane_io import (
    ENTER_DELIVERY_UNCONFIRMED_ERROR_CODE,
    SUBMIT_UNVERIFIED_ERROR_CODE,
    TEXT_NOT_SUBMITTED_ERROR_CODE,
    WIPE_PAIRS,
    DrainResult,
    PaneIO,
    RuntimePaneIO,
    SubmitResult,
    clear_composer,
    submit_text,
    wipe_composer,
)
from gobby.terminals.runtime import (
    Delivered,
    IndeterminateWrite,
    SnapshotMode,
    SnapshotResult,
    TerminalRuntime,
    TerminalWriteError,
)


@pytest.mark.parametrize(
    ("value", "expected"),
    [
        ("Enter", "enter"),
        ("CTRL_U", "ctrl_u"),
        ("Insert", "insert"),
        ("C-u", None),
        ("BSpace", None),
        ("DC", None),
    ],
)
def test_named_key_normalization_uses_native_vocabulary(value: str, expected: str | None) -> None:
    assert normalize_named_key(value) == expected


def test_the_insert_key_encodes_as_its_fixed_escape_sequence() -> None:
    insert = normalize_named_key("insert")

    assert insert is not None
    assert encode_named_key(insert) == b"\x1b[2~"
    assert encode_named_key(insert, cursor_app=True, keypad_app=True) == b"\x1b[2~"


class _FakeRuntime:
    def __init__(self, *, key_outcome: Any = None, text_outcome: Any = None) -> None:
        self.keys: list[str] = []
        self.texts: list[tuple[str, bool]] = []
        self.key_outcome = key_outcome if key_outcome is not None else Delivered()
        self.text_outcome = text_outcome if text_outcome is not None else Delivered()
        self.snapshot_text: str | None = "> "
        self.snapshot_modes: list[SnapshotMode] = []

    async def write_key(self, terminal: Any, key: str) -> Any:
        self.keys.append(key)
        if isinstance(self.key_outcome, Exception):
            raise self.key_outcome
        return self.key_outcome

    async def write_text(self, terminal: Any, text: str, *, submit: bool) -> Any:
        self.texts.append((text, submit))
        if isinstance(self.text_outcome, Exception):
            raise self.text_outcome
        return self.text_outcome

    async def snapshot(
        self, terminal: Any, lines: int, *, mode: SnapshotMode = "text"
    ) -> SnapshotResult:
        self.snapshot_modes.append(mode)
        if self.snapshot_text is None:
            raise RuntimeError("no snapshot")
        return SnapshotResult(
            text=self.snapshot_text, truncated=False, dropped_bytes=None, total_bytes=None
        )


class _Terminal:
    id = "term-1"
    backend = "native"


@pytest.mark.asyncio
async def test_runtime_pane_sends_named_keys_and_unsubmitted_text() -> None:
    runtime = _FakeRuntime()
    pane = RuntimePaneIO(cast(TerminalRuntime, runtime), _Terminal())

    assert pane.backend == "native"
    assert pane.target == "term-1"
    assert await pane.send_key("ctrl_l") == (True, None)
    assert await pane.type_text("/clear") == (True, None)
    assert runtime.keys == ["ctrl_l"]
    assert runtime.texts == [("/clear", False)]
    assert await pane.snapshot(1) == "> "
    assert await pane.snapshot(1, mode="ansi") == "> "
    assert runtime.snapshot_modes == ["text", "ansi"]


@pytest.mark.asyncio
async def test_runtime_pane_submits_text_ending_in_a_newline() -> None:
    runtime = _FakeRuntime()
    pane = RuntimePaneIO(cast(TerminalRuntime, runtime), _Terminal())

    assert await pane.type_text("Call get_handoff()\n") == (True, None)
    assert runtime.texts == [("Call get_handoff()", True)]


@pytest.mark.asyncio
async def test_runtime_pane_reports_indeterminate_and_typed_failures() -> None:
    indeterminate = RuntimePaneIO(
        cast(TerminalRuntime, _FakeRuntime(key_outcome=IndeterminateWrite("lost"))), _Terminal()
    )
    ok, reason = await indeterminate.send_key("escape")
    assert ok is False
    assert reason is not None and "indeterminate" in reason and "lost" in reason

    failed = RuntimePaneIO(
        cast(TerminalRuntime, _FakeRuntime(text_outcome=TerminalWriteError(stage="partial"))),
        _Terminal(),
    )
    ok, reason = await failed.type_text("/clear")
    assert ok is False
    assert reason == "native text write failed (partial)"


@pytest.mark.parametrize("code", ["write_queue_unavailable", "terminal_not_running"])
@pytest.mark.asyncio
async def test_native_dropped_compact_is_reported_undelivered(
    monkeypatch: pytest.MonkeyPatch, code: str
) -> None:
    runtime = NativeTerminalRuntime(cast(Any, object()))
    unchecked_text = AsyncMock(return_value=Delivered())
    unchecked_key = AsyncMock(return_value=Delivered())
    batch = AsyncMock(
        return_value=[NativeBatchResult("pane-input", NativeBatchFailure("none", code, code))]
    )
    monkeypatch.setattr(runtime, "write_text", unchecked_text)
    monkeypatch.setattr(runtime, "write_key", unchecked_key)
    monkeypatch.setattr(runtime, "write_batch", batch)
    pane = RuntimePaneIO(runtime, _Terminal())
    monkeypatch.setattr(pane, "snapshot", AsyncMock(return_value="empty composer"))

    result = await submit_text(
        pane,
        "/compact",
        "session-1",
        label="/compact",
        cli_source="codex",
        composer_read=lambda _output: ComposerRead("empty"),
        verify_seconds=0,
    )

    assert result.ok is False
    assert code in (result.reason or "")
    unchecked_key.assert_not_awaited()


@pytest.mark.asyncio
async def test_native_indeterminate_compact_write_keeps_boundary_confirmation(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    runtime = NativeTerminalRuntime(cast(Any, object()))
    batch = AsyncMock(
        return_value=[NativeBatchResult("pane-input", IndeterminateWrite("reply lost"))]
    )
    monkeypatch.setattr(runtime, "write_batch", batch)
    pane = RuntimePaneIO(runtime, _Terminal())
    monkeypatch.setattr(pane, "snapshot", AsyncMock(return_value="empty composer"))

    result = await submit_text(
        pane,
        "/compact",
        "session-1",
        label="/compact",
        cli_source="codex",
        composer_read=lambda _output: ComposerRead("empty"),
        verify_seconds=0,
    )

    assert result.ok is False
    assert result.error_code == ENTER_DELIVERY_UNCONFIRMED_ERROR_CODE
    assert batch.await_count == 1


@pytest.mark.parametrize("enter_state", ["delivered", "dropped", "indeterminate"])
@pytest.mark.asyncio
async def test_native_submit_preserves_followup_enter_outcome(
    monkeypatch: pytest.MonkeyPatch,
    enter_state: Literal["delivered", "dropped", "indeterminate"],
) -> None:
    runtime = NativeTerminalRuntime(cast(Any, object()))
    delivered = NativeBatchResult("pane-input", Delivered())
    enter_outcome = (
        NativeBatchResult(
            "pane-input",
            IndeterminateWrite("reply lost")
            if enter_state == "indeterminate"
            else NativeBatchFailure("none", "write_queue_unavailable", "queue full"),
        )
        if enter_state != "delivered"
        else delivered
    )
    batch = AsyncMock(side_effect=[[delivered], [enter_outcome]])
    monkeypatch.setattr(runtime, "write_batch", batch)
    pane = RuntimePaneIO(runtime, _Terminal())
    monkeypatch.setattr(pane, "snapshot", AsyncMock(return_value="empty composer"))
    monkeypatch.setattr("gobby.terminals.pane_io.SUBMIT_ENTER_GAP_SECONDS", 0)

    result = await submit_text(
        pane,
        "/compact",
        "session-1",
        label="/compact",
        cli_source="codex",
        composer_read=lambda _output: ComposerRead("empty"),
        verify_seconds=0,
    )

    assert result.ok is (enter_state == "delivered")
    assert result.error_code == (
        None if enter_state == "delivered" else ENTER_DELIVERY_UNCONFIRMED_ERROR_CODE
    )
    assert batch.await_count == 2


@pytest.mark.asyncio
async def test_runtime_pane_snapshot_failure_returns_none() -> None:
    runtime = _FakeRuntime()
    runtime.snapshot_text = None

    assert await RuntimePaneIO(cast(TerminalRuntime, runtime), _Terminal()).snapshot(3) is None


class _RecordingPane:
    """PaneIO fake that records keys and counts snapshots."""

    backend = "fake"
    target = "pane"

    def __init__(self, *, fail_key: str | None = None) -> None:
        self.fail_key = fail_key
        self.keys: list[str] = []
        self.snapshots = 0

    async def send_key(self, key: str) -> tuple[bool, str | None]:
        self.keys.append(key)
        if key == self.fail_key:
            return False, f"{key} failed"
        return True, None

    async def type_text(self, text: str) -> tuple[bool, str | None]:
        return True, None

    async def snapshot(self, lines: int = 12, *, mode: SnapshotMode = "text") -> str | None:
        self.snapshots += 1
        return "> "


@pytest.mark.asyncio
async def test_clear_composer_without_a_reader_drains_blind_and_records_it(
    composer_ledger: ComposerLedger,
) -> None:
    pane = _RecordingPane()
    composer_ledger.record_spawn(pane.target, "")
    composer_ledger.observe_write(pane.target, origin="daemon", kind="key", payload="escape")

    assert await clear_composer(pane, "grok") == DrainResult(True)
    assert pane.keys == list(composer_clear_sequence("grok"))
    assert pane.snapshots == 0
    assert composer_ledger.read(pane.target).state == "empty"


@pytest.mark.asyncio
async def test_clear_composer_stops_at_the_first_failed_key(
    composer_ledger: ComposerLedger,
) -> None:
    pane = _RecordingPane(fail_key="ctrl_k")
    composer_ledger.record_spawn(pane.target, "")
    composer_ledger.observe_write(pane.target, origin="daemon", kind="text", payload="go")

    assert await clear_composer(pane, "claude") == DrainResult(False, "ctrl_k failed")
    assert pane.keys == ["backspace", "backspace", "ctrl_u", "ctrl_k"]
    assert composer_ledger.read(pane.target).state == "held"


class _CodexComposerPane:
    """A Codex composer whose cursor rests at the end of the text.

    A backspace removes the character before the cursor and ctrl_u kills back to the
    start of the logical line (Codex 0.171.0 keymap.rs); delete and ctrl_k have nothing
    after the cursor to remove. With ``vim_normal`` the composer is in Vim Normal mode:
    all four erase keys do nothing until an ``insert`` key returns it to Insert mode,
    while typed text is still inserted.
    """

    backend = "fake"
    target = "codex-pane"

    def __init__(
        self, ledger: ComposerLedger, *, frame: str | None = None, vim_normal: bool = False
    ) -> None:
        self.ledger = ledger
        self.text = ""
        self.frame = frame
        self.vim_normal = vim_normal
        self.keys: list[str] = []
        ledger.record_spawn(self.target, "")

    async def send_key(self, key: str) -> tuple[bool, str | None]:
        self.ledger.observe_write(self.target, origin="daemon", kind="key", payload=key)
        self.keys.append(key)
        if key == "insert":
            self.vim_normal = False
        elif self.vim_normal:
            return True, None
        elif key == "backspace":
            self.text = self.text[:-1]
        elif key == "ctrl_u":
            self.text = self.text[: self.text.rfind("\n") + 1]
        return True, None

    async def type_text(self, text: str) -> tuple[bool, str | None]:
        self.ledger.observe_write(self.target, origin="daemon", kind="text", payload=text)
        self.text += text
        return True, None

    async def snapshot(self, lines: int = 12, *, mode: SnapshotMode = "text") -> str | None:
        return self.text if self.frame is None else self.frame


def _codex_read(snapshot: str | None) -> ComposerRead:
    if snapshot == "unclassifiable":
        return ComposerRead("unknown")
    line = " ".join((snapshot or "").split())
    return ComposerRead("draft", line) if line else ComposerRead("empty")


_WRAPPED_PROMPT = (
    "Call get_handoff() on gobby-sessions, follow the returned handoff,\n"
    "then continue. The previous set_handoff succeeded and compacted this\n"
    "session even if the transcript shows that call as cancelled.\n"
)


@pytest.mark.asyncio
@pytest.mark.parametrize("held", ["/compact\n", _WRAPPED_PROMPT])
async def test_clear_composer_sizes_the_drain_to_held_codex_text(
    composer_ledger: ComposerLedger, held: str
) -> None:
    pane = _CodexComposerPane(composer_ledger)
    await pane.type_text(held)

    result = await clear_composer(pane, "codex", _codex_read, verify_seconds=0)

    assert result == DrainResult(True, verdict="left")
    assert pane.text == ""
    assert pane.keys == ["backspace"] * len(held) + list(composer_clear_sequence("codex"))
    assert composer_ledger.read(pane.target).state == "empty"


@pytest.mark.asyncio
async def test_clear_composer_refuses_a_draft_left_by_an_unsized_drain(
    composer_ledger: ComposerLedger,
) -> None:
    # An interrupt makes the held length unknown; the standard pass's eight
    # backspaces leave most of a Codex prompt, and that positive draft refuses.
    pane = _CodexComposerPane(composer_ledger)
    await pane.type_text(_WRAPPED_PROMPT)
    await pane.send_key("escape")

    result = await clear_composer(pane, "codex", _codex_read, verify_seconds=0)

    assert result == DrainResult(False, "the composer still shows a draft after the drain", "held")
    assert pane.text == _WRAPPED_PROMPT[: -composer_clear_sequence("codex").count("backspace")]
    assert composer_ledger.read(pane.target).state == "held"


@pytest.mark.asyncio
async def test_clear_composer_records_an_unsized_drain_on_an_unclassifiable_frame(
    composer_ledger: ComposerLedger,
) -> None:
    # The gobby#15866 stall: an unknown frame after the drain proceeds; only a
    # positive draft refuses.
    pane = _CodexComposerPane(composer_ledger, frame="unclassifiable")
    await pane.type_text("/compact\n")
    await pane.send_key("escape")

    result = await clear_composer(pane, "codex", _codex_read, verify_seconds=0)

    assert result == DrainResult(True, verdict="unreadable")
    assert composer_ledger.read(pane.target).state == "empty"


_WIPE_KEYS = ["insert"] + ["delete", "ctrl_k"] * WIPE_PAIRS + ["backspace", "ctrl_u"] * WIPE_PAIRS


@pytest.mark.asyncio
async def test_wipe_composer_sends_insert_first_then_the_erase_pairs(
    composer_ledger: ComposerLedger,
) -> None:
    pane = _RecordingPane()
    composer_ledger.record_spawn(pane.target, "")

    assert await wipe_composer(pane) == DrainResult(True)
    assert pane.keys[0] == "insert"
    assert pane.keys == _WIPE_KEYS
    assert pane.snapshots == 0


@pytest.mark.asyncio
@pytest.mark.parametrize("vim_normal", [False, True], ids=["ordinary-editor", "vim-normal"])
async def test_wipe_composer_empties_a_codex_draft_in_either_editor_mode(
    composer_ledger: ComposerLedger, vim_normal: bool
) -> None:
    # Codex Vim Normal mode ignores delete, ctrl_k, backspace and ctrl_u; the leading
    # insert key returns the composer to Insert mode so the erase pairs take effect.
    pane = _CodexComposerPane(composer_ledger, vim_normal=vim_normal)
    pane.text = "inert draft alpha beta\nsecond line"

    assert await wipe_composer(pane) == DrainResult(True)
    assert pane.text == ""
    assert pane.vim_normal is False
    assert pane.keys == _WIPE_KEYS
    assert composer_ledger.read(pane.target).state == "empty"


#: Longer than COMPOSER_MATCH_CHARS, so a held draft matches on its first row only.
_TEXT = "Call get_handoff() on gobby-sessions, then continue."


class _ScriptedPane:
    """PaneIO fake whose composer reads follow a script, one entry per probe.

    The first entry is the read ``submit_text`` takes before it types. The last
    entry repeats, so a one-entry script is a composer that never changes.
    """

    backend = "fake"
    target = "pane"

    def __init__(self, reads: list[ComposerRead]) -> None:
        self._reads = reads
        self.probes = 0
        self.keys: list[str] = []
        self.typed: list[str] = []

    async def send_key(self, key: str) -> tuple[bool, str | None]:
        self.keys.append(key)
        return True, None

    async def type_text(self, text: str) -> tuple[bool, str | None]:
        self.typed.append(text)
        return True, None

    async def snapshot(self, lines: int = 12, *, mode: SnapshotMode = "text") -> str | None:
        return None

    def read(self, _snapshot: str | None) -> ComposerRead:
        read = self._reads[min(self.probes, len(self._reads) - 1)]
        self.probes += 1
        return read


class _UnreadableDraftRegistry:
    def __init__(self) -> None:
        self.manifest = compile_manifest(
            """
id = "test"
version = "1"
engine = 1

[[rules]]
id = "composer_draft"
state = "idle"
priority = 1
region = "composer"
line_regex = ["wrapped draft is present"]
"""
        )

    def for_provider(self, provider_id: str) -> CompiledManifest | None:
        return self.manifest if provider_id == "test" else None


async def _submit(
    pane: _ScriptedPane,
    monkeypatch: pytest.MonkeyPatch,
    *,
    verify_seconds: float = 0.0,
    text: str = _TEXT,
) -> SubmitResult:
    async def no_sleep(_seconds: float) -> None:
        return None

    monkeypatch.setattr("gobby.terminals.pane_io.SUBMIT_ENTER_GAP_SECONDS", 0.0)
    monkeypatch.setattr("gobby.terminals.pane_io.asyncio.sleep", no_sleep)
    return await submit_text(
        cast(PaneIO, pane),
        text,
        "session-1",
        label="the prompt",
        cli_source="claude",
        composer_read=pane.read,
        verify_seconds=verify_seconds,
    )


@pytest.mark.asyncio
async def test_the_write_and_a_delayed_enter_submit_and_an_empty_composer_proves_it(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """One write carries the text and its newline; the Enter is its own read after it.

    The composer is read only after the Enter: a read taken right after the write is
    ``empty`` before the CLI has rendered the write, and trusting it is what stranded
    three live pull prompts.
    """
    pane = _ScriptedPane([ComposerRead("empty")])

    assert (await _submit(pane, monkeypatch)).ok is True
    assert pane.typed == [f"{_TEXT}\n"]
    assert pane.keys == ["enter"]
    assert pane.probes == 2


@pytest.mark.asyncio
async def test_a_repaint_after_enter_is_polled_until_the_composer_settles(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    pane = _ScriptedPane([ComposerRead("empty"), ComposerRead("unknown"), ComposerRead("empty")])

    assert (await _submit(pane, monkeypatch, verify_seconds=1.0)).ok is True
    assert pane.typed == [f"{_TEXT}\n"]
    assert pane.keys == ["enter"]


@pytest.mark.asyncio
async def test_stale_empty_frame_does_not_hide_a_held_command(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    pane = _ScriptedPane(
        [ComposerRead("empty"), ComposerRead("empty"), ComposerRead("draft", _TEXT)]
    )

    result = await _submit(pane, monkeypatch, verify_seconds=0.02)

    assert result.ok is False
    assert pane.keys.count("enter") > 1


@pytest.mark.asyncio
async def test_unreadable_composer_after_enter_is_unverified_not_submitted(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """No frame after the Enter is no evidence either way (#23188).

    The write and the key were both delivered, so nothing is retyped or re-entered,
    but an unread composer is never reported as a confirmed submit.
    """
    pane = _ScriptedPane([ComposerRead("unknown")])

    result = await _submit(pane, monkeypatch)

    assert result.ok is False
    assert result.error_code == "submit_unverified"
    assert pane.typed == [f"{_TEXT}\n"]
    assert pane.keys == ["enter"]


@pytest.mark.asyncio
async def test_no_composer_reader_is_unverified_not_submitted(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A provider without a composer reader is the same unknown, never a confirmed submit."""
    pane = _ScriptedPane([ComposerRead("empty")])

    async def no_sleep(_seconds: float) -> None:
        return None

    monkeypatch.setattr("gobby.terminals.pane_io.SUBMIT_ENTER_GAP_SECONDS", 0.0)
    monkeypatch.setattr("gobby.terminals.pane_io.asyncio.sleep", no_sleep)
    result = await submit_text(
        cast(PaneIO, pane),
        _TEXT,
        "session-1",
        label="the prompt",
        cli_source="grok",
        composer_read=None,
    )

    assert result.ok is False
    assert result.error_code == "submit_unverified"
    assert result.reason == (
        "the prompt was written and Enter sent, but grok has no composer reader "
        "to verify the text arrived"
    )
    assert pane.typed == [f"{_TEXT}\n"]
    assert pane.keys == ["enter"]
    assert pane.probes == 0


@pytest.mark.asyncio
async def test_unreadable_draft_is_not_reported_submitted(
    monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    detector = IdleDetector(_UnreadableDraftRegistry(), "test")
    frame = "\n".join(("────────", "wrapped draft is present", "────────"))

    with caplog.at_level(logging.WARNING, logger="gobby.agents.idle_detector"):
        unreadable_draft = detector.composer_read(frame)
        detector.composer_read(frame)

    pane = _ScriptedPane([ComposerRead("empty"), unreadable_draft])
    monkeypatch.setattr("gobby.terminals.pane_io.SUBMIT_HELD_RETRY_SECONDS", 0.02)
    result = await _submit(pane, monkeypatch, verify_seconds=0.01)

    assert unreadable_draft.state == "draft"
    assert unreadable_draft.line is None
    assert result.ok is False
    assert result.error_code == TEXT_NOT_SUBMITTED_ERROR_CODE
    assert pane.typed == [f"{_TEXT}\n"]
    assert pane.keys == ["enter", "enter"]
    matching_warnings = [
        record
        for record in caplog.records
        if "test" in record.getMessage() and "frame" in record.getMessage()
    ]
    assert len(matching_warnings) == 1


@pytest.mark.asyncio
async def test_held_draft_is_submitted_by_a_second_enter(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    pane = _ScriptedPane(
        [ComposerRead("empty"), ComposerRead("draft", _TEXT), ComposerRead("empty")]
    )

    assert (await _submit(pane, monkeypatch)).ok is True
    assert pane.typed == [f"{_TEXT}\n"]
    assert pane.keys == ["enter", "enter"]


@pytest.mark.asyncio
async def test_held_retry_logs_at_debug_and_exhaustion_still_fails(
    monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
) -> None:
    pane = _ScriptedPane([ComposerRead("empty"), ComposerRead("draft", _TEXT)])
    monkeypatch.setattr("gobby.terminals.pane_io.SUBMIT_HELD_RETRY_SECONDS", 0.02)

    with caplog.at_level(logging.DEBUG, logger="gobby.terminals.pane_io"):
        result = await _submit(pane, monkeypatch, verify_seconds=0.01)

    assert result.ok is False
    assert result.error_code == TEXT_NOT_SUBMITTED_ERROR_CODE
    assert pane.typed == [f"{_TEXT}\n"]
    assert pane.keys == ["enter", "enter"]
    records = [record for record in caplog.records if "re-sending Enter" in record.getMessage()]
    assert len(records) == 1
    assert records[0].levelno == logging.DEBUG


@pytest.mark.asyncio
async def test_an_unreadable_composer_after_a_held_read_is_unverified(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    pane = _ScriptedPane(
        [ComposerRead("empty"), ComposerRead("draft", _TEXT), ComposerRead("unknown")]
    )

    result = await _submit(pane, monkeypatch)

    assert result.ok is False
    assert result.error_code == "submit_unverified"
    assert pane.typed == [f"{_TEXT}\n"]
    assert pane.keys == ["enter", "enter"]


#: A wake that was typed but never submitted, as a stuck seat shows it (#23730).
_STUCK_DRAFT = "[Gobby] Check messages"


@pytest.mark.asyncio
@pytest.mark.parametrize("before", [ComposerRead("empty"), ComposerRead("unknown")])
async def test_a_missed_existing_draft_cannot_prove_submission(
    monkeypatch: pytest.MonkeyPatch,
    before: ComposerRead,
) -> None:
    """A stale pre-write frame hides the draft that still holds after Enter."""
    pane = _ScriptedPane([before, ComposerRead("draft", _STUCK_DRAFT)])

    result = await _submit(pane, monkeypatch)

    assert result.ok is False
    assert result.error_code == SUBMIT_UNVERIFIED_ERROR_CODE
    assert result.reason is not None and "different draft" in result.reason
    assert pane.typed == [f"{_TEXT}\n"]
    assert pane.keys == ["enter"]


@pytest.mark.asyncio
async def test_a_changed_draft_is_unverified_without_submitting_it_again(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Different text can be a fresh operator draft, so never retry its Enter."""
    pane = _ScriptedPane([ComposerRead("draft", _STUCK_DRAFT), ComposerRead("draft", "new draft")])

    result = await _submit(pane, monkeypatch)

    assert result.ok is False
    assert result.error_code == SUBMIT_UNVERIFIED_ERROR_CODE
    assert pane.typed == [f"{_TEXT}\n"]
    assert pane.keys == ["enter"]


@pytest.mark.asyncio
async def test_an_ignored_enter_under_an_existing_draft_is_not_reported_submitted(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """``gclient send-keys REF " " --enter`` on a seat whose composer already holds a draft.

    The typed text lands behind the draft, so after an ignored Enter the composer
    still starts with the draft, not with the text. Matching on the text alone read
    that as ``left`` and reported a submit that never happened.
    """
    pane = _ScriptedPane([ComposerRead("draft", _STUCK_DRAFT)])
    monkeypatch.setattr("gobby.terminals.pane_io.SUBMIT_HELD_RETRY_SECONDS", 0.02)

    result = await _submit(pane, monkeypatch, verify_seconds=0.01, text=" ")

    assert result.ok is False
    assert result.error_code == TEXT_NOT_SUBMITTED_ERROR_CODE
    assert pane.typed == [" \n"]
    assert pane.keys == ["enter", "enter"]


@pytest.mark.asyncio
async def test_an_existing_draft_that_leaves_on_enter_is_submitted(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    pane = _ScriptedPane([ComposerRead("draft", _STUCK_DRAFT), ComposerRead("empty")])

    result = await _submit(pane, monkeypatch, text=" ")

    assert result.ok is True
    assert pane.typed == [" \n"]
    assert pane.keys == ["enter"]


@pytest.mark.asyncio
async def test_trailing_whitespace_in_the_text_does_not_hide_a_held_command(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """The composer read trims its line, so the held match must trim the text too."""
    pane = _ScriptedPane([ComposerRead("empty"), ComposerRead("draft", "/compact")])
    monkeypatch.setattr("gobby.terminals.pane_io.SUBMIT_HELD_RETRY_SECONDS", 0.02)

    result = await _submit(pane, monkeypatch, verify_seconds=0.01, text="/compact ")

    assert result.ok is False
    assert result.error_code == TEXT_NOT_SUBMITTED_ERROR_CODE
    assert pane.keys == ["enter", "enter"]
