"""Real Git coverage for deleting landed worktrees after their base disappears."""

from __future__ import annotations

import os
import shutil
import subprocess
from collections.abc import Iterator
from contextlib import contextmanager
from datetime import UTC, datetime
from pathlib import Path
from typing import Any
from unittest.mock import AsyncMock, MagicMock, patch

import pytest

from gobby.agents.cargo_target import checkout_cargo_target_dir
from gobby.mcp_proxy.tools.internal import InternalToolRegistry
from gobby.mcp_proxy.tools.worktrees import create_worktrees_registry
from gobby.storage.worktrees import Worktree
from gobby.worktrees.executor import WorktreeDeleteExecutor
from gobby.worktrees.git import WorktreeGitManager

pytestmark = pytest.mark.integration


@pytest.mark.asyncio
@pytest.mark.parametrize("force", [False, True])
@pytest.mark.parametrize("merged_into", [None, "0.5.0"])
async def test_read_only_directory_preserves_registration_until_retry(
    landed_worktree: tuple[Path, Worktree],
    deletion_registry: tuple[InternalToolRegistry, MagicMock],
    force: bool,
    merged_into: str | None,
) -> None:
    repo, worktree = landed_worktree
    worktree.base_branch = "0.5.0"
    registry, storage = deletion_registry
    path = Path(worktree.worktree_path)
    nested = path / "vendor" / "read-only"
    nested.mkdir(parents=True)
    (nested / "payload").write_text("fixture", encoding="utf-8")
    nested.chmod(0o500)
    try:
        assert not os.access(nested, os.W_OK)
        refused = await registry.call(
            "delete_worktree",
            {"worktree_id": worktree.id, "force": force, "merged_into": merged_into},
        )
        assert refused["success"] is False
        if merged_into is None:
            assert refused["error"] == "worktree_not_removable"
        else:
            assert refused["error_code"] == "worktree_not_removable"
        assert str(nested) in refused["message"]
        assert str(path) in _git(repo, "worktree", "list", "--porcelain")
        assert (path / ".git").is_file()
        storage.delete.assert_not_called()
    finally:
        nested.chmod(0o700)

    removed = await registry.call(
        "delete_worktree",
        {"worktree_id": worktree.id, "force": True, "merged_into": merged_into},
    )
    assert removed["success"] is True
    assert not path.exists()
    assert str(path) not in _git(repo, "worktree", "list", "--porcelain")
    storage.delete.assert_called_once_with(worktree.id)


def _git(repo: Path, *args: str) -> str:
    return subprocess.run(
        ["git", "-c", "core.hooksPath=/dev/null", *args],
        cwd=repo,
        check=True,
        capture_output=True,
        text=True,
        timeout=10,
    ).stdout.strip()


@pytest.fixture
async def landed_worktree(tmp_path: Path) -> tuple[Path, Worktree]:
    repo = tmp_path / "repo"
    repo.mkdir()
    _git(repo, "init", "-b", "main")
    _git(repo, "config", "user.email", "test@example.com")
    _git(repo, "config", "user.name", "Test User")
    _git(repo, "commit", "--allow-empty", "-m", "initial")
    _git(repo, "switch", "-c", "0.5.0")
    parent = tmp_path / "parent"
    child = tmp_path / "child"
    _git(repo, "worktree", "add", "-b", "parent", str(parent))
    _git(parent, "commit", "--allow-empty", "-m", "parent work")
    _git(repo, "worktree", "add", "-b", "child", str(child), "parent")
    _git(child, "commit", "--allow-empty", "-m", "child work")
    _git(repo, "merge", "--no-ff", "child", "-m", "land child")
    _git(repo, "tag", "landed")
    _git(repo, "update-ref", "refs/remotes/origin/0.5.0", "HEAD")
    _git(repo, "symbolic-ref", "refs/heads/child-alias", "refs/heads/child")
    removed = await WorktreeGitManager(repo).delete_worktree(
        parent, delete_branch=True, branch_name="parent", base_branch="0.5.0"
    )
    assert removed.success, removed.message
    now = datetime.now(UTC)
    return repo, Worktree(
        id="worktree-child",
        project_id="11111111-1111-4111-8111-111111110001",
        branch_name="child",
        worktree_path=str(child),
        base_branch="parent",
        status="merged",
        created_at=now,
        updated_at=now,
        task_id=None,
        agent_session_id=None,
    )


