"""Agents launch vector family: spawn, hub-flow codes, termination, output and remote verdicts.

The family covers local and remote spawn with the hub-flow codes, and the termination cases:
local cancel and stop, the capture barrier, remote cancel and stop, the node terminate verdicts,
live output and capture, ``wait_for_output`` and the remote idle verdicts with the health pass.

The committed corpus is read through ``agents_launch_corpus``. The required case ids, their
kinds and the production seam each one exercises are constants in this file, so editing the
committed JSON cannot relax them. Every test looks its case up by id and asserts it exists
before reading it, so a missing case fails on that assertion.

A case must change outcome when its seam is broken, and a process launch reached anywhere on
its path must fail its replay through the launcher's no-subprocess guard. Every launch entry
point and every process signal call is first replaced by a recording tripwire, so no test
here can start or signal a real process whatever state the guard is in.
"""

from __future__ import annotations

import json
import re
import shutil
from collections.abc import Iterator, Mapping
from pathlib import Path
from typing import Any

import pytest

from gobby.servers.provider_model_discovery import is_loopback_model_endpoint
from tests.contracts import agents_launch_corpus
from tests.contracts.agents_launch_checks import (
    CORPUS_DIR,
    SIGNAL_CALLS,
    Required,
    Tripwires,
    install_tripwires,
    seam_target,
)
from tests.contracts.agents_launch_checks import broken as _broken
from tests.contracts.agents_launch_checks import calls_named as _calls_named
from tests.contracts.agents_launch_checks import committed as _committed
from tests.contracts.agents_launch_checks import expect_of as _expect
from tests.contracts.agents_launch_checks import find_case as _case
from tests.contracts.agents_launch_checks import launch_then_break as _launch
from tests.contracts.agents_launch_checks import outcome as _outcome
from tests.contracts.agents_launch_checks import sent as _sent
from tests.contracts.agents_launcher import GUARDED_CALLS, LaunchGuardViolation

pytestmark = pytest.mark.unit

CONTRACTS_DIR = Path(__file__).resolve().parent
NODE_COMMANDS_DOC = "docs/contracts/node-commands.md"
CASE_KINDS = (
    "local_spawn",
    "local_spawn_tool",
    "remote_spawn",
    "remote_spawn_tool",
    "remote_cancel",
)
_EXECUTOR = "gobby.agents.spawn_executor"
_REMOTE = "gobby.hub.remote_spawn"
_TOOL = "gobby.mcp_proxy.tools.spawn_agent._implementation"
_ROUTING = "gobby.mcp_proxy.tools.spawn_agent._remote_routing"


