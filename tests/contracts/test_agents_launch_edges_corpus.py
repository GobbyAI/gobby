"""Agents launch vector family: the edge cases beside the termination, output and verdict set.

These cases cover the refusals that send no node command, the closed bound task terminate
retry and the doom loop terminate post, the synchronous capture conflict, live output
advertised by a result read, every capture page variant and the result payload's capture
rules, the ``wait_for_output`` argument refusal and its ordering rules, the
reported pane quota and local idle verdicts, the gates that decide which reported pane
facts apply, and ``kill_agent`` answering a terminal close the capture barrier refuses.

They share the main family test's rules: each required case id, kind and seam is a constant
here, every test asserts its case exists before reading it, every case runs under the
launcher's no-subprocess guard, and every launch entry point and process signal call is a
recording tripwire for every test in this module.
"""

from __future__ import annotations

from collections.abc import Iterator
from typing import Any

import pytest

from tests.contracts import agents_launch_corpus
from tests.contracts.agents_launch_checks import (
    SIGNAL_CALLS,
    Required,
    Tripwires,
    calls_named,
    expect_of,
    find_case,
    install_tripwires,
    launch_then_break,
    seam_target,
    sent,
)
from tests.contracts.agents_launch_checks import broken as _broken
from tests.contracts.agents_launch_checks import committed as _committed
from tests.contracts.agents_launch_checks import outcome as _outcome
from tests.contracts.agents_launcher import GUARDED_CALLS, LaunchGuardViolation

pytestmark = pytest.mark.unit

_REMOTE_RUNTIME = "gobby.hub.remote_runtime"
_REMOTE_CANCEL = "gobby.hub.remote_cancel"
_STOPPED = ("gobby.hub.remote_cancel:StoppedResult", "model_validate")
_KILL = "gobby.agents.kill"
_NODE_RUNS = "gobby.servers.routes.node_runs"
_QUERY = "gobby.mcp_proxy.tools.agents_query_tools"
_PAYLOADS = "gobby.mcp_proxy.tools.agents_payloads"
_RESULT = "gobby.mcp_proxy.tools.agents_result_payload"
_IDLE = "gobby.agents.idle_check_handler:IdleCheckHandler"
_IDLE_FACTS = (_IDLE, "_remote_pane_facts")
_PANE = "gobby.hub.remote_pane"
_PANE_STORE = "gobby.hub.remote_pane:RemotePaneStore"
_CAPTURE_PARTS = (_QUERY, "_agent_capture_parts")
_CAPTURE = "gobby.agents.capture"

EDGE_KINDS = (
    "capture_barrier",
    "remote_cancel",
    "remote_stop",
    "remote_terminate",
    "live_output",
    "agent_capture",
    "agent_result",
    "wait_for_output",
    "remote_idle",
    "local_idle",
    "reported_pane",
    "kill_capture_refusal",
)
"""The case kinds the edge cases use; ``agent_result``, ``local_idle``, ``reported_pane`` and
``kill_capture_refusal`` are the ones only edge cases use."""

