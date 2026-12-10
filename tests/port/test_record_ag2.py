"""Bounded AG-2 oracle with synthetic inputs only.

Two tranches: the failure taxonomy, and the run reads that REC-SESSIONS-AGENTS does not
record. Capture pages and stored results replay REC-SESSIONS-AGENTS' agent_capture and
agent_result cases (map-v2.md AG-2 oracle), so this file records only their missing-run and
no-capture errors. Re-record the run reads with ``GOBBY_RECORD_AG2_RUN_READS=1``.
"""

from __future__ import annotations

import asyncio
import json
import os
import re
from collections.abc import Iterator
from pathlib import Path
from typing import Any
from unittest.mock import patch

import pytest

from gobby.agents.runner import AgentRunner
from gobby.failure_categories import classify_exception, classify_failure
from gobby.mcp_proxy.tools.agents_registry import create_agents_registry
from gobby.mcp_proxy.tools.internal import InternalToolRegistry
from gobby.storage.agents import LocalAgentRunManager
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.sessions import SessionManager

pytestmark = pytest.mark.unit

FIXTURES = Path(__file__).parent / "fixtures" / "ag2"
FIXTURE = FIXTURES / "failure_categories.json"
RUN_READS_FIXTURE = FIXTURES / "run_reads.json"
RECORD_ENV = "GOBBY_RECORD_AG2_RUN_READS"

MACHINE_ID = "21000000-0000-4000-8000-0000000000a2"
MISSING_RUN_ID = "a2000000-0000-4000-8000-0000000000ff"
RUN_IDS = {f"run-{index}": f"a2000000-0000-4000-8000-00000000000{index}" for index in range(1, 6)}
PROMPT = "synthetic placeholder prompt"
RESULT = "synthetic placeholder result"
UUID_PATTERN = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
TIME_KEY_SUFFIXES = ("_at", "_seconds", "_age", "_ms")
HEADER = {
    "tranche": "run reads absent from REC-SESSIONS-AGENTS",
    "replayed_from_rec": ["agent_capture", "agent_result"],
    "storage_layer": {
        "count_by_session": "no gobby-agents tool returns the per-session status counts",
    },
    "normalization": (
        "UUIDs as seeded labels, unknown UUIDs as <uuid>; non-null time-derived values as "
        "<time>; the temporary root as <tmp>"
    ),
}


def record_failure_categories() -> str:
    """Record product category strings without reading transcripts or running agents."""
    observations = {
        "code": classify_failure("lint diagnostic", command="ruff"),
        "test": classify_failure("assertion failed", command="pytest"),
        "environment": classify_failure("connection refused"),
        "dependency": classify_failure("dependency resolution failed"),
        "provider": classify_failure("rate limit"),
        "timeout": classify_failure("operation failed", timed_out=True),
        "timeout_precedence": classify_failure("rate limit", timed_out=True),
        "provider_precedence": classify_failure("rate limit; connection refused"),
        "dependency_precedence": classify_failure("dependency resolution; connection refused"),
        "empty": classify_failure(),
    }
    cause = RuntimeError("connection refused")
    error = RuntimeError("operation failed")
    error.__cause__ = cause
    observations["exception_cause"] = classify_exception(error)
    return json.dumps(observations, indent=2, sort_keys=True) + "\n"


def test_ag2_failure_recording_is_repeatable() -> None:
    first = record_failure_categories()
    second = record_failure_categories()
    assert first == second == FIXTURE.read_text(encoding="utf-8")


@pytest.fixture(autouse=True)
def _pinned_machine() -> Iterator[None]:
    with patch("gobby.utils.machine_id._cached_machine_id", MACHINE_ID):
        yield


def _seed(
    db: HubDatabase, sessions: SessionManager, project_id: str
) -> tuple[LocalAgentRunManager, dict[str, str], tuple[str, str]]:
    """Seed two parents and five runs in creation order; return the UUID labels."""
    labels = {MACHINE_ID: "machine", project_id: "project", MISSING_RUN_ID: "missing-run"}
    parent_ids = []
    for index in (1, 2):
        parent = sessions.register(
            external_id=f"ag2-run-reads-parent-{index}",
            machine_id=MACHINE_ID,
            source="codex",
            project_id=project_id,
        )
        labels[parent.id] = f"parent-{index}"
        parent_ids.append(parent.id)
    child = sessions.register(
        external_id="ag2-run-reads-child-2",
        machine_id=MACHINE_ID,
        source="codex",
        project_id=project_id,
        parent_session_id=parent_ids[0],
    )
    labels[child.id] = "child-2"
    runs = LocalAgentRunManager(db)
    plan = (
        ("run-1", parent_ids[0], None, "completed"),
        ("run-2", parent_ids[0], child.id, "running"),
        ("run-3", parent_ids[0], None, "pending"),
        ("run-4", parent_ids[0], None, "cancelled"),
        ("run-5", parent_ids[1], None, "running"),
    )
    for label, parent_id, child_id, status in plan:
        run_id = RUN_IDS[label]
        labels[run_id] = label
        runs.create(
            parent_session_id=parent_id,
            provider="codex",
            prompt=PROMPT,
            child_session_id=child_id,
            run_id=run_id,
            machine_id=MACHINE_ID,
        )
        if status != "pending":
            runs.start(run_id)
        if status == "completed":
            runs.complete(run_id, result=RESULT)
        elif status == "cancelled":
            runs.cancel(run_id)
    return runs, labels, (parent_ids[0], parent_ids[1])


