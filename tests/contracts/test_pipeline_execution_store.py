"""Record and replay synthetic PIPE-2 storage operations through Python."""

from __future__ import annotations

import json
import os
from pathlib import Path
from unittest.mock import patch
from uuid import UUID

import pytest

from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.pipelines import LocalPipelineExecutionManager
from gobby.workflows.pipeline_state import (
    ExecutionStatus,
    PipelineExecution,
    StepExecution,
    StepStatus,
)

BASE = "c05e4d3945e41903d497b37c63bbd39578a6180d"
FIXTURE = Path(__file__).with_name("pipeline_execution") / "store.json"
PROJECT = "44080000-0000-4000-8000-000000000001"
OTHER_PROJECT = "44080000-0000-4000-8000-000000000002"
FIRST_SUBSCRIBER = "44080000-0000-4000-8000-000000000003"
SECOND_SUBSCRIBER = "44080000-0000-4000-8000-000000000004"


def _create(
    store: LocalPipelineExecutionManager, number: int, name: str, *, inputs: str | None = None
) -> PipelineExecution:
    execution_id = UUID(f"8400{number:04x}-0000-4000-8000-000000000000")
    with patch("gobby.storage.pipeline_executions.uuid.uuid4", return_value=execution_id):
        return store.create_execution(pipeline_name=name, inputs_json=inputs)


def _execution(execution: PipelineExecution | None) -> dict[str, object] | None:
    if execution is None:
        return None
    row: dict[str, object] = execution.to_dict()
    for field in ("created_at", "updated_at", "completed_at"):
        row[field] = "<timestamp>" if row[field] is not None else None
    row["resume_token"] = execution.resume_token
    return row


def _step(step: StepExecution | None) -> dict[str, object] | None:
    if step is None:
        return None
    row: dict[str, object] = step.to_dict()
    row["id"] = "<step-id>"
    for field in ("started_at", "completed_at", "approved_at"):
        row[field] = "<timestamp>" if row[field] is not None else None
    return row


def _reference(store: LocalPipelineExecutionManager, ref: str) -> dict[str, str]:
    try:
        return {"value": store.resolve_execution_reference(ref)}
    except ValueError as error:
        return {"error": type(error).__name__, "message": str(error)}


def _execution_transitions(store: LocalPipelineExecutionManager) -> dict[str, object]:
    completed = _create(store, 0x10, "synthetic-store-transitions", inputs='{"label":"input"}')
    failed = _create(store, 0x11, "synthetic-store-transitions")
    result: dict[str, object] = {
        "created": _execution(completed),
        "created_readback": _execution(store.get_execution(completed.id)),
        "running": _execution(store.update_execution_status(completed.id, ExecutionStatus.RUNNING)),
    }
    waiting = store.update_execution_status(
        completed.id, ExecutionStatus.WAITING_APPROVAL, resume_token="synthetic-token"
    )
    result["waiting_approval"] = _execution(waiting)
    result["token_match"] = _execution(store.get_execution_by_resume_token("synthetic-token"))
    result["token_miss"] = _execution(store.get_execution_by_resume_token("synthetic-missing"))
    result["completed"] = _execution(
        store.update_execution_status(
            completed.id, ExecutionStatus.COMPLETED, outputs_json='{"result":1}'
        )
    )
    result["terminal_update"] = _execution(
        store.update_execution_status(completed.id, ExecutionStatus.FAILED)
    )
    result["completed_readback"] = _execution(store.get_execution(completed.id))
    result["failed"] = _execution(store.update_execution_status(failed.id, ExecutionStatus.FAILED))
    result["resume_claim"] = _execution(store.claim_failed_execution_for_resume(failed.id))
    result["second_resume_claim"] = _execution(store.claim_failed_execution_for_resume(failed.id))
    result["resume_readback"] = _execution(store.get_execution(failed.id))
    return result


def _execution_queries(
    store: LocalPipelineExecutionManager, other: LocalPipelineExecutionManager
) -> dict[str, object]:
    name = "synthetic-store-query"
    first = _create(store, 0x20, name)
    second = _create(store, 0x21, name)
    hidden = _create(other, 0x22, name)
    store.update_execution_status(first.id, ExecutionStatus.FAILED)
    step = store.create_step_execution(first.id, "synthetic-step")
    store.update_step_execution(step.id, StepStatus.FAILED, error="synthetic-query-error")
    return {
        "filtered_list": [row.id for row in store.list_executions(pipeline_name=name, limit=1)],
        "filtered_count": store.count_executions(pipeline_name=name),
        "failed_count": store.count_executions(pipeline_name=name, status=ExecutionStatus.FAILED),
        "search_error": [row.id for row in store.search_executions("synthetic-query-error")],
        "search_without_errors": [
            row.id for row in store.search_executions("synthetic-query-error", search_errors=False)
        ],
        "foreign_read": _execution(store.get_execution(hidden.id)),
        "full_reference": _reference(store, first.id),
        "unique_prefix": _reference(store, second.id[:8]),
        "ambiguous_prefix": _reference(store, "8400002"),
        "missing_prefix": _reference(store, "84000099"),
        "foreign_prefix": _reference(store, hidden.id[:8]),
    }