EDGE_CASES: dict[str, Required] = {
    "remote-stop-terminal-without-run-sends-nothing": Required(
        "remote_stop", (f"{_REMOTE_RUNTIME}:RemoteTerminalRuntime", "terminate")
    ),
    "remote-stop-run-gone-sends-nothing": Required(
        "remote_stop", (_REMOTE_RUNTIME, "LocalAgentRunManager")
    ),
    "remote-cancel-no-terminal-refused": Required("remote_cancel", (_REMOTE_CANCEL, "cancel")),
    "remote-cancel-node-offline": Required("remote_cancel", (_REMOTE_CANCEL, "cancel")),
    "remote-cancel-machine-not-owned": Required("remote_cancel", (_KILL, "require_machine_owned")),
    "remote-terminate-closed-bound-task-retries": Required(
        "remote_terminate", (_NODE_RUNS, "bound_task_is_closed")
    ),
    "remote-terminate-doom-loop-fails": Required(
        "remote_terminate", (_NODE_RUNS, "_terminate_verdict")
    ),
    "capture-conflict-sync-competing-terminator": Required(
        "capture_barrier", ("gobby.agents.capture", "_persist_capture_sync")
    ),
    "local-agent-result-advertises-live-output": Required(
        "live_output", (_RESULT, "live_output_reference")
    ),
    "local-agent-capture-page-limits": Required("agent_capture", _CAPTURE_PARTS),
    "local-agent-capture-unicode-and-out-of-range-offsets": Required(
        "agent_capture", _CAPTURE_PARTS
    ),
    "local-agent-capture-missing-start-marker-corrupt": Required("agent_capture", _CAPTURE_PARTS),
    "local-agent-capture-missing-end-marker-reads-to-end": Required(
        "agent_capture", _CAPTURE_PARTS
    ),
    "local-agent-capture-embedded-end-marker-round-trips": Required(
        "agent_capture", _CAPTURE_PARTS
    ),
    "local-agent-capture-legacy-end-marker-reads-to-end": Required("agent_capture", _CAPTURE_PARTS),
    "local-agent-capture-health-fail-persist-whole": Required("agent_capture", _CAPTURE_PARTS),
    "local-agent-result-truncated-tail-excerpt-lines": Required(
        "agent_result", (_PAYLOADS, "_bounded_capture_result")
    ),
    "local-agent-result-prefers-stored-report": Required(
        "agent_result", (_PAYLOADS, "_agent_capture_parts")
    ),
    "local-agent-result-end-handoff-over-capture": Required(
        "agent_result", (_RESULT, "get_agent_end_handoff")
    ),
    "local-agent-result-terminal-surfaces-captured-output": Required(
        "agent_result", (_PAYLOADS, "_bounded_capture_result")
    ),
    "local-agent-result-sandbox-diagnostics": Required(
        "agent_result", (_PAYLOADS, "sandbox_record")
    ),
    "wait-output-invalid-argument": Required("wait_for_output", (_QUERY, "_finite_number")),
    "wait-output-match-precedes-terminal": Required(
        "wait_for_output", (_QUERY, "_bounded_wait_output_excerpt")
    ),
    "wait-output-capture-failure-precedes-deadline": Required(
        "wait_for_output", (_QUERY, "_wait_for_output_error")
    ),
    "wait-output-cancel-finishes-capture-cleanup": Required(
        "wait_for_output", (_REMOTE_RUNTIME, "resolve_terminal_runtime")
    ),
    "remote-idle-pane-quota-never-fails": Required("remote_idle", _IDLE_FACTS),
    "local-idle-unchanged": Required("local_idle", (_IDLE, "_idle_timeout_seconds_for_run")),
    "reported-pane-stale-revision-refused": Required(
        "reported_pane", (_PANE_STORE, "apply_report")
    ),
    "reported-pane-tails-carry-after-accepted-report": Required(
        "reported_pane", (_PANE_STORE, "apply_report")
    ),
    "reported-pane-stopped-entry-skipped": Required("reported_pane", (_PANE_STORE, "get")),
    "reported-pane-injection-clears-attention": Required(
        "reported_pane",
        ("gobby.agents.attention_tracker:AgentAttentionTracker", "clear_after_injection"),
    ),
    "reported-pane-unknown-attention-kind-does-not-block-later": Required(
        "reported_pane", (_PANE, "_attention_classification")
    ),
    "kill-agent-intent-refusal-answers-no-target-pid": Required(
        "kill_capture_refusal", (_CAPTURE, "_async_storage_call")
    ),
    "kill-agent-slot-refusal-answers-no-target-pid": Required(
        "kill_capture_refusal", (_CAPTURE, "_persist_capture_sync")
    ),
    "kill-agent-capture-conflict-answers-no-target-pid": Required(
        "kill_capture_refusal", (_CAPTURE, "_async_storage_call")
    ),
    "kill-agent-lock-timeout-answers-no-target-pid": Required(
        "kill_capture_refusal", (_CAPTURE, "_capture_lock")
    ),
}
"""The edge cases, by case id."""

