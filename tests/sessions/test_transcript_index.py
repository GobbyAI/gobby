"""Tests for the transcript boundary index (windowed-render foundation).

Asserts the index built through the real ``render_incremental`` path agrees with
a full ``render_transcript`` (group count, group-start global indices), captures
duplicate-suppression and post-pass data, and that the bounded async cache
builds once and invalidates on append.
"""

from __future__ import annotations

import asyncio
import dataclasses
import hashlib
import json
import logging
import os
import threading
from collections.abc import Callable, Iterator
from datetime import UTC, datetime
from pathlib import Path
from typing import Any
from unittest.mock import MagicMock, patch

import pytest

import gobby.sessions.processor_stats as processor_stats
import gobby.sessions.transcript_index as transcript_index
import gobby.sessions.transcript_index_resume as index_resume
import gobby.sessions.transcript_index_sidecar as index_sidecar
from gobby.sessions.message_stats import empty_message_stats
from gobby.sessions.processor import SessionMessageProcessor
from gobby.sessions.transcript_index import (
    INDEX_CACHE_MAX_ENTRIES,
    GroupBoundary,
    ParsedBoundary,
    TranscriptIndex,
    TranscriptIndexAppender,
    build_index_from_file,
    build_index_from_raw_lines,
    clear_index_cache,
    detect_source_bounded,
    discard_index_sidecar,
    get_or_build_index,
    load_index_sidecar,
    persist_index_sidecar,
)
from gobby.sessions.transcript_index_resume import hydrate_appender_from_index
from gobby.sessions.transcript_io import _count_nonempty_lines
from gobby.sessions.transcript_reader import _activity_counts_from_index
from gobby.sessions.transcript_renderer import RenderedMessage, RenderState, render_transcript
from gobby.sessions.transcript_window import render_window
from gobby.sessions.transcripts.base import ParsedMessage, RawLine
from gobby.sessions.transcripts.claude import ClaudeTranscriptParser
from gobby.sessions.transcripts.codex import CodexTranscriptParser

pytestmark = pytest.mark.unit

SESSION = "s1"
AGY_STATS_FIXTURE = Path(__file__).parent / "fixtures" / "agy" / "print_tool_calls_terminal.jsonl"


def _codex_lines() -> list[str]:
    def msg(role: str, text: str) -> str:
        block = "output_text" if role == "assistant" else "input_text"
        return json.dumps(
            {
                "timestamp": "2024-06-15T10:30:00Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": role,
                    "content": [{"type": block, "text": text}],
                },
            }
        )

    def fn_call(name: str, call_id: str) -> str:
        return json.dumps(
            {
                "timestamp": "2024-06-15T10:30:00Z",
                "type": "response_item",
                "payload": {
                    "type": "function_call",
                    "name": name,
                    "arguments": "{}",
                    "call_id": call_id,
                },
            }
        )

    def fn_out(call_id: str, output: str) -> str:
        return json.dumps(
            {
                "timestamp": "2024-06-15T10:30:00Z",
                "type": "response_item",
                "payload": {
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": output,
                },
            }
        )

    return [
        msg("user", "hello"),
        msg("assistant", "let me look"),
        fn_call("read", "call_1"),
        fn_out("call_1", "file contents"),
        msg("assistant", "done"),
        msg("user", "thanks"),
        msg("assistant", "you are welcome"),
    ]


def _claude_lines() -> list[str]:
    def user(text: str) -> str:
        return json.dumps(
            {"type": "user", "message": {"content": text}, "timestamp": "2024-01-01T12:00:00Z"}
        )

    def assistant_multi() -> str:
        return json.dumps(
            {
                "type": "agent",
                "message": {
                    "content": [
                        {"type": "text", "text": "Let me read that file."},
                        {
                            "type": "tool_use",
                            "id": "toolu_read1",
                            "name": "Read",
                            "input": {"file_path": "/tmp/test.txt"},
                        },
                        {
                            "type": "tool_use",
                            "id": "toolu_read2",
                            "name": "Grep",
                            "input": {"pattern": "foo"},
                        },
                    ]
                },
                "timestamp": "2024-01-01T12:00:00Z",
            }
        )

    def user_results() -> str:
        return json.dumps(
            {
                "type": "user",
                "message": {
                    "content": [
                        {
                            "type": "tool_result",
                            "tool_use_id": "toolu_read1",
                            "content": "file contents here",
                        },
                        {
                            "type": "tool_result",
                            "tool_use_id": "toolu_read2",
                            "content": "second result",
                        },
                    ]
                },
                "timestamp": "2024-01-01T12:00:00Z",
            }
        )

    return [user("hi"), assistant_multi(), user_results(), user("bye")]


def _droid_lines() -> list[str]:
    def line(role: str, text: str) -> str:
        return json.dumps(
            {
                "type": "message",
                "id": f"droid-{role}-{text}",
                "timestamp": "2024-01-01T12:00:00Z",
                "message": {"role": role, "content": [{"type": "text", "text": text}]},
            }
        )

    return [line("user", "hi"), line("assistant", "hello"), line("user", "more")]


PARSERS: dict[str, tuple[type[Any], Callable[[], list[str]], str]] = {
    "codex": (CodexTranscriptParser, _codex_lines, "codex"),
    "claude": (ClaudeTranscriptParser, _claude_lines, "claude"),
}


def _write(tmp_path: Path, name: str, lines: list[str]) -> str:
    path = tmp_path / f"{name}.jsonl"
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return str(path)


def _index_sidecar_path(gobby_home: Path, transcript_path: str | Path) -> Path:
    normalized_path = os.path.abspath(transcript_path)
    cache_key = hashlib.sha256(normalized_path.encode("utf-8")).hexdigest()
    return gobby_home / "cache" / "transcript-indexes" / f"{cache_key}.gobby-index.json"


def _line_texts(lines: list[str]) -> list[str]:
    return [f"{line}\n" for line in lines]


def _line_offsets(lines: list[str]) -> list[int]:
    offsets: list[int] = []
    offset = 0
    for line in _line_texts(lines):
        offsets.append(offset)
        offset += len(line.encode("utf-8"))
    return offsets


def _group_start_index(group_id: str, messages: list[ParsedMessage]) -> int:
    """Global parsed index of the message that opened a rendered group."""
    return next(
        message.index
        for message in messages
        if group_id
        == (
            f"{SESSION}-{message.role}-"
            f"{message.message_id if message.role == 'assistant' and message.message_id else message.index}"
        )
    )


