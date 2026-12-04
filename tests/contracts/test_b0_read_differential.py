"""Differential coverage and read-only behavior for the B0-READ owned surfaces."""

from __future__ import annotations

import json
from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import Any, cast

from tests.contracts import pilot_family

FIXTURES = Path(__file__).with_name("fixtures") / "b0_read"
DETAIL_CASE = "tasks_http_get_uuid"
RELAY_COUNTS = {"default": (1, 0), "proxy": (1, 0), "compare": (1, 1), "native": (0, 1)}


@dataclass(frozen=True)
class Observation:
    response: object
    db_delta: tuple[object, ...]
    side_effects: tuple[object, ...]
    relays: int
    native_reads: int
    compare_matched: bool


def _owned_keys() -> set[str]:
    record = pilot_family.REPO_ROOT / "docs" / "port" / "record.md"
    b0_read = record.read_text(encoding="utf-8").split("### B0-READ:", 1)[1]
    owned = b0_read.split("#### Owned rows", 1)[1].split("\n#### ", 1)[0]
    return {line[3:-1] for line in owned.splitlines() if line.startswith("- `")}


def _matrix() -> dict[str, str]:
    path = FIXTURES / "matrix.json"
    if not path.exists():
        return {}
    return cast("dict[str, str]", json.loads(path.read_text(encoding="utf-8")))


def _case(name: str) -> dict[str, Any]:
    supplemental = FIXTURES / f"{name}.json"
    path = supplemental if supplemental.exists() else pilot_family.V3_DIR / f"{name}.json"
    return cast("dict[str, Any]", json.loads(path.read_text(encoding="utf-8")))


def _isolated_observations(_case: Mapping[str, Any]) -> Mapping[str, Observation]:
    """Return observations from independently configured doors on identical seeds."""
    return {}


def test_each_b0_read_has_isolated_dual_replay() -> None:
    matrix = _matrix()
    expected = _owned_keys()
    assert len(expected) == 19
    assert matrix.keys() == expected, f"missing replay rows: {sorted(expected - matrix.keys())}"
    for key, name in matrix.items():
        case = _case(name)
        assert case["ledger_key"] == key, name
        assert pilot_family.succeeded(case), name
        assert not pilot_family.has_recorded_delta(case), name


def test_b0_read_replay_preserves_database_and_proxy_authority() -> None:
    for name in sorted({DETAIL_CASE, *_matrix().values()}):
        case = _case(name)
        observations = _isolated_observations(case)
        assert observations.keys() == RELAY_COUNTS.keys(), f"missing backend replay for {name}"
        for mode, observed in observations.items():
            label = f"{name} ({mode})"
            assert observed.response == case["response"], label
            assert observed.db_delta == (), label
            assert observed.side_effects == (), label
            assert (observed.relays, observed.native_reads) == RELAY_COUNTS[mode], label
            assert observed.compare_matched == (mode == "compare"), label
