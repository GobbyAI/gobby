"""Sessions lifecycle handoff cases: set_handoff, compact delivery, web chat, expire and fresh
sessions.

The committed corpus is read through ``sessions_lifecycle_corpus.load_corpus``, the loader the
family test checks. The operations each of these kinds must declare and the required case ids
are constants in this file, so editing the committed JSON cannot relax them.

Each required case must be present with its declared kind and operation, must replay to its
recorded ``expect``, and must change outcome when the production path it exercises is broken.
That path is derived here from the case's kind and operation, never read from the case. A broken
path is replaced in every loaded module that binds it (a class method on its class). Every test
asserts the required-case floor before it checks anything, so an empty corpus fails rather than
passing vacuously.

Answer shapes these tests read from ``expect``:

- ``tool_result``: the dict ``set_handoff`` returned (set_handoff and web_chat cases).
- ``terminal_calls``: each pane call in order, ``{"method": ..., ...}`` with the method's
  arguments; a ``type_text`` entry carries its ``text``.
- ``route``: the expire route's JSON body; ``signals``: every signal the case sent to a process.

The set_handoff gates recorded here are the ones a live MCP call cannot reach without a pane,
an agent run, an interrupt observer, a pending compact attempt, an expired-session reconcile or
a staging failure.
"""

from __future__ import annotations

import contextlib
import importlib
import sys
from collections.abc import Iterator
from typing import Any, NoReturn
from unittest import mock

import pytest

from tests.contracts import sessions_lifecycle_corpus

# The operations each handoff, web-chat, expire and fresh-session kind must declare.
HANDOFF_OPERATIONS: dict[str, tuple[str, ...]] = {
    "set_handoff": ("gate", "reuse", "stage", "claim", "restore"),
    "compact_delivery": (
        "classify",
        "post_tool",
        "deliver",
        "ladder",
        "failure",
        "restart",
        "stop",
    ),
    "web_chat": ("registry_unavailable", "compact", "queued_drain"),
    "expire": ("route", "tracked", "untracked"),
    "fresh_session": ("successor", "spawned_clear", "operator_clear", "retire_legacy"),
}


def _required(kind: str, operation: str) -> dict[str, str]:
    return {"kind": kind, "operation": operation}


