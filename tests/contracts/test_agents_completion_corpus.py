"""Agents completion vector family: terminal hand-off, completion waits and ``wait_for_agent``.

The hand-off cases deliver a run's terminal result to its in-memory and durable subscribers:
acknowledged wakes remove their rows, unacknowledged ones keep them, a delivery after a restart
wakes the durable rows directly, the persisted message's content follows the composed result,
concurrent callers coalesce or retry, and the existing-run entry answers for a missing,
non-terminal, failed-wake or closed-admission run. The wait cases block on the completion
registry and on a pipeline wait step, and the ``wait_for_agent`` cases subscribe to a run or
answer from it.

The committed corpus is read through ``agents_completion_corpus``. The required case ids, their
kinds and the production seam each one exercises are constants in this file, so editing the
committed JSON cannot relax them. Every test looks its case up by id and asserts it exists
before reading it, so a missing case fails on that assertion. A case must change outcome when
its seam is broken. Every launch entry point and process signal call is a recording tripwire
for every test here, so no case can start or signal a real process.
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
    CLEANUP,
    CORPUS_DIR,
    NOTIFY,
    REMOVE_SUBSCRIBERS,
    WAIT,
    WAKE_SESSIONS,
    call_order,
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

REPO_ROOT = Path(__file__).resolve().parents[2]
_TD = "gobby.agents.terminal_delivery"
_REG = "gobby.events.completion_registry"
_REGISTRY = "gobby.events.completion_registry:CompletionEventRegistry"
_NOTES = "gobby.events.wake_notifications"
_SUBSCRIBERS = "gobby.agents.completion_subscribers"
_COMPLETION = "gobby.agents.run_completion"
_QUERY = "gobby.mcp_proxy.tools.agents_query_tools"
_PAYLOAD = "gobby.mcp_proxy.tools.agents_result_payload"

HANDOFF_KINDS = ("terminal_delivery", "completion_wait", "wait_for_agent")

HANDOFF_CASES: dict[str, Required] = {
    "delivery-acked-wakes-remove-their-rows": Required(
        "terminal_delivery", (_SUBSCRIBERS, "remove_agent_completion_subscribers")
    ),
    "delivery-unacked-wake-retains-its-row": Required(
        "terminal_delivery", (_REG, "wake_result_is_delivered")
    ),
    "delivery-missing-session-counts-as-delivered": Required(
        "terminal_delivery", (_REG, "wake_result_is_delivered")
    ),
    "delivery-message-persist-failure-retains-its-row": Required(
        "terminal_delivery", (_NOTES, "_notification_exists")
    ),
    "delivery-unregistered-run-removes-no-row": Required(
        "terminal_delivery", (_REGISTRY, "cleanup")
    ),
    "delivery-notify-failure-still-wakes-durable-rows": Required(
        "terminal_delivery", (_TD, "_wake_durable_subscribers")
    ),
    "delivery-after-restart-wakes-durable-rows-once": Required(
        "terminal_delivery", (_REGISTRY, "wake_sessions")
    ),
    "delivery-attempted-session-is-not-woken-twice": Required(
        "terminal_delivery", (_TD, "_wake_durable_subscribers")
    ),
    "delivery-subscriber-read-failure-still-notifies": Required(
        "terminal_delivery", (_TD, "_read_durable_subscribers_safely")
    ),
    "delivery-signoff-message-is-the-persisted-content": Required(
        "terminal_delivery", (_NOTES, "_completion_id")
    ),
    "delivery-continuation-prompt-is-the-persisted-content": Required(
        "terminal_delivery", (_NOTES, "_completion_id")
    ),
    "delivery-plain-result-persists-its-message": Required(
        "terminal_delivery", (_NOTES, "_completion_id")
    ),
    "delivery-repeated-completion-persists-one-message": Required(
        "terminal_delivery", (_NOTES, "_notification_exists")
    ),
    "delivery-concurrent-acked-callers-coalesce": Required(
        "terminal_delivery", (_TD, "_delivery_fully_acknowledged")
    ),
    "delivery-concurrent-caller-reruns-an-unacked-attempt": Required(
        "terminal_delivery", (_TD, "_delivery_fully_acknowledged")
    ),
    "delivery-stopped-owner-loop-keeps-rows": Required(
        "terminal_delivery", (_TD, "run_terminal_delivery")
    ),
    "existing-run-missing-delivers-nothing": Required(
        "terminal_delivery", (_TD, "deliver_existing_terminal_run_unshielded")
    ),
    "existing-run-non-terminal-delivers-nothing": Required(
        "terminal_delivery", (_TD, "deliver_existing_terminal_run_unshielded")
    ),
    "existing-run-with-failed-wakes-returns-true": Required(
        "terminal_delivery", (_TD, "deliver_and_cleanup_terminal_run")
    ),
    "existing-run-with-closed-admission-returns-false": Required(
        "terminal_delivery", (_TD, "shielded_terminal_delivery")
    ),
    "complete-and-notify-delivers-the-composed-result-once": Required(
        "terminal_delivery", (_COMPLETION, "deliver_and_cleanup_terminal_run")
    ),
    "complete-and-notify-missing-run-returns-false": Required(
        "terminal_delivery", (_COMPLETION, "run_terminal_delivery_offload")
    ),
    "completion-wait-returns-the-notified-result": Required(
        "completion_wait", (_REGISTRY, "notify")
    ),
    "completion-wait-after-notify-returns-at-once": Required(
        "completion_wait", (_REGISTRY, "wait")
    ),
    "completion-wait-timeout-evicts-the-registration": Required(
        "completion_wait", (_REGISTRY, "cleanup")
    ),
    "completion-wait-result-evicted-before-resume": Required(
        "completion_wait", (_REGISTRY, "cleanup")
    ),
    "completion-wait-unregistered-id-is-refused": Required("completion_wait", (_REGISTRY, "wait")),
    "completion-wait-resolved-by-terminal-delivery": Required(
        "completion_wait", (_TD, "_deliver_and_cleanup_terminal_run_once")
    ),
    "completion-wait-evicted-by-an-unsubscribed-delivery": Required(
        "completion_wait", (_TD, "_deliver_and_cleanup_terminal_run_once")
    ),
    "pipeline-wait-step-returns-the-completion-result": Required(
        "completion_wait", (_REGISTRY, "wait")
    ),
    "pipeline-wait-step-invalid-timeout-waits-the-default": Required(
        "completion_wait", (_REGISTRY, "wait")
    ),
    "wait-for-agent-terminal-run-returns-its-result": Required(
        "wait_for_agent", (_QUERY, "agent_result_payload")
    ),
    "wait-for-agent-active-run-registers-a-durable-subscription": Required(
        "wait_for_agent", (_QUERY, "subscribe_agent_completion")
    ),
    "wait-for-agent-repeated-call-keeps-one-subscription": Required(
        "wait_for_agent", (_QUERY, "subscribe_agent_completion")
    ),
    "wait-for-agent-active-run-advertises-live-output": Required(
        "wait_for_agent", (_PAYLOAD, "live_output_reference")
    ),
    "wait-for-agent-run-settles-during-subscription": Required(
        "wait_for_agent", (_QUERY, "remove_agent_completion_subscribers")
    ),
    "wait-for-agent-unknown-run-is-refused": Required(
        "wait_for_agent", (_QUERY, "headless_wait_refusal")
    ),
    "wait-for-agent-without-session-context-is-refused": Required(
        "wait_for_agent", (_QUERY, "headless_wait_refusal")
    ),
    "wait-for-agent-services-unavailable-is-refused": Required(
        "wait_for_agent", (_QUERY, "headless_wait_refusal")
    ),
    "wait-for-agent-subscription-persistence-failure-is-refused": Required(
        "wait_for_agent", (_QUERY, "subscribe_agent_completion")
    ),
    "wait-for-agent-headless-run-is-refused": Required(
        "wait_for_agent", (_QUERY, "headless_wait_refusal")
    ),
}
"""The terminal hand-off, completion wait and ``wait_for_agent`` cases, by case id."""

UNREACHED_SEAMS: dict[str, tuple[str, str]] = {
    "existing-run-missing-delivers-nothing": (_TD, "deliver_and_cleanup_terminal_run"),
    "existing-run-non-terminal-delivers-nothing": (_TD, "deliver_and_cleanup_terminal_run"),
    "existing-run-with-closed-admission-returns-false": (
        _TD,
        "deliver_existing_terminal_run_unshielded",
    ),
    "complete-and-notify-missing-run-returns-false": (
        _COMPLETION,
        "deliver_and_cleanup_terminal_run",
    ),
    "wait-for-agent-terminal-run-returns-its-result": (_QUERY, "subscribe_agent_completion"),
    "wait-for-agent-unknown-run-is-refused": (_QUERY, "agent_result_payload"),
    "wait-for-agent-without-session-context-is-refused": (_QUERY, "subscribe_agent_completion"),
    "wait-for-agent-services-unavailable-is-refused": (_QUERY, "subscribe_agent_completion"),
    "wait-for-agent-headless-run-is-refused": (_QUERY, "agent_result_payload"),
}
"""Cases whose branch returns early, and a seam past that return the case must never reach.

