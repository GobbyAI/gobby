"""The admission matrix builder and the sessions, agents and worktree policy inventory.

The builder's public API is fixed so every recording family that builds admission cells can
match it. The inventory half pins the route and tool rows this chunk keeps in its own per-family
policy files under ``tests/contracts/family_policy/``, which are separate from the pilot's
inventory and are read here with plain ``json``: the live sessions rows with their two
operator-only rows and one preflight per route, the agents rows outside the definition routes
(those belong to the template families), the attention rows, the worktree and clone rows, and
the gobby-sessions, gobby-worktrees and gobby-clones registrations. No family file repeats a
pair or a tool the pilot already lists (the two sessions variables pairs and the two sessions
wait tools are the pilot's), and every family file loads through the pilot's own loader.
"""

from __future__ import annotations

import dataclasses
import json
import re
from pathlib import Path
from typing import Any

import pytest

from tests.contracts import pilot_policy
from tests.contracts.admission_matrix import (
    CALLER_CLASSES,
    OPERATOR_ONLY_EXTRA,
    SESSIONS_EXTRA,
    Cell,
    build_cells,
    policy_rows,
)

pytestmark = pytest.mark.unit

REPO_ROOT = Path(__file__).resolve().parents[2]
FAMILY_DIR = REPO_ROOT / "tests" / "contracts" / "family_policy"
V3_DIR = REPO_ROOT / "tests" / "contracts" / "v3"
SPAWN_SEND = ("gobby-agents", "spawn_agent")
FAMILIES = ("sessions_http", "sessions_mcp", "agents_http", "agents_mcp", "worktrees")
FAMILY_KEYS = {"family", "cannot_record", "admits", "routes", "tools"}
# The synthetic recipient definitions the agents MCP family sends between; they are case data,
# so they live beside the family files rather than in one.
SYNTHETIC_DEFINITIONS_PATH = REPO_ROOT / "tests" / "contracts" / "agents_mcp_definitions.json"
CANNOT_RECORD_REQUIRED = {"item", "reason", "owner"}
CANNOT_RECORD_OPTIONAL = {"rows", "rest_cases"}
_VARIABLE_SEGMENT = re.compile(r"\{[^{}/]+\}")

RULED_CALLERS = (
    "none",
    "api_key",
    "local_operator",
    "cookie",
    "managed_cookie",
    "agent_token",
    "own_session_token",
    "machine_key_selector",
    "api_key_selector",
    "break_glass_selector",
)

