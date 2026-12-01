"""Parked verdict runner for the agents completion vector family.

A ``parked_verdict`` case asks whether the watched run (``input.watched``, as
``agents_completion_watch`` seeds it) is parked on a subscribed completion: its child session
waits on the case's completion id, held in memory (``seed.registered``) or durably
(``seed.durable``). ``input.op`` names the watchdog that asks:

- ``idle``: one idle check pass of the real lifecycle monitor
  (``AgentLifecycleMonitor.check_idle_agents``), with the run's idle window already elapsed by
  the monitor's own clock, so an unparked run is reprompted on this pass.
- ``stuck``: one autonomous stuck check pass (``check_autonomous_stuck_agents``) with the
  stuck detector double answering ``input.stuck``.

The result is the number of runs the pass handled. The case rows add ``attention_states``.
"""

from __future__ import annotations

import time
from collections.abc import Mapping
from typing import Any

from tests.contracts.agents_completion_watch import composer_bound, monitor, seed_watched
from tests.contracts.agents_completion_world import World
from tests.contracts.agents_launch_terminate import RUN_ID


async def run_parked_verdict(world: World, case_input: Mapping[str, Any]) -> Any:
    """Run one idle or stuck check pass over the watched run."""
    watched = seed_watched(world, dict(case_input.get("watched", {})))
    lifecycle = monitor(world, watched.services)
    op = str(case_input["op"])
    with composer_bound(world, "empty"):
        if op == "idle":
            handler = lifecycle._idle_check_handler
            # The run has looked idle for longer than its reprompt delay.
            delay = handler._idle_reprompt_delay_seconds_for_run(watched.run)
            state = handler._idle_detector.get_state(RUN_ID)
            state.first_idle_at = time.monotonic() - delay - 1
            return await lifecycle.check_idle_agents()
        if op == "stuck":
            return await lifecycle.check_autonomous_stuck_agents()
    raise ValueError(f"unknown parked verdict op {op!r}")
