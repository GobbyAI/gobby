"""gobby-agents runbook tool: the read-only seat guard (#23329)."""

from __future__ import annotations

from dataclasses import asdict
from typing import Any

from gobby.agents.runbook_seats import RunbookSeatRefusal, RunbookSeatStores, check_runbook_seats
from gobby.mcp_proxy.tools.agents_context import AgentsRegistryContext
from gobby.mcp_proxy.tools.internal import InternalToolRegistry
from gobby.mcp_proxy.tools.spawn_agent._launch_settings import load_model_defaults
from gobby.storage.agents import LocalAgentRunManager
from gobby.storage.definitions.agents import AgentDefinitionManager
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.pipelines import LocalPipelineExecutionManager
from gobby.storage.sessions import SessionManager
from gobby.storage.tasks import LocalTaskManager
from gobby.storage.workspaces import WorkspaceManager


def runbook_seat_stores(db: HubDatabase) -> RunbookSeatStores:
    """Build the guard's stores over one hub database."""
    return RunbookSeatStores(
        sessions=SessionManager(db),
        executions=lambda project_id: LocalPipelineExecutionManager(db, project_id),
        definitions=AgentDefinitionManager(db),
        workspaces=WorkspaceManager(db),
        runs=LocalAgentRunManager(db),
        tasks=LocalTaskManager(db),
    )


def register_runbook_seat_tools(registry: InternalToolRegistry, ctx: AgentsRegistryContext) -> None:
    @registry.tool(
        name="check_runbook_seats",
        description=(
            "Read-only runbook seat guard, the runbook's first step. Call it from a pipeline "
            "mcp step. requested is comma-separated seat names; catalogue is a list of "
            "{name, title, agent}. Refuses when the same runbook is still launching for the "
            "same project in the same workspace on the same machine, or when a seat's agent "
            "definition is missing or disabled. report_to, if supplied, is a session ref that "
            "must be live and whose definition admits every seat launched; require_report_to "
            "rejects omission. "
            "launch names the seats to start; skip_live_seats leaves out each requested seat whose "
            "agent already runs on this machine with a live session in this project. live maps "
            "each such seat to that session: with task, every catalogue seat launched for that "
            "task, requested or not; without task, the requested seats only; when runs tie, the "
            "newest is mapped. tab_title names the runbook tab; with task it "
            "becomes '<tab_title> - #<seq>', and tab_exists reports that tab of the workspace. "
            "seat_models maps a seat name to the model its launch takes; a seat that launches "
            "with no model there and none on its agent definition is refused. "
            "On success it returns the checked seats."
        ),
        read_only=True,
    )
    def check_runbook_seats_tool(
        requested: str,
        catalogue: list[dict[str, Any]],
        workspace: str,
        report_to: str | None = None,
        require_report_to: bool = False,
        skip_live_seats: bool = False,
        tab_title: str | None = None,
        task: str | None = None,
        seat_models: dict[str, str | None] | None = None,
    ) -> dict[str, Any]:
        caller_ref = ctx.get_current_session_id()
        if ctx.db is None or not caller_ref:
            return {
                "success": False,
                "error": "check_runbook_seats needs a database and a caller session",
            }
        try:
            caller_session_id = ctx.resolve_session_id(caller_ref)
            report_session = (
                ctx.resolve_session_id(report_to)
                if report_to is not None and report_to.strip()
                else report_to
            )
            admitted = check_runbook_seats(
                runbook_seat_stores(ctx.db),
                caller_session_id=caller_session_id,
                workspace=workspace,
                requested=requested,
                catalogue=catalogue,
                report_to=report_session,
                require_report_to=require_report_to,
                skip_live_seats=skip_live_seats,
                tab_title=tab_title,
                task=task,
                seat_models=seat_models,
                model_defaults_for=lambda project_id: load_model_defaults(ctx.db, project_id),
            )
        except RunbookSeatRefusal as exc:
            return {"success": False, "error": str(exc), "error_code": "runbook_seat_refused"}
        except ValueError as exc:
            return {"success": False, "error": str(exc)}
        # No "error" key on success: execute_mcp_step fails any result that carries one.
        return {"success": True, **asdict(admitted)}
