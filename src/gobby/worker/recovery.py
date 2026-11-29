"""Recovery ops a worker serves to the native recovery order.

Each op reads its runner from the worker owner context and calls the Python step it
stands for. Every domain module is imported at call time inside the op that uses it, so
importing this module loads no other gobby module.
"""

from __future__ import annotations

import asyncio
import logging
from typing import TYPE_CHECKING, Any

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable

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


async def restart_session_reconciliation(
    *,
    restart_horizon_ms: int,
    excluded_session_ids: tuple[str, ...],
    recovery_safe: bool,
) -> list[str]:
    """Idle restart-stale active sessions; return the ids the dispatcher idled."""
    from gobby.worker.gate import current_owner

    runner = current_owner()
    idled = await runner.wake_dispatcher.reconcile_restart_active_sessions(
        restart_horizon_ms=restart_horizon_ms,
        excluded_session_ids=frozenset(excluded_session_ids),
        recovery_safe=recovery_safe,
    )
    if idled:
        logger.info("Reconciled %d restart-stale active session(s)", len(idled))
    return list(idled)


async def dead_handoff_resume(*, barrier_complete: bool, held_session_ids: tuple[str, ...]) -> None:
    """Redeliver staged handoffs whose dispatch died, only after a complete barrier."""
    from gobby import runner_lifecycle_subsystems
    from gobby.worker.gate import current_owner

    if not barrier_complete:
        logger.info("Dead handoff resume skipped: the hook replay barrier is incomplete")
        return
    runner = current_owner()
    if held_session_ids:
        _hold_turn_end_idle(runner, frozenset(held_session_ids))
    await runner_lifecycle_subsystems._resume_dead_handoff_dispatches(runner)


async def wake_replay_open(*, held_session_ids: tuple[str, ...]) -> None:
    """Hold the queued children, bind the replay coordinator to this loop and open it."""
    from gobby.worker.gate import current_owner

    runner = current_owner()
    if held_session_ids:
        _hold_turn_end_idle(runner, frozenset(held_session_ids))
    coordinator = getattr(runner, "wake_replay_coordinator", None)
    if coordinator is None:
        return
    coordinator.bind_owner_loop(asyncio.get_running_loop())
    await coordinator.open()


def feedback_orphan_mark() -> int:
    """Mark orphaned feedback runs interrupted and register their cron handlers.

    Inert unless construction kept both the service and the cron executor on the runner;
    otherwise construction already marked and registered, or could not.
    """
    from gobby.worker.gate import current_owner

    runner = current_owner()
    service = getattr(runner, "feedback_review_service", None)
    executor = getattr(runner, "feedback_cron_executor", None)
    if service is None or executor is None:
        return 0
    from gobby.feedback.cron import register_feedback_review_cron
    from gobby.runner_init import cron

    return cron.recover_feedback_cron(
        runner,
        service=service,
        cron_executor=executor,
        config=service.config,
        register=register_feedback_review_cron,
    )


def memory_dream_reconcile() -> list[str]:
    """Reconcile orphaned memory dream runs; return the interrupted ids."""
    from gobby.worker.gate import current_owner

    runner = current_owner()
    manager = runner.memory_manager
    if manager is None:
        return []
    from gobby.runner_init import orchestration

    return orchestration.reconcile_orphaned_memory_dream_runs(runner, manager)


async def worktree_delete_recovery() -> None:
    """Start the worktree delete recovery off the readiness path."""
    from gobby import runner_lifecycle_subsystems
    from gobby.worker.gate import current_owner

    runner = current_owner()
    runner._worktree_recovery_task = asyncio.create_task(
        runner_lifecycle_subsystems._recover_deleting_worktrees_after_start(runner),
        name="worktree-delete-recovery",
    )


async def agent_run_reconciliation(
    *, run_ids: tuple[str, ...] | None, excluded_run_ids: tuple[str, ...]
) -> int:
    """Reconcile active agent runs after restart, or only the given fenced subset.

    With ``run_ids`` None this is the startup pass, which leaves the excluded runs out.
    With ids it reconciles only those fenced runs and clears the fence of each one it
    resolved; an empty list reconciles nothing.
    """
    from gobby import runner_lifecycle_reconcile
    from gobby.runner_lifecycle_agents import _run_db
    from gobby.worker.gate import current_owner

    runner = current_owner()
    agent_runner = getattr(runner, "agent_runner", None)
    if agent_runner is None:
        return 0
    if run_ids is None:
        reconciled: int = await runner_lifecycle_reconcile._reconcile_agent_runs_after_restart(
            runner, excluded_run_ids=frozenset(excluded_run_ids)
        )
        if reconciled > 0:
            logger.info("Reconciled %d active agent run(s) after daemon restart", reconciled)
        return reconciled
    if not run_ids:
        return 0
    resolved_run_ids: set[str] = set()
    reconciled = await runner_lifecycle_reconcile._reconcile_agent_runs_after_restart(
        runner,
        include_fenced=True,
        resolved_run_ids=resolved_run_ids,
        run_ids=frozenset(run_ids),
    )
    for run_id in dict.fromkeys(run_ids):
        if run_id not in resolved_run_ids:
            continue
        await _run_db(
            runner,
            agent_runner.run_storage.merge_resume_metadata,
            run_id,
            {"reconciliation_pending": False, "reconciliation_blocked_reason": None},
        )
    return reconciled


