"""Companion source witnesses; the P0 pipeline recordings remain untouched."""

from __future__ import annotations

import json
import logging
import time
from collections import deque
from datetime import UTC, datetime
from pathlib import Path
from typing import TypedDict, cast

import pytest

from gobby.hooks import compaction_ownership, health_gate
from gobby.hooks.events import HookEvent, HookEventType, SessionSource

FIXTURE = Path(__file__).parent / "pipeline" / "hook1_manager_cases.json"
NOW = datetime(2026, 1, 1, tzinfo=UTC)


class HealthCase(TypedDict):
    id: str
    event_type: str
    refresh: list[bool]
    restart: str | None
    reason: str | None
    expect: dict[str, object]


class ManagerCases(TypedDict):
    health: list[HealthCase]
    compaction: dict[str, object]


CASES = cast(ManagerCases, json.loads(FIXTURE.read_text(encoding="utf-8")))


class RecordedHealth:
    def __init__(self, refresh: list[bool], calls: list[str | float], reason: str | None) -> None:
        self.refresh = deque(refresh)
        self.calls = calls
        self.reason = reason

    def get_cached_status(self) -> tuple[bool, str | None, str, str | None]:
        self.calls.append("cached")
        return False, None, "unhealthy", self.reason

    def check_now(self) -> bool:
        self.calls.append("check")
        return self.refresh.popleft()


def _event(kind: HookEventType, data: dict[str, object]) -> HookEvent:
    return HookEvent(
        event_type=kind,
        session_id="synthetic-session",
        source=SessionSource.CLAUDE,
        timestamp=NOW,
        data=data,
    )


@pytest.mark.parametrize("row", CASES["health"], ids=[row["id"] for row in CASES["health"]])
def test_python_records_hook1_manager_cases(
    monkeypatch: pytest.MonkeyPatch, row: HealthCase
) -> None:
    calls: list[str | float] = []
    monitor = RecordedHealth(row["refresh"], calls, row["reason"])

    def restart_source() -> str | None:
        calls.append("restart")
        return row["restart"]

    monkeypatch.setattr(time, "sleep", calls.append)
    monkeypatch.setattr(health_gate, "_planned_restart_source", restart_source)
    event = _event(HookEventType(row["event_type"]), {})
    decision: str | None = None
    raised: str | None = None
    reason: str | None = None
    try:
        response = health_gate.ensure_daemon_ready(event, monitor, logging.getLogger(__name__))
        if response is not None:
            decision = response.decision
            reason = response.reason
    except health_gate.DaemonNotReadyError as exc:
        raised = str(exc)
    assert {"calls": calls, "decision": decision, "raised": raised, "reason": reason} == row[
        "expect"
    ]
    assert not monitor.refresh


def test_python_records_hook1_compaction(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    monkeypatch.setattr(compaction_ownership, "_receive_time", lambda: NOW)
    transcript = tmp_path / "main.jsonl"
    transcript.write_text(
        json.dumps({"subtype": "compact_boundary", "uuid": "old", "timestamp": NOW.isoformat()})
        + "\n",
        encoding="utf-8",
    )
    manager = compaction_ownership.CompactionOwnership()
    held: list[str] = []
    for kind in (
        HookEventType.PRE_COMPACT,
        HookEventType.SESSION_START,
        HookEventType.POST_COMPACT,
    ):
        delivery = _event(
            kind, {"trigger": "auto", "source": "compact", "transcript_path": str(transcript)}
        )
        replays, is_held = manager.route(delivery)
        assert not replays
        if is_held:
            held.append(kind.value)
    with transcript.open("a", encoding="utf-8") as handle:
        handle.write(
            json.dumps({"subtype": "compact_boundary", "uuid": "new", "timestamp": NOW.isoformat()})
            + "\n"
        )
    replays, settling_held = manager.route(
        _event(HookEventType.BEFORE_AGENT, {"transcript_path": str(transcript)})
    )
    assert {
        "held": held,
        "replayed": [event.event_type.value for event in replays],
        "settling_held": settling_held,
        "replay_marked": [
            event.metadata.get(compaction_ownership.REPLAY_FLAG) for event in replays
        ],
    } == CASES["compaction"]