def _step_transitions(store: LocalPipelineExecutionManager) -> dict[str, object]:
    execution = _create(store, 0x30, "synthetic-store-steps")
    step = store.create_step_execution(execution.id, "synthetic-step", input_json='{"value":1}')
    return {
        "created": _step(step),
        "running": _step(store.update_step_execution(step.id, StepStatus.RUNNING)),
        "waiting_approval": _step(
            store.update_step_execution(
                step.id,
                StepStatus.WAITING_APPROVAL,
                approval_token="synthetic-step-token",
                approval_timeout_seconds=30,
            )
        ),
        "completed": _step(
            store.update_step_execution(step.id, StepStatus.COMPLETED, output_json='{"value":2}')
        ),
        "readback": [_step(row) for row in store.get_steps_for_execution(execution.id)],
    }


def _history(store: LocalPipelineExecutionManager) -> dict[str, object]:
    name = "synthetic-store-history"
    execution = _create(store, 0x40, name)
    store.create_step_execution(execution.id, "synthetic-step")
    result: dict[str, object] = {
        "preview_active": store.preview_pipeline_execution_history(name),
        "clear_active": store.clear_pipeline_execution_history(name),
        "active_readback": _execution(store.get_execution(execution.id)),
    }
    store.update_execution_status(execution.id, ExecutionStatus.COMPLETED)
    result["preview_terminal"] = store.preview_pipeline_execution_history(name)
    result["clear_terminal"] = store.clear_pipeline_execution_history(name)
    result["execution_after_clear"] = _execution(store.get_execution(execution.id))
    result["steps_after_clear"] = [
        _step(row) for row in store.get_steps_for_execution(execution.id)
    ]
    return result


def _subscribers(store: LocalPipelineExecutionManager) -> dict[str, object]:
    execution = _create(store, 0x50, "synthetic-store-subscribers")
    result: dict[str, object] = {"before": store.get_completion_subscribers(execution.id)}
    store.add_completion_subscriber(execution.id, FIRST_SUBSCRIBER)
    store.add_completion_subscriber(execution.id, FIRST_SUBSCRIBER)
    result["duplicate_add"] = store.get_completion_subscribers(execution.id)
    store.add_completion_subscriber(execution.id, SECOND_SUBSCRIBER)
    result["two_subscribers"] = sorted(store.get_completion_subscribers(execution.id))
    store.remove_completion_subscribers(execution.id, session_ids=[FIRST_SUBSCRIBER])
    result["after_selective_remove"] = store.get_completion_subscribers(execution.id)
    store.remove_completion_subscribers(execution.id)
    result["after_remove_all"] = store.get_completion_subscribers(execution.id)
    return result


@pytest.mark.integration
def test_python_pipeline_execution_store(temp_db: HubDatabase) -> None:
    for project, name in ((PROJECT, "Synthetic store"), (OTHER_PROJECT, "Synthetic foreign store")):
        temp_db.execute(
            "INSERT INTO projects (id, name, created_at, updated_at) VALUES (%s, %s, now(), now())",
            (project, name),
        )
    store = LocalPipelineExecutionManager(temp_db, project_id=PROJECT)
    other = LocalPipelineExecutionManager(temp_db, project_id=OTHER_PROJECT)
    observed = {
        "version": 1,
        "python_sha": BASE,
        "executions": {
            "transitions": _execution_transitions(store),
            "queries": _execution_queries(store, other),
        },
        "steps": _step_transitions(store),
        "history": _history(store),
        "subscribers": _subscribers(store),
    }
    override = os.environ.get("GOBBY_PIPELINE_STORE_CORPUS")
    path = Path(override) if override else FIXTURE
    if os.environ.get("GOBBY_CORPUS_RECORD") == "1":
        if override is None or not path.is_absolute():
            pytest.fail("Recording requires an absolute GOBBY_PIPELINE_STORE_CORPUS scratch path")
        with path.open("x", encoding="utf-8") as fixture:
            fixture.write(json.dumps(observed, indent=2, sort_keys=True) + "\n")
    else:
        assert observed == json.loads(path.read_text(encoding="utf-8"))