# The sessions rows the sessions_http family file holds.
SESSIONS_FAMILY = {
    ("GET", "/api/sessions"),
    ("GET", "/api/sessions/usage"),
    ("GET", "/api/sessions/{session_id}"),
    ("GET", "/api/sessions/{session_id}/token-events"),
    ("GET", "/api/sessions/{session_id}/changes"),
    ("GET", "/api/sessions/{session_id}/changes/diff"),
    ("GET", "/api/sessions/{session_id}/messages"),
    ("GET", "/api/sessions/{session_id}/transcript/status"),
    ("GET", "/api/sessions/{session_id}/transcript"),
    ("GET", "/api/sessions/{session_id}/stop"),
    ("DELETE", "/api/sessions/{session_id}/stop"),
    ("POST", "/api/sessions/{session_id}/stop"),
    ("POST", "/api/sessions/update_summary"),
    ("POST", "/api/sessions/{session_id}/generate-summary"),
    ("POST", "/api/sessions/web-chat"),
    ("POST", "/api/sessions/register"),
    ("POST", "/api/sessions/bulk-move"),
    ("POST", "/api/sessions/find_current"),
    ("POST", "/api/sessions/find_by_terminal_context"),
    ("POST", "/api/sessions/update_status"),
    ("POST", "/api/sessions/{session_id}/expire"),
    ("POST", "/api/sessions/{session_id}/release-composer"),
    ("POST", "/api/sessions/{session_id}/restore-transcript"),
    ("POST", "/api/sessions/{session_id}/acp/close"),
    ("POST", "/api/sessions/{session_id}/acp/delete"),
}
# The two sessions rows the pilot already lists (block matrix_post_safe), in its spelling; the
# family files use the pilot's entries instead of repeating them.
SESSIONS_PILOT = {
    ("POST", "/api/sessions/*/variables/set"),
    ("POST", "/api/sessions/*/variables/get"),
}
SESSIONS_VARIABLES_TEMPLATES = {
    "/api/sessions/{session_id}/variables/set",
    "/api/sessions/{session_id}/variables/get",
}
SESSIONS_OPERATOR_ONLY = {
    ("POST", "/api/sessions/{session_ref}/dirty-path-approvals"),
    ("POST", "/api/sessions/{session_ref}/native-terminal-binding"),
}
# Ledger rows dropped with no handler or retired to a 404: drop cases, no cells.
SESSIONS_DROPPED = {
    ("POST", "/api/sessions/{session_id}/rename"),
    ("POST", "/api/sessions/statusline"),
}
AGENTS_ROWS = {
    ("GET", "/api/agents/running"),
    ("GET", "/api/agents/runs"),
    ("GET", "/api/agents/runs/{run_id}"),
    ("GET", "/api/agents/runs/{run_id}/name"),
    ("POST", "/api/agents/cleanup"),
    ("POST", "/api/agents/runs/{run_id}/cancel"),
    ("POST", "/api/agents/spawn"),
    ("POST", "/api/agents/spawn/batch"),
    ("POST", "/api/agents/spawn/prompt-preview"),
}
ATTENTION_ROWS = {
    ("GET", "/api/attention/roster"),
    ("POST", "/api/attention/{entry_id}/metadata"),
    ("POST", "/api/attention/{entry_id}/seen"),
    ("POST", "/api/attention/{entry_id}/respond"),
}
WORKTREE_ROWS = {
    ("GET", "/api/source-control/worktrees"),
    ("POST", "/api/source-control/worktrees"),
    ("GET", "/api/source-control/worktrees/stats"),
    ("DELETE", "/api/source-control/worktrees/{worktree_id}"),
    ("POST", "/api/source-control/worktrees/cleanup"),
    ("POST", "/api/source-control/worktrees/{worktree_id}/sync"),
    ("GET", "/api/source-control/clones"),
    ("DELETE", "/api/source-control/clones/{clone_id}"),
    ("POST", "/api/source-control/clones/{clone_id}/sync"),
}
# (family, bare block name) -> the pairs that block holds; the loader prefixes "<family>.".
ROUTE_BLOCKS = {
    ("sessions_http", "http"): SESSIONS_FAMILY,
    ("sessions_http", "operator_only"): SESSIONS_OPERATOR_ONLY,
    ("agents_http", "http"): AGENTS_ROWS,
    ("agents_http", "attention"): ATTENTION_ROWS,
    ("worktrees", "http"): WORKTREE_ROWS,
}

SESSIONS_TOOLS = {
    "get_session",
    "get_current_session",
    "list_sessions",
    "session_stats",
    "get_usage_breakdown",
    "get_session_commits",
    "mark_loop_complete",
    "get_session_messages",
    "search_session_messages",
    "query_readonly",
    "register_session",
    "hold_session_claims",
    "release_session_claims_hold",
    "restore_session_transcript",
    "get_transcript_status",
    "get_handoff",
    "feedback",
    "set_handoff",
    "release_composer",
    "set_status_line",
}
# The four terminal tools are schema-only in the sessions family (R9); their rows belong to the
# terminal corpus (family_policy/terminal_gap.json).
SCHEMA_ONLY_SESSIONS_TOOLS = {"capture_output", "send_keys", "send_wake", "terminate_terminal"}
WORKTREE_TOOLS = {
    "create_worktree",
    "get_worktree",
    "list_worktrees",
    "get_worktree_stats",
    "get_worktree_by_task",
    "claim_worktree",
    "release_worktree",
    "delete_worktree",
    "mark_worktree_merged",
    "abandon_worktree",
    "reactivate_worktree",
    "link_task_to_worktree",
    "set_worktree_note",
    "sync_worktree",
    "merge_worktree",
    "push_branch",
    "detect_stale_worktrees",
    "cleanup_stale_worktrees",
}
CLONE_TOOLS = {
    "create_clone",
    "get_clone",
    "list_clones",
    "claim_clone",
    "release_clone",
    "get_clone_by_task",
    "link_task_to_clone",
    "get_clone_stats",
    "detect_stale_clones",
    "cleanup_stale_clones",
    "delete_clone",
    "sync_clone",
    "merge_clone",
}


