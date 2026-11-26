"""Agents completion vector family: coordination waits, relaunch, reprompts and parked verdicts.

The coordination cases register durable waits on another session (a keyed release, a status
set, a reply) and replay the delivery worker that wakes the waiter once the wait settles:
release, status match, owner end, timeout, cancel, a repeated registration, an unacknowledged
first wake, recovery after a disconnect, the start-up re-arm of a lapsed wait and the deadline
a waiting wait schedules. The relaunch cases resume a daemon-stop parked run on the fake
launcher: the successor finalized with its subscribers, a refusal before any successor exists,
the rollback after a failed sandbox launch, a provisional successor finalized at its first
hook, a refused placement that parks the successor, and the parked retry's failure bound. The
reprompt cases drive the idle and the provider-capacity reprompts under the composer gate:
the gate's hold, the drain and the writes, the idle path's interrupt after a failed drain, the
capacity path's failed sequence counted with no interrupt, and the failed writes at the attempt
bound. The parked cases replay the idle check and the autonomous stuck
check for a session waiting on a memory-only and on a durable-only completion subscriber.

These cases share the hand-off module's rules: each required case id, kind and seam is a
constant here, every test asserts its case exists before reading it, a case must change
outcome when its seam is broken, and every launch entry point and process signal call is a
recording tripwire for every test in this module.

Beyond the hand-off module's ``expect`` keys, these cases read the ``coordination_waits`` and
``attention_states`` rows, and the terminal writes of the reprompts. The completion world logs
only ``notify``, ``wake_sessions``, ``cleanup`` and ``wait`` today; the recording commit adds a
logged write coordinator double to it, which logs each write as ``write_coordinator.write`` or
``write_coordinator.run_sequence`` with its ``action_key`` and its ``steps`` (each a
``[kind, payload]`` pair) in ``kwargs``, and a failed write is logged before it raises. A relaunch
records the resume result as ``success``, ``run_id``, ``child_session_id`` and ``error``, and a
first-hook finalize records the hook ingress as ``accepted``, ``managed`` and ``run_id``.
"""

from __future__ import annotations

import json
import shutil
from collections.abc import Iterator, Mapping
from pathlib import Path
from typing import Any

import pytest

