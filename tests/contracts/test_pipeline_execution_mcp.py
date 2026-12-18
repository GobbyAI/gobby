"""Record pipeline outcomes for synthetic MCP tool replies."""

import asyncio
import json
import os
from collections import deque
from pathlib import Path
from typing import Any
from unittest.mock import AsyncMock

import pytest
from mcp.types import CallToolResult, TextContent

from gobby.mcp_proxy.tools.workflows._pipeline_execution import (
    _background_tasks_by_execution,
    resume_pipeline,
)
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.pipelines import LocalPipelineExecutionManager
from gobby.workflows.pipeline_executor import PipelineExecutor
from gobby.workflows.pipeline_models import MCPStepConfig, PipelineDefinition, PipelineStep
from gobby.workflows.pipeline_state import PipelineStepError
from gobby.workflows.templates import TemplateEngine

PYTHON_SHA = "81da2fca3ac9147a9304f662653f13de546ea704"
PROJECT = "45280000-0000-4000-8000-000000000001"
SERVER = "synthetic-oracle"
FIXTURE = Path(__file__).with_name("pipeline_execution") / "mcp.json"

type Reply = dict[str, Any] | CallToolResult


class _ToolReplies:
    def __init__(self, *replies: Reply) -> None:
        self.replies = deque(replies)
        self.calls: list[dict[str, Any]] = []

    async def call_tool(
        self, server: str, tool: str, arguments: dict[str, Any], **_options: Any
    ) -> Reply:
        assert server == SERVER
        self.calls.append({"server": server, "tool": tool, "arguments": arguments})
        return self.replies.popleft()


def _reply_cases() -> list[tuple[str, Reply, bool]]:
    cases: list[tuple[str, Reply, bool]] = [
        ("success_with_error", {"success": True, "error": "synthetic error"}, False)
    ]
    for label, error in (
        ("null", None),
        ("empty", ""),
        ("zero", 0),
        ("false", False),
        ("list", []),
    ):
        cases.append((f"failure_error_{label}", {"success": False, "error": error}, False))
    for label, success in (
        ("zero", 0),
        ("one", 1),
        ("null", None),
        ("text_false", "false"),
        ("text_true", "true"),
    ):
        cases.extend(
            [
                (f"success_{label}_missing_error", {"success": success, "value": 7}, False),
                (
                    f"success_{label}_with_error",
                    {"success": success, "error": "synthetic error"},
                    False,
                ),
            ]
        )
    cases.extend(
        [
            ("error_object", {"error": {"detail": "synthetic error"}}, False),
            ("error_list", {"error": ["synthetic error"]}, False),
            (
                "record_forbidden",
                {"success": False, "code": "forbidden", "error": "synthetic refusal"},
                True,
            ),
            (
                "record_other_code",
                {"success": False, "code": "other", "error": "synthetic refusal"},
                True,
            ),
            (
                "record_error_code_only",
                {"success": False, "error_code": "forbidden", "error": "synthetic refusal"},
                True,
            ),
            ("record_success", {"success": True, "code": "forbidden", "value": 7}, True),
            (
                "record_success_with_error",
                {"success": True, "code": "forbidden", "error": "synthetic refusal"},
                True,
            ),
            (
                "sdk_success",
                CallToolResult(
                    content=[TextContent(type="text", text="synthetic text")],
                    structured_content={"value": 7},
                ),
                False,
            ),
            (
                "sdk_error",
                CallToolResult(
                    content=[TextContent(type="text", text="synthetic error")], is_error=True
                ),
                False,
            ),
            ("sdk_error_without_text", CallToolResult(content=[], is_error=True), False),
            (
                "sdk_error_record",
                CallToolResult(
                    content=[TextContent(type="text", text="synthetic refusal")], is_error=True
                ),
                True,
            ),
        ]
    )
    return cases


def _definition(*, record: bool = False, retry: bool = False) -> PipelineDefinition:
    steps = [
        PipelineStep(
            id="receive",
            mcp=MCPStepConfig(
                server=SERVER,
                tool="read_value",
                arguments={"value": 7},
                on_refused="record" if record else "fail",
            ),
        )
    ]
    if retry:
        steps.append(PipelineStep(id="retry", mcp=MCPStepConfig(server=SERVER, tool="read_again")))
    return PipelineDefinition(
        name="synthetic-mcp-replies", steps=steps, outputs={"reply": "${{ steps.receive.output }}"}
    )


