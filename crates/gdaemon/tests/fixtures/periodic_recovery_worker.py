"""A fixture worker for the backend's periodic tests; never a production entry point.

It is ``recovery_worker.py`` with the three ``periodic.*`` ops added to its op table, so a
test sees every periodic frame the daemon writes. Each periodic call is recorded in
``ops.jsonl`` like a recovery op call and answered from ``fixture.json`` the same way. Their
default replies:

- ``periodic.schedule`` builds each group named in the script's ``"periodic_groups"`` list
  with one Python segment and a first run of 0.
- ``periodic.start`` answers ``started`` with no start wait.
- ``periodic.poll`` answers ``finished`` with ``ok`` true and a next delay of one hour.
"""

from __future__ import annotations

import asyncio
import os
from types import SimpleNamespace
from typing import Any

import recovery_worker as base

from gobby.config.cron import CronConfig
from gobby.scheduler.executor import CronExecutor
from gobby.scheduler.scheduler import CronRunRejected, CronScheduler
from gobby.storage.cron import CronJobStorage
from gobby.storage.cron_models import CronJob
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.worker import cron_actions
from gobby.worker.gate import current_native_cron_handlers, current_owner
from gobby.worker.ops import OPS, DomainOp

SCHEDULE = "periodic.schedule"
START = "periodic.start"
POLL = "periodic.poll"
HOUR_MS = 3_600_000


class PeriodicWorker(base._Worker):
    async def initialize_runtime_services(self, owner: SimpleNamespace) -> None:
        await super().initialize_runtime_services(owner)
        probe = self.script.get("cron_ownership_probe")
        if probe is None:
            return
        from tests.config_runtime_helpers import static_cron_capture

        storage = CronJobStorage(PostgresHubDatabase(os.environ["DATABASE_URL"]))
        owner.cron_scheduler = CronScheduler(
            storage,
            CronExecutor(storage),
            static_cron_capture(CronConfig()),
            native_owned_handlers=current_native_cron_handlers(),
        )


async def probe_cron_ownership(generation: int, probe: dict[str, Any]) -> None:
    scheduler: CronScheduler = current_owner().cron_scheduler
    calls: list[str] = []

    async def handle(job: CronJob) -> str:
        calls.append(job.id)
        return "fixture ran"

    for handler in probe["handlers"]:
        scheduler.executor.register_handler(handler, handle)

    try:
        await scheduler._check_due_jobs(CronConfig())
        await asyncio.gather(*scheduler._active_tasks)
        manual = None
        try:
            await scheduler.run_now(probe["manual_job"])
        except CronRunRejected as refusal:
            manual = refusal.code
        await asyncio.gather(*scheduler._active_tasks)

        direct = []
        for entry in probe["direct_claims"]:
            claim = cron_actions.NativeCronClaim(**entry["claim"])
            cron_actions._start(claim, "handler", entry["handler"])
            try:
                task = cron_actions._work(scheduler.executor, claim).task
                assert task is not None
                await task
                direct.append(cron_actions.action_poll(claim=claim))
            finally:
                cron_actions.action_release(claim=claim)

        base._worker().record(
            {
                "kind": "cron_ownership_probe",
                "generation": generation,
                "manual": manual,
                "direct": direct,
                "callbacks": calls,
            }
        )
    finally:
        await asyncio.to_thread(scheduler.storage.db.close)


async def schedule(*, generation: int, bound_natives: list[str]) -> object:
    worker = base._worker()
    groups = [
        {"group": name, "first_run_ms": 0, "segments": [{"segment": 0, "kind": "python"}]}
        for name in worker.script.get("periodic_groups", [])
    ]
    probe = worker.script.get("cron_ownership_probe")
    if probe is not None:
        await probe_cron_ownership(generation, probe)
        for name, step, first_run in (
            ("cron-tick", "check-due-jobs", 0),
            ("cron-cleanup", "run-history-cleanup", 6 * HOUR_MS),
        ):
            segment = {"segment": 0, "kind": "python"}
            if step in bound_natives:
                segment = {"segment": 0, "kind": "native", "step": step}
            groups.append({"group": name, "first_run_ms": first_run, "segments": [segment]})
    params = {"generation": generation, "bound_natives": list(bound_natives)}
    return await worker.answer(SCHEDULE, params, {"groups": groups})


async def start(
    *, group: str, attempt: str, segment: int, deadline_ms: int | None, skip_scopes: list[str]
) -> object:
    params: dict[str, Any] = {
        "group": group,
        "attempt": attempt,
        "segment": segment,
        "deadline_ms": deadline_ms,
        "skip_scopes": list(skip_scopes),
    }
    return await base._worker().answer(START, params, {"status": "started", "start_wait_ms": 0})


async def poll(*, group: str, attempt: str, segment: int) -> object:
    params = {"group": group, "attempt": attempt, "segment": segment}
    default = {
        "status": "finished",
        "segment": segment,
        "ok": True,
        "error": None,
        "elapsed_ms": 0,
        "next_delay_ms": HOUR_MS,
        "skip_rest": False,
        "timed_out": False,
    }
    return await base._worker().answer(POLL, params, default)


# The real periodic ops' names and param specs, each served by this module's function.
PERIODIC_OPS = {
    name: DomainOp(name=name, func=f"{__name__}:{function}", params=OPS[name].params)
    for name, function in ((SCHEDULE, "schedule"), (START, "start"), (POLL, "poll"))
}


def main(worker_type: type[base._Worker] = PeriodicWorker) -> None:
    # The base worker serves its module's op table, so the periodic ops join it there.
    base.SYNTHETIC_OPS.update(PERIODIC_OPS)
    base.main(worker_type)


if __name__ == "__main__":
    main()
