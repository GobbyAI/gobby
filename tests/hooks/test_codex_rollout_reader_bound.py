"""Codex rollout readers keep verified progress for every concurrently active session."""

from __future__ import annotations

import json
import os
from collections.abc import Callable, Iterator
from pathlib import Path
from typing import Any

import pytest

from gobby.adapters.codex_impl import hooks_adapter, native_exec_failures
from gobby.adapters.codex_impl.hooks_adapter import _pending_shell_lookup
from gobby.adapters.codex_impl.native_exec_failures import failed_native_outer_calls
from gobby.sessions.transcripts.base import ParsedMessage, ParsedToolEvent
from gobby.sessions.transcripts.codex import CodexTranscriptParser

pytestmark = pytest.mark.unit

# More concurrently active Codex sessions than the shared transcript-index cache holds; the
# 2026-12-17 live peak was 35 distinct rollouts within ten minutes and 40 within four hours.
ACTIVE_ROLLOUTS = 40


@pytest.fixture(autouse=True)
def _fresh_readers() -> Iterator[None]:
    hooks_adapter._shell_proof_reader.cache_clear()
    native_exec_failures._failure_reader.cache_clear()
    yield
    hooks_adapter._shell_proof_reader.cache_clear()
    native_exec_failures._failure_reader.cache_clear()


def _line(record: dict[str, Any]) -> str:
    return json.dumps(record) + "\n"


def _exec_call(call_id: str, workdir: Path) -> str:
    source = (
        f'text(await tools.exec_command({{cmd:"pwd",workdir:{json.dumps(str(workdir))},'
        "yield_time_ms:1000,max_output_tokens:1800}));"
    )
    payload = {"type": "custom_tool_call", "name": "exec", "call_id": call_id, "input": source}
    return _line({"type": "response_item", "payload": payload})


def _event(index: int) -> str:
    return _line({"type": "event_msg", "payload": {"type": "token_count", "index": index}})


def _failure_receipt(call_id: str) -> str:
    output = [
        {"type": "input_text", "text": "Script failed\nWall time 0.1 seconds\nOutput:\n"},
        {"type": "input_text", "text": "Script error:\nexec_command failed: CreateProcess"},
    ]
    payload = {"type": "custom_tool_call_output", "call_id": call_id, "output": output}
    return _line({"type": "response_item", "payload": payload})


@pytest.fixture
def parsed_records(monkeypatch: pytest.MonkeyPatch) -> list[int]:
    """Line numbers the shell-proof parser was handed, in order."""
    seen: list[int] = []
    parse = CodexTranscriptParser.parse_record

    def counting(
        parser: CodexTranscriptParser, data: dict[str, Any], index: int
    ) -> ParsedMessage | ParsedToolEvent | None:
        seen.append(index)
        return parse(parser, data, index)

    monkeypatch.setattr(CodexTranscriptParser, "parse_record", counting)
    return seen


def _rollouts(tmp_path: Path) -> list[Path]:
    paths = []
    for index in range(ACTIVE_ROLLOUTS):
        rollout = tmp_path / f"rollout-{index:02d}.jsonl"
        rollout.write_text(_event(0) + _exec_call(f"call-{index}", tmp_path))
        paths.append(rollout)
    return paths


def test_shell_proof_parses_only_appended_records_across_active_rollouts(
    tmp_path: Path, parsed_records: list[int]
) -> None:
    rollouts = _rollouts(tmp_path)
    for index, rollout in enumerate(rollouts):
        assert _pending_shell_lookup(str(rollout), "pwd").outer_call_id == f"call-{index}"
    assert len(parsed_records) == 2 * ACTIVE_ROLLOUTS

    parsed_records.clear()
    for index, rollout in enumerate(rollouts):
        assert _pending_shell_lookup(str(rollout), "pwd").outer_call_id == f"call-{index}"
    assert parsed_records == []

    for rollout in rollouts:
        with rollout.open("a") as stream:
            stream.write(_event(1))
    for index, rollout in enumerate(rollouts):
        assert _pending_shell_lookup(str(rollout), "pwd").outer_call_id == f"call-{index}"
    assert parsed_records == [2] * ACTIVE_ROLLOUTS


def test_failure_proof_decodes_only_appended_records_across_active_rollouts(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    rollouts = []
    for index in range(ACTIVE_ROLLOUTS):
        rollout = tmp_path / f"rollout-{index:02d}.jsonl"
        rollout.write_text(_event(0) + _failure_receipt(f"call-{index}"))
        rollouts.append(rollout)
    decoded: list[int] = []
    loads = json.loads

    def counting(text: str | bytes | bytearray, **kwargs: Any) -> Any:
        decoded.append(len(text))
        return loads(text, **kwargs)

    monkeypatch.setattr(json, "loads", counting)
    for index, rollout in enumerate(rollouts):
        assert failed_native_outer_calls(str(rollout), {f"call-{index}"}) == {f"call-{index}"}
    assert len(decoded) == 2 * ACTIVE_ROLLOUTS

    decoded.clear()
    for index, rollout in enumerate(rollouts):
        assert failed_native_outer_calls(str(rollout), {f"call-{index}"}) == {f"call-{index}"}
    assert decoded == []

    for rollout in rollouts:
        with rollout.open("a") as stream:
            stream.write(_event(1))
    for index, rollout in enumerate(rollouts):
        assert failed_native_outer_calls(str(rollout), {f"call-{index}"}) == {f"call-{index}"}
    assert decoded == [len(_event(1))] * ACTIVE_ROLLOUTS


def _truncate(rollout: Path, replacement: str) -> None:
    with rollout.open("r+") as stream:
        stream.truncate(0)
        stream.write(replacement)


def _replace(rollout: Path, replacement: str) -> None:
    staged = rollout.with_suffix(".staged")
    staged.write_text(replacement)
    os.replace(staged, rollout)


def _rotate(rollout: Path, replacement: str) -> None:
    rollout.rename(rollout.with_suffix(".1"))
    rollout.write_text(replacement)


@pytest.mark.parametrize("change", [_truncate, _replace, _rotate])
def test_changed_rollout_is_parsed_again_from_the_start_with_many_live_readers(
    tmp_path: Path, parsed_records: list[int], change: Callable[[Path, str], None]
) -> None:
    rollouts = _rollouts(tmp_path)
    for rollout in rollouts:
        _pending_shell_lookup(str(rollout), "pwd")
    target = rollouts[-1]
    moved = tmp_path / "moved"
    moved.mkdir()
    # Shorter than the verified prefix, so no stale byte count can line up with it.
    change(target, _exec_call("fresh", moved))
    parsed_records.clear()
    lookup = _pending_shell_lookup(str(target), "pwd")
    assert lookup.outer_call_id == "fresh"
    assert lookup.workdir == str(moved)
    assert parsed_records == [0]