async def fenced_run_ids() -> list[str]:
    """List this machine's reconciliation-fenced agent run ids."""
    from gobby.runner_lifecycle_agents import _RUN_REPLAY_PAGE_SIZE, _run_db
    from gobby.utils.machine_id import require_machine_id
    from gobby.worker.gate import current_owner

    runner = current_owner()
    agent_runner = getattr(runner, "agent_runner", None)
    if agent_runner is None:
        return []
    pending = await _run_db(
        runner,
        agent_runner.run_storage.list_reconciliation_pending,
        machine_id=require_machine_id(),
        limit=_RUN_REPLAY_PAGE_SIZE,
    )
    return [str(run.id) for run in pending or ()]


async def sandbox_reaping() -> int:
    """Reap orphaned sandbox runner processes; return how many were reaped."""
    from gobby import runner_lifecycle_agents
    from gobby.worker.gate import current_owner

    runner = current_owner()
    try:
        reaped: int = await runner_lifecycle_agents._reap_orphaned_srt_runners_on_startup(runner)
    except Exception:
        logger.exception("SRT sandbox runner cleanup failed during startup")
        return 0
    return reaped


async def completion_subscriber_recovery(*, held_session_ids: tuple[str, ...]) -> int:
    """Recover agent completion subscribers, holding the queued children first."""
    from gobby import runner_lifecycle_agents
    from gobby.worker.gate import current_owner

    runner = current_owner()
    if held_session_ids:
        _hold_turn_end_idle(runner, frozenset(held_session_ids))
    try:
        recovered: int = (
            await runner_lifecycle_agents._recover_agent_completion_subscribers_on_startup(runner)
        )
    except Exception:
        logger.exception("Agent completion subscriber recovery failed during startup")
        return 0
    if recovered > 0:
        logger.info("Recovered %d agent completion subscriber notification(s)", recovered)
    return recovered


_MONITOR_STEP = "Agent lifecycle monitor"
_PIPELINE_STEP = "Pipeline recovery"
_BARRIER_INCOMPLETE = "skipped: the hook replay barrier is incomplete"


async def agent_lifecycle_monitor(*, barrier_complete: bool) -> dict[str, list[Any]]:
    """Run the lifecycle monitor's startup half without starting its loop.

    After an incomplete barrier neither half runs. Otherwise the stale pending cleanup
    and then the termination reconcile each run under their own guard; no loop task is
    created and the monitor is not marked running.
    """
    from gobby.worker.gate import current_owner

    if not barrier_complete:
        return {"completed": [], "errors": [[_MONITOR_STEP, _BARRIER_INCOMPLETE]]}
    monitor = current_owner().agent_lifecycle_monitor
    if not monitor:
        return {"completed": [], "errors": []}
    startup_errors: list[str] = []
    try:
        await monitor.cleanup_stale_pending_runs()
    except Exception as exc:
        startup_errors.append(f"cleanup failed: {exc}")
        logger.exception("Agent stale pending cleanup failed during startup")
    try:
        await monitor.reconcile_pending_terminations()
    except Exception:
        logger.warning("Startup termination reconciliation failed", exc_info=True)
    if startup_errors:
        return {"completed": [], "errors": [[_MONITOR_STEP, "; ".join(startup_errors)]]}
    return {"completed": [_MONITOR_STEP], "errors": []}


async def pipeline_recovery(
    *, barrier_complete: bool, held_session_ids: tuple[str, ...]
) -> dict[str, list[Any]]:
    """Recover interrupted pipelines after a complete barrier; return the tracker records."""
    from gobby import runner_lifecycle_subsystems
    from gobby.runner_lifecycle_startup import StartupTracker
    from gobby.worker.gate import current_owner

    if not barrier_complete:
        return {"completed": [], "errors": [[_PIPELINE_STEP, _BARRIER_INCOMPLETE]]}
    runner = current_owner()
    if held_session_ids:
        _hold_turn_end_idle(runner, frozenset(held_session_ids))
    tracker = StartupTracker()
    await runner_lifecycle_subsystems._recover_pipelines(runner, tracker)
    return {
        "completed": list(tracker.steps_completed),
        "errors": [[error["subsystem"], error["error"]] for error in tracker.errors],
    }


class _TurnEndIdleHold:
    """Stands in for one dispatcher's turn-end idle reconcile for the worker's life.

    ``held`` names the child sessions of runs a complete barrier left unresolved and
    unfenced (the queued set); any other session goes to the dispatcher's own reconcile.
    """

    def __init__(self, original: Callable[[str], Awaitable[str]], held: frozenset[str]) -> None:
        self._original = original
        self._held = held

    def widen(self, held: frozenset[str]) -> None:
        self._held = self._held | held

    async def __call__(self, session_id: str) -> str:
        if session_id in self._held:
            logger.info(
                "Turn-end idle held for session %s: its agent run is unresolved", session_id
            )
            return "held"
        return await self._original(session_id)


def _hold_turn_end_idle(runner: Any, held: frozenset[str]) -> bool:
    """Hold turn-end idling of ``held`` on the worker's dispatcher; True when one is held."""
    dispatcher = getattr(runner, "wake_dispatcher", None)
    if dispatcher is None or not held:
        return False
    current = dispatcher._reconcile_idle_prompt
    if isinstance(current, _TurnEndIdleHold):
        current.widen(held)
    else:
        dispatcher._reconcile_idle_prompt = _TurnEndIdleHold(current, held)
    return True