SPAWN_CASES: dict[str, Required] = {
    "local-claude-launch": Required("local_spawn", (_EXECUTOR, "_spawn_claude_terminal")),
    "local-codex-launch": Required("local_spawn", (_EXECUTOR, "_spawn_codex_terminal")),
    "local-grok-launch": Required("local_spawn", (_EXECUTOR, "_spawn_grok_terminal")),
    "local-droid-launch": Required("local_spawn", (_EXECUTOR, "_spawn_droid_terminal")),
    "local-agy-launch": Required("local_spawn", (_EXECUTOR, "_spawn_agy_terminal")),
    "local-droid-not-on-path": Required("local_spawn", (_EXECUTOR, "_spawn_droid_terminal")),
    "local-unknown-provider": Required("local_spawn", (_EXECUTOR, "SpawnResult")),
    "local-unsupported-sandbox-request": Required(
        "local_spawn", (_EXECUTOR, "_unsupported_sandbox_request_error")
    ),
    "local-sandboxed-launch": Required(
        "local_spawn", ("gobby.agents.spawn_executor_providers", "prepare_sandbox_launch")
    ),
    "local-prepare-typed-failure": Required("local_spawn", (_EXECUTOR, "_runtime_spawn")),
    "local-prepare-untyped-failure": Required("local_spawn", (_EXECUTOR, "_runtime_spawn")),
    "local-spawn-in-doubt": Required("local_spawn", (_EXECUTOR, "_runtime_spawn")),
    "local-placed-launch": Required("local_spawn_tool", (_TOOL, "run_placed_spawn")),
    "local-placed-preflight-refused": Required("local_spawn_tool", (_TOOL, "preflight_placement")),
    "local-placed-reserve-refused": Required("local_spawn_tool", (_TOOL, "run_placed_spawn")),
    "local-placed-bind-busy": Required(
        "local_spawn_tool", ("gobby.agents.spawn_placed", "_placed_runtime_spawn")
    ),
    "local-resume-session-launch": Required("local_spawn_tool", (_TOOL, "resolve_seat_resume")),
    "local-resume-session-refused": Required("local_spawn_tool", (_TOOL, "resolve_seat_resume")),
    "local-resume-seat-replaced": Required("local_spawn_tool", (_TOOL, "resumed_seat_plan")),
    "local-resume-seat-gone": Required("local_spawn_tool", (_TOOL, "resumed_seat_plan")),
    "remote-spawn-routes-one-frame": Required(
        "remote_spawn", ("gobby.hub.spawn_payload", "build_spawn_payload")
    ),
    "remote-loopback-endpoint-frame": Required(
        "remote_spawn", (_REMOTE, "resolve_spawn_generation_endpoint")
    ),
    "remote-machine-cap-reached": Required(
        "remote_spawn", (_REMOTE, "configured_max_active_agents")
    ),
    "remote-spawn-in-doubt-partial-delivery": Required(
        "remote_spawn", ("gobby.hub.spawn_payload", "build_spawn_payload")
    ),
    "remote-spawn-in-doubt-reply-lost": Required(
        "remote_spawn", ("gobby.hub.spawn_payload", "build_spawn_payload")
    ),
    "remote-spawn-refused-before-delivery": Required(
        "remote_spawn", (_REMOTE, "_settle_unlaunched")
    ),
    "remote-invalid-model": Required(
        "remote_spawn", (_REMOTE, "resolve_spawn_generation_endpoint")
    ),
    "remote-prepare-failed": Required("remote_spawn", (_REMOTE, "prepare_terminal_spawn")),
    "remote-sandbox-required": Required("remote_spawn", (_REMOTE, "definition_sandbox_config")),
    "remote-spawn-refused": Required("remote_spawn", (_REMOTE, "_refusal")),
    "remote-terminal-row-failed": Required("remote_spawn", (_REMOTE, "_settle_unlaunched")),
    "remote-lease-attach-failed": Required("remote_spawn", (_REMOTE, "_settle_unlaunched")),
    "remote-project-cap-reached": Required("remote_spawn_tool", (_ROUTING, "reserve_agent_slot")),
    "remote-resume-other-project-refused": Required(
        "remote_spawn_tool", (_ROUTING, "resolve_resume_target")
    ),
    "remote-resume-live-target-refused": Required(
        "remote_spawn_tool", (_ROUTING, "resolve_resume_target")
    ),
    "remote-resume-by-reference": Required(
        "remote_spawn_tool", (_ROUTING, "resolve_resume_target")
    ),
    "remote-resume-retype-by-grant": Required(
        "remote_spawn_tool", (_ROUTING, "resolve_resume_target")
    ),
    "remote-closed-task-refused": Required(
        "remote_spawn_tool", (_ROUTING, "resolve_spawn_task_context")
    ),
    "remote-closed-task-allowed": Required(
        "remote_spawn_tool", (_ROUTING, "resolve_spawn_task_context")
    ),
    "remote-cancel-not-stopped": Required(
        "remote_cancel", ("gobby.hub.remote_cancel:StoppedResult", "model_validate")
    ),
}
"""The local and remote spawn cases and the hub-flow code cases, by case id."""

HUB_FLOW_CODES: dict[str, str] = {
    "machine_cap_reached": "remote-machine-cap-reached",
    "spawn_in_doubt": "remote-spawn-in-doubt-reply-lost",
    "not_stopped": "remote-cancel-not-stopped",
}
"""Each recordable hub-flow result code and the case that records it."""

TERMINATION_KINDS = (
    "local_terminate",
    "capture_barrier",
    "remote_stop",
    "remote_terminate",
    "live_output",
    "agent_capture",
    "wait_for_output",
    "remote_idle",
    "health_pass",
)
"""The case kinds the termination, output and verdict cases add to the family."""

_CANCELLATION = "gobby.mcp_proxy.tools.agent_cancellation"
_CAPTURE = "gobby.agents.capture"
_QUERY = "gobby.mcp_proxy.tools.agents_query_tools"
_REMOTE_RUNTIME = "gobby.hub.remote_runtime"
_REMOTE_CANCEL = "gobby.hub.remote_cancel"
_STOPPED = ("gobby.hub.remote_cancel:StoppedResult", "model_validate")
_PANE_STORE = "gobby.hub.remote_pane:RemotePaneStore"
_NODE_RUNS = "gobby.servers.routes.node_runs"
_IDLE_FACTS = ("gobby.agents.idle_check_handler:IdleCheckHandler", "_remote_pane_facts")
_WAIT_ERROR = (_QUERY, "_wait_for_output_error")

