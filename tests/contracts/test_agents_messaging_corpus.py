"""Agents messaging vector family: manifest, loader, required cases, replay and broken paths.

The committed corpus is read through ``agents_messaging_corpus``. The required case ids, the
case kinds and their step ops are constants in this file. The session statuses and composer
states each kind must cover are read from the production modules; the outcome codes are built
from production constants where a module exports them and are written here as literals
where production spells the code inline. Either way, editing the committed JSON cannot relax
them. Every check that walks the corpus first asserts that each required case is present.

A case must change outcome when the production path it exercises is broken. The path is
derived here from the case's kind (and, for delivery and team cases, its final step), never
read from the case: the mailbox persist or wake hand-off, the session read the wake
dispatcher's state gate runs on, the hub's node pane store, the native batch send, the
turn-end replay run, or the team tool's production call. ``replay_case`` builds fresh
mailbox, dispatcher, coordinator and tool objects on every call, so a patched attribute is the
one the replay runs.
"""

from __future__ import annotations

import copy
import json
import re
from collections.abc import Callable, Iterator, Mapping
from pathlib import Path
from typing import Any, NoReturn, get_args

import pytest

from gobby.agents.idle_detector import ComposerState
from gobby.events import wake_batch
from gobby.events.live_wake import (
    COMPOSER_OCCUPIED,
    COMPOSER_UNCONFIRMED,
    NOT_LIVE_WAKE_SKIPS,
    PANE_FOCUSED,
    TARGET_UNCONFIRMED,
)
from gobby.events.wake import WakeDispatcher
from gobby.events.wake_recovery import WakeReplayCoordinator
from gobby.events.wake_target import NODE_TERMINAL_WITHHELD
from gobby.hub.remote_pane import RemotePaneStore
from gobby.mcp_proxy.tools import runbook_seat_tools
from gobby.mcp_proxy.tools.tasks import _team_progress
from gobby.sessions import mailbox
from gobby.sessions.mailbox import DELIVERABLE_SESSION_STATUSES, MESSAGE_TARGETS, MailboxService
from gobby.storage.sessions import PROTECTED_SESSION_STATUSES, SessionManager
from gobby.storage.sessions._constants import TURN_ENDED_SESSION_STATUSES
from gobby.storage.team_records import ADMISSION_STEP
from tests.contracts import agents_messaging_corpus

