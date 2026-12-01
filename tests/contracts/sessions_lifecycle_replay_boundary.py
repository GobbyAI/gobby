"""Expire and fresh-session replays for the sessions lifecycle corpus.

- ``expire``/*: the session lifecycle routes registered on a fresh router over a server
  double (the case's session manager, the real terminal manager and the pane runtime), then
  ``POST /sessions/{id}/expire`` for the ``caller`` session; ``expect.route`` is the body.
  ``tracked`` cases bind a live pane, whose ``terminate_error`` fails the kill;
  ``untracked`` cases have no pane, only a recorded process identity.
- ``fresh_session``/``successor``: the ``successor`` session, a fresh native session on the
  predecessor's terminal process, retires its predecessor (``expect.retired``).
- ``fresh_session``/``spawned_clear``: a spawned seat's clear tears its agent run down through
  the daemon's cancellation service (an app context with a real agent runner whose terminal
  services see the run's pane already exited); ``expect.stopped`` is whether it was scheduled.
- ``fresh_session``/``operator_clear`` and ``retire_legacy``: the caller's identity reset and
  its legacy clear handoff retired; each answer carries the caller's variables after.

Every case runs with ``os.kill`` and ``os.killpg`` recorded and never delivered:
``expect.signals`` is each signal sent and ``expect.probes`` each liveness probe's pid.
"""

from __future__ import annotations

import asyncio
import json
from collections.abc import Awaitable, Callable, Mapping
from dataclasses import dataclass
from typing import Any, cast

from fastapi import APIRouter
from fastapi.routing import APIRoute

import gobby.hooks.event_handlers.clear_identity as clear_identity_module
import gobby.servers.routes.sessions.lifecycle as lifecycle_routes
import gobby.sessions.handoff_retirement as retirement_module
import gobby.sessions.terminal_kill as terminal_kill_module
import gobby.terminals.termination as termination_module
from gobby.agents.runner import AgentRunner
from gobby.app_context import ServiceContainer, clear_app_context, set_app_context
from gobby.storage.tasks import LocalTaskManager
from tests.contracts.sessions_lifecycle_handoff_support import (
    HandoffWorld,
    handoff_state,
    handoff_world,
    pane_calls,
    run_replay,
    signal_spy,
)
from tests.contracts.sessions_lifecycle_support import CaseContext, Replay

# Production modules that bind a seam by name, imported before any reach check breaks one.
SEAM_BINDING_MODULES = (termination_module, terminal_kill_module, retirement_module)
EXPIRE_PATH = "/{session_id}/expire"


@dataclass
class _Services:
    terminal_manager: Any
    terminal_runtime_registry: Any


