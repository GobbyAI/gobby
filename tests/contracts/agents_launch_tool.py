"""``spawn_agent`` tool runners for the agents launch vector family.

A ``local_spawn_tool`` case calls ``spawn_agent_impl`` for the local machine with the real
``AgentRunner``, the real ``AgentPaneReserver`` over the case database's workspace rows, and
a ``FakeRuntime`` as the runner's terminal runtime, so placement, resume and launch run their
production paths; the result carries the reply plus the workspace's tabs and panes after it.
The launch runs under the default managed sandbox with the local runner's provider doubles and
pins ``SPAWN_MODEL``, so it resolves a model without a stored definition. Inputs:
``placement`` (a ``@workspace@`` value names the case's workspace), ``seat`` (a stored
seat to resume: ``status`` and a recorded ``placement`` of ``none``, ``empty_tab`` or
``no_workspace``), ``resume`` (``"seat"`` resumes it) and ``workspace_fault`` (the workspace
method that raises ``WorkspaceBusyError``, logged in the call log).

A ``remote_spawn_tool`` case calls the ``spawn_agent`` tool from the registry, with the node
double answering, or with ``route_direct`` calls ``spawn_remote_route`` with a synthetic
definition body. Inputs: ``arguments`` (tool arguments, with ``@role@`` tokens),
``project_cap`` (the configured project agent limit), ``calls`` (how many times the tool is
called; the result lists each reply), ``retype`` (the definition body's enablement and grant)
and the remote runner's ``node`` answers.
"""

from __future__ import annotations

import asyncio
import contextlib
from collections.abc import Iterator, Mapping
from typing import Any
from unittest import mock

from gobby.agents import spawn_executor_providers
from gobby.agents.runner import AgentRunner
from gobby.agents.srt_runtime import SandboxLaunch
from gobby.config.app import DaemonConfig
from gobby.hub.machine_routing import RoutedMachine
from gobby.hub.remote_spawn import RemoteSpawnRequest
from gobby.mcp_proxy.tools.spawn_agent import _failure_cleanup, _spawn_guards
from gobby.mcp_proxy.tools.spawn_agent import _implementation as impl
from gobby.mcp_proxy.tools.spawn_agent._factory import create_spawn_agent_registry
from gobby.mcp_proxy.tools.spawn_agent._remote_routing import spawn_remote_route
from gobby.storage.agents import LocalAgentRunManager
from gobby.storage.sessions import SessionManager
from gobby.storage.tasks import LocalTaskManager
from gobby.storage.workspaces import WorkspaceBusyError, WorkspaceManager
from gobby.terminals.workspace_agent_panes import AgentPaneReserver
from gobby.workflows.state_manager import SessionVariableManager
from tests.contracts.agents_launch_cases import (
    LOCAL_MACHINE_ID,
    REMOTE_CHECKOUT,
    REMOTE_MACHINE_ID,
    CaseContext,
)
from tests.contracts.agents_launch_local import provider_doubles
from tests.contracts.agents_launch_remote import script_node
from tests.contracts.vector_support import CallLog
from tests.fixtures.agent_definitions import make_agent_definition

SEAT_TITLE = "synthetic-seat"
WORKSPACE_NAME = "synthetic-workspace"
SPAWN_MODEL = "synthetic-model"
SPAWN_EFFORT = "medium"


class _ScriptedWorkspaces(WorkspaceManager):
    """The workspace store, with one method raising ``WorkspaceBusyError`` when scripted."""

    def __init__(self, db: Any, calls: CallLog, fault: str | None) -> None:
        super().__init__(db)
        self._calls = calls
        self._fault = fault

    def _busy(self, method: str) -> None:
        if self._fault == method:
            self._calls.record("workspaces", method, (), outcome="busy")
            raise WorkspaceBusyError("synthetic layout changed after preflight")

    def create_tab(self, *args: Any, **kwargs: Any) -> Any:
        self._busy("create_tab")
        return super().create_tab(*args, **kwargs)

    def set_pane_terminal(self, *args: Any, **kwargs: Any) -> Any:
        self._busy("set_pane_terminal")
        return super().set_pane_terminal(*args, **kwargs)


def _workspace_rows(workspaces: WorkspaceManager, workspace_id: str) -> dict[str, Any]:
    tabs = workspaces.list_tabs(workspace_id)
    panes = workspaces.list_panes(workspace_id)
    return {
        "tabs": [{"id": tab.id, "title": tab.title} for tab in tabs],
        "panes": [
            {"id": pane.id, "tab_id": pane.tab_id, "terminal_id": pane.terminal_id}
            for pane in panes
        ],
    }


