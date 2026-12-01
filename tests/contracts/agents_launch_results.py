"""Stored capture and ``get_agent_result`` runners for the agents launch vector family.

A stored-capture run is one local run, seeded as ``agents_launch_terminate`` seeds it, then
settled with its ``result`` and ``capture_id`` written as the case's ``stored`` block spells
them, so capture slots the capture policy never writes (a missing start or end marker, a
legacy bare end marker) can be read back. ``stored`` keys:

- ``status``: ``cancelled`` (the default), ``error`` or ``success``; ``error`` is the run's
  error text. ``capture: false`` leaves the run with no capture id.
- ``result``: a list of parts joined in order. A string part is literal, with
  ``@start@``, ``@end@`` and ``@legacy-end@`` written as the capture's start marker, its end
  marker and the legacy bare end marker; ``{"repeat": text, "times": n}`` repeats a text;
  ``{"numbered": prefix, "count": n}`` is ``n`` newline-joined numbered lines; and
  ``{"health_capture": parts}`` is the capture slot a health-fail persist writes for the pane
  those parts spell.

An ``agent_result`` case calls ``get_agent_result`` through the agents registry for such a
run. ``handoff`` gives the run a child session and stages its agent-end handoff with those
fields first; ``sandbox`` records a live and a retained violation log with that many entries
(``live_violations``, ``retained_violations``) and a retained settings file in the run's
sandbox metadata.
"""

from __future__ import annotations

import json
from collections.abc import Mapping, Sequence
from pathlib import Path
from typing import Any

from gobby.agents.capture import _capture_slot
from gobby.agents.runner import AgentRunner
from gobby.mcp_proxy.tools.agents_registry import create_agents_registry
from gobby.sessions.handoff_records import build_handoff_payload, stage_agent_end_handoff
from gobby.storage.agents import LocalAgentRunManager
from gobby.storage.sessions import SessionManager
from gobby.utils.terminal_output import redact_terminal_output
from tests.contracts.agents_launch_cases import CaseContext
from tests.contracts.agents_launch_terminate import (
    LOCAL_PANE,
    KillRecordingRuntime,
    local_services,
    seed_local_run,
)
from tests.contracts.vector_clock import FIXED_INSTANT, frozen_clock

LIVENESS_MODULE = "gobby.storage.agents._liveness"
CAPTURE_ID = "a1a00000-0000-4000-8005-000000000001"
LEGACY_END_MARKER = "--- END GOBBY TERMINAL CAPTURE ---"
VIOLATION = {"operation": "read", "path": "/synthetic/denied"}


async def call_agents_tool(
    runner: AgentRunner, context: CaseContext, tool: str, **arguments: Any
) -> Any:
    """Call one ``gobby-agents`` tool through the registry built over the case database."""
    tools = create_agents_registry(
        runner, session_manager=SessionManager(context.db), db=context.db
    )
    # A run's progress age is derived at read time, so the read is on the frozen clock.
    with frozen_clock(utc_now_modules=(LIVENESS_MODULE,)):
        return await tools.call(tool, arguments)


def _markers() -> dict[str, str]:
    return {
        "@start@": f"--- GOBBY TERMINAL CAPTURE {CAPTURE_ID} ---",
        "@end@": f"--- END GOBBY TERMINAL CAPTURE {CAPTURE_ID} ---",
        "@legacy-end@": LEGACY_END_MARKER,
    }


def _part(part: Any) -> str:
    if isinstance(part, str):
        text = part
        for token, marker in _markers().items():
            text = text.replace(token, marker)
        return text
    if "repeat" in part:
        return str(part["repeat"]) * int(part["times"])
    if "numbered" in part:
        return "\n".join(f"{part['numbered']}{index}" for index in range(int(part["count"])))
    pane = stored_result(part["health_capture"])
    return _capture_slot(CAPTURE_ID, redact_terminal_output(pane.strip()))


def stored_result(parts: Sequence[Any]) -> str:
    """The run result a ``stored`` block's ``result`` parts spell."""
    return "".join(_part(part) for part in parts)


def seed_stored_run(context: CaseContext, stored: Mapping[str, Any]) -> tuple[AgentRunner, str]:
    """One settled local run whose result and capture id are the ``stored`` block's."""
    runtime = KillRecordingRuntime(calls=context.calls, snapshot_text=LOCAL_PANE)
    runner = local_services(context, runtime)
    run = seed_local_run(context, runtime)
    runs = LocalAgentRunManager(context.db)
    status = str(stored.get("status", "cancelled"))
    if status == "error":
        runs.fail(run.id, error=str(stored.get("error", "synthetic failure")))
    elif status == "success":
        runs.complete(run.id)
    else:
        runs.cancel(run.id, terminal_reason="user_cancelled")
    capture_id = (
        context.seeded.alias(CAPTURE_ID, "capture") if stored.get("capture", True) else None
    )
    context.db.execute(
        "UPDATE agent_runs SET result = %s, capture_id = %s WHERE id = %s",
        (stored_result(stored.get("result", [])), capture_id, run.id),
    )
    return runner, run.id


def _stage_handoff(context: CaseContext, run_id: str, fields: Mapping[str, Any]) -> None:
    child = context.seeded.sessions["child"]
    context.db.execute("UPDATE agent_runs SET child_session_id = %s WHERE id = %s", (child, run_id))
    stage_agent_end_handoff(
        context.db,
        agent_run_id=run_id,
        child_session_id=child,
        parent_session_id=context.seeded.parent_session_id,
        payload=build_handoff_payload(
            current_state=str(fields["current_state"]),
            next_steps=[str(step) for step in fields["next_steps"]],
        ),
    )


def _write_log(path: Path, entries: int) -> str:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("".join(json.dumps(VIOLATION) + "\n" for _ in range(entries)))
    return str(path)


def _record_sandbox(context: CaseContext, run_id: str, spec: Mapping[str, Any]) -> None:
    home = context.root / "gobby"
    live = home / "runtime" / "managed-executions" / run_id / "logs" / "violations.jsonl"
    retained = home / "logs" / "sandbox-violations"
    settings = retained / f"{run_id}.settings.json"
    settings.parent.mkdir(parents=True, exist_ok=True)
    settings.write_text('{"policy": "synthetic"}\n')
    LocalAgentRunManager(context.db).merge_resume_metadata(
        run_id,
        {
            "sandbox": {
                "backend": "srt",
                "enforced": True,
                "violation_path": _write_log(live, int(spec["live_violations"])),
                "retained_violation_path": _write_log(
                    retained / f"{run_id}.jsonl", int(spec["retained_violations"])
                ),
                "retained_settings_path": str(settings),
            }
        },
    )


async def run_agent_result(context: CaseContext, case_input: Mapping[str, Any]) -> Any:
    """Read one stored-capture run's result payload through ``get_agent_result``."""
    runner, run_id = seed_stored_run(context, case_input.get("stored", {}))
    if "handoff" in case_input:
        _stage_handoff(context, run_id, case_input["handoff"])
    if "sandbox" in case_input:
        _record_sandbox(context, run_id, case_input["sandbox"])
        # The metadata write stamps the row with the wall clock, which the result quotes.
        context.db.execute(
            "UPDATE agent_runs SET updated_at = %s WHERE id = %s", (FIXED_INSTANT, run_id)
        )
    return await call_agents_tool(runner, context, "get_agent_result", run_id=run_id)
