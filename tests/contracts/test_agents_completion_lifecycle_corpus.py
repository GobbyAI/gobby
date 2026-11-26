"""Agents completion vector family: run lifecycle transitions and the stale-run sweeps.

The transition cases move one agent run through storage: start, complete, fail, timeout and
cancel, with the child session each terminal transition expires or idles, the managed terminal
it exits or keeps, the credential it revokes and the sandbox count it patches, and the
transitions storage refuses. The sweep cases time out stale running runs, fail stale pending
runs, deliver each run a sweep transitioned, expire the sessions of terminal runs, and replay
the startup subscriber recovery.

They share the hand-off module's rules: each required case id, kind and seam is a constant
here, every test asserts its case exists before reading it, a case must change outcome when
its seam is broken, and every launch entry point and process signal call is a recording
tripwire for every test in this module.
"""

from __future__ import annotations

import json
import re
import shutil
from collections.abc import Iterator
from pathlib import Path

import pytest

from tests.contracts import agents_completion_corpus
from tests.contracts.agents_completion_checks import (
    CORPUS_DIR,
    REAP,
    REVOKE,
    calls_named,
    error_type,
    expect_of,
    find_case,
    outcome,
    result_of,
    rows_of,
)
from tests.contracts.agents_completion_checks import committed as _committed
from tests.contracts.agents_launch_checks import (
    SIGNAL_CALLS,
    Required,
    Tripwires,
    broken,
    install_tripwires,
    seam_target,
)
from tests.contracts.agents_launcher import GUARDED_CALLS

pytestmark = pytest.mark.unit

_LIFECYCLE = "gobby.storage.agents._lifecycle"
_LIFECYCLE_MIXIN = "gobby.storage.agents._lifecycle:_AgentRunLifecycleMixin"
_CLEANUP = "gobby.storage.agents._cleanup"
_SWEEPS = "gobby.agents.agent_cleanup"
_DELIVERY = "gobby.agents.terminal_delivery"
_STARTUP = "gobby.runner_lifecycle_agents"

FAMILY_KINDS = (
    "terminal_delivery",
    "completion_wait",
    "wait_for_agent",
    "run_transition",
    "watchdog_sweep",
)
LIFECYCLE_KINDS = ("run_transition", "watchdog_sweep")