@pytest.fixture
def deletion_registry(
    landed_worktree: tuple[Path, Worktree],
) -> Iterator[tuple[InternalToolRegistry, MagicMock]]:
    repo, worktree = landed_worktree
    storage = MagicMock()
    storage.resolve_reference.side_effect = lambda ref: ref
    storage.get.return_value = worktree
    storage.delete.return_value = True

    @contextmanager
    def lock_for_removal(worktree_id: str) -> Iterator[Worktree | None]:
        yield storage.get(worktree_id)

    storage.lock_for_removal.side_effect = lock_for_removal
    executor = WorktreeDeleteExecutor()
    try:
        with patch("gobby.worktrees.deletion.emit_worktree_event"):
            yield (
                create_worktrees_registry(
                    worktree_storage=storage,
                    git_manager=WorktreeGitManager(repo),
                    project_id=worktree.project_id,
                    worktree_delete_executor=executor,
                ),
                storage,
            )
    finally:
        executor.shutdown()
        executor.join()


@pytest.mark.asyncio
@pytest.mark.parametrize("target", ["0.5.0", "refs/heads/0.5.0"])
async def test_delete_with_explicit_landing_target_after_parent_cleanup(
    landed_worktree: tuple[Path, Worktree],
    deletion_registry: tuple[InternalToolRegistry, MagicMock],
    target: str,
) -> None:
    repo, worktree = landed_worktree
    registry, storage = deletion_registry
    delete = registry.get_tool("delete_worktree")
    assert delete is not None
    refused = await delete(worktree_id=worktree.id)
    assert refused["success"] is False
    assert Path(worktree.worktree_path).exists()
    storage.delete.assert_not_called()

    result = await delete(worktree_id=worktree.id, merged_into=target)

    assert result["success"] is True
    assert not Path(worktree.worktree_path).exists()
    assert _git(repo, "branch", "--list", "child", "parent") == ""
    assert "child work" in _git(repo, "log", "0.5.0", "--format=%s")
    storage.delete.assert_called_once_with(worktree.id)


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "target",
    [
        "main",
        "missing",
        "child",
        "refs/heads/child",
        "origin/0.5.0",
        "refs/remotes/origin/0.5.0",
        "refs/tags/landed",
        "0.5.0~0",
        "child-alias",
        "",
    ],
)
async def test_explicit_target_refusal_preserves_worktree_and_record(
    landed_worktree: tuple[Path, Worktree],
    deletion_registry: tuple[InternalToolRegistry, MagicMock],
    target: str,
) -> None:
    repo, worktree = landed_worktree
    registry, storage = deletion_registry
    original_tip = _git(repo, "rev-parse", "refs/heads/child")
    delete = registry.get_tool("delete_worktree")
    assert delete is not None

    result = await delete(worktree_id=worktree.id, merged_into=target)

    assert result["success"] is False
    assert result["error"]
    assert result["error_code"]
    if target == "missing":
        assert result["error_code"] == "merge_target_unresolvable"
        assert "Set merged_into to an existing local branch" in result["error"]
    assert Path(worktree.worktree_path).exists()
    assert _git(repo, "rev-parse", "refs/heads/child") == original_tip
    storage.delete.assert_not_called()


def test_delete_schema_exposes_explicit_local_merge_target(
    deletion_registry: tuple[InternalToolRegistry, MagicMock],
) -> None:
    registry, _ = deletion_registry
    schema = registry.get_schema("delete_worktree")
    assert schema is not None
    assert schema["inputSchema"]["properties"]["merged_into"]["type"] == "string"


@pytest.mark.asyncio
async def test_explicit_target_cannot_delete_a_detached_worktree(
    landed_worktree: tuple[Path, Worktree],
    deletion_registry: tuple[InternalToolRegistry, MagicMock],
) -> None:
    _, worktree = landed_worktree
    registry, storage = deletion_registry
    _git(Path(worktree.worktree_path), "checkout", "--detach")
    worktree.branch_name = None
    delete = registry.get_tool("delete_worktree")
    assert delete is not None

    result = await delete(worktree_id=worktree.id, merged_into="0.5.0")

    assert result["success"] is False
    assert result["error_code"] == "merged_into_requires_source_branch"
    assert Path(worktree.worktree_path).exists()
    storage.delete.assert_not_called()


