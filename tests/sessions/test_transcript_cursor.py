"""Claude and Grok transcript interrupt observation and the per-CLI observer factory."""

from __future__ import annotations

import contextlib
import json
import os
import threading
from datetime import UTC, datetime
from pathlib import Path
from unittest.mock import patch

import pytest

from gobby.sessions.transcript_cursor import (
    ClaudeTranscriptCursor,
    CodexRolloutCursor,
    GrokEventsCursor,
    TranscriptObservationError,
    build_interrupt_observer,
    build_turn_settled_observer,
    codex_compact_boundary_between,
)

REJECTED_TOOL_RECORD = (
    json.dumps(
        {
            "type": "user",
            "toolDenialKind": "user-rejected",
            "message": {
                "role": "user",
                "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": "toolu_1",
                        "is_error": True,
                        "content": "The user doesn't want to proceed with this tool use.",
                    }
                ],
            },
        }
    ).encode()
    + b"\n"
)
INTERRUPTED_TEXT_RECORD = (
    json.dumps(
        {
            "type": "user",
            "message": {
                "role": "user",
                "content": [{"type": "text", "text": "[Request interrupted by user]"}],
            },
        }
    ).encode()
    + b"\n"
)
ASSISTANT_RECORD = (
    json.dumps({"type": "assistant", "message": {"role": "assistant", "content": []}}).encode()
    + b"\n"
)
PLAIN_USER_RECORD = (
    json.dumps({"type": "user", "message": {"role": "user", "content": "hello"}}).encode() + b"\n"
)


def _claude_row(record: dict[str, object]) -> bytes:
    return json.dumps(record).encode() + b"\n"


# Claude Code 2.1.292 turn-boundary rows (2026-10-08, #23784): every turn with no Stop
# hook holding it open ends in stop_hook_summary + turn_duration; a blocked Stop writes
# only the summary and the turn continues.
CLAUDE_STOP_SUMMARY_RECORD = _claude_row(
    {"type": "system", "subtype": "stop_hook_summary", "preventedContinuation": False}
)
CLAUDE_TURN_DURATION_RECORD = _claude_row(
    {"type": "system", "subtype": "turn_duration", "durationMs": 14085}
)
CLAUDE_TOOL_RESULT_RECORD = _claude_row(
    {
        "type": "user",
        "message": {
            "role": "user",
            "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": "ok"}],
        },
    }
)
CLAUDE_TRAILING_ROWS = _claude_row({"type": "last-prompt"}) + _claude_row({"type": "attachment"})
# A /loop or cron tick starts its turn with a meta prompt row after the fire record.
CLAUDE_SCHEDULED_TICK_ROWS = (
    _claude_row({"type": "system", "subtype": "scheduled_task_fire", "isMeta": False})
    + _claude_row(
        {
            "type": "user",
            "isMeta": True,
            "message": {"role": "user", "content": "Run your 10-minute monitor check"},
        }
    )
    + _claude_row({"type": "attachment"})
)
# A local slash command such as /model writes these rows without starting a turn.
CLAUDE_LOCAL_COMMAND_ROWS = (
    _claude_row(
        {
            "type": "user",
            "isMeta": True,
            "message": {
                "role": "user",
                "content": "<local-command-caveat>Caveat</local-command-caveat>",
            },
        }
    )
    + _claude_row(
        {
            "type": "user",
            "message": {
                "role": "user",
                "content": "<command-name>/model</command-name>\n<command-message>model</command-message>",
            },
        }
    )
    + _claude_row(
        {
            "type": "user",
            "message": {
                "role": "user",
                "content": "<local-command-stdout>Set model to Opus</local-command-stdout>",
            },
        }
    )
)
# Grok 1.0.30 events.jsonl rows: a Ctrl+C cancel observed on 2026-09-14 (#22358).
GROK_CANCELLED_RECORD = (
    json.dumps(
        {
            "ts": "2026-09-14T16:14:26.305Z",
            "type": "turn_ended",
            "outcome": "cancelled",
            "cancellation_category": "mid_turn_abort",
            "cancellation_context": {"trigger": "ctrl_c"},
        }
    ).encode()
    + b"\n"
)
GROK_COMPLETED_RECORD = (
    json.dumps(
        {"ts": "2026-09-14T16:14:00.000Z", "type": "turn_ended", "outcome": "completed"}
    ).encode()
    + b"\n"
)
GROK_TOOL_CANCELLED_RECORD = (
    json.dumps(
        {"ts": "2026-09-14T16:14:26.305Z", "type": "tool_ended", "outcome": "cancelled"}
    ).encode()
    + b"\n"
)


