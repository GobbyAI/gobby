"""CLI pins for agents, clones, merge, nodes, panes, sessions, workspaces, worktrees,
and build-sweep.
"""

import json
import os
import re
from collections import defaultdict
from pathlib import Path
from typing import Any
from uuid import uuid4

import pytest

from tests.contracts import cli_send_policy, pilot_family, pilot_scan
from tests.contracts.cli_golden_drift import stale_goldens
from tests.contracts.cli_send_policy import CliSendRefusedError
from tests.fixtures.hub_guard import harness_database_name

pytestmark = pytest.mark.unit

FAMILY = "cli_v3"
SELECTOR = re.compile(
    r"^CLI gobby (agents|build-sweep|clones|merge|nodes|panes|sessions|workspaces|worktrees)( |$)"
)
ROW_COUNT = 68
KEY_PREFIX = "CLI gobby "
HUB = "postgresql://gobby_test:gobby_test@127.0.0.1:60892"
REFUSAL_ONLY = {
    "agents kill",
    "agents spawn",
    "agents stop",
    "clones create",
    "clones delete",
    "clones merge",
    "clones spawn",
    "clones sync",
    "panes close",
    "panes move",
    "panes read",
    "panes rename",
    "panes send",
    "panes split",
    "panes swap",
    "panes wait",
    "sessions terminate-terminal",
}
DEFERRED_ROWS = {f"{KEY_PREFIX}{row} success path" for row in REFUSAL_ONLY}
# The operator's dirty-path approval, sent with the sealed home's bootstrap key: the isolated
# daemon's own operator key, minted for the run. It approves one file of the case's git cwd for a
# seeded session.
APPROVE_DIRTY_PATHS_CASE = "cli_v3_sessions_approve_dirty_paths"
APPROVED_SESSION = "a3110000-0000-4000-8000-000000000001"
APPROVED_PATH = "README.md"
# The successes that need the sandboxed CLI to run as its isolated daemon's machine, each with
# the effects its golden must record.
MACHINE_SCOPED_SUCCESSES = {
    "cli_v3_build_sweep_apply_aged": {"cli_files_write"},
    "cli_v3_sessions_restore_archived": {"cli_files_write"},
    "cli_v3_worktrees_claim_own_machine": {"worktrees"},
    "cli_v3_worktrees_delete_own_machine": {"worktrees"},
    "cli_v3_worktrees_release_own_machine": {"worktrees"},
    "cli_v3_worktrees_sync_own_machine": {"worktrees"},
}
# The same worktree verbs against a worktree a foreign machine owns: the CLI's ownership refusal.
FOREIGN_OWNER_REFUSALS = (
    "cli_v3_worktrees_claim_seeded",
    "cli_v3_worktrees_delete_orphan",
    "cli_v3_worktrees_release_seeded",
    "cli_v3_worktrees_sync_seeded",
)
# The family shares one daemon, so every case that reads or writes its state applies this seed
# before its other SQL seeds. These cases seed nothing else, yet read rows other cases write.
RESET_SEED = "cli_v3_reset.sql"
SEEDLESS_STATE_READERS = {
    "cli_v3_merge_abort_no_active",
    "cli_v3_merge_apply_no_active",
    "cli_v3_merge_resolve_no_active",
    "cli_v3_workspaces_create_empty",
    "cli_v3_worktrees_stale_json",
}
LEGACY_CLONE_TAG = "known_bad_candidate:cli-clones-legacy-mcp-route"
LEGACY_CLONE_ROWS = {"clones create", "clones delete", "clones merge", "clones sync"}
WRITE_EFFECTS = {
    "agents cleanup": {"agent_runs"},
    "agents kill": {"agent_runs"},
    "agents spawn": {"agent_runs"},
    "agents stop": {"agent_runs"},
    "build-sweep": {"cli_files_write"},
    "clones create": {"clones"},
    "clones delete": {"clones"},
    "clones merge": {"clones"},
    "clones spawn": {"agent_runs"},
    "clones sync": {"clones"},
    "merge abort": {"merge_resolutions", "merge_conflicts"},
    "merge apply": {"merge_resolutions"},
    "merge start": {"merge_resolutions"},
    "panes close": {"workspace_panes"},
    "panes move": {"workspace_panes", "workspace_tabs"},
    "panes rename": {"workspace_panes", "workspace_tabs"},
    "panes send": {"workspace_panes"},
    "panes split": {"workspace_panes", "workspace_tabs"},
    "panes swap": {"workspace_panes", "workspace_tabs"},
    "sessions approve-dirty-paths": {"session_variables"},
    "sessions backfill-context-windows": {"sessions"},
    "sessions delete": {"sessions"},
    "sessions renumber": {"sessions"},
    "sessions restore": {"cli_files_write"},
    "sessions summarize": {"sessions"},
    "sessions terminate-terminal": {"terminals"},
    "workspaces create": {"workspaces"},
    "workspaces delete": {"workspaces"},
    "workspaces rebalance-tab": {"workspace_tabs"},
    "worktrees claim": {"worktrees"},
    "worktrees cleanup": {"worktrees"},
    "worktrees create": {"worktrees"},
    "worktrees delete": {"worktrees"},
    "worktrees release": {"worktrees"},
    "worktrees sync": {"worktrees"},
}


