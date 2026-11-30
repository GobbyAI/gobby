"""Remote stop, node terminate, remote idle and health pass runners for the launch family.

Each remote case first launches one run on the remote machine through ``spawn_remote_agent``
(the node double accepts its ``agent.spawn``) and starts it, so the run is running on its
pending node terminal. The node double then answers the case's other node commands in order.

- ``remote_stop``: the node has reported the run's pane, and the hub's
  ``RemoteTerminalRuntime.terminate`` stops it with ``agent.cancel`` frames, sleeping its
  grace period between a refused TERM and the KILL. Each grace sleep is logged as ``sleep``;
  the result is whether the reported pane is marked stopped afterwards. With ``input.setup``
  ``no_run`` (a node terminal row bound to no run) or ``run_gone`` (a terminal naming a run
  that no longer exists) nothing is launched and the stop sends no node command.
- ``remote_terminate``: the node posts ``/api/nodes/runs/terminate`` for the run, and the
  result is the hub's verdict. ``input.setup`` settles the run first (``settled``), marks it
  recovery protected (``recovery_protected``), binds it to a closed task
  (``closed_bound_task``, the seeded ``main`` task), or wires no terminal services
  (``no_terminal_services``); ``timeout_seconds`` and ``now_offset_seconds`` age the run
  against a frozen route clock, and the child session's timestamps are fixed for the case.
- ``remote_idle``: the node has reported idle facts for the pane, idle tracking started long
  ago with ``input.reprompts`` reprompts sent, and one ``check_idle_agents`` pass runs with
  the hub's real idle handler. The result is the number of runs it handled.
- ``health_pass``: one ``check_unhealthy_agents`` pass; its remote reconciler call is logged
  as ``reconcile`` with what it cleaned.
"""

from __future__ import annotations

import asyncio
import contextlib
import dataclasses
import time
import types
from collections.abc import Iterator, Mapping
from datetime import datetime, timedelta
from typing import Any, cast
from unittest import mock

from fastapi.routing import APIRoute

from gobby.agents.agent_cleanup import AgentCleanupHandler
from gobby.agents.agent_health import AgentHealthMonitor
from gobby.agents.idle_check_handler import IdleCheckHandler
from gobby.agents.idle_detector import IdleDetector
from gobby.agents.prompt_detector import PromptDetector
from gobby.agents.stall_classifier import StallClassifier
from gobby.agents.watchdog import WatchdogReaderRegistry
from gobby.config.terminals import TerminalConfig
from gobby.hub import remote_runtime
from gobby.hub.node_commands import CONTRACT_VERSION, ReportAgent
from gobby.hub.remote_pane import remote_pane_store
from gobby.servers.routes import node_runs
from gobby.storage.agents import AgentRun, LocalAgentRunManager
from gobby.storage.sessions import SessionManager
from gobby.storage.terminals import Terminal, TerminalManager
from gobby.terminals.services import TerminalServices
from tests.agents.detection_test_support import BundledDetectionRegistry
from tests.contracts.agents_launch_cases import REMOTE_MACHINE_ID, CaseContext
from tests.contracts.agents_launch_remote import run_remote_spawn
from tests.contracts.vector_clock import FIXED_INSTANT, frozen_clock
from tests.contracts.vector_support import CallLog
from tests.terminals.fakes import FakeRuntime

REMOTE_TAIL = "Reading files...\n"
TERMINATE_ROUTE = "/api/nodes/runs/terminate"
MAX_REPROMPTS = 2
IDLE_LONG_AGO_SECONDS = 10_000
NODE_TERMINAL_ID = "a1a00000-0000-4000-8004-000000000002"
GONE_RUN_ID = "a1a00000-0000-4000-8003-000000000002"
LIVENESS_MODULE = "gobby.storage.agents._liveness"


async def launch_remote_run(
    context: CaseContext, case_input: Mapping[str, Any]
) -> tuple[AgentRun, Terminal]:
    """Launch one run on the remote machine, bind its terminal and start it."""
    spawned = await run_remote_spawn(context, case_input)
    run_id, terminal_id = str(spawned["run_id"]), str(spawned["terminal_id"])
    runs = LocalAgentRunManager(context.db)
    runs.update_runtime(run_id, pid=None, terminal_id=terminal_id)
    runs.start(run_id)
    child_session_id = spawned.get("child_session_id")
    if child_session_id is not None:
        # Verdicts and liveness quote the child session's times, so the case fixes them.
        context.db.execute(
            "UPDATE sessions SET created_at = %s, updated_at = %s, last_activity = %s"
            " WHERE id = %s",
            (FIXED_INSTANT, FIXED_INSTANT, FIXED_INSTANT, child_session_id),
        )
    run = runs.get(run_id)
    terminal = TerminalManager(context.db).get(terminal_id)
    if run is None or terminal is None:
        raise AssertionError("the remote launch recorded no run or terminal")
    return run, terminal


