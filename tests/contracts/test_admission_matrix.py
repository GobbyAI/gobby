"""The admission matrix builder and the sessions, agents and worktree policy inventory.

The builder's public API is fixed by ruling C4 so the sibling REC chunks can match it. The
inventory half pins the route and tool rows this chunk appends to ``pilot_policy.json``: the
live sessions rows with their two operator-only rows and one preflight per route, the agents
rows outside the definition routes (C1), the attention rows, the worktree and clone rows, and
the gobby-sessions, gobby-worktrees and gobby-clones registrations.
"""

from __future__ import annotations

import dataclasses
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

SESSIONS_ORDINARY = {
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
    ("POST", "/api/sessions/{session_id}/variables/set"),
    ("POST", "/api/sessions/{session_id}/variables/get"),
}
SESSIONS_OPERATOR_ONLY = {
    ("POST", "/api/sessions/{session_ref}/dirty-path-approvals"),
    ("POST", "/api/sessions/{session_ref}/native-terminal-binding"),
}
# Ledger rows dropped with no handler (#25485) or retired to a 404 (#19319): drop cases, no cells.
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
ROUTE_BLOCKS = {
    "sessions_http": SESSIONS_ORDINARY,
    "sessions_http_operator_only": SESSIONS_OPERATOR_ONLY,
    "agents_http": AGENTS_ROWS,
    "attention_http": ATTENTION_ROWS,
    "worktrees_http": WORKTREE_ROWS,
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
    "capture_output",
    "send_keys",
    "send_wake",
    "terminate_terminal",
}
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


def _block_pairs(policy: dict[str, Any], block: str) -> list[tuple[str, str]]:
    return [(pair["method"], pair["route"]) for pair in policy["routes"].get(block, [])]


def _ledger_keys() -> set[str]:
    text = (REPO_ROOT / "docs" / "port" / "ledger.md").read_text()
    return set(re.findall(r"`HTTP ([A-Z*]+ /\S*)`", text))


def _block_tools(policy: dict[str, Any], block: str) -> set[tuple[str, str]]:
    return {(entry["server"], entry["tool"]) for entry in policy["tools"].get(block, [])}


def test_caller_classes_and_extras_are_the_ruled_tuples() -> None:
    assert CALLER_CLASSES == RULED_CALLERS, "the caller classes differ from ruling C4"
    assert SESSIONS_EXTRA == ("cors_preflight",), "the sessions extra differs from ruling C4"
    assert OPERATOR_ONLY_EXTRA == ("forged_identity", "wrong_break_glass"), (
        "the operator-only extra differs from ruling C4"
    )