def _family(name: str) -> dict[str, Any]:
    """One family policy file, read with plain ``json`` so it needs no pilot loader."""
    path = FAMILY_DIR / f"{name}.json"
    assert path.is_file(), f"the family policy file {path.relative_to(REPO_ROOT)} does not exist"
    document = json.loads(path.read_text())
    assert isinstance(document, dict), f"{path.name} is not a JSON object"
    return document


def _effective() -> dict[str, Any]:
    """The pilot inventory plus every family's blocks under ``<family>.<block>``."""
    pilot = pilot_policy.load_policy()
    routes = dict(pilot["routes"])
    tools = dict(pilot["tools"])
    for name in FAMILIES:
        document = _family(name)
        routes.update({f"{name}.{block}": pairs for block, pairs in document["routes"].items()})
        tools.update({f"{name}.{block}": entries for block, entries in document["tools"].items()})
    return {"routes": routes, "tools": tools}


def _block_pairs(document: dict[str, Any], block: str) -> list[tuple[str, str]]:
    return [(pair["method"], pair["route"]) for pair in document["routes"].get(block, [])]


def _block_tools(document: dict[str, Any], block: str) -> set[tuple[str, str]]:
    return {(entry["server"], entry["tool"]) for entry in document["tools"].get(block, [])}


def _shape(method: str, route: str) -> tuple[str, str]:
    """A pair with every ``{name}`` segment spelled ``*``, so two spellings compare equal."""
    return method, _VARIABLE_SEGMENT.sub("*", route)


def _ledger_keys() -> set[str]:
    text = (REPO_ROOT / "docs" / "port" / "ledger.md").read_text()
    return set(re.findall(r"`HTTP ([A-Z*]+ /\S*)`", text))


def test_caller_classes_and_extras_are_the_ruled_tuples() -> None:
    assert CALLER_CLASSES == RULED_CALLERS, "the caller classes differ from the shared ten"
    assert SESSIONS_EXTRA == ("cors_preflight",), "the sessions extra differs from the preflight"
    assert OPERATOR_ONLY_EXTRA == ("forged_identity", "wrong_break_glass"), (
        "the operator-only extra differs from the forged identity and wrong break-glass callers"
    )


def test_build_cells_orders_rows_then_callers_then_extras() -> None:
    # Route slugs long enough that no cell name is 43 characters (that one length is suffixed).
    rows = [("POST", "/api/synthetic/{item_id}/close"), ("GET", "/api/synthetic-items")]
    cells = build_cells("synthetic_http", rows, extra=SESSIONS_EXTRA)
    expected = [
        Cell(
            route=route,
            method=method,
            caller=caller,
            case_name=f"synthetic_http_admission_{method.lower()}_{slug}_{caller}",
        )
        for (method, route), slug in zip(
            rows, ("synthetic_item_id_close", "synthetic_items"), strict=True
        )
        for caller in (*RULED_CALLERS, "cors_preflight")
    ]
    assert cells == expected, "the cells are not rows in order, callers in class order, then extra"
    field = "caller"
    with pytest.raises(dataclasses.FrozenInstanceError):
        setattr(cells[0], field, "cookie")


def test_build_cells_slugs_hyphens_and_named_segments_into_the_case_name() -> None:
    rows = [("POST", "/api/synthetic/{item_ref}/dirty-path-approvals")]
    cells = build_cells("synthetic_http", rows, extra=(*SESSIONS_EXTRA, *OPERATOR_ONLY_EXTRA))
    names = [cell.case_name for cell in cells]
    prefix = "synthetic_http_admission_post_synthetic_item_ref_dirty_path_approvals_"
    assert names == [
        f"{prefix}{caller}"
        for caller in (*RULED_CALLERS, "cors_preflight", "forged_identity", "wrong_break_glass")
    ], "the case names do not carry the method, the route slug and the caller"


