"""In-process target for the skills family: the fault cases an out-of-process daemon cannot inject.

The isolated daemon has no fault seam and src/ takes no test switch, so these cases run in
process as call-log cases (catalog/corpus.py), with the failing collaborator captured:

- D3: the companion-file delete fails after the parent's soft delete (HTTP delete, MCP
  remove_skill);
- D4: the source fetch fails during an update (MCP update_skill);
- D5: an unexpected fault on each surface Python answers with the raw exception text, every
  HTTP route except import and every MCP tool;
- D6: the slow work the request path runs inline (HTTP create, search and update).

Each is Python-observed behaviour (D18), recorded as it is.
"""

from __future__ import annotations

from collections.abc import Callable, Mapping
from typing import Any

import pytest

from tests.contracts.catalog import corpus
from tests.contracts.test_catalog_replay_skills import FAMILY, HTTP_ROWS, MCP_ROWS

CASES = {str(case["id"]): case for case in corpus.load_family(FAMILY)}
# The builders the cases name as targets; the recording commit supplies them.
TARGETS: Mapping[str, Callable[..., Any]] = {}
# The one parameter while no case is recorded, so the replay test fails rather than skipping.
NO_CASE = "no_recorded_case"

D5_HTTP = tuple(route for route in HTTP_ROWS if route != "import")
D6_HTTP = ("create", "search", "update")


def _named() -> dict[str, tuple[str, bool]]:
    """Every case this target names: its ledger row and whether a captured call must fail."""
    named = {
        f"{FAMILY}_inproc_http_delete_companion_failure": (HTTP_ROWS["delete"], True),
        f"{FAMILY}_inproc_mcp_remove_skill_companion_failure": (MCP_ROWS["remove_skill"], True),
        f"{FAMILY}_inproc_mcp_update_skill_source_fetch_failure": (MCP_ROWS["update_skill"], True),
    }
    named |= {f"{FAMILY}_inproc_http_{route}_fault": (HTTP_ROWS[route], True) for route in D5_HTTP}
    named |= {f"{FAMILY}_inproc_mcp_{tool}_fault": (row, True) for tool, row in MCP_ROWS.items()}
    named |= {
        f"{FAMILY}_inproc_http_{route}_slow_work": (HTTP_ROWS[route], False) for route in D6_HTTP
    }
    return named


NAMED = _named()


def test_inproc_has_cases() -> None:
    assert CASES, "the catalog_skills family has no recorded in-process case"


@pytest.mark.parametrize("name", list(NAMED))
def test_named_fault_case_is_recorded(name: str) -> None:
    assert name in CASES, f"{name} is not recorded"
    case = CASES[name]
    row, fails = NAMED[name]
    assert case.get("row") == row, f"{name} is recorded under {case.get('row')!r}, not {row!r}"
    assert case.get("kind") == "call_log", f"{name} is not a call-log case"
    assert "expect" in case, f"{name} carries no recorded answer"
    injected = [spec for spec in case.get("capture", []) if "error" in spec]
    if fails:
        assert injected, f"{name} injects no failing collaborator"
    else:
        assert not injected, f"{name} injects a failure into a slow-work case"


def test_every_inproc_case_is_named() -> None:
    assert CASES, "the catalog_skills family has no recorded in-process case"
    unnamed = sorted(set(CASES) - set(NAMED))
    assert not unnamed, f"in-process cases this target does not name: {unnamed}"


@pytest.mark.parametrize("name", list(CASES) or [NO_CASE])
def test_inproc_replay_case(name: str) -> None:
    assert name in CASES, "the catalog_skills family has no recorded in-process case to replay"
    case = CASES[name]
    assert corpus.replay_case(case, targets=TARGETS) == case["expect"], f"{name} replays apart"
