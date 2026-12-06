"""Replay target for the skills family: the HTTP and MCP row cases and the paged delivery cursor.

Each named case must be recorded under its ledger row and pinned. Every one of the 20 HTTP
routes carries the full admission matrix. The fault cases
(companion-delete and source-fetch failures, unexpected faults, slow work) need an in-process
fault seam and are named in test_catalog_inproc_skills.py.

Batch delivery, caller-project selection, and soft-deleted destination slots replay here.
The caller-project override cases also have in-process evidence for the registry check.

Hub stub search, scanner requests, and the ZIP and scanner-companion installs from a
content_base64 archive seed replay here. GitHub imports, ZIP extraction-directory evidence, hub
transports, scanner fault injection, and retention purge are named in the in-process suite.
"""

from __future__ import annotations

from collections.abc import Iterator, Mapping
from typing import Any

import pytest

from tests.contracts import pilot_family, pilot_policy, pilot_replay
from tests.contracts.catalog.catalog_skills import zip_seeds

FAMILY = "catalog_skills"
FAMILIES = (FAMILY,)
PIN_MODULE = "catalog_skills"
PIN_CONSTANT = "CATALOG_SKILLS"
CASES = {str(case["name"]): case for case in pilot_family.family_cases(*FAMILIES)}
POLICY = pilot_policy.load_policy()
# The one parameter while no case is recorded, so the replay test fails rather than skipping.
NO_CASE = "no_recorded_case"

HTTP_ROWS = {
    "list": "HTTP GET /api/skills",
    "create": "HTTP POST /api/skills",
    "search": "HTTP GET /api/skills/search",
    "stats": "HTTP GET /api/skills/stats",
    "restore_defaults": "HTTP POST /api/skills/restore-defaults",
    "import": "HTTP POST /api/skills/import",
    "scan": "HTTP POST /api/skills/scan",
    "hubs_list": "HTTP GET /api/skills/hubs",
    "hubs_search": "HTTP GET /api/skills/hubs/search",
    "hubs_install": "HTTP POST /api/skills/hubs/install",
    "get": "HTTP GET /api/skills/{skill_id}",
    "update": "HTTP PUT /api/skills/{skill_id}",
    "delete": "HTTP DELETE /api/skills/{skill_id}",
    "move_to_project": "HTTP POST /api/skills/{skill_id}/move-to-project",
    "move_to_installed": "HTTP POST /api/skills/{skill_id}/move-to-installed",
    "restore": "HTTP POST /api/skills/{skill_id}/restore",
    "export": "HTTP GET /api/skills/{skill_id}/export",
    "files_list": "HTTP GET /api/skills/{skill_id}/files",
    "file_read": "HTTP GET /api/skills/{skill_id}/files/{file_path:path}",
    "file_write": "HTTP PUT /api/skills/{skill_id}/files/{file_path:path}",
}
MCP_TOOLS = (
    "get_skill",
    "get_skill_file",
    "get_skill_files",
    "install_skill",
    "list_hubs",
    "list_skills",
    "materialize_skill_scripts",
    "move_skill_to_installed",
    "move_skill_to_project",
    "remove_skill",
    "restore_skill",
    "search_hub",
    "search_skills",
    "update_skill",
)
MCP_ROWS = {tool: f"MCP gobby-skills:{tool}" for tool in MCP_TOOLS}
# The ZIP and scanner-companion installs whose archives a content_base64 file seed stages.
ARCHIVE_SCENARIOS = (*zip_seeds.ZIP_SCENARIOS, zip_seeds.COMPANION_SCENARIO)