# Each required case id with the kind and operation its committed case must carry.
HANDOFF_CASES: dict[str, dict[str, str]] = {
    "set_handoff_gate_headless_agent_run": _required("set_handoff", "gate"),
    "set_handoff_gate_terminal_target_unavailable": _required("set_handoff", "gate"),
    "set_handoff_gate_terminal_target_not_live": _required("set_handoff", "gate"),
    "set_handoff_gate_expired_reactivation_refused": _required("set_handoff", "gate"),
    "set_handoff_gate_interrupt_observation_unavailable": _required("set_handoff", "gate"),
    "set_handoff_gate_staging_refused_during_shutdown": _required("set_handoff", "gate"),
    "set_handoff_reuses_pending_compact_attempt": _required("set_handoff", "reuse"),
    "set_handoff_stages_compact_claude": _required("set_handoff", "stage"),
    "set_handoff_stages_compress_droid": _required("set_handoff", "stage"),
    "set_handoff_claim_marks_dispatch_started": _required("set_handoff", "claim"),
    "set_handoff_claim_rejects_duplicate": _required("set_handoff", "claim"),
    "set_handoff_restore_keeps_staged_row": _required("set_handoff", "restore"),
    "compact_delivery_classify_ignores_unstaged_completion": _required(
        "compact_delivery", "classify"
    ),
    "compact_delivery_post_tool_delivers_with_terminal_calls": _required(
        "compact_delivery", "post_tool"
    ),
    "compact_delivery_post_tool_unclaimed_attempt_fails": _required(
        "compact_delivery", "post_tool"
    ),
    "compact_delivery_seat_left_refused": _required("compact_delivery", "deliver"),
    "compact_delivery_boundary_unconfirmed": _required("compact_delivery", "deliver"),
    "compact_delivery_ladder_interrupts_live_turn": _required("compact_delivery", "ladder"),
    "compact_delivery_ladder_rejected_command_not_retyped": _required("compact_delivery", "ladder"),
    "compact_delivery_failure_keeps_retry_guidance": _required("compact_delivery", "failure"),
    "compact_delivery_failure_abandoned_after_second": _required("compact_delivery", "failure"),
    "compact_delivery_restart_redelivers_dead_dispatch": _required("compact_delivery", "restart"),
    "compact_delivery_stop_recovers_staged_attempt": _required("compact_delivery", "stop"),
    "web_chat_registry_unavailable": _required("web_chat", "registry_unavailable"),
    "web_chat_idle_compact_delivered": _required("web_chat", "compact"),
    "web_chat_active_turn_compact_queued": _required("web_chat", "compact"),
    "web_chat_failed_drain_restores_prior_status": _required("web_chat", "compact"),
    "web_chat_queued_compact_drained_after_turn": _required("web_chat", "queued_drain"),
    "web_chat_queued_compact_failure_restores": _required("web_chat", "queued_drain"),
    "expire_already_expired": _required("expire", "route"),
    "expire_without_terminal": _required("expire", "route"),
    "expire_tracked_terminal_killed": _required("expire", "tracked"),
    "expire_tracked_kill_failure_no_fallback": _required("expire", "tracked"),
    "expire_untracked_identity_mismatch": _required("expire", "untracked"),
    "fresh_session_clear_retires_predecessor": _required("fresh_session", "successor"),
    "fresh_session_new_releases_claims_without_completion": _required("fresh_session", "successor"),
    "fresh_session_spawned_clear_tears_down_without_successor": _required(
        "fresh_session", "spawned_clear"
    ),
    "fresh_session_operator_clear_resets_identity": _required("fresh_session", "operator_clear"),
    "fresh_session_retires_legacy_clear_attempt": _required("fresh_session", "retire_legacy"),
    "fresh_session_retires_orphan_pull_gate": _required("fresh_session", "retire_legacy"),
}
_TERMINAL_TOOLS = "gobby.mcp_proxy.tools.sessions._terminal"
_HANDOFF = "gobby.sessions.handoff"
_DELIVERY_HOOK = "gobby.hooks.terminal_handoff_delivery"
_WEB_CHAT = ("gobby.servers.websocket.chat.session_registry", "WebChatSessionRegistry")
# Production paths broken per (kind, operation), as (module, attribute) pairs. A dotted
# attribute names a method on a class.
HANDOFF_SEAMS: dict[tuple[str, str], tuple[str, str]] = {
    ("set_handoff", "gate"): (_TERMINAL_TOOLS, "_resolve_session_for_compaction"),
    ("set_handoff", "reuse"): (
        "gobby.sessions.compact_continuation_store",
        "pending_compact_attempt",
    ),
    ("set_handoff", "stage"): (_HANDOFF, "stage_handoff_attempt"),
    ("set_handoff", "claim"): (_HANDOFF, "claim_staged_handoff_delivery"),
    ("set_handoff", "restore"): (_HANDOFF, "restore_handoff_attempt"),
    ("compact_delivery", "classify"): (_DELIVERY_HOOK, "classify_set_handoff_completion"),
    ("compact_delivery", "post_tool"): (_DELIVERY_HOOK, "schedule_terminal_handoff_delivery"),
    ("compact_delivery", "deliver"): (
        "gobby.mcp_proxy.tools.sessions._terminal_handoff_delivery",
        "deliver_staged_compact_handoff",
    ),
    ("compact_delivery", "ladder"): (
        "gobby.mcp_proxy.tools.sessions._terminal_compaction",
        "_send_terminal_compaction_command_locked",
    ),
    ("compact_delivery", "failure"): (_DELIVERY_HOOK, "_compensate_delivery_failure"),
    ("compact_delivery", "restart"): (_DELIVERY_HOOK, "resume_dead_handoff_dispatches"),
    ("compact_delivery", "stop"): (_DELIVERY_HOOK, "schedule_staged_handoff_on_stop"),
    ("web_chat", "registry_unavailable"): (_TERMINAL_TOOLS, "_resolve_session_for_compaction"),
    ("web_chat", "compact"): (_WEB_CHAT[0], f"{_WEB_CHAT[1]}.compact_session"),
    ("web_chat", "queued_drain"): (_WEB_CHAT[0], f"{_WEB_CHAT[1]}._on_active_task_done"),
    ("expire", "route"): ("gobby.servers.routes.sessions.lifecycle", "register_lifecycle_routes"),
    ("expire", "tracked"): ("gobby.terminals.termination", "kill_terminal"),
    ("expire", "untracked"): ("gobby.sessions.terminal_kill", "kill_terminal_session"),
    ("fresh_session", "successor"): (
        "gobby.storage.sessions._terminal_lineage",
        "_TerminalLineageMixin.bind_native_clear_successor",
    ),
    ("fresh_session", "spawned_clear"): (
        "gobby.hooks.event_handlers.clear_identity",
        "stop_spawned_clear",
    ),
    ("fresh_session", "operator_clear"): (
        "gobby.hooks.event_handlers.clear_identity",
        "reset_operator_identity",
    ),
    ("fresh_session", "retire_legacy"): (
        "gobby.sessions.handoff_retirement",
        "retire_legacy_clear_handoff",
    ),
}
# The keys of a staged set_handoff result, exactly.
STAGED_RESULT_KEYS = frozenset(
    {
        "success",
        "handoff_staged",
        "delivery_pending",
        "attempt_id",
        "session_id",
        "clear_session",
        "command",
        "cli",
        "via",
    }
)
# Each staging case's CLI and the compaction command it stages.
STAGED_COMMANDS = {
    "set_handoff_stages_compact_claude": ("claude", "/compact"),
    "set_handoff_stages_compress_droid": ("droid", "/compress"),
}
# Each gate case whose refusal code is fixed by Python, with that code.
GATE_ERROR_CODES = {
    "set_handoff_gate_headless_agent_run": "headless_agent_run",
    "set_handoff_gate_terminal_target_unavailable": "terminal_target_unavailable",
    "set_handoff_gate_terminal_target_not_live": "terminal_target_not_live",
    "set_handoff_gate_expired_reactivation_refused": "compact_identity_conflict",
    "set_handoff_gate_interrupt_observation_unavailable": "interrupt_observation_unavailable",
    "set_handoff_gate_staging_refused_during_shutdown": "staging_failed",
}
# Commands that would start a fresh session; no recorded pane call may type one.
FRESH_SESSION_COMMANDS = frozenset({"/clear", "/new"})
# Each expire case with the ``terminal_killed`` its route body must report.
EXPIRE_KILLED = {
    "expire_without_terminal": False,
    "expire_tracked_terminal_killed": True,
    "expire_tracked_kill_failure_no_fallback": False,
    "expire_untracked_identity_mismatch": False,
}
# Cases whose seeded process ids reach a kill path.
PROCESS_CASES = (
    "expire_untracked_identity_mismatch",
    "fresh_session_spawned_clear_tears_down_without_successor",
)
# Above the largest pid any supported host can allocate, so no seeded pid names a process.
MAX_HOST_PID = 4_194_304
# Text no recorded lifecycle answer contains, so a broken path cannot pass as recorded output.
BROKEN_PATH = "corpus reach check: production path broken"