UNREACHED_SEAMS: dict[str, tuple[str, str]] = {
    "remote-stop-terminal-without-run-sends-nothing": (_REMOTE_RUNTIME, "LocalAgentRunManager"),
    "remote-stop-run-gone-sends-nothing": (_REMOTE_CANCEL, "cancel"),
    "remote-cancel-no-terminal-refused": _STOPPED,
    "remote-cancel-node-offline": _STOPPED,
    "remote-cancel-machine-not-owned": (_KILL, "cancel_remote_run"),
    "remote-terminate-closed-bound-task-retries": (_NODE_RUNS, "_persisted_intent"),
    "local-agent-result-advertises-live-output": (_QUERY, "read_live_output"),
    "wait-output-invalid-argument": (_QUERY, "clamp_wait_tool_timeout"),
    "local-idle-unchanged": _IDLE_FACTS,
    "reported-pane-stale-revision-refused": (_PANE, "apply_pane_state"),
    "reported-pane-stopped-entry-skipped": (_PANE, "load_reported_run"),
}
"""Cases whose branch returns early, and a seam past that return the case must never reach."""

SILENT_STOPS = (
    "remote-stop-terminal-without-run-sends-nothing",
    "remote-stop-run-gone-sends-nothing",
)
"""Stops of a node terminal that log and return without a node command."""

UNSENT_CANCELS: dict[str, str] = {
    "remote-cancel-no-terminal-refused": "no_terminal",
    "remote-cancel-machine-not-owned": "machine_not_owned",
}
"""Cancels refused before any node command, and the error code each records."""

KILL_CAPTURE_REFUSALS: dict[str, str] = {
    "kill-agent-intent-refusal-answers-no-target-pid": "capture_persist_failed",
    "kill-agent-slot-refusal-answers-no-target-pid": "capture_persist_failed",
    "kill-agent-capture-conflict-answers-no-target-pid": "capture_conflict",
    "kill-agent-lock-timeout-answers-no-target-pid": "capture_lock_timeout",
}
"""``kill_agent`` closes refused by the capture barrier, and the refusal code each drops."""

KILL_NO_TARGET_PID = "no_target_pid"
KILL_DROPS_REFUSAL = "kill-agent-drops-capture-refusal"
"""The tag marking Python's answer to a refused close as a divergence the port must not keep."""

CAPTURE_REFUSAL = "invalid_arguments"
CAPTURE_CORRUPT = "capture_corrupt"
STORED_REPORT = "Partial synthetic worker result."
"""The report the stored-report case keeps ahead of its capture."""


@pytest.fixture(scope="module", autouse=True)
def hub_schema() -> Iterator[None]:
    """Migrate the cases' test-hub schema once, before any tripwire replaces a launch call."""
    with agents_launch_corpus.hub_schema():
        yield


@pytest.fixture(autouse=True)
def tripwires(monkeypatch: pytest.MonkeyPatch) -> Tripwires:
    """Replace every launch entry point with a stub that records it was reached."""
    return install_tripwires(monkeypatch, GUARDED_CALLS)


@pytest.fixture(autouse=True)
def signal_tripwires(monkeypatch: pytest.MonkeyPatch) -> Iterator[Tripwires]:
    """Replace the process signal calls for every test, and fail any test that reached one."""
    wires = install_tripwires(monkeypatch, SIGNAL_CALLS)
    yield wires
    assert wires.reached == [], "no case signals a process"


def _result(case_id: str) -> dict[str, Any]:
    result: dict[str, Any] = expect_of(case_id).get("result") or {}
    return result


