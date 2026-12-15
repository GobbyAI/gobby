"""The committed activation corpus is what Python's activate route does today.

``crates/gruntime/tests/activation.rs`` runs the native route against the same corpus and the
same fakes, so equal rows mean equal answers, writes and requests. A row marked ``declared``
holds the native body for an invalid request, which Python's FastAPI validation answers with a
list instead (D17), so only its body is left out here.
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest

from tests.servers.routes import generate_endpoint_activation_corpus as corpus

pytestmark = pytest.mark.integration


@pytest.fixture(scope="module")
def committed() -> dict[str, Any]:
    document: dict[str, Any] = json.loads(corpus.OUTPUT.read_text(encoding="utf-8"))
    return document


def _comparable(row: dict[str, Any]) -> dict[str, Any]:
    if not row.get("declared"):
        return row
    return {**row, "expected": {**row["expected"], "body": None}}


@pytest.mark.parametrize("case", corpus.CASES, ids=lambda case: case.name)
async def test_cases_match_python_route(
    case: corpus.Case, committed: dict[str, Any], tmp_path: Path
) -> None:
    """Python's route gives the row's status, body, rows, secrets, notifications and fake log."""
    case_dir = tmp_path.resolve() / "case"
    case_dir.mkdir()
    rows = [
        _comparable(
            {**row, "expected": {**row["expected"], "log": corpus.expected_log(committed, row)}}
        )
        for row in committed["cases"]
        if row["name"] == case.name
    ]

    recorded = await corpus.record_case(case, case_dir)

    assert [_comparable(json.loads(json.dumps(recorded)))] == rows


def test_corpus_holds_each_generated_case_once(committed: dict[str, Any]) -> None:
    names = [row["name"] for row in committed["cases"]]
    assert names == [case.name for case in corpus.CASES]
    assert len(set(names)) == len(names)
    used = {index for row in committed["cases"] for index in row["expected"]["log"]}
    assert used == set(range(len(committed["log_entries"])))
    assert committed["base_env"] == corpus.BASE_ENV
    declared = [row["name"] for row in committed["cases"] if row.get("declared")]
    assert declared == [case.name for case in corpus.CASES if case.declared]