LIFECYCLE_CASES: dict[str, Required] = {
    "transition-start-moves-a-pending-run-to-running": Required(
        "run_transition", (_LIFECYCLE, "_positive_rowcount")
    ),
    "transition-start-leaves-a-running-run": Required(
        "run_transition", (_LIFECYCLE, "_positive_rowcount")
    ),
    "transition-complete-expires-the-child-session-and-exits-its-terminal": Required(
        "run_transition", (_LIFECYCLE_MIXIN, "_transition_sessions_for_terminal_run")
    ),
    "transition-complete-refuses-a-failed-run": Required(
        "run_transition", (_LIFECYCLE, "_positive_rowcount")
    ),
    "transition-fail-records-its-error-and-reason": Required(
        "run_transition", (_LIFECYCLE, "_execute_terminal_transition")
    ),
    "transition-timeout-records-its-default-error": Required(
        "run_transition", (_LIFECYCLE, "_execute_terminal_transition")
    ),
    "transition-cancel-for-daemon-stop-idles-the-session": Required(
        "run_transition", (_LIFECYCLE_MIXIN, "_transition_sessions_for_terminal_run")
    ),
    "transition-cancel-keeps-a-held-terminal-live": Required(
        "run_transition", ("gobby.terminals.in_doubt:InDoubtRegistry", "held_ids")
    ),
    "transition-inside-a-transaction-is-refused": Required(
        "run_transition", (_LIFECYCLE, "ambient_transaction")
    ),
    "transition-revokes-the-managed-credential": Required(
        "run_transition", (_LIFECYCLE, "_execute_terminal_transition")
    ),
    "transition-patches-the-sandbox-violation-count": Required(
        "run_transition", (_LIFECYCLE, "sandbox_record")
    ),
    "transition-prompt-delivery-failure-refused-after-the-child-binds": Required(
        "run_transition", (_LIFECYCLE, "_positive_rowcount")
    ),
    "sweep-times-out-a-run-past-its-own-timeout": Required(
        "watchdog_sweep", (_CLEANUP, "elapsed_seconds_greater_than_expr")
    ),
    "sweep-times-out-a-run-past-the-default-timeout": Required(
        "watchdog_sweep", (_CLEANUP, "older_than_now_expr")
    ),
    "sweep-skips-a-run-with-a-live-terminal": Required(
        "watchdog_sweep", (_CLEANUP, "older_than_now_expr")
    ),
    "sweep-skips-a-run-with-a-pending-terminal": Required(
        "watchdog_sweep", (_CLEANUP, "older_than_now_expr")
    ),
    "sweep-times-out-a-run-whose-terminal-exited": Required(
        "watchdog_sweep", (_CLEANUP, "older_than_now_expr")
    ),
    "sweep-skips-a-provisional-resume-successor": Required(
        "watchdog_sweep", (_CLEANUP, "json_text_expr")
    ),
    "sweep-fails-a-pending-run-that-never-started": Required(
        "watchdog_sweep", (_CLEANUP, "terminal_fence_key")
    ),
    "sweep-fails-a-terminal-initialized-pending-run": Required(
        "watchdog_sweep", (_CLEANUP, "terminal_fence_key")
    ),
    "sweep-delivers-each-transitioned-run": Required(
        "watchdog_sweep", (_DELIVERY, "deliver_existing_terminal_run_in_scope")
    ),
    "sweep-retains-subscribers-of-a-non-terminal-run": Required(
        "watchdog_sweep", (_DELIVERY, "deliver_existing_terminal_run_in_scope")
    ),
    "sweep-expires-sessions-of-terminal-runs": Required(
        "watchdog_sweep", (_LIFECYCLE, "daemon_resume_consumed_condition")
    ),
    "sweep-leaves-a-daemon-stop-parked-session": Required(
        "watchdog_sweep", (_LIFECYCLE, "daemon_resume_consumed_condition")
    ),
    "startup-redelivers-retained-terminal-rows": Required(
        "watchdog_sweep", (_STARTUP, "wake_result_is_delivered")
    ),
    "startup-leaves-a-foreign-machine-run-rows": Required(
        "watchdog_sweep", (_STARTUP, "require_machine_id")
    ),
    "startup-rehydrates-active-run-subscribers": Required(
        "watchdog_sweep", (_STARTUP, "is_reconciliation_pending")
    ),
}
"""The run lifecycle transition and sweep cases, by case id."""

UNREACHED_SEAMS: dict[str, tuple[str, str]] = {
    "transition-complete-refuses-a-failed-run": (_LIFECYCLE, "sandbox_record"),
    "transition-inside-a-transaction-is-refused": (_LIFECYCLE, "_positive_rowcount"),
    "transition-prompt-delivery-failure-refused-after-the-child-binds": (
        _LIFECYCLE,
        "sandbox_record",
    ),
    "sweep-retains-subscribers-of-a-non-terminal-run": (_SWEEPS, "reap_terminal_sandbox_run"),
    "startup-leaves-a-foreign-machine-run-rows": (_STARTUP, "wake_result_is_delivered"),
}
"""Cases whose branch returns early, and a seam past that return the case must never reach."""

TERMINAL_TRANSITIONS: dict[str, tuple[str, str]] = {
    "transition-complete-expires-the-child-session-and-exits-its-terminal": (
        "success",
        "expired",
    ),
    "transition-fail-records-its-error-and-reason": ("error", "expired"),
    "transition-timeout-records-its-default-error": ("timeout", "expired"),
    "transition-cancel-for-daemon-stop-idles-the-session": ("cancelled", "idle"),
}
"""Each terminal transition: the run status it writes and its child session's new status."""

REFUSED_TRANSITIONS: dict[str, str] = {
    "transition-start-leaves-a-running-run": "running",
    "transition-complete-refuses-a-failed-run": "error",
    "transition-prompt-delivery-failure-refused-after-the-child-binds": "running",
}
"""Each transition storage refuses and the run status it leaves in place."""

