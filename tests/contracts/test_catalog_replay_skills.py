"""Replay target for the skills family: the HTTP and MCP row cases and the paged delivery cursor.

Each named case must be recorded under its ledger row and pinned. Every one of the 20 HTTP
routes carries the full admission matrix (section 4 of the case source). The fault cases
(companion-delete and source-fetch failures, unexpected faults, slow work) need an in-process
fault seam and are named in test_catalog_inproc_skills.py.

Deferred, with the plan commit that names them:
- commit 13: the batch cursor (``b.``), project sync, project caller scope and soft-deleted
  slot scenarios;
- commit 15: the GitHub and ZIP imports, the hub-backed success and failure cases (configured
  hub search, hub install, unreachable hub), the scanner cases of POST /api/skills/scan and
  install_skill (rule hit, scanner missing, scan refusal) and the retention purge.
"""

from __future__ import annotations

from collections.abc import Iterator, Mapping
from typing import Any

import pytest

from tests.contracts import pilot_family, pilot_policy, pilot_replay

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
    "file_read": ("ok", "missing", "binary"),
    "file_write": ("ok", "over_limit"),
}
# Every route is refused without a credential and with a garbage bearer.
REFUSALS = ("none", "invalid_bearer_garbage")
# The admission classes recorded on every route: an unknown session cookie, an ordinary and a
# revoked session cookie (a GET or a mutation by the route's method), the managed browser
# cookie, the local loopback token, an agent token, a credentialed foreign-origin request (CORS)
# and the preflight. The API key class waits on a minted-key credential in the recorder (K21).
ADMISSION_CLASSES = (
    "invalid_cookie_unknown",
    "cookie",
    "cookie_revoked",
    "browser",
    "local_token",
    "agent_run",
    "cookie_foreign_origin",
    "preflight",
)
ADMISSION = dict.fromkeys(HTTP_ROWS, ADMISSION_CLASSES)
MCP_BEHAVIOUR = {
    "get_skill": ("brief", "full", "level_selected", "unknown", "invalid_level"),
    "get_skill_file": ("ok", "unknown_file"),
    "get_skill_files": ("manifest", "unknown_skill"),
    "install_skill": ("local_source", "invalid_source"),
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
# The cursor cases deferred until the recorder can mint a delivery cursor for a recorded page
# (K27): each needs a cursor taken from an earlier answer or forged from one.
DEFERRED_CURSOR = frozenset(
    {
        *(
            ("get_skill", case)
            for case in (
                "cursor_continuation",
                "cursor_final_page",
                "cursor_keeps_view",
                "cursor_unicode_boundary",
                "cursor_sessionless",
                "cursor_stale",
                "cursor_tampered_offset",
                "cursor_offset_at_end",
                "cursor_negative_offset",
                "cursor_bool_offset",
                "cursor_bad_version",
                "cursor_unknown_key",
                "cursor_missing_key",
                "cursor_wrong_kind",
                "cursor_bad_hash",
                "cursor_bad_view",
                "cursor_empty_skill_id",
                "cursor_skill_with_path",
            )
        ),
        *(
            ("get_skill_file", case)
            for case in (
                "cursor_continuation",
                "cursor_forged_path",
                "cursor_skipped_prefix",
                "cursor_wrong_kind",
                "cursor_file_without_path",
            )
        ),
    }
)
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
    named[f"{FAMILY}_mcp_list_tools_gobby_skills"] = LIST_TOOLS_ROW
    named |= {f"{FAMILY}_mcp_schema_{tool}": SCHEMA_ROW for tool in MCP_TOOLS}
    for tool, cases in MCP_BEHAVIOUR.items():
        named |= {f"{FAMILY}_mcp_{tool}_{case}": MCP_ROWS[tool] for case in cases}
    named |= {
        f"{FAMILY}_mcp_{tool}_{case}": MCP_ROWS[tool]
        for tool, case in CURSOR
        if (tool, case) not in DEFERRED_CURSOR
    }
    return {_case_id(name): row for name, row in named.items()}


NAMED = _named()
CURSOR_ARGUMENTS = {
    _case_id(f"{FAMILY}_mcp_{tool}_{case}"): sent
    for (tool, case), sent in CURSOR.items()
    if (tool, case) not in DEFERRED_CURSOR
}
DEFERRED_CASES = tuple(
    sorted(_case_id(f"{FAMILY}_mcp_{tool}_{case}") for tool, case in DEFERRED_CURSOR)
)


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


@pytest.mark.parametrize("name", list(CURSOR_ARGUMENTS))
def test_cursor_case_sends_its_paging_argument(name: str) -> None:
    assert name in CASES, f"{name} is not recorded"
    arguments = _arguments(CASES[name])
    sent = CURSOR_ARGUMENTS[name]
    if sent is None:
        assert not {"cursor", "after_path"} & set(arguments), f"{name} sends a paging argument"
    else:
        assert sent in arguments, f"{name} sends no {sent}"


@pytest.mark.parametrize("name", DEFERRED_CASES)
def test_deferred_cursor_case_is_not_recorded(name: str) -> None:
    assert name not in CASES, (
        f"{name} is recorded: move it from DEFERRED_CURSOR into the named cases"
    )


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