CORPUS_DIR = Path(__file__).resolve().parent / "agents_messaging"
SCHEMA_VERSION = 1
CASE_KINDS = ("delivery", "wake", "composer", "node", "batch", "replay", "team")
KIND_OPS: dict[str, tuple[str, ...]] = {
    "delivery": ("send", "send_message", "send_daemon_notice", "wake_committed"),
    "wake": ("dispatch_live_wake", "run_composer_retry"),
    "composer": ("dispatch_live_wake", "release_focus_hold"),
    "node": ("dispatch_live_wake",),
    "batch": ("dispatch_live_wakes",),
    "replay": ("on_status_transition", "open", "request_replay", "close"),
    "team": ("admit_team", "get_team", "check_runbook_seats"),
}
SEED_OPS = (
    "seed_session",
    "set_session_status",
    "seed_terminal",
    "seed_agent_run",
    "seed_message",
    "mark_read",
    "set_variable",
    "report_composer",
    "report_pane",
    "set_focus",
    "set_foreground",
    "advance_clock",
    "start_team_execution",
    "close_task",
)
# The production attribute a case of each kind runs through.
KIND_SEAMS: dict[str, tuple[object, str]] = {
    "wake": (SessionManager, "get"),
    "composer": (SessionManager, "get"),
    "node": (RemotePaneStore, "get"),
    "batch": (wake_batch, "_send_native"),
    "replay": (WakeReplayCoordinator, "_run_replay"),
}
# Delivery and team cases break the production call behind their final step.
OP_SEAMS: dict[str, dict[str, tuple[object, str]]] = {
    "delivery": {
        "send": (MailboxService, "persist"),
        "send_message": (MailboxService, "persist"),
        "send_daemon_notice": (MailboxService, "persist"),
        "wake_committed": (mailbox, "dispatch_mailbox_wakes"),
    },
    "team": {
        "admit_team": (runbook_seat_tools, "admit_team"),
        "check_runbook_seats": (runbook_seat_tools, "check_runbook_seats"),
        "get_team": (_team_progress, "_resolve_team"),
    },
}
REQUIRED_CASES: dict[str, str] = {
    "delivery_direct_send_wakes_idle_and_waiting_sessions": "delivery",
    "delivery_direct_send_queued_for_protected_sessions": "delivery",
    "delivery_send_to_expired_session_stays_queued": "delivery",
    "delivery_wake_false_stays_queued": "delivery",
    "delivery_project_fanout_default_queued_and_explicit_wake": "delivery",
    "delivery_global_send_reaches_live_sessions_across_projects": "delivery",
    "delivery_parent_and_agent_targets": "delivery",
    "delivery_wake_dispatch_failure_keeps_committed_rows": "delivery",
    "delivery_status_for_one_and_two_declined_recipients": "delivery",
    "delivery_daemon_notice_and_committed_row_wake": "delivery",
    "wake_active_session_waits_for_next_call": "wake",
    "wake_protected_statuses_refused_without_write": "wake",
    "wake_awaiting_handoff_continuation": "wake",
    "wake_expired_not_live_and_missing_sessions": "wake",
    "wake_mailbox_read_and_debounce_window": "wake",
    "wake_without_terminal_sdk_resumer_or_no_channel": "wake",
    "wake_web_chat_registry_success_and_failures": "wake",
    "wake_terminal_write_sequence_and_declines": "wake",
    "wake_composer_retry_backoff_to_cap": "wake",
    "composer_empty_types_the_wake": "composer",
    "composer_draft_withholds_the_wake": "composer",
    "composer_stranded_wake_submits_enter_only": "composer",
    "composer_unconfirmed_reads_withhold": "composer",
    "composer_focus_hold_and_release": "composer",
    "composer_foreground_target_refusals": "composer",
    "composer_blocked_ledger_raises_attention_item": "composer",
    "node_terminal_empty_report_withheld_without_frames": "node",
    "node_terminal_draft_report_occupied": "node",
    "node_terminal_unknown_missing_or_stopped_report_unconfirmed": "node",
    "node_terminal_ignores_ledger_draft_and_foreign_reports": "node",
    "batch_wakes_native_recipients_in_one_call": "batch",
    "batch_keeps_active_occupied_and_focused_out": "batch",
    "batch_missing_result_sender_failure_and_node_recipient": "batch",
    "replay_on_turn_end_statuses_only": "replay",
    "replay_pending_before_open_and_close_keeps_intent": "replay",
    "replay_dispatches_once_per_session_including_fanout": "replay",
    "team_admit_from_running_admit_step_and_readmit": "team",
    "team_admit_refusals": "team",
    "team_get_binding_and_its_errors": "team",
    "team_check_runbook_seats_snapshot": "team",
}
DIVERGENCE_CASE = "delivery_status_for_one_and_two_declined_recipients"
WAKE_OUTCOMES = frozenset(
    {f"session_{status}" for status in PROTECTED_SESSION_STATUSES}
    | NOT_LIVE_WAKE_SKIPS
    | {
        "session_active",
        "session_not_found",
        "mailbox_read",
        "debounced",
        "no_live_wake_channel",
        "no_live_web_chat_session",
        "web_chat_wake_failed",
        "terminal_wake_failed",
    }
)
WAKE_METHODS = frozenset({"terminal", "web_chat", "sdk"})
COMPOSER_OUTCOMES = frozenset(
    {COMPOSER_OCCUPIED, COMPOSER_UNCONFIRMED, PANE_FOCUSED, TARGET_UNCONFIRMED}
    | {"send_keys_target_bare_shell"}
)
COMPOSER_STATES = frozenset(get_args(ComposerState))
# Only the keystroke ledger reads a held composer; a node reports what its pane shows.
NODE_STATES = COMPOSER_STATES - {"held"}
NODE_OUTCOMES = frozenset({NODE_TERMINAL_WITHHELD, COMPOSER_OCCUPIED, COMPOSER_UNCONFIRMED})
BATCH_OUTCOMES = frozenset(
    {"native_wake_result_missing", "native_wake_batch_failed", NODE_TERMINAL_WITHHELD}
)
TEAM_OUTCOMES = frozenset(
    {
        "team_caller_invalid",
        "team_tab_invalid",
        "team_task_closed",
        "team_not_found",
        "session_required",
        "team_required",
    }
)
DELIVERY_STATUSES = frozenset(PROTECTED_SESSION_STATUSES | {"idle", "waiting", "expired"})
WAIT_OP_PREFIX = "wait_for_"
# What every non-seed step records besides its return or its raised error.
METHOD_STEP_KEYS = ("calls", "db", "logs")
OUTCOME_KEYS = ("result", "raised")
OUTCOME_FIELDS = ("skipped", "error_code", "decline_reason")
IDENTITY_KEYS = (
    "external_id",
    "terminal_id",
    "run_id",
    "project",
    "machine_id",
    "team_id",
    "definition",
)
SYNTHETIC_PREFIX = "synthetic-"
_UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}", re.IGNORECASE)
# Text no recorded outcome contains, so a stubbed path cannot pass as recorded output.
BROKEN_PATH = "corpus reach check: production path broken"


