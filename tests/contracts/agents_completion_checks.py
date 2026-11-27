"""Shared case checks for the agents completion family's test modules.

A required case is a kind plus the production seam (``module[:object]``, attribute) it
exercises; the generic helpers (seam resolution, the broken seam, tripwires) come from the
agents launch checks. The lookups here read the completion corpus.

A recorded ``expect`` block holds:

- ``result``: the call's return value, or ``error`` (``type`` and ``message``) when it raised;
- ``calls``: the collaborator call log, each entry a ``method`` with its ``args`` and
  ``kwargs``;
- ``registry``: the completion registry after the call, as ``registered`` (completion ids),
  ``results`` and ``subscribers`` (both keyed by completion id);
- ``rows``: the rows of ``agent_runs``, ``sessions``, ``terminals``,
  ``completion_subscribers`` and ``inter_session_messages`` after the call. Each
  ``sessions`` row carries ``id``, ``parent_session_id``, ``status`` and ``agent_run_id``;
  a child session is the row whose ``agent_run_id`` names a recorded run.
"""

from __future__ import annotations

from collections.abc import Mapping
from pathlib import Path
from typing import Any

from tests.contracts import agents_completion_corpus
from tests.contracts.agents_launch_checks import BROKEN_PATH, PathBrokenError

CORPUS_DIR = Path(__file__).resolve().parent / "agents_completion"

NOTIFY = "completion_registry.notify"
WAKE_SESSIONS = "completion_registry.wake_sessions"
CLEANUP = "completion_registry.cleanup"
WAIT = "completion_registry.wait"
REMOVE_SUBSCRIBERS = "remove_agent_completion_subscribers"
REVOKE = "credential_manager.revoke"
REAP = "reap_terminal_sandbox_run"
"""Collaborator call names the recorder logs."""


def committed() -> tuple[dict[str, Any], list[dict[str, Any]]]:
    return agents_completion_corpus.load_corpus(CORPUS_DIR)


def find_case(case_id: str) -> dict[str, Any] | None:
    _manifest, cases = committed()
    return next((case for case in cases if case.get("id") == case_id), None)


def outcome(case: dict[str, Any]) -> object:
    """Replay ``case``, answering ``BROKEN_PATH`` when a broken seam ran."""
    try:
        return agents_completion_corpus.replay_case(case)
    except PathBrokenError:
        return BROKEN_PATH


def expect_of(case_id: str) -> dict[str, Any]:
    """The recorded output of ``case_id``, asserting first that the corpus holds the case."""
    case = find_case(case_id)
    assert case is not None, f"the corpus has no case {case_id}"
    expect: dict[str, Any] = case.get("expect", {})
    return expect


def input_of(case_id: str) -> dict[str, Any]:
    """The input of ``case_id``, asserting first that the corpus holds the case."""
    case = find_case(case_id)
    assert case is not None, f"the corpus has no case {case_id}"
    case_input: dict[str, Any] = case.get("input", {})
    return case_input


def calls_named(expect: Mapping[str, Any], method: str) -> list[dict[str, Any]]:
    return [call for call in expect.get("calls", []) if call.get("method") == method]


def call_order(expect: Mapping[str, Any], methods: tuple[str, ...]) -> list[str]:
    """The recorded call names among ``methods``, in call order."""
    return [
        str(call["method"]) for call in expect.get("calls", []) if call.get("method") in methods
    ]


def rows_of(expect: Mapping[str, Any], table: str) -> list[dict[str, Any]]:
    rows: list[dict[str, Any]] = (expect.get("rows") or {}).get(table, [])
    return rows


def error_type(expect: Mapping[str, Any]) -> object:
    return (expect.get("error") or {}).get("type")


def result_of(expect: Mapping[str, Any]) -> Any:
    return expect.get("result")