TERMINATION_CASES: dict[str, Required] = {
    "local-cancel-captures-then-kills": Required(
        "local_terminate", (_CANCELLATION, "terminalize_killed_agent_run")
    ),
    "local-stop-cancels-the-run": Required(
        "local_terminate", (_CANCELLATION, "terminalize_cancelled_agent_run")
    ),
    "local-stop-retried-after-interrupt": Required(
        "local_terminate",
        ("gobby.agents.terminal_delivery", "deliver_existing_terminal_run_in_scope"),
    ),
    "capture-intent-persist-failed": Required("capture_barrier", (_CAPTURE, "_async_storage_call")),
    "capture-slot-persist-failed": Required("capture_barrier", (_CAPTURE, "_persist_capture_sync")),
    "capture-conflict-competing-terminator": Required(
        "capture_barrier", (_CAPTURE, "_async_storage_call")
    ),
    "capture-lock-timeout": Required("capture_barrier", (_CAPTURE, "_capture_lock")),
    "remote-cancel-stopped": Required("remote_cancel", _STOPPED),
    "remote-cancel-close-terminal-settles": Required(
        "remote_cancel", (_REMOTE_CANCEL, "_settle_terminal")
    ),
    "remote-cancel-not-found-counts-stopped": Required(
        "remote_cancel", (_REMOTE_CANCEL, "_settle_terminal")
    ),
    "remote-cancel-reply-lost": Required("remote_cancel", _STOPPED),
    "remote-stop-escalates-term-then-kill": Required("remote_stop", (_PANE_STORE, "mark_stopped")),
    "remote-stop-kill-refused-leaves-flag-unset": Required("remote_stop", _STOPPED),
    "remote-terminate-provider-stall-records-tail": Required(
        "remote_terminate", (_PANE_STORE, "record_tail")
    ),
    "remote-terminate-bootstrap-stall-fails": Required(
        "remote_terminate", (_NODE_RUNS, "bootstrap_accounting_stall_error")
    ),
    "remote-terminate-settled-run-not-retried": Required("remote_terminate", (_NODE_RUNS, "_run")),
    "remote-terminate-recovery-protected-retries": Required(
        "remote_terminate", (_NODE_RUNS, "is_recovery_protected")
    ),
    "remote-terminate-no-terminal-services-retries": Required(
        "remote_terminate", (_NODE_RUNS, "is_recovery_protected")
    ),
    "local-live-output-bounded": Required("live_output", (_QUERY, "read_live_output")),
    "local-live-output-services-unavailable": Required("live_output", (_QUERY, "read_live_output")),
    "local-live-output-capture-failed": Required("live_output", (_QUERY, "read_live_output")),
    "local-live-output-terminal-unavailable": Required("live_output", (_QUERY, "read_live_output")),
    "remote-live-output-stored-tail": Required("live_output", (_REMOTE_RUNTIME, "_stored_tail")),
    "local-agent-capture-page": Required("agent_capture", (_QUERY, "_agent_capture_parts")),
    "remote-agent-capture-stored-result": Required(
        "agent_capture", (_QUERY, "_agent_capture_parts")
    ),
    "wait-output-matched": Required("wait_for_output", (_QUERY, "_bounded_wait_output_excerpt")),
    "wait-output-timeout": Required("wait_for_output", (_QUERY, "clamp_wait_tool_timeout")),
    "wait-output-run-terminal": Required(
        "wait_for_output", (_REMOTE_RUNTIME, "resolve_terminal_runtime")
    ),
    "wait-output-pane-lost": Required(
        "wait_for_output", (_REMOTE_RUNTIME, "resolve_terminal_runtime")
    ),
    "wait-output-capture-failed": Required("wait_for_output", _WAIT_ERROR),
    "wait-output-pattern-timeout": Required("wait_for_output", (_QUERY, "compile_safe_regex")),
    "wait-output-invalid-run": Required("wait_for_output", _WAIT_ERROR),
    "wait-output-no-terminal": Required("wait_for_output", _WAIT_ERROR),
    "wait-output-invalid-pattern": Required("wait_for_output", (_QUERY, "compile_safe_regex")),
    "wait-output-runtime-unavailable": Required("wait_for_output", _WAIT_ERROR),
    "remote-idle-reprompted": Required("remote_idle", _IDLE_FACTS),
    "remote-idle-reprompts-exhausted": Required("remote_idle", _IDLE_FACTS),
    "remote-idle-context-full-fails": Required("remote_idle", _IDLE_FACTS),
    "remote-idle-draft-holds": Required("remote_idle", _IDLE_FACTS),
    "health-pass-calls-remote-reconciler": Required(
        "health_pass", ("gobby.hub.remote_reconcile:RemoteRunReconciler", "reconcile")
    ),
}
"""The cancel, stop, capture barrier, output, wait and remote verdict cases, by case id."""

CAPTURE_BARRIER_CODES: dict[str, str] = {
    "capture-intent-persist-failed": "capture_persist_failed",
    "capture-slot-persist-failed": "capture_persist_failed",
    "capture-conflict-competing-terminator": "capture_conflict",
    "capture-lock-timeout": "capture_lock_timeout",
}
"""Each capture-barrier case and the termination error code it records."""

RETRIED_STOP_CASE = "local-stop-retried-after-interrupt"
# Call-log method names the recorder gives the collaborators these cases count.
KILL_METHOD = "kill"
CAPTURE_WRITE_METHOD = "persist"
TERMINAL_TRANSITION_METHOD = "terminalize"
PARENT_DELIVERY_METHOD = "deliver"
SLEEP_METHOD = "sleep"
RECONCILE_METHOD = "reconcile"