def _full_groups(
    parser_cls: type[Any], lines: list[str]
) -> tuple[list[RenderedMessage], list[ParsedMessage]]:
    parsed = parser_cls(session_id=SESSION).parse_lines(lines)
    msgs = [m for m in parsed if isinstance(m, ParsedMessage)]
    return render_transcript(msgs, session_id=SESSION), msgs


@pytest.mark.parametrize("name", list(PARSERS))
def test_index_boundaries_match_full_render(tmp_path: Path, name: str) -> None:
    parser_cls, lines_fn, source = PARSERS[name]
    lines = lines_fn()
    path = _write(tmp_path, name, lines)
    st = os.stat(path)

    index = build_index_from_file(path, source, SESSION, mtime_ns=st.st_mtime_ns, size=st.st_size)
    full_groups, msgs = _full_groups(parser_cls, lines)

    assert index.total_groups == len(full_groups)
    assert index.parsed_message_count == len(msgs)
    assert index.raw_record_count == _count_nonempty_lines(lines)
    assert index.seek_mode == "byte"

    for ordinal, (boundary, group) in enumerate(zip(index.boundaries, full_groups, strict=True)):
        assert boundary.group_index == ordinal
        assert boundary.parsed_index_start == _group_start_index(group.id, msgs)


def test_byte_offsets_seek_to_group_start(tmp_path: Path) -> None:
    """Each boundary's byte_start points at the raw line that opens the group."""
    lines = _codex_lines()
    path = _write(tmp_path, "codex", lines)
    st = os.stat(path)
    index = build_index_from_file(path, "codex", SESSION, mtime_ns=st.st_mtime_ns, size=st.st_size)

    with open(path, "rb") as handle:
        for boundary in index.boundaries:
            assert boundary.byte_start is not None
            handle.seek(boundary.byte_start)
            raw = handle.readline().decode("utf-8")
            record = json.loads(raw)
            # The line at byte_start is a real transcript record (not mid-line).
            assert isinstance(record, dict)
            assert record.get("type") == "response_item"


def test_tool_first_open_captures_tool_use(tmp_path: Path) -> None:
    lines = _codex_lines()
    path = _write(tmp_path, "codex", lines)
    st = os.stat(path)
    index = build_index_from_file(path, "codex", SESSION, mtime_ns=st.st_mtime_ns, size=st.st_size)

    parsed = [
        m
        for m in CodexTranscriptParser(session_id=SESSION).parse_lines(lines)
        if isinstance(m, ParsedMessage)
    ]
    tool_use = next(m for m in parsed if m.tool_use_id == "call_1" and m.content_type == "tool_use")

    assert index.tool_first_open == {"call_1": tool_use.index}


def test_agy_index_counts_each_tool_begin_and_completed_turn() -> None:
    st = os.stat(AGY_STATS_FIXTURE)
    index = build_index_from_file(
        str(AGY_STATS_FIXTURE),
        "agy",
        SESSION,
        mtime_ns=st.st_mtime_ns,
        size=st.st_size,
    )

    assert set(index.tool_first_open) == {
        "s1:3:0",
        "s1:7:0",
        "s1:10:0",
        "s1:13:0",
    }
    assert _activity_counts_from_index(index) == {
        "message_count": 3,
        "turn_count": 1,
        "tool_call_count": 4,
    }


def test_multimessage_line_second_group_not_resume_safe(tmp_path: Path) -> None:
    """A user line that expands to text + orphan tool_result opens two groups.

    The second group starts at the *2nd* parsed message of the same event, so its
    boundary must be marked ``resume_safe=False`` (seeking there would re-parse
    the line from its first message and mis-assign global indices).
    """
    line = json.dumps(
        {
            "type": "user",
            "message": {
                "content": [
                    {"type": "text", "text": "hello there"},
                    {"type": "tool_result", "tool_use_id": "orphan", "content": "x"},
                ]
            },
            "timestamp": "2024-01-01T12:00:00Z",
        }
    )
    path = _write(tmp_path, "claude", [line])
    st = os.stat(path)
    index = build_index_from_file(path, "claude", SESSION, mtime_ns=st.st_mtime_ns, size=st.st_size)

    full_groups, _ = _full_groups(ClaudeTranscriptParser, [line])
    assert index.total_groups == len(full_groups) == 2

    first, second = index.boundaries
    assert first.resume_safe is True
    assert first.parsed_index_start == 0
    # Both expanded messages share one raw line; the second group opens mid-event.
    assert second.parsed_index_start == 1
    assert second.raw_line_start == first.raw_line_start
    assert second.resume_safe is False


def test_droid_sidecar_usage_is_post_pass_adjustment(tmp_path: Path) -> None:
    transcript = tmp_path / "droid-abc.jsonl"
    settings = tmp_path / "droid-abc.settings.json"
    lines = [
        json.dumps({"type": "session_start", "version": 2}),
        json.dumps(
            {
                "type": "message",
                "timestamp": "2024-01-01T12:00:00Z",
                "message": {"role": "user", "content": [{"type": "text", "text": "hi"}]},
            }
        ),
        json.dumps(
            {
                "type": "message",
                "timestamp": "2024-01-01T12:00:01Z",
                "message": {"role": "assistant", "content": [{"type": "text", "text": "hello"}]},
            }
        ),
    ]
    transcript.write_text("\n".join(lines) + "\n", encoding="utf-8")
    settings.write_text(
        json.dumps({"model": "claude", "tokenUsage": {"inputTokens": 5, "outputTokens": 7}}),
        encoding="utf-8",
    )
    st = os.stat(transcript)

    index = build_index_from_file(
        str(transcript), "droid", SESSION, mtime_ns=st.st_mtime_ns, size=st.st_size
    )

    assert len(index.post_pass_adjustments) == 1
    adjustment = index.post_pass_adjustments[0]
    assert adjustment.field == "usage"
    assert adjustment.value.input_tokens == 5
    assert adjustment.value.output_tokens == 7
    # The last assistant message renders into the final group.
    assert adjustment.group_index == index.total_groups - 1

    persist_index_sidecar(str(transcript), index)
    loaded = load_index_sidecar(
        str(transcript),
        "droid",
        SESSION,
        seek_mode="byte",
        mtime_ns=st.st_mtime_ns,
        size=st.st_size,
    )

    assert loaded is not None
    loaded_adjustment = loaded.post_pass_adjustments[0]
    assert loaded_adjustment.field == "usage"
    assert loaded_adjustment.value.input_tokens == 5
    assert loaded_adjustment.value.output_tokens == 7