def report_pane(
    context: CaseContext,
    run: AgentRun,
    terminal: Terminal,
    *,
    idle: Mapping[str, Any] | None = None,
    composer: str = "empty",
    tail: str = REMOTE_TAIL,
) -> None:
    """Apply one node report that carries the run's pane at revision 1."""
    pane = {
        "run_id": run.id,
        "terminal_id": terminal.id,
        "pid": 4242,
        "locator": f"pane-{terminal.id}",
        "locator_key": f"synthetic-host:{terminal.id}",
        "workspace": None,
        "pane": {
            "attention": None,
            "injections": 0,
            "composer": {"state": composer, "line": None},
            "idle": None if idle is None else dict(idle),
            "tail": tail,
        },
        "sandbox": None,
    }
    entries = context.node.report_panes(terminal.machine_id, [pane])
    agents = [ReportAgent.model_validate(entry) for entry in entries]
    remote_pane_store().apply_report(terminal.machine_id, 1, agents)


class _LoggedAsyncio(types.ModuleType):
    """``asyncio`` for one module, with ``sleep`` logged and returning at once."""

    def __init__(self, real: types.ModuleType, calls: CallLog) -> None:
        super().__init__(real.__name__)
        self._real = real
        self._calls = calls

    async def sleep(self, seconds: float, result: object = None) -> object:
        self._calls.record("asyncio", "sleep", (seconds,))
        await self._real.sleep(0)
        return result

    def __getattr__(self, name: str) -> object:
        return getattr(self._real, name)


@contextlib.contextmanager
def grace_sleeps_logged(calls: CallLog) -> Iterator[None]:
    """Log the remote runtime's grace sleeps instead of waiting them out."""
    with mock.patch.object(remote_runtime, "asyncio", _LoggedAsyncio(asyncio, calls)):
        yield


def _unbound_node_terminal(context: CaseContext, setup: str) -> Terminal:
    """A node terminal row bound to no run; ``run_gone`` names a run that does not exist."""
    seeded = context.seeded
    terminals = TerminalManager(context.db)
    terminal = terminals.create_pending(
        seeded.alias(NODE_TERMINAL_ID, "node-terminal"),
        seeded.project_id,
        "native",
        "gobby",
        "synthetic-node-spawn-key",
        machine_id=REMOTE_MACHINE_ID,
    )
    if setup == "run_gone":
        # The row's run reference would be cleared with the run, so the stop is handed a
        # terminal that still names it.
        return dataclasses.replace(terminal, agent_run_id=seeded.alias(GONE_RUN_ID, "gone-run"))
    return terminal


async def run_remote_stop(context: CaseContext, case_input: Mapping[str, Any]) -> dict[str, Any]:
    """Stop one reported remote run through the hub's remote terminal runtime."""
    setup = case_input.get("setup")
    if setup in ("no_run", "run_gone"):
        unbound = _unbound_node_terminal(context, str(setup))
        await remote_runtime.RemoteTerminalRuntime(context.db).terminate(unbound, grace_seconds=5.0)
        entry = remote_pane_store().get(unbound.id, unbound.machine_id)
        return {"stopped": None if entry is None else entry.stopped}
    run, terminal = await launch_remote_run(context, case_input)
    report_pane(context, run, terminal)
    with grace_sleeps_logged(context.calls):
        await remote_runtime.RemoteTerminalRuntime(context.db).terminate(
            terminal, grace_seconds=float(case_input.get("grace_seconds", 5.0))
        )
    entry = remote_pane_store().get(terminal.id, terminal.machine_id)
    return {"stopped": None if entry is None else entry.stopped}


class _NodeIdentity:
    """The front door's verified identity for the remote machine's node."""

    machine_id = REMOTE_MACHINE_ID


class _NodeAuth:
    def verified_front_door_identity(self, request: object) -> _NodeIdentity:
        del request
        return _NodeIdentity()


class _NodePost:
    """A node's JSON post, read once by the route."""

    def __init__(self, body: Mapping[str, Any]) -> None:
        self._body = dict(body)

    async def json(self) -> dict[str, Any]:
        return dict(self._body)


def _frozen_datetime(offset_seconds: float) -> type[datetime]:
    instant = FIXED_INSTANT + timedelta(seconds=offset_seconds)

    class FrozenDatetime(datetime):
        @classmethod
        def now(cls, tz: Any = None) -> FrozenDatetime:
            moment = instant if tz is None else instant.astimezone(tz)
            return cast(FrozenDatetime, moment)

    return FrozenDatetime


def _prepare_terminate(context: CaseContext, run: AgentRun, case_input: Mapping[str, Any]) -> None:
    runs = LocalAgentRunManager(context.db)
    setup = case_input.get("setup")
    if setup == "settled":
        runs.cancel(run.id, terminal_reason="user_cancelled")
    if setup == "recovery_protected":
        runs.merge_resume_metadata(run.id, {"reconciliation_pending": True})
    if setup == "closed_bound_task":
        context.db.execute(
            "UPDATE agent_runs SET task_id = %s WHERE id = %s",
            (context.seeded.tasks["main"], run.id),
        )
    if "timeout_seconds" in case_input:
        context.db.execute(
            "UPDATE agent_runs SET timeout_seconds = %s WHERE id = %s",
            (case_input["timeout_seconds"], run.id),
        )


