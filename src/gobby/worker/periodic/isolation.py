"""The periodic group of the isolation expiry loop (R4-4, R4-21).

The group is one iteration of ``cleanup_expired_isolation_loop``, run as one segment of five
steps in the loop's order, with the instances and arguments ``start_periodic_tasks`` gives the
loop. The loop runs the whole pass in one ``try``, so a failing step ends the pass and the
attempt finishes ``ok`` false. Each expired worktree and clone keeps its own ``try``, so one
refused candidate does not end the pass. The loop sleeps before each pass, so the first run is
one interval in.
"""

from __future__ import annotations

import logging
from collections.abc import Awaitable, Callable
from functools import partial
from typing import Any, cast

from gobby.clones.git import GitOperationResult
from gobby.hub.remote_workspaces import expire_remote_workspaces
from gobby.runner_maintenance.isolation import (
    _cleanup_missing_isolation_records_async,
    _delete_expired_clone,
    _worktree_git,
)
from gobby.runner_maintenance.isolation_reconciliation import reconcile_isolation_registry
from gobby.runner_maintenance_helpers import _run_db
from gobby.storage.clones import LocalCloneManager
from gobby.storage.tasks import LocalTaskManager
from gobby.storage.worktrees import LocalWorktreeManager
from gobby.worker.periodic.runtime import GroupDef, StepContext, StepDef
from gobby.worker.periodic.schedule import FixedDelay
from gobby.worktrees.deletion import (
    DeletionSurface,
    WorktreeDeletionRequest,
    delete_worktree_transaction,
)
from gobby.worktrees.executor import DestructiveBoundary, run_worktree_delete

logger = logging.getLogger(__name__)

GROUP = "expired-isolation-cleanup"
# cleanup_expired_isolation_loop's default interval_hours of 1.
INTERVAL_MS = 60 * 60 * 1000


class _Isolation:
    """The expiry loop's instances for one generation, bound to the runner ``owner``."""

    def __init__(self, owner: Any) -> None:
        self.db = owner.database
        self.run_db = getattr(getattr(owner, "db_executor", None), "run", None)
        self.executor = getattr(owner, "worktree_delete_executor", None)
        self.worktrees = LocalWorktreeManager(self.db)
        self.clones = LocalCloneManager(self.db)

    async def expired_worktrees(self, context: StepContext) -> None:
        expired = await _run_db(self.run_db, self.worktrees.find_expired)
        for wt in expired:
            try:
                request = WorktreeDeletionRequest(wt.id, DeletionSurface.MAINTENANCE)
                result = await run_worktree_delete(
                    self.executor,
                    partial(
                        delete_worktree_transaction,
                        request=request,
                        worktree_storage=self.worktrees,
                        resolve_git_manager=partial(_worktree_git, self.db),
                        task_manager=LocalTaskManager(self.db),
                    ),
                )
                if not result.success or not result.found:
                    logger.debug("Skipped expired worktree %s: %s", wt.id, result.error)
                    continue
                logger.info(
                    "Expired worktree cleanup: deleted %s (branch=%s, path=%s)",
                    wt.id,
                    wt.branch_name,
                    wt.worktree_path,
                )
            except Exception:
                logger.exception("Failed to clean up expired worktree %s", wt.id)

    async def expired_clones(self, context: StepContext) -> None:
        expired = await _run_db(self.run_db, self.clones.find_expired)
        for clone in expired:
            try:

                async def delete_clone(
                    boundary: DestructiveBoundary, clone_id: str = clone.id
                ) -> GitOperationResult:
                    return await _delete_expired_clone(self.db, self.clones, clone_id, boundary)

                result = await run_worktree_delete(self.executor, delete_clone)
                if not result.success:
                    logger.debug("Skipped expired clone %s: %s", clone.id, result.message)
                    continue
                logger.info(
                    "Expired clone cleanup: deleted %s (branch=%s, path=%s)",
                    clone.id,
                    clone.branch_name,
                    clone.clone_path,
                )
            except Exception:
                logger.exception("Failed to clean up expired clone %s", clone.id)

    async def remote_workspace_expiry(self, context: StepContext) -> None:
        await expire_remote_workspaces(self.db, run_db=self.run_db)

    async def missing_isolation_records(self, context: StepContext) -> None:
        await _cleanup_missing_isolation_records_async(
            self.worktrees,
            self.clones,
            run_db=self.run_db,
            worktree_delete_executor=self.executor,
        )

    async def isolation_registry_reconcile(self, context: StepContext) -> None:
        await reconcile_isolation_registry(self.db, run_db=self.run_db)


async def _no_capture() -> object:
    return None


def groups(owner: object) -> tuple[GroupDef, ...]:
    """This module's group, bound to ``owner``'s long-lived instances.

    Python runs the loop on a node too, so every owner builds it.
    """
    i = _Isolation(cast(Any, owner))
    steps: tuple[tuple[str, Callable[[StepContext], Awaitable[None]]], ...] = (
        ("expired-worktrees", i.expired_worktrees),
        ("expired-clones", i.expired_clones),
        ("remote-workspace-expiry", i.remote_workspace_expiry),
        ("missing-isolation-records", i.missing_isolation_records),
        ("isolation-registry-reconcile", i.isolation_registry_reconcile),
    )
    return (
        GroupDef(
            name=GROUP,
            steps=tuple(
                StepDef(name=name, body=body, skip_rest_on_error=True) for name, body in steps
            ),
            first_run=FixedDelay(INTERVAL_MS),
            capture=_no_capture,
            next_delay_ms=lambda _capture: INTERVAL_MS,
        ),
    )
