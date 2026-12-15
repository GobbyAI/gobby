"""Engine dry runs of arbitrary user pipelines.

The definitions are synthetic: their step ids, servers and tools mean nothing to the engine,
and they declare no roster or grouping. Each pipeline runs through PipelineExecutor against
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

_WANTED = "[w.strip() for w in inputs.wanted.split(',')]"
_PRESENT = "[i.label for i in steps['listing-read'].output.items if i.active]"


def _starter(name: str, earlier: list[str]) -> dict[str, Any]:
    """A step that starts `name` unless the listing shows it active, placed after earlier starts."""
    ran = f"any(steps[s].output is not None for s in {earlier!r})"
    return {
        "id": name,
        "condition": "${{ '"
        + name
        + "' in "
        + _WANTED
        + " and '"
        + name
        + "' not in "
        + _PRESENT
        + " }}",
        "mcp": {
            "server": "synthetic-beta",
            "tool": "start_thing",
            "arguments": {
                "label": name,
                "where": "${{ {'join': 'existing'} if " + ran + " else {'open': '" + name + "'} }}",
            },
        },
    }


# Derives every decision in YAML from one listing: a filtered comprehension over a step's
# list output, a hyphenated step id read by subscript, and later choices that test whether
# an earlier conditional step ran (a skipped step's output is None).
DERIVING_PIPELINE: dict[str, Any] = {
    "name": "synthetic-deriving-flow",
    "type": "pipeline",
    "inputs": {"wanted": {"type": "string", "required": True}},
    "steps": [
        {
            "id": "listing-read",
            "mcp": {"server": "synthetic-alpha", "tool": "list_things", "arguments": {}},
        },
        _starter("fern", []),
        _starter("heron", ["fern"]),
        _starter("wren", ["fern", "heron"]),
        _starter("moss", ["fern", "heron", "wren"]),
        {
            "id": "tidy",
            "condition": (
                "${{ any(steps[s].output is not None for s in ['fern', 'heron', 'wren', 'moss']) }}"
            ),
            "mcp": {"server": "synthetic-beta", "tool": "tidy_things", "arguments": {}},
        },
    ],
}


_REQUESTED = "[r.strip() for r in inputs.requested.split(',')]"


def _launch(name: str) -> dict[str, Any]:
    """A step that starts `name` only when the caller requested it."""
    return {
        "id": name,
        "condition": "${{ '" + name + "' in " + _REQUESTED + " }}",
        "mcp": {"server": "synthetic-beta", "tool": "start_thing", "arguments": {"label": name}},
    }


# Mixed text is rendered by Jinja, which reads an earlier step's output and branches on whether
# a requested step ran; a whole-value argument builds a string from a step's number.
TEXT_PIPELINE: dict[str, Any] = {
    "name": "synthetic-text-flow",
    "type": "pipeline",
    "inputs": {
        "requested": {"type": "string", "required": True},
        "tag": {"type": "string", "required": True},
    },
    "steps": [
        _launch("otter"),
        _launch("lynx"),
        {
            "id": "announce",
            "condition": "${{ 'otter' in " + _REQUESTED + " }}",
            "mcp": {
                "server": "synthetic-beta",
                "tool": "send_thing",
                "arguments": {
                    "to": "${{ steps.otter.output.child }}",
                    "board": "${{ 'Board - #' + str(steps.otter.output.seq) }}",
                    "text": (
                        "Tag ${{ inputs.tag | replace('#', '') }}: "
                        "${{ ('otter is ' ~ steps['otter'].output.child) "
                        "if steps['otter'].output else 'otter absent' }}, "
                        "${{ ('lynx is ' ~ steps['lynx'].output.child) "
                        "if steps['lynx'].output else 'lynx absent' }}."
                    ),
                },
            },
        },
    ],
}


class _RecordingProxy:
    """Answers every MCP call with a stub and records the rendered arguments."""

    def __init__(self, replies: dict[str, dict[str, Any]] | None = None) -> None:
        self.calls: list[tuple[str, str, dict[str, Any]]] = []
        self.replies = replies or {}

    async def call_tool(
        self, server: str, tool: str, arguments: dict[str, Any], **kwargs: Any
    ) -> dict[str, Any]:
        self.calls.append((server, tool, arguments))
        reply = self.replies.get(tool, {"ok": True, "ref": f"ref-{len(self.calls)}"})
        return {"success": True, **reply}


async def _run(
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
    pipeline: dict[str, Any],
    inputs: dict[str, Any],
    proxy: _RecordingProxy,
) -> Any:
    project_id = str(sample_project["id"])
    definition = PipelineDefinition.model_validate(pipeline)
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

    executor = PipelineExecutor(
        db=temp_db,
        execution_manager=executions,
        llm_service=MagicMock(),
        template_engine=TemplateEngine(),
        tool_proxy_getter=lambda: proxy,
        session_manager=SessionManager(temp_db),
    )
    with patch("gobby.utils.project_context.get_project_context", return_value=None):
        return await executor.execute(
            definition,
            inputs,
            project_id,
            execution_id=execution.id,
            session_id=child.id,
        )


@pytest.mark.asyncio
async def test_arbitrary_pipeline_without_roster_runs_in_the_engine(
    temp_db: HubDatabase, sample_project: dict[str, Any]
) -> None:
    proxy = _RecordingProxy()
    result = await _run(
        temp_db, sample_project, SYNTHETIC_PIPELINE, {"subject": "synthetic subject"}, proxy
    )

    assert result.status == ExecutionStatus.COMPLETED, (result.status, result.outputs_json)
    assert proxy.calls == [
        ("synthetic-alpha", "fetch_thing", {"subject": "synthetic subject"}),
        ("synthetic-beta", "record_thing", {"ref": "ref-1"}),
    ]


@pytest.mark.asyncio
async def test_pipeline_derives_starts_and_placement_from_one_listing(
    temp_db: HubDatabase, sample_project: dict[str, Any]
) -> None:
    listing = {"items": [{"label": "fern", "active": True}, {"label": "heron", "active": False}]}
    proxy = _RecordingProxy({"list_things": listing})
    result = await _run(
        temp_db, sample_project, DERIVING_PIPELINE, {"wanted": "fern, heron,wren"}, proxy
    )

    assert result.status == ExecutionStatus.COMPLETED, (result.status, result.outputs_json)
    # fern is active in the listing and moss is not wanted, so both skip; heron is listed but
    # inactive, so the filter lets it start first, and wren joins after it.
    assert proxy.calls == [
        ("synthetic-alpha", "list_things", {}),
        ("synthetic-beta", "start_thing", {"label": "heron", "where": {"open": "heron"}}),
        ("synthetic-beta", "start_thing", {"label": "wren", "where": {"join": "existing"}}),
        ("synthetic-beta", "tidy_things", {}),
    ]


@pytest.mark.asyncio
async def test_mixed_text_reads_this_runs_outputs_and_requested_steps(
    temp_db: HubDatabase, sample_project: dict[str, Any]
) -> None:
    proxy = _RecordingProxy({"start_thing": {"child": "sess-otter", "seq": 7}})
    result = await _run(
        temp_db, sample_project, TEXT_PIPELINE, {"requested": " otter", "tag": "#42"}, proxy
    )

    assert result.status == ExecutionStatus.COMPLETED, (result.status, result.outputs_json)
    # lynx was not requested, so it skips and the text takes its absent branch.
    assert proxy.calls == [
        ("synthetic-beta", "start_thing", {"label": "otter"}),
        (
            "synthetic-beta",
            "send_thing",
            {
                "to": "sess-otter",
                "board": "Board - #7",
                "text": "Tag 42: otter is sess-otter, lynx absent.",
            },
        ),
    ]