def test_droid_incremental_index_preserves_usage_deltas_across_resume(tmp_path: Path) -> None:
    transcript = tmp_path / "droid-delta.jsonl"
    settings = transcript.with_suffix(".settings.json")
    first_lines = [
        json.dumps(
            {
                "type": "message",
                "timestamp": "2024-01-01T12:00:00Z",
                "message": {"role": "user", "content": [{"type": "text", "text": "hi"}]},
            }
        ),
        json.dumps(
            {
                "type": "message",
                "timestamp": "2024-01-01T12:00:01Z",
                "message": {"role": "assistant", "content": [{"type": "text", "text": "one"}]},
            }
        ),
    ]
    settings.write_text(
        json.dumps({"model": "claude", "tokenUsage": {"inputTokens": 5, "outputTokens": 7}}),
        encoding="utf-8",
    )
    appender = TranscriptIndexAppender("droid", SESSION, str(transcript))
    first_size = sum(len(f"{line}\n".encode()) for line in first_lines)
    appender.append_raw_lines(
        [RawLine(byte_offset=0, raw_line_no=i, text=line) for i, line in enumerate(first_lines)],
        mtime_ns=1,
        size=first_size,
    )
    first_index = appender.snapshot(mtime_ns=1, size=first_size)

    assert [adjustment.value.input_tokens for adjustment in first_index.post_pass_adjustments] == [
        5
    ]

    second_lines = [
        json.dumps(
            {
                "type": "message",
                "timestamp": "2024-01-01T12:00:02Z",
                "message": {"role": "user", "content": [{"type": "text", "text": "next"}]},
            }
        ),
        json.dumps(
            {
                "type": "message",
                "timestamp": "2024-01-01T12:00:03Z",
                "message": {"role": "assistant", "content": [{"type": "text", "text": "two"}]},
            }
        ),
    ]
    settings.write_text(
        json.dumps({"model": "claude", "tokenUsage": {"inputTokens": 8, "outputTokens": 11}}),
        encoding="utf-8",
    )
    second_size = first_size + sum(len(f"{line}\n".encode()) for line in second_lines)
    appender.append_raw_lines(
        [
            RawLine(byte_offset=first_size, raw_line_no=i + 2, text=line)
            for i, line in enumerate(second_lines)
        ],
        mtime_ns=2,
        size=second_size,
    )
    second_index = appender.snapshot(mtime_ns=2, size=second_size)

    assert [adjustment.value.input_tokens for adjustment in second_index.post_pass_adjustments] == [
        5,
        3,
    ]
    assert (
        sum(adjustment.value.output_tokens for adjustment in second_index.post_pass_adjustments)
        == 11
    )

    resumed = TranscriptIndexAppender("droid", SESSION, str(transcript))
    resumed.hydrate_from_index(
        index=second_index,
        state=RenderState(),
        current_id=None,
        next_parser_index=second_index.next_parser_index or 0,
        next_raw_line_no=second_index.next_raw_line_no or 0,
    )
    settings.write_text(
        json.dumps({"model": "claude", "tokenUsage": {"inputTokens": 10, "outputTokens": 15}}),
        encoding="utf-8",
    )
    resumed.append_raw_lines(
        [
            RawLine(
                byte_offset=second_size,
                raw_line_no=4,
                text=json.dumps(
                    {
                        "type": "message",
                        "timestamp": "2024-01-01T12:00:04Z",
                        "message": {
                            "role": "assistant",
                            "content": [{"type": "text", "text": "three"}],
                        },
                    }
                ),
            )
        ],
        mtime_ns=3,
        size=second_size + 1,
    )
    resumed_index = resumed.snapshot(mtime_ns=3, size=second_size + 1)

    assert (
        sum(adjustment.value.input_tokens for adjustment in resumed_index.post_pass_adjustments)
        == 10
    )
    assert (
        sum(adjustment.value.output_tokens for adjustment in resumed_index.post_pass_adjustments)
        == 15
    )


def test_gzip_block_sidecar_requires_logical_size_before_persist(tmp_path: Path) -> None:
    raw_lines = [
        RawLine(byte_offset=0, raw_line_no=index, text=line)
        for index, line in enumerate(_codex_lines())
    ]
    index = build_index_from_raw_lines(
        raw_lines,
        "codex",
        SESSION,
        seek_mode="gzip-block",
        mtime_ns=1,
        size=2,
        transcript_path=str(tmp_path / "transcript.jsonl.gz"),
        logical_size=100,
    )
    index.logical_size = None

    with pytest.raises(ValueError, match="logical_size is required"):
        persist_index_sidecar(str(tmp_path / "transcript.jsonl.gz"), index)


def test_nonserializable_adjustment_log_redacts_value(
    tmp_path: Path,
    caplog: pytest.LogCaptureFixture,
) -> None:
    transcript = tmp_path / "codex.jsonl"
    lines = _codex_lines()
    transcript.write_text("\n".join(lines) + "\n", encoding="utf-8")
    st = os.stat(transcript)
    index = build_index_from_file(
        str(transcript), "codex", SESSION, mtime_ns=st.st_mtime_ns, size=st.st_size
    )
    index.post_pass_adjustments = [
        transcript_index.RenderedAdjustment(
            group_index=0,
            field="metadata",
            value={"secret": object()},
        )
    ]

    with caplog.at_level(logging.DEBUG, logger="gobby.sessions.transcript_index"):
        persist_index_sidecar(str(transcript), index)

    assert "secret" not in caplog.text
    record = next(
        item
        for item in caplog.records
        if item.message == "Skipping non-serializable transcript index adjustment value"
    )
    assert record.__dict__["value_type"] == "dict"
    assert record.__dict__["value_length"] == 1
    assert record.__dict__["value_redacted"] is True
    loaded = load_index_sidecar(
        str(transcript),
        "codex",
        SESSION,
        seek_mode="byte",
        mtime_ns=st.st_mtime_ns,
        size=st.st_size,
    )
    assert loaded is not None
    assert loaded.post_pass_adjustments == []


def test_nonserializable_adjustment_len_value_error_propagates() -> None:
    class BadLen:
        def __len__(self) -> int:
            raise ValueError("bad length")

    with pytest.raises(ValueError, match="bad length"):
        transcript_index._encode_adjustment_value(BadLen())


def test_detect_source_bounded_prefers_path(tmp_path: Path) -> None:
    codex_dir = tmp_path / ".codex" / "sessions"
    codex_dir.mkdir(parents=True)
    path = codex_dir / "rollout-x.jsonl"
    path.write_text("{}\n", encoding="utf-8")
    assert detect_source_bounded(str(path)) == "codex"


