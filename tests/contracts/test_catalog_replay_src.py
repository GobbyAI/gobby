"""Replay target for the source-control family: every recorded case, on its group's daemon.

The HTTP cases run on temp repositories. Each case that reads or changes a seeded repository
carries a ``git_delta`` effect over the case checkout, so a replay proves the git state each
request leaves behind, not only its response.

The status cases a daemon case cannot drive (git failure and timeout, the remote node's reply,
refusal and timeout, and the 30 s debounce) are in-process cases of the same family, named in
``test_catalog_inproc_src.py``.
"""

from __future__ import annotations

from collections.abc import Iterator

import pytest

from tests.contracts import pilot_family, pilot_policy, pilot_replay
from tests.contracts.catalog import corpus

FAMILY = "catalog_src"
FAMILIES = (FAMILY,)
CASES = {str(case["name"]): case for case in pilot_family.family_cases(*FAMILIES)}
IN_PROCESS_CASES = {str(case["id"]): case for case in corpus.load_family(FAMILY)}
POLICY = pilot_policy.load_policy()
# The one parameter while no case is recorded, so the replay test fails rather than skipping.
NO_CASE = "no_recorded_case"

STATUS = "HTTP GET /api/source-control/status"
BRANCHES = "HTTP GET /api/source-control/branches"
CHECKOUT = "HTTP POST /api/source-control/branches/checkout"
COMMITS = "HTTP GET /api/source-control/branches/{branch_name:path}/commits"
DIFF = "HTTP GET /api/source-control/diff"

# Each HTTP case of the family: (case name, ledger key, recorded status, carries a git_delta).
EXPECTED_HTTP: tuple[tuple[str, str, int, bool], ...] = (
    ("catalog_src_http_status_unknown_project", STATUS, 200, False),
    ("catalog_src_http_status_checkout_free_project", STATUS, 200, False),
    ("catalog_src_http_status_trunk_no_upstream", STATUS, 200, True),
    ("catalog_src_http_status_upstream_ahead_behind", STATUS, 200, True),
    ("catalog_src_http_status_plain_dir_answers_enclosing_repo_branch", STATUS, 200, False),
    ("catalog_src_http_status_project_without_checkout", STATUS, 409, False),
    ("catalog_src_http_status_unknown_machine", STATUS, 403, False),
    ("catalog_src_http_status_remote_machine_no_project", STATUS, 422, False),
    ("catalog_src_http_status_remote_machine_no_checkout", STATUS, 404, False),
    ("catalog_src_http_status_remote_machine_disconnected", STATUS, 200, False),
    ("catalog_src_http_status_worktree_and_clone_counts", STATUS, 200, True),
    ("catalog_src_http_branches_unknown_project", BRANCHES, 200, False),
    ("catalog_src_http_branches_local_upstream_worktree", BRANCHES, 200, True),
    ("catalog_src_http_checkout_invalid_ref_dotdot", CHECKOUT, 400, False),
    ("catalog_src_http_checkout_invalid_ref_leading_dash", CHECKOUT, 400, False),
    ("catalog_src_http_checkout_invalid_ref_at_sign", CHECKOUT, 400, False),
    ("catalog_src_http_checkout_invalid_ref_plus", CHECKOUT, 400, False),
    ("catalog_src_http_checkout_invalid_ref_inner_space", CHECKOUT, 400, False),
    ("catalog_src_http_checkout_invalid_ref_empty_name", CHECKOUT, 400, False),
    ("catalog_src_http_checkout_invalid_ref_inner_plus", CHECKOUT, 400, False),
    ("catalog_src_http_checkout_unknown_project", CHECKOUT, 400, False),
    ("catalog_src_http_checkout_branch_absent", CHECKOUT, 404, True),
    ("catalog_src_http_checkout_remote_tracking_only", CHECKOUT, 404, True),
    ("catalog_src_http_checkout_switch", CHECKOUT, 200, True),
    ("catalog_src_http_checkout_dirty_tree_blocked", CHECKOUT, 409, True),
    ("catalog_src_http_commits_default_limit", COMMITS, 200, True),
    ("catalog_src_http_commits_limit_max", COMMITS, 200, True),
    ("catalog_src_http_commits_limit_zero", COMMITS, 422, False),
    ("catalog_src_http_commits_limit_over_max", COMMITS, 422, False),
    ("catalog_src_http_commits_slash_branch", COMMITS, 200, True),
    ("catalog_src_http_commits_unknown_branch", COMMITS, 200, True),
    ("catalog_src_http_commits_invalid_ref", COMMITS, 400, False),
    ("catalog_src_http_diff_default_base_absent", DIFF, 200, True),
    ("catalog_src_http_diff_diverged_branches", DIFF, 200, True),
    ("catalog_src_http_diff_unknown_refs", DIFF, 200, True),
    ("catalog_src_http_diff_patch_truncated_multibyte", DIFF, 200, True),
    ("catalog_src_http_diff_invalid_ref", DIFF, 400, False),
    ("catalog_src_http_diff_unknown_project", DIFF, 400, False),
)
EXPECTED_HTTP_NAMES = tuple(name for name, _, _, _ in EXPECTED_HTTP)
GIT_DELTA_NAMES = tuple(name for name, _, _, delta in EXPECTED_HTTP if delta)
INVENTORY_PREFIXES = (f"{FAMILY}_admission_", f"{FAMILY}_confined_")