# Grok 1.0.30 events.jsonl turn start (observed 2026-09-14, fields beyond ``type`` elided).
GROK_STARTED_RECORD = (
    json.dumps(
        {"ts": "2026-09-14T16:13:00.000Z", "type": "turn_started", "turn_number": 3}
    ).encode()
    + b"\n"
)


def _codex_event(payload_type: str) -> bytes:
    return json.dumps({"type": "event_msg", "payload": {"type": payload_type}}).encode() + b"\n"


CODEX_STARTED_RECORD = _codex_event("task_started")
CODEX_COMPLETED_RECORD = _codex_event("task_complete")
CODEX_ABORTED_RECORD = _codex_event("turn_aborted")
CODEX_TOKEN_RECORD = _codex_event("token_count")


@pytest.mark.parametrize("escaped_key", [False, True])
def test_queued_prompt_prefilters_non_candidate_json(tmp_path: Path, escaped_key: bool) -> None:
    timestamp = datetime(2026, 10, 10, tzinfo=UTC)
    typed = _claude_row({"type": "user", "promptSource": "typed"})
    queued = _claude_row(
        {
            "type": "user",
            "promptSource": "queued",
            "promptId": "queued",
            "timestamp": timestamp.isoformat(),
        }
    )
    if escaped_key:
        queued = queued.replace(b"promptSource", b"prompt\\u0053ource")
    assistant = _claude_row({"type": "assistant", "message": {"content": "output"}})
    tool_result = _claude_row({"type": "user", "promptId": "queued", "message": {}})
    transcript = tmp_path / "queued.jsonl"
    transcript.write_bytes(typed + queued + assistant + tool_result)
    cursor = ClaudeTranscriptCursor.at_eof(transcript)
    with patch("gobby.sessions.transcript_cursor.json.loads", wraps=json.loads) as parse:
        assert cursor.latest_queued_prompt() == ("queued", timestamp)
    assert [call.args[0] for call in parse.call_args_list] == [typed.strip(), queued.strip()]


def _append_bytes(path: Path, content: bytes) -> None:
    with path.open("ab") as stream:
        stream.write(content)


@pytest.mark.parametrize("record", [REJECTED_TOOL_RECORD, INTERRUPTED_TEXT_RECORD])
def test_claude_cursor_detects_only_fresh_interrupts(tmp_path: Path, record: bytes) -> None:
    transcript = tmp_path / "session.jsonl"
    transcript.write_bytes(record)
    cursor = ClaudeTranscriptCursor.at_eof(transcript)

    assert cursor.saw_fresh_interrupt() is False
    _append_bytes(transcript, ASSISTANT_RECORD + PLAIN_USER_RECORD)
    assert cursor.saw_fresh_interrupt() is False
    _append_bytes(transcript, record)
    assert cursor.saw_fresh_interrupt() is True
    assert cursor.saw_fresh_interrupt() is False


def test_claude_cursor_ignores_a_historical_partial_line(tmp_path: Path) -> None:
    transcript = tmp_path / "session.jsonl"
    transcript.write_bytes(ASSISTANT_RECORD + REJECTED_TOOL_RECORD[:40])
    cursor = ClaudeTranscriptCursor.at_eof(transcript)

    _append_bytes(transcript, REJECTED_TOOL_RECORD[40:])
    assert cursor.saw_fresh_interrupt() is False
    _append_bytes(transcript, INTERRUPTED_TEXT_RECORD)
    assert cursor.saw_fresh_interrupt() is True