@pytest.mark.asyncio
@pytest.mark.parametrize("target", ["0.5.0", "refs/heads/0.5.0"])
async def test_missing_detached_checkout_is_removed_only_after_landing_proof(
    landed_worktree: tuple[Path, Worktree],
    deletion_registry: tuple[InternalToolRegistry, MagicMock],
    target: str,
) -> None:
    repo, worktree = landed_worktree
    registry, storage = deletion_registry
    _git(Path(worktree.worktree_path), "checkout", "--detach")
    worktree.branch_name = None
    shutil.rmtree(worktree.worktree_path)
    delete = registry.get_tool("delete_worktree")
    assert delete is not None

    result = await delete(worktree_id=worktree.id, merged_into=target)

    assert result["success"] is True, result
    storage.delete.assert_called_once_with(worktree.id)
    assert worktree.worktree_path not in _git(repo, "worktree", "list", "--porcelain")
    assert _git(repo, "branch", "--list", "child") == "child"


@pytest.mark.asyncio
@pytest.mark.parametrize("target", ["0.5.0"])
async def test_missing_detached_checkout_with_pruned_registration_is_retired(
    landed_worktree: tuple[Path, Worktree],
    deletion_registry: tuple[InternalToolRegistry, MagicMock],
    target: str | None,
) -> None:
    repo, worktree = landed_worktree
    registry, storage = deletion_registry
    _git(Path(worktree.worktree_path), "checkout", "--detach")
    worktree.branch_name = None
    shutil.rmtree(worktree.worktree_path)
    _git(repo, "worktree", "prune")
    delete = registry.get_tool("delete_worktree")
    assert delete is not None

    result = await delete(worktree_id=worktree.id, merged_into=target)

    assert result["success"] is True, result
    storage.delete.assert_called_once_with(worktree.id)
    assert worktree.worktree_path not in _git(repo, "worktree", "list", "--porcelain")
    assert _git(repo, "branch", "--list", "child") == "child"


@pytest.mark.asyncio
@pytest.mark.parametrize("prune_registration", [True, False], ids=["absent", "present"])
async def test_missing_branchless_checkout_with_pruned_registration_is_retired(
    landed_worktree: tuple[Path, Worktree],
    deletion_registry: tuple[InternalToolRegistry, MagicMock],
    prune_registration: bool,
) -> None:
    repo, worktree = landed_worktree
    registry, storage = deletion_registry
    _git(Path(worktree.worktree_path), "checkout", "--detach")
    worktree.branch_name = None
    shutil.rmtree(worktree.worktree_path)
    if prune_registration:
        _git(repo, "worktree", "prune")
    delete = registry.get_tool("delete_worktree")
    assert delete is not None

    result = await delete(worktree_id=worktree.id, merged_into=None)

    assert result["success"] is prune_registration, result
    if prune_registration:
        storage.delete.assert_called_once_with(worktree.id)
    else:
        storage.update.assert_not_called()
        storage.delete.assert_not_called()
        assert worktree.worktree_path in _git(repo, "worktree", "list", "--porcelain")
    assert _git(repo, "branch", "--list", "child") == "child"


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "target", [None, "main", "landed", "origin/0.5.0", "refs/remotes/origin/0.5.0", "child-alias"]
)
async def test_missing_detached_checkout_refuses_unproven_landing_targets(
    landed_worktree: tuple[Path, Worktree],
    deletion_registry: tuple[InternalToolRegistry, MagicMock],
    target: str | None,
) -> None:
    repo, worktree = landed_worktree
    registry, storage = deletion_registry
    _git(Path(worktree.worktree_path), "checkout", "--detach")
    worktree.branch_name = None
    shutil.rmtree(worktree.worktree_path)
    delete = registry.get_tool("delete_worktree")
    assert delete is not None

    result = await delete(worktree_id=worktree.id, merged_into=target)

    assert result["success"] is False
    storage.delete.assert_not_called()
    assert worktree.worktree_path in _git(repo, "worktree", "list", "--porcelain")


@pytest.mark.asyncio
async def test_missing_detached_checkout_preserves_unlanded_commit(
    landed_worktree: tuple[Path, Worktree],
    deletion_registry: tuple[InternalToolRegistry, MagicMock],
) -> None:
    repo, worktree = landed_worktree
    registry, storage = deletion_registry
    checkout = Path(worktree.worktree_path)
    _git(checkout, "checkout", "--detach")
    _git(checkout, "commit", "--allow-empty", "-m", "unlanded detached work")
    unlanded = _git(checkout, "rev-parse", "HEAD")
    worktree.branch_name = None
    shutil.rmtree(checkout)
    delete = registry.get_tool("delete_worktree")
    assert delete is not None

    result = await delete(worktree_id=worktree.id, merged_into="0.5.0")

    assert result["success"] is False
    storage.delete.assert_not_called()
    assert unlanded in _git(repo, "worktree", "list", "--porcelain")


