"""Remote spawn and remote cancel runners for the agents launch vector family.

A ``remote_spawn`` case calls ``spawn_remote_agent`` for the seeded remote machine with the
real ``AgentRunner`` and child session manager on the case's database; the node double
answers ``agent.spawn`` from the case's ``node`` scripts and records every frame. A
``remote_cancel`` case first launches one remote run that the node accepts, then cancels it
through ``remote_cancel.cancel``; its result is the cancel reply, with the launch under
``spawn``. With ``bind_terminal: false`` the run is cancelled before its terminal is bound
to it, and with ``caller: "foreign"`` the cancel goes through ``kill_agent`` under a caller
scope bound to a user who does not own the remote machine.

Inputs: ``request`` (``RemoteSpawnRequest`` fields, with ``@role@`` tokens), ``daemon_config``
(``DaemonConfig`` fields), ``runner_max_depth`` and ``session_max_depth`` (the depth limits
the runner's admission and the child session manager's preparation enforce), ``node``
(answers in order), ``lease``
(``"task"`` for the real task lease on ``@task:main@``, ``"attach_refused"`` for a lease
whose attach reports a missing mutex row), ``fill_remote`` (that many pending terminal rows
on the remote machine), ``occupied_spawn_keys`` (exited rows already holding those spawn
keys) and ``local_model`` (the endpoint model pre-flight answers its configured model
without contacting the endpoint).
"""

from __future__ import annotations

import contextlib
from collections.abc import Iterator, Mapping, Sequence
from typing import Any
from unittest import mock

from gobby.agents import local_model
from gobby.agents.kill import kill_agent
from gobby.agents.runner import AgentRunner
from gobby.agents.session import ChildSessionManager
from gobby.config.ai import GenerationEndpointConfig
from gobby.config.app import DaemonConfig
from gobby.hub import remote_cancel
from gobby.hub.caller_scope import bind_caller, reset_caller
from gobby.hub.machine_routing import RoutedMachine
from gobby.hub.node_client import DeliveryStage
from gobby.hub.remote_spawn import RemoteSpawnRequest, spawn_remote_agent
from gobby.mcp_proxy.tools.spawn_agent._spawn_guards import TaskSpawnLease
from gobby.providers.capabilities.local_context import (
    LocalContextInstance,
    LocalContextObservation,
)
from gobby.providers.capabilities.local_context_config import LocalContextRoute, endpoint_route
from gobby.storage.sessions import SessionManager
from gobby.storage.terminals import TerminalManager
from tests.contracts.agents_launch_cases import REMOTE_CHECKOUT, REMOTE_MACHINE_ID, CaseContext
from tests.contracts.vector_support import CallLog

SYNTHETIC_CONTEXT_LIMIT = 32_768
FOREIGN_USER_ID = "a1a00000-0000-4000-8006-000000000001"
DEFAULT_NODE_ANSWERS: tuple[Mapping[str, Any], ...] = (
    {"command": "agent.spawn", "result": {"accepted": True}},
)


class _AttachRefusedLease:
    """A task lease that acquires, then reports its mutex row missing on attach."""

    def __init__(self, calls: CallLog) -> None:
        self._calls = calls

    def acquire(self) -> None:
        self._calls.record("lease", "acquire", ())

    def attach(self, run_id: str) -> str:
        self._calls.record("lease", "attach", (run_id,))
        return "synthetic mutex row missing"

    def release_unattached(self) -> None:
        self._calls.record("lease", "release_unattached", ())


def _lease(context: CaseContext, spec: object) -> Any:
    if spec == "task":
        return TaskSpawnLease(db=context.db, task_id=context.seeded.tasks["main"])
    if spec == "attach_refused":
        return _AttachRefusedLease(context.calls)
    return None


def _observation(route: LocalContextRoute) -> LocalContextObservation:
    provenance = {"runtime_limit": "synthetic:runtime"}
    return LocalContextObservation(
        machine_id=route.machine_id,
        endpoint_id=route.endpoint_id,
        configuration_fingerprint=route.configuration_fingerprint,
        provider=route.provider,
        model_id=route.model_id,
        canonical_limit=SYNTHETIC_CONTEXT_LIMIT,
        provenance=provenance,
        instances=(
            LocalContextInstance(
                model_id=route.model_id,
                runtime_limit=SYNTHETIC_CONTEXT_LIMIT,
                provenance=provenance,
            ),
        ),
    )


