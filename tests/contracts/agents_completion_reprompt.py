"""Watchdog reprompt runner for the agents completion vector family.

A ``watchdog_reprompt`` case reprompts the run ``agents_completion_watch`` seeds
(``input.watched``) under the composer gate, as ``input.op`` names:

- ``idle``: the idle path's reprompt (``WatchdogRecoveryCoordinator._send_idle_reprompt``, the
  boundary every idle re-arming caller shares) of the real lifecycle monitor, ``attempts``
  times (default once). The result is the last attempt's answer.
- ``capacity``: the provider-capacity check of an interactive seat
  (``InteractiveCapacityRecovery.check``) on the watched terminal's pane, with
  ``max_reprompt_attempts`` as its attempt bound. The result is the check's answer.

The case rows add ``attention_states``.
"""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from gobby.agents.watchdog.interactive_capacity import InteractiveCapacityRecovery
from gobby.storage.attention import AttentionStateManager
from gobby.storage.sessions import SessionManager
from tests.contracts.agents_completion_watch import (
    PANES,
    composer_bound,
    monitor,
    seed_watched,
)
from tests.contracts.agents_completion_world import World
from tests.contracts.agents_launch_terminate import TERMINAL_ID


async def _idle(world: World, case_input: Mapping[str, Any]) -> Any:
    watched = seed_watched(world, dict(case_input.get("watched", {})))
    # The idle path's recovery coordinator, as the monitor's idle check holds it.
    recovery = monitor(world, watched.services)._idle_check_handler._recovery
    answer: Any = None
    for _ in range(int(case_input.get("attempts", 1))):
        answer = await recovery._send_idle_reprompt(watched.run, terminal_name=TERMINAL_ID)
    return answer


async def _capacity(world: World, case_input: Mapping[str, Any]) -> Any:
    spec = {"source": "codex", "pane": "capacity", "capacity_transcript": True}
    watched = seed_watched(world, {**spec, **dict(case_input.get("watched", {}))})
    sessions = SessionManager(world.db)
    recovery = InteractiveCapacityRecovery(
        sessions,
        AttentionStateManager(world.db),
        watched.services.coordinator,
        max_attempts=int(case_input.get("max_reprompt_attempts", 2)),
    )
    session = sessions.get(world.session("child"))
    terminal = watched.terminals.get(TERMINAL_ID)
    if session is None or terminal is None:
        raise AssertionError("the capacity seat was not seeded")
    return await recovery.check(session, terminal, PANES["capacity"])


async def run_watchdog_reprompt(world: World, case_input: Mapping[str, Any]) -> Any:
    """Reprompt the watched run the way ``input.op`` names, under the case's composer."""
    composer = str(dict(case_input.get("watched", {})).get("composer", "empty"))
    with composer_bound(world, composer):
        op = str(case_input["op"])
        if op == "idle":
            return await _idle(world, case_input)
        if op == "capacity":
            return await _capacity(world, case_input)
    raise ValueError(f"unknown watchdog reprompt op {op!r}")
