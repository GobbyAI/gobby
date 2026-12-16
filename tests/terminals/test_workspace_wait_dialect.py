"""Python reference for the workspace pane wait matcher compatibility table."""

import json
from pathlib import Path
from typing import NotRequired, TypedDict

import pytest

from gobby.agents.detection.safe_regex import RegexOutcome, compile_safe_regex


class DialectCase(TypedDict):
    name: str
    pattern: str
    text: str
    python_match: bool
    native_refusal: NotRequired[str]


TABLE = (
    Path(__file__).resolve().parents[2]
    / "crates/gterminals/src/workspace/tests/pane_wait_dialect.json"
)
CASES: list[DialectCase] = json.loads(TABLE.read_text(encoding="utf-8"))


@pytest.mark.unit
@pytest.mark.parametrize("case", CASES, ids=[case["name"] for case in CASES])
def test_workspace_wait_dialect_python_reference(case: DialectCase) -> None:
    outcome = compile_safe_regex(case["pattern"]).search(case["text"]).outcome
    expected = RegexOutcome.MATCH if case["python_match"] else RegexOutcome.NO_MATCH
    assert outcome is expected