def test_detect_source_bounded_samples_content(tmp_path: Path) -> None:
    path = tmp_path / "unknown.log"
    path.write_text("\n".join(_codex_lines()) + "\n", encoding="utf-8")
    assert detect_source_bounded(str(path), session_source="claude") == "codex"


@pytest.mark.asyncio
async def test_get_or_build_index_caches_and_invalidates(tmp_path: Path) -> None:
    clear_index_cache()
    lines = _codex_lines()
    path = _write(tmp_path, "codex", lines)
    st = os.stat(path)

    first = await get_or_build_index(
        path, "codex", SESSION, mtime_ns=st.st_mtime_ns, size=st.st_size
    )
    second = await get_or_build_index(
        path, "codex", SESSION, mtime_ns=st.st_mtime_ns, size=st.st_size
    )
    assert first is second  # cache hit returns the same object

    # Append a record -> new size/mtime -> fresh build.
    with open(path, "a", encoding="utf-8") as handle:
        handle.write(
            json.dumps(
                {
                    "timestamp": "2024-06-15T10:30:05Z",
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{"type": "input_text", "text": "again"}],
                    },
                }
            )
            + "\n"
        )
    st2 = os.stat(path)
    third = await get_or_build_index(
        path, "codex", SESSION, mtime_ns=st2.st_mtime_ns, size=st2.st_size
    )
    assert third is not first
    assert third.total_groups >= first.total_groups
    clear_index_cache()


