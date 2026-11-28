"""Replay targets for the catalog_cron lifecycle cases in ``catalog_cron/lifecycle.json``.

Each case drives the cron scheduler or executor in process on the isolated test hub, with
doubles at the dispatch boundary. A target answers ``{"outcome": <answer>, "effects": [...]}``
where each effect is ``{"op": <name>, ...}`` with the JSON-safe arguments the double saw, in
call order (see ``tests/contracts/test_catalog_inproc_cron_lifecycle.py`` for the op names).
The dispatch scenarios live in ``lifecycle_dispatch``, the admission and upkeep scenarios in
``lifecycle_upkeep``, and the scenario with its doubles in ``lifecycle_scenario``.
"""

from __future__ import annotations

from collections.abc import Callable
from functools import partial
from typing import Any

from tests.contracts.catalog.catalog_cron import lifecycle_dispatch, lifecycle_upkeep
from tests.contracts.catalog.catalog_cron.lifecycle_scenario import run_scenario

LIFECYCLE_SCENARIOS: dict[str, Callable[..., Any]] = {
    "lifecycle_run_now": lifecycle_upkeep.run_now,
    "lifecycle_scheduled": lifecycle_upkeep.scheduled,
    "lifecycle_shell": lifecycle_dispatch.shell_action,
    "lifecycle_agent": lifecycle_dispatch.agent_action,
    "lifecycle_pipeline": lifecycle_dispatch.pipeline_action,
    "lifecycle_handler": lifecycle_dispatch.handler_action,
    "lifecycle_startup_reconcile": lifecycle_upkeep.startup_reconcile,
    "lifecycle_sweep_orphans": lifecycle_upkeep.sweep_orphans,
    "lifecycle_sweep_stale": lifecycle_upkeep.sweep_stale,
    "lifecycle_protected_leases": lifecycle_upkeep.protected_leases,
    "lifecycle_cleanup_runs": lifecycle_upkeep.cleanup_runs,
    "lifecycle_race_heartbeat_and_run_now": lifecycle_upkeep.race_heartbeat_and_run_now,
    "lifecycle_race_heartbeat_capacity": lifecycle_upkeep.race_heartbeat_capacity,
}


def lifecycle_targets(db: Any) -> dict[str, Callable[..., Any]]:
    """The lifecycle replay targets bound to the test hub ``db``, keyed by target name."""
    return {name: partial(run_scenario, body, db) for name, body in LIFECYCLE_SCENARIOS.items()}
