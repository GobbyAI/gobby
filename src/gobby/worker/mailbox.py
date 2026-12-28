"""Dispatch wakes for messages already committed by the native mailbox."""

from __future__ import annotations

import asyncio
import logging
from contextlib import nullcontext
from dataclasses import dataclass, field
from time import monotonic
from typing import TYPE_CHECKING, Any
from uuid import uuid4
from weakref import WeakKeyDictionary

from gobby.events.wake_batch import notice_dispatch
from gobby.worker.gate import current_owner

if TYPE_CHECKING:
    from gobby.events.wake import WakeDispatcher

logger = logging.getLogger(__name__)
_MAX_JOBS = 128
_RESULT_RETENTION_SECONDS = 30


@dataclass
class _WakeJob:
    task: asyncio.Task[list[dict[str, Any]] | None] = field(init=False)
    expires_at: float = float("inf")

    async def run(
        self, dispatcher: WakeDispatcher, session_ids: tuple[str, ...], notice: bool
    ) -> list[dict[str, Any]] | None:
        try:
            with notice_dispatch() if notice else nullcontext():
                if len(session_ids) == 1:
                    from gobby.events.wake_batch import dispatch_mailbox_wake

                    return [await dispatch_mailbox_wake(dispatcher, session_ids[0])]
                return await dispatcher.dispatch_live_wakes(list(session_ids))
        except Exception:
            logger.exception("Live mailbox wake job failed")
            return None
        finally:
            self.expires_at = monotonic() + _RESULT_RETENTION_SECONDS


_JOBS: WeakKeyDictionary[object, dict[str, _WakeJob]] = WeakKeyDictionary()


def submit_live_wakes(*, session_ids: tuple[str, ...]) -> dict[str, str]:
    """Schedule wakes on the owner loop and return before dispatch does I/O."""
    return _submit_wakes(session_ids, notice=False)


def submit_notice_wakes(*, session_ids: tuple[str, ...]) -> dict[str, str]:
    """Schedule wake delivery for a daemon-owned notice."""
    return _submit_wakes(session_ids, notice=True)


def _submit_wakes(session_ids: tuple[str, ...], *, notice: bool) -> dict[str, str]:
    owner = current_owner()
    jobs = _JOBS.setdefault(owner, {})
    now = monotonic()
    for ticket in [ticket for ticket, job in jobs.items() if job.expires_at <= now]:
        del jobs[ticket]
    if len(jobs) >= _MAX_JOBS:
        return {"status": "capacity"}
    ticket = str(uuid4())
    job = _WakeJob()
    job.task = asyncio.create_task(job.run(owner.wake_dispatcher, session_ids, notice))
    jobs[ticket] = job
    return {"status": "submitted", "job_id": ticket}


def poll_live_wakes(*, job_id: str) -> dict[str, object]:
    """Read a job's state and consume a finished result once."""
    jobs = _JOBS.get(current_owner(), {})
    job = jobs.get(job_id)
    if job is None:
        return {"status": "unknown"}
    if not job.task.done():
        return {"status": "pending"}
    del jobs[job_id]
    if job.task.cancelled() or job.expires_at <= monotonic():
        return {"status": "unknown"}
    outcomes = job.task.result()
    if outcomes is None:
        return {"status": "unknown"}
    return {"status": "complete", "outcomes": outcomes}


async def close_wake_jobs(owner: object) -> None:
    """Cancel and join outstanding dispatch before the owner shuts down."""
    jobs = _JOBS.get(owner)
    if not jobs:
        return
    tasks = [job.task for job in jobs.values() if not job.task.done()]
    for task in tasks:
        task.cancel()
    if tasks:
        await asyncio.gather(*tasks, return_exceptions=True)
    _JOBS.pop(owner, None)