def _recorded_by_row() -> dict[str, list[dict[str, Any]]]:
    by_row: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for case in pilot_family.family_cases(FAMILY):
        by_row[case["ledger_key"]].append(case)
    return by_row


def _owned_rows() -> set[str]:
    return {key for key in pilot_family.ledger_keys() if SELECTOR.match(key)}


def _group_rows(rows: set[str]) -> set[str]:
    return {key for key in rows if any(other.startswith(key + " ") for other in rows)}


def _cannot_record() -> set[str]:
    path = pilot_family.CONTRACTS_DIR / "family_policy" / f"{FAMILY}.json"
    policy = json.loads(path.read_text(encoding="utf-8"))
    return {entry["item"] for entry in policy["cannot_record"]}


def _is_deferred(key: str, cannot_record: set[str]) -> bool:
    return key in cannot_record or f"{key} success path" in cannot_record


def test_v3_cases_cover_every_owned_cli_row() -> None:
    owned = _owned_rows()
    assert len(owned) == ROW_COUNT, f"V3 owns {len(owned)} CLI rows, expected {ROW_COUNT}"
    expected = owned - DEFERRED_ROWS
    recorded = set(_recorded_by_row())
    assert recorded == expected, (
        f"V3 recording coverage differs from the ledger: "
        f"missing {sorted(expected - recorded)}, extra {sorted(recorded - expected)}"
    )


def test_v3_groups_record_help_and_unknown_subcommands() -> None:
    by_row = _recorded_by_row()
    missing = []
    for key in sorted(_group_rows(_owned_rows())):
        words = key.removeprefix(KEY_PREFIX).split()
        cases = by_row.get(key, [])
        if not any(
            case["invocation"]["argv"] == [*words, "--help"] and case["response"]["exit"] == 0
            for case in cases
        ):
            missing.append(f"{key} help")
        if not any(
            case["response"]["exit"] == 2 and "No such command" in case["response"]["stderr"]
            for case in cases
        ):
            missing.append(f"{key} unknown subcommand")
    assert not missing, f"V3 group answers missing: {missing}"


def test_v3_leaves_record_an_exit_zero_verb_run() -> None:
    rows = _owned_rows()
    cannot_record = _cannot_record()
    by_row = _recorded_by_row()
    missing = []
    for key in sorted(rows - _group_rows(rows)):
        if _is_deferred(key, cannot_record):
            continue
        if not any(
            case["response"]["exit"] == 0 and "--help" not in case["invocation"]["argv"]
            for case in by_row.get(key, [])
        ):
            missing.append(key)
    assert not missing, f"V3 leaves missing successful verb runs: {missing}"


def _records_required_effects(case: dict[str, Any], required: set[str]) -> bool:
    recorded_tables = {
        entry["table"]
        for entry in case.get("db_delta", [])
        if pilot_family.has_recorded_delta({"db_delta": [entry]})
    }
    recorded_channels = {
        entry["channel"] for entry in case.get("side_effects", []) if entry.get("recorded")
    }
    return required <= recorded_tables | recorded_channels


def test_v3_write_rows_record_their_effects() -> None:
    by_row = _recorded_by_row()
    cannot_record = _cannot_record()
    missing = []
    for row, required in WRITE_EFFECTS.items():
        key = f"{KEY_PREFIX}{row}"
        if _is_deferred(key, cannot_record):
            continue
        if not any(_records_required_effects(case, required) for case in by_row.get(key, [])):
            missing.append(f"{row}: {sorted(required)}")
    assert not missing, f"V3 write rows missing recorded effects: {missing}"


def test_v3_cases_pass_the_cli_send_policy(tmp_path: Path) -> None:
    cases = pilot_family.family_cases(FAMILY)
    assert cases, "V3 has no cases to check against the CLI send policy"
    root = tmp_path.resolve() / FAMILY
    home, cwd = root / "home", root / "cwd"
    for directory in (home / "files", cwd):
        directory.mkdir(parents=True)
    database_url = f"{HUB}/{harness_database_name(os.getpid(), uuid4().hex[:12])}"
    refused = []
    for case in cases:
        try:
            cli_send_policy.check_cli_send(case, home=home, cwd=cwd, database_url=database_url)
        except CliSendRefusedError as error:
            refused.append(f"{case['name']}: {error}")
    assert not refused, f"V3 CLI send policy refusals: {refused}"


def test_v3_session_restore_records_its_two_refusals() -> None:
    cases = _recorded_by_row().get("CLI gobby sessions restore", [])
    exits = {
        case["name"].removeprefix("cli_v3_sessions_restore_"): case["response"]["exit"]
        for case in cases
    }
    refusals = {"missing_archive", "unknown_session"}
    missing = refusals - exits.keys()
    assert not missing, f"V3 transcript restore refusals missing: {sorted(missing)}"
    assert all(exits[name] != 0 for name in refusals), (
        "V3 transcript restore refusal cases must exit nonzero"
    )


