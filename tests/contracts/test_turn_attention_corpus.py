"""Turn and attention vector family: manifest, loader, required cases, replay and broken paths.

The committed corpus is read through ``turn_attention_corpus``. The required case ids, the case
kinds, the return reasons, the derived statuses and the lock-order barrier are constants in
this file, and the reducer operations are read from ``TurnLifecycleReducer`` itself, so editing
the committed JSON cannot relax them. Every check that walks the corpus first asserts that each
required case is present.

A case must change outcome when the production path it exercises is broken. The path is derived
here from the case's kind and its final step, never read from the case: the reducer method the
final step calls, the observer method behind the final observer call, or the reducer's locked
apply path for a lock-order case. ``replay_case`` builds fresh reducer and observer objects on
every call, so a patched class attribute is the one the replay runs.

The attention vectors (store transitions, published events, the roster, respond and the pane
fingerprint) are their own case kinds with their own required ids. Their broken path is the
production attribute behind the final step's op: the store's locked transition or snapshot,
the metadata store's set or clear, the roster entry assembly the roster route calls, the store
read every respond starts with, or the detector's pane fingerprint.
"""

from __future__ import annotations

import copy
import json
import re
from collections.abc import Callable, Iterator, Mapping
from pathlib import Path
from typing import Any, NoReturn

import pytest

from gobby.agents.attention_metadata import AttentionMetadataStore
from gobby.agents.prompt_detector import PromptDetector
from gobby.servers.routes import attention as attention_routes
from gobby.sessions.terminal_turn_observer import TerminalTurnObserver
from gobby.sessions.transcript_cursor import TranscriptObservationError
from gobby.sessions.turn_lifecycle import TurnLifecycleReducer
from gobby.storage.attention import AttentionStateManager
from tests.contracts import turn_attention_corpus, turn_attention_recorder
from tests.contracts.vector_support import CallLog

CORPUS_DIR = Path(__file__).resolve().parent / "turn_attention"
SCHEMA_VERSION = 1
CASE_KINDS = ("reducer", "lock_order", "observer")
# Every public reducer method, read from the class so a new mutation needs a case.
REDUCER_OPS = tuple(
    name
    for name, value in vars(TurnLifecycleReducer).items()
    if not name.startswith("_") and callable(value)
)
# The observer's synchronous entry points and the method each one runs under its lock.
OBSERVER_SEAMS = {
    "record_mediated_input": "_record_mediated_input",
    "observe_output": "_observe_output",
    "observe_run_output": "_observe_run_output",
    "clear_terminal": "clear_terminal",
    "clear_session": "clear_session",
}
SEED_OPS = (
    "set_session_status",
    "arm_coordination_wait",
    "write_queued_prompt",
    "seed_attention_row",
    "advance_clock",
)
LOCK_ORDER_SEAM = "_apply"
LOCK_ORDER_CASE = "lock_order_contender_waits_for_row_lock"
LOCK_ORDER_BARRIER = (
    "holder_locked_row",
    "contender_waiting_on_holder",
    "holder_committed",
    "contender_returned",
)
REQUIRED_CASES: dict[str, str] = {
    "begin_turn_opens_first_generation": "reducer",
    "begin_turn_replacement_fences_wait_and_keeps_latest_start": "reducer",
    "begin_turn_generation_fence_by_key_and_turn_state": "reducer",
    "begin_turn_on_paused_session_sets_active": "reducer",
    "reducer_calls_for_missing_session": "reducer",
    "reducer_calls_refused_for_terminal_sessions": "reducer",
    "wait_token_is_required": "reducer",
    "enter_wait_status_priority": "reducer",
    "enter_wait_repeated_and_resolved_tokens": "reducer",
    "enter_wait_after_terminal_turn": "reducer",
    "stale_generation_evidence_rejected": "reducer",
    "stale_provider_turn_evidence_rejected": "reducer",
    "resolve_wait_status_from_remaining_waits": "reducer",
    "resolve_wait_ambiguous_keeps_wait_resolving": "reducer",
    "resumed_work_clears_waits_then_repeats_as_duplicate": "reducer",
    "resumed_work_new_key_over_resolving_wait": "reducer",
    "resumed_work_tracks_open_tools": "reducer",
    "end_turn_unknown_then_completed": "reducer",
    "end_turn_with_armed_coordination_wait": "reducer",
    "end_turn_holds_paused_session": "reducer",
    "end_turn_coordination_read_failure_ends_idle": "reducer",
    "end_turn_keeps_attention_screen_namespace": "reducer",
    "provider_failure_blocks_after_retry_limit": "reducer",
    "provider_failure_blocks_at_once": "reducer",
    "provider_error_and_disposition_survive_non_completed_end": "reducer",
    "block_provider_failure_matches_current_failure_only": "reducer",
    "queued_prompt_adopted_by_resumed_work_and_end_turn": "reducer",
    "queued_prompt_fences_delayed_evidence": "reducer",
    "queued_prompt_observation_skipped_or_unreadable": "reducer",
    "get_reads_lifecycle_without_writing": "reducer",
    LOCK_ORDER_CASE: "lock_order",
    "observer_interrupt_key_then_matching_output": "observer",
    "observer_refused_write_and_intervening_input": "observer",
    "observer_stale_candidate_dropped": "observer",
    "observer_unsupported_provider_or_unbound_terminal": "observer",
    "observer_non_matching_output_keeps_candidate": "observer",
    "observer_candidate_expires_at_timeout": "observer",
    "observer_run_output_and_clear": "observer",
}
RETURN_REASONS = (
    "duplicate",
    "stale_generation",
    "stale_provider_turn",
    "session_terminal",
    "session_not_found",
)
DERIVED_STATUSES = (
    "active",
    "awaiting_input",
    "awaiting_approval",
    "awaiting_handoff",
    "idle",
    "waiting",
    "interrupted",
    "paused",
)
# What every reducer or observer call records besides its return or its raised error.
METHOD_STEP_KEYS = ("attention_row", "session", "calls", "logs")
OUTCOME_KEYS = ("result", "raised")
IDENTITY_KEYS = ("external_id", "terminal_id", "run_id", "project")
SYNTHETIC_PREFIX = "synthetic-"
_UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}", re.IGNORECASE)
# Text no recorded outcome contains, so a stubbed path cannot pass as recorded output.
BROKEN_PATH = "corpus reach check: production path broken"


