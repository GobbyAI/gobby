"""The before_tool atomicity notice for skill fetch directives: rows shared with the Rust engine.

Python's engine replays each row of the shared fixture. The Rust test
``crates/gworkflows/tests/rule_1b_skill_block_reason.rs`` replays the same rows, so the
two engines must produce the same decisions, the same reason bytes and the same recorded
block state. The ``exits`` pin the proxy and refusal exits with Python's formatter.
"""

from __future__ import annotations

import json
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

import pytest

from gobby.hooks.events import HookEvent, HookEventType, SessionSource
from gobby.skills.formatting import SKILL_BLOCK_ATOMICITY_NOTICE, format_skill_block_reason
from gobby.storage.definitions.rules import RuleDefinitionManager
from gobby.storage.hub.protocol import HubDatabase
from gobby.workflows.definitions import RuleDefinitionBody
from gobby.workflows.engine.core import RuleEngine

_FIXTURE: dict[str, Any] = json.loads(
    (
        Path(__file__).resolve().parents[2]
        / "crates/gworkflows/tests/fixtures/skill_block_reason_rows.json"
    ).read_text(encoding="utf-8")
)
_ROWS: list[dict[str, Any]] = _FIXTURE["rows"]
_EXITS: list[dict[str, Any]] = _FIXTURE["exits"]

# Session ids are native uuid columns; each fixture session name gets its own id.
_SESSIONS = {"x": "33333333-3333-4333-8333-333333333333"}


def test_fixture_notice_is_the_python_notice() -> None:
    assert _FIXTURE["notice"] == SKILL_BLOCK_ATOMICITY_NOTICE


@pytest.mark.asyncio
@pytest.mark.parametrize("row", _ROWS, ids=[row["id"] for row in _ROWS])
async def test_skill_block_reason_rows(temp_db: HubDatabase, row: dict[str, Any]) -> None:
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
    expected = []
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
        recorded = step["expect"].get("variables", {})
        observed.append(
            {
                "decision": response.decision,
                "reason": response.reason,
                "variables": {key: variables[step["session"]].get(key) for key in recorded},
            }
        )
        expected.append(
            {
                "decision": step["expect"]["decision"],
                "reason": step["expect"].get("reason"),
                "variables": recorded,
            }
        )
    assert observed == expected


@pytest.mark.parametrize("case", _EXITS, ids=[case["id"] for case in _EXITS])
def test_skill_block_reason_exits(case: dict[str, Any]) -> None:
    assert format_skill_block_reason(case["input"]) == case["expect"]