REMOTE_CANCEL_RESULTS: dict[str, tuple[bool, str | None]] = {
    "remote-cancel-stopped": (True, None),
    "remote-cancel-close-terminal-settles": (True, None),
    "remote-cancel-not-found-counts-stopped": (True, None),
    "remote-cancel-reply-lost": (False, "node_reply_lost"),
}
"""Each remote cancel case and its recorded ``(success, error_code)``."""

REMOTE_STOP_FLAGS: dict[str, bool] = {
    "remote-stop-escalates-term-then-kill": True,
    "remote-stop-kill-refused-leaves-flag-unset": False,
}
"""Each remote stop case and whether it leaves the reported pane marked stopped."""

TERMINATE_VERDICTS: dict[str, dict[str, bool]] = {
    "remote-terminate-provider-stall-records-tail": {"terminated": True, "retry": False},
    "remote-terminate-bootstrap-stall-fails": {"terminated": True, "retry": False},
    "remote-terminate-settled-run-not-retried": {"terminated": False, "retry": False},
    "remote-terminate-recovery-protected-retries": {"terminated": False, "retry": True},
    "remote-terminate-no-terminal-services-retries": {"terminated": False, "retry": True},
}
"""Each node terminate post and the hub's recorded verdict."""

UNREACHED_SEAMS: dict[str, tuple[str, str]] = {
    "remote-terminate-settled-run-not-retried": (_NODE_RUNS, "is_recovery_protected"),
    "remote-terminate-recovery-protected-retries": (_NODE_RUNS, "bound_task_is_closed"),
    "remote-terminate-no-terminal-services-retries": (_NODE_RUNS, "_persisted_intent"),
}
"""Cases whose branch returns early, and a seam past that return the case must never reach.

Breaking the case's own seam shows the path ran; breaking this one must leave the replay
equal to the recording, which shows the case answers from the branch it names.
"""

LIVE_OUTPUT_REASONS: dict[str, str] = {
    "local-live-output-services-unavailable": "terminal_services_unavailable",
    "local-live-output-capture-failed": "capture_failed",
    "local-live-output-terminal-unavailable": "terminal_unavailable",
}
"""Each unavailable live output case and the reason it records."""

WAIT_REASONS: dict[str, str] = {
    "wait-output-timeout": "timeout",
    "wait-output-run-terminal": "terminal",
    "wait-output-pane-lost": "pane_lost",
}
"""Each unmatched ``wait_for_output`` case and the reason it records."""

WAIT_ERRORS: dict[str, str] = {
    "wait-output-capture-failed": "capture_failed",
    "wait-output-pattern-timeout": "pattern_timeout",
    "wait-output-invalid-run": "invalid_run",
    "wait-output-no-terminal": "no_terminal",
    "wait-output-invalid-pattern": "invalid_pattern",
    "wait-output-runtime-unavailable": "runtime_unavailable",
}
"""Each refused ``wait_for_output`` case and the error code it records."""

IDLE_VERDICTS: dict[str, tuple[int, list[str]]] = {
    "remote-idle-reprompted": (1, []),
    "remote-idle-reprompts-exhausted": (0, ["TERM"]),
    "remote-idle-context-full-fails": (0, ["TERM"]),
    "remote-idle-draft-holds": (0, []),
}
"""Each remote idle verdict: the text writes it sends its node and its cancel signals."""

UNEMITTED_HUB_FLOW_CODE = "remote_loopback_endpoint"
UNEMITTED_LAUNCH_REFUSAL = "pending_recovery_refusal"
PROJECT_METADATA_PLAN = ".gobby/plans/gdaemon-projects-files-docs-family.md"
RECOVERY_DIR = ".project-update-recovery"
LOOPBACK_CASE = "remote-loopback-endpoint-frame"
MIN_CASES = len(SPAWN_CASES)


@pytest.fixture(scope="module", autouse=True)
def hub_schema() -> Iterator[None]:
    """Migrate the cases' test-hub schema once, before any tripwire replaces a launch call.

    Migrating runs the schema tool as a process, which the tripwires and the launcher guard
    both forbid; a module-scoped fixture is set up before either is active.
    """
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


def _strings_under(value: object, keys: tuple[str, ...]) -> list[tuple[str, object]]:
    """Every ``(key, value)`` pair at any depth whose key is one of ``keys``."""
    found: list[tuple[str, object]] = []
    if isinstance(value, Mapping):
        for key, item in value.items():
            if key in keys:
                found.append((str(key), item))
            found.extend(_strings_under(item, keys))
    elif isinstance(value, list):
        for item in value:
            found.extend(_strings_under(item, keys))
    return found


def _valid_manifest() -> dict[str, Any]:
    return {
        "schema_version": agents_launch_corpus.SCHEMA_VERSION,
        "layer": "agents_launch",
        "case_kinds": list(CASE_KINDS),
        "cannot_record": [],
    }


def _valid_case(case_id: str) -> dict[str, Any]:
    return {
        "id": case_id,
        "kind": "local_spawn",
        "provenance": "synthetic",
        "input": {"provider": "claude", "agent_name": "synthetic-agent"},
        "expect": {},
    }