class _PathBrokenError(BaseException):
    """Raised by a production path the reach checks have stubbed out.

    It derives from ``BaseException`` so no ``except Exception`` in the reducer, the observer
    or the recorder can swallow it and hide that the stubbed path ran.
    """


def _broken(*_args: object, **_kwargs: object) -> NoReturn:
    raise _PathBrokenError(BROKEN_PATH)


def _outcome(case: dict[str, Any]) -> object:
    try:
        return turn_attention_corpus.replay_case(copy.deepcopy(case))
    except _PathBrokenError as error:
        return {"broken": str(error)}


def _committed_cases() -> dict[str, dict[str, Any]]:
    _, cases = turn_attention_corpus.load_corpus(CORPUS_DIR)
    return {str(case["id"]): case for case in cases}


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


def _method_steps(case: Mapping[str, Any]) -> Iterator[tuple[str, dict[str, Any]]]:
    """Yield ``(op, recorded entry)`` for each reducer or observer call in a recorded case."""
    entries = case.get("expect", {}).get("steps", [])
    for step, entry in zip(case.get("steps", []), entries, strict=False):
        if step.get("op") not in SEED_OPS:
            yield str(step.get("op")), entry


def _seam(case: Mapping[str, Any]) -> tuple[type, str]:
    kind = case.get("kind")
    if kind == "lock_order":
        return TurnLifecycleReducer, LOCK_ORDER_SEAM
    steps = case.get("steps", [])
    assert steps, f"{case.get('id')}: a case names at least one step"
    final = str(steps[-1].get("op"))
    if kind == "reducer":
        assert final in REDUCER_OPS, f"{case.get('id')}: final step {final} is a reducer method"
        return TurnLifecycleReducer, final
    assert final in OBSERVER_SEAMS, f"{case.get('id')}: final step {final} is an observer call"
    return TerminalTurnObserver, OBSERVER_SEAMS[final]


def _base_case() -> dict[str, Any]:
    return {
        "id": "synthetic-base-case",
        "kind": "reducer",
        "provenance": "synthetic",
        "session": {"external_id": "synthetic-session", "source": "codex", "status": "idle"},
        "steps": [
            {
                "op": "begin_turn",
                "evidence": {
                    "source": "codex",
                    "provider_turn_key": "synthetic-turn-1",
                    "event_time": "2026-11-23T12:00:00+00:00",
                },
            }
        ],
    }


def _write_corpus(
    root: Path, cases: list[dict[str, Any]], manifest: dict[str, Any] | None = None
) -> Path:
    corpus = root / "turn_attention"
    (corpus / "cases").mkdir(parents=True)
    if manifest is None:
        manifest = json.loads((CORPUS_DIR / "manifest.json").read_text())
    (corpus / "manifest.json").write_text(json.dumps(manifest))
    (corpus / "cases" / "base.json").write_text(json.dumps({"cases": cases}))
    return corpus


def _with_step(case: dict[str, Any], **changes: Any) -> dict[str, Any]:
    case["steps"] = [{**case["steps"][0], **changes}]
    return case