def _seat_placement(kind: object, workspace_id: str, tab_id: str | None) -> dict[str, Any] | None:
    """The placement a seat's previous run recorded, by kind."""
    if kind == "empty_tab":
        return {
            "kind": "split",
            "workspace_id": workspace_id,
            "title": SEAT_TITLE,
            "beside_pane_id": "a1a00000-0000-4000-8004-000000000001",
            "tab_id": tab_id,
            "axis": "vertical",
        }
    if kind == "no_workspace":
        return {
            "kind": "split",
            "title": SEAT_TITLE,
            "beside_pane_id": "a1a00000-0000-4000-8004-000000000001",
            "tab_id": "a1a00000-0000-4000-8004-000000000002",
            "axis": "vertical",
        }
    return None


def _seed_seat(
    context: CaseContext, workspaces: WorkspaceManager, workspace_id: str, spec: Mapping[str, Any]
) -> str:
    """A stored seat whose last run ended, recording the placement ``spec`` names."""
    db, seeded = context.db, context.seeded
    tab_id: str | None = None
    if spec.get("placement") == "empty_tab":
        change = workspaces.create_tab(
            workspace_id,
            pane_id="a1a00000-0000-4000-8004-000000000003",
            project_id=seeded.project_id,
            title=SEAT_TITLE,
        )
        tab_id = change.tabs[0].id
        db.execute("DELETE FROM workspace_panes WHERE id = %s", (change.panes[0].id,))
    placement = _seat_placement(spec.get("placement"), workspace_id, tab_id)
    runs = LocalAgentRunManager(db)
    run = runs.create(
        parent_session_id=seeded.parent_session_id,
        provider="claude",
        prompt="Run the synthetic launch",
        agent_name="synthetic-agent",
        resume_metadata_json=None if placement is None else {"placement": placement},
    )
    runs.start(run.id)
    runs.cancel(run.id, terminal_reason="daemon_stop")
    seat = seeded.sessions["seat"]
    db.execute(
        "UPDATE sessions SET agent_run_id = %s, parent_session_id = %s WHERE id = %s",
        (run.id, seeded.parent_session_id, seat),
    )
    db.execute("UPDATE agent_runs SET child_session_id = %s WHERE id = %s", (seat, run.id))
    seeded.alias(run.id, "previous-run")
    return seat


async def _drain_background() -> None:
    while impl._spawn_background_tasks:
        await asyncio.gather(*list(impl._spawn_background_tasks.values()))


async def run_local_spawn_tool(
    context: CaseContext, case_input: Mapping[str, Any]
) -> dict[str, Any]:
    """Call ``spawn_agent_impl`` on the local machine through the pane reserver."""
    db, seeded, calls = context.db, context.seeded, context.calls
    manager, registry, coordinator, _runtime = context.terminal_services()
    sessions = SessionManager(db)
    runner = AgentRunner(db, sessions, max_agent_depth=5)
    runner.terminal_manager = manager
    runner.terminal_runtime_registry = registry
    runner.write_coordinator = coordinator
    # Placement addresses panes through the node's ref, which a registered machine holds.
    db.execute("UPDATE machines SET ref = %s WHERE id = %s", (0, LOCAL_MACHINE_ID))
    workspaces = _ScriptedWorkspaces(db, calls, case_input.get("workspace_fault"))
    workspace = workspaces.create(LOCAL_MACHINE_ID, WORKSPACE_NAME)[0]
    seeded.alias(workspace.id, "workspace")

    async def publish(event: Mapping[str, Any]) -> None:
        calls.record("workspace_events", "publish", (event["kind"],))

    reserver = AgentPaneReserver(
        workspaces=workspaces,
        terminals=manager,
        registry=registry,
        sessions=sessions,
        publish=publish,
    )
    resume: str | None = None
    if "seat" in case_input:
        resume = _seed_seat(context, workspaces, workspace.id, case_input["seat"])
    placement = case_input.get("placement")
    if isinstance(placement, Mapping):
        placement = {
            kind: {
                key: workspace.id if value == "@workspace@" else value
                for key, value in dict(spec).items()
            }
            for kind, spec in placement.items()
        }
    with _sandbox_host_doubles(context), provider_doubles(calls):
        reply = await impl.spawn_agent_impl(
            prompt="Run the synthetic launch",
            runner=runner,
            provider="claude",
            agent_lookup_name="synthetic-agent",
            task_id=seeded.tasks[str(case_input["task"])] if "task" in case_input else None,
            task_manager=LocalTaskManager(db) if "task" in case_input else None,
            claim=bool(case_input.get("claim", True)),
            parent_session_id=seeded.parent_session_id,
            project_path=seeded.checkout,
            target_project_id=seeded.project_id,
            session_manager=sessions,
            db=db,
            daemon_config=DaemonConfig(),
            model=SPAWN_MODEL,
            reasoning_effort=SPAWN_EFFORT,
            placement=placement,
            agent_pane_reserver=reserver,
            project_context_authoritative=True,
            resume_session_id=resume if case_input.get("resume") == "seat" else None,
        )
        await _drain_background()
    return {"spawn": reply, "workspace": _workspace_rows(workspaces, workspace.id)}