def _normalize(value: Any, labels: dict[str, str], tmp_root: str, key: str = "") -> Any:
    if isinstance(value, dict):
        return {k: _normalize(v, labels, tmp_root, str(k)) for k, v in value.items()}
    if isinstance(value, list | tuple):
        return [_normalize(item, labels, tmp_root, key) for item in value]
    if value is not None and key.endswith(TIME_KEY_SUFFIXES) and not isinstance(value, bool):
        return "<time>"
    if isinstance(value, str):
        text = value.replace(tmp_root, "<tmp>")
        return UUID_PATTERN.sub(lambda match: labels.get(match.group(0), "<uuid>"), text)
    return value


def _calls(parent_1: str, parent_2: str) -> dict[str, tuple[str, dict[str, Any]]]:
    run_1, run_2 = RUN_IDS["run-1"], RUN_IDS["run-2"]
    return {
        "list_agent_runs.all": ("list_agent_runs", {"parent_session_id": parent_1}),
        "list_agent_runs.limit_2": ("list_agent_runs", {"parent_session_id": parent_1, "limit": 2}),
        "list_agent_runs.status_before_limit": (
            "list_agent_runs",
            {"parent_session_id": parent_1, "status": "running", "limit": 1},
        ),
        "list_agent_runs.status_absent": (
            "list_agent_runs",
            {"parent_session_id": parent_1, "status": "failed"},
        ),
        "list_running_agents.all_active": ("list_running_agents", {}),
        "list_running_agents.all_running": ("list_running_agents", {"status": "running"}),
        "list_running_agents.all_pending": ("list_running_agents", {"status": "pending"}),
        "list_running_agents.parent_2": ("list_running_agents", {"parent_session_id": parent_2}),
        "list_running_agents.bad_scope": ("list_running_agents", {"scope": "elsewhere"}),
        "list_running_agents.bad_status": ("list_running_agents", {"status": "completed"}),
        "get_running_agent.running": ("get_running_agent", {"run_id": run_2}),
        "get_running_agent.terminal": ("get_running_agent", {"run_id": run_1}),
        "get_running_agent.missing": ("get_running_agent", {"run_id": MISSING_RUN_ID}),
        "get_running_agent.malformed": ("get_running_agent", {"run_id": "not-a-run"}),
        "running_agent_stats": ("running_agent_stats", {}),
        "get_agent_result.without_prompt": ("get_agent_result", {"run_id": run_1}),
        "get_agent_result.with_prompt": (
            "get_agent_result",
            {"run_id": run_1, "include_prompt": True},
        ),
        "get_agent_result.missing": ("get_agent_result", {"run_id": MISSING_RUN_ID}),
        "get_agent_capture.missing_run": ("get_agent_capture", {"run_id": MISSING_RUN_ID}),
        "get_agent_capture.no_capture": ("get_agent_capture", {"run_id": run_1}),
    }


async def _read_vectors(
    tools: InternalToolRegistry, runs: LocalAgentRunManager, parents: tuple[str, str]
) -> dict[str, Any]:
    observed: dict[str, Any] = {}
    for name, (tool, arguments) in _calls(*parents).items():
        observed[name] = await tools.call(tool, arguments)
    observed["storage.count_by_session.parent_1"] = runs.count_by_session(parents[0])
    observed["storage.count_by_session.parent_2"] = runs.count_by_session(parents[1])
    return observed


def record_run_reads(
    db: HubDatabase, sessions: SessionManager, project_id: str, tmp_root: Path
) -> tuple[str, str]:
    """Seed once, then record the reads twice through independently built registries."""
    runs, labels, parents = _seed(db, sessions, project_id)
    renders = []
    for _ in range(2):
        tools = create_agents_registry(AgentRunner(db, sessions), session_manager=sessions, db=db)
        observed = asyncio.run(_read_vectors(tools, runs, parents))
        document = {"header": HEADER, "vectors": _normalize(observed, labels, str(tmp_root))}
        renders.append(json.dumps(document, indent=2, sort_keys=True) + "\n")
    return renders[0], renders[1]


def test_ag2_run_read_recording_is_repeatable(
    temp_db: HubDatabase,
    session_manager: SessionManager,
    sample_project: dict[str, Any],
    tmp_path: Path,
) -> None:
    first, second = record_run_reads(temp_db, session_manager, sample_project["id"], tmp_path)
    if os.environ.get(RECORD_ENV) == "1":
        RUN_READS_FIXTURE.write_text(first, encoding="utf-8")
    assert first == second == RUN_READS_FIXTURE.read_text(encoding="utf-8")