def test_build_cells_suffixes_only_a_43_character_case_name() -> None:
    # "synthetic_http_admission_get_" is 29 characters and the slug "abcdefg" 7, so only the
    # "cookie" cell (6) reaches the proof-value length of 43 that the redaction pattern reads.
    cells = build_cells("synthetic_http", [("GET", "/api/abcdefg")])
    names = {cell.caller: cell.case_name for cell in cells}
    stem = "synthetic_http_admission_get_abcdefg"
    assert names["cookie"] == f"{stem}_cookie_case", "a 43-character name carries no _case"
    assert names["none"] == f"{stem}_none", "a 41-character name changed"
    assert names["api_key"] == f"{stem}_api_key", "a 44-character name changed"
    assert all(len(name) != 43 for name in names.values()), "a cell name is 43 characters long"


@pytest.mark.parametrize(
    ("rows", "extra"),
    [
        ([("GET", "/api/synthetic"), ("GET", "/api/synthetic")], ()),
        ([("GET", "/api/synthetic")], ("synthetic_unknown_caller",)),
        ([("GET", "/api/synthetic")], ("cookie",)),
    ],
    ids=["repeated_row", "unknown_extra", "extra_repeats_a_class"],
)
def test_build_cells_refuses_repeats_and_unknown_extras(
    rows: list[tuple[str, str]], extra: tuple[str, ...]
) -> None:
    with pytest.raises(ValueError, match="admission"):
        build_cells("synthetic_http", rows, extra=extra)


def test_build_cells_refuses_distinct_rows_whose_case_names_collide() -> None:
    rows = [("GET", "/api/synthetic/a-b"), ("GET", "/api/synthetic/a_b")]
    with pytest.raises(ValueError, match="admission") as refusal:
        build_cells("synthetic_http", rows)
    message = str(refusal.value)
    assert "GET /api/synthetic/a-b" in message, "the refusal does not name the first row"
    assert "GET /api/synthetic/a_b" in message, "the refusal does not name the second row"


def test_policy_rows_reads_by_segment_prefix_skips_preflight_and_merges_spellings() -> None:
    policy = {
        "routes": {
            "synthetic_safe": [
                {"method": "POST", "route": "/api/synthetic/*/variables/get"},
                {"method": "GET", "route": "/api/synthetic-other"},
            ],
            "synthetic_http": [
                {"method": "GET", "route": "/api/synthetic"},
                {"method": "POST", "route": "/api/synthetic/{item_id}/variables/get"},
                {"method": "DELETE", "route": "/api/synthetic/{item_id}"},
            ],
            "synthetic_preflight": [
                {"method": "OPTIONS", "route": "/api/synthetic", "reason": "synthetic"},
            ],
        }
    }
    assert policy_rows(policy, "/api/synthetic") == [
        ("POST", "/api/synthetic/{item_id}/variables/get"),
        ("GET", "/api/synthetic"),
        ("DELETE", "/api/synthetic/{item_id}"),
    ], "policy_rows does not keep one named spelling per row under the segment prefix"


def test_family_policy_files_have_the_ruled_keys_and_shapes() -> None:
    for name in FAMILIES:
        document = _family(name)
        assert set(document) == FAMILY_KEYS, f"{name}.json keys differ from the family file keys"
        assert document["family"] == name, f"{name}.json names another family"
        for row in document["cannot_record"]:
            assert CANNOT_RECORD_REQUIRED <= set(row), f"{name}: a cannot_record row lacks a key"
            assert set(row) <= CANNOT_RECORD_REQUIRED | CANNOT_RECORD_OPTIONAL, (
                f"{name}: a cannot_record row is not in the pilot row shape"
            )
            assert all(isinstance(row[key], str) and row[key] for key in CANNOT_RECORD_REQUIRED)
        bad_admits = [
            entry for entry in document["admits"] if not re.fullmatch(r"[A-Z]+ /\S+", entry)
        ]
        assert bad_admits == [], f"{name}: {bad_admits} are not '<METHOD> <route>'"
        blocks = [*document["routes"], *document["tools"]]
        assert [block for block in blocks if "." in block] == [], f"{name}: a block is not bare"


def test_the_pilot_loader_accepts_every_family_file() -> None:
    try:
        families = pilot_policy.load_family_policies()
    except pilot_policy.FamilyPolicyError as error:
        pytest.fail(f"the pilot loader refuses a family policy file: {error}")
    # The pilot keeps its own family files (gateway) in the same directory.
    missing = sorted(set(FAMILIES) - set(families))
    assert not missing, f"the loader did not read these family files: {missing}"