class _PathBrokenError(BaseException):
    """Raised by a production path the reach checks have stubbed out.

    It derives from ``BaseException`` so no ``except Exception`` in the mailbox, the wake
    dispatcher, the team tools or the recorder can swallow it and hide that the stubbed path
    ran.
    """


def _broken(*_args: object, **_kwargs: object) -> NoReturn:
    raise _PathBrokenError(BROKEN_PATH)


def _outcome(case: dict[str, Any]) -> object:
    try:
        return agents_messaging_corpus.replay_case(copy.deepcopy(case))
    except _PathBrokenError as error:
        return {"broken": str(error)}
    except BaseExceptionGroup as group:
        # Batch wakes and fanout run under task groups, which wrap the stubbed path's error.
        if group.subgroup(_PathBrokenError) is None:
            raise
        return {"broken": BROKEN_PATH}


def _committed_cases() -> dict[str, dict[str, Any]]:
    _, cases = agents_messaging_corpus.load_corpus(CORPUS_DIR)
    return {str(case["id"]): case for case in cases}


def _manifest() -> dict[str, Any]:
    manifest, _ = agents_messaging_corpus.load_corpus(CORPUS_DIR)
    return manifest


def _required_case(case_id: str) -> dict[str, Any]:
    case = _committed_cases().get(case_id)
    assert case is not None, f"required case {case_id} is recorded in the corpus"
    return case


def _required_cases(kind: str | None = None) -> list[dict[str, Any]]:
    cases = _committed_cases()
    missing = sorted(set(REQUIRED_CASES) - set(cases))
    assert not missing, f"required cases missing from the corpus: {missing}"
    return [
        cases[case_id]
        for case_id, case_kind in REQUIRED_CASES.items()
        if kind is None or case_kind == kind
    ]


def _method_steps(case: Mapping[str, Any]) -> Iterator[tuple[dict[str, Any], dict[str, Any]]]:
    """Yield ``(step, recorded entry)`` for each production call in a recorded case."""
    entries = case.get("expect", {}).get("steps", [])
    for step, entry in zip(case.get("steps", []), entries, strict=False):
        if step.get("op") not in SEED_OPS:
            yield step, entry


def _seed_steps(case: Mapping[str, Any], op: str) -> Iterator[dict[str, Any]]:
    for step in case.get("steps", []):
        if step.get("op") == op:
            yield step


def _results(entry: Mapping[str, Any]) -> list[Mapping[str, Any]]:
    """The recorded result of one call as a list of mappings (a batch returns a list)."""
    result = entry.get("result")
    if isinstance(result, Mapping):
        nested = result.get("wake_results")
        return [result, *(item for item in nested or [] if isinstance(item, Mapping))]
    if isinstance(result, list):
        return [item for item in result if isinstance(item, Mapping)]
    return []


def _outcome_codes(cases: list[dict[str, Any]]) -> set[str]:
    codes: set[str] = set()
    for case in cases:
        for _step, entry in _method_steps(case):
            for result in _results(entry):
                codes.update(str(result[field]) for field in OUTCOME_FIELDS if result.get(field))
    return codes


def _calls(case: Mapping[str, Any], collaborator: str) -> list[Mapping[str, Any]]:
    return [
        call
        for _step, entry in _method_steps(case)
        for call in entry.get("calls", [])
        if isinstance(call, Mapping) and call.get("collaborator") == collaborator
    ]


