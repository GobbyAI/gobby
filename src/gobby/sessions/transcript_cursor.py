"""Tail cursors that confirm a CLI interrupt from its own transcript.

Before the daemon types a handoff command it interrupts the running turn. A CLI
that did not actually stop queues the typed command as the next user message, so
the interrupt is confirmed from fresh transcript records rather than assumed:
Codex appends ``turn_aborted`` to its rollout, Claude Code appends a user record
carrying ``[Request interrupted by user...]`` or a user-rejected tool result, and
Grok appends a cancelled ``turn_ended`` to the ``events.jsonl`` beside its
registered ``updates.jsonl`` transcript.

The same files say whether there is a turn to interrupt at all: Codex brackets a
turn with ``task_started`` and ``task_complete``/``turn_aborted``, Grok with
``turn_started`` and ``turn_ended``, and Claude Code closes an unblocked turn with
a ``turn_duration`` system record. A settled turn is compacted without an
interrupt key, because Ctrl+C on an idle Codex composer quits and on an idle Grok
composer escalates toward quit (#22364).
"""

from __future__ import annotations

import json
import logging
import os
import stat
from collections.abc import Callable, Iterator
from dataclasses import dataclass, field
from datetime import datetime
from pathlib import Path
from typing import Any, Self

from gobby.utils.datetime import parse_stored_datetime

__all__ = [
    "CLAUDE_INTERRUPT_PREFIX",
    "CLAUDE_USER_REJECTED",
    "INTERRUPT_OBSERVED_SOURCES",
    "ClaudeTranscriptCursor",
    "CodexRolloutCursor",
    "DroidTranscriptCursor",
    "GROK_EVENTS_FILENAME",
    "GrokEventsCursor",
    "InterruptObserver",
    "TURN_SETTLED_SOURCES",
    "TranscriptObservationError",
    "TranscriptTailCursor",
    "TurnSettledObserver",
    "build_interrupt_observer",
    "build_turn_settled_observer",
]

logger = logging.getLogger(__name__)

InterruptObserver = Callable[[], bool | None]
TurnSettledObserver = Callable[[], bool | None]

# CLIs whose transcripts record interrupts; every other CLI keeps the blind path.
INTERRUPT_OBSERVED_SOURCES = frozenset({"claude", "codex", "grok"})
# CLIs whose transcripts record turn boundaries; every other CLI is interrupted first.
TURN_SETTLED_SOURCES = frozenset({"claude", "codex", "grok"})
# Turn state is decided from the newest records only.
_TURN_STATE_TAIL_BYTES = 64 * 1024
_CODEX_TURN_STARTED_TYPE = "task_started"
_CODEX_TURN_ENDED_TYPES = frozenset({"task_complete", "turn_aborted"})

CLAUDE_INTERRUPT_PREFIX = "[Request interrupted by user"
CLAUDE_USER_REJECTED = "user-rejected"
# Claude Code writes this system record once no Stop hook holds the turn open.
_CLAUDE_TURN_ENDED_SUBTYPE = "turn_duration"
# Local slash commands (``/model``, ``/compact``) record these user rows outside any turn.
_CLAUDE_LOCAL_COMMAND_PREFIXES = ("<command-name>", "<local-command-")
# Grok registers ``updates.jsonl`` as its transcript; turn outcomes land in this
# sibling file of the same session directory.
GROK_EVENTS_FILENAME = "events.jsonl"


class TranscriptObservationError(RuntimeError):
    """Raised when a transcript can no longer be observed safely."""


