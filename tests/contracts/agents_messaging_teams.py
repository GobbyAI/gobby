"""Team steps of the agents messaging vector family: the synthetic team pipeline.

A ``start_team_execution`` seed starts a running execution of the manifest's synthetic team
pipeline for a task, with its pipeline child session and a running admission step, over a
temporary Git main checkout registered for the local machine. Team steps call the registered
``admit_team`` and ``check_runbook_seats`` tools and the ``get_team`` task tool, each under the
named caller's session context (or none), so every step runs the production tool and the
module function it calls. No step launches a seat: the pipeline's seat step is never run.
"""

from __future__ import annotations

import json
import os
import subprocess
from collections.abc import Mapping
from typing import TYPE_CHECKING, Any, cast

from gobby.mcp_proxy.tools.agents_context import AgentsRegistryContext
from gobby.mcp_proxy.tools.internal import InternalToolRegistry
from gobby.mcp_proxy.tools.runbook_seat_tools import register_runbook_seat_tools
from gobby.mcp_proxy.tools.tasks._context import RegistryContext
from gobby.mcp_proxy.tools.tasks._team_progress import create_team_progress_registry
from gobby.storage.agents import LocalAgentRunManager
from gobby.storage.pipelines import LocalPipelineExecutionManager
from gobby.storage.project_checkouts import LocalProjectCheckoutManager
from gobby.storage.tasks import LocalTaskManager
from gobby.storage.team_records import ADMISSION_STEP
from gobby.utils.session_context import get_current_session_id, session_context_for_test
from gobby.workflows.definitions import PipelineDefinition, PipelineStep
from gobby.workflows.pipeline_state import ExecutionStatus, StepStatus

if TYPE_CHECKING:
    from tests.contracts.agents_messaging_recorder import World

REPO_DIR = "synthetic-main"
TRUNK = "synthetic-trunk"
_MANIFEST = "manifest.json"
_GIT_ENV = {
    "GIT_CONFIG_GLOBAL": os.devnull,
    "GIT_CONFIG_NOSYSTEM": "1",
    "GIT_AUTHOR_NAME": "synthetic-author",
    "GIT_AUTHOR_EMAIL": "synthetic-author@example.invalid",
    "GIT_COMMITTER_NAME": "synthetic-author",
    "GIT_COMMITTER_EMAIL": "synthetic-author@example.invalid",
    "GIT_AUTHOR_DATE": "2026-11-23T11:00:00Z",
    "GIT_COMMITTER_DATE": "2026-11-23T11:00:00Z",
}


def _pipeline() -> PipelineDefinition:
    from tests.contracts.agents_messaging_corpus import CORPUS_DIR

    manifest = json.loads((CORPUS_DIR / _MANIFEST).read_text())
    team = manifest["team_pipeline"]
    return PipelineDefinition(
        name=str(team["name"]),
        steps=[PipelineStep(id=str(step), exec="true") for step in team["steps"]],
    )


def _git(world: World, *args: str) -> None:
    subprocess.run(
        ["git", *args],
        cwd=world.home / REPO_DIR,
        check=True,
        capture_output=True,
        text=True,
        stdin=subprocess.DEVNULL,
        env={**os.environ, **_GIT_ENV},
    )


def _main_checkout(world: World, project_id: str) -> None:
    """Create and register the project's main checkout once per case."""
    if world.services.get("checkout") == project_id:
        return
    repo = world.home / REPO_DIR
    repo.mkdir()
    _git(world, "init", f"--initial-branch={TRUNK}")
    (repo / "README.md").write_text("synthetic\n")
    _git(world, "add", "README.md")
    _git(world, "commit", "-m", "synthetic initial")
    LocalProjectCheckoutManager(world.db).rebind(world.machine_id, project_id, str(repo))
    world.services["checkout"] = project_id


def _task(world: World, name: str, project_id: str) -> str:
    tasks: dict[str, str] = world.services.setdefault("tasks", {})
    if name not in tasks:
        task = LocalTaskManager(world.db).create_task(project_id, title=name)
        tasks[name] = world.alias(task.id, name)
    return tasks[name]


def _start_execution(world: World, step: Mapping[str, Any]) -> None:
    project_id = world.project(step.get("project"))
    _main_checkout(world, project_id)
    task_id = _task(world, str(step["task"]), project_id)
    pipeline = _pipeline()
    executions = LocalPipelineExecutionManager(world.db, project_id)
    execution = executions.create_execution(
        pipeline.name,
        json.dumps({"task": task_id}),
        definition_json=pipeline.model_dump_json(),
        project_id=project_id,
    )
    name = str(step["name"])
    world.alias(execution.id, name)
    child = world.sessions.register(
        external_id=f"pipeline-{execution.id}",
        machine_id=world.machine_id,
        source="pipeline",
        project_id=project_id,
        parent_session_id=world.session(None),
    )
    world.session_ids[name] = world.alias(child.id, f"{name}-runbook")
    executions.update_execution_session(execution.id, child.id)
    executions.update_execution_status(execution.id, ExecutionStatus.RUNNING)
    if step.get("admit_step", "running") == "running":
        admit = executions.create_step_execution(execution.id, ADMISSION_STEP)
        executions.update_step_execution(admit.id, status=StepStatus.RUNNING)
    world.services.setdefault("executions", {})[name] = execution.id


def run_seed(world: World, step: Mapping[str, Any]) -> None:
    """Apply one team seed step."""
    if step["op"] == "start_team_execution":
        _start_execution(world, step)
        return
    tasks: dict[str, str] = world.services["tasks"]
    LocalTaskManager(world.db).close_task(tasks[str(step["task"])], reason="synthetic closed")


def _registries(world: World) -> tuple[InternalToolRegistry, InternalToolRegistry]:
    if "team_tools" not in world.services:
        tools = InternalToolRegistry("synthetic-team-agents")
        register_runbook_seat_tools(
            tools,
            AgentsRegistryContext(
                runner=cast(Any, None),
                agent_run_manager=LocalAgentRunManager(world.db),
                resolve_session_id=lambda ref: ref,
                get_current_session_id=get_current_session_id,
                get_current_agent_run_id=lambda: None,
                get_project_context=lambda: None,
                db=world.db,
            ),
        )
        progress = create_team_progress_registry(
            RegistryContext(task_manager=LocalTaskManager(world.db))
        )
        world.services["team_tools"] = (tools, progress)
    registries: tuple[InternalToolRegistry, InternalToolRegistry] = world.services["team_tools"]
    return registries


def _team_ref(world: World, name: str) -> str:
    executions: dict[str, str] = world.services.get("executions", {})
    return executions[name] if name in executions else world.name_id("team", name)


def _arguments(world: World, step: Mapping[str, Any]) -> dict[str, Any]:
    arguments = dict(step.get("arguments", {}))
    if "task" in step:
        arguments["task"] = world.services["tasks"][str(step["task"])]
    if "team_id" in step:
        arguments["team_id"] = _team_ref(world, str(step["team_id"]))
    if "report_to" in step:
        report = step["report_to"]
        arguments["report_to"] = world.session(report) if report else report
    return arguments


async def call_step(world: World, step: Mapping[str, Any]) -> Any:
    """Run one team tool call under its caller's session context."""
    tools, progress = _registries(world)
    registry = progress if step["op"] == "get_team" else tools
    caller = step.get("caller", "")
    arguments = _arguments(world, step)
    if caller is None:
        return await registry.call(step["op"], arguments)
    with session_context_for_test(world.session(caller or None)):
        return await registry.call(step["op"], arguments)
