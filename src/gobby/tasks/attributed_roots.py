"""Attributed checkout roots that cannot hold a task's uncommitted work."""

from __future__ import annotations

import os
from pathlib import Path

from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.project_checkouts import LocalProjectCheckoutManager
from gobby.storage.worktrees import LocalWorktreeManager, Worktree, WorktreeStatus
from gobby.utils.checkout_root import canonical_checkout_root
from gobby.utils.git import run_git_command


def is_ignorable_attributed_root(
    db: HubDatabase, *, project_id: str, machine_id: str | None, root: str
) -> bool:
    """Return True for a root that cannot hold the task's uncommitted work.

    That is a missing or plain-directory root that no project checkout or worktree record
    names, or one whose worktree record is deleting while the tree is gone from disk and
    from the project's ``git worktree list``. Such a root must not block close gate 3 or
    claim release. Any other registered root stays fail-closed even when it vanished, and
    a git checkout stays inspected by Git.
    """
    canonical = canonical_checkout_root(root)
    if os.path.isdir(canonical) and os.path.exists(os.path.join(canonical, ".git")):
        return False
    if machine_id is None:
        return False
    registered = _registered(
        db, project_id=project_id, machine_id=machine_id, root=root, canonical=canonical
    )
    return not registered


def _registered(
    db: HubDatabase,
    *,
    project_id: str,
    machine_id: str,
    root: str,
    canonical: str,
) -> bool:
    checkouts = LocalProjectCheckoutManager(db)
    for checkout in checkouts.list_for_machine(machine_id):
        if (
            checkout.project_id == project_id
            and canonical_checkout_root(checkout.root_path) == canonical
        ):
            return True
    worktrees = LocalWorktreeManager(db)
    for path in (root, canonical):
        worktree = worktrees.get_by_path(path)
        if worktree is not None and worktree.project_id == project_id:
            if _deletion_completed(checkouts, worktree, machine_id=machine_id, canonical=canonical):
                continue
            return True
        if worktrees.has_path_on_other_machine(path):
            return True
    return False


def _deletion_completed(
    checkouts: LocalProjectCheckoutManager,
    worktree: Worktree,
    *,
    machine_id: str,
    canonical: str,
) -> bool:
    """Return whether a deleting record's tree is gone from disk and from Git's registry.

    Any doubt fails closed: another status, a path still on disk, no project checkout to
    ask, or a ``git worktree list`` that fails or names no worktree.
    """
    if worktree.status != WorktreeStatus.DELETING.value or os.path.lexists(canonical):
        return False
    checkout = checkouts.get(machine_id, worktree.project_id)
    if checkout is None:
        return False
    listed = run_git_command(
        ["git", "worktree", "list", "--porcelain", "-z"], cwd=checkout.root_path
    )
    if not listed:
        return False
    paths = {
        Path(field.removeprefix("worktree ")).resolve()
        for field in listed.split("\0")
        if field.startswith("worktree ")
    }
    return bool(paths) and Path(canonical).resolve() not in paths