@contextlib.contextmanager
def offline_local_model(calls: CallLog, enabled: bool) -> Iterator[None]:
    """Answer the endpoint model pre-flight and context probe without contacting the endpoint."""
    if not enabled:
        yield
        return

    async def ensure(endpoint: GenerationEndpointConfig, run_manager: object = None) -> str:
        del run_manager
        calls.record("local_model", "ensure_local_model", (endpoint.api_base, endpoint.model))
        return str(endpoint.model)

    async def refresh(
        endpoint: GenerationEndpointConfig,
        *,
        endpoint_name: str,
        model: str,
        machine_id: str | None = None,
    ) -> tuple[LocalContextRoute, LocalContextObservation]:
        calls.record("local_model", "refresh_local_model_context", (endpoint_name, model))
        route = endpoint_route(
            machine_id=machine_id or "",
            endpoint_name=endpoint_name,
            endpoint=endpoint,
            model_id=model,
        )
        return route, _observation(route)

    with (
        mock.patch.object(local_model, "ensure_local_model", ensure),
        mock.patch.object(local_model, "refresh_local_model_context", refresh),
    ):
        yield


def _seed_terminals(context: CaseContext, case_input: Mapping[str, Any]) -> None:
    terminals = TerminalManager(context.db)
    for index in range(int(case_input.get("fill_remote", 0))):
        terminals.create_pending(
            terminal_id=f"a1a00000-0000-4000-8001-{index:012d}",
            project_id=context.seeded.project_id,
            backend="native",
            ownership="gobby",
            spawn_key=f"synthetic-occupant-{index}",
            machine_id=REMOTE_MACHINE_ID,
        )
    for index, key in enumerate(case_input.get("occupied_spawn_keys", [])):
        terminal_id = f"a1a00000-0000-4000-8002-{index:012d}"
        terminals.create_pending(
            terminal_id=terminal_id,
            project_id=context.seeded.project_id,
            backend="native",
            ownership="gobby",
            spawn_key=str(key),
            machine_id=REMOTE_MACHINE_ID,
        )
        terminals.fail_pending(terminal_id)


def script_node(context: CaseContext, answers: Sequence[Mapping[str, Any]] | None) -> None:
    """Queue the case's node answers, and report the remote machine connected."""
    queued: Sequence[Mapping[str, Any]] = DEFAULT_NODE_ANSWERS if answers is None else answers
    for answer in queued:
        result: Mapping[str, Any] | None = answer.get("result")
        code: str | None = answer.get("code")
        stage: DeliveryStage = answer.get("stage")
        context.node.script(str(answer["command"]), result, code=code, stage=stage)
    context.node.connect(REMOTE_MACHINE_ID)


async def _spawn(context: CaseContext, case_input: Mapping[str, Any]) -> dict[str, Any]:
    seeded = context.seeded
    script_node(context, case_input.get("node"))
    _seed_terminals(context, case_input)
    sessions = SessionManager(context.db)
    runner = AgentRunner(
        context.db, sessions, max_agent_depth=int(case_input.get("runner_max_depth", 5))
    )
    fields: dict[str, Any] = {
        "parent_session_id": seeded.parent_session_id,
        "project_id": seeded.project_id,
        "prompt": "Run the synthetic launch",
        "provider": "claude",
        "agent_name": "synthetic-agent",
        **seeded.resolve_all(dict(case_input.get("request", {}))),
    }
    with offline_local_model(context.calls, bool(case_input.get("local_model"))):
        return await spawn_remote_agent(
            context.db,
            routed=RoutedMachine(REMOTE_MACHINE_ID, local=False, checkout_root=REMOTE_CHECKOUT),
            request=RemoteSpawnRequest(**fields),
            lease=_lease(context, case_input.get("lease")),
            daemon_config=DaemonConfig(**dict(case_input.get("daemon_config", {}))),
            runner=runner,
            session_manager=ChildSessionManager(
                sessions, max_agent_depth=int(case_input.get("session_max_depth", 5))
            ),
        )


async def run_remote_spawn(context: CaseContext, case_input: Mapping[str, Any]) -> dict[str, Any]:
    """Launch one run on the remote machine through its node."""
    return await _spawn(context, case_input)


async def run_remote_cancel(context: CaseContext, case_input: Mapping[str, Any]) -> dict[str, Any]:
    """Launch one remote run the node accepts, then cancel it through the node."""
    spawned = await _spawn(context, case_input)
    runner = AgentRunner(context.db, SessionManager(context.db))
    if case_input.get("bind_terminal", True):
        # The node's launch report binds the terminal row to the run, as reconciliation does.
        runner.run_storage.update_runtime(
            str(spawned["run_id"]), pid=None, terminal_id=str(spawned["terminal_id"])
        )
    run = runner.get_run(str(spawned["run_id"]))
    if run is None:
        raise AssertionError("the remote launch recorded no run to cancel")
    signal_name = str(case_input.get("signal", "TERM"))
    close_terminal = bool(case_input.get("close_terminal", True))
    if case_input.get("caller") == "foreign":
        token = bind_caller(context.seeded.alias(FOREIGN_USER_ID, "foreign-user"), context.db)
        try:
            cancelled = await kill_agent(
                run, context.db, signal_name=signal_name, close_terminal=close_terminal
            )
        finally:
            reset_caller(token)
    else:
        cancelled = await remote_cancel.cancel(
            run, context.db, signal_name=signal_name, close_terminal=close_terminal
        )
    return {**cancelled, "spawn": spawned}