HTTP_BEHAVIOUR = {
    "list": ("default", "filter_project", "filter_enabled", "include_deleted", "bad_limit"),
    "create": ("ok", "duplicate_name", "invalid_frontmatter", "missing_field"),
    "search": ("keyword", "missing_query", "bad_mode"),
    "stats": ("counts", "project"),
    "restore_defaults": ("ok",),
    "import": ("ok", "invalid_payload"),
    # GET /api/skills/hubs is declared before GET /{skill_id}, so it is not read as an id.
    "hubs_list": ("default",),
    "hubs_search": ("unknown_hub",),
    "get": ("ok", "unknown", "soft_deleted"),
    "update": (
        "content",
        "omitted_fields",
        "explicit_null",
        "empty_object",
        "invalid",
        "unknown",
    ),
    "delete": ("ok", "unknown"),
    "move_to_project": ("ok", "collision"),
    "move_to_installed": ("ok", "collision"),
    "restore": ("ok", "live_slot_conflict"),
    "export": ("ok", "unknown"),
    "files_list": ("ok", "unknown"),
    # The traversal reads and writes are in-process cases (test_catalog_inproc_skills.py): the
    # corpus send policy refuses dot segments and encoded slashes in a sent path.
    "file_read": ("ok", "nested_ok", "missing", "binary"),
    "file_write": ("ok", "nested_ok", "over_limit"),
}
# Every route is refused without a credential and with a garbage bearer.
REFUSALS = ("none", "invalid_bearer_garbage")
# The admission classes recorded on every route: an unknown session cookie, an ordinary and a
# revoked session cookie (a GET or a mutation by the route's method), the managed browser
# cookie, the local loopback token, an agent token, a minted API key (sent through the front door,
# which names the key's owner), a credentialed foreign-origin request (CORS) and the preflight.
ADMISSION_CLASSES = (
    "invalid_cookie_unknown",
    "cookie",
    "cookie_revoked",
    "browser",
    "local_token",
    "agent_run",
    "api_key",
    "cookie_foreign_origin",
    "preflight",
)
ADMISSION = dict.fromkeys(HTTP_ROWS, ADMISSION_CLASSES)
MCP_BEHAVIOUR = {
    "get_skill": ("brief", "full", "level_selected", "unknown", "invalid_level"),
    "get_skill_file": ("ok", "unknown_file"),
    "get_skill_files": ("manifest", "unknown_skill"),
    "install_skill": ("local_source", "invalid_source", *ARCHIVE_SCENARIOS),
    "list_hubs": ("default",),
    "list_skills": ("default", "invalid_filter"),
    "materialize_skill_scripts": (
        "generated",
        "no_scripts",
        "unknown",
        "node_floor_not_met",
        "subprocess_failure",
    ),
    "move_skill_to_installed": ("ok", "collision"),
    "move_skill_to_project": ("ok", "collision"),
    "remove_skill": ("ok", "unknown"),
    "restore_skill": ("ok", "live_slot_conflict"),
    "search_hub": ("unknown_hub",),
    "search_skills": ("keyword", "embedding_fallback", "invalid_mode"),
    "update_skill": ("local_refresh", "unknown"),
}

CONSUMER_SCENARIOS = (
    ("get_skill", "batch_request_order"),
    ("get_skill", "batch_whole_body_first_page"),
    ("get_skill", "batch_whole_body_continuation"),
    ("get_skill", "batch_oversized_first_page"),
    ("get_skill", "batch_oversized_final_page"),
    ("get_skill", "batch_levels_by_name"),
    ("get_skill", "batch_invalid_level"),
    ("get_skill", "batch_unavailable_identities"),
    ("get_skill", "batch_single_arguments_refused"),
    ("get_skill", "batch_cursor_stale"),
    ("get_skill_file", "batch_cursor_refused"),
    ("get_skill", "caller_project_row"),
    ("install_skill", "soft_deleted_project_slot_reinstall"),
    ("move_skill_to_project", "soft_deleted_destination_slot"),
    ("move_skill_to_installed", "soft_deleted_destination_slot"),
)
CALLER_OVERRIDES = ("caller_project_override_refused", "caller_project_override_matching")

SCANNER_SCENARIOS = (
    "scanner_clean",
    "scanner_exfil_near",
    "scanner_exfil_hit",
    "scanner_execution_near",
    "scanner_execution_hit",
    "scanner_privilege_near",
    "scanner_privilege_hit",
    "scanner_injection_near",
    "scanner_injection_hit",
    "scanner_postgres_guard",
    "scanner_post_hit",
)
HUB_STUB_SCENARIOS = ("hub_stub_search_ok", "hub_stub_search_error")

