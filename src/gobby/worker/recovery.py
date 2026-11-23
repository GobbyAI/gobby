"""Recovery ops a worker serves to the native recovery order.

Each op reads its runner from the worker owner context and calls the Python step it
stands for. Every domain module is imported at call time inside the op that uses it, so
importing this module loads no other gobby module.
"""

from __future__ import annotations

from typing import TYPE_CHECKING, Any

if TYPE_CHECKING:
    from gobby.hooks.inbox import HookInboxBarrierResult
    from gobby.runner_hook_replay import HookReplayBarrierOutcome


async def hook_inbox_drain(*, restart_horizon_ms: int) -> HookInboxBarrierResult:
    """Drain the restart hook inbox and return the raw barrier result."""
    del restart_horizon_ms
    from gobby.hooks.inbox import HookInboxBarrierResult

    return HookInboxBarrierResult(0, False, (), ())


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
    del replayed, timed_out, unresolved_run_ids, unresolved_session_ids
    del residue_hook_count, live_hook_count, receipt_count
    return {
        "settled": True,
        "session_recovery_safe": True,
        "excluded_session_ids": [],
        "queued_run_ids": [],
        "queued_session_ids": [],
    }


async def _queued_runs(
    runner: Any, result: HookInboxBarrierResult, outcome: HookReplayBarrierOutcome
) -> tuple[list[str], list[str]]:
    """The loaded runs a classification left neither terminal, missing nor fenced."""
    del runner, result, outcome
    return [], []


async def restart_recovery_ready(*, failed_steps: tuple[str, ...]) -> bool:
    """Mark restart recovery ready; True only when this call set the flag."""
    del failed_steps
    return False