def _pages(case_id: str) -> list[dict[str, Any]]:
    """The recorded ``get_agent_capture`` responses of a case, in request order."""
    pages: list[dict[str, Any]] = _result(case_id).get("pages", [])
    return pages


def test_manifest_declares_the_edge_kinds_and_cases() -> None:
    manifest, _cases = _committed()

    kinds = set(manifest.get("case_kinds", []))
    assert sorted(set(EDGE_KINDS) - kinds) == [], "every edge case kind is declared"
    missing = sorted(set(EDGE_CASES) - set(manifest.get("required", {}).get("case", [])))
    assert missing == [], "the manifest lists every required edge case"


@pytest.mark.parametrize("case_id", sorted(EDGE_CASES))
def test_edge_case_replays_to_its_recording(case_id: str) -> None:
    case = find_case(case_id)

    assert case is not None, f"the corpus has no case {case_id}"
    assert case.get("kind") == EDGE_CASES[case_id].kind, "the case has its required kind"
    assert "expect" in case, "the case carries its recorded output"
    assert agents_launch_corpus.replay_case(case) == case["expect"], "replay equals recording"


@pytest.mark.parametrize("case_id", sorted(EDGE_CASES))
def test_edge_case_runs_under_the_launcher_guard(
    case_id: str, monkeypatch: pytest.MonkeyPatch, tripwires: Tripwires
) -> None:
    case = find_case(case_id)
    assert case is not None, f"the corpus has no case {case_id}"
    target, attribute = seam_target(EDGE_CASES[case_id].seam)
    monkeypatch.setattr(target, attribute, launch_then_break)

    with pytest.raises(LaunchGuardViolation, match="subprocess.run"):
        agents_launch_corpus.replay_case(case)
    assert tripwires.reached == [], "the guarded launch never reached the entry point"