@pytest.mark.asyncio
async def test_get_or_build_index_defers_lazy_lines_to_worker(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    clear_index_cache()
    raw_lines = _codex_lines()
    path = _write(tmp_path, "codex", raw_lines)
    st = os.stat(path)

    class LazyLines:
        iterated = False

        def __iter__(self) -> Iterator[str]:
            self.iterated = True
            return iter(raw_lines)

    lazy_lines = LazyLines()
    saw_build_worker = False

    async def immediate_to_thread(func: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
        nonlocal saw_build_worker
        if getattr(func, "__name__", "") == "<lambda>":
            saw_build_worker = True
            assert lazy_lines.iterated is False
        return func(*args, **kwargs)

    monkeypatch.setattr(asyncio, "to_thread", immediate_to_thread)

    index = await get_or_build_index(
        path,
        "codex",
        SESSION,
        lines=lazy_lines,
        mtime_ns=st.st_mtime_ns,
        size=st.st_size,
    )

    assert index.total_groups > 0
    assert saw_build_worker is True
    assert lazy_lines.iterated is True
    clear_index_cache()


@pytest.mark.asyncio
async def test_get_or_build_index_clears_build_lock_after_failure(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    import gobby.sessions.transcript_index_sidecar as sidecar

    clear_index_cache()
    sidecar._BUILD_LOCKS.clear()
    raw_lines = _codex_lines()
    path = _write(tmp_path, "codex", raw_lines)
    st = os.stat(path)

    def fail_build(*_args: Any, **_kwargs: Any) -> Any:
        raise RuntimeError("build failed")

    monkeypatch.setattr(transcript_index, "build_index_from_lines", fail_build)

    with pytest.raises(RuntimeError, match="build failed"):
        await get_or_build_index(
            path,
            "codex",
            SESSION,
            lines=raw_lines,
            mtime_ns=st.st_mtime_ns,
            size=st.st_size,
        )

    assert sidecar._BUILD_LOCKS == {}
    clear_index_cache()


@pytest.mark.asyncio
async def test_get_or_build_index_loads_valid_sidecar_after_cache_clear(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    clear_index_cache()
    path = _write(tmp_path, "codex-sidecar", _codex_lines())
    st = os.stat(path)

    first = await get_or_build_index(
        path, "codex", SESSION, mtime_ns=st.st_mtime_ns, size=st.st_size
    )
    clear_index_cache()

    def fail_build(*args: Any, **kwargs: Any) -> None:
        raise AssertionError("sidecar load should avoid a full rebuild")

    monkeypatch.setattr(transcript_index, "build_index_from_file", fail_build)
    loaded = await get_or_build_index(
        path, "codex", SESSION, mtime_ns=st.st_mtime_ns, size=st.st_size
    )

    assert loaded is not first
    assert loaded.total_groups == first.total_groups
    assert loaded.parsed_message_count == first.parsed_message_count
    assert loaded.parsed_boundaries
    clear_index_cache()


def test_sidecar_rejects_relative_gobby_home_before_creating_cache(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    path = _write(tmp_path, "transcript", _codex_lines())
    stat = os.stat(path)
    index = build_index_from_file(
        path, "codex", SESSION, mtime_ns=stat.st_mtime_ns, size=stat.st_size
    )
    monkeypatch.chdir(tmp_path)
    monkeypatch.setenv("GOBBY_HOME", "relative-home")

    with pytest.raises(ValueError, match="GOBBY_HOME must be absolute"):
        persist_index_sidecar(path, index)

    assert not (tmp_path / "relative-home").exists()


def test_sidecars_use_isolated_cache_and_absolute_path_keys(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    gobby_home = tmp_path / "gobby-home"
    monkeypatch.setenv("GOBBY_HOME", str(gobby_home))
    provider_a = tmp_path / "provider-a"
    provider_b = tmp_path / "provider-b"
    provider_a.mkdir()
    provider_b.mkdir()
    path_a = _write(provider_a, "same-name", _codex_lines())
    path_b = _write(provider_b, "same-name", _codex_lines())

    for path in (path_a, path_b):
        st = os.stat(path)
        index = build_index_from_file(
            path, "codex", SESSION, mtime_ns=st.st_mtime_ns, size=st.st_size
        )
        persist_index_sidecar(path, index)

    sidecar_a = _index_sidecar_path(gobby_home, path_a)
    sidecar_b = _index_sidecar_path(gobby_home, path_b)
    assert sidecar_a.is_file()
    assert sidecar_b.is_file()
    assert sidecar_a != sidecar_b
    assert not Path(f"{os.path.abspath(path_a)}.gobby-index.json").exists()
    assert not Path(f"{os.path.abspath(path_b)}.gobby-index.json").exists()


def test_discard_ignores_adjacent_legacy_sidecar(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    gobby_home = tmp_path / "gobby-home"
    monkeypatch.setenv("GOBBY_HOME", str(gobby_home))
    path = _write(tmp_path, "codex-legacy-adjacent", _codex_lines())
    st = os.stat(path)
    index = build_index_from_file(path, "codex", SESSION, mtime_ns=st.st_mtime_ns, size=st.st_size)
    persist_index_sidecar(path, index)
    cached_sidecar = _index_sidecar_path(gobby_home, path)
    adjacent_sidecar = Path(f"{os.path.abspath(path)}.gobby-index.json")
    adjacent_sidecar.write_text(cached_sidecar.read_text(encoding="utf-8"), encoding="utf-8")

    discard_index_sidecar(path)

    assert not cached_sidecar.exists()
    assert adjacent_sidecar.is_file()
    assert (
        load_index_sidecar(
            path,
            "codex",
            SESSION,
            seek_mode="byte",
            mtime_ns=st.st_mtime_ns,
            size=st.st_size,
        )
        is None
    )


@pytest.mark.asyncio
async def test_get_or_build_index_rebuilds_on_sidecar_size_mismatch(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    clear_index_cache()
    path = _write(tmp_path, "codex-truncated", _codex_lines())
    st = os.stat(path)
    await get_or_build_index(path, "codex", SESSION, mtime_ns=st.st_mtime_ns, size=st.st_size)
    clear_index_cache()

    Path(path).write_text(_line_texts(_codex_lines()[0:2])[0], encoding="utf-8")
    st2 = os.stat(path)
    calls = 0
    original = transcript_index.build_index_from_file

    def count_build(*args: Any, **kwargs: Any) -> Any:
        nonlocal calls
        calls += 1
        return original(*args, **kwargs)

    monkeypatch.setattr(transcript_index, "build_index_from_file", count_build)
    rebuilt = await get_or_build_index(
        path, "codex", SESSION, mtime_ns=st2.st_mtime_ns, size=st2.st_size
    )

    assert calls == 1
    assert rebuilt.size == st2.st_size
    clear_index_cache()


async def _index_after_lag_growth(
    monkeypatch: pytest.MonkeyPatch, path: str, source: str, prefix: str, tail: str
) -> tuple[TranscriptIndex, TranscriptIndex, int]:
    """Persist a sidecar for ``prefix``, append ``tail``, and re-read the grown file.

    Models the lag window: the processor's sidecar covers an older size while the
    transcript has already grown. Returns the reader's index, a fresh full build of
    the grown file, and how many full builds the reader ran.
    """
    original = transcript_index.build_index_from_file
    monkeypatch.setattr(transcript_index, "build_index_from_file", original)
    clear_index_cache()
    Path(path).write_text(prefix, encoding="utf-8")
    st = os.stat(path)
    await get_or_build_index(path, source, SESSION, mtime_ns=st.st_mtime_ns, size=st.st_size)
    clear_index_cache()
    with open(path, "a", encoding="utf-8") as handle:
        handle.write(tail)
    grown = os.stat(path)
    expected = original(path, source, SESSION, mtime_ns=grown.st_mtime_ns, size=grown.st_size)
    builds = 0

    def count_build(*args: Any, **kwargs: Any) -> TranscriptIndex:
        nonlocal builds
        builds += 1
        return original(*args, **kwargs)

    monkeypatch.setattr(transcript_index, "build_index_from_file", count_build)
    index = await get_or_build_index(
        path, source, SESSION, mtime_ns=grown.st_mtime_ns, size=grown.st_size
    )
    return index, expected, builds


def _agy_lines() -> list[str]:
    return AGY_STATS_FIXTURE.read_text(encoding="utf-8").splitlines()


@pytest.mark.asyncio
@pytest.mark.parametrize("append", [False, True], ids=["unchanged", "appended"])
async def test_stale_agy_sidecar_rebuilds_without_extending_bad_tool_positions(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, append: bool
) -> None:
    """Old AGY tool-event positions must never seed the reader's append path."""
    gobby_home = tmp_path / "gobby-home"
    monkeypatch.setenv("GOBBY_HOME", str(gobby_home))
    clear_index_cache()
    texts = _line_texts(_agy_lines())
    # The fourth line ends in a tool event; the old builder did not count it.
    split = 4
    path = _write(tmp_path, "agy-stale", texts[:split])
    prefix = os.stat(path)
    correct_prefix = build_index_from_file(
        path, "agy", SESSION, mtime_ns=prefix.st_mtime_ns, size=prefix.st_size
    )

    def legacy_next_index(records: list[Any], fallback: int, parsed_index: int) -> int:
        next_index = fallback
        for record in records:
            if isinstance(record, ParsedMessage):
                next_index = max(next_index, record.index + 1)
        if not records:
            next_index = max(next_index, parsed_index + 1)
        return next_index

    # Persist the actual pre-fix builder semantics and the old schema identity.
    with monkeypatch.context() as legacy:
        legacy.setattr(transcript_index, "_next_index_after_records", legacy_next_index)
        legacy.setattr(index_sidecar, "INDEX_SCHEMA_VERSION", 1)
        stale = build_index_from_file(
            path, "agy", SESSION, mtime_ns=prefix.st_mtime_ns, size=prefix.st_size
        )
        persist_index_sidecar(path, stale)
    assert stale.next_parser_index is not None
    assert correct_prefix.next_parser_index == stale.next_parser_index + 1

    if append:
        with open(path, "a", encoding="utf-8") as handle:
            handle.write("".join(texts[split:]))
    current = os.stat(path)
    expected = build_index_from_file(
        path, "agy", SESSION, mtime_ns=current.st_mtime_ns, size=current.st_size
    )
    builds = 0
    extensions = 0
    build = transcript_index.build_index_from_file
    extend = index_resume.extend_index_from_file

    def count_build(*args: Any, **kwargs: Any) -> TranscriptIndex:
        nonlocal builds
        builds += 1
        return build(*args, **kwargs)

    def count_extension(*args: Any, **kwargs: Any) -> TranscriptIndex | None:
        nonlocal extensions
        result = extend(*args, **kwargs)
        extensions += int(result is not None)
        return result

    monkeypatch.setattr(transcript_index, "build_index_from_file", count_build)
    monkeypatch.setattr(index_resume, "extend_index_from_file", count_extension)
    index = await get_or_build_index(
        path, "agy", SESSION, mtime_ns=current.st_mtime_ns, size=current.st_size
    )
    assert builds == 1
    assert extensions == 0
    assert dataclasses.asdict(index) == dataclasses.asdict(expected)
    persisted = load_index_sidecar(
        path, "agy", SESSION, seek_mode="byte", mtime_ns=current.st_mtime_ns, size=current.st_size
    )
    assert persisted is not None
    assert dataclasses.asdict(persisted) == dataclasses.asdict(expected)
    for order in ("head", "tail"):
        for offset in range(0, expected.total_groups, 2):
            actual_window = render_window(
                path, "agy", SESSION, index, limit=2, offset=offset, order=order
            )
            expected_window = render_window(
                path, "agy", SESSION, expected, limit=2, offset=offset, order=order
            )
            assert dataclasses.asdict(actual_window) == dataclasses.asdict(expected_window)
    clear_index_cache()


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("source", "make_lines"),
    [
        ("codex", _codex_lines),
        ("claude", _claude_lines),
        ("grok", lambda: _grok_boundary_lines()),
        ("agy", _agy_lines),
    ],
)
async def test_lag_window_growth_extends_sidecar_without_full_rebuild(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    source: str,
    make_lines: Callable[[], list[str]],
) -> None:
    texts = _line_texts(make_lines())
    path = str(tmp_path / f"{source}-lag.jsonl")

    for split in range(1, len(texts)):
        index, expected, builds = await _index_after_lag_growth(
            monkeypatch, path, source, "".join(texts[:split]), "".join(texts[split:])
        )

        assert builds == 0, split
        assert dataclasses.asdict(index) == dataclasses.asdict(expected), split
        persisted = load_index_sidecar(
            path, source, SESSION, seek_mode="byte", mtime_ns=index.mtime_ns, size=index.size
        )
        assert persisted is not None, split
        assert dataclasses.asdict(persisted) == dataclasses.asdict(expected), split
    clear_index_cache()


@pytest.mark.asyncio
async def test_index_extended_after_a_hidden_system_prompt_starts_a_new_group(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """The saved index remembers that the hidden prompt closed the group before it."""

    def assistant(message_id: str) -> dict[str, Any]:
        content = [{"type": "text", "text": message_id}]
        return {"type": "assistant", "message": {"id": message_id, "content": content}}

    hidden = {
        "type": "user",
        "isMeta": True,
        "promptSource": "system",
        "message": {"content": "Hidden text"},
    }
    timestamp = {"timestamp": "2026-01-02T03:04:05Z"}
    first, prompt, second = (
        json.dumps({**line, **timestamp}) + "\n"
        for line in (assistant("first"), hidden, assistant("second"))
    )
    path = str(tmp_path / "claude-hidden.jsonl")

    index, whole, builds = await _index_after_lag_growth(
        monkeypatch, path, "claude", first + prompt, second
    )

    assert whole.total_groups == 2, "whole transcript"
    assert whole.parsed_message_count == 2, "a hidden prompt is no message"
    assert builds == 0
    assert dataclasses.asdict(index) == dataclasses.asdict(whole)
    window = render_window(path, "claude", SESSION, index, limit=2, offset=0)
    assert [group.content for group in window.groups] == ["first", "second"]
    clear_index_cache()


@pytest.mark.asyncio
async def test_lag_window_sidecar_ending_mid_line_rebuilds(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    content = "".join(_line_texts(_codex_lines()))
    cut = content.index("\n", len(content) // 2) + 5

    index, expected, builds = await _index_after_lag_growth(
        monkeypatch, str(tmp_path / "codex-partial.jsonl"), "codex", content[:cut], content[cut:]
    )

    assert builds == 1
    assert dataclasses.asdict(index) == dataclasses.asdict(expected)
    clear_index_cache()


@pytest.mark.asyncio
async def test_lag_window_growth_without_incremental_parser_rebuilds(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    texts = _line_texts(_droid_lines())
    split = len(texts) // 2

    index, expected, builds = await _index_after_lag_growth(
        monkeypatch,
        str(tmp_path / "droid-lag.jsonl"),
        "droid",
        "".join(texts[:split]),
        "".join(texts[split:]),
    )

    assert builds == 1
    assert dataclasses.asdict(index) == dataclasses.asdict(expected)
    clear_index_cache()


def test_transcript_index_appender_persists_append_growth(tmp_path: Path) -> None:
    lines = _codex_lines()
    path = _write(tmp_path, "codex-append", lines)
    offsets = _line_offsets(lines)
    appender = TranscriptIndexAppender("codex", SESSION, path)
    first_batch = _line_texts(lines[:2])
    second_batch = _line_texts(lines[2:])

    appender.append_positioned_lines(
        first_batch,
        offsets[:2],
        mtime_ns=0,
        size=sum(len(line.encode("utf-8")) for line in first_batch),
    )
    first_count = appender.index.parsed_message_count
    st = os.stat(path)
    appender.append_positioned_lines(
        second_batch,
        offsets[2:],
        mtime_ns=st.st_mtime_ns,
        size=st.st_size,
    )
    persist_index_sidecar(path, appender.snapshot(mtime_ns=st.st_mtime_ns, size=st.st_size))
    loaded = load_index_sidecar(
        path, "codex", SESSION, seek_mode="byte", mtime_ns=st.st_mtime_ns, size=st.st_size
    )
    rebuilt = build_index_from_file(
        path, "codex", SESSION, mtime_ns=st.st_mtime_ns, size=st.st_size
    )

    assert loaded is not None
    assert loaded.parsed_message_count > first_count
    assert loaded.parsed_message_count == rebuilt.parsed_message_count
    assert loaded.total_groups == rebuilt.total_groups
    assert loaded.parsed_boundaries


def test_transcript_index_appender_hydrate_restores_public_resume_state(
    tmp_path: Path,
) -> None:
    lines = _codex_lines()
    path = _write(tmp_path, "codex-hydrate", lines)
    st = os.stat(path)
    index = build_index_from_file(path, "codex", SESSION, mtime_ns=st.st_mtime_ns, size=st.st_size)
    appender = TranscriptIndexAppender("codex", SESSION, path)

    hydrated = appender.hydrate_from_index(
        index=index,
        state=RenderState(),
        current_id=None,
        next_parser_index=index.next_parser_index or 0,
        next_raw_line_no=index.next_raw_line_no or 0,
    )

    assert hydrated is appender
    snapshot = appender.snapshot(mtime_ns=st.st_mtime_ns, size=st.st_size)
    assert snapshot.parsed_message_count == index.parsed_message_count
    assert snapshot.next_parser_index == index.next_parser_index
    assert snapshot.next_raw_line_no == index.next_raw_line_no


def test_sidecar_round_trips_stats_and_resume_metadata(tmp_path: Path) -> None:
    lines = _codex_lines()
    path = _write(tmp_path, "codex-resume", lines)
    st = os.stat(path)
    index = build_index_from_file(path, "codex", SESSION, mtime_ns=st.st_mtime_ns, size=st.st_size)
    index.parser_state = {"pending_tool_search_use_ids": ["call-search"]}

    persist_index_sidecar(path, index)
    loaded = load_index_sidecar(
        path, "codex", SESSION, seek_mode="byte", mtime_ns=st.st_mtime_ns, size=st.st_size
    )

    assert loaded is not None
    assert (
        load_index_sidecar(
            path,
            "codex",
            "other-session",
            seek_mode="byte",
            mtime_ns=st.st_mtime_ns,
            size=st.st_size,
        )
        is None
    )
    assert loaded.session_stats == index.session_stats
    assert loaded.session_stats == {
        "message_count": 7,
        "turn_count": 3,
        "tool_call_count": 1,
        "last_assistant_content": "you are welcome",
    }
    assert loaded.next_parser_index == index.next_parser_index
    assert loaded.next_parser_index == loaded.parsed_message_count
    assert loaded.next_raw_line_no == index.next_raw_line_no
    assert loaded.safe_to_start_event == index.safe_to_start_event
    assert loaded.parser_state == {"pending_tool_search_use_ids": ["call-search"]}


def test_legacy_sidecar_without_stats_loads_with_resume_fallbacks(tmp_path: Path) -> None:
    lines = _codex_lines()
    path = _write(tmp_path, "codex-legacy", lines)
    st = os.stat(path)
    index = build_index_from_file(path, "codex", SESSION, mtime_ns=st.st_mtime_ns, size=st.st_size)
    persist_index_sidecar(path, index)
    sidecar = _index_sidecar_path(Path(os.environ["GOBBY_HOME"]), path)
    payload = json.loads(sidecar.read_text(encoding="utf-8"))
    for key in (
        "session_stats",
        "next_parser_index",
        "next_raw_line_no",
        "safe_to_start_event",
    ):
        payload.pop(key, None)
    sidecar.write_text(json.dumps(payload), encoding="utf-8")

    loaded = load_index_sidecar(
        path, "codex", SESSION, seek_mode="byte", mtime_ns=st.st_mtime_ns, size=st.st_size
    )

    assert loaded is not None
    assert loaded.session_stats is None
    assert loaded.next_parser_index == loaded.parsed_message_count
    assert loaded.next_raw_line_no == loaded.raw_record_count
    assert loaded.safe_to_start_event is True


@pytest.mark.asyncio
async def test_index_cache_evicts_beyond_capacity(tmp_path: Path) -> None:
    clear_index_cache()
    # Build more distinct snapshots than the cache holds; the first must evict.
    paths = []
    for i in range(INDEX_CACHE_MAX_ENTRIES + 3):
        path = _write(tmp_path, f"codex-{i}", _codex_lines())
        st = os.stat(path)
        await get_or_build_index(path, "codex", SESSION, mtime_ns=st.st_mtime_ns, size=st.st_size)
        paths.append((path, st))

    from gobby.sessions.transcript_index import _INDEX_CACHE

    assert len(_INDEX_CACHE) == INDEX_CACHE_MAX_ENTRIES
    clear_index_cache()


def test_metadata_excluded_from_display_counts_but_counted_for_parser_position(
    tmp_path: Path,
) -> None:
    """parsed_message_count / role_message_counts exclude session metadata (native
    titles + the unmodeled-record sentinel), while next_parser_index counts every
    record so resume offsets stay correct. The two legitimately diverge, and the
    divergence survives a sidecar round-trip."""
    lines = [
        json.dumps(
            {
                "type": "assistant",
                "message": {"content": [{"type": "text", "text": "hello"}]},
                "timestamp": "2024-01-01T12:00:00Z",
            }
        ),
        json.dumps({"type": "brand-new-envelope", "x": 1, "timestamp": "2024-01-01T12:00:01Z"}),
        json.dumps({"type": "ai-title", "aiTitle": "A title", "timestamp": "2024-01-01T12:00:02Z"}),
    ]
    path = _write(tmp_path, "claude-meta", lines)
    st = os.stat(path)
    index = build_index_from_file(path, "claude", SESSION, mtime_ns=st.st_mtime_ns, size=st.st_size)

    # Only the assistant text is a conversation message.
    assert index.parsed_message_count == 1
    assert index.role_message_counts == {"assistant": 1}
    assert index.total_groups == 1
    # All three records advance parser position; resume must not re-parse them.
    assert index.next_parser_index == 3
    assert index.next_parser_index > index.parsed_message_count

    persist_index_sidecar(path, index)
    loaded = load_index_sidecar(
        path, "claude", SESSION, seek_mode="byte", mtime_ns=st.st_mtime_ns, size=st.st_size
    )
    assert loaded is not None
    assert loaded.parsed_message_count == 1
    assert loaded.next_parser_index == 3
    assert loaded.next_parser_index > loaded.parsed_message_count


def _grok_event(update: dict[str, object]) -> str:
    return json.dumps(
        {
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {"sessionId": "grok-session", "update": update},
            "timestamp": "2026-05-22T22:22:00Z",
        }
    )


def _grok_boundary_lines() -> list[str]:
    """Two grok assistant texts plus one completed-turn boundary.

    The extra in-flight assistant text must not increment turn count: the
    parser still reports one completed turn.
    """
    return [
        _grok_event(
            {
                "sessionUpdate": "user_message_chunk",
                "content": {"type": "text", "text": "Run pwd"},
            }
        ),
        _grok_event(
            {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "Checking."},
            }
        ),
        _grok_event(
            {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "Done."},
            }
        ),
        _grok_event(
            {
                "sessionUpdate": "turn_completed",
                "stop_reason": "end_turn",
                "prompt_id": "prompt-1",
            }
        ),
    ]


def test_grok_boundary_records_feed_sidecar_stats(tmp_path: Path) -> None:
    lines = _grok_boundary_lines()
    path = _write(tmp_path, "grok-boundary", lines)
    st = os.stat(path)
    index = build_index_from_file(path, "grok", SESSION, mtime_ns=st.st_mtime_ns, size=st.st_size)

    assert index.parsed_message_count == 3
    assert index.role_message_counts == {"user": 1, "assistant": 2}
    assert index.session_stats == {
        "message_count": 3,
        "turn_count": 1,
        "tool_call_count": 0,
        "last_assistant_content": "Done.",
    }
    # Boundary still advances parser position even though it is not a display message.
    assert index.next_parser_index == 4
    assert index.next_parser_index > index.parsed_message_count

    persist_index_sidecar(path, index)
    loaded = load_index_sidecar(
        path, "grok", SESSION, seek_mode="byte", mtime_ns=st.st_mtime_ns, size=st.st_size
    )
    assert loaded is not None
    assert loaded.session_stats == index.session_stats

    session_manager = MagicMock()
    processor = SessionMessageProcessor(MagicMock(), session_manager=session_manager)
    processor.register_session(SESSION, path, source="grok")

    session_manager.update_stats.assert_called_once_with(
        SESSION,
        message_count=3,
        turn_count=1,
        tool_call_count=0,
        last_assistant_content="Done.",
    )


async def test_appender_snapshot_persists_off_the_event_loop(tmp_path: Path) -> None:
    """Persisting a sidecar re-hashes the whole indexed prefix, so it needs a thread.

    ``persist_index_sidecar`` reads and SHA-256s every indexed byte of the
    transcript. On a large transcript that held the daemon's loop for two
    seconds at a time, at 74% of the sampled loop-thread stacks (#20845).
    """
    processor = SessionMessageProcessor(MagicMock(), session_manager=MagicMock())
    transcript = tmp_path / "transcript.jsonl"
    transcript.write_text("{}\n", encoding="utf-8")
    st = os.stat(transcript)

    appender = MagicMock()
    appender.snapshot.return_value = object()
    persist_threads: list[int] = []

    def recording_persist(path: str, index: object) -> None:
        persist_threads.append(threading.get_ident())

    loop_thread = threading.get_ident()
    with patch.object(processor_stats, "persist_index_sidecar", recording_persist):
        await processor._persist_appender_snapshot(SESSION, str(transcript), appender, st)

    assert persist_threads, "the sidecar was never persisted"
    assert loop_thread not in persist_threads


def _session_scale_index(groups: int = 400) -> TranscriptIndex:
    """An index shaped like a long-lived session: one entry per rendered group."""
    timestamp = datetime(2024, 1, 1, 12, 0, 0, tzinfo=UTC)
    return TranscriptIndex(
        boundaries=[
            GroupBoundary(
                group_index=i,
                raw_line_start=i,
                byte_start=i * 100,
                parsed_index_start=i,
                resume_safe=True,
                role="user" if i % 2 == 0 else "assistant",
                timestamp=timestamp,
            )
            for i in range(groups)
        ],
        total_groups=groups,
        parsed_message_count=groups,
        raw_record_count=groups,
        source="claude",
        session_id=SESSION,
        seek_mode="byte",
        mtime_ns=1,
        size=groups * 100,
        tool_first_open={f"toolu_{i}": i for i in range(groups)},
        parsed_boundaries=[
            ParsedBoundary(
                raw_line_start=i,
                byte_start=i * 100,
                parsed_index_start=i,
                message_index_start=i,
                role_counts_start={"user": i // 2},
            )
            for i in range(0, groups, 128)
        ],
        role_message_counts={"user": groups - groups // 2, "assistant": groups // 2},
        session_stats=empty_message_stats(),
        next_parser_index=groups,
        next_raw_line_no=groups,
        safe_to_start_event=True,
    )


class TestAppenderCloneSharing:
    """The per-batch speculative clone must not cost O(session) (#20875).

    The processor clones the appender on its event loop once per transcript
    batch to have something to discard on failure. Deep-copying the index made
    every clone pay for the whole session's boundaries, parsed boundaries, and
    tool-call ids; instead the clone shares those grow-only containers, and
    whichever appender appends next spine-copies them first, off the loop.
    """

    def test_the_clone_shares_the_per_session_containers(self) -> None:
        appender = TranscriptIndexAppender("claude", SESSION, None)
        hydrate_appender_from_index(appender, _session_scale_index())

        cloned = appender.clone()

        assert cloned.index is not appender.index
        assert cloned.index.boundaries is appender.index.boundaries
        assert cloned.index.parsed_boundaries is appender.index.parsed_boundaries
        assert cloned.index.tool_first_open is appender.index.tool_first_open
        # Post-resume there are no pending stubs left to deep-copy, and the
        # resolved-id record rides along shared, exactly as in RenderState.
        assert cloned._state.pending_tool_calls == {}
        assert cloned._state.resolved_tool_call_ids is appender._state.resolved_tool_call_ids

    def test_appending_on_the_clone_never_reaches_the_survivor(self) -> None:
        appender = TranscriptIndexAppender("claude", SESSION, None)
        index = _session_scale_index()
        hydrate_appender_from_index(appender, index)
        groups_before = len(appender.index.boundaries)
        tools_before = dict(appender.index.tool_first_open)

        cloned = appender.clone()
        line = json.dumps(
            {
                "type": "user",
                "message": {"content": "one more prompt"},
                "timestamp": "2024-01-01T12:30:00Z",
            }
        )
        cloned.append_raw_lines(
            [RawLine(byte_offset=index.size, raw_line_no=groups_before, text=f"{line}\n")],
            mtime_ns=2,
            size=index.size + len(line) + 1,
        )

        # The clone made its own spines before mutating...
        assert cloned.index.boundaries is not appender.index.boundaries
        assert len(cloned.index.boundaries) == groups_before + 1
        # ...the entries themselves stayed shared objects rather than copies...
        assert cloned.index.boundaries[0] is appender.index.boundaries[0]
        # ...and the rollback survivor never saw the discarded batch's entries.
        assert len(appender.index.boundaries) == groups_before
        assert appender.index.tool_first_open == tools_before

    def test_both_sides_of_a_clone_unshare_before_appending(self) -> None:
        """The survivor is re-fed the batch after a rollback; it must unshare too."""
        appender = TranscriptIndexAppender("claude", SESSION, None)
        index = _session_scale_index()
        hydrate_appender_from_index(appender, index)
        discarded = appender.clone()
        groups_before = len(discarded.index.boundaries)

        line = json.dumps(
            {
                "type": "user",
                "message": {"content": "the re-fed prompt"},
                "timestamp": "2024-01-01T12:31:00Z",
            }
        )
        appender.append_raw_lines(
            [RawLine(byte_offset=index.size, raw_line_no=groups_before, text=f"{line}\n")],
            mtime_ns=2,
            size=index.size + len(line) + 1,
        )

        assert appender.index.boundaries is not discarded.index.boundaries
        assert len(appender.index.boundaries) == groups_before + 1
        assert len(discarded.index.boundaries) == groups_before
