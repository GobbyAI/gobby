"""Typed calls to the Python owners of cron action effects."""

from __future__ import annotations

import asyncio
from dataclasses import dataclass
from typing import TYPE_CHECKING
from uuid import UUID
from weakref import WeakKeyDictionary

from gobby.feedback.service import FeedbackReviewService
from gobby.projects.purge import PROJECT_PURGE_HANDLER_NAME
from gobby.scheduler.executor import ActionOutcome, CronExecutor
from gobby.scheduler.scheduler import CronScheduler
from gobby.utils.project_context import reset_project_context, set_project_context
from gobby.utils.session_context import (
    reset_daemon_execution,
    reset_session_context,
    set_daemon_execution,
    set_session_context,
)
from gobby.worker.gate import current_owner

if TYPE_CHECKING:
    from gobby.storage.cron_models import CronJob, CronRun


@dataclass(frozen=True)
class NativeCronClaim:
    run_id: str
    project_id: str
    machine_id: str
    owner_id: str

    def __post_init__(self) -> None:
        for value in (self.run_id, self.project_id, self.machine_id, self.owner_id):
            if str(UUID(value)) != value:
                raise ValueError("cron claim IDs must be canonical UUIDs")


@dataclass
class _Work:
    claim: NativeCronClaim
    task: asyncio.Task[None] | None = None
    outcome: ActionOutcome | None = None
    pipeline: asyncio.Task[None] | None = None
    pipeline_error: str | None = None

    def timed_out(self, error: str) -> None:
        self.pipeline_error = error


_WORK: WeakKeyDictionary[CronExecutor, dict[str, _Work]] = WeakKeyDictionary()


def _cron_executor() -> CronExecutor:
    scheduler = getattr(current_owner(), "cron_scheduler", None)
    executor = getattr(scheduler, "executor", None)
    if not isinstance(executor, CronExecutor):
        raise RuntimeError("cron executor not configured for worker")
    return executor


async def pipeline_failure(*, project_id: str, execution_id: str, error: str) -> None:
    token = set_daemon_execution()
    try:
        await _cron_executor().fail_owned_pipeline(project_id, execution_id, error)
    finally:
        reset_daemon_execution(token)


def _load_claim(executor: CronExecutor, claim: NativeCronClaim) -> tuple[CronJob, CronRun]:
    run = executor.storage.get_run(claim.run_id)
    if run is None or run.machine_id != claim.machine_id or run.scheduler_owner != claim.owner_id:
        raise ValueError("cron action no longer owns its run")
    job = executor.storage.get_job(run.cron_job_id)
    if job is None or job.project_id != claim.project_id:
        raise ValueError("cron action does not own the job project")
    return job, run


def _link_child(
    executor: CronExecutor,
    claim: NativeCronClaim,
    *,
    output: str | None,
    agent_run_id: str | None = None,
    pipeline_execution_id: str | None = None,
) -> None:
    with executor.storage.db.transaction() as conn:
        result = conn.execute(
            """UPDATE cron_runs r
                  SET agent_run_id = %s, pipeline_execution_id = %s, output = %s
                 FROM cron_jobs j
                WHERE r.id = %s AND r.machine_id = %s AND r.scheduler_owner = %s
                  AND r.status IN ('pending', 'running') AND j.id = r.cron_job_id
                  AND j.project_id = %s AND r.agent_run_id IS NULL AND r.pipeline_execution_id IS NULL
            """,
            (
                agent_run_id,
                pipeline_execution_id,
                output,
                claim.run_id,
                claim.machine_id,
                claim.owner_id,
                claim.project_id,
            ),
        )
        if result.rowcount != 1:
            raise ValueError("cron action no longer owns the child link")


async def _run(
    scheduler: CronScheduler,
    work: _Work,
    action_type: str,
    handler_name: str | None,
    feedback: FeedbackReviewService | None,
) -> None:
    claim = work.claim
    executor = scheduler.executor
    try:
        job, run = await executor._run_db(_load_claim, executor, claim)
        if (
            run.status not in ("pending", "running")
            or run.agent_run_id is not None
            or run.pipeline_execution_id is not None
            or job.action_type != action_type
            or (handler_name is not None and job.action_config.get("handler") != handler_name)
        ):
            raise ValueError("cron action does not match an active unlinked claim")
        if scheduler.handler_is_native_owned(job):
            raise ValueError("cron_job_native_owned")
        project_context = await executor._run_db(scheduler._resolve_project_context, job.project_id)
        session_token = set_session_context(None)
        project_token = set_project_context(project_context)

        def link_pipeline(execution_id: str, output: str) -> None:
            _link_child(executor, claim, pipeline_execution_id=execution_id, output=output)

        use_feedback = handler_name == "feedback.review" and executor.has_handler(handler_name)
        try:
            outcome = await executor.run_action(
                job,
                run,
                handler=(lambda: _feedback_result(feedback, claim.run_id))
                if use_feedback
                else None,
                pipeline_timeout=work.timed_out,
                link_pipeline=link_pipeline,
            )
        finally:
            reset_project_context(project_token)
            reset_session_context(session_token)
        if outcome.status == "dispatched" and action_type == "agent_spawn":
            await executor._run_db(
                _link_child,
                executor,
                claim,
                agent_run_id=outcome.agent_run_id,
                output=outcome.output,
            )
        work.outcome = outcome
    except Exception as exc:
        work.outcome = ActionOutcome(status="failed", error=str(exc))


