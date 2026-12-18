"""Shared cell cases: `${` is inert outside a template; a for-of iterable runs once.

The Rust twin reads the same file (crates/gsessions/src/execution_chain/cell_template_cases.rs).
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest

from gobby.adapters.codex_impl.cell_shell_reach import may_reach_shell, sole_typed_session
from gobby.adapters.codex_impl.execution_chain import extract_functions_exec_command
from gobby.adapters.codex_impl.literal_shell_calls import literal_exec_calls

pytestmark = pytest.mark.unit

_CASES: list[dict[str, Any]] = json.loads(
    (Path(__file__).parents[1] / "fixtures" / "codex_cell_template_cases.json").read_text()
)["cases"]


@pytest.mark.parametrize("case", _CASES, ids=[case["id"] for case in _CASES])
def test_literal_exec_calls_read_only_static_commands(case: dict[str, Any]) -> None:
    calls = literal_exec_calls(case["source"])
    assert (None if calls is None else [call["cmd"] for call in calls]) == case["calls"]


@pytest.mark.parametrize("case", _CASES, ids=[case["id"] for case in _CASES])
def test_functions_exec_command_reads_one_run_once_literal(case: dict[str, Any]) -> None:
    assert extract_functions_exec_command(case["source"]) == case["command"]


_REACH = [case for case in _CASES if "reach" in case]


@pytest.mark.parametrize("case", _REACH, ids=[case["id"] for case in _REACH])
def test_may_reach_shell_reads_the_source_before_rewriting_polls(case: dict[str, Any]) -> None:
    assert may_reach_shell(case["source"]) is case["reach"]


_TYPED = [case for case in _CASES if "typed" in case]


@pytest.mark.parametrize("case", _TYPED, ids=[case["id"] for case in _TYPED])
def test_sole_typed_session_reads_the_source_before_rewriting_writes(
    case: dict[str, Any],
) -> None:
    typed = case["typed"]
    assert sole_typed_session(case["source"], typed["session"]) == typed["sole"]


def test_every_case_is_named_once() -> None:
    ids = [case["id"] for case in _CASES]
    assert len(ids) == len(set(ids))
    assert _REACH
    assert _TYPED
