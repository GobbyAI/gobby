"""The cli_v2 corpus: a recorded golden for every V2 CLI ledger row (tasks, plan and plans).

The V2 verb chunk owns the 55 ledger rows its selector matches. Each row has at least one cli
case in the cli_v2 family, keyed by the row's exact ledger key. A group row records its help and
the usage refusal of an unknown subcommand; a leaf row records a run of the verb itself and an
exit-0 answer, which is its help when the verb cannot succeed in the sandbox. The family runs on
a daemon that starts with synthetic definitions only, its cases pass the CLI send policy and the
bundled-name scan, and its pin module lists its case files in manifest order.

Every test reads the committed corpus and first requires the family or its cases to exist, so
none passes on an absent corpus.
"""

from __future__ import annotations

import os
import re
from collections.abc import Mapping, Sequence
from pathlib import Path
from typing import Any
from uuid import uuid4

import pytest

from tests.contracts import cli_send_policy, pilot_family, pilot_scan
from tests.contracts.cli_golden_drift import stale_goldens
from tests.contracts.cli_send_policy import CliSendRefusedError
from tests.fixtures.hub_guard import harness_database_name

pytestmark = pytest.mark.unit

FAMILY = "cli_v2"
PREFIX = "cli_v2_"
PIN = ("cli_v2", "CLI_V2")
SELECTOR = re.compile(r"^CLI gobby (tasks|plan|plans)( |$)")
KEY_PREFIX = "CLI gobby "
HELP_FLAG = "--help"
USAGE_EXIT = 2
# The rows whose success path the family policy file lists as unrecordable: none, every leaf
# records its success.
UNRECORDABLE: frozenset[str] = frozenset()
HUB = "postgresql://gobby_test:gobby_test@127.0.0.1:60892"
ROWS: tuple[str, ...] = (
    "CLI gobby plan",
    "CLI gobby plan coverage",
    "CLI gobby plans",
    "CLI gobby plans archive",
    "CLI gobby plans list",
    "CLI gobby plans register",
    "CLI gobby plans review-evidence",
    "CLI gobby plans review-runs",
    "CLI gobby plans show",
    "CLI gobby plans validate",
    "CLI gobby tasks",
    "CLI gobby tasks backup",
    "CLI gobby tasks blocked",
    "CLI gobby tasks clean",
    "CLI gobby tasks close",
    "CLI gobby tasks commit",
    "CLI gobby tasks commit auto",
    "CLI gobby tasks commit link",
    "CLI gobby tasks commit list",
    "CLI gobby tasks commit unlink",
    "CLI gobby tasks compact",
    "CLI gobby tasks compact analyze",
    "CLI gobby tasks compact apply",
    "CLI gobby tasks compact stats",
    "CLI gobby tasks create",
    "CLI gobby tasks de-escalate",
    "CLI gobby tasks delete",
    "CLI gobby tasks dep",
    "CLI gobby tasks dep add",
    "CLI gobby tasks dep cycles",
    "CLI gobby tasks dep remove",
    "CLI gobby tasks dep tree",
    "CLI gobby tasks diff",
    "CLI gobby tasks doctor",
    "CLI gobby tasks expand",
    "CLI gobby tasks expand apply",
    "CLI gobby tasks expand compile",
    "CLI gobby tasks expand reset",
    "CLI gobby tasks expand resume",
    "CLI gobby tasks expand status",
    "CLI gobby tasks expand validate-plan",
    "CLI gobby tasks label",
    "CLI gobby tasks label add",
    "CLI gobby tasks label remove",
    "CLI gobby tasks list",
    "CLI gobby tasks ready",
    "CLI gobby tasks reindex",
    "CLI gobby tasks reopen",
    "CLI gobby tasks restore",
    "CLI gobby tasks search",
    "CLI gobby tasks show",
    "CLI gobby tasks stats",
    "CLI gobby tasks suggest",
    "CLI gobby tasks update",
    "CLI gobby tasks validation-history",
)


def _words(key: str) -> list[str]:
    """The command words of a cli ledger key, after ``CLI gobby``."""
    return key.removeprefix(KEY_PREFIX).split(" ")