MERGE_SERVER = "gobby-merge"
MERGE_OUTCOMES = {
    "merge_start": (
        "missing_worktree",
        "missing_source",
        "unknown_worktree",
        "pathless_worktree",
        "same_source_and_target",
        "source_branch_mismatch",
        "clean_resolution",
        "conflicting_resolution",
        "reuse_resolved",
        "reuse_pending",
        "refresh_empty_pending",
        "different_active_pending",
        "target_checked_out_as_source",
        "no_ff_bypasses_reuse",
        "local_target_ref",
        "explicit_origin_target_ref",
        "refresh_stale_resolved",
    ),
    "merge_status": (
        "missing_resolution",
        "unknown_resolution",
        "invalid_resolution_id",
        "conflict_summary",
        "conflict_content",
        "rehydrate_stale_content",
        "hydrate_missing_conflict_rows",
    ),
    "merge_resolve": (
        "missing_conflict",
        "unknown_conflict",
        "invalid_conflict_id",
        "ai_resolves_current_hunks",
        "llm_resolution_exception",
        "llm_empty_response",
        "llm_hunk_count_mismatch",
        "manual_markers_refused",
        "manual_content_accepted",
        "missing_method",
    ),
    "merge_apply": (
        "missing_resolution",
        "unknown_resolution",
        "pending_conflicts",
        "commits_resolved_merge",
        "markers_refused",
        "dirty_tree_refused",
        "dirty_after_commit_warning",
        "allows_sync_file",
        "fast_forward_reused_resolution",
        "restore_detached_head",
        "lock_released_after_error",
        "git_commit_failed",
        "legacy_inverted_resolution",
    ),
    "merge_abort": (
        "missing_resolution",
        "unknown_resolution",
        "already_resolved",
        "restores_checkout",
    ),
    "verify_in_worktree": (
        "empty_command",
        "parse_error",
        "git_status",
        "git_subcommand_refused",
        "external_diff_refused",
        "no_index_refused",
        "unknown_command",
        "unscoped_test",
        "filters_environment",
        "binary_missing",
        "final_dirty_tree",
        "env_wrapper_without_assignment",
        "unknown_worktree",
        "pathless_worktree",
        "ambiguous_worktree",
    ),
    "probe_branch_protection": (
        "missing_path",
        "no_origin",
        "bare_origin",
    ),
    "analyze_merge_landscape": (
        "worktree_divergence",
        "path_missing_on_disk",
    ),
    "predict_conflicts": (
        "clean_pair",
        "conflicting_pair",
        "empty_worktree_ids",
        "unknown_worktree",
        "ambiguous_worktree",
        "no_branch",
        "merge_tree_failed",
    ),
    "cherry_pick_into_worktree": (
        "applies_commit",
        "conflict_leaves_cherry_pick_head",
        "empty_commits",
        "unknown_worktree",
        "pathless_worktree",
        "ambiguous_worktree",
        "unknown_commit",
    ),
    "merge_subset": (
        "commits_only_requested_paths",
        "missing_source",
        "empty_paths",
        "unknown_worktree",
        "pathless_worktree",
        "ambiguous_worktree",
        "checkout_failure",
        "commit_failure",
    ),
    "inspect_merge_state": (
        "orphaned_merge",
        "unknown_worktree",
        "pathless_worktree",
        "ambiguous_worktree",
        "git_dir_unavailable",
    ),
}


