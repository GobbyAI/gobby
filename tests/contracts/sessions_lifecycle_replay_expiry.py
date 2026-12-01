"""Expiry replays for the sessions lifecycle corpus.

- Store steps (``idle``, ``orphaned_handoff``, ``prune_workflows``, ``cleanup_state``,
  ``stale``, ``empty_expire``, ``empty_prune``): one session manager step over the case's
  seeded rows with the case's ``arguments``. ``expect`` holds the step's return, the status
  transitions it announced and the rows it left.
- ``cycle``: ``SessionLifecycleManager._expire_stale_sessions`` over seeded rows, the foreign
  steps (hook effects, startup marks, Codex thread hosts) included, with the case ``config``.
- ``cycle_order``: the same cycle over a session manager double and doubled foreign steps,
  recording every call in order with its keyword arguments; ``step_results`` scripts each
  step's return.
- ``loop``: ``_expire_loop`` for ``iterations`` passes with the shared-row sweep and the
  prompt-file cleanup doubled; the loop ends when the last cleanup clears ``_running``.
  ``machine_local_only`` starts it the way a node runner does.
- ``sweep``: ``_sweep_shared_rows`` with its three steps doubled and the ones named in
  ``failing_steps`` raising, recording that the sweep goes on past each failure.
"""

from __future__ import annotations

from collections.abc import Mapping
from typing import TYPE_CHECKING, Any, cast
from unittest import mock

import gobby.sessions.lifecycle as lifecycle_module
from tests.contracts.sessions_lifecycle_seed import world_state
from tests.contracts.sessions_lifecycle_support import (
    CaseContext,
    Marker,
    Replay,
    daemon_config,
    describe,
    lifecycle_manager,
    run,
    seeded_world,
)
from tests.contracts.vector_support import CallLog, InjectedFailure

if TYPE_CHECKING:
    from gobby.storage.sessions import SessionManager

# Each store-step operation's session manager method.
STORE_STEPS = {
    "idle": "idle_inactive_active_sessions",
    "orphaned_handoff": "expire_orphaned_handoff_sessions",
    "prune_workflows": "prune_stale_compact_workflow_instances",
    "cleanup_state": "cleanup_expired_session_state",
    "stale": "expire_stale_sessions",
    "empty_expire": "expire_empty_sessions",
    "empty_prune": "prune_empty_sessions",
}
# The cycle's session manager steps, in the order a double may be asked for them.
MANAGER_STEPS = (
    "idle_inactive_active_sessions",
    "expire_orphaned_handoff_sessions",
    "prune_stale_compact_workflow_instances",
    "cleanup_expired_session_state",
    "expire_stale_sessions",
    "expire_empty_sessions",
    "prune_empty_sessions",
)
# The cycle's module-level foreign steps, as bound in the lifecycle module.
FOREIGN_STEPS = (
    "retire_expired_session_hook_effects",
    "prune_startup_marks",
    "prune_thread_hosts",
)
DB_MARKER = Marker("<session_manager.db>")
ACTIVE_MARKER = "<active config>"


def replay_store_step(case: Mapping[str, Any], context: CaseContext) -> dict[str, Any]:
    method = STORE_STEPS[str(case["operation"])]
    with seeded_world(case, context) as seeded:
        returned = getattr(seeded.manager, method)(**case.get("arguments", {}))
        answer = {
            "returned": describe(returned),
            "transitions": seeded.sorted_transitions(),
            "state": world_state(seeded.world),
        }
        return dict(seeded.world.normalizer.normalize(answer))


def replay_cycle(case: Mapping[str, Any], context: CaseContext) -> dict[str, Any]:
    config = daemon_config(case)
    with seeded_world(case, context) as seeded:
        manager = lifecycle_manager(seeded.world.db, config)
        manager.session_manager = seeded.manager
        returned = run(manager._expire_stale_sessions(config.session_lifecycle))
        answer = {
            "returned": returned,
            "transitions": seeded.sorted_transitions(),
            "state": world_state(seeded.world),
        }
        return dict(seeded.world.normalizer.normalize(answer))