class _Server:
    """What the lifecycle routes read from the HTTP server."""

    def __init__(self, hw: HandoffWorld) -> None:
        self.session_manager = hw.seeded.manager
        self.services = _Services(hw.terminal_manager, hw.runtime_registry)

    async def run_db(self, function: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
        return await asyncio.to_thread(function, *args, **kwargs)


async def _broadcast(*_args: Any, **_kwargs: Any) -> None:
    return None


def _expire_endpoint(hw: HandoffWorld) -> Callable[[str], Awaitable[dict[str, Any]]]:
    router = APIRouter()
    lifecycle_routes.register_lifecycle_routes(
        router, cast(Any, _Server(hw)), lambda: hw.seeded.manager, _broadcast
    )
    for route in router.routes:
        if isinstance(route, APIRoute) and route.path == EXPIRE_PATH:
            return cast(Callable[[str], Awaitable[dict[str, Any]]], route.endpoint)
    raise LookupError("the lifecycle routes register no expire endpoint")


def _terminal_states(hw: HandoffWorld) -> dict[str, str]:
    rows = hw.db.fetchall("SELECT id, state FROM terminals")
    names = {value: name for name, value in hw.world.terminals.items()}
    return dict(sorted((names[str(row["id"])], str(row["state"])) for row in rows))


def _variables(hw: HandoffWorld, name: str) -> dict[str, Any]:
    row = hw.db.fetchone(
        "SELECT variables FROM session_variables WHERE session_id = %s", (hw.session_id(name),)
    )
    raw = None if row is None else row["variables"]
    return json.loads(raw) if isinstance(raw, str) else dict(raw or {})


def _task_claims(hw: HandoffWorld) -> dict[str, Any]:
    rows = hw.db.fetchall("SELECT id, claimed_by_session_id, closed_at FROM tasks")
    names = {value: name for name, value in hw.tasks.items()}
    return {
        names[str(row["id"])]: {
            "claimed_by": row["claimed_by_session_id"],
            "closed": row["closed_at"] is not None,
        }
        for row in sorted(rows, key=lambda row: names[str(row["id"])])
    }


def _run_statuses(hw: HandoffWorld) -> dict[str, str]:
    rows = hw.db.fetchall("SELECT id, status FROM agent_runs")
    names = {value: name for name, value in hw.runs.items()}
    return dict(sorted((names[str(row["id"])], str(row["status"])) for row in rows))


@dataclass
class _TerminalServices:
    """The runner's terminal services as the kill path reads them."""

    manager: Any

    def runtime_for(self, _terminal: Any) -> Any:
        raise LookupError("a spawned clear in these cases has no live pane to terminate")


def _cancellation_context(hw: HandoffWorld, loop: asyncio.AbstractEventLoop) -> ServiceContainer:
    runner = AgentRunner(hw.db, hw.seeded.manager)
    runner.terminal_services = _TerminalServices(hw.terminal_manager)
    services = {
        "agent_runner": runner,
        "main_loop": loop,
        "database": hw.db,
        "agent_lifecycle_monitor": None,
        "completion_registry": None,
        "task_manager": LocalTaskManager(hw.db),
        "session_manager": hw.seeded.manager,
    }
    return cast(ServiceContainer, type("SyntheticServices", (), services)())


def replay_expire(case: Mapping[str, Any], context: CaseContext) -> dict[str, Any]:
    caller = str(case["caller"])
    with handoff_world(case, context) as hw, signal_spy() as signals:
        answer: dict[str, Any] = {}

        async def main() -> None:
            endpoint = _expire_endpoint(hw)
            answer["route"] = await endpoint(hw.session_id(caller))

        run_replay(main)
        answer["terminal_calls"] = pane_calls(hw)
        answer["terminals"] = _terminal_states(hw)
        answer["state"] = handoff_state(hw)
        answer["signals"] = signals.signals
        answer["probes"] = signals.probes
        return hw.normalize(answer)


def replay_fresh_session(case: Mapping[str, Any], context: CaseContext) -> dict[str, Any]:
    operation = str(case["operation"])
    caller = str(case["caller"])
    with handoff_world(case, context) as hw, signal_spy() as signals:
        answer: dict[str, Any] = {}

        async def main() -> None:
            session_id = hw.session_id(caller)
            if operation == "successor":
                retired = hw.seeded.manager.bind_native_clear_successor(session_id)
                answer["retired"] = None if retired is None else retired.id
            elif operation == "spawned_clear":
                set_app_context(_cancellation_context(hw, asyncio.get_running_loop()))
                try:
                    session = hw.seeded.manager.get(session_id)
                    answer["stopped"] = clear_identity_module.stop_spawned_clear(session)
                    await asyncio.sleep(0)
                finally:
                    clear_app_context()
            elif operation == "operator_clear":
                clear_identity_module.reset_operator_identity(hw.db, session_id)
            elif operation == "retire_legacy":
                answer["retired"] = retirement_module.retire_legacy_clear_handoff(hw.db, session_id)

        run_replay(main)
        if operation in ("operator_clear", "retire_legacy"):
            answer["variables"] = _variables(hw, caller)
        answer["terminal_calls"] = pane_calls(hw)
        answer["runs"] = _run_statuses(hw)
        answer["tasks"] = _task_claims(hw)
        answer["state"] = handoff_state(hw)
        answer["signals"] = signals.signals
        answer["probes"] = signals.probes
        return hw.normalize(answer)


BOUNDARY_REPLAYS: dict[tuple[str, str], Replay] = {
    **{("expire", operation): replay_expire for operation in ("route", "tracked", "untracked")},
    **{
        ("fresh_session", operation): replay_fresh_session
        for operation in ("successor", "spawned_clear", "operator_clear", "retire_legacy")
    },
}
