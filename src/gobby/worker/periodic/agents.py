"""Periodic segments of the agent lifecycle monitor."""

from __future__ import annotations

import logging
from collections.abc import Awaitable, Callable
from typing import TYPE_CHECKING, cast

from gobby import runner_lifecycle_callbacks, runner_lifecycle_reconcile
from gobby.worker.periodic.runtime import GroupDef, StepContext, StepDef
from gobby.worker.periodic.schedule import FixedDelay

if TYPE_CHECKING:
    from gobby.agents.lifecycle_monitor import AgentLifecycleMonitor
    from gobby.runner import GobbyRunner

logger = logging.getLogger(__name__)


def groups(owner: object) -> tuple[GroupDef, ...]:
    """Build the monitor's group around the worker's long-lived monitor."""
    runner = cast("GobbyRunner", owner)
    monitor: AgentLifecycleMonitor | None = getattr(runner, "agent_lifecycle_monitor", None)
    if monitor is None:
        return ()

    iteration = 0

    async def capture() -> None:
        return None

    async def rotate() -> None:
        await runner_lifecycle_reconcile._rotate_due_managed_credentials(runner)

    async def reclassify() -> None:
        await runner_lifecycle_reconcile._reclassify_reconciliation_pending_runs(runner)

    async def tear_down() -> None:
        await runner_lifecycle_callbacks._tear_down_closed_teams(runner)

    async def resume_non_task() -> None:
        callback = monitor._non_task_resume_callback
        if callback is not None:
            try:
                await callback()
            except Exception as exc:
                logger.warning("Non-task resume callback failed: %s", exc)

    async def check_attention() -> None:
        await monitor.check_attention_agents(reuse_for_idle=True)

    async def finish_monitor_pass() -> None:
        nonlocal iteration
        if iteration > 0 and iteration % 10 == 0:
            try:
                cleaned = await monitor.run_acknowledged_stale_sweeps(
                    running_timeout_minutes=30,
                    pending_timeout_minutes=60,
                )
                if cleaned:
                    logger.info("Cleaned up %s stale agent runs", len(cleaned))
            except Exception as exc:
                logger.warning("Stale run cleanup failed: %s", exc)
        iteration += 1

    def step(
        name: str,
        call: Callable[[], Awaitable[object]],
        *,
        skip_rest_on_error: bool = True,
        error_scope: str = "monitor-pass",
    ) -> StepDef:
        async def run(_context: StepContext) -> None:
            await call()

        return StepDef(name, run, skip_rest_on_error, error_scope)

    return (
        GroupDef(
            name="agent-monitor",
            first_run=FixedDelay(5_000),
            capture=capture,
            next_delay_ms=lambda _capture: 30_000,
            steps=(
                step("credential-rotation", rotate, error_scope="reconcile-callback"),
                step(
                    "reconciliation-pending-reclassify",
                    reclassify,
                    error_scope="reconcile-callback",
                ),
                step(
                    "closed-team-teardown",
                    tear_down,
                    skip_rest_on_error=False,
                    error_scope="reconcile-callback",
                ),
                step(
                    "parked-non-task-resume",
                    resume_non_task,
                    skip_rest_on_error=False,
                    error_scope="resume-callback",
                ),
                step("reconcile-pending-terminations", monitor.reconcile_pending_terminations),
                step("reap-stale-pending", monitor.reap_stale_pending),
                step("trust-prompts", monitor.check_trust_prompts),
                step("loop-prompts", monitor.check_loop_prompts),
                step("approval-prompts", monitor.check_approval_prompts),
                step("queued-continuation-prompts", monitor.check_queued_continuation_prompts),
                step("periodic-enters", monitor.check_periodic_enters),
                step("attention-agents", check_attention),
                step("unhealthy-agents", monitor.check_unhealthy_agents),
                step("daemon-stop-orphans", monitor.reap_daemon_stop_orphans),
                step("terminal-run-sessions", monitor.expire_terminal_run_sessions),
                step("initialization-timeout", monitor.check_initialization_timeout),
                step("idle-agents", monitor.check_idle_agents),
                step("provider-stalls", monitor.check_provider_stalls),
                step("completed-task-agents", monitor.check_completed_task_agents),
                step("autonomous-stuck-agents", monitor.check_autonomous_stuck_agents),
                step("dispatch-mutex-refresh", monitor.refresh_active_run_dispatch_mutexes),
                step("acknowledged-stale-sweep", finish_monitor_pass, skip_rest_on_error=False),
            ),
        ),
    )
