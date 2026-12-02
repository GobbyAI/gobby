"""The catalog_plans in-process cases: expansion runs with their completion registry effects.

The cases live in ``tests/contracts/catalog/catalog_plans/*.json``. Each one runs an
expansion tool body against a spy completion registry and a fake model with a pinned output,
and its ``expect.result`` is ``{"outcome": <tool answer>, "completion": [<op>, ...],
"model_calls": <count>, ...}``. Each completion entry is ``{"op": "register" | "subscribe" |
"notify" | "wake", ...}`` in call order. No case records or matches the model's received
arguments, only their count. The spy defines no ``emit``, so the corpus shows that Python's
terminal events reach no registry. A start-driven stale cleanup case may notify only the run the start answers
with, never the stale run it failed.
"""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

import pytest

from tests.contracts.catalog import corpus
from tests.contracts.catalog.catalog_plans import expansion_targets

FAMILY = "catalog_plans"
# The replay targets the cases name.
TARGETS: dict[str, Callable[..., Any]] = {"expansion": expansion_targets.run_scenario}
# The one parameter while no case is recorded, so the replay test fails rather than skipping.
NO_CASE = "no_recorded_case"
# pilot_scan's proof-shape rule refuses a case id of exactly this length.
PROOF_ID_LENGTH = 43
COMPLETION_OPS = ("register", "subscribe", "notify", "wake")

START_CASES = (
    "start_subscribes_caller_lineage",
    "start_without_caller_subscription",
    "start_reuse_subscribes_active_run",
    "start_subscribe_failure_keeps_run",
    "start_model_output_completes",
    "start_model_output_compiled_only",
    "start_model_unavailable_loses_wake",
    "start_model_raises",
    "start_model_invalid_json",
    "start_model_returns_list",
    "start_contract_plan_skips_model",
    "start_contract_plan_compiled_only",
    "start_contract_plan_invalid",
    "start_untrusted_text_keeps_outcome",
)
RESUME_CASES = (
    "resume_scheduled_run_subscribes",
    "resume_completed_run_no_subscribe",
    "resume_failed_run_recompiles",
)
CANCEL_CASES = (
    "cancel_scheduled_run_notifies",
    "cancel_unscheduled_run_notifies",
    "cancel_inactive_run_no_effect",
)
STALE_CASES = (
    "stale_cleanup_start_scoped_no_notify",
    "stale_cleanup_startup_no_notify",
    "stale_cleanup_fresh_run_kept",
)
NAMED_CASES = (*START_CASES, *RESUME_CASES, *CANCEL_CASES, *STALE_CASES)

# The completion ops each case must show (an entry "a|b" is met by either op) and the ops it
# must not show, from the code paths alone; everything else is the recorded answer.
REQUIRED_OPS: dict[str, tuple[str, ...]] = {
    "start_subscribes_caller_lineage": ("register",),
    "start_without_caller_subscription": ("register",),
    "start_reuse_subscribes_active_run": ("register|subscribe",),
    "start_model_output_completes": ("notify",),
    "start_model_output_compiled_only": ("notify",),
    "start_model_unavailable_loses_wake": ("notify",),
    "start_model_raises": ("notify",),
    "start_model_invalid_json": ("notify",),
    "start_model_returns_list": ("notify",),
    "start_subscribe_failure_keeps_run": ("register|subscribe",),
    "resume_scheduled_run_subscribes": ("register|subscribe",),
    "resume_failed_run_recompiles": ("register|subscribe",),
    "cancel_scheduled_run_notifies": ("notify", "wake"),
    "cancel_unscheduled_run_notifies": ("notify",),
    # The start runs stale cleanup first and then subscribes the run it answers with.
    "stale_cleanup_start_scoped_no_notify": ("register|subscribe",),
    "stale_cleanup_fresh_run_kept": ("register|subscribe",),
}
FORBIDDEN_OPS: dict[str, tuple[str, ...]] = {
    "start_without_caller_subscription": ("subscribe",),
    "start_reuse_subscribes_active_run": ("notify",),
    # The subscribe raises, so no subscriber is registered when the run notifies.
    "start_subscribe_failure_keeps_run": ("wake",),
    # The run fails and notifies before start returns and subscribes, so nobody wakes.
    "start_model_unavailable_loses_wake": ("wake",),
    "resume_completed_run_no_subscribe": ("register", "subscribe"),
    "cancel_inactive_run_no_effect": COMPLETION_OPS,
    # Cleanup called directly notifies nobody and registers nothing.
    "stale_cleanup_startup_no_notify": COMPLETION_OPS,
    # The fresh run is reused, so no new run is scheduled to notify.
    "stale_cleanup_fresh_run_kept": ("notify",),
}
# Cases whose start makes exactly one register or subscribe attempt, which raises.
SINGLE_ATTEMPT_CASES = ("start_subscribe_failure_keeps_run",)
# Start-driven cleanup cases: any notify names the run the start answers with.
START_DRIVEN_STALE_CASES = ("stale_cleanup_start_scoped_no_notify", "stale_cleanup_fresh_run_kept")
MODEL_FREE_CASES = (
    "start_contract_plan_skips_model",
    "start_contract_plan_compiled_only",
    "start_contract_plan_invalid",
    "start_model_unavailable_loses_wake",
)
# Contract plan starts over a code-indexed project, which compile inline without the model:
# the run status each settles in. Each compile writes a stub coverage manifest into the plan
# file before it validates, so the refused plan keeps one too.
CONTRACT_PLAN_OUTCOMES: dict[str, str] = {
    "start_contract_plan_skips_model": "completed",
    "start_contract_plan_compiled_only": "compiled",
    "start_contract_plan_invalid": "failed",
}
MANIFEST_SECTION = "`kind: manifest`"