def test_build_cells_orders_rows_then_callers_then_extras() -> None:
    rows = [("POST", "/api/synthetic/{item_id}/close"), ("GET", "/api/synthetic")]
    cells = build_cells("synthetic_http", rows, extra=SESSIONS_EXTRA)
    expected = [
        Cell(
            route=route,
            method=method,
            caller=caller,
            case_name=f"synthetic_http_admission_{method.lower()}_{slug}_{caller}",
        )
        for (method, route), slug in zip(
            rows, ("synthetic_item_id_close", "synthetic"), strict=True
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


def test_sessions_inventory_holds_the_live_rows_and_the_operator_only_block() -> None:
    policy = pilot_policy.load_policy()
    rows = policy_rows(policy, "/api/sessions")
    assert len(rows) == len(set(rows)), "the sessions rows repeat a pair"
    assert set(rows) == SESSIONS_ORDINARY | SESSIONS_OPERATOR_ONLY, (
        "the sessions rows differ from the 29 live sessions routes"
    )
    assert set(_block_pairs(policy, "sessions_http_operator_only")) == SESSIONS_OPERATOR_ONLY
    assert set(rows) & SESSIONS_DROPPED == set(), "a dropped sessions row has admission cells"


def test_sessions_preflight_block_holds_one_options_pair_per_sessions_route() -> None:
    policy = pilot_policy.load_policy()
    preflight = policy["routes"].get("sessions_http_preflight", [])
    pairs = [(pair.get("method"), pair.get("route")) for pair in preflight]
    templates = {route for _method, route in SESSIONS_ORDINARY | SESSIONS_OPERATOR_ONLY}
    assert {route for _method, route in pairs} == templates, (
        "the sessions preflight routes differ from the sessions route templates"
    )
    assert len(pairs) == len(set(pairs)), "the sessions preflight block repeats a pair"
    assert all(pair.get("method") == "OPTIONS" and pair.get("reason") for pair in preflight), (
        "a sessions preflight pair is not OPTIONS or carries no reason"
    )


def test_agents_attention_and_worktree_inventories_hold_their_rows() -> None:
    policy = pilot_policy.load_policy()
    agents = policy_rows(policy, "/api/agents")
    assert set(agents) == AGENTS_ROWS and len(agents) == len(AGENTS_ROWS), (
        "the agents rows differ from the nine rows outside the definition routes (C1)"
    )
    assert not [route for _m, route in agents if route.startswith("/api/agents/definitions")]
    assert set(policy_rows(policy, "/api/attention")) == ATTENTION_ROWS
    checkouts = [
        *policy_rows(policy, "/api/source-control/worktrees"),
        *policy_rows(policy, "/api/source-control/clones"),
    ]
    assert set(checkouts) == WORKTREE_ROWS and len(checkouts) == len(WORKTREE_ROWS), (
        "the worktree and clone rows differ from the nine source-control checkout rows"
    )


def test_appended_route_blocks_are_ledger_keys_and_match_their_rows() -> None:
    policy = pilot_policy.load_policy()
    missing = [block for block in ROUTE_BLOCKS if block not in policy["routes"]]
    assert missing == [], f"the policy inventory lacks the route blocks {missing}"
    known = _ledger_keys()
    for block, expected in ROUTE_BLOCKS.items():
        pairs = _block_pairs(policy, block)
        assert set(pairs) == expected and len(pairs) == len(expected), f"{block} differs"
        unknown = [f"{m} {r}" for m, r in pairs if f"{m} {r}" not in known]
        assert unknown == [], f"{block}: {unknown} are not ledger keys"


def test_tool_inventory_holds_the_registrations_and_no_spawn_send() -> None:
    policy = pilot_policy.load_policy()
    sessions = {("gobby-sessions", tool) for tool in SESSIONS_TOOLS}
    hub = {("gobby-hub", "list_cross_project_sessions")}
    assert _block_tools(policy, "sessions_mcp") == sessions | hub, (
        "the sessions tool block differs from the 24 registrations and the hub listing"
    )
    worktrees = {("gobby-worktrees", tool) for tool in WORKTREE_TOOLS}
    assert _block_tools(policy, "worktrees_mcp") == worktrees, "the worktree tools differ"
    clones = {("gobby-clones", tool) for tool in CLONE_TOOLS}
    assert _block_tools(policy, "clones_mcp") == clones, "the clone tools differ"
    listed = {
        (entry["server"], entry["tool"])
        for entries in policy["tools"].values()
        for entry in entries
    }
    assert ("gobby-agents", "spawn_agent") not in listed, "an H family lists a spawn_agent send"


def test_matrix_cells_over_the_inventory_have_the_ruled_counts_and_unique_names() -> None:
    policy = pilot_policy.load_policy()
    operator_only = _block_pairs(policy, "sessions_http_operator_only")
    ordinary = [row for row in policy_rows(policy, "/api/sessions") if row not in operator_only]
    sessions = [
        *build_cells("sessions_http", ordinary, extra=SESSIONS_EXTRA),
        *build_cells("sessions_http", operator_only, extra=(*SESSIONS_EXTRA, *OPERATOR_ONLY_EXTRA)),
    ]
    agents = build_cells(
        "agents_http",
        [*policy_rows(policy, "/api/agents"), *policy_rows(policy, "/api/attention")],
    )
    worktrees = build_cells(
        "worktrees",
        [
            *policy_rows(policy, "/api/source-control/worktrees"),
            *policy_rows(policy, "/api/source-control/clones"),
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