def test_claude_cursor_requires_a_readable_transcript(tmp_path: Path) -> None:
    with pytest.raises(TranscriptObservationError, match="unavailable"):
        ClaudeTranscriptCursor.at_eof(tmp_path / "missing.jsonl")
    with pytest.raises(TranscriptObservationError, match="no transcript path"):
        ClaudeTranscriptCursor.at_eof(None)


def test_grok_cursor_confirms_only_a_fresh_cancelled_turn(tmp_path: Path) -> None:
    events = tmp_path / "events.jsonl"
    events.write_bytes(GROK_CANCELLED_RECORD)
    cursor = GrokEventsCursor.at_eof(events)

    assert cursor.saw_fresh_turn_cancelled() is False
    _append_bytes(events, GROK_COMPLETED_RECORD + GROK_TOOL_CANCELLED_RECORD)
    assert cursor.saw_fresh_turn_cancelled() is False
    _append_bytes(events, GROK_CANCELLED_RECORD)
    assert cursor.saw_fresh_turn_cancelled() is True
    assert cursor.saw_fresh_turn_cancelled() is False


def test_observer_factory_covers_claude_codex_and_grok(tmp_path: Path) -> None:
    transcript = tmp_path / "session.jsonl"
    transcript.write_bytes(b"")

    assert build_interrupt_observer("droid", transcript, session_id="#1") is None
    assert build_interrupt_observer(None, transcript, session_id="#1") is None
    claude = build_interrupt_observer("claude", transcript, session_id="#1")
    codex = build_interrupt_observer("codex", transcript, session_id="#1")
    assert claude is not None and codex is not None

    _append_bytes(transcript, REJECTED_TOOL_RECORD)
    assert claude() is True
    assert codex() is False


def test_grok_observer_reads_events_beside_the_registered_transcript(tmp_path: Path) -> None:
    updates = tmp_path / "updates.jsonl"
    updates.write_bytes(b"")
    with pytest.raises(TranscriptObservationError, match="unavailable"):
        build_interrupt_observer("grok", updates, session_id="#1")
    with pytest.raises(TranscriptObservationError, match="no file name"):
        build_interrupt_observer("grok", "/", session_id="#1")

    events = tmp_path / "events.jsonl"
    events.write_bytes(GROK_COMPLETED_RECORD)
    grok = build_interrupt_observer("grok", updates, session_id="#1")
    assert grok is not None
    assert grok() is False
    _append_bytes(updates, GROK_CANCELLED_RECORD)
    assert grok() is False
    _append_bytes(events, GROK_CANCELLED_RECORD)
    assert grok() is True
    assert grok() is False


def test_observer_factory_fails_closed_then_reports_lost_observation(tmp_path: Path) -> None:
    with pytest.raises(TranscriptObservationError):
        build_interrupt_observer("claude", tmp_path / "missing.jsonl", session_id="#1")

    transcript = tmp_path / "session.jsonl"
    transcript.write_bytes(ASSISTANT_RECORD)
    observer = build_interrupt_observer("claude", transcript, session_id="#1")
    assert observer is not None
    transcript.write_bytes(b"")

    assert observer() is None


# Turn state decides whether the handoff delivery may interrupt at all: a settled
# turn is compacted without an interrupt key, a live one is interrupted first.
def test_grok_cursor_reports_whether_the_last_turn_ended(tmp_path: Path) -> None:
    events = tmp_path / "events.jsonl"
    events.write_bytes(b"")
    cursor = GrokEventsCursor.at_eof(events)

    assert cursor.turn_settled() is None
    _append_bytes(events, GROK_STARTED_RECORD)
    assert cursor.turn_settled() is False
    _append_bytes(events, GROK_TOOL_CANCELLED_RECORD + GROK_COMPLETED_RECORD)
    assert cursor.turn_settled() is True
    _append_bytes(events, GROK_STARTED_RECORD)
    assert cursor.turn_settled() is False
    _append_bytes(events, GROK_CANCELLED_RECORD)
    assert cursor.turn_settled() is True