@dataclass
class TranscriptTailCursor:
    """Read only fresh, complete JSONL records appended to a stable transcript."""

    path: Path
    device: int
    inode: int
    offset: int
    _buffer: bytes = field(default=b"", repr=False)
    _discard_historical_partial: bool = field(default=False, repr=False)

    @classmethod
    def at_eof(cls, transcript_path: str | Path | None) -> Self:
        """Create a cursor at the current EOF of a readable transcript."""
        if transcript_path is None or not str(transcript_path).strip():
            raise TranscriptObservationError("session has no transcript path")

        path = Path(transcript_path).expanduser()
        try:
            with path.open("rb") as stream:
                file_stat = os.fstat(stream.fileno())
                if not stat.S_ISREG(file_stat.st_mode):
                    raise TranscriptObservationError(f"transcript is not a regular file: {path}")
                discard_historical_partial = False
                if file_stat.st_size:
                    stream.seek(-1, os.SEEK_END)
                    discard_historical_partial = stream.read(1) != b"\n"
        except TranscriptObservationError:
            raise
        except OSError as exc:
            raise TranscriptObservationError(f"transcript is unavailable: {path}: {exc}") from exc

        return cls(
            path=path,
            device=file_stat.st_dev,
            inode=file_stat.st_ino,
            offset=file_stat.st_size,
            _discard_historical_partial=discard_historical_partial,
        )

    def fresh_records(self) -> Iterator[dict[str, Any]]:
        """Yield each complete JSON object record appended since the last read."""
        chunk = self._read_appended_bytes()
        if not chunk:
            return

        if self._discard_historical_partial:
            newline = chunk.find(b"\n")
            if newline < 0:
                return
            chunk = chunk[newline + 1 :]
            self._discard_historical_partial = False

        records = (self._buffer + chunk).split(b"\n")
        self._buffer = records.pop()
        for raw_record in records:
            try:
                record = json.loads(raw_record.rstrip(b"\r"))
            except (json.JSONDecodeError, UnicodeDecodeError):
                continue
            if isinstance(record, dict):
                yield record

    def tail_records(
        self, *, max_bytes: int = _TURN_STATE_TAIL_BYTES, required_key: str | None = None
    ) -> list[dict[str, Any]]:
        """Return complete JSON object records within the last ``max_bytes``.

        ``required_key`` skips decoding lines without its marker; callers still
        validate the parsed key because content can contain the same marker.
        """
        try:
            with self.path.open("rb") as stream:
                stream.seek(0, os.SEEK_END)
                start = max(0, stream.tell() - max_bytes)
                stream.seek(start)
                tail = stream.read()
        except OSError as exc:
            raise TranscriptObservationError(
                f"transcript became unavailable: {self.path}: {exc}"
            ) from exc
        if start:
            _, separator, tail = tail.partition(b"\n")
            if not separator:
                return []
        records: list[dict[str, Any]] = []
        marker = required_key.encode("utf-8") if required_key is not None else None
        for line in tail.splitlines():
            # Escaped JSON keys need decoding; other absent keys can skip parsing.
            if marker is not None and marker not in line and b"\\u" not in line:
                continue
            try:
                record = json.loads(line)
            except (json.JSONDecodeError, UnicodeDecodeError):
                continue
            if isinstance(record, dict):
                records.append(record)
        return records

    def _read_appended_bytes(self) -> bytes:
        try:
            path_stat = self.path.stat()
            self._validate_stat(path_stat)
            with self.path.open("rb") as stream:
                opened_stat = os.fstat(stream.fileno())
                self._validate_stat(opened_stat)
                stream.seek(self.offset)
                chunk = stream.read()
                read_stat = os.fstat(stream.fileno())
            final_path_stat = self.path.stat()
            self._validate_stat(read_stat, minimum_size=self.offset + len(chunk))
            self._validate_stat(final_path_stat, minimum_size=self.offset + len(chunk))
        except TranscriptObservationError:
            raise
        except OSError as exc:
            raise TranscriptObservationError(
                f"transcript became unavailable: {self.path}: {exc}"
            ) from exc

        self.offset += len(chunk)
        return chunk

    def _validate_stat(self, file_stat: os.stat_result, *, minimum_size: int | None = None) -> None:
        if file_stat.st_dev != self.device or file_stat.st_ino != self.inode:
            raise TranscriptObservationError(f"transcript was replaced: {self.path}")
        required_size = self.offset if minimum_size is None else minimum_size
        if file_stat.st_size < required_size:
            raise TranscriptObservationError(f"transcript was truncated: {self.path}")