def _offending_corpus(offender: str) -> tuple[dict[str, Any], list[dict[str, Any]], str]:
    """Return ``(manifest, cases, needle)``: a corpus whose one defect names ``needle``."""
    manifest = _valid_manifest()
    if offender == "stale_schema_version":
        return {**manifest, "schema_version": 0}, [], "schema_version"
    if offender == "unknown_kind":
        return manifest, [{**_valid_case("synthetic-kind"), "kind": "no-such-kind"}], "no-such-kind"
    if offender == "recorded_provenance":
        case = {**_valid_case("synthetic-provenance"), "provenance": "recorded"}
        return manifest, [case], "provenance"
    if offender == "duplicate_id":
        return manifest, [_valid_case("synthetic-twin"), _valid_case("synthetic-twin")], "twin"
    case = _valid_case("synthetic-name")
    case["input"]["agent_name"] = "unprefixed-agent"
    return manifest, [case], "unprefixed-agent"


def _write_corpus(root: Path, manifest: dict[str, Any], cases: list[dict[str, Any]]) -> Path:
    corpus = root / "agents_launch"
    (corpus / "cases").mkdir(parents=True)
    (corpus / "manifest.json").write_text(json.dumps(manifest))
    (corpus / "cases" / "synthetic.json").write_text(json.dumps({"cases": cases}))
    return corpus


@pytest.mark.parametrize(
    "offender",
    ["stale_schema_version", "unknown_kind", "recorded_provenance", "duplicate_id", "name"],
)
def test_loader_refuses_a_corpus_and_names_its_offender(offender: str, tmp_path: Path) -> None:
    manifest, cases, needle = _offending_corpus(offender)
    corpus = _write_corpus(tmp_path, manifest, cases)

    with pytest.raises(ValueError, match=needle):
        agents_launch_corpus.load_corpus(corpus)


def test_manifest_names_the_family_and_its_required_cases() -> None:
    manifest, _cases = _committed()

    assert manifest.get("layer") == "agents_launch", "the manifest names the family"
    assert manifest.get("schema_version") == agents_launch_corpus.SCHEMA_VERSION
    assert set(CASE_KINDS) <= set(manifest.get("case_kinds", [])), "every case kind is declared"
    missing = sorted(set(SPAWN_CASES) - set(manifest.get("required", {}).get("case", [])))
    assert missing == [], "the manifest lists every required spawn case"


def test_unemitted_hub_flow_code_is_listed_as_cannot_record_with_its_contract() -> None:
    manifest, cases = _committed()
    entries = [
        entry
        for entry in manifest.get("cannot_record", [])
        if entry.get("code") == UNEMITTED_HUB_FLOW_CODE
    ]

    assert len(entries) == 1, "the unemitted hub-flow code has one cannot_record entry"
    citation = str(entries[0].get("citation", ""))
    assert citation.startswith(NODE_COMMANDS_DOC), "the entry cites the node command contract"
    assert entries[0].get("reason"), "the entry says why Python cannot record it"
    document = (CONTRACTS_DIR.parents[1] / NODE_COMMANDS_DOC).read_text()
    assert UNEMITTED_HUB_FLOW_CODE in document, "the cited contract defines the code"
    recorded = [
        case["id"]
        for case in cases
        if (case.get("expect", {}).get("result") or {}).get("error_code") == UNEMITTED_HUB_FLOW_CODE
    ]
    assert recorded == [], "no case records a refusal Python never emits"


def test_unemitted_pending_recovery_refusal_is_listed_as_cannot_record() -> None:
    manifest, cases = _committed()
    entries = [
        entry
        for entry in manifest.get("cannot_record", [])
        if entry.get("code") == UNEMITTED_LAUNCH_REFUSAL
    ]

    assert len(entries) == 1, "the pending recovery refusal has one cannot_record entry"
    plan, _, line = str(entries[0].get("citation", "")).rpartition(":")
    assert plan == PROJECT_METADATA_PLAN, "the entry cites the metadata guard plan"
    assert line.isdigit(), "the entry cites one line of the plan"
    assert entries[0].get("reason"), "the entry says why Python cannot record it"
    repo = CONTRACTS_DIR.parents[1]
    lines = (repo / PROJECT_METADATA_PLAN).read_text().splitlines()
    assert 1 <= int(line) <= len(lines), "the cited line exists in the plan"
    assert RECOVERY_DIR in lines[int(line) - 1], "the cited line names the recovery directory"
    readers = sorted(
        str(path.relative_to(repo))
        for path in (repo / "src" / "gobby").rglob("*.py")
        if RECOVERY_DIR in path.read_text()
    )
    assert readers == [], "no Python launch path reads the recovery directory"
    recorded = [
        case["id"]
        for case in cases
        if (case.get("expect", {}).get("result") or {}).get("error_code")
        == UNEMITTED_LAUNCH_REFUSAL
    ]
    assert recorded == [], "no case records a refusal Python never emits"