@pytest.mark.asyncio
async def test_missing_detached_checkout_preserves_locked_registration(
    landed_worktree: tuple[Path, Worktree],
    deletion_registry: tuple[InternalToolRegistry, MagicMock],
) -> None:
    repo, worktree = landed_worktree
    registry, storage = deletion_registry
    _git(Path(worktree.worktree_path), "checkout", "--detach")
    _git(repo, "worktree", "lock", worktree.worktree_path)
    worktree.branch_name = None
    shutil.rmtree(worktree.worktree_path)
    delete = registry.get_tool("delete_worktree")
    assert delete is not None

    result = await delete(worktree_id=worktree.id, merged_into="0.5.0")

    assert result["success"] is False
    storage.delete.assert_not_called()
    assert worktree.worktree_path in _git(repo, "worktree", "list", "--porcelain")


@pytest.mark.asyncio
@pytest.mark.parametrize("failure_after_remove", [False, True])
async def test_missing_cleanup_preserves_unrelated_unlanded_registration(
    landed_worktree: tuple[Path, Worktree],
    deletion_registry: tuple[InternalToolRegistry, MagicMock],
    failure_after_remove: bool,
) -> None:
    repo, worktree = landed_worktree
    registry, storage = deletion_registry
    other = repo.parent / "unrelated-detached"
    _git(repo, "worktree", "add", "--detach", str(other), "0.5.0")
    _git(other, "commit", "--allow-empty", "-m", "unlanded unrelated work")
    unlanded = _git(other, "rev-parse", "HEAD")
    admin = Path(_git(other, "rev-parse", "--git-dir"))
    shutil.rmtree(other)
    os.utime(admin / "gitdir", (0, 0))
    worktree.base_branch = "0.5.0"

    def remove_target() -> None:
        _git(repo, "worktree", "remove", worktree.worktree_path)
        _git(repo, "branch", "-d", "child")

    async def failed_after_remove(*_args: object, **_kwargs: object) -> MagicMock:
        remove_target()
        return MagicMock(success=False, error="failure after cleanup")

    if not failure_after_remove:
        remove_target()
    delete = registry.get_tool("delete_worktree")
    assert delete is not None
    with patch.object(WorktreeGitManager, "delete_worktree", new=failed_after_remove):
        result = await delete(worktree_id=worktree.id)

    assert result["success"] is True, result
    storage.delete.assert_called_once_with(worktree.id)
    remaining = _git(repo, "worktree", "list", "--porcelain")
    assert str(other) in remaining
    assert unlanded in remaining
    assert worktree.worktree_path not in remaining


@pytest.mark.asyncio
async def test_empty_scratch_shell_at_a_removed_tree_does_not_block_deletion(
    landed_worktree: tuple[Path, Worktree],
    deletion_registry: tuple[InternalToolRegistry, MagicMock],
) -> None:
    """#25165: a relaunched seat recreated empty scratch dirs at the removed tree's path."""
    repo, worktree = landed_worktree
    registry, storage = deletion_registry
    _git(repo, "worktree", "remove", "--force", worktree.worktree_path)
    path = Path(worktree.worktree_path)
    (path / ".gobby" / "tmp").mkdir(parents=True)
    (path / ".nextest").mkdir()
    delete = registry.get_tool("delete_worktree")
    assert delete is not None

    result = await delete(worktree_id=worktree.id, merged_into="0.5.0")

    assert result["success"] is True, result
    assert not path.exists()
    storage.delete.assert_called_once_with(worktree.id)