def merge_case_name(tool: str, outcome: str) -> str:
    name = f"{FAMILY}_mcp_{tool}_{outcome}"
    return name + "_case" if len(name) == 43 else name


EXPECTED_MERGE = tuple(
    (merge_case_name(tool, outcome), tool)
    for tool, outcomes in MERGE_OUTCOMES.items()
    for outcome in outcomes
)


EXPECTED_MERGE_GAPS = (
    ("merge_start", "parallel_start"),
    ("merge_start", "storage_error"),
    ("merge_resolve", "llm_service_unavailable"),
    ("merge_resolve", "llm_empty_at_resolver"),
    ("merge_resolve", "parallel_resolve"),
    ("merge_resolve", "resolver_error"),
    ("merge_apply", "managers_missing"),
    ("merge_apply", "head_lookup_after_commit_failed"),
    ("merge_apply", "malformed_conflict_never_reports_git_auto"),
    ("merge_abort", "managers_missing"),
    ("merge_abort", "git_abort_failed"),
    ("analyze_merge_landscape", "worktree_manager_missing"),
    ("analyze_merge_landscape", "git_manager_missing"),
    ("predict_conflicts", "worktree_manager_missing"),
    ("predict_conflicts", "git_manager_missing"),
    ("cherry_pick_into_worktree", "worktree_manager_missing"),
    ("cherry_pick_into_worktree", "git_manager_missing"),
    ("merge_subset", "worktree_manager_missing"),
    ("merge_subset", "git_manager_missing"),
    ("merge_subset", "git_add_failed"),
    ("inspect_merge_state", "worktree_manager_missing"),
    ("inspect_merge_state", "git_manager_missing"),
    ("verify_in_worktree", "worktree_manager_missing"),
    ("verify_in_worktree", "git_manager_missing"),
    ("verify_in_worktree", "status_failed_after_verification"),
    ("verify_in_worktree", "command_timeout"),
)


@pytest.mark.parametrize(("tool", "outcome"), EXPECTED_MERGE_GAPS)
def test_merge_gap_has_in_process_evidence(tool: str, outcome: str) -> None:
    name = merge_case_name(tool, outcome)
    rows = pilot_policy.load_family_policies()[FAMILY]["cannot_record"]
    matches = [row for row in rows if row["item"] == name]
    assert len(matches) == 1, f"{name} needs one cannot_record row"
    row = matches[0]
    assert row["reason"]
    evidence = row["evidence"]
    assert evidence.startswith("catalog_src_inproc_")
    assert evidence in IN_PROCESS_CASES, f"{name} needs a runnable in-process twin"
    assert row["owner"] == "Rust SRC chunk"
    if outcome == "llm_service_unavailable":
        # resolver.py also returns this failure from _resolve_full_file. Service
        # initialization in runner_init/services.py can leave llm_service unset.
        twin = IN_PROCESS_CASES[evidence]
        kwargs = twin.get("kwargs", {})
        assert "llm_service" in kwargs and kwargs.get("llm_service") is None
        expected = twin.get("expect", {}).get("result", {})
        assert expected.get("failure_reason") == "llm_service_unavailable; llm_service_unavailable"


