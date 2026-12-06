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

import hashlib
from collections.abc import Callable, Mapping
from importlib.metadata import version
from pathlib import Path
from types import SimpleNamespace
from typing import TYPE_CHECKING, Any, Never, cast

import pytest
from clawcare.scanner.rules import resolve_rules
from fastapi import FastAPI, Request
from fastapi.testclient import TestClient

from gobby.servers.auth_service import AuthService
from gobby.servers.grant_auth import AuthDecision
from gobby.servers.middleware.auth import AuthMiddleware
from gobby.utils.local_token import SESSION_TOKEN_KIND, AgentApiTokenClaims
from tests.contracts import pilot_policy
from tests.contracts.catalog import corpus
from tests.contracts.catalog.catalog_skills import targets, zip_seeds
from tests.contracts.test_catalog_replay_skills import (
    ARCHIVE_SCENARIOS,
    FAMILY,
    HTTP_ROWS,
    HUB_STUB_SCENARIOS,
    MCP_ROWS,
    SCANNER_SCENARIOS,
)

if TYPE_CHECKING:
    from gobby.servers.http import HTTPServer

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

GITHUB_SCENARIOS = (
    "github_explicit",
    "github_implicit",
    "github_full_url",
    "github_branch",
    "github_subpath",
    "github_local_precedence",
    "github_binary_companions",
    "github_clone_failure",
)
ZIP_SCENARIOS = zip_seeds.ZIP_SCENARIOS
HUB_SCENARIOS = {
    "hub_collection_search": "search_hub",
    "hub_collection_install": "install_skill",
    "hub_topic_search": "search_hub",
    "hub_topic_install": "install_skill",
    "hub_plugins_search": "search_hub",
    "hub_plugins_install": "install_skill",
    "hub_market_search": "search_hub",
    "hub_market_install": "install_skill",
    "hub_market_unreachable": "search_hub",
    "hub_stub_install_ok": "install_skill",
    "hub_stub_install_error": "install_skill",
    **dict.fromkeys(HUB_STUB_SCENARIOS, "search_hub"),
}
SCANNER_FAULT_SCENARIOS = ("scanner_missing", "scanner_error")
PURGE_ROW = "maintenance purge_deleted_skills_loop"
SOURCE_SCENARIOS = {
    **dict.fromkeys((*GITHUB_SCENARIOS, *ZIP_SCENARIOS), MCP_ROWS["install_skill"]),
    **{case: MCP_ROWS[tool] for case, tool in HUB_SCENARIOS.items()},
    **dict.fromkeys((*SCANNER_SCENARIOS, *SCANNER_FAULT_SCENARIOS), HTTP_ROWS["scan"]),
    "scanner_companion": MCP_ROWS["install_skill"],
    "retention_purge": PURGE_ROW,
}
INPROC_ONLY = (
    SOURCE_SCENARIOS.keys()
    - set(SCANNER_SCENARIOS)
    - set(HUB_STUB_SCENARIOS)
    - set(ARCHIVE_SCENARIOS)
)
# The one ZIP observation no daemon leg can make: the extraction directory under the host TMPDIR.
EXTRACTION_OBSERVATION = "skills zip extraction directory daemon observation"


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
    named |= {
        f"{FAMILY}_inproc_{scenario}": (row, scenario in SCANNER_FAULT_SCENARIOS)
        for scenario, row in SOURCE_SCENARIOS.items()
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


@pytest.mark.parametrize(
    "scenario",
    [*sorted(INPROC_ONLY), *(f"http_{route}_traversal" for route in TRAVERSAL_HTTP)],
)
def test_source_scenario_has_a_wire_policy_row(scenario: str) -> None:
    case_id = _case_id(f"{FAMILY}_inproc_{scenario}")
    assert case_id in CASES, f"{case_id} is not recorded"
    policy = pilot_policy.load_family_policies()[FAMILY]
    matching = [row for row in policy["cannot_record"] if row.get("evidence_twin") == case_id]
    assert len(matching) == 1, f"{case_id} has no unique cannot_record row"
    assert matching[0].get("reason") and matching[0].get("owner")


@pytest.mark.parametrize("scenario", ARCHIVE_SCENARIOS)
def test_archive_scenario_has_no_cannot_record_leg_row(scenario: str) -> None:
    """Its daemon leg is named in test_catalog_replay_skills.py; only the TMPDIR row stays."""
    case_id = _case_id(f"{FAMILY}_inproc_{scenario}")
    assert case_id in CASES, f"{case_id} is not recorded"
    policy = pilot_policy.load_family_policies()[FAMILY]
    legs = [
        row
        for row in policy["cannot_record"]
        if row.get("evidence_twin") == case_id and row["item"] != EXTRACTION_OBSERVATION
    ]
    assert legs == [], f"{case_id} still has a cannot_record leg row"


def test_zip_extraction_directory_row_is_the_one_zip_row() -> None:
    policy = pilot_policy.load_family_policies()[FAMILY]
    zip_rows = [row for row in policy["cannot_record"] if row["item"].startswith("skills zip ")]
    assert [row["item"] for row in zip_rows] == [EXTRACTION_OBSERVATION]
    assert zip_rows[0]["evidence_twin"] == _case_id(f"{FAMILY}_inproc_zip_failure_cleanup")
    assert "TMPDIR" in zip_rows[0]["reason"] and zip_rows[0]["owner"]


def test_zip_limits_debt_is_documented() -> None:
    note = Path(targets.__file__).with_name("family-policy.md").read_text(encoding="utf-8")
    assert "Rust must bound ZIP members and expanded bytes" in note


def test_retention_purge_is_documented_in_family_policy() -> None:
    note = Path(targets.__file__).with_name("family-policy.md").read_text(encoding="utf-8")
    assert f"`{PURGE_ROW}`" in note


@pytest.mark.parametrize("scenario", SCANNER_SCENARIOS)
def test_scanner_case_pins_package_and_rule_ids(scenario: str) -> None:
    case_id = _case_id(f"{FAMILY}_inproc_{scenario}")
    assert case_id in CASES, f"{case_id} is not recorded"
    answer = CASES[case_id]["expect"]["result"]
    rule_ids = sorted(rule.id for rule in resolve_rules(["default"]))
    assert answer["scanner_version"] == version("clawcare")
    assert answer["rule_ids_sha256"] == hashlib.sha256("\n".join(rule_ids).encode()).hexdigest()


def test_every_inproc_case_is_named() -> None:
    assert CASES, "the catalog_skills family has no recorded in-process case"
    unnamed = sorted(set(CASES) - set(NAMED))
    assert not unnamed, f"in-process cases this target does not name: {unnamed}"


def test_confined_browser_mcp_transport_refuses_before_dispatch(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def no_database() -> Never:
        raise AssertionError("the refused request reached the database")

    async def run_db(
        operation: Callable[[Request], AuthDecision], request: Request
    ) -> AuthDecision:
        return operation(request)

    service = AuthService(no_database)
    claims = AgentApiTokenClaims(
        session_id="synthetic-session",
        project_id="synthetic-project",
        machine_id="synthetic-machine",
        iat=0,
        exp=3600,
        kind=SESSION_TOKEN_KIND,
    )
    monkeypatch.setattr(service, "_session_is_live", lambda session: session == claims.session_id)
    cookie = service.browser_sessions.create("synthetic-user", claims)

    app = FastAPI()
    server = SimpleNamespace(auth_service=service, run_db=run_db)
    app.add_middleware(AuthMiddleware, server=cast("HTTPServer", server))
    dispatches: list[str] = []

    @app.post("/mcp")
    async def dispatch() -> dict[str, bool]:
        dispatches.append("tools/call")
        return {"dispatched": True}

    with TestClient(app, base_url="http://127.0.0.1", client=("127.0.0.1", 50000)) as client:
        response = client.post(
            "/mcp",
            headers={"Cookie": f"gobby_session={cookie}"},
            json={
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "call_tool",
                    "arguments": {
                        "server_name": "gobby-skills",
                        "tool_name": "list_skills",
                        "arguments": {},
                    },
                },
            },
        )

    assert response.status_code == 403
    assert response.json() == {"error": "Request rejected", "code": "browser_authority_refused"}
    assert dispatches == []


@pytest.mark.parametrize("name", list(CASES) or [NO_CASE])
def test_inproc_replay_case(name: str, request: pytest.FixtureRequest) -> None:
    assert name in CASES, "the catalog_skills family has no recorded in-process case to replay"
    case = CASES[name]
    bound = TARGETS(request.getfixturevalue("temp_db"))
    assert corpus.replay_case(case, targets=bound) == case["expect"], f"{name} replays apart"
