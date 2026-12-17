"""Record full pipeline executions around completion waits."""

import json
import os
from pathlib import Path

import pytest

from gobby.events.completion_registry import CompletionEventRegistry
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.pipelines import LocalPipelineExecutionManager
from gobby.workflows.pipeline_executor import PipelineExecutor
from gobby.workflows.pipeline_models import PipelineDefinition, PipelineStep
from gobby.workflows.pipeline_state import PipelineExecution
from gobby.workflows.templates import TemplateEngine

PYTHON_SHA = "0a39a67d494e0e6bda4eabb9bf7660e5e605cd97"
PROJECT = "44890000-0000-4000-8000-000000000001"
COMPLETION_ID = "44890000-0000-4000-8000-000000000002"
FIXTURE = Path(__file__).with_name("pipeline_execution") / "wait.json"


async def _record_wait(
    db: HubDatabase,
    *,
    completion_id: str,
    timeout: float,
    result: dict[str, str] | None,
) -> dict[str, object]:
    registry = CompletionEventRegistry()
    if result is not None:
        registry.register(completion_id, subscribers=[])
        await registry.notify(completion_id, result)
    before = {
        "registered": registry.is_registered(completion_id),
        "result": registry.get_result(completion_id),
    }
    pipeline = PipelineDefinition(
        name="synthetic-completion-wait",
        steps=[
            PipelineStep(id="receive", wait={"completion_id": completion_id, "timeout": timeout})
        ],
        outputs={"status": "${{ steps.receive.output.status }}"},
    )
    store = LocalPipelineExecutionManager(db, project_id=PROJECT)
    executor = PipelineExecutor(
        db=db,
        execution_manager=store,
        llm_service=None,
        template_engine=TemplateEngine(),
        completion_registry=registry,
    )
    pending = store.create_execution(pipeline.name, definition_json=pipeline.model_dump_json())
    outcome: dict[str, str]
    try:
        returned: PipelineExecution = await executor.execute(
            pipeline, inputs={}, project_id=PROJECT, execution_id=pending.id
        )
    except (KeyError, TimeoutError) as exc:
        outcome = {"type": type(exc).__name__, "message": str(exc)}
    else:
        outcome = {"status": returned.status.value}

    execution = store.get_execution(pending.id)
    assert execution is not None
    steps = store.get_steps_for_execution(pending.id)
    assert len(steps) == 1
    step = steps[0]
    return {
        "completion_id": completion_id,
        "timeout": timeout,
        "registry_before": before,
        "outcome": outcome,
        "execution": {
            "status": execution.status.value,
            "outputs": json.loads(execution.outputs_json)
            if execution.outputs_json is not None
            else None,
        },
        "step": {
            "step_id": step.step_id,
            "status": step.status.value,
            "output": json.loads(step.output_json) if step.output_json is not None else None,
            "error": step.error,
        },
        "registry_after": {
            "registered": registry.is_registered(completion_id),
            "result": registry.get_result(completion_id),
        },
    }


@pytest.mark.integration
@pytest.mark.asyncio
async def test_python_pipeline_execution_wait(temp_db: HubDatabase) -> None:
    temp_db.execute(
        "INSERT INTO projects (id, name, created_at, updated_at) VALUES (%s, %s, now(), now())",
        (PROJECT, "Synthetic completion wait"),
    )
    observed = {
        "version": 1,
        "python_sha": PYTHON_SHA,
        "zero_timeout_with_result": await _record_wait(
            temp_db, completion_id=COMPLETION_ID, timeout=0, result={"status": "completed"}
        ),
        "error_status_without_error": await _record_wait(
            temp_db, completion_id=COMPLETION_ID, timeout=1, result={"status": "error"}
        ),
        "unregistered_non_uuid": await _record_wait(
            temp_db, completion_id="synthetic-non-uuid", timeout=1, result=None
        ),
    }
    override = os.environ.get("GOBBY_PIPELINE_WAIT_CORPUS")
    path = Path(override) if override else FIXTURE
    if os.environ.get("GOBBY_CORPUS_RECORD") == "1":
        if not override or not path.is_absolute():
            pytest.fail("Recording requires an absolute GOBBY_PIPELINE_WAIT_CORPUS scratch path")
        with path.open("x", encoding="utf-8") as fixture:
            json.dump(observed, fixture, indent=2, sort_keys=True)
            fixture.write("\n")
    else:
        assert observed == json.loads(path.read_text(encoding="utf-8"))
