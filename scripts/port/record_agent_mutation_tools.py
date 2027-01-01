"""Record agent mutation tool answers through the Python internal registry.

All run, session and checkout facts are synthetic. The recorder does not construct
any daemon, database or real terminal.
"""

from __future__ import annotations

import asyncio
import json
from dataclasses import dataclass, replace
from types import SimpleNamespace
from typing import cast

from gobby.mcp_proxy.tools.agents_checkpoint_tools import register_agent_checkpoint_tools
from gobby.mcp_proxy.tools.agents_context import AgentsRegistryContext
from gobby.mcp_proxy.tools.agents_lifecycle_tools import register_agent_lifecycle_tools
from gobby.mcp_proxy.tools.agents_query_tools import register_agent_query_tools
from gobby.mcp_proxy.tools.internal import InternalToolRegistry

SESSION = "72000000-0000-4000-8000-000000000001"
OTHER_SESSION = "72000000-0000-4000-8000-000000000003"
ACTIVE = "75111223-1000-4000-8000-000000000001"
FINISHED = "75000000-0000-4000-8000-000000000002"
MISSING = "75000000-0000-4000-8000-000000000003"


@dataclass(frozen=True)
class Case:
    name: str
    tool: str
    arguments: dict[str, object]
    caller: str | None = SESSION


CASES = (
    Case("stop_missing", "stop_agent", {"run_id": MISSING}),
    Case("stop_inactive", "stop_agent", {"run_id": FINISHED}),
    Case("kill_bad_signal", "kill_agent", {"run_id": ACTIVE, "signal": "invalid"}),
    Case("kill_success_for_another", "kill_agent", {"run_id": ACTIVE, "status": "success"}),
    Case(
        "end_without_context",
        "end_agent_run",
        {"current_state": "Synthetic work is complete", "next_steps": ["Review the changes"]},
        caller=None,
    ),
    Case("unregister_finished", "unregister_agent", {"run_id": FINISHED}),
    Case("unregister_missing", "unregister_agent", {"run_id": MISSING}),
    Case("unregister_active", "unregister_agent", {"run_id": ACTIVE}),
    Case(
        "helpers_no_matches",
        "cancel_stale_helpers",
        {"parent_session_id": SESSION, "agent_name": "synthetic-helper"},
    ),
    Case("checkpoint_without_coordinator", "checkpoint_agent_worktree", {"run_id": FINISHED}, None),
    Case("checkpoint_active_run", "checkpoint_agent_worktree", {"run_id": ACTIVE}),
    Case(
        "checkpoint_wrong_coordinator",
        "checkpoint_agent_worktree",
        {"run_id": FINISHED},
        OTHER_SESSION,
    ),
    Case("checkpoint_no_child_boundary", "checkpoint_agent_worktree", {"run_id": FINISHED}),
)


@dataclass(frozen=True)
class Run:
    id: str
    status: str
    parent_session_id: str = SESSION
    child_session_id: str | None = None
    task_id: str | None = None
    agent_name: str = "synthetic-agent"


def registry(caller: str | None) -> InternalToolRegistry:
    runs = {ACTIVE: Run(ACTIVE, "running"), FINISHED: Run(FINISHED, "success")}

    def cancel_run(run_id: str) -> bool:
        run = runs.get(run_id)
        if run is None or run.status not in {"pending", "running"}:
            return False
        runs[run_id] = replace(run, status="cancelled")
        return True

    manager = SimpleNamespace(
        get=runs.get, list_by_parent=lambda _: list(runs.values()), db=object()
    )
    # Each fake supplies only the facts reached by these selected cases.
    ctx = cast(
        AgentsRegistryContext,
        SimpleNamespace(
            runner=SimpleNamespace(get_run=runs.get, cancel_run=cancel_run),
            agent_run_manager=manager,
            db=None,
            task_manager=object(),
            worktree_storage=object(),
            session_manager=None,
            lifecycle_monitor=None,
            completion_registry=None,
            resolve_session_id=lambda ref: ref,
            get_current_session_id=lambda: caller,
            get_current_agent_run_id=lambda: None,
        ),
    )
    tools = InternalToolRegistry("gobby-agents")
    register_agent_lifecycle_tools(tools, ctx)
    register_agent_query_tools(tools, ctx)
    register_agent_checkpoint_tools(tools, ctx)
    return tools


async def main() -> None:
    answers = []
    for case in CASES:
        tools = registry(case.caller)
        answers.append(
            {
                "name": case.name,
                "tool": case.tool,
                "arguments": case.arguments,
                "caller": case.caller,
                "result": await tools.call(case.tool, case.arguments),
            }
        )
    print(json.dumps(answers, indent=2))


if __name__ == "__main__":
    asyncio.run(main())