def test_agents_mcp_synthetic_definitions_are_synthetic_with_sender_capabilities() -> None:
    path = SYNTHETIC_DEFINITIONS_PATH
    assert path.is_file(), f"{path.relative_to(REPO_ROOT)} does not exist"
    definitions = json.loads(path.read_text())
    assert isinstance(definitions, list) and definitions, "no synthetic recipient definitions"
    for definition in definitions:
        assert str(definition["name"]).startswith("synthetic-"), "a definition is not synthetic"
        capabilities = definition["message_sender_capabilities"]
        assert isinstance(capabilities, list), "message_sender_capabilities is not a list"
        assert all(isinstance(capability, str) for capability in capabilities)


def test_family_files_repeat_none_of_the_pilot_pairs_or_tools() -> None:
    pilot = pilot_policy.load_policy()
    seen_pairs = {
        _shape(pair["method"], pair["route"])
        for pairs in pilot["routes"].values()
        for pair in pairs
    }
    seen_tools = {
        (entry["server"], entry["tool"]) for entries in pilot["tools"].values() for entry in entries
    }
    for name in FAMILIES:
        document = _family(name)
        for block, pairs in document["routes"].items():
            for pair in pairs:
                shape = _shape(pair["method"], pair["route"])
                assert shape not in seen_pairs, f"{name}.{block} repeats {shape}"
                seen_pairs.add(shape)
        for block, entries in document["tools"].items():
            for entry in entries:
                tool = (entry["server"], entry["tool"])
                assert tool not in seen_tools, f"{name}.{block} repeats the tool {tool}"
                seen_tools.add(tool)


def test_sessions_inventory_holds_the_live_rows_and_the_operator_only_block() -> None:
    family = _family("sessions_http")
    rows = policy_rows(family, "/api/sessions")
    assert set(rows) == SESSIONS_FAMILY | SESSIONS_OPERATOR_ONLY and len(rows) == 27, (
        "the sessions family rows differ from the 27 live sessions routes the pilot lacks"
    )
    assert set(_block_pairs(family, "operator_only")) == SESSIONS_OPERATOR_ONLY
    effective = policy_rows(_effective(), "/api/sessions")
    assert len(effective) == len(set(effective)), "the effective sessions rows repeat a pair"
    assert set(effective) == SESSIONS_FAMILY | SESSIONS_OPERATOR_ONLY | SESSIONS_PILOT, (
        "the effective sessions rows differ from the 29 live sessions routes"
    )
    assert set(effective) & SESSIONS_DROPPED == set(), "a dropped sessions row has admission cells"


def test_sessions_preflight_block_holds_one_options_pair_per_sessions_route() -> None:
    preflight = _family("sessions_http")["routes"].get("preflight", [])
    pairs = [(pair.get("method"), pair.get("route")) for pair in preflight]
    templates = {
        route for _method, route in SESSIONS_FAMILY | SESSIONS_OPERATOR_ONLY
    } | SESSIONS_VARIABLES_TEMPLATES
    assert {route for _method, route in pairs} == templates, (
        "the sessions preflight routes differ from the sessions route templates"
    )
    assert len(pairs) == len(set(pairs)), "the sessions preflight block repeats a pair"
    assert all(pair.get("method") == "OPTIONS" and pair.get("reason") for pair in preflight), (
        "a sessions preflight pair is not OPTIONS or carries no reason"
    )


def test_agents_attention_and_worktree_inventories_hold_their_rows() -> None:
    agents_http = _family("agents_http")
    agents = policy_rows(agents_http, "/api/agents")
    assert set(agents) == AGENTS_ROWS and len(agents) == len(AGENTS_ROWS), (
        "the agents rows differ from the nine rows outside the definition routes"
    )
    assert not [route for _m, route in agents if route.startswith("/api/agents/definitions")]
    assert set(policy_rows(agents_http, "/api/attention")) == ATTENTION_ROWS
    worktrees = _family("worktrees")
    checkouts = [
        *policy_rows(worktrees, "/api/source-control/worktrees"),
        *policy_rows(worktrees, "/api/source-control/clones"),
    ]
    assert set(checkouts) == WORKTREE_ROWS and len(checkouts) == len(WORKTREE_ROWS), (
        "the worktree and clone rows differ from the nine source-control checkout rows"
    )


