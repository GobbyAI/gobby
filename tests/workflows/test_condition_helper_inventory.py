"""The condition helper inventory a rule expression can call."""

from __future__ import annotations

import pytest

from gobby.workflows.dry_run_validation import analyze_condition
from gobby.workflows.safe_evaluator import build_condition_helpers

pytestmark = pytest.mark.unit


@pytest.mark.parametrize(
    "condition",
    [
        "task_label_update_allowed(caller, update)",
        "dev_pod_launch_refusal(caller, tool, update, pipelines)",
    ],
)
def test_dry_run_reports_a_helper_outside_the_inventory(condition: str) -> None:
    error, unknown = analyze_condition(condition, {"caller", "tool", "update", "pipelines"})
    assert error is None
    assert unknown == [condition.split("(", 1)[0]]


def test_spawn_target_helper_takes_caller_tool_and_agent_only() -> None:
    helper = build_condition_helpers()["spawn_target_allowed"]
    with pytest.raises(TypeError):
        helper("fixture-caller", "spawn_agent", "fixture-agent", "fixture-session")