def test_codex_cursor_reports_whether_the_last_turn_ended(tmp_path: Path) -> None:
    rollout = tmp_path / "rollout.jsonl"
    rollout.write_bytes(CODEX_TOKEN_RECORD)
    cursor = CodexRolloutCursor.at_eof(rollout)

    assert cursor.turn_settled() is None
    _append_bytes(rollout, CODEX_STARTED_RECORD + CODEX_TOKEN_RECORD)
    assert cursor.turn_settled() is False
    _append_bytes(rollout, CODEX_COMPLETED_RECORD)
    assert cursor.turn_settled() is True
    _append_bytes(rollout, CODEX_STARTED_RECORD)
    assert cursor.turn_settled() is False
    _append_bytes(rollout, CODEX_ABORTED_RECORD)
    assert cursor.turn_settled() is True


def test_claude_cursor_reports_whether_the_last_turn_ended(tmp_path: Path) -> None:
    transcript = tmp_path / "session.jsonl"
    transcript.write_bytes(CLAUDE_TRAILING_ROWS)
    cursor = ClaudeTranscriptCursor.at_eof(transcript)

    assert cursor.turn_settled() is None
    _append_bytes(transcript, PLAIN_USER_RECORD + ASSISTANT_RECORD + CLAUDE_TOOL_RESULT_RECORD)
    assert cursor.turn_settled() is False
    _append_bytes(transcript, ASSISTANT_RECORD + CLAUDE_STOP_SUMMARY_RECORD)
    assert cursor.turn_settled() is False, "a Stop hook may still hold the turn open"
    _append_bytes(transcript, CLAUDE_TURN_DURATION_RECORD + CLAUDE_TRAILING_ROWS)
    assert cursor.turn_settled() is True
    _append_bytes(transcript, CLAUDE_LOCAL_COMMAND_ROWS)
    assert cursor.turn_settled() is True, "a local slash command starts no turn"
    _append_bytes(transcript, CLAUDE_SCHEDULED_TICK_ROWS)
    assert cursor.turn_settled() is False, "a scheduled tick's meta prompt starts a turn"
    _append_bytes(transcript, ASSISTANT_RECORD + CLAUDE_TURN_DURATION_RECORD)
    assert cursor.turn_settled() is True
    _append_bytes(transcript, PLAIN_USER_RECORD)
    assert cursor.turn_settled() is False
    _append_bytes(transcript, ASSISTANT_RECORD + INTERRUPTED_TEXT_RECORD)
    assert cursor.turn_settled() is True, "an interrupt ends the turn without turn_duration"
    _append_bytes(transcript, PLAIN_USER_RECORD + ASSISTANT_RECORD + REJECTED_TOOL_RECORD)
    assert cursor.turn_settled() is True


def test_turn_settled_observer_covers_claude_codex_and_grok(tmp_path: Path) -> None:
    transcript = tmp_path / "session.jsonl"
    transcript.write_bytes(b"")
    assert build_turn_settled_observer("droid", transcript, session_id="#1") is None
    assert build_turn_settled_observer(None, transcript, session_id="#1") is None

    claude = build_turn_settled_observer("claude", transcript, session_id="#1")
    assert claude is not None
    assert claude() is None
    _append_bytes(transcript, PLAIN_USER_RECORD)
    assert claude() is False
    _append_bytes(transcript, CLAUDE_TURN_DURATION_RECORD)
    assert claude() is True
    transcript.unlink()
    assert claude() is None
    transcript.write_bytes(b"")

    codex = build_turn_settled_observer("codex", transcript, session_id="#1")
    assert codex is not None
    assert codex() is None
    _append_bytes(transcript, CODEX_STARTED_RECORD)
    assert codex() is False

    updates = tmp_path / "updates.jsonl"
    updates.write_bytes(b"")
    events = tmp_path / "events.jsonl"
    events.write_bytes(GROK_STARTED_RECORD + GROK_COMPLETED_RECORD)
    grok = build_turn_settled_observer("grok", updates, session_id="#1")
    assert grok is not None
    assert grok() is True
    events.unlink()
    assert grok() is None