@dataclass
class CodexRolloutCursor(TranscriptTailCursor):
    """Codex rollout cursor: a fresh ``turn_aborted`` event confirms the interrupt."""

    def turn_settled(self) -> bool | None:
        """Return whether the rollout's last turn ended; ``None`` without a turn record."""
        for record in reversed(self.tail_records()):
            if record.get("type") != "event_msg":
                continue
            payload = record.get("payload")
            payload_type = payload.get("type") if isinstance(payload, dict) else None
            if payload_type in _CODEX_TURN_ENDED_TYPES:
                return True
            if payload_type == _CODEX_TURN_STARTED_TYPE:
                return False
        return None

    def saw_fresh_turn_aborted(self) -> bool:
        """Return whether newly appended complete records contain turn_aborted."""
        for record in self.fresh_records():
            if record.get("type") != "event_msg":
                continue
            payload = record.get("payload")
            if isinstance(payload, dict) and payload.get("type") == "turn_aborted":
                return True
        return False

    def saw_fresh_compacted(self) -> bool:
        """Return whether Codex appended a provider compact boundary after this cursor."""
        return any(record.get("type") == "compacted" for record in self.fresh_records())


@dataclass
class DroidTranscriptCursor(TranscriptTailCursor):
    """Droid session cursor: /compress compacts in place and has no PostCompact hook."""

    def saw_fresh_compacted(self) -> bool:
        """Return whether Droid appended a ``compaction_state`` record after this cursor."""
        return any(record.get("type") == "compaction_state" for record in self.fresh_records())


def codex_compact_boundary_between(
    transcript_path: str | Path | None,
    external_id: str,
    authored_at: datetime,
    deadline: datetime,
) -> datetime | None:
    """Find a durable compact record in this exact Codex rollout and time window."""
    if not transcript_path:
        return None
    try:
        path = Path(transcript_path).expanduser()
        # A nonblocking open never waits for a pipe's writer; the descriptor is then checked.
        fd = os.open(path, os.O_RDONLY | getattr(os, "O_NONBLOCK", 0))
        try:
            regular = stat.S_ISREG(os.fstat(fd).st_mode)
        except OSError:
            os.close(fd)
            raise
        if not regular:
            os.close(fd)
            return None
        with os.fdopen(fd, "rb") as stream:
            first = json.loads(stream.readline())
            if (
                not isinstance(first, dict)
                or first.get("type") != "session_meta"
                or not isinstance(first.get("payload"), dict)
                or first["payload"].get("id") != external_id
            ):
                return None
            for raw in stream:
                if b"compacted" not in raw:
                    continue
                try:
                    record = json.loads(raw)
                    if not isinstance(record, dict) or record.get("type") != "compacted":
                        continue
                    boundary = datetime.fromisoformat(record["timestamp"])
                except (TypeError, ValueError, KeyError, json.JSONDecodeError, UnicodeDecodeError):
                    continue
                if boundary.tzinfo is not None and authored_at <= boundary <= deadline:
                    return boundary
    except (OSError, json.JSONDecodeError, UnicodeDecodeError):
        return None
    return None


def _claude_user_texts(record: dict[str, Any]) -> list[str]:
    """Return a Claude user record's string content or the text of its text blocks."""
    message = record.get("message")
    content = message.get("content") if isinstance(message, dict) else None
    if isinstance(content, str):
        return [content]
    if not isinstance(content, list):
        return []
    return [
        str(block.get("text", ""))
        for block in content
        if isinstance(block, dict) and block.get("type") == "text"
    ]


def _claude_interrupt_record(record: dict[str, Any]) -> bool:
    """Return whether a Claude user record shows the turn was stopped by the user."""
    return record.get("toolDenialKind") == CLAUDE_USER_REJECTED or any(
        text.startswith(CLAUDE_INTERRUPT_PREFIX) for text in _claude_user_texts(record)
    )