class _StepManagerDouble:
    """A session manager whose cycle steps log their call and return a scripted result."""

    def __init__(self, log: CallLog, results: Mapping[str, Any]) -> None:
        self.db = DB_MARKER
        for method in MANAGER_STEPS:
            setattr(self, method, self._step(log, method, results.get(method, 0)))

    @staticmethod
    def _step(log: CallLog, method: str, result: Any) -> Any:
        def call(*args: Any, **kwargs: Any) -> Any:
            log.record("session_manager", method, describe(args), describe(kwargs))
            return result

        return call


def _foreign_step(log: CallLog, method: str, result: Any) -> Any:
    def call(*args: Any, **kwargs: Any) -> Any:
        log.record("lifecycle", method, describe(args), describe(kwargs))
        return result

    return call


def replay_cycle_order(case: Mapping[str, Any], context: CaseContext) -> dict[str, Any]:
    config = daemon_config(case)
    results = case.get("step_results", {})
    log = CallLog()
    manager = lifecycle_manager(Marker("<unused database>"), config)
    manager.session_manager = cast("SessionManager", _StepManagerDouble(log, results))
    with mock.patch.multiple(
        lifecycle_module,
        **{name: _foreign_step(log, name, results.get(name, 0)) for name in FOREIGN_STEPS},
    ):
        returned = run(manager._expire_stale_sessions(config.session_lifecycle))
    return {"returned": returned, "calls": log.entries()}


def replay_loop(case: Mapping[str, Any], context: CaseContext) -> dict[str, Any]:
    config = daemon_config(case)
    iterations = int(case.get("iterations", 1))
    log = CallLog()
    manager = lifecycle_manager(Marker("<unused database>"), config)
    markers = {id(config): ACTIVE_MARKER}

    async def sweep(active: Any) -> None:
        log.record("lifecycle", "_sweep_shared_rows", describe([active], markers))

    def cleanup() -> int:
        log.record("lifecycle", "_cleanup_prompt_files")
        if sum(entry["method"] == "_cleanup_prompt_files" for entry in log.entries()) >= (
            iterations
        ):
            manager._running = False
        return 0

    manager._running = True
    manager._machine_local_only = bool(case.get("machine_local_only", False))
    with mock.patch.multiple(manager, _sweep_shared_rows=sweep, _cleanup_prompt_files=cleanup):
        run(manager._expire_loop())
    return {"calls": log.entries(), "sleeps": list(context.clock.sleeps)}


def replay_sweep(case: Mapping[str, Any], context: CaseContext) -> dict[str, Any]:
    config = daemon_config(case)
    failing = set(case.get("failing_steps", []))
    log = CallLog()
    manager = lifecycle_manager(Marker("<unused database>"), config)
    markers = {
        id(config.session_lifecycle): "<session_lifecycle config>",
        id(config.memory.dream): "<memory.dream config>",
    }

    def step(name: str) -> Any:
        async def call(*args: Any) -> None:
            arguments = describe(list(args), markers)
            if name in failing:
                log.record("lifecycle", name, arguments, outcome="failed")
                raise InjectedFailure(f"synthetic {name} failure")
            log.record("lifecycle", name, arguments)

        return call

    for name in (
        "_expire_stale_sessions",
        "_purge_soft_deleted_definitions",
        "_purge_dream_hidden_memories",
    ):
        setattr(manager, name, step(name))
    run(manager._sweep_shared_rows(config))
    return {"calls": log.entries(), "completed": True}


EXPIRY_REPLAYS: dict[tuple[str, str], Replay] = {
    **{("expiry", operation): replay_store_step for operation in STORE_STEPS},
    ("expiry", "cycle"): replay_cycle,
    ("expiry", "cycle_order"): replay_cycle_order,
    ("expiry", "loop"): replay_loop,
    ("expiry", "sweep"): replay_sweep,
}