def _timestamped_claude_row(content: str, timestamp: str, *, meta: bool = False) -> bytes:
    record: dict[str, object] = {
        "type": "user",
        "timestamp": timestamp,
        "message": {"role": "user", "content": content},
    }
    if meta:
        record["isMeta"] = True
    return _claude_row(record)


def _local_command_rows(timestamp: str) -> bytes:
    return (
        _timestamped_claude_row(
            "<local-command-caveat>Caveat</local-command-caveat>", timestamp, meta=True
        )
        + _timestamped_claude_row("<command-name>/goal</command-name>", timestamp)
        + _timestamped_claude_row(
            "<local-command-stdout>Goal set</local-command-stdout>", timestamp
        )
    )


def test_claude_cursor_reports_when_the_latest_local_command_ran(tmp_path: Path) -> None:
    transcript = tmp_path / "session.jsonl"
    transcript.write_bytes(
        _timestamped_claude_row("earlier prompt", "2026-10-30T21:00:00.000Z")
        + _local_command_rows("2026-10-30T22:00:01.000Z")
    )

    cursor = ClaudeTranscriptCursor.at_eof(transcript)

    assert cursor.latest_local_command_at() == datetime(2026, 10, 30, 22, 0, 1, tzinfo=UTC)


def test_claude_cursor_ignores_a_meta_caveat_without_a_command(tmp_path: Path) -> None:
    transcript = tmp_path / "session.jsonl"
    transcript.write_bytes(
        _timestamped_claude_row(
            "<local-command-caveat>Caveat</local-command-caveat>",
            "2026-10-30T22:00:01.000Z",
            meta=True,
        )
    )

    cursor = ClaudeTranscriptCursor.at_eof(transcript)

    assert cursor.latest_local_command_at() is None


def test_claude_cursor_stops_at_a_prompt_typed_after_the_local_command(tmp_path: Path) -> None:
    transcript = tmp_path / "session.jsonl"
    transcript.write_bytes(
        _local_command_rows("2026-10-30T22:00:01.000Z")
        + _timestamped_claude_row("typed after", "2026-10-30T22:00:05.000Z")
    )

    cursor = ClaudeTranscriptCursor.at_eof(transcript)

    assert cursor.latest_local_command_at() is None


@pytest.mark.timeout(10, method="signal")
@pytest.mark.parametrize("linked", [False, True])
def test_codex_compact_boundary_never_waits_on_a_pipe(tmp_path: Path, linked: bool) -> None:
    rollout = tmp_path / "rollout.jsonl"
    pipe = tmp_path / "pipe" if linked else rollout
    os.mkfifo(pipe)
    if linked:
        rollout.symlink_to(pipe)
    now = datetime.now(UTC)

    assert codex_compact_boundary_between(rollout, "thread", now, now) is None


def test_codex_compact_boundary_never_waits_on_a_pipe_that_passed_the_check(
    tmp_path: Path,
) -> None:
    rollout = tmp_path / "rollout.jsonl"
    os.mkfifo(rollout)
    checked = Path.is_file

    def swapped_after_check(path: Path) -> bool:
        # The pipe replaces a regular file between a path check and the open.
        return path == rollout or checked(path)

    now = datetime.now(UTC)
    found: list[datetime | None] = []

    def read() -> None:
        found.append(codex_compact_boundary_between(rollout, "thread", now, now))

    with patch.object(Path, "is_file", swapped_after_check):
        reader = threading.Thread(target=read, daemon=True)
        reader.start()
        reader.join(2.0)
        waited = reader.is_alive()
        if waited:
            # A writer releases the waiting open so the test ends on its assertion.
            with contextlib.suppress(OSError):
                os.close(os.open(rollout, os.O_WRONLY | os.O_NONBLOCK))
            reader.join(2.0)

    assert not waited, "opening the rollout waited on a pipe"
    assert found == [None]