@pytest.mark.parametrize(("name", "tool"), EXPECTED_MERGE)
def test_merge_case_is_recorded(name: str, tool: str) -> None:
    assert name in CASES, f"{name} is not a recorded {FAMILY} case"
    case = CASES[name]
    assert case.get("kind") == "mcp"
    assert case.get("ledger_key") == f"MCP {MERGE_SERVER}:{tool}"
    pinned = pilot_family.pin(FAMILY, "CATALOG_SRC")
    assert pinned is not None and f"{name}.json" in pinned
    tools = pilot_policy.load_family_policies()[FAMILY]["tools"][MERGE_SERVER]
    assert {"server": MERGE_SERVER, "tool": tool} in tools


def test_recorded_merge_cases_are_exactly_the_named_cases() -> None:
    assert {name for name, case in CASES.items() if case["kind"] == "mcp"} == {
        name for name, _ in EXPECTED_MERGE
    }


@pytest.fixture(scope="module")
def groups(tmp_path_factory: pytest.TempPathFactory) -> Iterator[pilot_replay.ReplayGroups]:
    replay = pilot_replay.ReplayGroups(FAMILIES, scratch=tmp_path_factory.mktemp("replay"))
    try:
        yield replay
    finally:
        replay.close()


def test_replay_has_cases() -> None:
    assert CASES, f"the {FAMILY} family has no recorded case to replay"


@pytest.mark.parametrize(("name", "ledger_key", "status", "delta"), EXPECTED_HTTP)
def test_http_case_is_recorded(name: str, ledger_key: str, status: int, delta: bool) -> None:
    assert name in CASES, f"{name} is not a recorded {FAMILY} case"
    case = CASES[name]
    assert case.get("kind") == "http", f"{name} is not an http case"
    assert case.get("ledger_key") == ledger_key, f"{name} records {case.get('ledger_key')!r}"
    assert pilot_family.http_status(case) == status, f"{name} records no {status} response"


def test_recorded_http_cases_are_exactly_the_named_cases() -> None:
    # test_src_recording.py holds the admission and confined-caller inventories exactly.
    recorded = sorted(
        name
        for name, case in CASES.items()
        if case.get("kind") == "http" and not name.startswith(INVENTORY_PREFIXES)
    )
    assert recorded == sorted(EXPECTED_HTTP_NAMES), "the recorded HTTP cases differ from the list"


@pytest.mark.parametrize("name", GIT_DELTA_NAMES)
def test_git_case_records_the_checkout_git_delta(name: str) -> None:
    assert name in CASES, f"{name} is not a recorded {FAMILY} case"
    deltas = [
        effect
        for effect in CASES[name].get("side_effects", [])
        if effect.get("channel") == "git_delta"
    ]
    assert len(deltas) == 1, f"{name} records no single git_delta effect"
    assert "checkout" in deltas[0]["match"]["repos"], f"{name}'s git_delta omits the checkout"


def test_pin_lists_every_case_in_manifest_order() -> None:
    pinned = pilot_family.pin(FAMILY, "CATALOG_SRC")
    assert pinned is not None, f"the {FAMILY} pin module is not written"
    assert list(pinned) == pilot_family.case_file_names(list(CASES.values())), (
        f"the {FAMILY} pin differs from the manifest's case order"
    )
    assert pilot_family.pin(None, "CATALOG_SRC") == pinned, f"the {FAMILY} pin is not exported"


@pytest.mark.parametrize("name", list(CASES) or [NO_CASE])
def test_replay_case(name: str, groups: pilot_replay.ReplayGroups) -> None:
    assert name in CASES, f"the {FAMILY} family has no recorded case to replay"
    case = CASES[name]
    heads = [tag for tag in case.get("tags", []) if str(tag).startswith("head:")]
    assert len(heads) == 1, f"{name} carries no single recording head to replay against"
    pilot_replay.replay_case(
        case,
        daemon=groups.daemon_for(case),
        after_pass_observation=POLICY["after_pass_observation"],
        response_secret_fields=POLICY["RESPONSE_SECRET_FIELDS"],
    )