def test_family_route_blocks_are_ledger_keys_and_match_their_rows() -> None:
    known = _ledger_keys()
    for (name, block), expected in ROUTE_BLOCKS.items():
        document = _family(name)
        assert block in document["routes"], f"{name}.json lacks the route block {block}"
        pairs = _block_pairs(document, block)
        assert set(pairs) == expected and len(pairs) == len(expected), f"{name}.{block} differs"
        unknown = [f"{m} {r}" for m, r in pairs if f"{m} {r}" not in known]
        assert unknown == [], f"{name}.{block}: {unknown} are not ledger keys"


def test_tool_inventory_holds_the_registrations_and_no_spawn_send() -> None:
    sessions = {("gobby-sessions", tool) for tool in SESSIONS_TOOLS}
    hub = {("gobby-hub", "list_cross_project_sessions")}
    assert _block_tools(_family("sessions_mcp"), "sessions") == sessions | hub, (
        "the sessions tool block differs from the 20 behavioural registrations and the hub listing"
    )
    schema_only = {("gobby-sessions", tool) for tool in SCHEMA_ONLY_SESSIONS_TOOLS}
    assert _block_tools(_family("terminal_gap"), "terminal_gap_tools") == schema_only, (
        "the terminal corpus does not own the four schema-only sessions tools"
    )
    worktree_family = _family("worktrees")
    worktrees = {("gobby-worktrees", tool) for tool in WORKTREE_TOOLS}
    assert _block_tools(worktree_family, "worktrees") == worktrees, "the worktree tools differ"
    clones = {("gobby-clones", tool) for tool in CLONE_TOOLS}
    assert _block_tools(worktree_family, "clones") == clones, "the clone tools differ"
    spawn_blocks = [
        block
        for block, entries in _effective()["tools"].items()
        if any((entry["server"], entry["tool"]) == SPAWN_SEND for entry in entries)
    ]
    assert spawn_blocks == ["agents_mcp.agents"], (
        "only the agents MCP family lists spawn_agent, and only for its recorded refusal"
    )


def test_every_recorded_spawn_agent_send_is_a_refusal() -> None:
    sends = []
    for path in sorted(V3_DIR.glob("*.json")):
        case = json.loads(path.read_text())
        invocation = case.get("invocation") if isinstance(case, dict) else None
        if not isinstance(invocation, dict):
            continue
        if (invocation.get("server"), invocation.get("tool")) == SPAWN_SEND:
            sends.append(case)
    assert sends, "no recorded case sends spawn_agent, so the agents MCP listing is stale"
    launched = [case["name"] for case in sends if case["response"].get("success") is not False]
    assert launched == [], f"a recorded spawn_agent send is not a refusal: {launched}"


def test_matrix_cells_over_the_inventory_have_the_ruled_counts_and_unique_names() -> None:
    effective = _effective()
    operator_only = _block_pairs(_family("sessions_http"), "operator_only")
    ordinary = [row for row in policy_rows(effective, "/api/sessions") if row not in operator_only]
    sessions = [
        *build_cells("sessions_http", ordinary, extra=SESSIONS_EXTRA),
        *build_cells("sessions_http", operator_only, extra=(*SESSIONS_EXTRA, *OPERATOR_ONLY_EXTRA)),
    ]
    agents = build_cells(
        "agents_http",
        [*policy_rows(effective, "/api/agents"), *policy_rows(effective, "/api/attention")],
    )
    worktrees = build_cells(
        "worktrees",
        [
            *policy_rows(effective, "/api/source-control/worktrees"),
            *policy_rows(effective, "/api/source-control/clones"),
        ],
    )
    counts = {
        "sessions_http": len(sessions),
        "agents_http": len(agents),
        "worktrees": len(worktrees),
    }
    assert counts == {"sessions_http": 323, "agents_http": 130, "worktrees": 90}, (
        "the matrix cell counts differ from 27 x 11 + 2 x 13, 13 x 10 and 9 x 10"
    )
    names = [cell.case_name for cell in (*sessions, *agents, *worktrees)]
    assert len(names) == len(set(names)), "two admission cells share a case name"
    diff_cookie = "sessions_http_admission_get_sessions_session_id_changes_diff_cookie"
    assert diff_cookie in names, "the changes diff cookie cell is not named by its route slug"