class _PathBrokenError(BaseException):
    """Raised by a production path the reach check has broken.

    It derives from ``BaseException`` so no ``except Exception`` handler on the handoff paths
    can swallow it and hide that the broken path ran.
    """


def _broken(*_args: object, **_kwargs: object) -> NoReturn:
    raise _PathBrokenError(BROKEN_PATH)


def _handoff_cases() -> dict[str, dict[str, Any]]:
    """The committed required cases, after asserting every required id is present."""
    _manifest, cases = sessions_lifecycle_corpus.load_corpus(sessions_lifecycle_corpus.CORPUS_DIR)
    committed = {str(case["id"]): case for case in cases}
    missing = sorted(set(HANDOFF_CASES) - set(committed))
    assert not missing, f"{len(missing)} required handoff lifecycle cases are missing: {missing}"
    return {case_id: committed[case_id] for case_id in HANDOFF_CASES}


def _expect(case: dict[str, Any]) -> dict[str, Any]:
    expect = case.get("expect")
    return expect if isinstance(expect, dict) else {}


def _seam(case: dict[str, Any]) -> tuple[object, str]:
    """The ``(owner, attribute)`` a case's kind and operation exercise."""
    module_name, dotted = HANDOFF_SEAMS[(str(case.get("kind")), str(case.get("operation")))]
    owner: object = importlib.import_module(module_name)
    *classes, attribute = dotted.split(".")
    for name in classes:
        owner = getattr(owner, name)
    return owner, attribute


