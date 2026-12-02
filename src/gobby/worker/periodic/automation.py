"""Periodic groups of the system automation tick loop.

One iteration of ``SystemAutomationLoop._run_loop`` is one attempt: the settings are captured
once, and when the loop is enabled the stale-claim sweep runs, then pipeline maintenance, on
the runner's retained loop instance and under its ``_tick_lock``. Each step takes the lock
with ``async with``. In the worker this group is the lock's only taker, one attempt at a
time, so no waiter can queue on it; nothing suspends between the two steps of one segment,
and an uncontended ``acquire`` does not yield, so the lock covers both callees as the loop's
single ``async with`` does, while a failure, the iteration deadline's cancellation or a
worker stop always releases it. A step that runs alone, because the other one is bound
native, still holds the lock for its own callee and cannot leave it held.

A failing step records the loop's failed tick and re-raises, so the attempt runner reports it
and skips the rest. A disabled loop runs neither step and records no tick, as ``_run_loop``
skips ``run_once``. The 120 s tick timeout is the driver's iteration deadline for this group
(``loop_list.json``); a step cancelled at that deadline records the loop's timeout tick. A
step cancelled by a worker stop records nothing and logs no timeout, as the loop's ``stop``
cancels its task without a tick.
"""

from __future__ import annotations

import asyncio
import logging
import time
from dataclasses import dataclass

from gobby.system_automation import (
    AUTOMATION_TICK_TIMEOUT_SECONDS,
    AutomationLoopSettings,
    AutomationMaintenanceSummary,
    AutomationTickSummary,
    SystemAutomationLoop,
)
from gobby.worker.periodic.runtime import GroupDef, StepContext, StepDef
from gobby.worker.periodic.schedule import Immediate

logger = logging.getLogger(__name__)

GROUP = "system-automation"
REASON = "interval"


@dataclass(slots=True)
class _Tick:
    """One attempt's config capture, and what its tick has done so far."""

    settings: AutomationLoopSettings
    started: float
    stale_claims_released: int = 0
    recorded: bool = False


def _as_tick(captured: object) -> _Tick:
    if not isinstance(captured, _Tick):
        raise TypeError(f"{GROUP} capture has type {type(captured).__name__}")
    return captured


class _Automation:
    """The group's steps, bound to the runner's retained ``SystemAutomationLoop``."""

    def __init__(self, loop: SystemAutomationLoop) -> None:
        self._loop = loop

    async def capture(self) -> _Tick:
        """The loop's per-iteration settings read, kept on the instance as ``_run_loop`` does."""
        settings = self._loop.resolve_settings()
        self._loop._last_settings = settings
        return _Tick(settings=settings, started=time.perf_counter())

    @staticmethod
    def next_delay_ms(captured: object) -> int:
        return _as_tick(captured).settings.interval_seconds * 1000

    async def stale_claim_sweep(self, context: StepContext) -> None:
        tick = _as_tick(context.capture)
        if not tick.settings.enabled:
            return
        async with self._loop._tick_lock:
            try:
                tick.stale_claims_released = await self._loop._run_claim_maintenance()
            except BaseException as exc:
                self._record_failure(context, tick, exc)
                raise

    async def pipeline_maintenance(self, context: StepContext) -> None:
        tick = _as_tick(context.capture)
        if not tick.settings.enabled:
            return
        async with self._loop._tick_lock:
            try:
                pipeline = await self._loop._run_pipeline_maintenance()
            except BaseException as exc:
                self._record_failure(context, tick, exc)
                raise
        self._record_success(tick, pipeline)

    def _record_success(self, tick: _Tick, pipeline: AutomationMaintenanceSummary) -> None:
        """The loop's success branch (``system_automation.py:159-170``)."""
        maintenance = AutomationMaintenanceSummary(
            stale_claims_released=tick.stale_claims_released,
            pipeline_stalled_handled=pipeline.pipeline_stalled_handled,
            pipeline_stale_tasks_recovered=pipeline.pipeline_stale_tasks_recovered,
            pipeline_running_executions=pipeline.pipeline_running_executions,
            pipeline_stale_task_candidates=pipeline.pipeline_stale_task_candidates,
        )
        loop = self._loop
        summary = AutomationTickSummary(reason=REASON, maintenance=maintenance)
        loop._record_tick(summary, tick.started)
        tick.recorded = True
        loop._last_success_at = loop._last_tick_at
        loop._last_error = None

    def _record_failure(self, context: StepContext, tick: _Tick, exc: BaseException) -> None:
        """The loop's failure branch, or its timeout branch for a step cut at the deadline.

        A step cancelled while the runner is stopping records nothing and logs nothing, as the
        loop's ``stop`` records no tick for the iteration it cancels.
        """
        if tick.recorded:
            return
        if isinstance(exc, asyncio.CancelledError):
            if context.stopping():
                return
            error = f"automation_tick_timeout:{AUTOMATION_TICK_TIMEOUT_SECONDS:g}s"
            logger.error(
                "System automation tick timed out after %ss", AUTOMATION_TICK_TIMEOUT_SECONDS
            )
        elif isinstance(exc, Exception):
            error = str(exc)
            logger.exception("System automation tick failed")
        else:
            return
        self._loop._record_tick(AutomationTickSummary(reason=REASON, error=error), tick.started)
        tick.recorded = True
        self._loop._last_error = error


def groups(owner: object) -> tuple[GroupDef, ...]:
    """This module's groups, bound to ``owner``'s long-lived instances.

    With no retained loop, as when its construction failed, the runner starts none, so the
    group is not built.
    """
    loop = getattr(owner, "system_automation_loop", None)
    if not isinstance(loop, SystemAutomationLoop):
        return ()
    automation = _Automation(loop)
    return (
        GroupDef(
            name=GROUP,
            steps=(
                StepDef(
                    name="stale-claim-sweep",
                    body=automation.stale_claim_sweep,
                    skip_rest_on_error=True,
                    error_scope="tick",
                ),
                StepDef(
                    name="pipeline-maintenance",
                    body=automation.pipeline_maintenance,
                    skip_rest_on_error=True,
                    error_scope="tick",
                ),
            ),
            first_run=Immediate(),
            capture=automation.capture,
            next_delay_ms=automation.next_delay_ms,
        ),
    )
