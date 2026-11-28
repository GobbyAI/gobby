"""In-process target for the skills family: the fault cases an out-of-process daemon cannot inject.

The isolated daemon has no fault seam and src/ takes no test switch, so these cases run in
process as call-log cases (catalog/corpus.py), with the failing collaborator captured:

- the companion-file delete fails after the parent's soft delete (HTTP delete, MCP
  remove_skill);
- the source fetch fails during an update (MCP update_skill);
- an unexpected fault on each surface Python answers with the raw exception text, every
  HTTP route except import and every MCP tool;
- the slow work the request path runs inline (HTTP create, search and update);
- a path traversal in a companion-file read or write, which the corpus send policy refuses to
  send to the daemon (dot segments and encoded slashes), so it runs in process too.

Each is Python-observed behaviour, recorded as it is.
"""

from __future__ import annotations

from collections.abc import Callable, Mapping
from typing import Any

import pytest

from tests.contracts.catalog import corpus
from tests.contracts.catalog.catalog_skills import targets
from tests.contracts.test_catalog_replay_skills import FAMILY, HTTP_ROWS, MCP_ROWS

CASES = {str(case["id"]): case for case in corpus.load_family(FAMILY)}
# The builders the cases name as targets, bound to the test hub database per test.
TARGETS: Callable[[Any], Mapping[str, Callable[..., Any]]] = targets.all_targets
# The one parameter while no case is recorded, so the replay test fails rather than skipping.
NO_CASE = "no_recorded_case"

D5_HTTP = tuple(route for route in HTTP_ROWS if route != "import")
D6_HTTP = ("create", "search", "update")
TRAVERSAL_HTTP = ("file_read", "file_write")
PROJECT_SYNC_CONSUMER = "consumer tests/skills/test_sync_project_skills.py"
CONSUMER_SCENARIOS = {
    "observer_credit_completed_on_partial_page": MCP_ROWS["get_skill"],
    "observer_no_credit_without_end_marker": MCP_ROWS["get_skill"],
    "observer_failed_batch": MCP_ROWS["get_skill"],
    "observer_note_unavailable": MCP_ROWS["get_skill"],
    "project_sync_create": PROJECT_SYNC_CONSUMER,
    "project_sync_refresh_row_and_files": PROJECT_SYNC_CONSUMER,
    "project_sync_retire_sync_owned": PROJECT_SYNC_CONSUMER,
    "project_sync_preserve_bundled_precedence": PROJECT_SYNC_CONSUMER,
    "project_sync_preserve_live_operator": PROJECT_SYNC_CONSUMER,
    "project_sync_preserve_deleted_operator": PROJECT_SYNC_CONSUMER,
    "project_sync_retire_past_first_thousand": PROJECT_SYNC_CONSUMER,
    "caller_project_override_refused": MCP_ROWS["install_skill"],
    "caller_project_override_matching": MCP_ROWS["install_skill"],
}


def _case_id(name: str) -> str:
    """The pilot scan refuses a 43-character case name, so such a name gains ``_case``."""
    return f"{name}_case" if len(name) == 43 else name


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
    named |= {
        f"{FAMILY}_inproc_http_{route}_traversal": (HTTP_ROWS[route], False)
        for route in TRAVERSAL_HTTP
    }
    named |= {
        f"{FAMILY}_inproc_{scenario}": (row, False) for scenario, row in CONSUMER_SCENARIOS.items()
    }
    return {_case_id(name): entry for name, entry in named.items()}


NAMED = _named()


def test_inproc_has_cases() -> None:
    assert CASES, "the catalog_skills family has no recorded in-process case"


def test_project_sync_consumer_is_documented_in_family_policy() -> None:
    policy = corpus.CATALOG_DIR / FAMILY / "family-policy.md"
    assert f"`{PROJECT_SYNC_CONSUMER}`" in policy.read_text(encoding="utf-8")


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
        assert not injected, f"{name} injects a failure into a case that must not fail"


def test_every_inproc_case_is_named() -> None:
    assert CASES, "the catalog_skills family has no recorded in-process case"
    unnamed = sorted(set(CASES) - set(NAMED))
    assert not unnamed, f"in-process cases this target does not name: {unnamed}"


@pytest.mark.parametrize("name", list(CASES) or [NO_CASE])
def test_inproc_replay_case(name: str, request: pytest.FixtureRequest) -> None:
    assert name in CASES, "the catalog_skills family has no recorded in-process case to replay"
    case = CASES[name]
    bound = TARGETS(request.getfixturevalue("temp_db"))
    assert corpus.replay_case(case, targets=bound) == case["expect"], f"{name} replays apart"