@contextlib.contextmanager
def _path_broken(owner: object, attribute: str) -> Iterator[None]:
    """Break ``owner.attribute``; a module function is broken in every module that binds it."""
    with contextlib.ExitStack() as stack:
        if isinstance(owner, type):
            stack.enter_context(mock.patch.object(owner, attribute, _broken))
        else:
            original = getattr(owner, attribute)
            for module in list(sys.modules.values()):
                if getattr(module, "__dict__", {}).get(attribute) is original:
                    stack.enter_context(mock.patch.object(module, attribute, _broken))
        yield


def _outcome(case: dict[str, Any]) -> object:
    try:
        return sessions_lifecycle_corpus.replay_case(case)
    except _PathBrokenError:
        return BROKEN_PATH


def test_committed_manifest_declares_the_handoff_operations() -> None:
    manifest, _cases = sessions_lifecycle_corpus.load_corpus(sessions_lifecycle_corpus.CORPUS_DIR)
    declared = manifest.get("operations", {})
    missing = {
        kind: sorted(set(ops) - set(declared.get(kind, [])))
        for kind, ops in HANDOFF_OPERATIONS.items()
        if set(ops) - set(declared.get(kind, []))
    }
    assert not missing, f"the committed manifest lacks handoff operations {missing}"


def test_committed_corpus_carries_the_handoff_cases() -> None:
    cases = _handoff_cases()
    wrong = [
        f"{case_id}: {field} {cases[case_id].get(field)!r} is not {value!r}"
        for case_id, fields in HANDOFF_CASES.items()
        for field, value in fields.items()
        if cases[case_id].get(field) != value
    ]
    assert not wrong, f"handoff lifecycle cases with the wrong attributes: {wrong}"


# Each replaying test runs one required case, so a test's time is one case's replay.
@pytest.mark.parametrize("case_id", sorted(HANDOFF_CASES))
def test_handoff_case_replays_to_its_recorded_expect(case_id: str) -> None:
    case = _handoff_cases()[case_id]
    assert "expect" in case, f"{case_id}: the committed case has no recorded expect"
    assert sessions_lifecycle_corpus.replay_case(case) == case["expect"], (
        f"{case_id}: the replay differs from the recorded expect"
    )


@pytest.mark.parametrize("case_id", sorted(HANDOFF_CASES))
def test_handoff_case_changes_outcome_when_its_path_is_broken(case_id: str) -> None:
    case = _handoff_cases()[case_id]
    # Import the recorder before any path is broken, so a name it binds at import time is the
    # real one once the patch is undone.
    importlib.import_module("tests.contracts.sessions_lifecycle_recorder")
    owner, attribute = _seam(case)
    with _path_broken(owner, attribute):
        outcome = _outcome(case)
    assert outcome == BROKEN_PATH, f"{case_id}: outcome unchanged with {attribute} broken"


def test_staging_cases_record_the_exact_staged_tool_result() -> None:
    cases = _handoff_cases()
    wrong: list[str] = []
    for case_id, (cli, command) in STAGED_COMMANDS.items():
        result = _expect(cases[case_id]).get("tool_result") or {}
        if set(result) != STAGED_RESULT_KEYS:
            wrong.append(f"{case_id}: keys {sorted(result)}")
            continue
        flags = (result["handoff_staged"], result["delivery_pending"], result["clear_session"])
        if flags != (True, True, False) or (result["cli"], result["command"]) != (cli, command):
            wrong.append(f"{case_id}: {result}")
    assert not wrong, f"staging cases off the staged tool result: {wrong}"


