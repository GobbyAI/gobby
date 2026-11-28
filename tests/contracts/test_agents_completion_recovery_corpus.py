"""Agents completion vector family: delivery hand-over, resume waits and watchdog cleanup.

The delivery cases hand a terminal delivery started on a foreign loop to the owner loop,
settle a delivery whose caller is cancelled mid-flight, and rerun a delivery whose
subscriber-row cleanup failed. The ``wait_for_agent`` cases follow a consumed daemon-stop
original to its successor and register a recovery-pending wait on a parked run. The watchdog
cases replay the initialization timeout for a run with a live terminal and for one whose
terminal exited, the recovery-window reap of a parked original, the reconciliation of a
pending termination, and the cleanup chain that fails a running run and delivers its error.

These cases share the hand-off module's rules: each required case id, kind and seam is a
constant here, every test asserts its case exists before reading it, a case must change
outcome when its seam is broken, and every launch entry point and process signal call is a
recording tripwire for every test in this module.
"""

from __future__ import annotations

import json
import shutil
from collections.abc import Iterator, Mapping
from pathlib import Path
from typing import Any

import pytest

from tests.contracts import agents_completion_corpus
from tests.contracts.agents_completion_checks import (
    CORPUS_DIR,
    NOTIFY,
    REMOVE_SUBSCRIBERS,
    calls_named,
    error_type,
    expect_of,
    find_case,
    input_of,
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

_TD = "gobby.agents.terminal_delivery"
_SUBSCRIBERS = "gobby.agents.completion_subscribers"
_QUERY = "gobby.mcp_proxy.tools.agents_query_tools"
_HEALTH = "gobby.agents.agent_health:AgentHealthMonitor"
_LIFECYCLE_MIXIN = "gobby.storage.agents._lifecycle:_AgentRunLifecycleMixin"
_RESUME_STORE = "gobby.storage.agent_resume"
_RECONCILE = "gobby.agents.lifecycle_reconciliation"
_CLEANUP = "gobby.agents.agent_cleanup:AgentCleanupHandler"

RECOVERY_KINDS = ("terminal_delivery", "wait_for_agent", "watchdog_transition")

RECOVERY_CASES: dict[str, Required] = {
    "delivery-from-a-foreign-loop-runs-on-the-owner-loop": Required(
        "terminal_delivery", (_TD, "run_terminal_delivery")
    ),
    "delivery-caller-cancelled-mid-delivery-still-settles": Required(
        "terminal_delivery", (_TD, "_deliver_and_cleanup_terminal_run_once")
    ),
    "delivery-reruns-after-a-failed-subscriber-row-cleanup": Required(
        "terminal_delivery", (_SUBSCRIBERS, "remove_agent_completion_subscribers")
    ),
    "wait-for-agent-consumed-original-waits-on-its-successor": Required(
        "wait_for_agent", (_QUERY, "register_daemon_resume_waiter")
    ),
    "wait-for-agent-parked-run-registers-a-recovery-pending-wait": Required(
        "wait_for_agent", (_QUERY, "is_daemon_stop_parked")
    ),
    "init-timeout-terminates-a-run-with-a-live-terminal": Required(
        "watchdog_transition", (_HEALTH, "_terminate_terminal_run")
    ),
    "init-timeout-fails-a-run-whose-terminal-exited": Required(
        "watchdog_transition", (_LIFECYCLE_MIXIN, "fail_uninitialized_with_exited_terminal")
    ),
    "orphan-reap-delivers-the-recovery-window-expiry": Required(
        "watchdog_transition", (_RESUME_STORE, "claim_daemon_stop_orphan_reap")
    ),
    "reconcile-drives-a-pending-fail-through-the-cleanup": Required(
        "watchdog_transition", (_RECONCILE, "terminate_managed_runtime_async")
    ),
    "cleanup-agent-fails-a-running-run-and-delivers-its-error": Required(
        "watchdog_transition", (_CLEANUP, "post_terminal_cleanup")
    ),
}
"""The delivery hand-over, resume wait and watchdog cleanup cases, by case id."""

UNREACHED_SEAMS: dict[str, tuple[str, str]] = {
    "init-timeout-terminates-a-run-with-a-live-terminal": (
        _LIFECYCLE_MIXIN,
        "fail_uninitialized_with_exited_terminal",
    ),
    "init-timeout-fails-a-run-whose-terminal-exited": (_HEALTH, "_terminate_terminal_run"),
}
"""Cases whose branch returns early, and a seam past that return the case must never reach."""

FAILED_RUNS = (
    "init-timeout-terminates-a-run-with-a-live-terminal",
    "init-timeout-fails-a-run-whose-terminal-exited",
    "reconcile-drives-a-pending-fail-through-the-cleanup",
    "cleanup-agent-fails-a-running-run-and-delivers-its-error",
)
"""Watchdog cases that fail their one running run."""

NEVER_INITIALIZED = "Provider connection timed out: agent never initialized"
REAPED_AT = "daemon_stop_orphan_reaped_at"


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


def _column(case_id: str, table: str, column: str) -> list[object]:
    return [row.get(column) for row in rows_of(expect_of(case_id), table)]


def _metadata(row: Mapping[str, Any]) -> dict[str, Any]:
    metadata = row.get("resume_metadata_json")
    return dict(metadata) if isinstance(metadata, Mapping) else {}


def _notified_results(expect: Mapping[str, Any]) -> list[dict[str, Any]]:
    return [
        dict(call.get("kwargs", {}).get("result") or {}) for call in calls_named(expect, NOTIFY)
    ]


def _runs_with_status(case_id: str, status: str) -> list[object]:
    return [
        row.get("id")
        for row in rows_of(expect_of(case_id), "agent_runs")
        if row.get("status") == status
    ]


def test_manifest_declares_the_recovery_kinds_and_cases() -> None:
    manifest, _cases = _committed()

    kinds = set(manifest.get("case_kinds", []))
    assert sorted(set(RECOVERY_KINDS) - kinds) == [], "every kind here is declared"
    required = set(manifest.get("required", {}).get("case", []))
    missing = sorted(set(RECOVERY_CASES) - required)
    assert missing == [], "the manifest lists every delivery, resume wait and watchdog case"


@pytest.mark.parametrize("case_id", sorted(RECOVERY_CASES))
def test_recovery_case_is_declared_with_its_kind_and_replays_to_its_recording(
    case_id: str,
) -> None:
    case = find_case(case_id)

    assert case is not None, f"the corpus has no case {case_id}"
    assert case.get("kind") == RECOVERY_CASES[case_id].kind, "the case has its required kind"
    assert "expect" in case, "the case carries its recorded output"
    assert agents_completion_corpus.replay_case(case) == case["expect"], "replay equals recording"


@pytest.mark.parametrize("case_id", sorted(RECOVERY_CASES))
def test_recovery_case_changes_outcome_when_its_seam_is_broken(
    case_id: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    case = find_case(case_id)
    assert case is not None, f"the corpus has no case {case_id}"
    target, attribute = seam_target(RECOVERY_CASES[case_id].seam)
    monkeypatch.setattr(target, attribute, broken)

    assert outcome(case) != case.get("expect"), "breaking the seam changes the outcome"


@pytest.mark.parametrize("case_id", sorted(UNREACHED_SEAMS))
def test_recovery_early_return_never_reaches_the_seam_past_its_branch(
    case_id: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    case = find_case(case_id)
    assert case is not None, f"the corpus has no case {case_id}"
    target, attribute = seam_target(UNREACHED_SEAMS[case_id])
    monkeypatch.setattr(target, attribute, broken)

    assert outcome(case) == case.get("expect"), "the case returns before the later seam"


def test_foreign_loop_delivery_notifies_once_and_removes_the_acked_row() -> None:
    expect = expect_of("delivery-from-a-foreign-loop-runs-on-the-owner-loop")

    assert isinstance(result_of(expect), dict), "the owner loop's delivery map is returned"
    assert len(calls_named(expect, NOTIFY)) == 1, "the owner loop notifies once"
    assert rows_of(expect, "completion_subscribers") == [], "the acked row is removed"


def test_cancelled_caller_raises_while_the_delivery_settles() -> None:
    expect = expect_of("delivery-caller-cancelled-mid-delivery-still-settles")

    assert error_type(expect) == "CancelledError", "the caller sees its cancellation"
    assert len(calls_named(expect, NOTIFY)) == 1, "the owned delivery still notifies"
    assert rows_of(expect, "completion_subscribers") == [], "and removes the acked row"


def test_failed_row_cleanup_makes_the_next_caller_rerun_the_delivery() -> None:
    expect = expect_of("delivery-reruns-after-a-failed-subscriber-row-cleanup")
    removals = calls_named(expect, REMOVE_SUBSCRIBERS)

    assert len(calls_named(expect, NOTIFY)) == 2, "the second caller makes its own attempt"
    assert len(removals) == 2, "each attempt removes its delivered rows"
    assert removals[0].get("outcome") == "failed", "the first removal fails"


def test_consumed_original_wait_subscribes_to_its_running_successor() -> None:
    case_id = "wait-for-agent-consumed-original-waits-on-its-successor"
    result = result_of(expect_of(case_id)) or {}
    subscribed = _column(case_id, "completion_subscribers", "completion_id")

    assert result.get("completed") is False, "the successor is still running"
    assert result.get("notification_registered") is True, "a notification is registered"
    assert result.get("recovery_pending") is False, "the successor is not parked"
    assert subscribed == _runs_with_status(case_id, "running"), "the row names the successor"


def test_parked_run_wait_registers_a_recovery_pending_subscription() -> None:
    case_id = "wait-for-agent-parked-run-registers-a-recovery-pending-wait"
    result = result_of(expect_of(case_id)) or {}
    subscribed = _column(case_id, "completion_subscribers", "completion_id")

    assert result.get("completed") is False, "the parked run is not complete"
    assert result.get("recovery_pending") is True, "the wait is recovery pending"
    assert result.get("notification_registered") is True, "a notification is registered"
    assert subscribed == _runs_with_status(case_id, "cancelled"), "the row names the parked run"


@pytest.mark.parametrize("case_id", FAILED_RUNS)
def test_watchdog_case_fails_its_running_run(case_id: str) -> None:
    assert _column(case_id, "agent_runs", "status") == ["error"], "the run is failed"


@pytest.mark.parametrize(
    "case_id",
    [
        "init-timeout-terminates-a-run-with-a-live-terminal",
        "init-timeout-fails-a-run-whose-terminal-exited",
    ],
)
def test_init_timeout_counts_its_one_run(case_id: str) -> None:
    assert result_of(expect_of(case_id)) == 1, "one uninitialized run is handled"


def test_exited_terminal_run_carries_the_init_timeout_error() -> None:
    errors = _column("init-timeout-fails-a-run-whose-terminal-exited", "agent_runs", "error")

    assert len(errors) == 1, "the case seeds one run"
    assert str(errors[0]).startswith(NEVER_INITIALIZED), "the init timeout error is written"


def test_orphan_reap_delivers_the_expiry_and_marks_the_run_reaped() -> None:
    case_id = "orphan-reap-delivers-the-recovery-window-expiry"
    expect = expect_of(case_id)
    notified = _notified_results(expect)
    runs = rows_of(expect, "agent_runs")

    assert result_of(expect) == 1, "one parked original is reaped"
    assert [result.get("terminal_reason") for result in notified] == ["daemon_stop"]
    assert rows_of(expect, "completion_subscribers") == [], "the durable waiter is delivered"
    assert len(runs) == 1, "the case seeds one parked original"
    assert _metadata(runs[0]).get(REAPED_AT), "the run is marked reaped"


def test_reconciled_pending_fail_counts_its_run() -> None:
    assert result_of(expect_of("reconcile-drives-a-pending-fail-through-the-cleanup")) == 1


def test_cleanup_chain_writes_and_delivers_the_failure_payload() -> None:
    case_id = "cleanup-agent-fails-a-running-run-and-delivers-its-error"
    payload = input_of(case_id).get("terminal_payload")
    notified = _notified_results(expect_of(case_id))

    assert isinstance(payload, str) and payload, "the case passes a failure payload"
    assert _column(case_id, "agent_runs", "error") == [payload], "the run carries the payload"
    assert [(result.get("status"), result.get("error")) for result in notified] == [
        ("error", payload)
    ], "the subscribers are notified with the failure once"


@pytest.mark.parametrize("case_id", sorted(RECOVERY_CASES))
def test_rerecording_a_recovery_case_reproduces_its_expectation(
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
