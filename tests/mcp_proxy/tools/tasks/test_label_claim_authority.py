"""Label writes on another session's claim take the generic claim authority only."""

import json
from dataclasses import asdict, dataclass
from typing import Any

import pytest

from gobby.agents.team_admission_records import TeamBinding
from gobby.mcp_proxy.tools.internal import InternalToolRegistry
from gobby.mcp_proxy.tools.tasks import create_task_registry
from gobby.storage.agents import LocalAgentRunManager
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.pipelines import LocalPipelineExecutionManager
from gobby.storage.sessions import SessionManager
from gobby.storage.tasks import LocalTaskManager, Task
from gobby.storage.worktrees import LocalWorktreeManager
from gobby.utils.machine_id import require_machine_id
from gobby.utils.session_context import session_context_for_test
from gobby.workflows.pipeline_state import StepStatus
from tests.fixtures.agent_sessions import AgentSessions

pytestmark = pytest.mark.unit


@dataclass
class LabelTeam:
    tasks: LocalTaskManager
    task: Task
    caller: str
    registry: InternalToolRegistry


def _team(db: HubDatabase, project: str, *, granted: bool = True) -> LabelTeam:
    tasks = LocalTaskManager(db)
    task = tasks.create_task(
        project,
        "Fixture team task",
        labels=["fixture-existing"],
        validation_criteria="Fixture labels remain intact.",
    )
    seats = AgentSessions(db, project)
    caller = seats.add(
        "fixture-supervisor",
        capabilities=("add_team_task_labels",) if granted else (),
        definition_fields={
            "workflows": {"rule_selectors": {"include": []}, "variables": {"team_manager": True}}
        },
    )
    owner = seats.add("fixture-worker")
    executions = LocalPipelineExecutionManager(db, project)
    execution = executions.create_execution(
        "fixture-label-team",
        definition_json=json.dumps(
            {"name": "fixture-label-team", "steps": [{"id": "admit", "exec": "true"}]}
        ),
    )
    parent = SessionManager(db).register(
        external_id=f"pipeline-{execution.id}",
        source="pipeline",
        machine_id=require_machine_id(),
        project_id=project,
    )
    worktree = LocalWorktreeManager(db).create(
        project, "fixture-branch", f"/tmp/fixture-{execution.id}", task_id=task.id
    )
    binding = TeamBinding(
        execution.id,
        task.id,
        project,
        "fixture-branch",
        "main",
        worktree.id,
        worktree.worktree_path,
    )
    step = executions.create_step_execution(execution.id, "admit")
    executions.update_step_execution(
        step.id, status=StepStatus.COMPLETED, output_json=json.dumps({"team": asdict(binding)})
    )
    runs = LocalAgentRunManager(db)
    for child, name in ((caller, "fixture-supervisor"), (owner, "fixture-worker")):
        run = runs.create(
            parent.id,
            "codex",
            "Fixture work",
            agent_name=name,
            task_id=task.id,
            child_session_id=child,
        )
        runs.start(run.id)
        db.execute(
            "UPDATE sessions SET parent_session_id = %s, agent_run_id = %s, agent_depth = 1 "
            "WHERE id = %s",
            (parent.id, run.id, child),
        )
    tasks.claim_task(task.id, owner)
    return LabelTeam(tasks, tasks.get_task(task.id), caller, create_task_registry(tasks))


def _call(team: LabelTeam, name: str, **kwargs: Any) -> dict[str, Any]:
    tool = team.registry.get_tool(name)
    assert tool is not None
    with session_context_for_test(team.caller):
        result = tool(task_id=team.task.id, **kwargs)
    assert isinstance(result, dict)
    return result


@pytest.mark.parametrize("tool", ["add_label", "update_task"])
def test_stored_label_capability_does_not_open_another_sessions_claim(
    temp_db: HubDatabase, sample_project: dict[str, Any], tool: str
) -> None:
    """A label write on another session's claim takes the generic claim authority only."""
    team = _team(temp_db, str(sample_project["id"]))
    arguments: dict[str, Any] = (
        {"label": "fixture-added"} if tool == "add_label" else {"labels": ["fixture-added"]}
    )
    result = _call(team, tool, **arguments)
    assert result.get("error_code") == "TASK_CLAIM_CONFLICT", result
    current = team.tasks.get_task(team.task.id)
    assert current.labels == ["fixture-existing"]
    assert current.claimed_by_session_id == team.task.claimed_by_session_id
