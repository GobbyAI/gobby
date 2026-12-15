"""The closure capture fixtures: one envelope per admitted recorded case, decided by Python.

The manifest accounts for every recorded case of the closure families exactly once, either
as an envelope or as a pre-policy exclusion. Each envelope's ``expected`` is the Python
decision for its exact bytes, recomputed here without a daemon.
"""

from __future__ import annotations

import json
from typing import Any

import pytest

from tests.contracts import pilot_family
from tests.contracts.closure_capture.capture import PRE_POLICY, admission
from tests.contracts.closure_capture.expected import (
    DERIVED_COVERS,
    DERIVED_FROM,
    DERIVED_ID,
    FIXTURES,
    UNRECORDED_EXCLUSIONS,
    decide,
    derived_inputs,
)
from tests.contracts.test_corpus_closure import FAMILIES
from tests.contracts.v3_pins.closure import CLOSURE

pytestmark = pytest.mark.unit

RECORDED = [str(case["name"]) for case in pilot_family.family_cases(*FAMILIES)]


def _manifest() -> dict[str, Any]:
    path = FIXTURES / "manifest.json"
    assert path.exists(), "no closure capture manifest has been written"
    manifest: dict[str, Any] = json.loads(path.read_text(encoding="utf-8"))
    return manifest


def test_recorded_cases_are_the_pinned_closure_cases() -> None:
    assert [f"{name}.json" for name in RECORDED] == list(CLOSURE)


def test_manifest_accounts_for_every_recorded_case_once() -> None:
    manifest = _manifest()
    cases = [entry["case_id"] for entry in manifest["cases"]]
    assert cases == [name for name in RECORDED if name in set(cases)]
    assert sorted(cases + manifest["excluded"]) == sorted(RECORDED)
    assert set(manifest["excluded"]) == PRE_POLICY
    assert manifest["unrecorded_exclusions"] == list(UNRECORDED_EXCLUSIONS)
    for entry in manifest["cases"]:
        assert entry["admission"] == admission(entry["case_id"])


@pytest.mark.parametrize("case_id", [name for name in RECORDED if name not in PRE_POLICY])
def test_envelope_expected_is_the_python_decision(case_id: str) -> None:
    path = FIXTURES / f"{case_id}.json"
    assert path.exists(), f"{case_id} has no closure capture envelope"
    fixture = json.loads(path.read_text(encoding="utf-8"))
    assert fixture["case_id"] == case_id
    assert set(fixture) == {"case_id", "snapshot", "agent", "rules", "expected"}
    assert decide(fixture) == fixture["expected"]


def _fixture(case_id: str) -> dict[str, Any]:
    loaded: dict[str, Any] = json.loads((FIXTURES / f"{case_id}.json").read_text(encoding="utf-8"))
    return loaded


def test_derived_vector_is_listed_apart_and_decided_by_python() -> None:
    manifest = _manifest()
    assert [entry["case_id"] for entry in manifest["derived"]] == [DERIVED_ID]
    listed = manifest["derived"][0]
    assert (listed["admitted"], listed["derived_from"]) == (False, DERIVED_FROM)
    assert listed["covers"] == list(DERIVED_COVERS)
    assert DERIVED_ID not in RECORDED
    vector = _fixture(DERIVED_ID)
    assert set(vector) == {"case_id", "snapshot", "agent", "rules", "expected"}
    assert {key: vector[key] for key in ("snapshot", "agent", "rules")} == derived_inputs(
        _fixture(DERIVED_FROM)
    )
    assert decide(vector) == vector["expected"]
    assert vector["expected"]["allowed"] is False
    assert len(vector["expected"]["blockers"]) == 2
    assert not vector["snapshot"]["task"]["title"].isascii()
    assert vector["snapshot"]["facts"]["project_policy"] == {
        "synthetic_weight": 0.1,
        "synthetic_epsilon": 1e-07,
    }