SWEPT_ERRORS: dict[str, str] = {
    "sweep-times-out-a-run-past-its-own-timeout": r"Exceeded timeout \(\d+s\)",
    "sweep-times-out-a-run-past-the-default-timeout": r"Exceeded default timeout \(30m\)",
    "sweep-times-out-a-run-whose-terminal-exited": r"Exceeded default timeout \(30m\)",
    "sweep-fails-a-pending-run-that-never-started": r"Pending run never started",
    "sweep-fails-a-terminal-initialized-pending-run": (
        r"Pending terminal-initialized run never started"
    ),
}
"""Each sweep that transitions one run and the pattern of the error it writes."""

SKIPPED_RUNS = (
    "sweep-skips-a-run-with-a-live-terminal",
    "sweep-skips-a-run-with-a-pending-terminal",
    "sweep-skips-a-provisional-resume-successor",
)
"""Stale-run sweeps that leave their one running run alone."""

FAIL_ERROR = "synthetic-failure"
FAIL_REASON = "provider_error"
TIMEOUT_ERROR = "Execution timed out"


@pytest.fixture(scope="module", autouse=True)
def hub_schema() -> Iterator[None]:
    """Migrate the cases' test-hub schema once, before any tripwire replaces a launch call."""
    with agents_completion_corpus.hub_schema():
        yield


@pytest.fixture(autouse=True)
def tripwires(monkeypatch: pytest.MonkeyPatch) -> Iterator[Tripwires]:
    """Replace every launch entry point and signal call, and fail any test that reached one."""
    wires = install_tripwires(monkeypatch, (*GUARDED_CALLS, *SIGNAL_CALLS))
    yield wires
    assert wires.reached == [], "no case starts or signals a process"


def _statuses(case_id: str, table: str, column: str = "status") -> list[object]:
    return [row.get(column) for row in rows_of(expect_of(case_id), table)]


def _child_session_statuses(case_id: str) -> list[object]:
    """The statuses of the sessions a recorded run owns, leaving out each run's parent session.

    Every seeded run references a parent session row, so the recorded ``sessions`` rows hold
    that parent too; a child session is the row whose ``agent_run_id`` names a recorded run.
    """
    expect = expect_of(case_id)
    run_ids = {row.get("id") for row in rows_of(expect, "agent_runs")}
    return [
        row.get("status")
        for row in rows_of(expect, "sessions")
        if row.get("agent_run_id") is not None and row.get("agent_run_id") in run_ids
    ]


def test_manifest_declares_every_family_kind_and_the_lifecycle_cases() -> None:
    manifest, _cases = _committed()

    kinds = set(manifest.get("case_kinds", []))
    assert sorted(set(FAMILY_KINDS) - kinds) == [], "every family kind is declared"
    missing = sorted(set(LIFECYCLE_CASES) - set(manifest.get("required", {}).get("case", [])))
    assert missing == [], "the manifest lists every required lifecycle and sweep case"


@pytest.mark.parametrize("case_id", sorted(LIFECYCLE_CASES))
def test_lifecycle_case_is_declared_with_its_kind_and_replays_to_its_recording(
    case_id: str,
) -> None:
    case = find_case(case_id)

    assert case is not None, f"the corpus has no case {case_id}"
    assert case.get("kind") == LIFECYCLE_CASES[case_id].kind, "the case has its required kind"
    assert "expect" in case, "the case carries its recorded output"
    assert agents_completion_corpus.replay_case(case) == case["expect"], "replay equals recording"