# The paged delivery cursor cases: tool, case, and the argument the request must send.
CURSOR = {
    ("get_skill", "cursor_first_page"): None,
    ("get_skill", "cursor_continuation"): "cursor",
    ("get_skill", "cursor_final_page"): "cursor",
    ("get_skill", "cursor_keeps_view"): "cursor",
    ("get_skill", "cursor_unicode_boundary"): "cursor",
    ("get_skill", "cursor_sessionless"): "cursor",
    ("get_skill", "cursor_with_name_refused"): "cursor",
    ("get_skill", "cursor_invalid"): "cursor",
    ("get_skill", "cursor_bad_version"): "cursor",
    ("get_skill", "cursor_unknown_key"): "cursor",
    ("get_skill", "cursor_wrong_kind"): "cursor",
    ("get_skill", "cursor_bad_hash"): "cursor",
    ("get_skill", "cursor_negative_offset"): "cursor",
    ("get_skill", "cursor_stale"): "cursor",
    ("get_skill", "cursor_tampered_offset"): "cursor",
    ("get_skill", "cursor_offset_at_end"): "cursor",
    # decode_cursor's checks: length 1-4096, the exact key set, then each field in order.
    ("get_skill", "cursor_empty"): "cursor",
    ("get_skill", "cursor_over_length"): "cursor",
    ("get_skill", "cursor_missing_key"): "cursor",
    ("get_skill", "cursor_bad_view"): "cursor",
    ("get_skill", "cursor_empty_skill_id"): "cursor",
    ("get_skill", "cursor_skill_with_path"): "cursor",
    ("get_skill", "cursor_bool_offset"): "cursor",
    ("get_skill_file", "cursor_first_page"): None,
    ("get_skill_file", "cursor_continuation"): "cursor",
    ("get_skill_file", "cursor_wrong_kind"): "cursor",
    ("get_skill_file", "cursor_file_without_path"): "cursor",
    ("get_skill_file", "cursor_forged_path"): "cursor",
    ("get_skill_file", "cursor_skipped_prefix"): "cursor",
    ("get_skill_files", "path_prefix"): "path_prefix",
    ("get_skill_files", "after_path"): "after_path",
    ("get_skill_files", "next_after_path"): None,
    ("get_skill_files", "bad_after_path"): "after_path",
}
LIST_TOOLS_ROW = "MCP HTTP gobby:list_tools"
SCHEMA_ROW = "MCP HTTP gobby:get_tool_schema"


def _case_id(name: str) -> str:
    """The pilot scan refuses a 43-character case name, so such a name gains ``_case``."""
    return f"{name}_case" if len(name) == 43 else name


def _named() -> dict[str, str]:
    """Every case this target names, with the ledger row it is recorded under."""
    named: dict[str, str] = {}
    for route, cases in HTTP_BEHAVIOUR.items():
        named |= {f"{FAMILY}_http_{route}_{case}": HTTP_ROWS[route] for case in cases}
    for route, row in HTTP_ROWS.items():
        named |= {f"{FAMILY}_http_{route}_{case}": row for case in REFUSALS}
    for route, classes in ADMISSION.items():
        for case in classes:
            row = HTTP_ROWS[route]
            if case == "preflight":
                row = "HTTP OPTIONS " + row.split(" ", 2)[2]
            named[f"{FAMILY}_http_{route}_{case}"] = row
    for route in ("list", "search", "stats", "get", "export", "files_list", "file_read"):
        named[f"{FAMILY}_http_{route}_browser_scope"] = HTTP_ROWS[route]
    named.update(
        {
            f"{FAMILY}_mcp_browser_tool_post_rest_wrapper": "HTTP POST /api/mcp/tools/call",
            f"{FAMILY}_mcp_browser_tool_post_rest_direct": (
                "HTTP POST /api/mcp/{server_name}/tools/{tool_name}"
            ),
        }
    )
    named[f"{FAMILY}_mcp_list_tools_gobby_skills"] = LIST_TOOLS_ROW
    named |= {f"{FAMILY}_mcp_schema_{tool}": SCHEMA_ROW for tool in MCP_TOOLS}
    for tool, cases in MCP_BEHAVIOUR.items():
        named |= {f"{FAMILY}_mcp_{tool}_{case}": MCP_ROWS[tool] for case in cases}
    named |= {f"{FAMILY}_mcp_{tool}_{case}": MCP_ROWS[tool] for tool, case in CONSUMER_SCENARIOS}
    named |= {
        f"{FAMILY}_mcp_install_skill_{case}": "MCP HTTP gobby:call_tool"
        for case in CALLER_OVERRIDES
    }
    named |= {f"{FAMILY}_mcp_{tool}_{case}": MCP_ROWS[tool] for tool, case in CURSOR}
    named |= {f"{FAMILY}_{case}": HTTP_ROWS["scan"] for case in SCANNER_SCENARIOS}
    named |= {f"{FAMILY}_{case}": MCP_ROWS["search_hub"] for case in HUB_STUB_SCENARIOS}
    return {_case_id(name): row for name, row in named.items()}


NAMED = _named()
CURSOR_ARGUMENTS = {
    _case_id(f"{FAMILY}_mcp_{tool}_{case}"): sent for (tool, case), sent in CURSOR.items()
}


def _arguments(case: Mapping[str, Any]) -> Mapping[str, Any]:
    invocation = case.get("invocation")
    arguments = invocation.get("arguments") if isinstance(invocation, Mapping) else None
    return arguments if isinstance(arguments, Mapping) else {}


