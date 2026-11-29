"""A seat sets and clears its own status line; no other session's line is reachable."""

from __future__ import annotations

import asyncio
import json
import uuid
from collections.abc import Callable
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from unittest.mock import MagicMock

import pytest

from gobby.config.sessions import SessionLifecycleConfig
from gobby.mcp_proxy.tools.internal import InternalToolRegistry
from gobby.mcp_proxy.tools.sessions import create_session_messages_registry
from gobby.mcp_proxy.tools.sessions._status_line import register_status_line_tools
from gobby.sessions.lifecycle import SessionLifecycleManager
from gobby.sessions.processor import SessionMessageProcessor
from gobby.sessions.processor_lifecycle import SessionFlushResult
from gobby.sessions.transcript_index import discard_index_sidecar
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.sessions import SessionManager
from gobby.utils.session_context import session_context_for_test
from tests.config_runtime_helpers import static_session_capture
from tests.storage.tasks.test_sweep_stale_claims import _make_session

pytestmark = pytest.mark.unit

STATUS_LINE_CAP = 120


@pytest.mark.parametrize("processor_available", [False, True], ids=["disabled", "unregistered"])
async def test_seat_can_set_status_without_an_active_transcript_consumer(
    processor_available: bool,
) -> None:
    manager = MagicMock(spec=SessionManager)
    manager.resolve_session_reference.return_value = "seat"
    manager.get.return_value = SimpleNamespace(id="seat", transcript_path="/seat/transcript.jsonl")
    manager.set_status_line.return_value = True
    processor = None
    if processor_available:
        processor = MagicMock(spec=SessionMessageProcessor)
        processor.flush_session.return_value = SessionFlushResult(
            flushed=False, error="session is not registered"
        )
    registry = create_session_messages_registry(
        session_manager=manager, transcript_processor_resolver=lambda: processor
    )

    with session_context_for_test("seat"):
        result = await registry.call("set_status_line", {"status_line": "Waiting for input"})

    assert result["success"] is True
    manager.set_status_line.assert_called_once_with("seat", "Waiting for input")


class _TestRegistry(InternalToolRegistry):
    def get_tool(self, name: str) -> Callable[..., Any]:
        return self._tools[name].func


def _registry(temp_db: HubDatabase) -> _TestRegistry:
    registry = _TestRegistry(name="gobby-sessions", description="test")
    register_status_line_tools(registry, SessionManager(temp_db))
    return registry


def _seat(temp_db: HubDatabase, project: dict[str, Any]) -> str:
    session_id = str(uuid.uuid4())
    _make_session(temp_db, project, session_id, "active")
    return session_id


def _stored(temp_db: HubDatabase, session_id: str) -> str | None:
    row = temp_db.fetchone("SELECT status_line FROM sessions WHERE id = %s", (session_id,))
    assert row is not None
    status_line: str | None = row["status_line"]
    return status_line


@pytest.mark.parametrize("clear_input", [None, " \x1b \u202e \x07 "])
def test_seat_sets_and_clears_its_own_status_line(
    temp_db: HubDatabase, sample_project: dict[str, Any], clear_input: str | None
) -> None:
    seat = _seat(temp_db, sample_project)
    set_tool = _registry(temp_db).get_tool("set_status_line")

    with session_context_for_test(seat):
        set_result = asyncio.run(set_tool(status_line="Reviewing #25480"))
        stored = _stored(temp_db, seat)
        cleared = asyncio.run(set_tool(status_line=clear_input))

    assert (set_result["success"], set_result["session_id"]) == (True, seat)
    assert stored == "Reviewing #25480"
    assert (cleared["success"], _stored(temp_db, seat)) == (True, None)


def test_naming_the_callers_own_session_is_allowed(
    temp_db: HubDatabase, sample_project: dict[str, Any]
) -> None:
    seat = _seat(temp_db, sample_project)
    set_tool = _registry(temp_db).get_tool("set_status_line")

    with session_context_for_test(seat):
        result = asyncio.run(set_tool(status_line="Waiting on review", session_id=seat))

    assert (result["success"], _stored(temp_db, seat)) == (True, "Waiting on review")


def test_a_seat_cannot_set_another_sessions_line(
    temp_db: HubDatabase, sample_project: dict[str, Any]
) -> None:
    seat = _seat(temp_db, sample_project)
    other = _seat(temp_db, sample_project)
    set_tool = _registry(temp_db).get_tool("set_status_line")

    with session_context_for_test(seat):
        refused = asyncio.run(set_tool(status_line="Taking over", session_id=other))

    assert (refused["success"], refused["error_code"]) == (
        False,
        "status_line_target_forbidden",
    )
    assert _stored(temp_db, other) is None


