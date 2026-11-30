"""Watchdog transition runner for the agents completion vector family.

A ``watchdog_transition`` case runs one pass of a real lifecycle monitor watchdog over the
case database, as ``input.op`` names; the result is the pass's answer:

- ``init_timeout``: ``check_initialization_timeout`` over the run ``input.watched`` seeds
  (``agents_completion_watch``), started an hour before the monitor's clock, whose child
  session never initialized. With ``pid``, the run records that process id and the process
  identity probe double, logged as ``inspect_identity``, reads it as ``exited``; no process is
  ever inspected or signalled.
- ``orphan_reap``: ``reap_daemon_stop_orphans`` over the runs ``input.parked`` seeds
  (``agents_completion_parking``).
- ``reconcile``: ``reconcile_pending_terminations`` over the watched run, with
  ``input.pending`` as its durable terminal intent (``action`` and ``reason``).
- ``cleanup``: the monitor's cleanup chain (``AgentCleanupHandler.cleanup_agent``) for the
  watched run with ``input.terminal_payload``.
"""

from __future__ import annotations

import contextlib
from collections.abc import Iterator, Mapping
from datetime import UTC, datetime, timedelta
from typing import Any
from unittest import mock

from gobby.agents import agent_health
from tests.contracts.agents_completion_parking import seed_parked
from tests.contracts.agents_completion_watch import (
    monitor,
    seed_watched,
    terminal_services,
)
from tests.contracts.agents_completion_world import World
from tests.contracts.agents_launch_terminate import RUN_ID, KillRecordingRuntime
from tests.contracts.vector_clock import FIXED_INSTANT

STARTED_AT = FIXED_INSTANT - timedelta(hours=1)


class _HealthClock(datetime):
    """The health monitor's ``datetime``, whose ``now`` is the case's fixed instant."""

    @classmethod
    def now(cls, tz: Any = None) -> Any:
        return FIXED_INSTANT if tz is None else FIXED_INSTANT.astimezone(tz)


@contextlib.contextmanager
def _health_doubles(world: World) -> Iterator[None]:
    """Fix the health monitor's clock and answer its process identity probe as exited."""

    async def inspect_identity(pid: int, **_kwargs: object) -> str:
        world.calls.record("process", "inspect_identity", (pid,))
        return "exited"

    with (
        mock.patch.object(agent_health, "datetime", _HealthClock),
        mock.patch.object(agent_health, "inspect_agent_process_identity", inspect_identity),
    ):
        yield


def _uninitialized(world: World, case_input: Mapping[str, Any]) -> None:
    """Start the watched run an hour ago and leave its child session uninitialized."""
    world.db.execute(
        "UPDATE agent_runs SET started_at = %s, pid = %s WHERE id = %s",
        (STARTED_AT.astimezone(UTC).isoformat(), case_input.get("pid"), RUN_ID),
    )
    world.db.execute(
        "UPDATE sessions SET external_id = id, last_activity = created_at WHERE id = %s",
        (world.session("child"),),
    )


async def _init_timeout(world: World, case_input: Mapping[str, Any]) -> Any:
    watched = seed_watched(world, dict(case_input.get("watched", {})))
    _uninitialized(world, case_input)
    with _health_doubles(world):
        return await monitor(world, watched.services).check_initialization_timeout()


async def _orphan_reap(world: World, case_input: Mapping[str, Any]) -> Any:
    seed_parked(world, list(case_input.get("parked", [])))
    services = terminal_services(world, KillRecordingRuntime(calls=world.calls))
    return await monitor(world, services).reap_daemon_stop_orphans()


async def _reconcile(world: World, case_input: Mapping[str, Any]) -> Any:
    watched = seed_watched(world, dict(case_input.get("watched", {})))
    pending = dict(case_input["pending"])
    world.db.execute(
        """
        UPDATE agent_runs SET pending_terminal_action = %s, pending_terminal_reason = %s
        WHERE id = %s
        """,
        (pending["action"], pending.get("reason"), RUN_ID),
    )
    return await monitor(world, watched.services).reconcile_pending_terminations()


async def _cleanup(world: World, case_input: Mapping[str, Any]) -> Any:
    watched = seed_watched(world, dict(case_input.get("watched", {})))
    lifecycle = monitor(world, watched.services)
    return await lifecycle._cleanup_handler.cleanup_agent(
        watched.run, terminal_payload=str(case_input["terminal_payload"])
    )


async def run_watchdog_transition(world: World, case_input: Mapping[str, Any]) -> Any:
    """Run the one watchdog pass ``input.op`` names."""
    op = str(case_input["op"])
    if op == "init_timeout":
        return await _init_timeout(world, case_input)
    if op == "orphan_reap":
        return await _orphan_reap(world, case_input)
    if op == "reconcile":
        return await _reconcile(world, case_input)
    if op == "cleanup":
        return await _cleanup(world, case_input)
    raise ValueError(f"unknown watchdog transition op {op!r}")