Breaking the case's own seam shows the path ran; breaking this one must leave the replay
equal to the recording, which shows the case answers from the branch it names.
"""

UNDELIVERED_EXISTING_RUNS = (
    "existing-run-missing-delivers-nothing",
    "existing-run-non-terminal-delivers-nothing",
    "existing-run-with-closed-admission-returns-false",
    "complete-and-notify-missing-run-returns-false",
)
"""Cases whose entry answers ``False`` and notifies nobody."""

PERSISTED_CONTENT: dict[str, tuple[str, ...]] = {
    "delivery-signoff-message-is-the-persisted-content": ("result", "signoff_message"),
    "delivery-continuation-prompt-is-the-persisted-content": ("continuation_prompt",),
    "delivery-plain-result-persists-its-message": ("message",),
}
"""Each content case and the input path of the text its one persisted message carries."""

WAIT_ERRORS: dict[str, str] = {
    "completion-wait-timeout-evicts-the-registration": "TimeoutError",
    "completion-wait-result-evicted-before-resume": "CompletionResultEvictedError",
    "completion-wait-evicted-by-an-unsubscribed-delivery": "CompletionResultEvictedError",
    "completion-wait-unregistered-id-is-refused": "KeyError",
}
"""Each completion wait that raises and the error type it records."""

NOTIFIED_WAITS = (
    "completion-wait-returns-the-notified-result",
    "completion-wait-after-notify-returns-at-once",
    "pipeline-wait-step-returns-the-completion-result",
)
"""Waits that answer with the result their case notifies."""

WAIT_FOR_AGENT_REFUSALS: dict[str, str] = {
    "wait-for-agent-without-session-context-is-refused": "missing_session_context",
    "wait-for-agent-services-unavailable-is-refused": "completion_services_unavailable",
    "wait-for-agent-subscription-persistence-failure-is-refused": (
        "subscription_persistence_failed"
    ),
    "wait-for-agent-headless-run-is-refused": "headless_agent_run",
}
"""Each refused ``wait_for_agent`` call and the error code it records."""

SUBSCRIBED_WAITS = (
    "wait-for-agent-active-run-registers-a-durable-subscription",
    "wait-for-agent-repeated-call-keeps-one-subscription",
)
"""``wait_for_agent`` calls on an active run, which leave one durable subscription."""

UNSUBSCRIBED_DELIVERY = "completion-wait-evicted-by-an-unsubscribed-delivery"
WAITER_EVICTED = "completion-waiter-evicted-on-delivery"
"""The tag marking the waiter's lost result as a divergence the port must not keep."""