def _without_event_time(case: dict[str, Any]) -> dict[str, Any]:
    evidence = dict(case["steps"][0]["evidence"])
    del evidence["event_time"]
    return _with_step(case, evidence=evidence)


OFFENDERS: dict[str, tuple[Callable[[dict[str, Any]], list[dict[str, Any]]], str]] = {
    "unknown_kind": (lambda case: [{**case, "kind": "synthetic-kind"}], "unknown case kind"),
    "unknown_op": (lambda case: [_with_step(case, op="synthetic-op")], "unknown step op"),
    "unknown_collaborator": (
        lambda case: [{**case, "failure": {"collaborator": "synthetic-store", "method": "get"}}],
        "unknown collaborator",
    ),
    "non_synthetic_identity": (
        lambda case: [{**case, "session": {**case["session"], "external_id": "plain-session"}}],
        SYNTHETIC_PREFIX,
    ),
    "recorded_provenance": (
        lambda case: [{**case, "provenance": "recorded"}],
        "provenance",
    ),
    "evidence_without_event_time": (lambda case: [_without_event_time(case)], "event_time"),
    "duplicate_id": (lambda case: [case, copy.deepcopy(case)], "duplicate case id"),
}


def test_manifest_declares_the_turn_attention_family() -> None:
    manifest, _ = turn_attention_corpus.load_corpus(CORPUS_DIR)
    assert manifest.get("schema_version") == SCHEMA_VERSION, "the manifest's schema version"
    assert manifest.get("layer") == "turn_attention", "the manifest names its layer"
    kinds = tuple(manifest.get("case_kinds", ()))
    assert kinds == CASE_KINDS + ATTENTION_CASE_KINDS, "the manifest's case kinds, in order"


def test_manifest_names_every_reducer_observer_and_seed_operation() -> None:
    manifest, _ = turn_attention_corpus.load_corpus(CORPUS_DIR)
    ops = manifest.get("step_ops", {})
    assert set(ops.get("reducer", ())) == set(REDUCER_OPS), "every public reducer method"
    assert set(ops.get("observer", ())) == set(OBSERVER_SEAMS), "every observer entry point"
    assert set(ops.get("seed", ())) == set(SEED_OPS), "every seed step"
    unknown = [name for name in OBSERVER_SEAMS.values() if not hasattr(TerminalTurnObserver, name)]
    assert not unknown, f"observer seams that are not observer methods: {unknown}"


def test_loader_accepts_a_synthetic_case_without_a_recording(tmp_path: Path) -> None:
    corpus = _write_corpus(tmp_path, [_base_case()])
    _, cases = turn_attention_corpus.load_corpus(corpus)
    assert [case["id"] for case in cases] == ["synthetic-base-case"], "the base case loads"


@pytest.mark.parametrize("offender", sorted(OFFENDERS))
def test_loader_refuses_a_malformed_case(tmp_path: Path, offender: str) -> None:
    mutate, message = OFFENDERS[offender]
    corpus = _write_corpus(tmp_path, mutate(_base_case()))
    with pytest.raises(ValueError, match=re.escape(message)):
        turn_attention_corpus.load_corpus(corpus)


def test_loader_refuses_a_stale_schema_version(tmp_path: Path) -> None:
    manifest = json.loads((CORPUS_DIR / "manifest.json").read_text())
    corpus = _write_corpus(tmp_path, [_base_case()], {**manifest, "schema_version": 0})
    with pytest.raises(ValueError, match="schema_version"):
        turn_attention_corpus.load_corpus(corpus)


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
    turn_attention_corpus.record_corpus(CORPUS_DIR)
    unrecorded = [case["id"] for case in _required_cases() if not case.get("expect")]
    assert not unrecorded, f"required cases without a recording: {unrecorded}"