@pytest.mark.asyncio
async def test_already_unregistered_missing_checkout_cleans_merged_branch(
    landed_worktree: tuple[Path, Worktree],
    deletion_registry: tuple[InternalToolRegistry, MagicMock],
) -> None:
    repo, worktree = landed_worktree
    registry, storage = deletion_registry
    _git(repo, "branch", "-f", "main", "0.5.0")
    other = repo.parent / "unrelated-detached"
    _git(repo, "worktree", "add", "--detach", str(other), "main")
    _git(other, "commit", "--allow-empty", "-m", "unlanded unrelated work")
    unlanded = _git(other, "rev-parse", "HEAD")
    admin = Path(_git(other, "rev-parse", "--git-dir"))
    shutil.rmtree(other)
    os.utime(admin / "gitdir", (0, 0))
    shutil.rmtree(worktree.worktree_path)
    _git(repo, "worktree", "remove", worktree.worktree_path)
    delete = registry.get_tool("delete_worktree")
    assert delete is not None

    result = await delete(worktree_id=worktree.id, merged_into="main")

    assert result["success"] is True
    assert _git(repo, "branch", "--list", "child") == ""
    storage.delete.assert_called_once_with(worktree.id)
    remaining = _git(repo, "worktree", "list", "--porcelain")
    assert str(other) in remaining
    assert unlanded in remaining


@pytest.mark.asyncio
async def test_missing_checkout_deletion_reaches_cargo_target_cleanup(
    landed_worktree: tuple[Path, Worktree],
    deletion_registry: tuple[InternalToolRegistry, MagicMock],
) -> None:
    repo, worktree = landed_worktree
    registry, storage = deletion_registry
    _git(repo, "branch", "-f", "main", "0.5.0")
    shutil.rmtree(worktree.worktree_path)
    _git(repo, "worktree", "remove", worktree.worktree_path)
    delete = registry.get_tool("delete_worktree")
    assert delete is not None
    cleanup = MagicMock(return_value=None)

    with patch("gobby.worktrees.deletion.cleanup_checkout_cargo_target_dir", cleanup):
        result = await delete(worktree_id=worktree.id, merged_into="main")

    assert result["success"] is True
    cleanup.assert_called_once_with(Path(worktree.worktree_path), worktree.project_id)
    storage.delete.assert_called_once_with(worktree.id)