from gobby.agents.idle_detector import IdleDetector
from tests.contracts import agents_completion_corpus
from tests.contracts.agents_completion_checks import (
    CORPUS_DIR,
    WAKE_SESSIONS,
    calls_named,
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

_WAIT_STORE = "gobby.storage.coordination_waits:CoordinationWaitManager"
_WAIT_SERVICE = "gobby.events.coordination_waits:CoordinationWaitService"
_WAIT_DELIVERY = "gobby.events.coordination_waits"
_WAIT_TOOL = "gobby.mcp_proxy.tools.coordination"
_RESUME = "gobby.agents.resume_executor"
_RESUME_STORE = "gobby.storage.agent_resume"
_INGRESS = "gobby.hooks.agent_run_ingress"
_SPAWN = "gobby.agents.spawn_executor"
_RECOVERY = "gobby.agents.watchdog.recovery"
_RECOVERY_CLS = "gobby.agents.watchdog.recovery:WatchdogRecoveryCoordinator"
_CAPACITY = "gobby.agents.watchdog.interactive_capacity"
_CAPACITY_CLS = "gobby.agents.watchdog.interactive_capacity:InteractiveCapacityRecovery"
_REDUCER = "gobby.sessions.turn_lifecycle:TurnLifecycleReducer"
_REGISTRY = "gobby.events.completion_registry:CompletionEventRegistry"
_MONITOR = "gobby.agents.lifecycle_monitor:AgentLifecycleMonitor"
_CLEANUP = "gobby.agents.agent_cleanup:AgentCleanupHandler"

COORDINATION_KINDS = ("coordination_wait", "relaunch", "watchdog_reprompt", "parked_verdict")

COORDINATION_CASES: dict[str, Required] = {
    "coordination-wait-keyed-release-is-released": Required(
        "coordination_wait", (_WAIT_STORE, "mark_delivered")
    ),
    "coordination-wait-status-set-matched-later-is-status-matched": Required(
        "coordination_wait", (_WAIT_STORE, "refresh")
    ),
    "coordination-wait-status-matched-at-registration-completes-at-once": Required(
        "coordination_wait", (_WAIT_STORE, "register")
    ),
    "coordination-wait-reply-defaults-to-the-spawning-parent": Required(
        "coordination_wait", (_WAIT_TOOL, "_resolve_owner")
    ),
    "coordination-wait-past-its-deadline-delivers-a-timeout": Required(
        "coordination_wait", (_WAIT_DELIVERY, "coordination_wait_payload")
    ),
    "coordination-wait-owner-end-is-owner-ended": Required(
        "coordination_wait", (_WAIT_STORE, "refresh")
    ),
    "coordination-wait-cancel-by-its-waiter-is-cancelled": Required(
        "coordination_wait", (_WAIT_STORE, "cancel")
    ),
    "coordination-wait-repeated-registration-returns-the-original-wait": Required(
        "coordination_wait", (_WAIT_STORE, "register")
    ),
    "coordination-delivery-unacked-first-wake-is-retried": Required(
        "coordination_wait", (_WAIT_SERVICE, "_schedule")
    ),
    "coordination-delivery-recovers-a-wait-settled-while-disconnected": Required(
        "coordination_wait", (_WAIT_STORE, "pending_ids")
    ),
    "coordination-delivery-start-rearms-a-lapsed-wait": Required(
        "coordination_wait", (_WAIT_STORE, "rearm_lapsed")
    ),
    "coordination-delivery-waiting-wait-schedules-its-deadline": Required(
        "coordination_wait", (_WAIT_SERVICE, "_schedule")
    ),
    "relaunch-finalizes-the-successor-and-moves-its-subscribers": Required(
        "relaunch", (_RESUME, "finalize_resume_handoff_async")
    ),
    "relaunch-unresolved-definition-is-refused-before-a-successor": Required(
        "relaunch", (_RESUME_STORE, "refuse_parked_daemon_resume")
    ),
    "relaunch-failed-sandbox-launch-rolls-back-the-successor": Required(
        "relaunch", (_RESUME, "_rollback_prepared_resume")
    ),
    "relaunch-provisional-successor-is-finalized-at-its-first-hook": Required(
        "relaunch", (_INGRESS, "finalize_resume_handoff_threadsafe")
    ),
    "relaunch-refused-placement-parks-the-successor": Required(
        "relaunch", (_RESUME, "_park_unlaunched_successor")
    ),
    "relaunch-parked-retry-stops-at-the-failure-bound": Required(
        "relaunch", (_RESUME_STORE, "increment_daemon_resume_failure_count")
    ),
    "idle-reprompt-held-by-a-draft-composer-writes-nothing": Required(
        "watchdog_reprompt", (_RECOVERY, "composer_refuses_automation")
    ),
    "idle-reprompt-drains-the-composer-then-sends-the-prompt": Required(
        "watchdog_reprompt", (_RECOVERY, "composer_drain_keys")
    ),
    "idle-reprompt-failed-drain-interrupts-then-sends": Required(
        "watchdog_reprompt", (_RECOVERY_CLS, "_recover_failed_reprompt_clear")
    ),
    "idle-reprompt-undeliverable-at-the-bound-fails-the-run": Required(
        "watchdog_reprompt", (_RECOVERY_CLS, "_fail_idle_agent")
    ),
    "capacity-reprompt-draft-composer-blocks-attention-without-a-write": Required(
        "watchdog_reprompt", (_CAPACITY, "read_composer")
    ),
    "capacity-reprompt-drains-the-composer-then-sends-the-capacity-prompt": Required(
        "watchdog_reprompt", (_CAPACITY, "composer_drain_keys")
    ),
    "capacity-reprompt-failed-sequence-is-retried-without-an-interrupt": Required(
        "watchdog_reprompt", (_CAPACITY_CLS, "_reprompt")
    ),
    "capacity-reprompt-failed-writes-at-the-bound-block-the-provider-failure": Required(
        "watchdog_reprompt", (_REDUCER, "block_provider_failure")
    ),
    "parked-memory-only-subscriber-holds-the-idle-reprompt": Required(
        "parked_verdict", (_REGISTRY, "is_awaiting")
    ),
    "parked-durable-only-subscriber-does-not-hold-the-idle-reprompt": Required(
        "parked_verdict", (_RECOVERY_CLS, "_send_idle_reprompt")
    ),
    "parked-memory-only-subscriber-skips-the-stuck-intervention": Required(
        "parked_verdict", (_MONITOR, "_parked_on_completion")
    ),
    "parked-durable-only-subscriber-does-not-skip-the-stuck-intervention": Required(
        "parked_verdict", (_MONITOR, "_parked_on_completion")
    ),
}
"""The coordination wait, relaunch, reprompt and parked verdict cases, by case id."""

UNREACHED_SEAMS: dict[str, tuple[str, str]] = {
    "relaunch-unresolved-definition-is-refused-before-a-successor": (
        _RESUME,
        "prepare_terminal_resume",
    ),
    "relaunch-refused-placement-parks-the-successor": (_SPAWN, "_runtime_spawn"),
    "idle-reprompt-held-by-a-draft-composer-writes-nothing": (
        _RECOVERY_CLS,
        "_attempt_idle_reprompt",
    ),
    "capacity-reprompt-draft-composer-blocks-attention-without-a-write": (
        _CAPACITY_CLS,
        "_reprompt",
    ),
    "parked-memory-only-subscriber-holds-the-idle-reprompt": (
        _RECOVERY_CLS,
        "_send_idle_reprompt",
    ),
    "parked-memory-only-subscriber-skips-the-stuck-intervention": (_CLEANUP, "cleanup_agent"),
}
"""Cases whose branch returns early, and a seam past that return the case must never reach."""

SETTLED_WAITS: dict[str, str] = {
    "coordination-wait-keyed-release-is-released": "released",
    "coordination-wait-status-set-matched-later-is-status-matched": "status_matched",
    "coordination-wait-past-its-deadline-delivers-a-timeout": "timeout",
    "coordination-wait-owner-end-is-owner-ended": "owner_ended",
    "coordination-delivery-recovers-a-wait-settled-while-disconnected": "released",
}
"""Each wait the delivery worker settles, and the outcome the waiter is woken with once."""

UNSETTLED_WAITS = (
    "coordination-delivery-start-rearms-a-lapsed-wait",
    "coordination-delivery-waiting-wait-schedules-its-deadline",
)
"""Waits the delivery worker leaves waiting, waking nobody."""

IDLE_ACTIONS: dict[str, list[str]] = {
    "idle-reprompt-drains-the-composer-then-sends-the-prompt": [
        "idle-reprompt-clear",
        "idle-reprompt",
    ],
    "idle-reprompt-failed-drain-interrupts-then-sends": [
        "idle-reprompt-clear",
        "watchdog-interrupt",
        "idle-reprompt",
    ],
}
"""Each delivered idle-path reprompt and the actions its writes carry, in order."""

CAPACITY_FAILED_SEQUENCE = "capacity-reprompt-failed-sequence-is-retried-without-an-interrupt"
"""The capacity reprompt whose one write sequence fails below the attempt bound.

The capacity path drains, prompts and presses Enter in one write sequence and, when that
sequence fails, counts the failed attempt and writes nothing more: unlike the idle path it
sends no interrupt. The case records that answer and carries a tag whose value is
``CAPACITY_DIVERGENCE``, because the reprompt contract expected an interrupt after a failed
drain on both paths; the tag's prefix comes from the corpus tag vocabulary.
"""

CAPACITY_DIVERGENCE = "capacity-reprompt-failed-sequence-sends-no-interrupt"

INTERRUPT_STEPS = [["text", "\x03"], ["key", "enter"]]
WRITE = "write_coordinator.write"
WRITE_SEQUENCE = "write_coordinator.run_sequence"
WRITES = (WRITE, WRITE_SEQUENCE)
RESUMED_FROM = "resumed_from_run_id"
PHASE = "daemon_stop_resume_phase"
CONSUMED_BY = "daemon_stop_resume_consumed_by_run_id"
REAP_REQUESTED = "daemon_stop_orphan_reap_requested_at"
FAILURE_COUNT = "daemon_stop_resume_failure_count"
FAILURE_BOUND = 3
DEFINITION_UNAVAILABLE = "resume_agent_definition_unavailable:"
SANDBOX_FAILED = "resume_sandbox_failed_closed:"
PLACEMENT_REFUSED = "placement_error:placement_unavailable"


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


def _waits(case_id: str) -> list[dict[str, Any]]:
    return rows_of(expect_of(case_id), "coordination_waits")


def _writes(expect: Mapping[str, Any]) -> list[dict[str, Any]]:
    return [call for call in expect.get("calls", []) if call.get("method") in WRITES]


def _actions(expect: Mapping[str, Any]) -> list[str]:
    """The action of each terminal write, without its run or session suffix, in call order."""
    return [
        str(call.get("kwargs", {}).get("action_key", "")).split(":", 1)[0]
        for call in _writes(expect)
    ]


def _metadata(row: Mapping[str, Any]) -> dict[str, Any]:
    metadata = row.get("resume_metadata_json")
    return dict(metadata) if isinstance(metadata, Mapping) else {}


def _original_and_successor(case_id: str) -> tuple[dict[str, Any], dict[str, Any]]:
    """The parked original and the successor that names it, asserting there is one of each."""
    runs = rows_of(expect_of(case_id), "agent_runs")
    successors = [row for row in runs if _metadata(row).get(RESUMED_FROM)]
    originals = [row for row in runs if not _metadata(row).get(RESUMED_FROM)]
    assert len(successors) == 1, "the relaunch writes one successor"
    assert len(originals) == 1, "the case seeds one parked original"
    return originals[0], successors[0]


def _attention_states(case_id: str) -> list[dict[str, Any]]:
    return rows_of(expect_of(case_id), "attention_states")


def _registry_subscribers(expect: Mapping[str, Any]) -> list[object]:
    subscribers = (expect.get("registry") or {}).get("subscribers") or {}
    return [session for sessions in subscribers.values() for session in sessions]


def test_manifest_declares_the_coordination_kinds_and_cases() -> None:
    manifest, _cases = _committed()

    kinds = set(manifest.get("case_kinds", []))
    assert sorted(set(COORDINATION_KINDS) - kinds) == [], "every kind here is declared"
    required = set(manifest.get("required", {}).get("case", []))
    missing = sorted(set(COORDINATION_CASES) - required)
    assert missing == [], "the manifest lists every coordination, relaunch and reprompt case"


@pytest.mark.parametrize("case_id", sorted(COORDINATION_CASES))
def test_coordination_case_is_declared_with_its_kind_and_replays_to_its_recording(
    case_id: str,
) -> None:
    case = find_case(case_id)

    assert case is not None, f"the corpus has no case {case_id}"
    assert case.get("kind") == COORDINATION_CASES[case_id].kind, "the case has its required kind"
    assert "expect" in case, "the case carries its recorded output"
    assert agents_completion_corpus.replay_case(case) == case["expect"], "replay equals recording"


@pytest.mark.parametrize("case_id", sorted(COORDINATION_CASES))
def test_coordination_case_changes_outcome_when_its_seam_is_broken(
    case_id: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    case = find_case(case_id)
    assert case is not None, f"the corpus has no case {case_id}"
    target, attribute = seam_target(COORDINATION_CASES[case_id].seam)
    monkeypatch.setattr(target, attribute, broken)

    assert outcome(case) != case.get("expect"), "breaking the seam changes the outcome"


@pytest.mark.parametrize("case_id", sorted(UNREACHED_SEAMS))
def test_coordination_early_return_never_reaches_the_seam_past_its_branch(
    case_id: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    case = find_case(case_id)
    assert case is not None, f"the corpus has no case {case_id}"
    target, attribute = seam_target(UNREACHED_SEAMS[case_id])
    monkeypatch.setattr(target, attribute, broken)

    assert outcome(case) == case.get("expect"), "the case returns before the later seam"


@pytest.mark.parametrize("case_id", sorted(SETTLED_WAITS))
def test_settled_wait_wakes_its_waiter_once_and_is_marked_delivered(case_id: str) -> None:
    expect = expect_of(case_id)
    waits = _waits(case_id)

    assert len(waits) == 1, "the case registers one wait"
    assert waits[0].get("outcome") == SETTLED_WAITS[case_id], "the wait settles with its outcome"
    assert len(calls_named(expect, WAKE_SESSIONS)) == 1, "the waiter is woken once"
    assert waits[0].get("delivered_at") is not None, "the acknowledged wake marks it delivered"


def test_released_wait_names_its_release_message() -> None:
    waits = _waits("coordination-wait-keyed-release-is-released")

    assert len(waits) == 1, "the case registers one wait"
    assert waits[0].get("message_id") is not None, "the release message is recorded"


def test_status_matched_later_records_the_matched_status() -> None:
    waits = _waits("coordination-wait-status-set-matched-later-is-status-matched")

    assert len(waits) == 1, "the case registers one wait"
    assert waits[0].get("matched_status") is not None, "the owner's matched status is recorded"


def test_status_matched_at_registration_answers_with_the_match() -> None:
    case_id = "coordination-wait-status-matched-at-registration-completes-at-once"
    result = result_of(expect_of(case_id)) or {}

    assert result.get("outcome") == "status_matched", "the registration answers matched"
    assert result.get("matched_status") is not None, "with the owner's status"
    assert [wait.get("outcome") for wait in _waits(case_id)] == ["status_matched"]


def test_reply_wait_without_an_owner_waits_on_the_spawning_parent() -> None:
    case_id = "coordination-wait-reply-defaults-to-the-spawning-parent"
    waits = _waits(case_id)
    parents = {
        row.get("id"): row.get("parent_session_id")
        for row in rows_of(expect_of(case_id), "sessions")
    }

    assert (result_of(expect_of(case_id)) or {}).get("outcome") == "waiting", "it is waiting"
    assert len(waits) == 1, "the case registers one wait"
    owner, waiter = waits[0].get("owner_session_id"), waits[0].get("waiter_session_id")
    assert owner is not None and owner == parents.get(waiter), "the owner is the waiter's parent"


def test_cancelled_wait_answers_and_records_cancelled() -> None:
    case_id = "coordination-wait-cancel-by-its-waiter-is-cancelled"

    assert (result_of(expect_of(case_id)) or {}).get("outcome") == "cancelled", "it is cancelled"
    assert [wait.get("outcome") for wait in _waits(case_id)] == ["cancelled"]


def test_repeated_registration_returns_the_one_original_wait() -> None:
    case_id = "coordination-wait-repeated-registration-returns-the-original-wait"
    results = result_of(expect_of(case_id))

    assert isinstance(results, list) and len(results) == 2, "the case registers twice"
    assert results[0].get("wait_id") == results[1].get("wait_id"), "both answer the same wait"
    assert len(_waits(case_id)) == 1, "one wait row is written"


def test_unacknowledged_first_wake_is_retried_until_delivered() -> None:
    case_id = "coordination-delivery-unacked-first-wake-is-retried"
    expect = expect_of(case_id)
    waits = _waits(case_id)

    assert len(calls_named(expect, WAKE_SESSIONS)) == 2, "the unacked wake is attempted again"
    assert len(waits) == 1, "the case registers one wait"
    assert waits[0].get("delivered_at") is not None, "the second, acknowledged wake delivers it"


@pytest.mark.parametrize("case_id", UNSETTLED_WAITS)
def test_unsettled_wait_stays_waiting_and_wakes_nobody(case_id: str) -> None:
    waits = _waits(case_id)

    assert calls_named(expect_of(case_id), WAKE_SESSIONS) == [], "nobody is woken"
    assert [wait.get("outcome") for wait in waits] == ["waiting"], "the wait keeps waiting"
    assert waits[0].get("delivered_at") is None, "nothing is delivered"


def test_relaunch_finalizes_the_successor_and_moves_its_subscribers() -> None:
    case_id = "relaunch-finalizes-the-successor-and-moves-its-subscribers"
    result = result_of(expect_of(case_id)) or {}
    original, successor = _original_and_successor(case_id)
    subscribed = _column(case_id, "completion_subscribers", "completion_id")

    assert result.get("success") is True and result.get("error") is None, "the relaunch succeeds"
    assert _metadata(successor).get(PHASE) == "finalized", "the successor is finalized"
    assert _metadata(original).get(CONSUMED_BY) == successor.get("id"), "the original is consumed"
    assert subscribed and set(subscribed) == {successor.get("id")}, "subscribers move over"


def test_relaunch_of_an_unresolved_definition_is_refused_before_a_successor() -> None:
    case_id = "relaunch-unresolved-definition-is-refused-before-a-successor"
    result = result_of(expect_of(case_id)) or {}
    runs = rows_of(expect_of(case_id), "agent_runs")

    assert result.get("success") is False, "the relaunch is refused"
    assert str(result.get("error", "")).startswith(DEFINITION_UNAVAILABLE), "with its code"
    assert len(runs) == 1, "no successor is written"
    assert _metadata(runs[0]).get(REAP_REQUESTED), "the original is fenced for the reaper"


def test_failed_sandbox_launch_rolls_the_successor_back() -> None:
    case_id = "relaunch-failed-sandbox-launch-rolls-back-the-successor"
    result = result_of(expect_of(case_id)) or {}
    runs = rows_of(expect_of(case_id), "agent_runs")
    bound = [
        row.get("agent_run_id")
        for row in rows_of(expect_of(case_id), "sessions")
        if row.get("agent_run_id") is not None
    ]

    assert result.get("success") is False, "the relaunch fails"
    assert str(result.get("error", "")).startswith(SANDBOX_FAILED), "closed on the sandbox"
    assert len(runs) == 1, "the successor is deleted"
    assert bound == [runs[0].get("id")], "the child session is bound to the original again"


def test_provisional_successor_is_finalized_at_its_first_hook() -> None:
    case_id = "relaunch-provisional-successor-is-finalized-at-its-first-hook"
    result = result_of(expect_of(case_id)) or {}
    original, successor = _original_and_successor(case_id)

    assert result.get("accepted") is True and result.get("managed") is True, "hook accepted"
    assert result.get("run_id") == successor.get("id"), "for the successor"
    assert _metadata(successor).get(PHASE) == "finalized", "the successor is finalized"
    assert _metadata(original).get(CONSUMED_BY) == successor.get("id"), "the original is consumed"


def test_refused_placement_parks_the_successor() -> None:
    case_id = "relaunch-refused-placement-parks-the-successor"
    result = result_of(expect_of(case_id)) or {}
    _original, successor = _original_and_successor(case_id)

    assert result.get("success") is False, "the relaunch is refused"
    assert result.get("error") == PLACEMENT_REFUSED, "without a pane reserver"
    assert successor.get("status") == "cancelled", "the successor is parked"
    assert successor.get("terminal_reason") == "daemon_stop", "as a daemon-stop run"


def test_parked_retry_skips_the_run_at_its_bound_and_counts_the_failed_one() -> None:
    case_id = "relaunch-parked-retry-stops-at-the-failure-bound"
    runs = rows_of(expect_of(case_id), "agent_runs")

    assert result_of(expect_of(case_id)) == 0, "no parked run is relaunched"
    assert len(runs) == 2, "the case seeds a run at the bound and one below it, no successor"
    assert [_metadata(row).get(FAILURE_COUNT) for row in runs] == [FAILURE_BOUND] * 2


@pytest.mark.parametrize(
    "case_id",
    [
        "idle-reprompt-held-by-a-draft-composer-writes-nothing",
        "capacity-reprompt-draft-composer-blocks-attention-without-a-write",
    ],
)
def test_draft_composer_takes_no_write(case_id: str) -> None:
    assert _writes(expect_of(case_id)) == [], "the composer gate holds every write"


def test_held_idle_reprompt_does_not_fail_the_run() -> None:
    case_id = "idle-reprompt-held-by-a-draft-composer-writes-nothing"

    assert result_of(expect_of(case_id)) is False, "the reprompt is not delivered"
    assert _column(case_id, "agent_runs", "status") == ["running"], "the run keeps running"


@pytest.mark.parametrize("case_id", sorted(IDLE_ACTIONS))
def test_idle_path_reprompt_writes_its_actions_in_order(case_id: str) -> None:
    expect = expect_of(case_id)

    assert result_of(expect) in (True, 1), "the reprompt is delivered"
    assert _actions(expect) == IDLE_ACTIONS[case_id], "the writes carry their actions in order"


def test_failed_idle_drain_interrupt_sends_ctrl_c_then_enter() -> None:
    interrupts = [
        call
        for call in _writes(expect_of("idle-reprompt-failed-drain-interrupts-then-sends"))
        if str(call.get("kwargs", {}).get("action_key", "")).startswith("watchdog-interrupt")
    ]

    assert len(interrupts) == 1, "the failed drain is interrupted once"
    assert interrupts[0].get("kwargs", {}).get("steps") == INTERRUPT_STEPS


def test_failed_capacity_sequence_is_counted_without_an_interrupt() -> None:
    case = find_case(CAPACITY_FAILED_SEQUENCE)
    assert case is not None, f"the corpus has no case {CAPACITY_FAILED_SEQUENCE}"
    expect = expect_of(CAPACITY_FAILED_SEQUENCE)

    assert result_of(expect) is True, "the capacity check handled the pane"
    assert _actions(expect) == ["interactive-capacity"], "one sequence is attempted, no interrupt"
    assert all(row.get("state") is None for row in _attention_states(CAPACITY_FAILED_SEQUENCE))
    tagged = [tag.split(":", 1)[-1] for tag in case.get("tags", [])]
    assert CAPACITY_DIVERGENCE in tagged, "the divergence from the reprompt contract is tagged"


def test_undeliverable_idle_reprompt_at_the_bound_fails_the_run() -> None:
    case_id = "idle-reprompt-undeliverable-at-the-bound-fails-the-run"

    assert result_of(expect_of(case_id)) is False, "the reprompt is not delivered"
    assert _column(case_id, "agent_runs", "status") == ["error"], "the run is failed"


def test_draft_composer_blocks_capacity_attention() -> None:
    case_id = "capacity-reprompt-draft-composer-blocks-attention-without-a-write"
    blocked = [row for row in _attention_states(case_id) if row.get("state") == "blocked"]

    assert result_of(expect_of(case_id)) is True, "the capacity check handled the pane"
    assert len(blocked) == 1, "one attention row is blocked"
    assert str(blocked[0].get("fingerprint", "")).startswith("capacity:"), "on the capacity line"


def test_capacity_reprompt_drains_then_sends_the_capacity_prompt() -> None:
    case_id = "capacity-reprompt-drains-the-composer-then-sends-the-capacity-prompt"
    expect = expect_of(case_id)
    writes = _writes(expect)

    assert result_of(expect) is True, "the capacity check handled the pane"
    assert _actions(expect) == ["interactive-capacity"], "one capacity write sequence"
    steps = writes[0].get("kwargs", {}).get("steps") or []
    assert steps[-2:] == [
        ["text", IdleDetector.INTERACTIVE_CAPACITY_REPROMPT_MESSAGE],
        ["key", "enter"],
    ], "the drain keys are followed by the capacity prompt and Enter"
    assert all(row.get("state") is None for row in _attention_states(case_id)), "no block"


def test_capacity_failed_writes_at_the_bound_block_the_provider_failure() -> None:
    case_id = "capacity-reprompt-failed-writes-at-the-bound-block-the-provider-failure"
    blocked = [row for row in _attention_states(case_id) if row.get("state") == "blocked"]

    assert result_of(expect_of(case_id)) is True, "the capacity check handled the pane"
    assert len(blocked) == 1, "one attention row is blocked"
    assert blocked[0].get("reason") == "provider_error", "as a provider failure"


def test_memory_only_subscriber_holds_the_idle_reprompt() -> None:
    expect = expect_of("parked-memory-only-subscriber-holds-the-idle-reprompt")

    assert result_of(expect) == 0, "the parked run is not idle"
    assert _writes(expect) == [], "no reprompt is written"
    assert len(_registry_subscribers(expect)) == 1, "the wait is held in memory"
    assert rows_of(expect, "completion_subscribers") == [], "and nowhere durable"


def test_durable_only_subscriber_does_not_hold_the_idle_reprompt() -> None:
    expect = expect_of("parked-durable-only-subscriber-does-not-hold-the-idle-reprompt")

    assert result_of(expect) == 1, "the idle check reprompts"
    assert "idle-reprompt" in _actions(expect), "the reprompt is written"
    assert len(rows_of(expect, "completion_subscribers")) == 1, "the wait is durable"
    assert _registry_subscribers(expect) == [], "and not in memory"


def test_memory_only_subscriber_skips_the_stuck_intervention() -> None:
    case_id = "parked-memory-only-subscriber-skips-the-stuck-intervention"
    expect = expect_of(case_id)

    assert result_of(expect) == 0, "no stuck run is handled"
    assert _column(case_id, "agent_runs", "status") == ["running"], "the run keeps running"
    assert len(_registry_subscribers(expect)) == 1, "the wait is held in memory"


def test_durable_only_subscriber_does_not_skip_the_stuck_intervention() -> None:
    expect = expect_of("parked-durable-only-subscriber-does-not-skip-the-stuck-intervention")

    assert result_of(expect) == 1, "the stuck run is handled"
    assert len(rows_of(expect, "completion_subscribers")) == 1, "the wait is durable"
    assert _registry_subscribers(expect) == [], "and not in memory"


@pytest.mark.parametrize("case_id", sorted(COORDINATION_CASES))
def test_rerecording_a_coordination_case_reproduces_its_expectation(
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