async def run_remote_terminate(
    context: CaseContext, case_input: Mapping[str, Any]
) -> dict[str, Any]:
    """Post one node terminate for the remote run and return the hub's verdict."""
    run, _terminal = await launch_remote_run(context, case_input)
    _prepare_terminate(context, run, case_input)
    manager, registry, _coordinator, _fake = context.terminal_services()
    terminals = (
        None
        if case_input.get("setup") == "no_terminal_services"
        else TerminalServices(manager=manager, registry=registry)
    )
    services = types.SimpleNamespace(
        database=context.db,
        terminal_services=terminals,
        session_manager=SessionManager(context.db),
        agent_lifecycle_monitor=None,
    )
    server = types.SimpleNamespace(services=services, config=None, auth_service=_NodeAuth())
    router = node_runs.create_node_runs_router(cast(Any, server))
    endpoint = next(
        route.endpoint
        for route in router.routes
        if isinstance(route, APIRoute) and route.path == TERMINATE_ROUTE
    )
    body = {
        "v": CONTRACT_VERSION,
        "run_id": run.id,
        "checkpoint": None,
        **dict(case_input["body"]),
    }
    offset = float(case_input.get("now_offset_seconds", 0))
    # The route ages the run against its own wall clock, which the case freezes.
    with mock.patch.object(node_runs, "datetime", _frozen_datetime(offset)):
        verdict: dict[str, Any] = await endpoint(_NodePost(body))
    return verdict


async def _direct(func: Any, *args: Any, **kwargs: Any) -> Any:
    return func(*args, **kwargs)


def _cleanup_handler(calls: CallLog) -> AgentCleanupHandler:
    handler = types.SimpleNamespace(cleanup_agent=calls.async_recorder("cleanup", "cleanup_agent"))
    return cast(AgentCleanupHandler, handler)


async def run_remote_idle(context: CaseContext, case_input: Mapping[str, Any]) -> dict[str, Any]:
    """One idle pass over a remote run from the facts its node reported."""
    run, terminal = await launch_remote_run(context, case_input)
    report_pane(
        context,
        run,
        terminal,
        idle=case_input["idle"],
        composer=str(case_input.get("composer", "empty")),
    )
    return await idle_pass(context, run, int(case_input.get("reprompts", 0)))


async def idle_pass(
    context: CaseContext, run: AgentRun, reprompts: int, runtime: FakeRuntime | None = None
) -> dict[str, Any]:
    """One ``check_idle_agents`` pass by the real idle handler, idle since long ago.

    ``runtime`` serves the case's terminal rows; without one a plain fake runtime does.
    """
    manager, registry, coordinator, _fake = context.terminal_services(runtime)
    detection = BundledDetectionRegistry()
    detector = IdleDetector(detection, run.provider)
    handler = IdleCheckHandler(
        agent_run_manager=LocalAgentRunManager(context.db),
        db=context.db,
        get_session_manager=lambda: None,
        idle_detector=detector,
        prompt_detector=PromptDetector(detection, run.provider),
        stall_classifier=StallClassifier(detection, run.provider),
        watchdog_readers=WatchdogReaderRegistry(),
        cleanup_handler=_cleanup_handler(context.calls),
        terminal_config=TerminalConfig(
            idle_timeout_seconds=60,
            idle_reprompt_delay_seconds=60,
            max_reprompt_attempts=MAX_REPROMPTS,
        ),
        run_db=_direct,
        terminal_services=TerminalServices(
            manager=manager, registry=registry, coordinator=coordinator
        ),
    )
    state = detector.get_state(run.id)
    state.first_idle_at = time.monotonic() - IDLE_LONG_AGO_SECONDS
    state.reprompt_count = reprompts
    # The failed run handed to cleanup carries a read-time progress age, so the pass is frozen.
    with frozen_clock(utc_now_modules=(LIVENESS_MODULE,)):
        handled = await handler.check_idle_agents()
    return {"handled": handled, "reprompts": detector.get_state(run.id).reprompt_count}


async def run_health_pass(context: CaseContext, case_input: Mapping[str, Any]) -> dict[str, Any]:
    """One health pass; its remote reconciler call is logged with what it cleaned."""
    del case_input
    manager, registry, coordinator, _fake = context.terminal_services()
    monitor = AgentHealthMonitor(
        agent_run_manager=LocalAgentRunManager(context.db),
        db=context.db,
        get_session_manager=lambda: None,
        stall_classifier=StallClassifier(BundledDetectionRegistry()),
        cleanup_handler=_cleanup_handler(context.calls),
        run_db=_direct,
        terminal_services=TerminalServices(
            manager=manager, registry=registry, coordinator=coordinator
        ),
    )
    reconciler = monitor._remote_reconciler

    async def reconcile() -> int:
        cleaned = await type(reconciler).reconcile(reconciler)
        context.calls.record("reconciler", "reconcile", (), {"cleaned": cleaned})
        return cleaned

    # The instance attribute logs the call; the class's reconcile still does the work.
    with mock.patch.object(reconciler, "reconcile", reconcile):
        cleaned = await monitor.check_unhealthy_agents()
    return {"cleaned": cleaned}