def _seam(case: Mapping[str, Any]) -> tuple[object, str]:
    kind = str(case.get("kind"))
    if kind in KIND_SEAMS:
        return KIND_SEAMS[kind]
    steps = case.get("steps", [])
    assert steps, f"{case.get('id')}: a case names at least one step"
    final = str(steps[-1].get("op"))
    seams = OP_SEAMS.get(kind, {})
    assert final in seams, f"{case.get('id')}: final step {final} is a {kind} call"
    return seams[final]


def _base_case() -> dict[str, Any]:
    return {
        "id": "synthetic-base-case",
        "kind": "wake",
        "provenance": "synthetic",
        "session": {"external_id": "synthetic-session", "source": "codex", "status": "idle"},
        "steps": [{"op": "dispatch_live_wake"}],
    }


def _write_corpus(
    root: Path, cases: list[dict[str, Any]], manifest: dict[str, Any] | None = None
) -> Path:
    corpus = root / "agents_messaging"
    (corpus / "cases").mkdir(parents=True)
    if manifest is None:
        manifest = json.loads((CORPUS_DIR / "manifest.json").read_text())
    (corpus / "manifest.json").write_text(json.dumps(manifest))
    (corpus / "cases" / "base.json").write_text(json.dumps({"cases": cases}))
    return corpus


def _with_step(case: dict[str, Any], **changes: Any) -> dict[str, Any]:
    case["steps"] = [{**case["steps"][0], **changes}]
    return case


OFFENDERS: dict[str, tuple[Callable[[dict[str, Any]], list[dict[str, Any]]], str]] = {
    "unknown_kind": (lambda case: [{**case, "kind": "synthetic-kind"}], "unknown case kind"),
    "unknown_op": (lambda case: [_with_step(case, op="synthetic-op")], "unknown step op"),
    "op_of_another_kind": (lambda case: [_with_step(case, op="admit_team")], "unknown step op"),
    "wait_op": (
        lambda case: [_with_step(case, op="wait_for_coordination")],
        "agents_completion",
    ),
    "unknown_collaborator": (
        lambda case: [{**case, "failure": {"collaborator": "synthetic-store", "method": "get"}}],
        "unknown collaborator",
    ),
    "non_synthetic_identity": (
        lambda case: [{**case, "session": {**case["session"], "external_id": "plain-session"}}],
        SYNTHETIC_PREFIX,
    ),
    "recorded_provenance": (lambda case: [{**case, "provenance": "recorded"}], "provenance"),
    "duplicate_id": (lambda case: [case, copy.deepcopy(case)], "duplicate case id"),
}


def test_manifest_declares_the_agents_messaging_family() -> None:
    manifest = _manifest()
    assert manifest.get("schema_version") == SCHEMA_VERSION, "the manifest's schema version"
    assert manifest.get("layer") == "agents_messaging", "the manifest names its layer"
    assert tuple(manifest.get("case_kinds", ())) == CASE_KINDS, "the manifest's case kinds"


def test_manifest_names_every_step_op_per_kind_and_every_seed() -> None:
    ops = _manifest().get("step_ops", {})
    for kind, kind_ops in KIND_OPS.items():
        assert tuple(ops.get(kind, ())) == kind_ops, f"the {kind} step ops"
    assert tuple(ops.get("seed", ())) == SEED_OPS, "every seed step"
    named = [op for values in ops.values() for op in values if op.startswith(WAIT_OP_PREFIX)]
    assert not named, f"wait ops this family must not record: {named}"


def test_manifest_team_pipeline_is_synthetic_and_starts_at_admission() -> None:
    pipeline = _manifest().get("team_pipeline", {})
    assert str(pipeline.get("name", "")).startswith(SYNTHETIC_PREFIX), "a synthetic pipeline"
    steps = list(pipeline.get("steps", []))
    assert steps[:1] == [ADMISSION_STEP], "the team pipeline's first step admits the team"
    seats = [step for step in steps[1:] if not step.startswith(SYNTHETIC_PREFIX)]
    assert steps[1:] and not seats, f"team seat steps that are not synthetic: {seats}"


