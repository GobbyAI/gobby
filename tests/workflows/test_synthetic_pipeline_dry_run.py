"""Engine dry run of an arbitrary user pipeline.

The definition is synthetic: its step ids, servers and tools mean nothing to the engine,
and it declares no roster or grouping. The pipeline runs through PipelineExecutor against
an isolated hub; every MCP call is recorded and answered by a stub, so no seat launches
and no daemon is contacted.
"""

from __future__ import annotations

import json
import uuid
from typing import Any
from unittest.mock import MagicMock, patch

import pytest

from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.pipelines import LocalPipelineExecutionManager
from gobby.storage.sessions import SessionManager
from gobby.utils.machine_id import require_machine_id
from gobby.workflows.pipeline_executor import PipelineExecutor
from gobby.workflows.pipeline_models import PipelineDefinition
from gobby.workflows.pipeline_state import ExecutionStatus
from gobby.workflows.templates import TemplateEngine

pytestmark = pytest.mark.integration

SYNTHETIC_PIPELINE: dict[str, Any] = {
    "name": "synthetic-arbitrary-flow",
    "type": "pipeline",
    "inputs": {"subject": {"type": "string", "required": True}},
    "steps": [
        {
            "id": "kestrel",
            "mcp": {
                "server": "synthetic-alpha",
                "tool": "fetch_thing",
                "arguments": {"subject": "${{ inputs.subject }}"},
            },
        },
        {
            "id": "mangrove",
            "condition": "${{ steps.kestrel.output.ok }}",
            "mcp": {
                "server": "synthetic-beta",
                "tool": "record_thing",
                "arguments": {"ref": "${{ steps.kestrel.output.ref }}"},
            },
        },
        {
            "id": "quartz",
            "condition": "${{ not steps.kestrel.output.ok }}",
            "mcp": {"server": "synthetic-beta", "tool": "never_called", "arguments": {}},
        },
    ],
}


class _RecordingProxy:
    """Answers every MCP call with a stub and records the rendered arguments."""

    def __init__(self) -> None:
        self.calls: list[tuple[str, str, dict[str, Any]]] = []

    async def call_tool(
        self, server: str, tool: str, arguments: dict[str, Any], **kwargs: Any
    ) -> dict[str, Any]:
        self.calls.append((server, tool, arguments))
        return {"success": True, "ok": True, "ref": f"ref-{len(self.calls)}"}


@pytest.mark.asyncio
async def test_arbitrary_pipeline_without_roster_runs_in_the_engine(
    temp_db: HubDatabase, sample_project: dict[str, Any]
) -> None:
    project_id = str(sample_project["id"])
    definition = PipelineDefinition.model_validate(SYNTHETIC_PIPELINE)
    inputs = {"subject": "synthetic subject"}

    executions = LocalPipelineExecutionManager(temp_db, project_id)
    execution = executions.create_execution(
        definition.name, inputs_json=json.dumps(inputs), project_id=project_id
    )
    child = SessionManager(temp_db).register(
        external_id=f"pipeline-{uuid.uuid4()}",
        machine_id=require_machine_id(),
        source="pipeline",
        project_id=project_id,
    )
    executions.update_execution_session(execution.id, child.id)

    proxy = _RecordingProxy()
    executor = PipelineExecutor(
        db=temp_db,
        execution_manager=executions,
        llm_service=MagicMock(),
        template_engine=TemplateEngine(),
        tool_proxy_getter=lambda: proxy,
        session_manager=SessionManager(temp_db),
    )
    with patch("gobby.utils.project_context.get_project_context", return_value=None):
        result = await executor.execute(
            definition,
            inputs,
            project_id,
            execution_id=execution.id,
            session_id=child.id,
        )

    assert result.status == ExecutionStatus.COMPLETED, (result.status, result.outputs_json)
    assert proxy.calls == [
        ("synthetic-alpha", "fetch_thing", {"subject": "synthetic subject"}),
        ("synthetic-beta", "record_thing", {"ref": "ref-1"}),
    ]