@pytest.mark.parametrize("case_id", sorted(EDGE_CASES))
def test_edge_case_changes_outcome_when_its_seam_is_broken(
    case_id: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    case = find_case(case_id)
    assert case is not None, f"the corpus has no case {case_id}"
    target, attribute = seam_target(EDGE_CASES[case_id].seam)
    monkeypatch.setattr(target, attribute, _broken)

    assert _outcome(case) != case.get("expect"), "breaking the seam changes the outcome"


@pytest.mark.parametrize("case_id", sorted(UNREACHED_SEAMS))
def test_edge_case_never_reaches_the_seam_past_its_branch(
    case_id: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    case = find_case(case_id)
    assert case is not None, f"the corpus has no case {case_id}"
    target, attribute = seam_target(UNREACHED_SEAMS[case_id])
    monkeypatch.setattr(target, attribute, _broken)

    assert _outcome(case) == case.get("expect"), "the case returns before the later seam"


@pytest.mark.parametrize("case_id", SILENT_STOPS)
def test_stop_without_a_live_run_sends_no_node_command(case_id: str) -> None:
    expect = expect_of(case_id)

    assert expect.get("frames", []) == [], "no frame reaches the node"


@pytest.mark.parametrize("case_id", sorted(UNSENT_CANCELS))
def test_refused_cancel_sends_no_node_command(case_id: str) -> None:
    expect = expect_of(case_id)

    assert sent(expect, "agent.cancel") == [], "no agent.cancel frame reaches the node"
    result = expect.get("result") or {}
    assert result.get("success") is False, "the cancel is refused"
    assert result.get("error_code") == UNSENT_CANCELS[case_id], "the refusal has its code"


def test_offline_node_cancel_is_typed_after_one_frame() -> None:
    expect = expect_of("remote-cancel-node-offline")

    result = expect.get("result") or {}
    assert result.get("success") is False, "an offline node does not stop the run"
    assert result.get("error_code") == "node_offline", "the refusal is the routing code"
    assert len(sent(expect, "agent.cancel")) == 1, "the one cancel frame is attempted"


def test_closed_bound_task_terminate_is_retried() -> None:
    assert _result("remote-terminate-closed-bound-task-retries") == {
        "terminated": False,
        "retry": True,
    }, "the hub asks the node to retry"


def test_doom_loop_terminate_fails_the_run() -> None:
    assert _result("remote-terminate-doom-loop-fails") == {
        "terminated": True,
        "retry": False,
    }, "the hub terminates the run and asks for no retry"


def test_sync_capture_conflict_refuses_with_no_kill_and_no_delivery() -> None:
    expect = expect_of("capture-conflict-sync-competing-terminator")

    result = expect.get("result") or {}
    assert result.get("success") is False, "the capture barrier refuses the termination"
    assert result.get("error_code") == "capture_conflict", "the refusal has its code"
    methods = [call.get("method") for call in expect.get("calls", [])]
    assert "kill" not in methods, "the terminal is never killed"
    assert "deliver" not in methods, "no parent delivery is made"


@pytest.mark.parametrize("case_id", sorted(KILL_CAPTURE_REFUSALS))
def test_kill_agent_answers_a_capture_refusal_as_no_target_pid(case_id: str) -> None:
    case = find_case(case_id)
    assert case is not None, f"the corpus has no case {case_id}"
    expect = case.get("expect", {})

    result = expect.get("result") or {}
    assert result.get("success") is False, "the refused close does not stop the run"
    assert result.get("error_code") == KILL_NO_TARGET_PID, "the answer is the missing pid"
    assert KILL_CAPTURE_REFUSALS[case_id] not in str(result), "the capture refusal is dropped"
    assert calls_named(expect, "kill") == [], "the terminal is never killed"
    statuses = [row.get("status") for row in expect.get("rows", {}).get("agent_runs", [])]
    assert statuses == ["running"], "the run is still running"
    tagged = [tag.split(":", 1)[-1] for tag in case.get("tags", [])]
    assert KILL_DROPS_REFUSAL in tagged, "the dropped refusal is tagged as a divergence"


def test_result_read_advertises_live_output_without_reading_the_pane() -> None:
    expect = expect_of("local-agent-result-advertises-live-output")

    live = (expect.get("result") or {}).get("live_output") or {}
    assert live.get("available") is True, "the result advertises live output"
    assert live.get("retrieval_tool") == "get_agent_live_output", "it names the read tool"
    snapshots = [call for call in expect.get("calls", []) if call.get("method") == "snapshot"]
    assert snapshots == [], "the result read takes no terminal snapshot"


def test_capture_page_limits_accept_the_maximum_and_refuse_above_it() -> None:
    pages = _pages("local-agent-capture-page-limits")

    assert len(pages) == 3, "the case reads the default page, the maximum and one above it"
    assert [page.get("success") for page in pages] == [True, True, False], (
        "only the page above the maximum is refused"
    )
    assert pages[2].get("error_code") == CAPTURE_REFUSAL, "the refusal names bad arguments"


def test_missing_start_marker_capture_is_bounded_and_corrupt() -> None:
    pages = _pages("local-agent-capture-missing-start-marker-corrupt")

    assert pages, "the case records its page"
    assert pages[0].get("error_code") == CAPTURE_CORRUPT, "the page reports a corrupt capture"
    assert pages[0].get("malformed") is True, "the page is marked malformed"
    limit = pages[0].get("limit")
    assert isinstance(limit, int), "the page records its limit"
    assert len(pages[0].get("content", "")) == limit, "the page is cut at its limit"
    assert limit < int(pages[0].get("total_chars", 0)), "the capture is longer than the page"


@pytest.mark.parametrize(
    "case_id",
    [
        "local-agent-capture-missing-end-marker-reads-to-end",
        "local-agent-capture-legacy-end-marker-reads-to-end",
        "local-agent-capture-embedded-end-marker-round-trips",
        "local-agent-capture-health-fail-persist-whole",
    ],
)
def test_capture_pages_read_to_the_end_of_the_capture(case_id: str) -> None:
    pages = _pages(case_id)

    assert pages, "the case records its pages"
    assert all(page.get("success") is True for page in pages), "every page is served"
    assert pages[-1].get("next_offset") is None, "the last page reaches the end"
    total = pages[0].get("total_chars")
    assert sum(len(page.get("content", "")) for page in pages) == total, (
        "the pages hold every character of the capture"
    )


def test_non_numeric_wait_argument_is_refused() -> None:
    result = _result("wait-output-invalid-argument")

    assert result.get("success") is False, "the wait is refused"
    assert result.get("error") == "invalid_argument", "the refusal names the bad argument"


def test_result_payload_prefers_the_stored_report_and_keeps_the_capture_apart() -> None:
    result = _result("local-agent-result-prefers-stored-report")

    capture = result.get("capture") or {}
    assert capture.get("retrieval_tool") == "get_agent_capture", "the capture is referenced"
    assert capture.get("capture_id"), "the capture reference names its capture"
    assert str(capture.get("capture_id")) not in str(result.get("result")), (
        "the result text holds no capture"
    )
    assert result.get("result") == STORED_REPORT, "the result text is the stored report"
    assert capture.get("excerpt_lines") == 0, "no capture lines are excerpted into the result"


def test_wait_match_is_answered_before_the_terminal_status() -> None:
    expect = expect_of("wait-output-match-precedes-terminal")

    result = expect.get("result") or {}
    assert result.get("matched") is True, "a match on an ended run is still a match"
    assert "reason" not in result, "the answer is the match, not the terminal reason"
    statuses = [row.get("status") for row in expect.get("rows", {}).get("agent_runs", [])]
    assert statuses == ["cancelled"], "the run had already ended when the wait matched"


def test_wait_capture_failure_takes_precedence_over_the_deadline() -> None:
    case = find_case("wait-output-capture-failure-precedes-deadline")
    assert case is not None, "the corpus has no case wait-output-capture-failure-precedes-deadline"
    expect = case.get("expect", {})

    assert (expect.get("result") or {}).get("error") == "capture_failed", (
        "the third failure ends the wait"
    )
    slept = sum(float(call["args"][0]) for call in calls_named(expect, "sleep"))
    assert slept == float(case["input"]["arguments"]["timeout_seconds"]), (
        "the third failure lands when the wait's whole timeout has been slept"
    )


def test_cancelled_wait_finishes_its_capture_cleanup() -> None:
    result = _result("wait-output-cancel-finishes-capture-cleanup")

    assert result.get("cancelled") is True, "the wait is cancelled"
    assert result.get("capture_finished") is True, "the capture's cleanup ran"


def test_reported_pane_quota_reprompts_and_never_fails_the_run() -> None:
    expect = expect_of("remote-idle-pane-quota-never-fails")

    texts = [
        frame for frame in sent(expect, "terminal.write") if frame["payload"].get("kind") == "text"
    ]
    assert len(texts) == 1, "the run is reprompted through its node"
    assert sent(expect, "agent.cancel") == [], "the run is not cancelled"
    assert calls_named(expect, "cleanup_agent") == [], "the run is never handed to cleanup"
    statuses = [row.get("status") for row in expect.get("rows", {}).get("agent_runs", [])]
    assert statuses == ["running"], "the run is still running"


def test_local_idle_reprompts_through_its_own_terminal() -> None:
    expect = expect_of("local-idle-unchanged")

    assert expect.get("frames", []) == [], "a local run sends its node nothing"
    assert (expect.get("result") or {}).get("handled") == 1, "the local run is reprompted"
    writes = [entry for launch in expect.get("launches", []) for entry in launch["write_log"]]
    assert any(entry[0] == "text" for entry in writes), "the reprompt is typed into its terminal"


def test_stale_pane_revision_is_refused() -> None:
    result = _result("reported-pane-stale-revision-refused")

    assert result.get("applied") is False, "a revision not newer than the last is refused"