@dataclass
class ClaudeTranscriptCursor(TranscriptTailCursor):
    """Claude Code transcript cursor: an interrupted-user record confirms the interrupt."""

    def saw_fresh_interrupt(self) -> bool:
        """Return whether newly appended records show the turn was interrupted."""
        return any(
            record.get("type") == "user" and _claude_interrupt_record(record)
            for record in self.fresh_records()
        )

    def latest_queued_prompt(self) -> tuple[str, datetime] | None:
        """Return the latest consumed queued prompt, excluding later typed prompts.

        Queue operations and interrupt/tool-result rows can carry its prompt ID.
        Only the user row with promptSource=queued proves consumption. File order
        is authoritative because assistant timestamps can precede their writes.
        """
        for record in reversed(
            self.tail_records(max_bytes=256 * 1024, required_key="promptSource")
        ):
            if record.get("type") != "user" or "promptSource" not in record:
                continue
            if record.get("promptSource") != "queued":
                return None
            key, timestamp = record.get("promptId"), record.get("timestamp")
            if not isinstance(key, str) or not key.strip() or not isinstance(timestamp, str):
                return None
            try:
                started_at = parse_stored_datetime(timestamp)
                return (key, started_at) if started_at is not None else None
            except ValueError:
                return None
        return None

    def latest_local_command_at(self) -> datetime | None:
        """Return when the latest user prompt was a local slash command, else ``None``.

        Claude writes a local command as a meta caveat row, then its command and stdout
        rows. Meta rows are skipped; the first other user row decides. A typed prompt or
        tool result written after the command means the command is not the latest input.
        """
        for record in reversed(self.tail_records()):
            if record.get("type") != "user" or record.get("isMeta") is True:
                continue
            texts = _claude_user_texts(record)
            if not texts or not texts[0].lstrip().startswith(_CLAUDE_LOCAL_COMMAND_PREFIXES):
                return None
            timestamp = record.get("timestamp")
            if not isinstance(timestamp, str):
                return None
            try:
                return parse_stored_datetime(timestamp)
            except ValueError:
                return None
        return None

    def turn_settled(self) -> bool | None:
        """Return whether the last turn ended; ``None`` without a turn record.

        ``turn_duration`` closes a turn no Stop hook held open, and an interrupt ends
        one without it. A newer prompt, tool result or assistant record means a turn
        is running; a scheduled task starts its turn with a meta prompt row. Local
        slash commands, including their meta caveat row, are written outside turns.
        """
        for record in reversed(self.tail_records()):
            kind = record.get("type")
            if kind == "system" and record.get("subtype") == _CLAUDE_TURN_ENDED_SUBTYPE:
                return True
            if kind == "assistant":
                return False
            if kind != "user":
                continue
            if _claude_interrupt_record(record):
                return True
            texts = _claude_user_texts(record)
            if texts and texts[0].lstrip().startswith(_CLAUDE_LOCAL_COMMAND_PREFIXES):
                continue
            return False
        return None


@dataclass
class GrokEventsCursor(TranscriptTailCursor):
    """Grok events cursor: a fresh cancelled ``turn_ended`` confirms the interrupt."""

    @classmethod
    def beside_transcript(cls, transcript_path: str | Path | None) -> Self:
        """Create a cursor on the events file next to Grok's registered transcript."""
        if transcript_path is None or not str(transcript_path).strip():
            raise TranscriptObservationError("session has no transcript path")
        try:
            events_path = Path(transcript_path).expanduser().with_name(GROK_EVENTS_FILENAME)
        except ValueError as exc:
            raise TranscriptObservationError(
                f"transcript path has no file name: {transcript_path}"
            ) from exc
        return cls.at_eof(events_path)

    def turn_settled(self) -> bool | None:
        """Return whether the last recorded turn ended; ``None`` without a turn record."""
        for record in reversed(self.tail_records()):
            kind = record.get("type")
            if kind == "turn_ended":
                return True
            if kind == "turn_started":
                return False
        return None

    def saw_fresh_turn_cancelled(self) -> bool:
        """Return whether newly appended records contain a cancelled turn_ended."""
        for record in self.fresh_records():
            if record.get("type") == "turn_ended" and record.get("outcome") == "cancelled":
                return True
        return False