def test_a_call_without_session_context_is_refused(
    temp_db: HubDatabase, sample_project: dict[str, Any]
) -> None:
    seat = _seat(temp_db, sample_project)
    set_tool = _registry(temp_db).get_tool("set_status_line")

    refused = asyncio.run(set_tool(status_line="Working"))

    assert (refused["success"], refused["error_code"]) == (False, "status_line_caller_unknown")
    assert _stored(temp_db, seat) is None


def test_a_line_past_the_cap_is_refused_and_the_last_line_stays(
    temp_db: HubDatabase, sample_project: dict[str, Any]
) -> None:
    seat = _seat(temp_db, sample_project)
    set_tool = _registry(temp_db).get_tool("set_status_line")

    with session_context_for_test(seat):
        asyncio.run(set_tool(status_line="Kept"))
        refused = asyncio.run(set_tool(status_line="x" * (STATUS_LINE_CAP + 1)))

    assert (refused["success"], refused["error_code"]) == (False, "status_line_too_long")
    assert _stored(temp_db, seat) == "Kept"


def _append_assistant_text(transcript: Path, text: str) -> None:
    record = {
        "type": "assistant",
        "uuid": str(uuid.uuid4()),
        "timestamp": "2026-10-01T12:00:00Z",
        "message": {"role": "assistant", "content": [{"type": "text", "text": text}]},
    }
    with transcript.open("a", encoding="utf-8") as stream:
        stream.write(json.dumps(record) + "\n")


@pytest.mark.asyncio
async def test_pending_assistant_text_is_flushed_before_setting_the_override(
    temp_db: HubDatabase, sample_project: dict[str, Any], tmp_path: Path
) -> None:
    seat = _seat(temp_db, sample_project)
    manager = SessionManager(temp_db)
    processor = SessionMessageProcessor(temp_db, session_manager=manager)
    transcript = tmp_path / "active.jsonl"
    transcript.touch()
    processor.register_session(seat, str(transcript), source="claude")
    assert (await processor.flush_session(seat)).flushed
    registry = create_session_messages_registry(
        session_manager=manager, transcript_processor=processor
    )

    _append_assistant_text(transcript, "Written before the tool call")
    with session_context_for_test(seat):
        result = await registry.call("set_status_line", {"status_line": "Running verification"})
    assert result["success"] is True

    assert (await processor.flush_session(seat)).flushed
    assert _stored(temp_db, seat) == "Running verification"

    _append_assistant_text(transcript, "Written after the tool call")
    assert (await processor.flush_session(seat)).flushed
    assert _stored(temp_db, seat) is None


@pytest.mark.parametrize("reread", ["replacement", "missing_sidecar"])
@pytest.mark.asyncio
async def test_rereading_transcript_history_preserves_the_override(
    temp_db: HubDatabase, sample_project: dict[str, Any], tmp_path: Path, reread: str
) -> None:
    seat = _seat(temp_db, sample_project)
    manager = SessionManager(temp_db)
    processor = SessionMessageProcessor(temp_db, session_manager=manager)
    transcript = tmp_path / "active.jsonl"
    _append_assistant_text(transcript, "Earlier work")
    processor.register_session(seat, str(transcript), source="claude")
    assert (await processor.flush_session(seat)).flushed
    assert manager.set_status_line(seat, "Running verification")

    if reread == "replacement":
        replacement = tmp_path / "replacement.jsonl"
        _append_assistant_text(replacement, "Rewritten earlier work")
        replacement.replace(transcript)
    else:
        discard_index_sidecar(str(transcript))
        processor = SessionMessageProcessor(temp_db, session_manager=manager)
        processor.register_session(seat, str(transcript), source="claude")

    assert (await processor.flush_session(seat)).flushed
    assert _stored(temp_db, seat) == "Running verification"

    _append_assistant_text(transcript, "New work")
    assert (await processor.flush_session(seat)).flushed
    assert _stored(temp_db, seat) is None


@pytest.mark.asyncio
async def test_expiry_reprocess_corrects_the_message_and_preserves_the_override(
    temp_db: HubDatabase, sample_project: dict[str, Any], tmp_path: Path
) -> None:
    seat = _seat(temp_db, sample_project)
    manager = SessionManager(temp_db)
    manager.update_stats(seat, last_assistant_content="Stale text")
    assert manager.set_status_line(seat, "Running verification")
    transcript = tmp_path / "completed.jsonl"
    _append_assistant_text(transcript, "Corrected final text")
    lifecycle = SessionLifecycleManager(temp_db, static_session_capture(SessionLifecycleConfig()))

    await lifecycle._process_session_transcript(seat, str(transcript))

    current = manager.get(seat)
    assert current is not None
    assert current.last_assistant_content == "Corrected final text"
    assert _stored(temp_db, seat) == "Running verification"
