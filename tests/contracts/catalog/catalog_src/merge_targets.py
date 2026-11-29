"""In-process merge tool oracle for boundaries the daemon recorder cannot inject."""

from __future__ import annotations

import asyncio
import os
from collections.abc import Mapping
from pathlib import Path
from subprocess import CompletedProcess
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock, patch

from gobby.config.features import MergeResolutionConfig
from gobby.llm.service import LLMService
from gobby.mcp_proxy.tools.merge import create_merge_registry
from gobby.mcp_proxy.tools.merge_resolve_locks import release_resolve_lock, try_acquire_resolve_lock
from gobby.storage.merge_resolutions import MergeResolutionManager
from gobby.utils import spawn
from gobby.worktrees.git import WorktreeGitManager
from gobby.worktrees.merge.resolver import MergeResolver

WORKTREE = "a1100000-4000-4000-8000-000000000001"
RESOLUTION = "a1100000-4000-4000-8000-000000000002"
CONFLICT = "a1100000-4000-4000-8000-000000000003"
FILE = "synthetic.txt"
SOURCE = "synthetic-source"
TARGET = "synthetic-target"
SYNTHETIC_PATH = "/synthetic-checkout"

ARGUMENTS: Mapping[str, dict[str, object]] = {
    "merge_start": {"worktree_id": WORKTREE, "source_branch": SOURCE, "target_branch": TARGET},
    "merge_resolve": {"conflict_id": CONFLICT},
    "merge_apply": {"resolution_id": RESOLUTION},
    "merge_abort": {"resolution_id": RESOLUTION},
    "analyze_merge_landscape": {},
    "predict_conflicts": {"worktree_ids": [WORKTREE]},
    "cherry_pick_into_worktree": {"worktree_id": WORKTREE, "commits": [SOURCE]},
    "merge_subset": {"worktree_id": WORKTREE, "source_branch": SOURCE, "paths": [FILE]},
    "inspect_merge_state": {"worktree_id": WORKTREE},
    "verify_in_worktree": {"worktree_id": WORKTREE, "command": "git status", "final": True},
}


def _git_result(code: int, output: str = "", error: str = "") -> CompletedProcess[str]:
    return CompletedProcess(["git"], code, output, error)


def _worktree_double() -> Mock:
    worktrees = Mock()
    worktrees.resolve_reference.return_value = WORKTREE
    worktrees.get.return_value = SimpleNamespace(
        id=WORKTREE, worktree_path=SYNTHETIC_PATH, branch_name=SOURCE, base_branch=TARGET
    )
    return worktrees


def _storage_double() -> Mock:
    storage = Mock(spec=MergeResolutionManager)
    resolution = SimpleNamespace(
        id=RESOLUTION,
        worktree_id=WORKTREE,
        source_branch=SOURCE,
        target_branch=TARGET,
        status="pending",
    )
    storage.get_resolution.return_value = resolution
    storage.get_resolution_for_merge.return_value = resolution
    storage.list_conflicts.return_value = []
    storage.get_conflict.return_value = SimpleNamespace(
        id=CONFLICT,
        resolution_id=RESOLUTION,
        file_path=FILE,
        ours_content="Synthetic ours",
        theirs_content="Synthetic theirs",
    )
    return storage


async def _malformed_conflict() -> dict[str, object]:
    resolver = MergeResolver()
    git_merge = AsyncMock(
        return_value={"success": False, "conflicts": [{"file": FILE, "hunks": []}]}
    )
    with patch.object(resolver, "_git_merge", git_merge):
        result = await resolver.resolve(SYNTHETIC_PATH, SOURCE, TARGET)
    return {
        "success": result.success,
        "tier": result.tier.value,
        "failure_reason": result.failure_reason,
    }


async def _observe_merge_fault(tool: str, fault: str, llm_service: None) -> dict[str, object]:
    if fault == "malformed_conflict_never_reports_git_auto":
        return await _malformed_conflict()

    arguments = dict(ARGUMENTS[tool])
    storage = _storage_double()
    worktrees = _worktree_double()
    git = Mock(spec=WorktreeGitManager)
    git.repo_path = SYNTHETIC_PATH
    git.run_git_command.return_value = _git_result(0, SOURCE + "\n")
    git.get_unmerged_files.return_value = []
    if fault == "llm_empty_at_resolver":
        service = Mock(spec=LLMService)
        service.call_feature = AsyncMock(return_value=None)
        resolver = MergeResolver(llm_service=service, config=MergeResolutionConfig())
    else:
        resolver = MergeResolver(llm_service=llm_service)
    registry = create_merge_registry(
        merge_storage=storage,
        merge_resolver=resolver,
        git_manager=None if fault == "git_manager_missing" else git,
        worktree_manager=None
        if fault in {"managers_missing", "worktree_manager_missing"}
        else worktrees,
    )
    if fault in {"parallel_start", "parallel_resolve"}:
        lock = await try_acquire_resolve_lock(RESOLUTION)
        if lock is None:
            raise RuntimeError("the synthetic resolution is already locked")
        try:
            return dict(await registry.call(tool, arguments))
        finally:
            release_resolve_lock(RESOLUTION, lock)
    if fault == "storage_error":
        storage.get_resolution_for_merge.side_effect = RuntimeError("Synthetic storage failure")
    if fault == "llm_service_unavailable":
        storage.get_resolution.return_value = None
    if fault == "llm_empty_at_resolver":
        with TemporaryDirectory(prefix="catalog-src-merge-") as checkout:
            (Path(checkout) / FILE).write_text(
                "<<<<<<< HEAD\nSynthetic ours\n=======\nSynthetic theirs\n>>>>>>> INCOMING\n",
                encoding="utf-8",
            )
            worktrees.get.return_value.worktree_path = checkout
            return dict(await registry.call(tool, arguments))
    if fault == "resolver_error":
        storage.get_resolution.return_value = None
        with patch.object(
            resolver,
            "resolve_file",
            AsyncMock(side_effect=RuntimeError("Synthetic resolver failure")),
        ):
            return dict(await registry.call(tool, arguments))
    if fault == "head_lookup_after_commit_failed":
        git.run_git_command.side_effect = [
            _git_result(0),
            _git_result(0, SOURCE + "\n"),
            _git_result(0),
            _git_result(1),
        ]
    if fault == "git_abort_failed":
        git.run_git_command.side_effect = [
            _git_result(0),
            _git_result(1, error="Synthetic abort failure"),
        ]
    if fault == "git_add_failed":
        git.run_git_command.side_effect = [
            _git_result(0),
            _git_result(1, error="Synthetic add failure"),
        ]
    if fault == "status_failed_after_verification":
        git.run_git_command.return_value = _git_result(1, error="Synthetic status failure")
    if tool == "verify_in_worktree":
        process = SimpleNamespace(
            communicate=AsyncMock(return_value=(b"", b"")),
            pid=1,
            returncode=0,
            wait=AsyncMock(return_value=0),
        )
        if fault == "command_timeout":
            arguments["timeout"] = 0
        with (
            patch.object(spawn, "create_session_exec", AsyncMock(return_value=process)),
            patch.object(os, "killpg"),
        ):
            return dict(await registry.call(tool, arguments))
    return dict(await registry.call(tool, arguments))


def observe_merge_fault(tool: str, fault: str, llm_service: None = None) -> dict[str, object]:
    """Run a single tool through its real registry with the named dependency fault."""
    return asyncio.run(_observe_merge_fault(tool, fault, llm_service))
