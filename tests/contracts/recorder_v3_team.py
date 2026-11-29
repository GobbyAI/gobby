"""The claim-flow team seed: an admitted team on a fresh task, its seats and the first holder.

``{"team": {"pipeline": <name>, "seats": {<step id>: {"label", "agent"}}, "holder": <step id>}}``
builds what an admitted claim-flow team leaves in the database: a pipeline execution of the
startup's pipeline, its completed admission step carrying the team binding, one completed seat
step per seat naming the seat's session, a deleted pipeline session as every seat's parent, a
running agent run per seat, and the task claimed by the holder seat's session. Each seat becomes
a principal under its label, so a case calls the claim-flow tools as that seat.
"""

from __future__ import annotations

import json
from collections.abc import Mapping
from dataclasses import asdict
from typing import Any

from gobby.storage.hub.postgres import PostgresHubDatabase
from tests.contracts.recorder_v3_seeds import Principal, SeedError, agent_run_id

TEAM_TASK_TITLE = "Synthetic team task"


def seed_team(
    case_name: str,
    body: Any,
    *,
    database: PostgresHubDatabase,
    project_id: str,
    run_token: str,
) -> list[Principal]:
    """Seed one admitted claim-flow team in the case project; return its seats as principals."""
    from gobby.agents.team_admission_records import TREELESS, TeamBinding
    from gobby.agents.team_scope import SINGLE_MODE
    from gobby.storage.agents import LocalAgentRunManager
    from gobby.storage.definitions.pipelines import PipelineDefinitionManager
    from gobby.storage.pipelines import LocalPipelineExecutionManager
    from gobby.storage.sessions import SessionManager
    from gobby.storage.tasks import LocalTaskManager
    from gobby.storage.team_records import ADMISSION_STEP
    from gobby.workflows.pipeline_state import StepStatus
    from gobby.workflows.state_manager import SessionVariableManager
    from tests.contracts.recorder_v3_seeds import _machine

    if not isinstance(body, Mapping) or not isinstance(body.get("seats"), Mapping):
        raise SeedError(f"{case_name}: a team seed names its pipeline, seats and holder")
    row = PipelineDefinitionManager(database).get_by_name(str(body.get("pipeline")))
    if row is None:
        raise SeedError(f"{case_name}: the startup declares no pipeline {body.get('pipeline')!r}")
    tasks = LocalTaskManager(database)
    task = tasks.create_task(
        project_id, TEAM_TASK_TITLE, validation_criteria="Works.", category="code"
    )
    executions = LocalPipelineExecutionManager(database, project_id)
    execution = executions.create_execution(
        row.name, definition_json=json.dumps(row.definition_json)
    )
    sessions = SessionManager(database)
    # A seat finds its team through this session: a pipeline source whose external id names the
    # execution, as the pipeline runner registers it.
    parent = sessions.register(
        external_id=f"pipeline-{execution.id}",
        source="pipeline",
        machine_id=_machine(),
        project_id=project_id,
    )
    # A treeless single-task team on the main branch.
    binding = TeamBinding(
        team_id=execution.id,
        task_id=task.id,
        project_id=project_id,
        branch="main",
        base_branch="main",
        worktree_id=None,
        worktree_path=None,
        mode=SINGLE_MODE,
    )
    admit = executions.create_step_execution(execution.id, ADMISSION_STEP)
    executions.update_step_execution(
        admit.id,
        status=StepStatus.COMPLETED,
        output_json=json.dumps({"team": {**asdict(binding), "checkout_mode": TREELESS}}),
    )
    runs = LocalAgentRunManager(database)
    variables = SessionVariableManager(database)
    seats: dict[str, Principal] = {}
    for step_id, seat in sorted(body["seats"].items()):
        label, agent = str(seat["label"]), str(seat["agent"])
        session = sessions.register(
            external_id=f"{case_name}/{label}",
            machine_id=_machine(),
            source="claude",
            project_id=project_id,
            parent_session_id=parent.id,
        )
        variables.merge_variables(session.id, {"_agent_type": agent})
        step = executions.create_step_execution(execution.id, str(step_id))
        executions.update_step_execution(
            step.id,
            status=StepStatus.COMPLETED,
            output_json=json.dumps({"child_session_id": session.id}),
        )
        run_id = agent_run_id(case_name, label, run_token=run_token)
        runs.create(
            parent_session_id=parent.id,
            provider="claude",
            prompt=f"Seat {step_id}",
            agent_name=agent,
            child_session_id=session.id,
            run_id=run_id,
            machine_id=_machine(),
        )
        runs.start(run_id)
        seats[str(step_id)] = Principal(
            label=label,
            kind="agent_run",
            session_id=session.id,
            session_ref=f"#{session.seq_num}",
            run_id=run_id,
            project_id=project_id,
        )
    with database.transaction() as connection:
        connection.execute("UPDATE sessions SET status = 'deleted' WHERE id = %s", (parent.id,))
    holder = seats.get(str(body.get("holder")))
    if holder is None:
        raise SeedError(f"{case_name}: the team holder names no seat")
    tasks.claim_task(task.id, holder.session_id)
    return list(seats.values())