@pytest.mark.parametrize("case_id", sorted(REQUIRED_CASES))
def test_case_replays_to_its_recording(case_id: str) -> None:
    case = _required_case(case_id)
    assert case.get("expect"), f"{case_id} carries a recording"
    assert turn_attention_corpus.replay_case(copy.deepcopy(case)) == case["expect"], (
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
    monkeypatch.setattr(owner, attribute, _broken)
    assert _outcome(case) != case["expect"], f"{case_id} changes when {attribute} is broken"


def test_method_steps_record_row_status_calls_and_return() -> None:
    problems: list[str] = []
    for case in _required_cases("reducer") + _required_cases("observer"):
        entries = case.get("expect", {}).get("steps", [])
        if len(entries) != len(case.get("steps", [])):
            problems.append(f"{case['id']}: one recorded entry per step")
            continue
        for index, (op, entry) in enumerate(_method_steps(case)):
            missing = [key for key in METHOD_STEP_KEYS if key not in entry]
            outcomes = [key for key in OUTCOME_KEYS if key in entry]
            if entry.get("op") != op or missing or len(outcomes) != 1:
                problems.append(f"{case['id']} step {index} ({op}): missing {missing}")
    assert not problems, f"method steps without their recorded deltas: {problems}"


def test_reducer_cases_cover_every_operation_reason_and_status() -> None:
    ops: set[str] = set()
    reasons: set[str | None] = set()
    statuses: set[str] = set()
    raised: set[str] = set()
    for case in _required_cases("reducer"):
        for op, entry in _method_steps(case):
            ops.add(op)
            result = entry.get("result")
            if isinstance(result, Mapping):
                reasons.add(result.get("reason"))
                statuses.add(str(result.get("status")))
            if isinstance(entry.get("raised"), Mapping):
                raised.add(str(entry["raised"].get("type")))
    assert sorted(set(REDUCER_OPS) - ops) == [], "every reducer method is called"
    assert sorted(set(RETURN_REASONS) - {r for r in reasons if r}) == [], "every return reason"
    assert None in reasons, "an applied call is recorded"
    assert sorted(set(DERIVED_STATUSES) - statuses) == [], "every derived session status"
    assert "ValueError" in raised, "an empty wait token is refused before the database"


def test_lock_order_case_records_the_barrier_sequence() -> None:
    case = _required_case(LOCK_ORDER_CASE)
    expect = case.get("expect", {})
    assert tuple(expect.get("barrier", ())) == LOCK_ORDER_BARRIER, "the barrier order"
    result = expect.get("contender", {}).get("result", {})
    assert result.get("applied") is True, "the contender applies after the holder commits"
    assert result.get("generation") == case.get("holder", {}).get("generation", -1) + 1, (
        "the contender builds on the holder's committed row"
    )


@pytest.mark.parametrize(
    ("method", "logged"),
    [
        ("at_eof", [("at_eof", "failed")]),
        ("latest_queued_prompt", [("at_eof", "ok"), ("latest_queued_prompt", "failed")]),
    ],
)
def test_an_injected_transcript_failure_is_the_cursors_observation_error(
    tmp_path: Path, method: str, logged: list[tuple[str, str]]
) -> None:
    transcript = tmp_path / "synthetic-transcript.jsonl"
    transcript.write_text("", encoding="utf-8")
    log = CallLog()
    log.fail("transcript_cursor", method, "synthetic transcript failure")
    transcripts = turn_attention_recorder.LoggedTranscripts(log)
    with pytest.raises(TranscriptObservationError, match="synthetic transcript failure"):
        transcripts.at_eof(str(transcript)).latest_queued_prompt()
    calls = [(entry["method"], entry["outcome"]) for entry in log.entries()]
    assert calls == logged, "the failing read is logged and raised as the reducer reads it"


def test_observer_cases_record_an_interrupt_and_each_refusal() -> None:
    returns: set[object] = set()
    statuses: set[str] = set()
    for case in _required_cases("observer"):
        for _op, entry in _method_steps(case):
            returns.add(entry.get("result"))
            statuses.add(str(entry.get("session", {}).get("status")))
    assert {True, False} <= returns, "observer calls that apply and that refuse"
    assert {"active", "interrupted"} <= statuses, "an interrupted turn and a kept active turn"


def test_every_evidence_names_its_event_time() -> None:
    unnamed: list[str] = []
    for case in _required_cases():
        steps = [*case.get("steps", []), case.get("contender", {})]
        for index, step in enumerate(steps):
            evidence = step.get("evidence")
            if isinstance(evidence, Mapping) and "event_time" not in evidence:
                unnamed.append(f"{case['id']} step {index}")
    assert not unnamed, f"evidence that would read the real clock: {unnamed}"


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


# Attention vectors: store transitions, published events, the roster, respond and the pane
# fingerprint.

ATTENTION_CASE_KINDS = ("transition", "event", "roster", "respond", "fingerprint")
# Each attention op and the production attribute its broken path replaces.
ATTENTION_SEAMS: dict[str, tuple[object, str]] = {
    "transition": (AttentionStateManager, "_transition_locked"),
    "snapshot": (AttentionStateManager, "snapshot"),
    "set_metadata": (AttentionMetadataStore, "set"),
    "clear_metadata": (AttentionMetadataStore, "clear"),
    "read_roster": (attention_routes, "_load_roster_entries"),
    "respond": (AttentionStateManager, "get"),
    "pane_fingerprint": (PromptDetector, "_pane_fingerprint"),
}
SWEEP_SEAM = (AttentionStateManager, "_sweep_empty_rows_locked")
ATTENTION_COLLABORATORS = (
    "attention_events",
    "attention_notifications",
    "metadata_events",
    "terminal_writes",
    "pane_captures",
)
ATTENTION_CASES: dict[str, str] = {
    "transition_absent_row_inserts_or_skips": "transition",
    "transition_insert_ignores_expected_identity": "transition",
    "transition_payload_keeps_turn_lifecycle": "transition",
    "transition_unchanged_is_not_applied": "transition",
    "transition_identity_change_opens_episode": "transition",
    "transition_mark_seen_sets_seen_at": "transition",
    "transition_clear_keeps_fingerprint_and_ids": "transition",
    "transition_compare_and_set_mismatch": "transition",
    "transition_refuses_malformed_request": "transition",
    "transition_sweeps_old_empty_rows": "transition",
    "snapshot_excludes_cleared_rows": "transition",
    "event_payload_for_each_applied_transition": "event",
    "event_clear_publishes_tombstone": "event",
    "event_sequence_restarts_with_new_manager": "event",
    "event_metadata_set_expire_and_clear": "event",
    "event_published_before_outer_commit": "event",
    "roster_run_entries_fall_back_to_session_attention": "roster",
    "roster_session_entries_skip_run_children_and_unclaimed": "roster",
    "roster_claimed_task_prefers_live_claim": "roster",
    "roster_terminal_block_and_attach": "roster",
    "roster_model_display_names": "roster",
    "roster_metadata_chips": "roster",
    "roster_ordering_and_cursor": "roster",
    "roster_cache_serves_cursor_keyed_payload": "roster",
    "respond_option_claims_then_writes": "respond",
    "respond_text_answer_submits": "respond",
    "respond_unknown_entry": "respond",
    "respond_stale_episode": "respond",
    "respond_not_actionable": "respond",
    "respond_invalid_option": "respond",
    "respond_unresolved_pane_or_capture": "respond",
    "respond_prompt_changed_moves_episode": "respond",
    "respond_write_failure_stages": "respond",
    "respond_machine_not_owned": "respond",
    "respond_remote_through_node": "respond",
    "pane_fingerprint_line_window": "fingerprint",
    "pane_fingerprint_whitespace_and_case": "fingerprint",
    "pane_fingerprint_line_boundaries": "fingerprint",
}
SWEEP_CASE = "transition_sweeps_old_empty_rows"
RESTART_CASE = "event_sequence_restarts_with_new_manager"
CLAIM_CASE = "respond_option_claims_then_writes"
CACHE_CASE = "roster_cache_serves_cursor_keyed_payload"
PUBLISH_CASE = "event_published_before_outer_commit"
# A roster entry id built from the case's sorted id pool, whose order survives normalization.
POOLED_ENTRY_ID = re.compile(r"(run|session):@id-\d{2}@")
# Every answer code and accepted status the respond vectors record.
RESPOND_CODES = (
    "accepted",
    "attention_not_found",
    "stale_episode",
    "not_actionable",
    "invalid_option",
    "injection_failed",
    "injection_indeterminate",
    "prompt_changed",
    "machine_not_owned",
)
# The pane fingerprint inputs: line windows on both sides of the fingerprint's twelve lines and
# the fifteen-line capture, whitespace, case and every line boundary Python splits on.
FINGERPRINT_LABELS = (
    "empty",
    "one_line",
    "twelve_lines",
    "thirteen_lines",
    "fifteen_line_capture",
    "blank_lines_between",
    "mixed_case",
    "tabs_and_unicode_spaces",
    "crlf_endings",
    "splitlines_boundaries",
)
FINGERPRINT_LINE_COUNTS = {"thirteen_lines": 13, "fifteen_line_capture": 15}
_DIGEST = re.compile(r"[0-9a-f]{64}")
ROSTER_SURFACE = "HTTP GET /api/attention/roster"
# The fixture copy of the roster waivers and the case that shows each difference.
WAIVER_CASES = {
    "attention.get-roster.no-response-cache": CACHE_CASE,
    "attention.get-roster.publish-after-commit": PUBLISH_CASE,
}
WAIVER_KEYS = ("id", "surface", "plan_entry", "python_answer", "native_answer", "cases")
_ATTENTION_BASE_STEPS: dict[str, dict[str, Any]] = {
    "transition": {"op": "transition", "state": None},
    "event": {"op": "set_metadata", "text": "synthetic chip", "ttl_ms": 1000},
    "roster": {"op": "read_roster"},
    "respond": {"op": "respond"},
    "fingerprint": {"op": "pane_fingerprint", "label": "one_line", "text": "synthetic line"},
}


def _attention_base_case(kind: str) -> dict[str, Any]:
    case: dict[str, Any] = {
        "id": f"synthetic-{kind}-case",
        "kind": kind,
        "provenance": "synthetic",
        "steps": [dict(_ATTENTION_BASE_STEPS[kind])],
    }
    if kind != "fingerprint":
        case["session"] = {"external_id": "synthetic-session", "source": "codex", "status": "idle"}
    return case


def _load_refusal(corpus: Path) -> str | None:
    try:
        turn_attention_corpus.load_corpus(corpus)
    except ValueError as error:
        return str(error)
    return None


def _attention_case(case_id: str) -> dict[str, Any]:
    case = _committed_cases().get(case_id)
    assert case is not None, f"attention case {case_id} is recorded in the corpus"
    return case


def _attention_cases(kind: str | None = None) -> list[dict[str, Any]]:
    cases = _committed_cases()
    missing = sorted(set(ATTENTION_CASES) - set(cases))
    assert not missing, f"attention cases missing from the corpus: {missing}"
    return [
        cases[case_id]
        for case_id, case_kind in ATTENTION_CASES.items()
        if kind is None or case_kind == kind
    ]


def _attention_steps(case: Mapping[str, Any]) -> Iterator[tuple[dict[str, Any], dict[str, Any]]]:
    """Yield ``(step, recorded entry)`` for each attention op call in a recorded case."""
    entries = case.get("expect", {}).get("steps", [])
    for step, entry in zip(case.get("steps", []), entries, strict=False):
        if step.get("op") in ATTENTION_SEAMS:
            yield step, entry


def _attention_seam(case: Mapping[str, Any]) -> tuple[object, str]:
    steps = case.get("steps", [])
    assert steps, f"{case.get('id')}: a case names at least one step"
    final = str(steps[-1].get("op"))
    assert final in ATTENTION_SEAMS, f"{case.get('id')}: final step {final} is an attention op"
    return ATTENTION_SEAMS[final]


def _codes(value: object) -> Iterator[str]:
    if isinstance(value, Mapping):
        for key, item in value.items():
            if key in ("code", "status") and isinstance(item, str):
                yield item
            yield from _codes(item)
    elif isinstance(value, list):
        for item in value:
            yield from _codes(item)


def _published(entry: Mapping[str, Any], collaborator: str) -> list[dict[str, Any]]:
    return [
        call["args"][0]
        for call in entry.get("calls", [])
        if call.get("collaborator") == collaborator and call.get("args")
    ]


def test_manifest_declares_the_attention_vector_kinds() -> None:
    absent = [
        f"{op}: {attribute}"
        for op, (owner, attribute) in {**ATTENTION_SEAMS, "sweep": SWEEP_SEAM}.items()
        if not callable(getattr(owner, attribute, None))
    ]
    assert not absent, f"broken-path seams that are not production callables: {absent}"
    manifest, _ = turn_attention_corpus.load_corpus(CORPUS_DIR)
    kinds = tuple(manifest.get("case_kinds", ()))
    assert kinds == CASE_KINDS + ATTENTION_CASE_KINDS, "the turn and attention case kinds"
    ops = manifest.get("step_ops", {})
    assert set(ops.get("attention", ())) == set(ATTENTION_SEAMS), "every attention op"
    assert ops.get("attention_seed"), "the attention vectors' seed steps"
    missing = sorted(set(ATTENTION_COLLABORATORS) - set(manifest.get("collaborators", ())))
    assert not missing, f"attention collaborators the manifest does not name: {missing}"


@pytest.mark.parametrize("kind", ATTENTION_CASE_KINDS)
def test_loader_accepts_a_synthetic_attention_case(tmp_path: Path, kind: str) -> None:
    corpus = _write_corpus(tmp_path, [_attention_base_case(kind)])
    refusal = _load_refusal(corpus)
    assert refusal is None, f"the {kind} base case loads: {refusal}"


def _fingerprint_without(key: str) -> list[dict[str, Any]]:
    case = _attention_base_case("fingerprint")
    del case["steps"][0][key]
    return [case]


ATTENTION_OFFENDERS: dict[str, tuple[Callable[[], list[dict[str, Any]]], str]] = {
    "reducer_op_in_attention_case": (
        lambda: [_with_step(_attention_base_case("transition"), op="begin_turn")],
        "unknown step op 'begin_turn' for a transition case",
    ),
    "fingerprint_without_label": (lambda: _fingerprint_without("label"), "names its label"),
    "fingerprint_without_text": (lambda: _fingerprint_without("text"), "names its pane text"),
}


@pytest.mark.parametrize("offender", sorted(ATTENTION_OFFENDERS))
def test_loader_refuses_a_malformed_attention_case(tmp_path: Path, offender: str) -> None:
    build, message = ATTENTION_OFFENDERS[offender]
    corpus = _write_corpus(tmp_path, build())
    with pytest.raises(ValueError, match=re.escape(message)):
        turn_attention_corpus.load_corpus(corpus)


def test_corpus_holds_every_attention_case() -> None:
    cases = _committed_cases()
    missing = sorted(set(ATTENTION_CASES) - set(cases))
    assert not missing, f"attention cases missing from the corpus: {missing}"
    wrong_kind = sorted(
        case_id for case_id, kind in ATTENTION_CASES.items() if cases[case_id].get("kind") != kind
    )
    assert not wrong_kind, f"attention cases recorded under another kind: {wrong_kind}"


@pytest.mark.parametrize("case_id", sorted(ATTENTION_CASES))
def test_attention_case_replays_to_its_recording(case_id: str) -> None:
    case = _attention_case(case_id)
    assert case.get("expect"), f"{case_id} carries a recording"
    assert turn_attention_corpus.replay_case(copy.deepcopy(case)) == case["expect"], (
        f"{case_id} replays to its recording"
    )


@pytest.mark.parametrize("case_id", sorted(ATTENTION_CASES))
def test_attention_case_changes_outcome_when_its_seam_is_broken(
    monkeypatch: pytest.MonkeyPatch, case_id: str
) -> None:
    case = _attention_case(case_id)
    assert case.get("expect"), f"{case_id} carries a recording"
    assert _outcome(case) == case["expect"], f"{case_id} replays healthy before the break"
    owner, attribute = _attention_seam(case)
    monkeypatch.setattr(owner, attribute, _broken)
    assert _outcome(case) != case["expect"], f"{case_id} changes when {attribute} is broken"


def test_sweep_case_changes_when_the_sweep_does_nothing(monkeypatch: pytest.MonkeyPatch) -> None:
    case = _attention_case(SWEEP_CASE)
    assert case.get("expect"), f"{SWEEP_CASE} carries a recording"
    owner, attribute = SWEEP_SEAM
    monkeypatch.setattr(owner, attribute, lambda _self: None)
    assert _outcome(case) != case["expect"], "the old empty row outlives a sweep that does nothing"


def test_attention_steps_record_their_outcome_and_calls() -> None:
    problems: list[str] = []
    for case in _attention_cases():
        entries = case.get("expect", {}).get("steps", [])
        if len(entries) != len(case.get("steps", [])):
            problems.append(f"{case['id']}: one recorded entry per step")
            continue
        for index, (step, entry) in enumerate(_attention_steps(case)):
            outcomes = [key for key in OUTCOME_KEYS if key in entry]
            if entry.get("op") != step.get("op") or "calls" not in entry or len(outcomes) != 1:
                problems.append(f"{case['id']} step {index} ({step.get('op')})")
    assert not problems, f"attention steps without their outcome and calls: {problems}"


def test_transition_cases_record_applied_skipped_and_refused_calls() -> None:
    applied: set[object] = set()
    raised: set[str] = set()
    for case in _attention_cases("transition"):
        for _step, entry in _attention_steps(case):
            result = entry.get("result")
            if isinstance(result, Mapping) and "applied" in result:
                applied.add(result["applied"])
            if isinstance(entry.get("raised"), Mapping):
                raised.add(str(entry["raised"].get("type")))
    assert applied == {True, False}, "transitions that apply and that apply nothing"
    assert "ValueError" in raised, "a malformed transition is refused"


def test_event_sequence_restarts_under_a_new_epoch() -> None:
    case = _attention_case(RESTART_CASE)
    events = [
        payload
        for _step, entry in _attention_steps(case)
        for payload in _published(entry, "attention_events")
    ]
    restarts = [
        index
        for index in range(1, len(events))
        if events[index].get("seq") == 1 and events[index].get("epoch") != events[0].get("epoch")
    ]
    assert restarts, "a second manager on the same database publishes seq 1 under a new epoch"


def test_publish_case_emits_an_event_for_a_rolled_back_transition() -> None:
    case = _attention_case(PUBLISH_CASE)
    entries = [entry for _step, entry in _attention_steps(case)]
    assert entries, f"{PUBLISH_CASE} records an attention op"
    published = [payload for entry in entries for payload in _published(entry, "attention_events")]
    assert published, "the transition publishes inside the outer transaction"
    assert "attention_row" in entries[-1], "the transition records the row after the rollback"
    assert entries[-1]["attention_row"] is None, "the outer rollback leaves no row"


def test_roster_reads_carry_cursor_and_sorted_entries() -> None:
    prefixes: set[str] = set()
    problems: list[str] = []
    for case in _attention_cases("roster"):
        for _step, entry in _attention_steps(case):
            result = entry.get("result")
            if not isinstance(result, Mapping) or not {"epoch", "seq", "entries"} <= set(result):
                problems.append(f"{case['id']}: a roster read returns epoch, seq and entries")
                continue
            ids = [str(item.get("entry_id")) for item in result["entries"]]
            # Only pooled ids are drawn in sorted order, so only they keep the route's order.
            unpooled = [entry_id for entry_id in ids if not POOLED_ENTRY_ID.fullmatch(entry_id)]
            if unpooled:
                problems.append(f"{case['id']}: entry ids outside the sorted id pool {unpooled}")
            if ids != sorted(ids):
                problems.append(f"{case['id']}: entries sorted by entry id")
            prefixes.update(entry_id.split(":", 1)[0] for entry_id in ids)
    assert not problems, f"roster reads off the payload contract: {problems}"
    assert {"run", "session"} <= prefixes, "run and session roster entries"


def test_roster_cache_case_serves_a_cached_read_then_recomputes() -> None:
    case = _attention_case(CACHE_CASE)
    reads = [entry.get("result") for _step, entry in _attention_steps(case)]
    assert len(reads) >= 3, f"{CACHE_CASE} reads the roster at least three times"
    assert reads[1] == reads[0], "a read inside the cache window returns the cached payload"
    assert reads[-1] != reads[0], "a read after the cache window recomputes the projection"


def test_respond_cases_record_every_answer_code() -> None:
    codes = {
        code
        for case in _attention_cases("respond")
        for _step, entry in _attention_steps(case)
        for code in _codes({"result": entry.get("result"), "raised": entry.get("raised")})
    }
    missing = sorted(set(RESPOND_CODES) - codes)
    assert not missing, f"respond answer codes no case records: {missing}"


def test_respond_runs_in_production_order() -> None:
    seams = [
        f"{case['id']}"
        for case in _attention_cases("respond")
        if any("injector" in step for step in case.get("steps", []))
    ]
    assert not seams, f"respond cases that inject before the claim: {seams}"
    entries = [entry for _step, entry in _attention_steps(_attention_case(CLAIM_CASE))]
    calls = [call for entry in entries for call in entry.get("calls", [])]
    clears = [
        index
        for index, call in enumerate(calls)
        if call.get("collaborator") == "attention_events"
        and call.get("args")
        and call["args"][0].get("state") is None
    ]
    writes = [
        index for index, call in enumerate(calls) if call.get("collaborator") == "terminal_writes"
    ]
    assert clears and writes, f"{CLAIM_CASE} records the claim and the terminal write"
    assert clears[0] < writes[0], "the episode is claimed before the answer is written"


def test_fingerprint_vectors_cover_windows_whitespace_and_boundaries() -> None:
    labels: dict[str, str] = {}
    problems: list[str] = []
    for case in _attention_cases("fingerprint"):
        for step, entry in _attention_steps(case):
            labels[str(step.get("label"))] = str(step.get("text"))
            if not _DIGEST.fullmatch(str(entry.get("result"))):
                problems.append(f"{case['id']} {step.get('label')}")
    assert not problems, f"fingerprints that are not lowercase sha256 digests: {problems}"
    missing = sorted(set(FINGERPRINT_LABELS) - set(labels))
    assert not missing, f"fingerprint inputs no vector records: {missing}"
    counts = {label: len(labels[label].splitlines()) for label in FINGERPRINT_LINE_COUNTS}
    assert counts == FINGERPRINT_LINE_COUNTS, "inputs past the twelve-line fingerprint window"


def test_waivers_fixture_holds_the_two_roster_entries() -> None:
    entries = turn_attention_corpus.load_waivers(CORPUS_DIR)
    ids = sorted(str(entry.get("id")) for entry in entries)
    assert ids == sorted(WAIVER_CASES), "the fixture copies exactly the two roster waivers"
    cases = _committed_cases()
    problems: list[str] = []
    for entry in entries:
        waiver = str(entry.get("id"))
        missing = [key for key in WAIVER_KEYS if not entry.get(key)]
        if missing:
            problems.append(f"{waiver}: missing {missing}")
            continue
        if entry["surface"] != ROSTER_SURFACE:
            problems.append(f"{waiver}: surface {entry['surface']!r}")
        if entry["python_answer"] == entry["native_answer"]:
            problems.append(f"{waiver}: the native answer corrects Python's")
        cited = [str(case_id) for case_id in entry["cases"]]
        if WAIVER_CASES[waiver] not in cited or any(case_id not in cases for case_id in cited):
            problems.append(f"{waiver}: cites {cited}")
    assert not problems, f"waiver fixture entries off their contract: {problems}"


def test_attention_cases_name_only_synthetic_identities() -> None:
    named = [
        f"{case['id']}: {identity}"
        for case in _attention_cases()
        for identity in _identities({key: value for key, value in case.items() if key != "expect"})
        if not identity.startswith(SYNTHETIC_PREFIX)
    ]
    assert not named, f"attention case identities that are not synthetic: {named}"


def test_attention_expects_hold_no_raw_uuid() -> None:
    raw = [
        case["id"]
        for case in _attention_cases()
        if _UUID.search(json.dumps(case.get("expect", {})))
    ]
    assert not raw, f"attention recordings that keep a generated id: {raw}"