DEFAULT_WAIT_STEP_TIMEOUT = 600.0
REPOST_TIMER = "retained_row_repost_timer"
REPOST_NEEDLE = "every 5 seconds"
MIN_CASES = len(HANDOFF_CASES)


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
        "schema_version": agents_completion_corpus.SCHEMA_VERSION,
        "layer": agents_completion_corpus.LAYER,
        "case_kinds": list(HANDOFF_KINDS),
        "cannot_record": [],
    }


def _valid_case(case_id: str) -> dict[str, Any]:
    return {
        "id": case_id,
        "kind": "terminal_delivery",
        "provenance": "synthetic",
        "input": {"agent_name": "synthetic-agent"},
        "expect": {},
    }


def _offending_corpus(offender: str) -> tuple[dict[str, Any], list[dict[str, Any]], str]:
    """Return ``(manifest, cases, needle)``: a corpus whose one defect names ``needle``."""
    manifest = _valid_manifest()
    if offender == "stale_schema_version":
        return {**manifest, "schema_version": 0}, [], "schema_version"
    if offender == "wrong_layer":
        return {**manifest, "layer": "synthetic-layer"}, [], "synthetic-layer"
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
    corpus = root / "agents_completion"
    (corpus / "cases").mkdir(parents=True)
    (corpus / "manifest.json").write_text(json.dumps(manifest))
    (corpus / "cases" / "synthetic.json").write_text(json.dumps({"cases": cases}))
    return corpus


