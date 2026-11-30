"""Relaunch runner for the agents completion vector family.

A ``relaunch`` case resumes the daemon-stop parked runs ``agents_completion_parking`` seeds
(``input.parked``), with the durable subscribers ``agents_completion_world`` writes for the
original run, as ``input.op`` names:

- ``resume`` (the default): ``resume_agent_run`` of the original on the fake launcher, with no
  pane reserver. The result is the resume answer's ``success``, ``run_id``,
  ``child_session_id`` and ``error``.
- ``first_hook``: the managed hook ingress for the first hook the provisional successor's
  session sends, on a worker thread with the case's loop as the registry loop. The result is
  the ingress answer.
- ``retry``: the lifecycle monitor's retry of parked runs no task owns. The result is the
  count it relaunched.

The managed SRT gate's install check, the sandbox preparation and the provider trust write
are doubles that log each call; ``input.sandbox: "fails"`` makes the sandbox preparation
raise. Every successor id is written as an ordinal.
"""

from __future__ import annotations

import asyncio
import contextlib
import types
from collections.abc import Iterator, Mapping
from datetime import UTC, datetime
from typing import Any, cast
from unittest import mock

from gobby import runner_lifecycle_agents
from gobby.agents import resume_executor, sandbox_gate
from gobby.agents.resume_executor import resume_agent_run
from gobby.agents.session import ChildSessionManager
from gobby.agents.srt_runtime import SandboxLaunch, SrtRuntimeError
from gobby.config.app import DaemonConfig
from gobby.hooks.agent_run_ingress import validate_managed_agent_hook
from gobby.hooks.events import HookEvent, HookEventType, SessionSource
from gobby.storage.agents import LocalAgentRunManager
from gobby.storage.sessions import SessionManager
from tests.contracts.agents_completion_parking import (
    OTHER_RUN_ID,
    seed_parked,
    stored_run,
)
from tests.contracts.agents_completion_world import World
from tests.contracts.agents_launch_terminate import RUN_ID
from tests.contracts.vector_support import CallLog

SANDBOX_FAILURE = "synthetic sandbox preparation failure"
HOOK_TIME = datetime(2026, 11, 23, 12, 0, tzinfo=UTC)


def _launch() -> SandboxLaunch:
    """An enforced SRT launch with synthetic paths, as a verified preparation answers it."""
    return SandboxLaunch(
        backend="srt",
        enforced=True,
        provider_executable="/synthetic/provider",
        policy_path="/synthetic/policy/settings.json",
        violation_path="/synthetic/policy/violations.jsonl",
        node_path="/synthetic/node",
        runner_path="/synthetic/runner.mjs",
    )


@contextlib.contextmanager
def _sandbox_doubles(calls: CallLog, case_input: Mapping[str, Any]) -> Iterator[None]:
    fails = case_input.get("sandbox") == "fails"

    def verify(*_args: object, **_kwargs: object) -> None:
        calls.record("srt", "verify_srt_installation_for_launch")

    async def prepare(**kwargs: Any) -> SandboxLaunch:
        calls.record("srt", "prepare_sandbox_launch", (kwargs["provider"],))
        if fails:
            raise SrtRuntimeError(SANDBOX_FAILURE)
        return _launch()

    with (
        mock.patch.object(sandbox_gate, "verify_srt_installation_for_launch", verify),
        mock.patch.object(resume_executor, "prepare_sandbox_launch", prepare),
        mock.patch.object(
            resume_executor, "pre_approve_directory", calls.recorder("trust", "pre_approve")
        ),
    ):
        yield


def _resume_runner(world: World) -> types.SimpleNamespace:
    """The agent runner surface a resume reads: session and run storage, terminal services."""
    manager, registry, coordinator, _runtime = world.context.terminal_services()
    return types.SimpleNamespace(
        child_session_manager=ChildSessionManager(SessionManager(world.db), max_agent_depth=5),
        run_storage=LocalAgentRunManager(world.db),
        terminal_manager=manager,
        terminal_runtime_registry=registry,
        write_coordinator=coordinator,
        config_runtime=None,
    )


async def _resume(world: World) -> dict[str, Any]:
    original = stored_run(world, RUN_ID)
    answer = await resume_agent_run(
        original,
        resume_metadata=dict(original.resume_metadata_json or {}),
        runner=cast(Any, _resume_runner(world)),
        session_manager=SessionManager(world.db),
        daemon_config=DaemonConfig(),
        completion_registry=world.registry,
        agent_pane_reserver=None,
    )
    return {
        "success": answer.success,
        "run_id": answer.run_id,
        "child_session_id": answer.child_session_id,
        "error": answer.error,
    }


async def _first_hook(world: World, child: str) -> Any:
    session_id = world.session(child)
    event = HookEvent(
        event_type=HookEventType.BEFORE_TOOL,
        session_id="synthetic-native-session",
        source=SessionSource.CLAUDE,
        timestamp=HOOK_TIME,
        data={"terminal_context": {"gobby_agent_run_id": OTHER_RUN_ID}},
        metadata={"_platform_session_id": session_id},
    )
    loop = asyncio.get_running_loop()
    return await asyncio.to_thread(
        validate_managed_agent_hook,
        event,
        session_manager=SessionManager(world.db),
        agent_run_manager=LocalAgentRunManager(world.db),
        database=world.db,
        completion_registry=world.registry,
        registry_loop=loop,
    )


async def _retry(world: World) -> int:
    config = DaemonConfig()
    runner = types.SimpleNamespace(
        config_runtime=types.SimpleNamespace(
            capture=lambda: types.SimpleNamespace(snapshot=types.SimpleNamespace(active=config))
        ),
        agent_runner=_resume_runner(world),
        session_manager=SessionManager(world.db),
        completion_registry=world.registry,
        websocket_server=None,
        database=world.db,
    )
    return await runner_lifecycle_agents._retry_parked_non_task_resumes(cast(Any, runner))


async def run_relaunch(world: World, case_input: Mapping[str, Any]) -> Any:
    """Resume the seeded parked run the way ``input.op`` names."""
    seed_parked(world, list(case_input.get("parked", [])))
    op = str(case_input.get("op", "resume"))
    with _sandbox_doubles(world.calls, case_input):
        if op == "resume":
            return await _resume(world)
        if op == "first_hook":
            return await _first_hook(world, str(case_input.get("hook_session", "child")))
        if op == "retry":
            return await _retry(world)
    raise ValueError(f"unknown relaunch op {op!r}")