@pytest.fixture(scope="module")
def groups(tmp_path_factory: pytest.TempPathFactory) -> Iterator[pilot_replay.ReplayGroups]:
    replay = pilot_replay.ReplayGroups(FAMILIES, scratch=tmp_path_factory.mktemp("replay"))
    try:
        yield replay
    finally:
        replay.close()


def test_replay_has_cases() -> None:
    assert CASES, "the catalog_skills family has no recorded case to replay"


@pytest.mark.parametrize("name", list(NAMED))
def test_named_case_is_recorded_under_its_row_and_pinned(name: str) -> None:
    assert name in CASES, f"{name} is not recorded"
    assert CASES[name].get("ledger_key") == NAMED[name], (
        f"{name} is recorded under {CASES[name].get('ledger_key')!r}, not {NAMED[name]!r}"
    )
    pinned = pilot_family.pin(PIN_MODULE, PIN_CONSTANT) or ()
    every = pilot_family.pin(None, "ALL") or ()
    assert f"{name}.json" in pinned, f"{name} is not in the {PIN_MODULE} pin module"
    assert f"{name}.json" in every, f"{name} is not in the pinned case list"


@pytest.mark.parametrize(
    "name",
    [
        _case_id(f"{FAMILY}_http_{route}_browser")
        for route, row in HTTP_ROWS.items()
        if not row.startswith("HTTP GET ")
    ]
    + [f"{FAMILY}_mcp_browser_tool_post_{surface}" for surface in ("rest_wrapper", "rest_direct")],
)
def test_confined_browser_write_refusal_is_recorded(name: str) -> None:
    case = CASES[name]
    assert case["credential"] == "browser:caller"
    response = case["response"]
    assert response["status"] == 403
    assert response["body"] == {"error": "Request rejected", "code": "browser_authority_refused"}


@pytest.mark.parametrize("tool", sorted({tool for tool, _ in CONSUMER_SCENARIOS}))
def test_consumer_tool_has_a_family_policy_row(tool: str) -> None:
    skills_policy = pilot_policy.load_family_policies(policy=POLICY)[FAMILY]
    assert {"server": "gobby-skills", "tool": tool} in skills_policy["tools"]["gobby-skills"]


@pytest.mark.parametrize("scenario", CALLER_OVERRIDES)
def test_caller_override_declares_both_wrapper_selectors(scenario: str) -> None:
    wire = _case_id(f"{FAMILY}_mcp_install_skill_{scenario}")
    arguments = _arguments(CASES[wire])
    assert arguments["server_name"] == "gobby-skills"
    assert arguments["tool_name"] == "install_skill"
    assert arguments["arguments"]["project_scoped"] is True
    assert arguments["session_id"] == "@session_id:caller@"
    matches = arguments["project_id"] == pilot_family.case_project_id(wire)
    assert matches is scenario.endswith("matching")


@pytest.mark.parametrize("name", list(CURSOR_ARGUMENTS))
def test_cursor_case_sends_its_paging_argument(name: str) -> None:
    assert name in CASES, f"{name} is not recorded"
    arguments = _arguments(CASES[name])
    sent = CURSOR_ARGUMENTS[name]
    if sent is None:
        assert not {"cursor", "after_path"} & set(arguments), f"{name} sends a paging argument"
    else:
        assert sent in arguments, f"{name} sends no {sent}"


def test_every_row_in_scope_has_a_recorded_case() -> None:
    assert CASES, "the catalog_skills family has no recorded case"
    recorded = {str(case.get("ledger_key")) for case in CASES.values()}
    rows = set(HTTP_ROWS.values()) | set(MCP_ROWS.values())
    missing = sorted(rows - recorded)
    assert not missing, f"rows with no recorded case: {missing}"


def test_every_recorded_case_is_named() -> None:
    assert CASES, "the catalog_skills family has no recorded case"
    unnamed = sorted(set(CASES) - set(NAMED))
    assert not unnamed, f"recorded cases this target does not name: {unnamed}"


@pytest.mark.parametrize("name", list(CASES) or [NO_CASE])
def test_replay_case(name: str, groups: pilot_replay.ReplayGroups) -> None:
    assert name in CASES, "the catalog_skills family has no recorded case to replay"
    case = CASES[name]
    heads = [tag for tag in case.get("tags", []) if str(tag).startswith("head:")]
    assert len(heads) == 1, f"{name} carries no single recording head to replay against"
    pilot_replay.replay_case(
        case,
        daemon=groups.daemon_for(case),
        after_pass_observation=POLICY["after_pass_observation"],
        response_secret_fields=POLICY["RESPONSE_SECRET_FIELDS"],
    )