@pytest.mark.parametrize("case_id", sorted(SPAWN_CASES))
def test_case_is_declared_with_its_kind_and_replays_to_its_recording(case_id: str) -> None:
    case = _case(case_id)

    assert case is not None, f"the corpus has no case {case_id}"
    assert case.get("kind") == SPAWN_CASES[case_id].kind, "the case has its required kind"
    assert "expect" in case, "the case carries its recorded output"
    assert agents_launch_corpus.replay_case(case) == case["expect"], "replay equals recording"


@pytest.mark.parametrize("case_id", sorted(SPAWN_CASES))
def test_case_runs_under_the_launcher_guard(
    case_id: str, monkeypatch: pytest.MonkeyPatch, tripwires: Tripwires
) -> None:
    case = _case(case_id)
    assert case is not None, f"the corpus has no case {case_id}"
    target, attribute = seam_target(SPAWN_CASES[case_id].seam)
    monkeypatch.setattr(target, attribute, _launch)

    with pytest.raises(LaunchGuardViolation, match="subprocess.run"):
        agents_launch_corpus.replay_case(case)
    assert tripwires.reached == [], "the guarded launch never reached the entry point"


@pytest.mark.parametrize("case_id", sorted(SPAWN_CASES))
def test_case_changes_outcome_when_its_seam_is_broken(
    case_id: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    case = _case(case_id)
    assert case is not None, f"the corpus has no case {case_id}"
    target, attribute = seam_target(SPAWN_CASES[case_id].seam)
    monkeypatch.setattr(target, attribute, _broken)

    assert _outcome(case) != case.get("expect"), "breaking the seam changes the outcome"


@pytest.mark.parametrize("code", sorted(HUB_FLOW_CODES))
def test_each_recordable_hub_flow_code_is_recorded(code: str) -> None:
    case = _case(HUB_FLOW_CODES[code])

    assert case is not None, f"the corpus has no case {HUB_FLOW_CODES[code]}"
    result = case.get("expect", {}).get("result") or {}
    assert result.get("success") is False, "a hub-flow code is a refusal"
    assert result.get("error_code") == code, "the case records the hub-flow code"


def test_loopback_endpoint_spawn_is_recorded_as_one_frame_and_a_local_run() -> None:
    case = _case(LOOPBACK_CASE)

    assert case is not None, f"the corpus has no case {LOOPBACK_CASE}"
    expect = case.get("expect", {})
    result = expect.get("result") or {}
    assert result.get("success") is True, "Python sends a loopback endpoint spawn"
    assert "error_code" not in result, "Python refuses nothing for a loopback endpoint"
    spawns = [frame for frame in expect.get("frames", []) if frame["command"] == "agent.spawn"]
    assert len(spawns) == 1, "exactly one agent.spawn frame is sent"
    assert is_loopback_model_endpoint(spawns[0]["payload"].get("api_base")), (
        "the frame carries the loopback api_base unchanged"
    )
    runs = expect.get("rows", {}).get("agent_runs", [])
    assert any(row.get("is_local") is True for row in runs), "the run is marked local"


def test_the_agent_cargo_target_is_recorded_without_the_recording_checkout() -> None:
    text = "".join(path.read_text() for path in sorted((CORPUS_DIR / "cases").glob("*.json")))
    targets = re.findall(r"cargo-target-v2/@project@/([^\"\\]+)", text)

    assert targets, "the corpus records an agent cargo target"
    assert set(targets) == {"<checkout>-agent"}, (
        "the checkout folder name and path hash are written as a placeholder"
    )


def test_every_definition_name_in_the_cases_is_synthetic() -> None:
    _manifest, cases = _committed()

    assert len(cases) >= MIN_CASES, f"the corpus holds at least {MIN_CASES} cases"
    offenders = [
        (case["id"], key, value)
        for case in cases
        for key, value in _strings_under(case, agents_launch_corpus.NAME_KEYS)
        if isinstance(value, str)
        and value != "default"
        and not value.startswith(agents_launch_corpus.SYNTHETIC_PREFIX)
    ]
    assert offenders == [], "every definition name a case carries is synthetic"


def test_recording_is_gated_and_reproduces_the_committed_expectations(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _manifest, committed = _committed()
    assert len(committed) >= MIN_CASES, f"the corpus holds at least {MIN_CASES} cases"
    copy_dir = tmp_path / "agents_launch"
    shutil.copytree(CORPUS_DIR, copy_dir)

    def files() -> dict[str, str]:
        return {path.name: path.read_text() for path in sorted((copy_dir / "cases").glob("*.json"))}

    before = files()

    monkeypatch.delenv("GOBBY_CORPUS_RECORD", raising=False)
    agents_launch_corpus.record_corpus(copy_dir)
    assert files() == before, "without the record flag the case files are untouched"

    for path in sorted((copy_dir / "cases").glob("*.json")):
        document = json.loads(path.read_text())
        for case in document["cases"]:
            case.pop("expect", None)
        agents_launch_corpus.write_document(path, document)
    monkeypatch.setenv("GOBBY_CORPUS_RECORD", "1")
    agents_launch_corpus.record_corpus(copy_dir)

    _copy_manifest, recorded = agents_launch_corpus.load_corpus(copy_dir)
    assert {case["id"]: case.get("expect") for case in recorded} == {
        case["id"]: case.get("expect") for case in committed
    }, "re-recording reproduces every committed expectation"


def test_manifest_declares_the_termination_kinds_and_cases() -> None:
    manifest, _cases = _committed()

    kinds = set(manifest.get("case_kinds", []))
    assert sorted(set(TERMINATION_KINDS) - kinds) == [], "every termination kind is declared"
    missing = sorted(set(TERMINATION_CASES) - set(manifest.get("required", {}).get("case", [])))
    assert missing == [], "the manifest lists every required termination case"


@pytest.mark.parametrize("case_id", sorted(TERMINATION_CASES))
def test_termination_case_replays_to_its_recording_and_sends_no_signal(
    case_id: str, signal_tripwires: Tripwires
) -> None:
    """The signal tripwires cover every test; this one also asserts it inside the body."""
    case = _case(case_id)

    assert case is not None, f"the corpus has no case {case_id}"
    assert case.get("kind") == TERMINATION_CASES[case_id].kind, "the case has its required kind"
    assert "expect" in case, "the case carries its recorded output"
    assert agents_launch_corpus.replay_case(case) == case["expect"], "replay equals recording"
    assert signal_tripwires.reached == [], "no case signals a process"


@pytest.mark.parametrize("case_id", sorted(TERMINATION_CASES))
def test_termination_case_runs_under_the_launcher_guard(
    case_id: str, monkeypatch: pytest.MonkeyPatch, tripwires: Tripwires
) -> None:
    case = _case(case_id)
    assert case is not None, f"the corpus has no case {case_id}"
    target, attribute = seam_target(TERMINATION_CASES[case_id].seam)
    monkeypatch.setattr(target, attribute, _launch)

    with pytest.raises(LaunchGuardViolation, match="subprocess.run"):
        agents_launch_corpus.replay_case(case)
    assert tripwires.reached == [], "the guarded launch never reached the entry point"


@pytest.mark.parametrize("case_id", sorted(TERMINATION_CASES))
def test_termination_case_changes_outcome_when_its_seam_is_broken(
    case_id: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    case = _case(case_id)
    assert case is not None, f"the corpus has no case {case_id}"
    target, attribute = seam_target(TERMINATION_CASES[case_id].seam)
    monkeypatch.setattr(target, attribute, _broken)

    assert _outcome(case) != case.get("expect"), "breaking the seam changes the outcome"


@pytest.mark.parametrize("case_id", sorted(UNREACHED_SEAMS))
def test_early_return_case_never_reaches_the_seam_past_its_branch(
    case_id: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    case = _case(case_id)
    assert case is not None, f"the corpus has no case {case_id}"
    target, attribute = seam_target(UNREACHED_SEAMS[case_id])
    monkeypatch.setattr(target, attribute, _broken)

    assert _outcome(case) == case.get("expect"), "the case returns before the later seam"


@pytest.mark.parametrize("case_id", sorted(CAPTURE_BARRIER_CODES))
def test_capture_barrier_refusal_is_recorded_with_no_kill_and_no_delivery(case_id: str) -> None:
    expect = _expect(case_id)

    result = expect.get("result") or {}
    assert result.get("success") is False, "the capture barrier refuses the termination"
    assert result.get("error_code") == CAPTURE_BARRIER_CODES[case_id], "the refusal has its code"
    assert result.get("kill_outcome") is None, "a refused termination reports no kill outcome"
    assert _calls_named(expect, KILL_METHOD) == [], "the terminal is never killed"
    assert _calls_named(expect, PARENT_DELIVERY_METHOD) == [], "no parent delivery is made"


@pytest.mark.parametrize(
    "case_id",
    sorted(case_id for case_id, req in TERMINATION_CASES.items() if req.kind == "local_terminate"),
)
def test_local_termination_stores_the_capture_right_before_each_kill(case_id: str) -> None:
    expect = _expect(case_id)

    methods = [call.get("method") for call in expect.get("calls", [])]
    kills = [index for index, method in enumerate(methods) if method == KILL_METHOD]
    assert kills, "the case kills the terminal"
    before = [methods[index - 1] if index else None for index in kills]
    assert before == [CAPTURE_WRITE_METHOD] * len(kills), "each kill follows a capture write"
    stored = [
        call.get("args", [None, None])[1] for call in _calls_named(expect, CAPTURE_WRITE_METHOD)
    ]
    assert stored == [True] * len(kills), "each capture write before a kill stores the capture"


def test_retried_interrupted_stop_has_one_terminal_outcome_and_one_parent_delivery() -> None:
    expect = _expect(RETRIED_STOP_CASE)

    attempts = (expect.get("result") or {}).get("attempts", [])
    assert len(attempts) == 2, "the case records the interrupted stop and its retry"
    assert attempts[0].get("success") is not True, "the first stop is interrupted"
    assert attempts[1].get("success") is True, "the retried stop succeeds"
    transitions = _calls_named(expect, TERMINAL_TRANSITION_METHOD)
    assert len(transitions) == 1, "the run reaches exactly one terminal outcome"
    deliveries = _calls_named(expect, PARENT_DELIVERY_METHOD)
    assert len(deliveries) == 1, "the parent receives exactly one delivery"
    runs = expect.get("rows", {}).get("agent_runs", [])
    assert [row.get("status") for row in runs] == ["cancelled"], "the run ends cancelled"


@pytest.mark.parametrize("case_id", sorted(REMOTE_CANCEL_RESULTS))
def test_remote_cancel_records_one_frame_and_its_result(case_id: str) -> None:
    expect = _expect(case_id)

    success, error_code = REMOTE_CANCEL_RESULTS[case_id]
    result = expect.get("result") or {}
    assert result.get("success") is success, "the cancel records its outcome"
    assert result.get("error_code") == error_code, "the cancel records its result code"
    assert len(_sent(expect, "agent.cancel")) == 1, "exactly one agent.cancel frame is sent"


@pytest.mark.parametrize("case_id", sorted(REMOTE_STOP_FLAGS))
def test_remote_stop_escalates_term_then_kill_after_one_grace_sleep(case_id: str) -> None:
    expect = _expect(case_id)

    cancels = _sent(expect, "agent.cancel")
    assert [frame["payload"].get("signal") for frame in cancels] == ["TERM", "KILL"], (
        "the stop escalates from TERM to KILL"
    )
    assert all(frame["payload"].get("close_terminal") is True for frame in cancels), (
        "both frames close the terminal"
    )
    assert len(_calls_named(expect, SLEEP_METHOD)) == 1, "one grace sleep separates the frames"
    assert (expect.get("result") or {}).get("stopped") is REMOTE_STOP_FLAGS[case_id], (
        "the reported pane is marked stopped only when the node stopped the run"
    )


@pytest.mark.parametrize("case_id", sorted(TERMINATE_VERDICTS))
def test_node_terminate_post_records_its_verdict(case_id: str) -> None:
    expect = _expect(case_id)

    assert expect.get("result") == TERMINATE_VERDICTS[case_id], "the hub answers its verdict"


@pytest.mark.parametrize("case_id", sorted(LIVE_OUTPUT_REASONS))
def test_unavailable_live_output_records_its_reason(case_id: str) -> None:
    expect = _expect(case_id)

    live = (expect.get("result") or {}).get("live_output") or {}
    assert live.get("available") is False, "the live output is unavailable"
    assert live.get("reason") == LIVE_OUTPUT_REASONS[case_id], "the live output has its reason"


def test_wait_for_output_match_records_its_excerpt() -> None:
    expect = _expect("wait-output-matched")

    result = expect.get("result") or {}
    assert result.get("success") is True, "a match is a successful wait"
    assert result.get("matched") is True, "the wait records the match"
    assert result.get("excerpt"), "the match carries its bounded excerpt"


@pytest.mark.parametrize("case_id", sorted(WAIT_REASONS))
def test_unmatched_wait_for_output_records_its_reason(case_id: str) -> None:
    expect = _expect(case_id)

    result = expect.get("result") or {}
    assert result.get("success") is True, "an unmatched wait still succeeds"
    assert result.get("matched") is False, "the wait records no match"
    assert result.get("reason") == WAIT_REASONS[case_id], "the wait records its reason"


@pytest.mark.parametrize("case_id", sorted(WAIT_ERRORS))
def test_refused_wait_for_output_records_its_error_code(case_id: str) -> None:
    expect = _expect(case_id)

    result = expect.get("result") or {}
    assert result.get("success") is False, "the wait is refused"
    assert result.get("error") == WAIT_ERRORS[case_id], "the refusal has its error code"


@pytest.mark.parametrize("case_id", sorted(IDLE_VERDICTS))
def test_remote_idle_verdict_sends_its_node_commands(case_id: str) -> None:
    expect = _expect(case_id)

    writes, signals = IDLE_VERDICTS[case_id]
    texts = [
        frame for frame in _sent(expect, "terminal.write") if frame["payload"].get("kind") == "text"
    ]
    assert len(texts) == writes, "the verdict sends its reprompt writes to the node"
    cancels = [frame["payload"].get("signal") for frame in _sent(expect, "agent.cancel")]
    assert cancels == signals, "the verdict sends its cancel signals to the node"


def test_health_pass_calls_the_remote_reconciler_once() -> None:
    expect = _expect("health-pass-calls-remote-reconciler")

    assert len(_calls_named(expect, RECONCILE_METHOD)) == 1, "the health pass reconciles once"