def _case_files(corpus: Path) -> dict[str, str]:
    return {path.name: path.read_text() for path in sorted((corpus / "cases").glob("*.json"))}


def _input_at(case_id: str, path: tuple[str, ...]) -> object:
    value: object = input_of(case_id)
    for key in path:
        assert isinstance(value, Mapping), f"{case_id} input has no {'.'.join(path)}"
        value = value.get(key)
    return value


def _contents(expect: Mapping[str, Any]) -> list[object]:
    return [row.get("content") for row in rows_of(expect, "inter_session_messages")]


@pytest.mark.parametrize(
    "offender",
    [
        "stale_schema_version",
        "wrong_layer",
        "unknown_kind",
        "recorded_provenance",
        "duplicate_id",
        "name",
    ],
)
def test_loader_refuses_a_corpus_and_names_its_offender(offender: str, tmp_path: Path) -> None:
    manifest, cases, needle = _offending_corpus(offender)
    corpus = _write_corpus(tmp_path, manifest, cases)

    with pytest.raises(ValueError, match=needle):
        agents_completion_corpus.load_corpus(corpus)


def test_manifest_declares_the_handoff_kinds_and_cases() -> None:
    manifest, _cases = _committed()

    assert manifest.get("layer") == agents_completion_corpus.LAYER, "the manifest names the family"
    assert manifest.get("schema_version") == agents_completion_corpus.SCHEMA_VERSION
    kinds = set(manifest.get("case_kinds", []))
    assert sorted(set(HANDOFF_KINDS) - kinds) == [], "every hand-off and wait kind is declared"
    missing = sorted(set(HANDOFF_CASES) - set(manifest.get("required", {}).get("case", [])))
    assert missing == [], "the manifest lists every required hand-off and wait case"


def test_retained_row_repost_timer_is_listed_as_cannot_record_with_its_plan() -> None:
    manifest, _cases = _committed()
    entries = [
        entry for entry in manifest.get("cannot_record", []) if entry.get("code") == REPOST_TIMER
    ]

    assert len(entries) == 1, "the repost timer Python lacks has one cannot_record entry"
    plan, _, line = str(entries[0].get("citation", "")).rpartition(":")
    assert plan.endswith(".md") and line.isdigit(), "the entry cites a line of its plan"
    assert entries[0].get("reason"), "the entry says why Python cannot record it"
    assert REPOST_NEEDLE in (REPO_ROOT / plan).read_text(), "the cited plan defines the timer"


@pytest.mark.parametrize("case_id", sorted(HANDOFF_CASES))
def test_handoff_case_is_declared_with_its_kind_and_replays_to_its_recording(
    case_id: str,
) -> None:
    case = find_case(case_id)

    assert case is not None, f"the corpus has no case {case_id}"
    assert case.get("kind") == HANDOFF_CASES[case_id].kind, "the case has its required kind"
    assert "expect" in case, "the case carries its recorded output"
    assert agents_completion_corpus.replay_case(case) == case["expect"], "replay equals recording"