def _children(key: str) -> set[str]:
    """The next command word of every V2 row directly under ``key``."""
    depth = len(_words(key))
    return {
        _words(row)[depth]
        for row in ROWS
        if len(_words(row)) == depth + 1 and _words(row)[:depth] == _words(key)
    }


GROUPS: tuple[str, ...] = tuple(key for key in ROWS if _children(key))
LEAVES: tuple[str, ...] = tuple(key for key in ROWS if not _children(key))


def _cases() -> list[dict[str, Any]]:
    cases = pilot_family.family_cases(FAMILY)
    assert cases, f"the {FAMILY} corpus has no recorded case"
    return cases


def _argv(case: Mapping[str, Any]) -> list[str]:
    invocation = case.get("invocation")
    argv = invocation.get("argv") if isinstance(invocation, Mapping) else None
    return [str(item) for item in argv] if isinstance(argv, list) else []


def _exit(case: Mapping[str, Any]) -> int | None:
    response = case.get("response")
    code = response.get("exit") if isinstance(response, Mapping) else None
    return code if isinstance(code, int) else None


def _row_cases(cases: Sequence[Mapping[str, Any]], key: str) -> list[Mapping[str, Any]]:
    return [case for case in cases if case.get("ledger_key") == key]


def _unknown_subcommand(case: Mapping[str, Any], key: str) -> bool:
    """Whether ``case`` runs one word under the group ``key`` that names no subcommand."""
    words, argv = _words(key), _argv(case)
    if len(argv) != len(words) + 1 or argv[: len(words)] != words:
        return False
    extra = argv[-1]
    return not extra.startswith("-") and extra not in _children(key)


def test_cli_v2_family_is_declared_with_a_synthetic_only_startup() -> None:
    manifest = pilot_family.manifest()
    declared = manifest.get("families", {}).get(FAMILY)
    assert declared == {"parity": "proxy", "origin": "python"}, (
        f"the manifest does not declare the {FAMILY} family as a python proxy family"
    )
    assert FAMILY in manifest.get("shared_families", []), f"{FAMILY} is not a shared family"
    assert pilot_family.startup(FAMILY).get("synthetic_only") is True, (
        f"the {FAMILY} startup does not start its daemon with synthetic definitions only"
    )
    cases = _cases()
    wrong = [
        str(case["name"])
        for case in cases
        if case.get("kind") != "cli" or not str(case["name"]).startswith(PREFIX)
    ]
    assert not wrong, f"{FAMILY} cases that are not cli cases under {PREFIX!r}: {wrong}"


def test_cli_v2_cases_file_only_the_rows_the_v2_selector_owns() -> None:
    cases = _cases()
    owned = [key for key in pilot_family.ledger_keys() if SELECTOR.search(key)]
    assert sorted(owned) == sorted(ROWS), (
        "the V2 rows named here differ from the ledger rows the V2 selector matches: "
        f"missing {sorted(set(owned) - set(ROWS))}, extra {sorted(set(ROWS) - set(owned))}"
    )
    foreign = sorted(
        f"{case['name']}: {case.get('ledger_key')}"
        for case in cases
        if case.get("ledger_key") not in ROWS
    )
    assert not foreign, f"{FAMILY} cases filed under a row V2 does not own: {foreign}"


@pytest.mark.parametrize("key", ROWS)
def test_every_v2_row_has_a_recorded_case(key: str) -> None:
    matching = _row_cases(pilot_family.family_cases(FAMILY), key)
    assert matching, f"the V2 row {key!r} has no recorded {FAMILY} case"


def test_every_v2_group_records_its_help_and_an_unknown_subcommand_refusal() -> None:
    cases = _cases()
    missing: list[str] = []
    for key in GROUPS:
        matching = _row_cases(cases, key)
        helped = any(
            _argv(case) == [*_words(key), HELP_FLAG] and _exit(case) == 0 for case in matching
        )
        refused = any(
            _unknown_subcommand(case, key) and _exit(case) == USAGE_EXIT for case in matching
        )
        if not helped:
            missing.append(f"{key}: no '{HELP_FLAG}' case with exit 0")
        if not refused:
            missing.append(f"{key}: no unknown-subcommand case with exit {USAGE_EXIT}")
    assert not missing, f"V2 group rows without their help or usage refusal: {missing}"


