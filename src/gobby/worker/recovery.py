"""Recovery ops a worker serves to the native recovery order.

Each op reads its runner from the worker owner context and calls the Python step it
stands for. Every domain module is imported at call time inside the op that uses it, so
importing this module loads no other gobby module.
"""

from __future__ import annotations

import logging
from typing import TYPE_CHECKING, Any

if TYPE_CHECKING:
    from gobby.hooks.inbox import HookInboxBarrierResult
    from gobby.runner_hook_replay import HookReplayBarrierOutcome

logger = logging.getLogger(__name__)


async def hook_inbox_drain(*, restart_horizon_ms: int) -> HookInboxBarrierResult:
    """Drain the restart hook inbox and return the raw barrier result."""
    from gobby import runner_hook_replay
    from gobby.worker.gate import current_owner

    return await runner_hook_replay.drain_restart_hook_inbox(
        current_owner(), restart_horizon_ms=restart_horizon_ms
    )


async def hook_barrier_classification(
    *,
    replayed: int,
    timed_out: bool,
    unresolved_run_ids: tuple[str, ...],
    unresolved_session_ids: tuple[str, ...],
    residue_hook_count: int,
    live_hook_count: int,
    receipt_count: int,
) -> dict[str, Any]:
    """Classify one drain result and report the queued runs it left unfenced."""
    from gobby import runner_hook_replay
    from gobby.hooks.inbox import HookInboxBarrierResult
    from gobby.worker.gate import current_owner

    runner = current_owner()
    result = HookInboxBarrierResult(
        replayed=replayed,
        timed_out=timed_out,
        unresolved_run_ids=unresolved_run_ids,
        unresolved_session_ids=unresolved_session_ids,
        residue_hook_count=residue_hook_count,
        live_hook_count=live_hook_count,
        receipt_count=receipt_count,
    )
    outcome = await runner_hook_replay.classify_hook_replay_barrier(runner, result)
    run_ids, session_ids = await _queued_runs(runner, result, outcome)
    return {
        "settled": outcome.settled,
        "session_recovery_safe": outcome.session_recovery_safe,
        "excluded_session_ids": sorted(outcome.excluded_session_ids),
        "queued_run_ids": run_ids,
        "queued_session_ids": session_ids,
    }


async def _queued_runs(
    runner: Any, result: HookInboxBarrierResult, outcome: HookReplayBarrierOutcome
) -> tuple[list[str], list[str]]:
    """The loaded runs a classification left neither terminal, missing nor fenced.

    Read-only. A settled outcome has no such run, and an unsafe one makes the barrier
    incomplete, so both return empty lists without a read. Otherwise the candidates the
    classification read are read again; a read that raises propagates and fails the op.
    """
    if outcome.settled or not outcome.session_recovery_safe:
        return [], []
    from gobby.agents.recovery_state import is_reconciliation_pending
    from gobby.runner_lifecycle_agents import _run_db
    from gobby.storage.agents import TERMINAL_AGENT_RUN_STATUSES

    candidates = set(result.unresolved_run_ids)
    session_manager = getattr(runner, "session_manager", None)
    if session_manager is not None:
        for session_id in result.unresolved_session_ids:
            session = await _run_db(runner, session_manager.get, session_id)
            run_id = getattr(session, "agent_run_id", None)
            if isinstance(run_id, str) and run_id:
                candidates.add(run_id)

    run_storage = runner.agent_runner.run_storage
    queued_run_ids: set[str] = set()
    queued_session_ids: set[str] = set()
    for run_id in candidates:
        run = await _run_db(runner, run_storage.get, run_id)
        if run is None or run.status in TERMINAL_AGENT_RUN_STATUSES:
            continue
        if is_reconciliation_pending(run):
            continue
        queued_run_ids.add(run_id)
        child_session_id = getattr(run, "child_session_id", None)
        if isinstance(child_session_id, str) and child_session_id:
            queued_session_ids.add(child_session_id)
    return sorted(queued_run_ids), sorted(queued_session_ids)


async def restart_recovery_ready(*, failed_steps: tuple[str, ...]) -> bool:
    """Mark restart recovery ready; True only when this call set the flag."""
    from gobby.worker.gate import current_owner

    return _set_restart_recovery_ready(current_owner(), failed_steps)


def _set_restart_recovery_ready(runner: Any, failed_steps: tuple[str, ...]) -> bool:
    """Open lifecycle admission after a recovery order with no failed step."""
    services = getattr(getattr(runner, "http_server", None), "services", None)
    if failed_steps:
        logger.error(
            "Restart recovery failed; lifecycle admission remains closed (failed steps: %s)",
            ", ".join(failed_steps),
        )
        return False
    marked = False
    if services is not None and not services.shutdown_in_progress:
        services.restart_recovery_ready = True
        marked = True
    logger.info("Restart recovery complete")
    return marked
