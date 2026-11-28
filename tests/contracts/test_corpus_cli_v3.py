"""Coverage pins for the session and workspace CLI family."""

import re
from collections import defaultdict
from typing import Any

import pytest

from tests.contracts import pilot_family, pilot_scan

pytestmark = pytest.mark.unit

FAMILY = "cli_v3"
SELECTOR = re.compile(
    r"^CLI gobby (agents|build-sweep|clones|merge|nodes|panes|sessions|workspaces|worktrees)( |$)"
)
ROW_COUNT = 68
KEY_PREFIX = "CLI gobby "
DEFERRED_ROWS = {"CLI gobby sessions approve-dirty-paths"}


def _recorded_by_row() -> dict[str, list[dict[str, Any]]]:
    by_row: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for case in pilot_family.family_cases(FAMILY):
        by_row[case["ledger_key"]].append(case)
    return by_row


def test_v3_cases_cover_every_owned_cli_row() -> None:
    owned = {key for key in pilot_family.ledger_keys() if SELECTOR.match(key)}
    assert len(owned) == ROW_COUNT, f"V3 owns {len(owned)} CLI rows, expected {ROW_COUNT}"
    expected = owned - DEFERRED_ROWS
    recorded = set(_recorded_by_row())
    assert recorded == expected, (
        f"V3 recording coverage differs from the ledger: "
        f"missing {sorted(expected - recorded)}, extra {sorted(recorded - expected)}"
    )


def test_v3_groups_record_help_and_unknown_subcommands() -> None:
    rows = [key for key in pilot_family.ledger_keys() if SELECTOR.match(key)]
    by_row = _recorded_by_row()
    missing = []
    for key in rows:
        if not any(other.startswith(key + " ") for other in rows):
            continue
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


def test_v3_goldens_are_pinned_in_manifest_order() -> None:
    cases = pilot_family.family_cases(FAMILY)
    assert pilot_family.pin(FAMILY, "CLI_V3") == tuple(pilot_family.case_file_names(cases)), (
        "CLI_V3 differs from the manifest order"
    )


def test_v3_files_pass_the_bundled_name_and_shape_checks() -> None:
    cases = pilot_family.family_cases(FAMILY)
    assert pilot_family.startup(FAMILY).get("synthetic_only") is True, (
        "V3 requires synthetic-only startup"
    )
    assert not (findings := pilot_family.bundled_name_findings(cases, (FAMILY,))), findings
    assert not (findings := pilot_scan.scan_dirs(pilot_family.family_files(cases, (FAMILY,)))), (
        findings
    )
