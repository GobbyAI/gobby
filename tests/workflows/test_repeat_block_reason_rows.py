"""A repeated identical block reason collapses within a turn: rows shared with the Rust engine.

Python's engine replays each row of the shared fixture. The Rust test
``crates/gworkflows/tests/rule_1b_repeat_block_reason.rs`` replays the same rows, so the
two engines must produce the same decisions and the same reason bytes.
"""

from __future__ import annotations

import json
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

import pytest

from gobby.hooks.events import HookEvent, HookEventType, SessionSource
from gobby.storage.definitions.rules import RuleDefinitionManager
from gobby.storage.hub.protocol import HubDatabase
from gobby.workflows.definitions import RuleDefinitionBody
from gobby.workflows.engine.core import RuleEngine

_ROWS: list[dict[str, Any]] = json.loads(
    (
        Path(__file__).resolve().parents[2]
        / "crates/gworkflows/tests/fixtures/repeat_block_reason_rows.json"
    ).read_text(encoding="utf-8")
)["rows"]

# Session ids are native uuid columns; each fixture session name gets its own id.
_SESSIONS = {
    "x": "11111111-1111-4111-8111-111111111111",
    "y": "22222222-2222-4222-8222-222222222222",
}


@pytest.mark.asyncio
@pytest.mark.parametrize("row", _ROWS, ids=[row["id"] for row in _ROWS])
async def test_repeat_block_reason_rows(temp_db: HubDatabase, row: dict[str, Any]) -> None:
    manager = RuleDefinitionManager(temp_db)
    for rule in row["rules"]:
        body = {key: value for key, value in rule.items() if key != "name"}
        manager.create(
            name=rule["name"],
            definition_json=RuleDefinitionBody.model_validate(body).model_dump(),
            priority=100,
            enabled=True,
            sources=None,
            tags=["default"],
        )
    engine = RuleEngine(temp_db)
    variables: dict[str, dict[str, Any]] = {name: {} for name in _SESSIONS}
    observed = []
    for step in row["steps"]:
        session_id = _SESSIONS[step["session"]]
        event = HookEvent(
            event_type=HookEventType(step["event"]["type"]),
            session_id=session_id,
            source=SessionSource.CLAUDE,
            timestamp=datetime.now(UTC),
            data=dict(step["event"]["data"]),
        )
        response = await engine.evaluate(
            event, session_id=session_id, variables=variables[step["session"]]
        )
        observed.append({"decision": response.decision, "reason": response.reason})

    expected = [
        {"decision": step["expect"]["decision"], "reason": step["expect"].get("reason")}
        for step in row["steps"]
    ]
    assert observed == expected