def _snapshot(store: LocalPipelineExecutionManager, execution_id: str) -> dict[str, object]:
    execution = store.get_execution(execution_id)
    assert execution is not None
    return {
        "status": execution.status.value,
        "outputs": json.loads(execution.outputs_json)
        if execution.outputs_json is not None
        else None,
        "steps": [
            {
                "step_id": step.step_id,
                "status": step.status.value,
                "output": json.loads(step.output_json) if step.output_json is not None else None,
                "error": step.error,
            }
            for step in store.get_steps_for_execution(execution_id)
        ],
    }


async def _run(
    executor: PipelineExecutor, store: LocalPipelineExecutionManager, pipeline: PipelineDefinition
) -> tuple[str, dict[str, object]]:
    pending = store.create_execution(pipeline.name, definition_json=pipeline.model_dump_json())
    try:
        returned = await executor.execute(
            pipeline, inputs={}, project_id=PROJECT, execution_id=pending.id
        )
    except PipelineStepError as exc:
        outcome = {"type": type(exc).__name__, "message": str(exc)}
    else:
        outcome = {"status": returned.status.value}
    return pending.id, {"outcome": outcome, "database": _snapshot(store, pending.id)}


async def _record_reply(
    db: HubDatabase, store: LocalPipelineExecutionManager, reply: Reply, record: bool
) -> dict[str, object]:
    proxy = _ToolReplies(reply)
    executor = PipelineExecutor(db, store, None, TemplateEngine(), tool_proxy_getter=lambda: proxy)
    _, observed = await _run(executor, store, _definition(record=record))
    assert len(proxy.calls) == 1
    return {
        "reply_kind": "sdk" if isinstance(reply, CallToolResult) else "dict",
        "reply": reply.model_dump(mode="json", by_alias=True)
        if isinstance(reply, CallToolResult)
        else reply,
        "on_refused": "record" if record else "fail",
        "calls": proxy.calls,
        **observed,
    }


async def _record_resume(
    db: HubDatabase, store: LocalPipelineExecutionManager
) -> dict[str, object]:
    pipeline = _definition(retry=True)
    proxy = _ToolReplies(
        {"value": 1}, {"error": "synthetic retry error"}, {"value": 2}, {"value": 3}
    )
    executor = PipelineExecutor(db, store, None, TemplateEngine(), tool_proxy_getter=lambda: proxy)
    execution_id, failed = await _run(executor, store, pipeline)
    original_calls = list(proxy.calls)
    loader = AsyncMock()
    loader.load_pipeline.return_value = pipeline
    resumed = await resume_pipeline(
        loader, executor, store, execution_id, PROJECT, from_step="receive"
    )
    assert resumed["execution_id"] == execution_id
    await asyncio.wait_for(_background_tasks_by_execution[execution_id], timeout=15)
    assert not proxy.replies
    return {
        "first_run": failed,
        "first_calls": original_calls,
        "resume": {key: value for key, value in resumed.items() if key != "execution_id"},
        "resumed_database": _snapshot(store, execution_id),
        "resumed_calls": proxy.calls[len(original_calls) :],
    }


@pytest.mark.integration
@pytest.mark.asyncio
async def test_python_pipeline_execution_mcp(temp_db: HubDatabase) -> None:
    temp_db.execute(
        "INSERT INTO projects (id, name, created_at, updated_at) VALUES (%s, %s, now(), now())",
        (PROJECT, "Synthetic MCP replies"),
    )
    store = LocalPipelineExecutionManager(temp_db, project_id=PROJECT)
    observed = {
        "version": 1,
        "python_sha": PYTHON_SHA,
        "cases": {
            name: await _record_reply(temp_db, store, reply, record)
            for name, reply, record in _reply_cases()
        },
        "resume": await _record_resume(temp_db, store),
    }
    override = os.environ.get("GOBBY_PIPELINE_MCP_CORPUS")
    path = Path(override) if override else FIXTURE
    if os.environ.get("GOBBY_CORPUS_RECORD") == "1":
        if not override or not path.is_absolute():
            pytest.fail("Recording requires an absolute GOBBY_PIPELINE_MCP_CORPUS scratch path")
        with path.open("x", encoding="utf-8") as fixture:
            json.dump(observed, fixture, indent=2, sort_keys=True)
            fixture.write("\n")
    else:
        assert observed == json.loads(path.read_text(encoding="utf-8"))