def _recorded() -> dict[str, dict[str, Any]]:
    return {str(case["id"]): case for case in corpus.load_family(FAMILY)}


def _recorded_named() -> list[str]:
    recorded = _recorded()
    return [name for name in NAMED_CASES if name in recorded]


def _named_case(name: str) -> dict[str, Any]:
    case = _recorded().get(name)
    assert case is not None, f"{name} is not a recorded {FAMILY} in-process case"
    return case


def _result(name: str) -> dict[str, Any]:
    expect = _named_case(name).get("expect", {})
    result = expect.get("result")
    assert isinstance(result, dict), f"{name} records no result object: {expect}"
    return result


def _ops(name: str) -> list[str]:
    completion = _result(name).get("completion")
    assert isinstance(completion, list), f"{name} records no completion list"
    return [str(entry.get("op")) for entry in completion]


def test_inproc_corpus_has_cases() -> None:
    assert _recorded(), f"the {FAMILY} family has no recorded in-process case"


@pytest.mark.parametrize("name", NAMED_CASES)
def test_named_inproc_case_recorded(name: str) -> None:
    assert name in _recorded(), f"{name} is not a recorded {FAMILY} in-process case"


@pytest.mark.parametrize("name", sorted(REQUIRED_OPS))
def test_case_shows_its_completion_ops(name: str) -> None:
    ops = _ops(name)
    missing = [want for want in REQUIRED_OPS[name] if not set(want.split("|")) & set(ops)]
    assert not missing, f"{name} shows no {missing} in its completion ops {ops}"


@pytest.mark.parametrize("name", sorted(FORBIDDEN_OPS))
def test_case_shows_no_forbidden_completion_op(name: str) -> None:
    ops = _ops(name)
    shown = [op for op in FORBIDDEN_OPS[name] if op in ops]
    assert not shown, f"{name} shows {shown} in its completion ops {ops}"


@pytest.mark.parametrize("name", SINGLE_ATTEMPT_CASES)
def test_case_makes_one_subscription_attempt(name: str) -> None:
    attempts = [op for op in _ops(name) if op in ("register", "subscribe")]
    assert len(attempts) == 1, f"{name} records {len(attempts)} subscription attempts, not 1"


@pytest.mark.parametrize("name", START_DRIVEN_STALE_CASES)
def test_stale_cleanup_notifies_only_the_answered_run(name: str) -> None:
    result = _result(name)
    outcome = result.get("outcome")
    assert isinstance(outcome, dict), f"{name} records no outcome object"
    run_id = outcome.get("run_id")
    completion = result.get("completion")
    assert isinstance(completion, list), f"{name} records no completion list"
    stray = [
        entry
        for entry in completion
        if entry.get("op") == "notify" and entry.get("completion_id") != run_id
    ]
    assert not stray, f"{name} notifies a run other than {run_id!r}: {stray}"


@pytest.mark.parametrize("name", MODEL_FREE_CASES)
def test_case_makes_no_model_call(name: str) -> None:
    calls = _result(name).get("model_calls")
    assert calls == 0, f"{name} records model_calls {calls!r}, not 0"


@pytest.mark.parametrize("name", sorted(CONTRACT_PLAN_OUTCOMES))
def test_contract_plan_case_settles_as_named(name: str) -> None:
    status = CONTRACT_PLAN_OUTCOMES[name]
    result = _result(name)
    outcome = result.get("outcome")
    assert isinstance(outcome, dict), f"{name} records no outcome object"
    assert outcome.get("status") == status, (
        f"{name} settles as {outcome.get('status')!r}, not {status!r}: {outcome.get('run')}"
    )
    plan_text = result.get("plan_text")
    assert isinstance(plan_text, str), f"{name} records no plan file text"
    assert MANIFEST_SECTION in plan_text, f"{name} plan file has no stub coverage manifest"


def test_no_case_records_a_terminal_emit() -> None:
    recorded = [_recorded()[name] for name in _recorded_named()]
    assert recorded, f"the {FAMILY} family has no recorded expansion in-process case"
    emitting = [
        str(case["id"])
        for case in recorded
        if any(
            entry.get("op") not in COMPLETION_OPS
            for entry in case.get("expect", {}).get("result", {}).get("completion", [])
        )
    ]
    assert not emitting, f"cases record a completion op outside {COMPLETION_OPS}: {emitting}"


def test_no_case_captures_the_model_seam() -> None:
    recorded = [_recorded()[name] for name in _recorded_named()]
    assert recorded, f"the {FAMILY} family has no recorded expansion in-process case"
    capturing = [
        str(case["id"])
        for case in recorded
        if any("llm" in str(spec.get("target", "")) for spec in case.get("capture", []))
    ]
    assert not capturing, f"cases log the model's received arguments: {capturing}"


def test_inproc_case_ids_clear_the_proof_length() -> None:
    recorded = _recorded_named()
    assert recorded, f"the {FAMILY} family has no recorded expansion in-process case"
    wrong = [name for name in recorded if len(name) == PROOF_ID_LENGTH]
    assert not wrong, f"case ids of {PROOF_ID_LENGTH} characters: {wrong}"


@pytest.mark.parametrize("name", _recorded_named() or [NO_CASE])
def test_replay_inproc_case(name: str) -> None:
    case = _named_case(name)
    assert corpus.replay_case(case, targets=TARGETS) == case["expect"], (
        f"{name} replays to a different answer"
    )