def build_interrupt_observer(
    source: str | None,
    transcript_path: str | Path | None,
    *,
    session_id: str | None,
) -> InterruptObserver | None:
    """Return an interrupt observer for CLIs whose transcripts record interrupts.

    Returns ``None`` for CLIs without an observable transcript. Raises
    ``TranscriptObservationError`` when the transcript of an observable CLI
    cannot be opened, so callers fail closed instead of typing blind.
    """
    if source not in INTERRUPT_OBSERVED_SOURCES:
        return None
    observe: Callable[[], bool]
    if source == "codex":
        observe = CodexRolloutCursor.at_eof(transcript_path).saw_fresh_turn_aborted
    elif source == "grok":
        observe = GrokEventsCursor.beside_transcript(transcript_path).saw_fresh_turn_cancelled
    else:
        observe = ClaudeTranscriptCursor.at_eof(transcript_path).saw_fresh_interrupt

    def observe_interrupt() -> bool | None:
        try:
            return observe()
        except TranscriptObservationError as exc:
            logger.warning(
                "Lost %s interrupt observation for session %s: %s",
                source,
                session_id,
                exc,
            )
            return None

    return observe_interrupt


class _GrokTurnProbe:
    """Idle check, plus whether the turn armed at delivery has since ended.

    Goal mode starts the next turn tens of milliseconds after ``turn_ended``.
    ``delivery_turn_recorded`` stays true once that end is appended, even if a
    ``turn_started`` follows it. ``__call__`` stays the idle check and is true
    only when the newest turn record is ``turn_ended``.
    """

    def __init__(self, cursor: GrokEventsCursor, session_id: str | None) -> None:
        self._cursor = cursor
        self._session_id = session_id
        self._delivery_turn_ended = False

    def __call__(self) -> bool | None:
        try:
            return self._cursor.turn_settled()
        except TranscriptObservationError as exc:
            logger.warning(
                "Lost %s turn-state observation for session %s: %s",
                "grok",
                self._session_id,
                exc,
            )
            return None

    def delivery_turn_recorded(self) -> bool:
        if self._delivery_turn_ended:
            return True
        try:
            for record in self._cursor.fresh_records():
                if record.get("type") == "turn_ended":
                    self._delivery_turn_ended = True
                    return True
        except TranscriptObservationError as exc:
            logger.warning(
                "Lost %s turn-state observation for session %s: %s",
                "grok",
                self._session_id,
                exc,
            )
            return False
        return False


def build_turn_settled_observer(
    source: str | None,
    transcript_path: str | Path | None,
    *,
    session_id: str | None,
) -> TurnSettledObserver | None:
    """Return an observer reporting whether the CLI's last turn already ended.

    Returns ``None`` for CLIs that do not record turn boundaries, which keeps the
    interrupt-first path. Raises ``TranscriptObservationError`` when the transcript
    cannot be opened; an observer that later loses its file reports ``None``
    (unknown), so the caller interrupts as before.
    """
    if source not in TURN_SETTLED_SOURCES:
        return None
    if source == "grok":
        return _GrokTurnProbe(GrokEventsCursor.beside_transcript(transcript_path), session_id)
    cursor: ClaudeTranscriptCursor | CodexRolloutCursor = (
        ClaudeTranscriptCursor.at_eof(transcript_path)
        if source == "claude"
        else CodexRolloutCursor.at_eof(transcript_path)
    )

    def turn_settled() -> bool | None:
        try:
            return cursor.turn_settled()
        except TranscriptObservationError as exc:
            logger.warning(
                "Lost %s turn-state observation for session %s: %s",
                source,
                session_id,
                exc,
            )
            return None

    return turn_settled