def test_manifest_references_waits_and_turn_lifecycle_elsewhere() -> None:
    references = _manifest().get("references", {})
    assert references.get("coordination_waits") == "agents_completion", "coordination waits"
    assert references.get("completion_waits") == "agents_completion", "completion waits"
    assert references.get("turn_lifecycle") == "turn_attention", "the turn lifecycle"


def test_loader_accepts_a_synthetic_case_without_a_recording(tmp_path: Path) -> None:
    corpus = _write_corpus(tmp_path, [_base_case()])
    _, cases = agents_messaging_corpus.load_corpus(corpus)
    assert [case["id"] for case in cases] == ["synthetic-base-case"], "the base case loads"


@pytest.mark.parametrize("offender", sorted(OFFENDERS))
def test_loader_refuses_a_malformed_case(tmp_path: Path, offender: str) -> None:
    mutate, message = OFFENDERS[offender]
    corpus = _write_corpus(tmp_path, mutate(_base_case()))
    with pytest.raises(ValueError, match=re.escape(message)):
        agents_messaging_corpus.load_corpus(corpus)


def test_loader_refuses_a_stale_schema_version(tmp_path: Path) -> None:
    manifest = json.loads((CORPUS_DIR / "manifest.json").read_text())
    corpus = _write_corpus(tmp_path, [_base_case()], {**manifest, "schema_version": 0})
    with pytest.raises(ValueError, match="schema_version"):
        agents_messaging_corpus.load_corpus(corpus)


def test_corpus_holds_every_required_case() -> None:
    cases = _committed_cases()
    missing = sorted(set(REQUIRED_CASES) - set(cases))
    assert not missing, f"required cases missing from the corpus: {missing}"
    wrong_kind = sorted(
        case_id for case_id, kind in REQUIRED_CASES.items() if cases[case_id].get("kind") != kind
    )
    assert not wrong_kind, f"required cases recorded under another kind: {wrong_kind}"


def test_rerecord_committed_corpus() -> None:
    """Re-record the committed expect blocks from Python when GOBBY_CORPUS_RECORD=1."""
    agents_messaging_corpus.record_corpus(CORPUS_DIR)
    unrecorded = [case["id"] for case in _required_cases() if not case.get("expect")]
    assert not unrecorded, f"required cases without a recording: {unrecorded}"


@pytest.mark.parametrize("case_id", sorted(REQUIRED_CASES))
def test_case_replays_to_its_recording(case_id: str) -> None:
    case = _required_case(case_id)
    assert case.get("expect"), f"{case_id} carries a recording"
    assert agents_messaging_corpus.replay_case(copy.deepcopy(case)) == case["expect"], (
        f"{case_id} replays to its recording"
    )


@pytest.mark.parametrize("case_id", sorted(REQUIRED_CASES))
def test_case_changes_outcome_when_its_seam_is_broken(
    monkeypatch: pytest.MonkeyPatch, case_id: str
) -> None:
    case = _required_case(case_id)
    assert case.get("expect"), f"{case_id} carries a recording"
    assert _outcome(case) == case["expect"], f"{case_id} replays healthy before the break"
    owner, attribute = _seam(case)
    assert hasattr(owner, attribute), f"{case_id}: {attribute} is a production attribute"
    monkeypatch.setattr(owner, attribute, _broken)
    assert _outcome(case) != case["expect"], f"{case_id} changes when {attribute} is broken"


def _retry_scheduling_cases() -> list[dict[str, Any]]:
    return [
        case
        for case in _required_cases()
        if any(
            call.get("method") == "schedule_composer_retry"
            for call in _calls(case, "wake_dispatcher")
        )
    ]


def _dispatcher_calls(case: Mapping[str, Any], method: str) -> list[Mapping[str, Any]]:
    return [call for call in _calls(case, "wake_dispatcher") if call.get("method") == method]


def test_withheld_wakes_record_created_and_already_pending_retries() -> None:
    cases = _retry_scheduling_cases()
    assert cases, "a recorded withheld wake schedules a composer retry"
    pending = {
        bool(call.get("kwargs", {}).get("retry_pending"))
        for case in cases
        for call in _dispatcher_calls(case, "schedule_composer_retry")
    }
    assert pending == {False, True}, "a first retry is created and a later one is coalesced"
    for case in cases:
        created = [
            call
            for call in _dispatcher_calls(case, "schedule_composer_retry")
            if not call.get("kwargs", {}).get("retry_pending")
        ]
        waits = _dispatcher_calls(case, "composer_retry_wait")
        assert len(waits) >= len(created), f"{case['id']}: each created retry reaches its wait"


