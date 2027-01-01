"""Checkout-scoped session and task edit-attribution ledgers."""

import logging
import time
from abc import ABC, abstractmethod
from collections.abc import Callable, Iterable, Mapping
from pathlib import Path
from typing import Any, TypeVar

from gobby.workflows.checkout_fingerprint import path_fingerprints
from gobby.workflows.checkout_task_attribution import (
    CHECKOUT_MAPS_VARIABLE,
    checkout_task_at_start,
)

logger = logging.getLogger(__name__)
_MutationResult = TypeVar("_MutationResult")


def _session_dirty_file_checkouts(variables: Mapping[str, Any]) -> dict[str, list[str]]:
    """Return a mutable copy of ``session_dirty_file_checkouts`` (checkout root -> paths)."""
    raw = variables.get("session_dirty_file_checkouts")
    if not isinstance(raw, dict):
        return {}
    return {
        str(root): list(dict.fromkeys(str(path) for path in paths if path))
        for root, paths in raw.items()
        if isinstance(paths, list)
    }


class SessionEditLedger(ABC):
    """Edit attribution policies use the manager's serialized variable mutation."""

    @abstractmethod
    def _mutate_variables(
        self,
        session_id: str,
        mutator: Callable[[dict[str, Any]], tuple[_MutationResult, bool]],
        *,
        keys: Iterable[str],
        apply_defaults: bool = False,
    ) -> _MutationResult:
        raise NotImplementedError

    def record_edited_file(
        self,
        session_id: str,
        repo_relative_path: str,
        checkout_root: str | None = None,
    ) -> bool:
        """Record a successful repo file edit in session and active-task ledgers."""
        return self.record_edited_files(
            session_id,
            [repo_relative_path],
            checkout_root=checkout_root,
        )

    def record_edited_files(
        self,
        session_id: str,
        repo_relative_paths: list[str],
        *,
        checkout_root: str | None = None,
        edited_at: float | None = None,
        started_at: float | None = None,
        attribute_to_task: bool = True,
    ) -> bool:
        """Atomically record one successful mutation observation and its paths.

        ``edited_at`` is the epoch time the edit hook fired; a replayed envelope
        carries its original time, so the ledger never mistakes replay time for
        edit time.
        """
        normalized_paths = list(dict.fromkeys(path for path in repo_relative_paths if path))
        if not normalized_paths:
            return False
        stamp = time.time() if edited_at is None else edited_at

        from gobby.workflows.task_claim_state import (
            TASK_EDIT_LEDGER_KEYS,
            assert_task_edit_paths_available,
            attribute_paths_to_task,
            normalize_task_checkout_root,
            record_unclaimed_edits,
        )

        normalized_checkout = normalize_task_checkout_root(checkout_root)

        def mutate(variables: dict[str, Any]) -> tuple[bool, bool]:
            # Read under the same lock as persistence: a delayed observation must
            # never replace a newer writer's fingerprint with a pre-lock snapshot.
            digests = (
                path_fingerprints(Path(normalized_checkout), normalized_paths)
                if normalized_checkout is not None
                else {}
            )
            task_id = checkout_task_at_start(variables, normalized_checkout, started_at)
            if not attribute_to_task:
                task_id = None
            if started_at is not None and (
                task_id is None or task_id not in variables.get("claimed_tasks", {})
            ):
                logger.warning(
                    "Edit attribution has no owned selection at tool start; use claim_task(task_id) "
                    "to select the task before retrying the edit (session %s)",
                    session_id,
                )
                task_id = None
            if task_id is not None:
                assert_task_edit_paths_available(
                    variables, task_id, normalized_paths, normalized_checkout
                )
            stored = variables.get("session_edited_files", [])
            if not isinstance(stored, list):
                stored = [stored] if stored else []
            session_files = list(dict.fromkeys(str(file) for file in stored if file))
            session_files.extend(path for path in normalized_paths if path not in session_files)
            variables["session_edited_files"] = session_files
            # Paths edited since the last reconcile released them as clean; this
            # is what ``has_dirty_files`` reads, so no hook has to ask git.
            stored_dirty = variables.get("session_dirty_files", [])
            if not isinstance(stored_dirty, list):
                stored_dirty = [stored_dirty] if stored_dirty else []
            dirty_files = list(dict.fromkeys(str(file) for file in stored_dirty if file))
            dirty_files.extend(path for path in normalized_paths if path not in dirty_files)
            variables["session_dirty_files"] = dirty_files
            if normalized_checkout is not None:
                # Which checkout each dirty path was edited in: a reconcile run
                # from another worktree's git cannot see this dirt and must not
                # release it.
                dirty_checkouts = _session_dirty_file_checkouts(variables)
                files_for_dirty_checkout = dirty_checkouts.get(normalized_checkout, [])
                files_for_dirty_checkout.extend(
                    path for path in normalized_paths if path not in files_for_dirty_checkout
                )
                dirty_checkouts[normalized_checkout] = files_for_dirty_checkout
                variables["session_dirty_file_checkouts"] = dirty_checkouts

            if task_id:
                attribute_paths_to_task(
                    variables, task_id, normalized_paths, normalized_checkout, digests, stamp
                )
            elif normalized_checkout is not None:
                record_unclaimed_edits(
                    variables, normalized_checkout, normalized_paths, digests, stamp
                )
            return True, True

        return self._mutate_variables(
            session_id,
            mutate,
            apply_defaults=True,
            keys=(
                "claimed_tasks",
                "task_tool_bindings",
                "task_tool_turn",
                CHECKOUT_MAPS_VARIABLE,
                "session_edited_files",
                "session_dirty_files",
                "session_dirty_file_checkouts",
                "session_unclaimed_edits",
                *TASK_EDIT_LEDGER_KEYS,
            ),
        )

    def release_session_dirty_files(
        self,
        session_id: str,
        repo_relative_paths: list[str],
        *,
        checkout_root: str | None = None,
    ) -> list[str]:
        """Atomically drop paths git reconciled as clean from the session dirty ledger.

        ``checkout_root`` is the checkout whose git reported the paths clean. A
        path stays dirty while any other checkout still records an edit of it,
        and a path recorded only in other checkouts is never released here.
        """
        from gobby.workflows.task_claim_state import (
            normalize_task_checkout_root,
            normalize_task_edited_path,
            release_task_live_edit_starts,
        )

        requested = {
            path
            for value in repo_relative_paths
            if (path := normalize_task_edited_path(value)) is not None
        }
        root = normalize_task_checkout_root(checkout_root)

        def mutate(variables: dict[str, Any]) -> tuple[list[str], bool]:
            stored = variables.get("session_dirty_files", [])
            values = stored if isinstance(stored, list) else []
            dirty_checkouts = _session_dirty_file_checkouts(variables)
            checkouts_changed = False
            if root is not None and root in dirty_checkouts:
                kept = [path for path in dirty_checkouts[root] if path not in requested]
                checkouts_changed = len(kept) != len(dirty_checkouts[root])
                if kept:
                    dirty_checkouts[root] = kept
                else:
                    del dirty_checkouts[root]
            still_dirty_elsewhere = {path for paths in dirty_checkouts.values() for path in paths}
            released: list[str] = []
            remaining: list[str] = []
            for value in values:
                normalized = normalize_task_edited_path(value)
                if normalized is None:
                    continue
                releasable = normalized in requested and normalized not in still_dirty_elsewhere
                bucket = released if releasable else remaining
                if normalized not in bucket:
                    bucket.append(normalized)
            if not released and not checkouts_changed:
                return released, False
            variables["session_dirty_files"] = remaining
            variables["session_dirty_file_checkouts"] = dirty_checkouts
            # Clean dirt ends each task's live interval; task_edited_files keeps
            # the history, so the next edit of the path starts a new interval.
            clean = sorted(requested) if root is not None else released
            for task_id in list(variables.get("task_live_edit_starts", {})):
                release_task_live_edit_starts(variables, task_id, clean, root)
            return released, True

        return self._mutate_variables(
            session_id,
            mutate,
            apply_defaults=True,
            keys=("session_dirty_files", "session_dirty_file_checkouts", "task_live_edit_starts"),
        )