def test_gate_cases_record_python_refusal_codes() -> None:
    cases = _handoff_cases()
    wrong = [
        f"{case_id}: {result}"
        for case_id, code in GATE_ERROR_CODES.items()
        if (result := _expect(cases[case_id]).get("tool_result") or {}).get("error_code") != code
        or result.get("compacted") is not False
    ]
    reuse = _expect(cases["set_handoff_reuses_pending_compact_attempt"]).get("tool_result") or {}
    if reuse.get("reused_attempt") is not True:
        wrong.append(f"set_handoff_reuses_pending_compact_attempt: {reuse}")
    assert not wrong, f"gate cases off Python's refusals: {wrong}"


def test_web_chat_compact_cases_record_delivered_and_queued_results() -> None:
    cases = _handoff_cases()
    observed = {
        case_id: (
            (result := _expect(cases[case_id]).get("tool_result") or {}).get("compacted"),
            result.get("queued"),
            result.get("handoff_delivered"),
            result.get("handoff_staged"),
        )
        for case_id in ("web_chat_idle_compact_delivered", "web_chat_active_turn_compact_queued")
    }
    assert observed == {
        "web_chat_idle_compact_delivered": (True, False, True, True),
        "web_chat_active_turn_compact_queued": (True, True, False, True),
    }, f"web-chat compact results off Python's: {observed}"


def _typed(case: dict[str, Any]) -> list[str]:
    calls = _expect(case).get("terminal_calls") or []
    return [str(call.get("text")) for call in calls if call.get("method") == "type_text"]


def test_post_tool_delivery_types_its_command_once_and_never_a_fresh_session() -> None:
    cases = _handoff_cases()
    delivered = _typed(cases["compact_delivery_post_tool_delivers_with_terminal_calls"])
    command, continuation = delivered
    assert command.startswith("/compact Gobby saved a structured handoff.")
    assert command.splitlines() == [command]
    assert "Skip the recap" in command
    assert continuation.count("get_handoff()") == 1
    assert "keep other held task work paused" in continuation
    fresh = [
        f"{case_id}: {text}"
        for case_id, case in cases.items()
        for text in _typed(case)
        if text.strip() in FRESH_SESSION_COMMANDS
    ]
    assert not fresh, f"recorded pane calls that start a fresh session: {fresh}"


def test_expire_cases_report_python_terminal_kill_outcome() -> None:
    cases = _handoff_cases()
    observed = {
        case_id: (_expect(cases[case_id]).get("route") or {}).get("terminal_killed")
        for case_id in EXPIRE_KILLED
    }
    assert observed == EXPIRE_KILLED, f"expire cases off Python's kill outcome: {observed}"
    already = _expect(cases["expire_already_expired"]).get("route") or {}
    assert already.get("status") == "already_expired", f"already-expired body: {already}"


def _seeded_pids(value: object) -> list[object]:
    if isinstance(value, dict):
        found = [item for key, item in value.items() if key == "parent_pid"]
        return found + [pid for item in value.values() for pid in _seeded_pids(item)]
    if isinstance(value, list):
        return [pid for item in value for pid in _seeded_pids(item)]
    return []


def test_process_cases_seed_only_unallocatable_pids_and_send_no_signal() -> None:
    cases = _handoff_cases()
    wrong: list[str] = []
    for case_id in PROCESS_CASES:
        case = cases[case_id]
        inputs = {key: value for key, value in case.items() if key != "expect"}
        pids = _seeded_pids(inputs)
        if not pids or any(not isinstance(pid, int) or pid <= MAX_HOST_PID for pid in pids):
            wrong.append(f"{case_id}: seeded pids {pids}")
        if _expect(case).get("signals") != []:
            wrong.append(f"{case_id}: signals {_expect(case).get('signals')!r}")
    assert not wrong, f"process cases that could reach a live process: {wrong}"
