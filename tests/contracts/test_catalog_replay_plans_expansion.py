"""The catalog_plans corpus: expansion run daemon cases (start, resume, cancel, reads, reset, QA).

These are outcome cases on gobby-tasks-ops: each records the tool answer, the run and
task rows it changes and its error codes, never the prompt text a model would receive. Cases
that need the fake model, a session lineage or the completion registry effects are in-process
cases (test_catalog_inproc_plans.py). Each test first requires the cases, pins or policy rows it
reads, so none passes on an absent corpus.
"""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

import pytest

from tests.contracts import pilot_family, pilot_policy

FAMILY = "catalog_plans"
PREFIX = f"{FAMILY}_mcp_"
PIN_MODULE = FAMILY
PIN_NAME = "CATALOG_PLANS"
OPS_SERVER = "gobby-tasks-ops"
RUN_TABLE = "expansion_runs"
# pilot_scan's proof-shape rule refuses a case id of exactly this length.
PROOF_ID_LENGTH = 43

EXPANSION_TOOLS = (
    "start_expansion_run",
    "resume_expansion_run",
    "cancel_expansion_run",
    "get_expansion_run",
    "get_latest_expansion_run",
    "reset_expansion_output",
    "validate_expansion_run",
    "save_expansion_qa_result",
    "run_expansion_qa_coverage",
    "check_expansion_qa_result",
)
OUTCOMES: dict[str, tuple[str, ...]] = {
    "start_expansion_run": (
        "task_not_found",
        "no_session_context",
        "unresolved_checkout",
        "exact_registered_plan_path",
        "two_plans_on_one_ancestor",
        "organizational_child_rebinds_root",
        "explicit_plan_file_selects_ancestor",
        # The daemon answers a start before its background compile runs, and the recorder
        # snapshots at that answer, so these record the accepted start of a valid, a
        # compile-only and an invalid contract plan. The compile outcome and the stub
        # manifest the compile writes are in-process cases (a cannot_record row says so).
        "contract_plan_start_accepted",
        "contract_plan_compile_only_start_accepted",
        "invalid_contract_plan_start_accepted",
        "conflicting_plan_file",
        "conflicting_plan_reset_output",
        "reuses_active_run",
        "force_new_second_run",
        "stale_run_failed_first",
        "untrusted_text_in_task",
        # Python's expansion path has no symlink refusal and no pending-recovery reader,
        # so these record Python accepting the start over a symlinked plan file and over
        # a pending recovery marker.
        "symlinked_plan_file_accepted",
        "pending_recovery_marker_start_accepted",
    ),
    "resume_expansion_run": (
        "not_found",
        "completed_run",
        "failed_run",
        "cancelled_run",
        "compiled_auto_apply_on",
        "compiled_auto_apply_off",
    ),
    # A daemon case cannot name a run the daemon still executes in the background; that
    # cancel is a cannot_record row in the family policy and an in-process case.
    "cancel_expansion_run": (
        "not_found",
        "not_active",
        "active_unscheduled_run",
    ),
    "get_expansion_run": (
        "completed",
        "failed",
        "cancelled",
        "compiled_auto_apply_on",
        "compiled_auto_apply_off",
        "not_found",
    ),
    "get_latest_expansion_run": ("none", "several"),
    "reset_expansion_output": ("applied_run", "task_not_found"),
    "validate_expansion_run": ("applied", "not_found"),
    "save_expansion_qa_result": ("ok", "refused"),
    "run_expansion_qa_coverage": ("ok", "plan_hash_drift"),
    "check_expansion_qa_result": ("ok", "missing"),
}
NAMED_CASES = tuple(
    f"{PREFIX}{tool}_{outcome}" for tool in EXPANSION_TOOLS for outcome in OUTCOMES[tool]
)
# The cases whose answer follows a synchronous write to the run table: a new run row, or a
# status change made before the tool answers.
RUN_ROW_CASES = tuple(
    f"{PREFIX}{case}"
    for case in (
        "start_expansion_run_contract_plan_start_accepted",
        "start_expansion_run_contract_plan_compile_only_start_accepted",
        "start_expansion_run_force_new_second_run",
        "start_expansion_run_stale_run_failed_first",
        "cancel_expansion_run_active_unscheduled_run",
    )
)
STALE_RUN_CASE = f"{PREFIX}start_expansion_run_stale_run_failed_first"
# The cases named for an accepted start: each answers a new running run.
START_ACCEPTED_CASES = tuple(
    name for name in NAMED_CASES if name.endswith(("_start_accepted", "_file_accepted"))
)


@pytest.mark.parametrize("name", START_ACCEPTED_CASES)
def test_start_accepted_case_answers_a_running_run(name: str) -> None:
    case = _recorded().get(name)
    assert case is not None, f"{name} is not a recorded {FAMILY} case"
    response = case.get("response", {})
    result = response.get("result", {})
    assert response.get("success") is True, f"{name} does not answer success"
    assert result.get("status") == "running", f"{name} answers {result.get('status')!r}"
    assert not result.get("reused"), f"{name} reuses a run instead of starting one"