@pytest.mark.asyncio
async def test_delete_worktree_removes_read_only_cargo_target(
    landed_worktree: tuple[Path, Worktree],
    deletion_registry: tuple[InternalToolRegistry, MagicMock],
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    repo, worktree = landed_worktree
    registry, storage = deletion_registry
    _git(repo, "branch", "-f", "main", "0.5.0")
    checkout = Path(worktree.worktree_path)
    monkeypatch.setattr("gobby.agents.cargo_target.agent_build_root", lambda: tmp_path / "cache")
    target = checkout_cargo_target_dir(checkout, worktree.project_id)
    read_only = target / "sandbox" / "read-only"
    read_only.mkdir(parents=True)
    (read_only / "artifact").touch()
    outside = tmp_path / "outside"
    outside.mkdir(mode=0o555)
    (read_only / "outside").symlink_to(outside, target_is_directory=True)
    read_only.chmod(0o555)
    delete = registry.get_tool("delete_worktree")
    assert delete is not None

    try:
        result = await delete(worktree_id=worktree.id, merged_into="main")

        assert result["success"] is True, result
        assert not target.exists()
        assert outside.stat().st_mode & 0o777 == 0o555
        storage.delete.assert_called_once_with(worktree.id)
    finally:
        if read_only.exists():
            read_only.chmod(0o755)
        outside.chmod(0o755)


@pytest.mark.asyncio
@pytest.mark.parametrize("branch_state", ["merged", "unmerged", "absent"])
async def test_missing_pruned_checkout_preserves_unmerged_branch_without_explicit_target(
    landed_worktree: tuple[Path, Worktree],
    deletion_registry: tuple[InternalToolRegistry, MagicMock],
    branch_state: str,
) -> None:
    repo, worktree = landed_worktree
    registry, storage = deletion_registry
    _git(repo, "branch", "-f", "main", "0.5.0")
    worktree.base_branch = "main"
    if branch_state == "unmerged":
        _git(Path(worktree.worktree_path), "commit", "--allow-empty", "-m", "unlanded child")
    child_head = _git(repo, "rev-parse", "child")
    other = repo.parent / "unrelated-detached"
    _git(repo, "worktree", "add", "--detach", str(other), "main")
    _git(other, "commit", "--allow-empty", "-m", "unlanded unrelated work")
    unrelated_head = _git(other, "rev-parse", "HEAD")
    admin = Path(_git(other, "rev-parse", "--git-dir"))
    shutil.rmtree(other)
    os.utime(admin / "gitdir", (0, 0))
    shutil.rmtree(worktree.worktree_path)
    _git(repo, "worktree", "remove", worktree.worktree_path)
    if branch_state == "absent":
        _git(repo, "branch", "-d", "child")
    delete = registry.get_tool("delete_worktree")
    assert delete is not None

    result = await delete(worktree_id=worktree.id)

    assert result["success"] is (branch_state != "unmerged")
    if branch_state == "unmerged":
        assert result["error"]
        storage.delete.assert_not_called()
        assert _git(repo, "rev-parse", "child") == child_head
    else:
        storage.delete.assert_called_once_with(worktree.id)
        assert _git(repo, "branch", "--list", "child") == ""
    remaining = _git(repo, "worktree", "list", "--porcelain")
    assert str(other) in remaining
    assert unrelated_head in remaining


@pytest.mark.asyncio
@pytest.mark.parametrize("failure_state", ["missing", "unlinked", "force"])
async def test_git_remove_failure_preserves_unrelated_unlanded_registration(
    landed_worktree: tuple[Path, Worktree], failure_state: str
) -> None:
    repo, worktree = landed_worktree
    other = repo.parent / "unrelated-detached"
    _git(repo, "worktree", "add", "--detach", str(other), "0.5.0")
    _git(other, "commit", "--allow-empty", "-m", "unlanded unrelated work")
    unlanded = _git(other, "rev-parse", "HEAD")
    admin = Path(_git(other, "rev-parse", "--git-dir"))
    shutil.rmtree(other)
    os.utime(admin / "gitdir", (0, 0))
    if failure_state == "missing":
        shutil.rmtree(worktree.worktree_path)
    manager = WorktreeGitManager(repo)
    run_git = manager._run_git
    remove_calls = 0

    async def fail_first_remove(args: list[str], **kwargs: Any) -> subprocess.CompletedProcess[str]:
        nonlocal remove_calls
        if args[:2] == ["worktree", "remove"]:
            remove_calls += 1
            if remove_calls == 1:
                if failure_state == "unlinked":
                    shutil.rmtree(worktree.worktree_path)
                return subprocess.CompletedProcess(args, 128, "", "injected removal failure")
        return await run_git(args, **kwargs)

    with patch.object(manager, "_run_git", side_effect=fail_first_remove):
        result = await manager.delete_worktree(
            worktree.worktree_path, force=failure_state == "force"
        )

    assert result.success is (failure_state == "force"), result
    remaining = _git(repo, "worktree", "list", "--porcelain")
    assert str(other) in remaining
    assert unlanded in remaining
    assert (worktree.worktree_path in remaining) is (failure_state != "force")


@pytest.mark.asyncio
@pytest.mark.parametrize("registered_branch", ["main", "old-unmerged", "missing"])
async def test_reused_tree_deletes_actual_landed_branch_and_preserves_registered_branch(
    landed_worktree: tuple[Path, Worktree],
    deletion_registry: tuple[InternalToolRegistry, MagicMock],
    registered_branch: str,
) -> None:
    repo, worktree = landed_worktree
    registry, storage = deletion_registry
    if registered_branch == "old-unmerged":
        _git(repo, "switch", "-c", registered_branch)
        _git(repo, "commit", "--allow-empty", "-m", "unlanded old branch")
        _git(repo, "switch", "0.5.0")
    old_tip = _git(
        repo, "for-each-ref", "--format=%(objectname)", f"refs/heads/{registered_branch}"
    )
    worktree.branch_name = registered_branch
    delete = registry.get_tool("delete_worktree")
    assert delete is not None

    result = await delete(worktree_id=worktree.id, merged_into="0.5.0")

    assert result["success"] is True
    assert not Path(worktree.worktree_path).exists()
    assert _git(repo, "branch", "--list", "child") == ""
    assert (
        _git(repo, "for-each-ref", "--format=%(objectname)", f"refs/heads/{registered_branch}")
        == old_tip
    )
    storage.delete.assert_called_once_with(worktree.id)


@pytest.mark.asyncio
@pytest.mark.parametrize("detached", [False, True])
async def test_stale_merged_registry_branch_cannot_authorize_unlanded_or_detached_tree(
    landed_worktree: tuple[Path, Worktree],
    deletion_registry: tuple[InternalToolRegistry, MagicMock],
    detached: bool,
) -> None:
    repo, worktree = landed_worktree
    registry, storage = deletion_registry
    child = Path(worktree.worktree_path)
    worktree.branch_name = "main"
    if detached:
        _git(child, "checkout", "--detach")
    else:
        _git(child, "commit", "--allow-empty", "-m", "not landed")
    main_tip = _git(repo, "rev-parse", "refs/heads/main")
    child_tip = _git(repo, "rev-parse", "refs/heads/child")
    delete = registry.get_tool("delete_worktree")
    assert delete is not None

    result = await delete(worktree_id=worktree.id, merged_into="0.5.0")

    assert result["success"] is False
    assert child.exists()
    assert _git(repo, "rev-parse", "refs/heads/main") == main_tip
    assert _git(repo, "rev-parse", "refs/heads/child") == child_tip
    storage.delete.assert_not_called()


@pytest.mark.asyncio
async def test_failed_actual_branch_probe_preserves_worktree_without_explicit_merge_target(
    landed_worktree: tuple[Path, Worktree],
) -> None:
    repo, worktree = landed_worktree
    child = Path(worktree.worktree_path)
    with patch("gobby.worktrees.git._lifecycle.get_worktree_status", AsyncMock(return_value=None)):
        result = await WorktreeGitManager(repo).delete_worktree(
            child, delete_branch=True, base_branch="0.5.0"
        )

    assert result.success is False
    assert result.error == "worktree_status_unavailable"
    assert child.exists()
    assert _git(repo, "rev-parse", "refs/heads/child") == _git(child, "rev-parse", "HEAD")


@pytest.mark.asyncio
async def test_explicit_target_requires_git_context(
    landed_worktree: tuple[Path, Worktree],
) -> None:
    _, worktree = landed_worktree
    storage = MagicMock()
    storage.resolve_reference.side_effect = lambda ref: ref
    storage.get.return_value = worktree
    executor = WorktreeDeleteExecutor()
    try:
        registry = create_worktrees_registry(
            worktree_storage=storage,
            git_manager=None,
            project_id=worktree.project_id,
            worktree_delete_executor=executor,
        )
        result = await registry.call(
            "delete_worktree", {"worktree_id": worktree.id, "merged_into": "0.5.0"}
        )
    finally:
        executor.shutdown()
        executor.join()

    assert result["success"] is False
    assert result["error_code"] == "merged_into_requires_git_manager"
    assert Path(worktree.worktree_path).exists()
    storage.delete.assert_not_called()


@pytest.mark.asyncio
async def test_explicit_target_refuses_new_commits_after_landing(
    landed_worktree: tuple[Path, Worktree],
    deletion_registry: tuple[InternalToolRegistry, MagicMock],
) -> None:
    repo, worktree = landed_worktree
    registry, storage = deletion_registry
    _git(Path(worktree.worktree_path), "commit", "--allow-empty", "-m", "not landed")
    delete = registry.get_tool("delete_worktree")
    assert delete is not None

    result = await delete(worktree_id=worktree.id, merged_into="0.5.0")

    assert result["success"] is False
    assert Path(worktree.worktree_path).exists()
    assert _git(repo, "log", "child", "-1", "--format=%s") == "not landed"
    storage.delete.assert_not_called()


@pytest.mark.asyncio
async def test_missing_directory_does_not_hide_failed_explicit_merge_proof(
    landed_worktree: tuple[Path, Worktree],
    deletion_registry: tuple[InternalToolRegistry, MagicMock],
) -> None:
    repo, worktree = landed_worktree
    registry, storage = deletion_registry
    _git(repo, "worktree", "remove", worktree.worktree_path)
    delete = registry.get_tool("delete_worktree")
    assert delete is not None

    result = await delete(worktree_id=worktree.id, merged_into="main")

    assert result["success"] is False
    assert _git(repo, "branch", "--list", "child") == "child"
    storage.delete.assert_not_called()


@pytest.mark.asyncio
async def test_explicit_merge_proof_cannot_be_combined_with_branch_force(
    landed_worktree: tuple[Path, Worktree],
    deletion_registry: tuple[InternalToolRegistry, MagicMock],
) -> None:
    _, worktree = landed_worktree
    registry, storage = deletion_registry
    delete = registry.get_tool("delete_worktree")
    assert delete is not None

    result = await delete(worktree_id=worktree.id, merged_into="main", force_delete_branch=True)

    assert result["success"] is False
    assert Path(worktree.worktree_path).exists()
    storage.delete.assert_not_called()