@pytest.mark.parametrize("case_id", sorted(LIFECYCLE_CASES))
def test_lifecycle_case_changes_outcome_when_its_seam_is_broken(
    case_id: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    case = find_case(case_id)
    assert case is not None, f"the corpus has no case {case_id}"
    target, attribute = seam_target(LIFECYCLE_CASES[case_id].seam)
    monkeypatch.setattr(target, attribute, broken)

    assert outcome(case) != case.get("expect"), "breaking the seam changes the outcome"


@pytest.mark.parametrize("case_id", sorted(UNREACHED_SEAMS))
def test_lifecycle_early_return_never_reaches_the_seam_past_its_branch(
    case_id: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    case = find_case(case_id)
    assert case is not None, f"the corpus has no case {case_id}"
    target, attribute = seam_target(UNREACHED_SEAMS[case_id])
    monkeypatch.setattr(target, attribute, broken)

    assert outcome(case) == case.get("expect"), "the case returns before the later seam"


def test_start_moves_a_pending_run_to_running() -> None:
    case_id = "transition-start-moves-a-pending-run-to-running"

    assert result_of(expect_of(case_id)) is not None, "the started run is returned"
    assert _statuses(case_id, "agent_runs") == ["running"], "the run is running"


@pytest.mark.parametrize("case_id", sorted(REFUSED_TRANSITIONS))
def test_refused_transition_answers_none_and_leaves_the_run(case_id: str) -> None:
    assert result_of(expect_of(case_id)) is None, "storage refuses the transition"
    assert _statuses(case_id, "agent_runs") == [REFUSED_TRANSITIONS[case_id]], "run unchanged"


@pytest.mark.parametrize("case_id", sorted(TERMINAL_TRANSITIONS))
def test_terminal_transition_writes_the_run_and_moves_its_child_session(case_id: str) -> None:
    run_status, session_status = TERMINAL_TRANSITIONS[case_id]

    assert _statuses(case_id, "agent_runs") == [run_status], "the run reaches its status"
    assert _child_session_statuses(case_id) == [session_status], "the child session moves"


def test_complete_exits_the_run_terminal() -> None:
    case_id = "transition-complete-expires-the-child-session-and-exits-its-terminal"

    assert _statuses(case_id, "terminals", "state") == ["exited"], "the terminal is exited"


def test_fail_records_its_error_and_terminal_reason() -> None:
    case_id = "transition-fail-records-its-error-and-reason"

    assert _statuses(case_id, "agent_runs", "error") == [FAIL_ERROR], "the error is written"
    assert _statuses(case_id, "agent_runs", "terminal_reason") == [FAIL_REASON]


def test_timeout_records_the_default_error() -> None:
    case_id = "transition-timeout-records-its-default-error"

    assert _statuses(case_id, "agent_runs", "error") == [TIMEOUT_ERROR], "the default error"


def test_daemon_stop_cancel_records_its_reason() -> None:
    case_id = "transition-cancel-for-daemon-stop-idles-the-session"

    assert _statuses(case_id, "agent_runs", "terminal_reason") == ["daemon_stop"]


def test_cancel_keeps_a_held_terminal_live() -> None:
    case_id = "transition-cancel-keeps-a-held-terminal-live"

    assert _statuses(case_id, "agent_runs") == ["cancelled"], "the run is cancelled"
    assert _statuses(case_id, "terminals", "state") == ["live"], "the held terminal stays live"


def test_transition_inside_a_transaction_is_refused_and_writes_nothing() -> None:
    case_id = "transition-inside-a-transaction-is-refused"

    assert error_type(expect_of(case_id)) == "TerminalTransitionNestedError", "it raises"
    assert _statuses(case_id, "agent_runs") == ["running"], "the run is unchanged"


def test_terminal_transition_revokes_the_managed_credential() -> None:
    revokes = calls_named(expect_of("transition-revokes-the-managed-credential"), REVOKE)

    assert len(revokes) == 1, "the run's credential is revoked once"
    assert revokes[0].get("kwargs", {}).get("reason") == "agent-run-success", "with its reason"


def test_terminal_transition_patches_the_sandbox_violation_count() -> None:
    case_id = "transition-patches-the-sandbox-violation-count"
    metadata = _statuses(case_id, "agent_runs", "resume_metadata_json")

    assert len(metadata) == 1, "the case seeds one run"
    assert isinstance(metadata[0], dict), "the run carries resume metadata"
    assert "violation_count" in metadata[0].get("sandbox", {}), "the sandbox count is written"


@pytest.mark.parametrize("case_id", sorted(SWEPT_ERRORS))
def test_sweep_transitions_its_stale_run_with_its_error(case_id: str) -> None:
    expect = expect_of(case_id)
    errors = _statuses(case_id, "agent_runs", "error")

    assert len(result_of(expect) or []) == 1, "the sweep returns the one run it transitioned"
    assert len(errors) == 1, "the case seeds one run"
    assert re.fullmatch(SWEPT_ERRORS[case_id], str(errors[0])), "the run carries its error"


@pytest.mark.parametrize("case_id", SKIPPED_RUNS)
def test_sweep_skips_its_running_run(case_id: str) -> None:
    assert result_of(expect_of(case_id)) == [], "the sweep transitions nothing"
    assert _statuses(case_id, "agent_runs") == ["running"], "the run keeps running"


def test_sweep_delivers_the_run_it_transitioned() -> None:
    expect = expect_of("sweep-delivers-each-transitioned-run")

    assert len(result_of(expect) or []) == 1, "the sweep returns the run it transitioned"
    assert rows_of(expect, "completion_subscribers") == [], "the acked subscriber row is removed"


def test_sweep_keeps_the_subscribers_of_a_non_terminal_run() -> None:
    expect = expect_of("sweep-retains-subscribers-of-a-non-terminal-run")

    assert len(rows_of(expect, "completion_subscribers")) == 1, "the subscriber row is kept"
    assert calls_named(expect, REAP) == [], "no sandbox is reaped"


def test_session_expiry_sweep_expires_the_terminal_run_session() -> None:
    case_id = "sweep-expires-sessions-of-terminal-runs"

    assert result_of(expect_of(case_id)) == 1, "one session is expired"
    assert _child_session_statuses(case_id) == ["expired"], "the run's session is expired"


def test_session_expiry_sweep_leaves_a_daemon_stop_parked_session() -> None:
    case_id = "sweep-leaves-a-daemon-stop-parked-session"

    assert result_of(expect_of(case_id)) == 0, "no session is expired"
    assert _child_session_statuses(case_id) == ["paused"], "the parked session is kept"


def test_startup_redelivery_removes_the_acknowledged_rows() -> None:
    expect = expect_of("startup-redelivers-retained-terminal-rows")

    assert result_of(expect) == 1, "one retained row is redelivered"
    assert rows_of(expect, "completion_subscribers") == [], "the acknowledged row is removed"


def test_startup_redelivery_leaves_another_machine_run_rows() -> None:
    expect = expect_of("startup-leaves-a-foreign-machine-run-rows")

    assert result_of(expect) == 0, "nothing is redelivered"
    assert len(rows_of(expect, "completion_subscribers")) == 1, "the foreign run's row stays"


def test_startup_rehydrates_active_run_subscribers() -> None:
    expect = expect_of("startup-rehydrates-active-run-subscribers")
    subscribers = (expect.get("registry") or {}).get("subscribers") or {}

    assert result_of(expect) == 1, "one active run is rehydrated"
    assert [len(sessions) for sessions in subscribers.values()] == [1], "with its subscriber"


@pytest.mark.parametrize("case_id", sorted(LIFECYCLE_CASES))
def test_rerecording_a_lifecycle_case_reproduces_its_expectation(
    case_id: str, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    case = find_case(case_id)
    assert case is not None, f"the corpus has no case {case_id}"
    copy_dir = tmp_path / "agents_completion"
    shutil.copytree(CORPUS_DIR, copy_dir)
    for path in sorted((copy_dir / "cases").glob("*.json")):
        document = json.loads(path.read_text())
        for entry in document["cases"]:
            if entry["id"] == case_id:
                entry.pop("expect", None)
        agents_completion_corpus.write_document(path, document)

    monkeypatch.setenv("GOBBY_CORPUS_RECORD", "1")
    agents_completion_corpus.record_corpus(copy_dir, case_ids={case_id})

    _copy_manifest, recorded = agents_completion_corpus.load_corpus(copy_dir)
    again = next((entry for entry in recorded if entry["id"] == case_id), None)
    assert again is not None, f"the re-recorded corpus keeps {case_id}"
    assert again.get("expect") == case["expect"], "re-recording reproduces the expectation"