def _recorded() -> dict[str, dict[str, Any]]:
    return {str(case["name"]): case for case in pilot_family.family_cases(FAMILY)}


def _expansion_cases() -> dict[str, dict[str, Any]]:
    recorded = _recorded()
    cases = {name: recorded[name] for name in NAMED_CASES if name in recorded}
    assert cases, f"the {FAMILY} corpus has no recorded expansion run case"
    return cases


def _family_tools() -> dict[tuple[str, str], Mapping[str, Any]]:
    families = pilot_policy.load_family_policies()
    assert FAMILY in families, f"tests/contracts/family_policy/{FAMILY}.json does not exist"
    return {
        (str(entry["server"]), str(entry["tool"])): entry
        for entries in families[FAMILY].get("tools", {}).values()
        for entry in entries
    }


@pytest.mark.parametrize("name", NAMED_CASES)
def test_expansion_case_recorded(name: str) -> None:
    assert name in _recorded(), f"{name} is not a recorded {FAMILY} case"


@pytest.mark.parametrize("name", NAMED_CASES)
def test_expansion_case_calls_its_tool(name: str) -> None:
    case = _recorded().get(name)
    assert case is not None, f"{name} is not a recorded {FAMILY} case"
    invocation = case.get("invocation", {})
    tool = name.removeprefix(PREFIX)
    assert invocation.get("server") == OPS_SERVER, f"{name} does not call {OPS_SERVER}"
    assert tool.startswith(f"{invocation.get('tool')}_"), (
        f"{name} calls {invocation.get('tool')}, not the tool its id names"
    )


@pytest.mark.parametrize("name", RUN_ROW_CASES)
def test_run_writing_case_records_its_run_row(name: str) -> None:
    case = _recorded().get(name)
    assert case is not None, f"{name} is not a recorded {FAMILY} case"
    tables = [delta for delta in case.get("db_delta", []) if delta.get("table") == RUN_TABLE]
    assert len(tables) == 1, f"{name} records no single {RUN_TABLE} delta"
    recorded = tables[0].get("recorded", {})
    changed = [rows for key, rows in recorded.items() if rows]
    assert changed, f"{name} records no {RUN_TABLE} row change"


def test_stale_run_case_fails_the_stale_row_and_reuses_the_fresh_one() -> None:
    """The stale-run start fails the stale row and answers with the fresh running row.

    Every run id in this case is a seed constant, so the case records them raw: a
    uuid_ordinal counter is per unit, and ordinals would erase the link between the
    answer's run id and the failed row's key that this test reads.
    """
    name = STALE_RUN_CASE
    case = _recorded().get(name)
    assert case is not None, f"{name} is not a recorded {FAMILY} case"
    result = case.get("response", {}).get("result", {})
    tables = [delta for delta in case.get("db_delta", []) if delta.get("table") == RUN_TABLE]
    assert len(tables) == 1, f"{name} records no single {RUN_TABLE} delta"
    recorded = tables[0].get("recorded", {})
    assert not recorded.get("added") and not recorded.get("removed"), (
        f"{name} adds or removes a run row instead of reusing the fresh one"
    )
    flips = {
        (str(change["key"]["id"]), change["column"]): (change["before"], change["after"])
        for change in recorded.get("changed", [])
    }
    failed = {key for key, column in flips if column == "status"}
    assert len(failed) == 1, f"{name} changes the status of {sorted(failed)}, not one row"
    stale = failed.pop()
    assert flips[(stale, "status")] == ("running", "failed"), f"{name}: {flips}"
    assert flips.get((stale, "error"), (None, None))[1], f"{name} records no stale error"
    assert result.get("reused") is True and result.get("status") == "running", (
        f"{name} does not answer with a reused running run"
    )
    assert result.get("run_id") not in (None, stale), (
        f"{name} answers with the stale run, not the fresh one"
    )


def test_policy_lists_every_expansion_tool() -> None:
    known = set(_family_tools())
    absent = sorted({(OPS_SERVER, tool) for tool in EXPANSION_TOOLS} - known)
    assert not absent, f"the {FAMILY} policy tools blocks lack {absent}"


def test_expansion_cases_are_pinned() -> None:
    cases = _expansion_cases()
    pinned = pilot_family.pin(PIN_MODULE, PIN_NAME) or ()
    files = pilot_family.case_file_names(list(cases.values()))
    absent = [name for name in files if name not in pinned]
    assert not absent, f"{PIN_NAME} lacks {absent}"


def test_expansion_cases_name_no_bundled_definition() -> None:
    cases = _expansion_cases()
    findings = pilot_family.bundled_name_findings(list(cases.values()), [FAMILY])
    assert not findings, f"{FAMILY} cases name bundled definitions: {findings}"


def test_expansion_case_ids_clear_the_proof_length() -> None:
    cases = _expansion_cases()
    wrong = [name for name in cases if len(name) == PROOF_ID_LENGTH]
    assert not wrong, f"case ids of {PROOF_ID_LENGTH} characters: {wrong}"
