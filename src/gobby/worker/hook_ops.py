"""Worker operations used by native hook handlers during the port."""

from typing import Any


async def finalize_resume_handoff(
    *, original_run_id: str, successor_run_id: str, child_session_id: str
) -> None:
    """Finalize the resolved run handoff using the worker's database and registry."""
    from gobby.agents.resume_finalization import finalize_resume_handoff_async
    from gobby.worker.gate import current_owner

    runner = current_owner()
    await finalize_resume_handoff_async(
        runner.database,
        original_run_id=original_run_id,
        successor_run_id=successor_run_id,
        child_session_id=child_session_id,
        completion_registry=runner.completion_registry,
    )


def require_live_terminal_session(
    runner: Any,
    *,
    session_id: str,
    machine_id: str,
    project_id: str,
    source: str,
    external_id: str,
    purpose: str,
) -> Any:
    """Reread the session row; raise fixed text unless it is this machine's live terminal.

    The eight checks: the machine is local, the row exists, and the row's machine,
    project, source, external id, terminal session type and owner status all match.
    """
    from gobby.terminal_ownership import TERMINAL_OWNER_STATUSES
    from gobby.utils.machine_id import get_machine_id

    if not machine_id or machine_id != get_machine_id():
        raise ValueError(f"{purpose} requires the local machine")
    session = runner.session_manager.get(session_id)
    if (
        session is None
        or session.machine_id != machine_id
        or session.project_id != project_id
        or session.source != source
        or not external_id
        or session.external_id != external_id
        or session.session_type != "terminal"
        or session.status not in TERMINAL_OWNER_STATUSES
    ):
        raise ValueError(f"{purpose} requires a matching live terminal session")
    return session


async def consume_and_schedule_handoff_compact_continuation(
    *, session_id: str, machine_id: str, project_id: str, source: str, external_id: str
) -> dict[str, bool]:
    """Delegate a confirmed compact on a settled local terminal row to Python."""
    from gobby.runner_lifecycle_agents import _run_db
    from gobby.sessions import compact_continuation
    from gobby.worker.gate import current_owner

    runner = current_owner()

    def schedule() -> bool:
        session = require_live_terminal_session(
            runner,
            session_id=session_id,
            machine_id=machine_id,
            project_id=project_id,
            source=source,
            external_id=external_id,
            purpose="compact continuation",
        )
        return compact_continuation.consume_and_schedule_handoff_compact_continuation(
            runner.database,
            pending_session_id=session_id,
            target_session=session,
            loop=runner.main_loop,
            terminal_manager=runner.terminal_manager,
            terminal_runtime_registry=runner.terminal_runtime_registry,
        )

    return {"scheduled": await _run_db(runner, schedule)}


# Throwaway D75 shims; S3-DELETE deletes them. Native hook handlers reach Python's
# handoff delivery through one op with four entries. Each entry rebuilds only the
# input its Python target reads, after the eight-check guard, and replies with a bool.


async def handoff_delivery(
    *,
    entry: str,
    session_id: str,
    machine_id: str,
    project_id: str,
    source: str,
    external_id: str,
    mcp_server: str | None,
    mcp_tool: str | None,
    tool_output: object,
    tool_outcome: dict[str, object] | None,
) -> bool:
    """Run one native handoff hop through Python's own delivery path."""
    from gobby.runner_lifecycle_agents import _run_db
    from gobby.worker.gate import current_owner

    tool: dict[str, object] = {
        "mcp_server": mcp_server,
        "mcp_tool": mcp_tool,
        "tool_output": tool_output,
        "tool_outcome": tool_outcome,
    }
    if entry == "after_tool":
        if mcp_server is None or mcp_tool is None or tool_outcome is None:
            raise ValueError("after_tool handoff delivery requires the tool fields")
    elif any(value is not None for value in tool.values()):
        raise ValueError("this handoff delivery entry takes no tool fields")
    runner = current_owner()

    def deliver() -> bool:
        session = require_live_terminal_session(
            runner,
            session_id=session_id,
            machine_id=machine_id,
            project_id=project_id,
            source=source,
            external_id=external_id,
            purpose="handoff delivery",
        )
        return _deliver(runner, entry, session, tool)

    return bool(await _run_db(runner, deliver))


def _deliver(runner: Any, entry: str, session: Any, tool: dict[str, object]) -> bool:
    """Call the entry's Python target with the input it reads, rebuilt from the row."""
    from datetime import UTC, datetime

    from gobby.hooks import terminal_handoff_delivery
    from gobby.hooks.events import HookEvent, HookEventType, SessionSource
    from gobby.sessions import codex_compact_watch, compact_continuation
    from gobby.storage.agents import LocalAgentRunManager

    if entry == "compact_boundary":
        compact_continuation.notify_compact_boundary(
            runner.database, session.id, session.terminal_context
        )
        return True
    if entry == "codex_compact_watch":
        return codex_compact_watch.watch_codex_out_of_band_compact(
            runner.database,
            session,
            loop=runner.main_loop,
            terminal_manager=runner.terminal_manager,
            terminal_runtime_registry=runner.terminal_runtime_registry,
        )
    after_tool = entry == "after_tool"
    event = HookEvent(
        event_type=HookEventType.AFTER_TOOL if after_tool else HookEventType.STOP,
        session_id=session.external_id,
        source=SessionSource(session.source),
        timestamp=datetime.now(UTC),
        data=tool if after_tool else {},
        metadata={"_platform_session_id": session.id},
    )
    schedule = (
        terminal_handoff_delivery.schedule_terminal_handoff_delivery
        if after_tool
        else terminal_handoff_delivery.schedule_staged_handoff_on_stop
    )
    return schedule(
        event,
        session_manager=runner.session_manager,
        agent_run_manager=LocalAgentRunManager(runner.database),
        event_loop=runner.main_loop,
        terminal_manager=runner.terminal_manager,
        terminal_runtime_registry=runner.terminal_runtime_registry,
    )