@pytest.mark.parametrize("case_id", sorted(HANDOFF_CASES))
def test_handoff_case_changes_outcome_when_its_seam_is_broken(
    case_id: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    case = find_case(case_id)
    assert case is not None, f"the corpus has no case {case_id}"
    target, attribute = seam_target(HANDOFF_CASES[case_id].seam)
    monkeypatch.setattr(target, attribute, broken)

    assert outcome(case) != case.get("expect"), "breaking the seam changes the outcome"


@pytest.mark.parametrize("case_id", sorted(UNREACHED_SEAMS))
def test_early_return_case_never_reaches_the_seam_past_its_branch(
    case_id: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    case = find_case(case_id)
    assert case is not None, f"the corpus has no case {case_id}"
    target, attribute = seam_target(UNREACHED_SEAMS[case_id])
    monkeypatch.setattr(target, attribute, broken)

    assert outcome(case) == case.get("expect"), "the case returns before the later seam"


def test_acked_wakes_remove_their_rows_between_notify_and_cleanup() -> None:
    expect = expect_of("delivery-acked-wakes-remove-their-rows")

    assert rows_of(expect, "completion_subscribers") == [], "every acked row is removed"
    assert call_order(expect, (NOTIFY, REMOVE_SUBSCRIBERS, CLEANUP)) == [
        NOTIFY,
        REMOVE_SUBSCRIBERS,
        CLEANUP,
    ], "the registry is notified, then the rows removed, then the registration evicted"


@pytest.mark.parametrize(
    "case_id",
    [
        "delivery-unacked-wake-retains-its-row",
        "delivery-message-persist-failure-retains-its-row",
        "existing-run-with-failed-wakes-returns-true",
    ],
)
def test_unacknowledged_wake_keeps_its_subscriber_row(case_id: str) -> None:
    expect = expect_of(case_id)

    assert len(rows_of(expect, "completion_subscribers")) == 1, "the unacked row is kept"
    assert len(calls_named(expect, CLEANUP)) == 1, "the registration is still evicted once"


def test_missing_session_wake_counts_as_delivered_and_removes_its_row() -> None:
    expect = expect_of("delivery-missing-session-counts-as-delivered")

    assert rows_of(expect, "completion_subscribers") == [], "a missing session's row is removed"


def test_persist_failure_writes_no_message() -> None:
    expect = expect_of("delivery-message-persist-failure-retains-its-row")

    assert rows_of(expect, "inter_session_messages") == [], "no notification is persisted"


def test_unregistered_run_notifies_into_nothing_and_removes_no_row() -> None:
    expect = expect_of("delivery-unregistered-run-removes-no-row")

    assert result_of(expect) is None, "the registry returns no delivery map"
    assert calls_named(expect, REMOVE_SUBSCRIBERS) == [], "no subscriber row is removed"
    assert len(calls_named(expect, CLEANUP)) == 1, "the registration is evicted once"


def test_notify_failure_wakes_the_durable_rows_and_keeps_the_registration() -> None:
    expect = expect_of("delivery-notify-failure-still-wakes-durable-rows")

    assert len(calls_named(expect, WAKE_SESSIONS)) == 1, "the durable rows are woken directly"
    assert calls_named(expect, CLEANUP) == [], "a failed notify evicts no registration"


@pytest.mark.parametrize(
    "case_id",
    [
        "delivery-after-restart-wakes-durable-rows-once",
        "delivery-attempted-session-is-not-woken-twice",
    ],
)
def test_each_subscriber_gets_one_persisted_message(case_id: str) -> None:
    expect = expect_of(case_id)

    sessions = [row.get("to_session") for row in rows_of(expect, "inter_session_messages")]
    assert len(sessions) == 2, "both subscribers get a notification"
    assert len(set(sessions)) == len(sessions), "no subscriber is woken twice"
    assert rows_of(expect, "completion_subscribers") == [], "every acked row is removed"


def test_subscriber_read_failure_still_notifies_the_registry() -> None:
    expect = expect_of("delivery-subscriber-read-failure-still-notifies")

    assert len(calls_named(expect, NOTIFY)) == 1, "the in-memory path still notifies"
    assert isinstance(result_of(expect), dict), "the registry's delivery map is returned"


@pytest.mark.parametrize("case_id", sorted(PERSISTED_CONTENT))
def test_persisted_message_carries_its_composed_content(case_id: str) -> None:
    expect = expect_of(case_id)
    wanted = _input_at(case_id, PERSISTED_CONTENT[case_id])

    assert isinstance(wanted, str) and wanted, "the case composes a non-empty text"
    assert _contents(expect) == [wanted], "the one persisted message carries that text"


def test_repeated_completion_persists_one_message() -> None:
    expect = expect_of("delivery-repeated-completion-persists-one-message")

    assert len(rows_of(expect, "inter_session_messages")) == 1, "the repeat is deduplicated"


def test_concurrent_acked_callers_share_one_notification() -> None:
    expect = expect_of("delivery-concurrent-acked-callers-coalesce")

    assert len(calls_named(expect, NOTIFY)) == 1, "the second caller joins the first attempt"


def test_concurrent_caller_reruns_an_unacknowledged_attempt() -> None:
    expect = expect_of("delivery-concurrent-caller-reruns-an-unacked-attempt")

    assert len(calls_named(expect, NOTIFY)) == 2, "the second caller makes its own attempt"


def test_stopped_owner_loop_refuses_and_keeps_the_rows() -> None:
    expect = expect_of("delivery-stopped-owner-loop-keeps-rows")

    assert error_type(expect) == "TerminalDeliveryAdmissionClosedError", "the delivery refuses"
    assert calls_named(expect, NOTIFY) == [], "nobody is notified"
    assert len(rows_of(expect, "completion_subscribers")) == 1, "the row is kept"


@pytest.mark.parametrize("case_id", UNDELIVERED_EXISTING_RUNS)
def test_undelivered_run_answers_false_and_notifies_nobody(case_id: str) -> None:
    expect = expect_of(case_id)

    assert result_of(expect) is False, "the entry answers False"
    assert calls_named(expect, NOTIFY) == [], "nobody is notified"


def test_terminal_run_with_failed_wakes_still_answers_true() -> None:
    expect = expect_of("existing-run-with-failed-wakes-returns-true")

    assert result_of(expect) is True, "a terminal run answers True whatever its wakes did"


def test_completed_run_delivers_its_composed_result_once() -> None:
    case_id = "complete-and-notify-delivers-the-composed-result-once"
    expect = expect_of(case_id)
    signoff = _input_at(case_id, ("notify_result", "signoff_message"))

    assert result_of(expect) is True, "the run is completed"
    assert [row.get("status") for row in rows_of(expect, "agent_runs")] == ["success"]
    assert len(calls_named(expect, NOTIFY)) == 1, "the registry is notified once"
    assert isinstance(signoff, str) and signoff, "the case composes a signoff message"
    assert _contents(expect) == [signoff], "the persisted message carries the signoff message"


@pytest.mark.parametrize("case_id", NOTIFIED_WAITS)
def test_wait_answers_with_the_notified_result(case_id: str) -> None:
    expect = expect_of(case_id)
    status = _input_at(case_id, ("result", "status"))

    assert isinstance(status, str) and status, "the case notifies a result with a status"
    assert (result_of(expect) or {}).get("status") == status, "the wait returns that result"


@pytest.mark.parametrize("case_id", sorted(WAIT_ERRORS))
def test_failed_wait_records_its_error_type(case_id: str) -> None:
    expect = expect_of(case_id)

    assert error_type(expect) == WAIT_ERRORS[case_id], "the wait raises its error"


def test_timed_out_wait_evicts_its_registration() -> None:
    expect = expect_of("completion-wait-timeout-evicts-the-registration")

    assert (expect.get("registry") or {}).get("registered") == [], "the registration is gone"


def test_wait_is_resolved_by_the_terminal_delivery_of_its_run() -> None:
    expect = expect_of("completion-wait-resolved-by-terminal-delivery")
    statuses = [row.get("status") for row in rows_of(expect, "agent_runs")]

    assert len(statuses) == 1, "the case seeds one run"
    assert (result_of(expect) or {}).get("status") == statuses[0], "the wait gets its status"


def test_unsubscribed_delivery_evicts_the_result_its_notify_released() -> None:
    case = find_case(UNSUBSCRIBED_DELIVERY)
    assert case is not None, f"the corpus has no case {UNSUBSCRIBED_DELIVERY}"
    expect = case.get("expect", {})
    notified = calls_named(expect, NOTIFY)

    assert error_type(expect) == "CompletionResultEvictedError", "the waiter loses the result"
    assert call_order(expect, (WAIT, NOTIFY, CLEANUP)) == [WAIT, NOTIFY, CLEANUP], (
        "the waiter blocks, then the delivery notifies, then it evicts the registration"
    )
    assert len(notified) == 1, "the delivery notifies once"
    kwargs = notified[0].get("kwargs", {})
    status = _input_at(UNSUBSCRIBED_DELIVERY, ("result", "status"))
    assert (kwargs.get("result") or {}).get("status") == status, "the result is notified"
    assert kwargs.get("durable_subscriber_count") == 0, "no durable row is read"
    assert calls_named(expect, "wake") == [], "nobody is woken"
    assert calls_named(expect, REMOVE_SUBSCRIBERS) == [], "no subscriber row is removed"
    assert (expect.get("registry") or {}).get("registered") == [], "the registration is gone"
    tagged = [tag.split(":", 1)[-1] for tag in case.get("tags", [])]
    assert WAITER_EVICTED in tagged, "the lost result is tagged as a divergence"


def test_wait_step_with_an_invalid_timeout_waits_the_default() -> None:
    expect = expect_of("pipeline-wait-step-invalid-timeout-waits-the-default")
    waits = calls_named(expect, WAIT)

    assert len(waits) == 1, "the step waits once"
    assert waits[0].get("kwargs", {}).get("timeout") == DEFAULT_WAIT_STEP_TIMEOUT


def test_wait_for_agent_on_a_terminal_run_answers_without_a_subscription() -> None:
    expect = expect_of("wait-for-agent-terminal-run-returns-its-result")
    result = result_of(expect) or {}

    assert result.get("completed") is True, "the terminal run answers at once"
    assert result.get("notification_registered") is False, "no notification is registered"
    assert rows_of(expect, "completion_subscribers") == [], "no subscription row is written"


@pytest.mark.parametrize("case_id", SUBSCRIBED_WAITS)
def test_wait_for_agent_on_an_active_run_leaves_one_subscription(case_id: str) -> None:
    expect = expect_of(case_id)
    result = result_of(expect) or {}

    assert result.get("completed") is False, "the active run is not complete"
    assert result.get("notification_registered") is True, "a notification is registered"
    assert len(rows_of(expect, "completion_subscribers")) == 1, "one durable row is written"
    assert len((expect.get("registry") or {}).get("registered", [])) == 1


def test_wait_for_agent_on_an_active_run_advertises_live_output() -> None:
    expect = expect_of("wait-for-agent-active-run-advertises-live-output")
    live = (result_of(expect) or {}).get("live_output") or {}

    assert live.get("available") is True, "the active terminal run's live output is available"
    assert live.get("retrieval_tool") == "get_agent_live_output", "the tool to read it is named"


def test_run_settling_during_subscription_is_answered_and_unsubscribed() -> None:
    expect = expect_of("wait-for-agent-run-settles-during-subscription")
    result = result_of(expect) or {}

    assert result.get("completed") is True, "the settled run answers"
    assert result.get("notification_registered") is False, "no notification stays registered"
    assert rows_of(expect, "completion_subscribers") == [], "the fresh row is removed"
    assert (expect.get("registry") or {}).get("registered") == [], "the registration is evicted"


def test_wait_for_agent_on_an_unknown_run_is_refused_as_not_found() -> None:
    result = result_of(expect_of("wait-for-agent-unknown-run-is-refused")) or {}

    assert result.get("success") is False, "the wait is refused"
    assert "not found" in str(result.get("error")), "the refusal says the run is not found"


@pytest.mark.parametrize("case_id", sorted(WAIT_FOR_AGENT_REFUSALS))
def test_refused_wait_for_agent_records_its_error_code(case_id: str) -> None:
    expect = expect_of(case_id)
    result = result_of(expect) or {}

    assert result.get("success") is False, "the wait is refused"
    assert result.get("error_code") == WAIT_FOR_AGENT_REFUSALS[case_id], "with its code"
    assert rows_of(expect, "completion_subscribers") == [], "no subscription row is left"


def test_every_definition_name_in_the_cases_is_synthetic() -> None:
    _manifest, cases = _committed()

    assert len(cases) >= MIN_CASES, f"the corpus holds at least {MIN_CASES} cases"
    offenders = [
        (case["id"], key, value)
        for case in cases
        for key, value in _strings_under(case, agents_completion_corpus.NAME_KEYS)
        if isinstance(value, str)
        and value != "default"
        and not value.startswith(agents_completion_corpus.SYNTHETIC_PREFIX)
    ]
    assert offenders == [], "every definition name a case carries is synthetic"


def test_recording_without_the_flag_leaves_the_case_files_untouched(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _manifest, committed = _committed()
    assert len(committed) >= MIN_CASES, f"the corpus holds at least {MIN_CASES} cases"
    copy_dir = tmp_path / "agents_completion"
    shutil.copytree(CORPUS_DIR, copy_dir)
    before = _case_files(copy_dir)

    monkeypatch.delenv("GOBBY_CORPUS_RECORD", raising=False)
    agents_completion_corpus.record_corpus(copy_dir)

    assert _case_files(copy_dir) == before, "without the record flag the case files are untouched"


@pytest.mark.parametrize("case_id", sorted(HANDOFF_CASES))
def test_rerecording_a_handoff_case_reproduces_its_expectation(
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