async def _feedback_result(
    service: FeedbackReviewService | None, run_id: str
) -> str | ActionOutcome:
    if service is None:
        raise RuntimeError("feedback review service not configured for worker")
    result = await service.run_review(review_id=UUID(run_id))
    status = result["status"]
    if status == "no_rows":
        return "feedback review: no unreviewed rows"
    if status == "running":
        return ActionOutcome(status="running")
    if status not in ("completed", "partial"):
        stored = await asyncio.to_thread(service.store.get_run, run_id)
        message = stored.error if stored is not None and stored.error is not None else None
        raise RuntimeError(message if message is not None else f"Feedback review {status}")
    return (
        f"feedback review: run {run_id}, reviewer {result['reviewer_agent_run_id']}, "
        f"{result['rows_considered']} row(s), {result['tasks_filed']} task(s) filed, "
        f"{result['deduplicated']} deduplicated"
    )


def _start(
    claim: NativeCronClaim,
    action_type: str,
    handler_name: str | None = None,
    feedback: FeedbackReviewService | None = None,
) -> None:
    scheduler = getattr(current_owner(), "cron_scheduler", None)
    if not isinstance(scheduler, CronScheduler):
        raise RuntimeError("cron scheduler not configured for worker")
    executor = scheduler.executor
    entries = _WORK.setdefault(executor, {})
    if claim.run_id in entries:
        _work(executor, claim)
        return
    work = _Work(claim)
    entries[claim.run_id] = work
    work.task = asyncio.create_task(_run(scheduler, work, action_type, handler_name, feedback))
    executor._track_background_task(work.task)


def agent_spawn(*, claim: NativeCronClaim) -> None:
    _start(claim, "agent_spawn")


def pipeline_dispatch(*, claim: NativeCronClaim) -> None:
    _start(claim, "pipeline")


def code_index_nightly_repair(*, claim: NativeCronClaim) -> None:
    _start(claim, "handler", "code-index:nightly-repair")


def code_index_prune(*, claim: NativeCronClaim) -> None:
    _start(claim, "handler", "code-index:prune")


def memory_dream(*, claim: NativeCronClaim) -> None:
    _start(claim, "handler", "memory.dream")


def agent_workspaces(*, claim: NativeCronClaim) -> None:
    _start(claim, "handler", "agent.workspaces")


def feedback_review(*, claim: NativeCronClaim) -> None:
    service = getattr(current_owner(), "feedback_review_service", None)
    _start(
        claim,
        "handler",
        "feedback.review",
        service if isinstance(service, FeedbackReviewService) else None,
    )


def project_purge(*, claim: NativeCronClaim) -> None:
    _start(claim, "handler", PROJECT_PURGE_HANDLER_NAME)


def _work(executor: CronExecutor, claim: NativeCronClaim) -> _Work:
    work = _WORK.get(executor, {}).get(claim.run_id)
    if work is None or work.claim != claim:
        raise ValueError("cron action work not found for claim")
    return work


def action_poll(*, claim: NativeCronClaim) -> dict[str, object]:
    work = _work(_cron_executor(), claim)
    outcome = work.outcome
    if outcome is None:
        return {"status": "running"}
    return {
        "status": "awaiting_feedback" if outcome.status == "running" else outcome.status,
        "output": outcome.output,
        "error": outcome.error,
        "pipeline_execution_id": outcome.pipeline_execution_id,
    }


async def pipeline_continue(*, claim: NativeCronClaim) -> None:
    executor = _cron_executor()
    work = _work(executor, claim)
    if work.pipeline is not None:
        return
    outcome = work.outcome
    job, run = await executor._run_db(_load_claim, executor, claim)
    if (
        outcome is None
        or outcome.background is None
        or job.action_type != "pipeline"
        or run.status != "dispatched"
        or outcome.pipeline_execution_id != run.pipeline_execution_id
    ):
        raise ValueError("cron pipeline dispatch did not commit")
    background = outcome.background

    async def run_background() -> None:
        token = set_daemon_execution()
        try:
            await background()
        finally:
            reset_daemon_execution(token)

    work.pipeline = asyncio.create_task(run_background(), name=outcome.background_name)
    executor._track_background_task(work.pipeline)


def pipeline_poll(*, claim: NativeCronClaim) -> dict[str, object]:
    work = _work(_cron_executor(), claim)
    if work.pipeline is None or not work.pipeline.done():
        return {"status": "running"}
    if work.pipeline_error is not None:
        return {"status": "timeout", "error": work.pipeline_error}
    return {"status": "finished"}


def action_release(*, claim: NativeCronClaim) -> None:
    executor = _cron_executor()
    work = _work(executor, claim)
    del _WORK[executor][claim.run_id]
    if work.task is not None and not work.task.done():
        work.task.cancel()