@contextlib.contextmanager
def _sandbox_host_doubles(context: CaseContext) -> Iterator[None]:
    """Log the post-launch health check and the managed sandbox's host collaborators.

    The health check would schedule a delayed probe. The install check reads the pinned
    sandbox install under the host's tool directory, which a case home does not hold. The
    sandbox launch renders a policy listing every sensitive root on the recording host and
    starts a platform-only monitor, so its double answers a managed launch whose runtime
    paths sit under the case root; the argv the provider path wraps with it is recorded. The
    launched pid's start-time probe answers that the fake runtime's synthetic pid names no
    process, so no host process is ever matched to the run.
    """
    calls = context.calls
    runtime = context.root / "srt"

    def schedule(*_args: object, **_kwargs: object) -> None:
        calls.record("spawn_health", "schedule", ())

    def verify(**_kwargs: object) -> None:
        calls.record("sandbox_gate", "verify_srt_installation_for_launch", ())

    def no_process(pid: int) -> None:
        calls.record("spawn_pid", "starttime", (pid,))

    async def launch(*, config: Any, provider: str, run_id: str, **_kwargs: object) -> Any:
        calls.record("srt_runtime", "prepare_sandbox_launch", (provider, config.backend, run_id))
        return SandboxLaunch(
            backend="srt",
            enforced=True,
            runtime_version="synthetic",
            policy_path=str(runtime / "policy.json"),
            violation_path=str(runtime / "violations.log"),
            provider_executable=str(context.root / "bin" / provider),
            node_path=str(runtime / "node"),
            runner_path=str(runtime / "runner.js"),
        )

    with (
        mock.patch(
            "gobby.mcp_proxy.tools.spawn_agent._execution.schedule_spawn_health_check", schedule
        ),
        mock.patch("gobby.agents.sandbox_gate.verify_srt_installation_for_launch", verify),
        mock.patch.object(spawn_executor_providers, "prepare_sandbox_launch", launch),
        mock.patch.object(_failure_cleanup, "_pid_starttime", no_process),
    ):
        yield


@contextlib.contextmanager
def _project_cap(calls: CallLog, cap: object) -> Iterator[None]:
    if cap is None:
        yield
        return

    def configured() -> int:
        calls.record("config", "max_active_agents", ())
        return int(str(cap))

    with mock.patch.object(_spawn_guards, "configured_max_active_agents", configured):
        yield


async def _route_direct(context: CaseContext, case_input: Mapping[str, Any]) -> dict[str, Any]:
    """``spawn_remote_route`` with a synthetic definition body that asks to retype the seat."""
    db, seeded = context.db, context.seeded
    spec = dict(case_input.get("retype", {}))
    body = make_agent_definition(
        name="synthetic-retyped-seat",
        prompts={"agent": "Continue the synthetic seat"},
        enabled=bool(spec.get("enabled", True)),
        capabilities=["accept_resume_retype"] if spec.get("granted", True) else [],
    )
    target = seeded.sessions["target"]
    SessionVariableManager(db).set_variable(target, "_agent_type", "synthetic-stored-seat")
    sessions = SessionManager(db)
    return await spawn_remote_route(
        db,
        routed=RoutedMachine(REMOTE_MACHINE_ID, local=False, checkout_root=REMOTE_CHECKOUT),
        session_manager=sessions,
        task_manager=LocalTaskManager(db),
        runner=AgentRunner(db, sessions, max_agent_depth=5),
        daemon_config=DaemonConfig(),
        placement=None,
        request=RemoteSpawnRequest(
            parent_session_id=seeded.parent_session_id,
            project_id=seeded.project_id,
            prompt="Run the synthetic launch",
            provider="claude",
            agent_name=body.name,
            agent_body=body,
            resume_session_id=target,
        ),
    )


async def run_remote_spawn_tool(
    context: CaseContext, case_input: Mapping[str, Any]
) -> dict[str, Any]:
    """Call the ``spawn_agent`` tool (or the remote route) for a run on the remote machine."""
    db, seeded = context.db, context.seeded
    script_node(context, case_input.get("node"))
    if case_input.get("route_direct"):
        return await _route_direct(context, case_input)
    sessions = SessionManager(db)
    tool = create_spawn_agent_registry(
        AgentRunner(db, sessions, max_agent_depth=5),
        task_manager=LocalTaskManager(db),
        session_manager=sessions,
        db=db,
        config_resolver=lambda: DaemonConfig(),
    )
    arguments = {
        "prompt": "Run the synthetic launch",
        "parent_session_id": seeded.parent_session_id,
        **seeded.resolve_all(dict(case_input.get("arguments", {}))),
    }
    replies: list[Any] = []
    with _project_cap(context.calls, case_input.get("project_cap")):
        for _ in range(int(case_input.get("calls", 1))):
            replies.append(await tool.call("spawn_agent", dict(arguments)))
    if len(replies) == 1:
        reply: dict[str, Any] = replies[0]
        return reply
    return {**replies[-1], "earlier": replies[:-1]}