def test_retry_cases_change_outcome_when_the_retry_scheduler_does_nothing(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    cases = _retry_scheduling_cases()
    assert cases, "a recorded withheld wake schedules a composer retry"
    monkeypatch.setattr(WakeDispatcher, "_schedule_composer_retry", lambda *_args: None)
    unchanged = [case["id"] for case in cases if _outcome(case) == case["expect"]]
    assert not unchanged, f"cases that ignore a dropped retry task: {unchanged}"


def test_method_steps_record_calls_db_logs_and_return() -> None:
    problems: list[str] = []
    for case in _required_cases():
        entries = case.get("expect", {}).get("steps", [])
        if len(entries) != len(case.get("steps", [])):
            problems.append(f"{case['id']}: one recorded entry per step")
            continue
        for index, (step, entry) in enumerate(_method_steps(case)):
            op = step.get("op")
            missing = [key for key in METHOD_STEP_KEYS if key not in entry]
            outcomes = [key for key in OUTCOME_KEYS if key in entry]
            if entry.get("op") != op or missing or len(outcomes) != 1:
                problems.append(f"{case['id']} step {index} ({op}): missing {missing}")
    assert not problems, f"production steps without their recorded deltas: {problems}"


def test_every_kind_runs_each_of_its_operations() -> None:
    missing: list[str] = []
    for kind, kind_ops in KIND_OPS.items():
        ran = {
            str(step.get("op")) for case in _required_cases(kind) for step, _ in _method_steps(case)
        }
        missing.extend(f"{kind}.{op}" for op in kind_ops if op not in ran)
    assert not missing, f"operations no case runs: {missing}"


def test_delivery_cases_cover_every_target_wake_value_and_status() -> None:
    cases = _required_cases("delivery")
    sends = [
        step
        for case in cases
        for step, _ in _method_steps(case)
        if step.get("op") in {"send", "send_message"}
    ]
    targets = {step.get("target") for step in sends}
    assert sorted(set(MESSAGE_TARGETS) - targets) == [], "every message target is sent to"
    assert {None, True, False} <= {step.get("wake") for step in sends}, "each wake value"
    statuses = {
        str(step.get("status"))
        for case in cases
        for op in ("seed_session", "set_session_status")
        for step in _seed_steps(case, op)
    } | {str(case.get("session", {}).get("status")) for case in cases if case.get("session")}
    assert sorted(DELIVERY_STATUSES - statuses) == [], "queued delivery to each session status"
    rows = [
        entry.get("db", {}).get("inter_session_messages")
        for case in cases
        for _, entry in _method_steps(case)
    ]
    assert any(rows), "delivery steps record their committed message rows"


def test_delivery_status_recorded_for_one_and_two_recipients() -> None:
    case = _required_case(DIVERGENCE_CASE)
    counts: list[int] = []
    for step, entry in _method_steps(case):
        result = entry.get("result", {})
        assert step.get("op") == "send_message", f"{DIVERGENCE_CASE} sends through the tool"
        assert "delivery_status" in result, f"{DIVERGENCE_CASE} records each delivery status"
        counts.append(int(result.get("recipient_count", 0)))
    assert 1 in counts and any(count >= 2 for count in counts), (
        "one send to a single recipient and one to two or more"
    )


def test_wake_cases_record_every_state_outcome_and_channel() -> None:
    cases = _required_cases("wake")
    codes = _outcome_codes(cases)
    assert sorted(WAKE_OUTCOMES - codes) == [], "every wake outcome is recorded"
    methods = {
        str(result.get("method"))
        for case in cases
        for _, entry in _method_steps(case)
        for result in _results(entry)
        if result.get("delivered") is True
    }
    assert sorted(WAKE_METHODS - methods) == [], "a delivered wake on each channel"
    statuses = {str(case.get("session", {}).get("status")) for case in cases if case.get("session")}
    statuses |= {
        str(s.get("status")) for case in cases for s in _seed_steps(case, "set_session_status")
    }
    assert sorted(set(DELIVERABLE_SESSION_STATUSES) - statuses) == [], "each live session status"
    assert any(_calls(case, "terminal_runtime") for case in cases), "a recorded terminal write"


def test_composer_cases_read_every_composer_state_and_record_each_refusal() -> None:
    cases = _required_cases("composer")
    states = {str(s.get("state")) for case in cases for s in _seed_steps(case, "report_composer")}
    assert sorted(COMPOSER_STATES - states) == [], "every composer state is read"
    assert sorted(COMPOSER_OUTCOMES - _outcome_codes(cases)) == [], "every composer refusal"
    delivered = [
        result
        for case in cases
        for _, entry in _method_steps(case)
        for result in _results(entry)
        if result.get("delivered") is True
    ]
    assert delivered, "an empty composer takes the typed wake"
    assert any(_calls(case, "attention_store") for case in cases), "a blocked composer item"


def test_node_cases_cover_reported_states_and_send_no_frame() -> None:
    cases = _required_cases("node")
    states = {
        str(step.get("composer")) for case in cases for step in _seed_steps(case, "report_pane")
    }
    assert sorted(NODE_STATES - states) == [], "every state a node reports"
    assert sorted(NODE_OUTCOMES - _outcome_codes(cases)) == [], "every node terminal outcome"
    framed = [case["id"] for case in cases if case.get("expect", {}).get("frames", None) != []]
    assert not framed, f"node cases that do not record an empty frame log: {framed}"
    typed = [case["id"] for case in cases if _calls(case, "terminal_runtime")]
    assert not typed, f"node cases that typed into a local terminal: {typed}"


def test_batch_cases_record_one_sender_call_and_each_failure() -> None:
    cases = _required_cases("batch")
    assert sorted(BATCH_OUTCOMES - _outcome_codes(cases)) == [], "every batch outcome"
    problems: list[str] = []
    for case in cases:
        for step, entry in _method_steps(case):
            senders = [
                call
                for call in entry.get("calls", [])
                if isinstance(call, Mapping) and call.get("collaborator") == "native_batch_sender"
            ]
            if len(senders) != 1 or len(_results(entry)) != len(step.get("sessions", [])):
                problems.append(str(case["id"]))
    assert not problems, f"batch steps without one sender call and one result each: {problems}"


def test_replay_cases_cover_turn_end_statuses_and_dispatch() -> None:
    cases = _required_cases("replay")
    statuses = {
        str(step.get("status"))
        for case in cases
        for step, _ in _method_steps(case)
        if step.get("op") == "on_status_transition"
    }
    assert sorted(TURN_ENDED_SESSION_STATUSES - statuses) == [], "each turn-end status"
    assert statuses - TURN_ENDED_SESSION_STATUSES, "a status that schedules no replay"
    assert any(_calls(case, "wake_dispatcher") for case in cases), "a replayed wake dispatch"


def test_team_cases_record_admission_and_each_refusal() -> None:
    cases = _required_cases("team")
    assert sorted(TEAM_OUTCOMES - _outcome_codes(cases)) == [], "every team refusal"
    admitted = [
        entry.get("result", {})
        for case in cases
        for step, entry in _method_steps(case)
        if step.get("op") == "admit_team" and entry.get("result", {}).get("success") is True
    ]
    assert admitted, "a team admitted from a running admit step"


def _identities(value: object) -> Iterator[str]:
    if isinstance(value, Mapping):
        for key, item in value.items():
            if key in IDENTITY_KEYS and isinstance(item, str):
                yield item
            yield from _identities(item)
    elif isinstance(value, list):
        for item in value:
            yield from _identities(item)


def test_cases_name_only_synthetic_identities() -> None:
    named = [
        f"{case['id']}: {identity}"
        for case in _required_cases()
        for identity in _identities({key: value for key, value in case.items() if key != "expect"})
        if not identity.startswith(SYNTHETIC_PREFIX)
    ]
    assert not named, f"case identities that are not synthetic: {named}"


def test_recorded_expects_hold_no_raw_uuid() -> None:
    raw = [
        case["id"] for case in _required_cases() if _UUID.search(json.dumps(case.get("expect", {})))
    ]
    assert not raw, f"recordings that keep a generated id: {raw}"