def test_every_v2_leaf_records_a_run_of_the_verb_and_an_exit_zero_answer() -> None:
    cases = _cases()
    missing: list[str] = []
    for key in LEAVES:
        matching = _row_cases(cases, key)
        if not any(HELP_FLAG not in _argv(case) for case in matching):
            missing.append(f"{key}: no case runs the verb without '{HELP_FLAG}'")
        if not any(_exit(case) == 0 for case in matching):
            missing.append(f"{key}: no case answers with exit 0")
    assert not missing, f"V2 leaf rows without a run of the verb or an exit-0 answer: {missing}"


def test_task_source_expansion_compile_records_the_provider_and_stored_result() -> None:
    cases = _row_cases(_cases(), "CLI gobby tasks expand compile")
    compiled = [
        case
        for case in cases
        if any(
            effect["channel"] == "provider_loopback" and effect["recorded"]
            for effect in case.get("side_effects", [])
        )
    ]
    assert len(compiled) == 1, "expected one CLI compile that reaches a scripted provider"
    (case,) = compiled
    assert "--plan-file" not in _argv(case)
    (delta,) = case["db_delta"]
    (run,) = delta["recorded"]["added"]
    assert (run["input_source"], run["status"]) == ("task", "compiled")


def test_cli_v2_cases_are_pinned_in_manifest_order() -> None:
    files = pilot_family.case_file_names(_cases())
    pinned = pilot_family.pin(*PIN)
    assert pinned is not None, f"the {FAMILY} pin module is absent"
    assert list(pinned) == files, f"the {FAMILY} pin differs from its case files in order"
    every = pilot_family.pin(None, "ALL")
    assert every is not None and set(files) <= set(every), f"{FAMILY} is not in the full pin"


def test_the_restore_case_reads_its_own_seeded_file_and_restores_only_the_absent_task() -> None:
    (case,) = [case for case in _cases() if case["name"] == "cli_v2_tasks_restore_backup"]
    seeded = {f"@root:cwd@/{step['file']['path']}" for step in case["seed"] if "file" in step}
    assert _argv(case)[-1] in seeded, "the restore case reads a file its own seed does not write"
    assert case["response"] == {"exit": 0, "stdout": "Restored 1 tasks\n", "stderr": ""}
    (delta,) = case["db_delta"]
    added = [row["seq_num"] for row in delta["recorded"]["added"]]
    assert (added, delta["recorded"]["removed"], delta["recorded"]["changed"]) == ([6], [], [])


def test_cli_v2_cases_pass_the_cli_send_policy(tmp_path: Path) -> None:
    cases = _cases()
    root = tmp_path.resolve() / "cli" / FAMILY
    home, cwd = root / "home", root / "cwd"
    for directory in (home / "files", cwd):
        directory.mkdir(parents=True)
    database_url = f"{HUB}/{harness_database_name(os.getpid(), uuid4().hex[:12])}"
    refused: list[str] = []
    for case in cases:
        try:
            cli_send_policy.check_cli_send(case, home=home, cwd=cwd, database_url=database_url)
        except CliSendRefusedError as error:
            refused.append(str(error))
    assert not refused, f"{FAMILY} cases the CLI send policy refuses: {refused}"


def test_cli_v2_files_name_no_bundled_definition_and_hold_no_refused_shape() -> None:
    cases = _cases()
    assert pilot_family.bundled_definition_names(), "no bundled definition name was found"
    findings = pilot_family.bundled_name_findings(cases, (FAMILY,))
    assert not findings, f"{FAMILY} files name bundled definitions: {findings}"
    hits = pilot_scan.scan_dirs(pilot_family.family_files(cases, (FAMILY,)))
    assert not hits, f"{FAMILY} files hold refused shapes: {hits}"


def test_v2_goldens_match_their_templates() -> None:
    assert pilot_family.family_cases(FAMILY), f"{FAMILY} has no recorded cases"
    assert not (stale := stale_goldens(FAMILY)), f"{FAMILY} goldens need a re-record: {stale}"