def test_v3_legacy_clone_routes_record_nonzero_refusals() -> None:
    cases = [
        case
        for case in pilot_family.family_cases(FAMILY)
        if LEGACY_CLONE_TAG in case.get("tags", [])
    ]
    expected = {f"{KEY_PREFIX}{row}" for row in LEGACY_CLONE_ROWS}
    assert {case["ledger_key"] for case in cases} == expected, (
        "V3 must tag the legacy route refusal for each affected clone verb"
    )
    assert all(case["response"]["exit"] != 0 for case in cases), (
        "V3 legacy clone route refusals must exit nonzero"
    )


def test_v3_goldens_are_pinned_in_manifest_order() -> None:
    cases = pilot_family.family_cases(FAMILY)
    assert cases, "V3 has no recorded cases to pin"
    assert pilot_family.pin(FAMILY, "CLI_V3") == tuple(pilot_family.case_file_names(cases)), (
        "CLI_V3 differs from the manifest order"
    )


def test_v3_files_pass_the_bundled_name_and_shape_checks() -> None:
    cases = pilot_family.family_cases(FAMILY)
    assert pilot_family.startup(FAMILY).get("synthetic_only") is True, (
        "V3 requires synthetic-only startup"
    )
    assert _cannot_record() == DEFERRED_ROWS, (
        "V3 family policy differs from the recorded deferral list"
    )
    assert not (findings := pilot_family.bundled_name_findings(cases, (FAMILY,))), findings
    assert not (findings := pilot_scan.scan_dirs(pilot_family.family_files(cases, (FAMILY,)))), (
        findings
    )


def test_v3_machine_scoped_successes_record_their_effects() -> None:
    cases = {case["name"]: case for case in pilot_family.family_cases(FAMILY)}
    missing = sorted(MACHINE_SCOPED_SUCCESSES.keys() - cases.keys())
    assert not missing, f"V3 machine-scoped success goldens missing: {missing}"
    failed = [
        name
        for name, required in sorted(MACHINE_SCOPED_SUCCESSES.items())
        if cases[name]["response"]["exit"] != 0
        or not _records_required_effects(cases[name], required)
        or any(tag.startswith("known_bad_candidate:") for tag in cases[name].get("tags", []))
    ]
    assert not failed, f"V3 machine-scoped successes without an exit-0 recorded effect: {failed}"


def test_v3_foreign_owned_worktrees_record_the_ownership_refusal() -> None:
    cases = {case["name"]: case for case in pilot_family.family_cases(FAMILY)}
    stale = set(stale_goldens(FAMILY))
    unrefused = [
        name
        for name in FOREIGN_OWNER_REFUSALS
        if any(entry.startswith(f"{name}: ") for entry in stale)
        or cases[name]["response"]["exit"] == 0
        or "machine_ownership_mismatch" not in cases[name]["response"]["stderr"]
    ]
    assert not unrefused, (
        f"V3 foreign-owned worktree goldens without a current refusal: {unrefused}"
    )


def test_v3_state_reading_templates_start_from_the_family_reset() -> None:
    """Each case that reads or writes family state starts from the reset, whatever ran before."""
    unreset = []
    for path in sorted((pilot_family.V3_DIR / "templates").glob(f"{FAMILY}_*.json")):
        template = json.loads(path.read_text(encoding="utf-8"))
        sql = [str(step["sql"]) for step in template.get("seed", []) if "sql" in step]
        reads_state = bool(sql) or template["name"] in SEEDLESS_STATE_READERS
        if reads_state and (sql[:1] != [RESET_SEED] or sql.count(RESET_SEED) != 1):
            unreset.append(template["name"])
    assert not unreset, f"V3 templates that do not start from {RESET_SEED}: {unreset}"


def test_v3_goldens_match_their_templates() -> None:
    assert not (stale := stale_goldens(FAMILY)), f"V3 goldens need a re-record: {stale}"


def test_v3_approve_dirty_paths_records_the_operator_approval() -> None:
    """The approval exits 0, names the approved file and adds the session's variables row."""
    case = {item["name"]: item for item in pilot_family.family_cases(FAMILY)}.get(
        APPROVE_DIRTY_PATHS_CASE
    )
    assert case is not None, f"V3 has no recorded {APPROVE_DIRTY_PATHS_CASE} golden"
    response = case["response"]
    assert response["exit"] == 0, f"{APPROVE_DIRTY_PATHS_CASE} exits {response['exit']}"
    assert not any(tag.startswith("known_bad_candidate:") for tag in case.get("tags", []))
    lines = response["stdout"].splitlines()
    assert lines[:1] and lines[0].startswith("Approved for session "), response["stdout"]
    assert lines[0].endswith(" in @root:cwd@:"), response["stdout"]
    assert any(line.startswith(f"  {APPROVED_PATH} (") for line in lines[1:]), response["stdout"]
    added = [row for _table, row in pilot_family.recorded_rows(case, "added")]
    assert added == [{"session_id": APPROVED_SESSION}], (
        f"{APPROVE_DIRTY_PATHS_CASE} adds {added}, not the approved session's variables row"
    )
