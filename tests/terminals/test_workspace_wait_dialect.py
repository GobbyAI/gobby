"""Python reference for the workspace pane wait matcher compatibility table."""

import json
from pathlib import Path
from typing import NotRequired, TypedDict

import pytest

from gobby.agents.detection.safe_regex import InvalidPatternError, RegexOutcome, compile_safe_regex


class DialectCase(TypedDict):
    name: str
    pattern: str
    text: str
    python_match: bool | None
    python_timeout: NotRequired[bool]
    native_refusal: NotRequired[str]


TABLE = (
    Path(__file__).resolve().parents[2]
    / "crates/gterminals/src/workspace/tests/pane_wait_dialect.json"
)
CASES: list[DialectCase] = json.loads(TABLE.read_text(encoding="utf-8"))


@pytest.mark.unit
@pytest.mark.parametrize("case", CASES, ids=[case["name"] for case in CASES])
def test_workspace_wait_dialect_python_reference(case: DialectCase) -> None:
    python_match = case["python_match"]
    if case.get("python_timeout"):
        outcome = compile_safe_regex(case["pattern"]).search(case["text"]).outcome
        assert outcome is RegexOutcome.PATTERN_TIMEOUT
        return
    if python_match is None:
        with pytest.raises(InvalidPatternError, match="invalid regular expression"):
            compile_safe_regex(case["pattern"])
        return
    outcome = compile_safe_regex(case["pattern"]).search(case["text"]).outcome
    expected = RegexOutcome.MATCH if python_match else RegexOutcome.NO_MATCH
    assert outcome is expected
