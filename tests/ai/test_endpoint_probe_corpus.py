"""The committed probe corpus is what Python's generation-endpoint probes do today.

``crates/gruntime/tests/endpoint_probe.rs`` runs the native client against the same corpus
and the same fakes, so equal rows mean equal outcomes, requests and retry delays.
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest

from tests.ai import generate_endpoint_probe_corpus as corpus

pytestmark = pytest.mark.integration


@pytest.fixture(scope="module")
def committed() -> dict[str, Any]:
    document: dict[str, Any] = json.loads(corpus.OUTPUT.read_text(encoding="utf-8"))
    return document


@pytest.mark.parametrize("case", corpus.CASES, ids=lambda case: case.name)
async def test_cases_match_python_probes(
    case: corpus.Case, committed: dict[str, Any], tmp_path: Path
) -> None:
    """Python's chain gives the row's outcome, fake log and delays, and leaves no process."""
    case_dir = tmp_path.resolve() / "case"
    case_dir.mkdir()
    rows = [
        {**row, "expected": {**row["expected"], "log": corpus.expected_log(committed, row)}}
        for row in committed["cases"]
        if row["name"] == case.name
    ]

    recorded = await corpus.record_case(case, case_dir)

    assert [json.loads(json.dumps(recorded))] == rows


def test_corpus_holds_each_generated_case_once(committed: dict[str, Any]) -> None:
    names = [row["name"] for row in committed["cases"]]
    assert names == [case.name for case in corpus.CASES]
    assert len(set(names)) == len(names)
    used = {index for row in committed["cases"] for index in row["expected"]["log"]}
    assert used == set(range(len(committed["log_entries"])))
    assert committed["base_env"] == corpus.BASE_ENV


def test_g_format_vectors_match_python(committed: dict[str, Any]) -> None:
    vectors = committed["g_format"]
    assert len(vectors) == len(corpus.G_FORMAT_VALUES)
    assert [vector["text"] for vector in vectors] == [
        format(value, "g") for value in corpus.G_FORMAT_VALUES
    ]
    assert [repr(vector["value"]) for vector in vectors] == [
        repr(value) for value in corpus.G_FORMAT_VALUES
    ]
