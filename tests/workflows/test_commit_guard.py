"""Cross-session commit ownership guard tests."""

from __future__ import annotations

import json
import logging
import os
import re
import shlex
import shutil
import subprocess
import time
from collections.abc import Callable, Collection, Iterator, Mapping, Sequence
from dataclasses import dataclass, replace
from datetime import UTC, datetime
from pathlib import Path
from typing import TYPE_CHECKING, Any, cast
from unittest.mock import AsyncMock, MagicMock, patch

import psycopg
import pytest
from psycopg_pool import PoolTimeout

from gobby.hooks._normalization_tools import normalize_tool_fields
from gobby.hooks.event_handlers import EventHandlers
from gobby.hooks.events import HookEvent, HookEventType, SessionSource
from gobby.hooks.session_types import HookSessionManager
from gobby.storage.definitions.agents import AgentDefinitionManager
from gobby.storage.definitions.rules import RuleDefinitionManager
from gobby.storage.definitions.variables import SessionVariableDefaultManager
from gobby.storage.hub.protocol import HubDatabase, Row
from gobby.storage.hub.read_scope import hub_read_scope
from gobby.storage.machines import LocalMachineManager
from gobby.storage.projects import Project
from gobby.storage.session_models import Session
from gobby.storage.session_tasks import SessionTaskManager
from gobby.storage.sessions import SessionManager
from gobby.storage.tasks import LocalTaskManager, Task
from gobby.storage.worktrees import LocalWorktreeManager
from gobby.utils.daemon_git import GitFailed, GitResult, GitTimeout, daemon_git
from gobby.workflows.checkout_fingerprint import file_fingerprint
from gobby.workflows.commit_guard import (
    DirtyEditOwnershipInspectionError,
    _live_path_owners,
    active_owned_dirty_paths,
    foreign_dirty_edit_conflict,
    foreign_owned_dirty_paths,
    foreign_staged_commit_conflict,
)
from gobby.workflows.commit_guard_conflicts import (
    ForeignPathOwner,
    format_dirty_edit_reason,
    format_ref,
)
from gobby.workflows.dirty_edit_grants import record_dirty_path_approval
from gobby.workflows.engine.core import RuleEngine
from gobby.workflows.git_commit_parsing import parse_git_commit_invocations
from gobby.workflows.git_operation_ownership import (
    GitOperationInspectionError,
    operation_identity,
    owned_operation,
)
from gobby.workflows.hooks import WorkflowHookHandler
from gobby.workflows.state_manager import (
    SessionVariableManager,
    _clear_variable_defaults_caches,
)
from gobby.workflows.task_tool_bindings import TaskToolBindings
from gobby.workflows.worktree_shell_attribution import (
    OVERLAPS_VARIABLE,
    begin_structured_edit_calls,
    overlapped_worktree_paths,
)
from tests.fixtures.background_notices import owner_transcript
from tests.fixtures.isolated_checkout import IsolatedCheckoutFactory
from tests.fixtures.postgres import TEST_USER_ID

if TYPE_CHECKING:
    from _collections_abc import dict_items

pytestmark = pytest.mark.unit

RULE_NAME = "synthetic-staged-conflict-observer"
DIRTY_EDIT_RULE_NAME = "synthetic-dirty-conflict-observer"

LOCAL_MACHINE_ID = "21000000-0000-4000-8000-000000000002"


@pytest.mark.asyncio
async def test_rule3_refuses_dirty_first_touch_naming_owner(guard_harness: GuardHarness) -> None:
    h = guard_harness
    (h.repo / "unowned.txt").write_text("external edit\n", encoding="utf-8")
    result = await h.handler._evaluate_rules(h.edit_event("unowned.txt"))
    assert result.decision == "block"
    assert result.reason is not None
    assert "no live session owns it" in result.reason
    variables = SessionVariableManager(h.db)
    variables.merge_variables(
        h.foreign_session.id,
        {
            "session_dirty_files": ["unowned.txt"],
            "session_dirty_file_checkouts": {str(h.repo): ["unowned.txt"]},
            "task_edited_file_checkouts": {h.foreign_task.id: {str(h.repo): ["unowned.txt"]}},
        },
    )
    result = await h.handler._evaluate_rules(h.edit_event("unowned.txt"))
    assert result.decision == "block"
    assert result.reason is not None
    assert h.foreign_session.ref in result.reason
    assert f"task #{h.foreign_task.seq_num}" in result.reason
    variables.merge_variables(h.foreign_session.id, {"claimed_tasks": {}})
    result = await h.handler._evaluate_rules(h.edit_event("unowned.txt"))
    assert result.reason is not None
    assert "no claimed task" in result.reason


@pytest.mark.asyncio
@pytest.mark.parametrize("live", [0, 1, None])
async def test_rule3_names_the_task_holding_the_live_interval(
    guard_harness: GuardHarness, live: int | None
) -> None:
    h = guard_harness
    second = LocalTaskManager(h.db).create_task(
        project_id=h.project.id,
        title="Second foreign task",
        task_type="bug",
        category="code",
        implementation_domain="backend",
        validation_criteria="Second foreign task paths remain isolated.",
        claimed_by_session_id=h.foreign_session.id,
    )
    root = str(h.repo.resolve())
    variables = SessionVariableManager(h.db)
    tasks = (h.foreign_task, second)
    variables.merge_variables(
        h.foreign_session.id,
        {
            "claimed_tasks": {task.id: f"#{task.seq_num}" for task in tasks},
            # Both claims edited foreign.txt; the history alone cannot tell which holds it now.
            "task_edited_file_checkouts": {task.id: {root: ["foreign.txt"]} for task in tasks},
        },
    )
    stored = list(variables.get_variables(h.foreign_session.id)["claimed_tasks"])
    by_order = [next(task for task in tasks if task.id == task_id) for task_id in stored]
    if live is not None:
        variables.merge_variables(
            h.foreign_session.id,
            {"task_live_edit_starts": {by_order[live].id: {root: {"foreign.txt": 1.0}}}},
        )
    (h.repo / "foreign.txt").write_text("foreign dirt\n", encoding="utf-8")
    result = await h.handler._evaluate_rules(h.edit_event("foreign.txt"))
    assert result.decision == "block"
    reason = result.reason or ""
    assert h.foreign_session.ref in reason
    # Without a live interval the first claim in the history scan keeps today's label.
    named, other = (by_order[0], by_order[1]) if live in (0, None) else (by_order[1], by_order[0])
    assert f"task #{named.seq_num}" in reason
    assert f"task #{other.seq_num}" not in reason


def _claim_two_foreign_tasks(h: GuardHarness, *, reclaim: bool) -> tuple[Task, Task]:
    """Claim two tasks for the foreign session; return (earlier, later) by current claim.

    Without reclaim, claim order runs against stored key order. With reclaim, the first
    claimed task is claimed again last, so its current claim is the later one.
    """
    manager = LocalTaskManager(h.db)
    tasks = [
        manager.create_task(
            project_id=h.project.id,
            title=f"Foreign claim {n}",
            task_type="bug",
            category="code",
            implementation_domain="backend",
            validation_criteria="Foreign claim paths remain isolated.",
        )
        for n in (1, 2)
    ]
    variables = SessionVariableManager(h.db)
    variables.merge_variables(
        h.foreign_session.id, {"claimed_tasks": {task.id: f"#{task.seq_num}" for task in tasks}}
    )
    stored = list(variables.get_variables(h.foreign_session.id)["claimed_tasks"])
    # Each selection records a claim; selecting the last stored claim first makes
    # claim order run against key order.
    selections = [stored[1], stored[0], stored[1]] if reclaim else [stored[1], stored[0]]
    for task_id in selections:
        variables.merge_variables(h.foreign_session.id, {"active_task_id": task_id})
    by_id = {task.id: task for task in tasks}
    return by_id[selections[-2]], by_id[selections[-1]]


@pytest.mark.asyncio
@pytest.mark.parametrize("reclaim", [False, True])
@pytest.mark.parametrize("starts", [(1.0, 1.0), (2.0, 1.0), (1.0, 2.0)])
async def test_rule3_names_the_latest_live_start_then_the_later_claim(
    guard_harness: GuardHarness, starts: tuple[float, float], reclaim: bool
) -> None:
    h = guard_harness
    earlier, later = _claim_two_foreign_tasks(h, reclaim=reclaim)
    root = str(h.repo.resolve())
    SessionVariableManager(h.db).merge_variables(
        h.foreign_session.id,
        {
            "task_edited_file_checkouts": {
                task.id: {root: ["foreign.txt"]} for task in (earlier, later)
            },
            "task_live_edit_starts": {
                earlier.id: {root: {"foreign.txt": starts[0]}},
                later.id: {root: {"foreign.txt": starts[1]}},
            },
        },
    )
    (h.repo / "foreign.txt").write_text("foreign dirt\n", encoding="utf-8")
    result = await h.handler._evaluate_rules(h.edit_event("foreign.txt"))
    assert result.decision == "block"
    reason = result.reason or ""
    # The latest live start owns the path; an equal start goes to the later claim.
    named, other = (earlier, later) if starts[0] > starts[1] else (later, earlier)
    assert f"task #{named.seq_num}" in reason
    assert f"task #{other.seq_num}" not in reason


@pytest.mark.asyncio
async def test_rule3_names_live_owner_from_another_project(
    guard_harness: GuardHarness,
    isolated_checkout_factory: IsolatedCheckoutFactory,
) -> None:
    h = guard_harness
    other = isolated_checkout_factory(h.db, "other-owner-project").project
    owner = h.session_manager.register(
        external_id="other-project-owner",
        machine_id=LOCAL_MACHINE_ID,
        source="claude",
        project_id=other.id,
    )
    SessionVariableManager(h.db).merge_variables(
        owner.id,
        {
            "session_dirty_files": ["cross-project.txt"],
            "session_dirty_file_checkouts": {str(h.repo): ["cross-project.txt"]},
        },
    )
    (h.repo / "cross-project.txt").write_text("other session work\n", encoding="utf-8")
    response = await h.handler._evaluate_rules(h.edit_event("cross-project.txt"))
    assert response.decision == "block"
    assert response.reason is not None
    assert owner.ref in response.reason
    assert "cross-project.txt" in response.reason
    assert "no claimed task" in response.reason


@pytest.mark.asyncio
async def test_rule3_allows_owned_and_clean_paths_and_releases_stale_holder(
    guard_harness: GuardHarness,
) -> None:
    h = guard_harness
    (h.repo / "owned.txt").write_text("own dirt\n", encoding="utf-8")
    SessionVariableManager(h.db).merge_variables(
        h.current_session.id, _content_ledger(h, h.current_task, ["owned.txt"])
    )
    with patch("gobby.workflows.commit_guard.task_dirty_paths_async") as status:
        result = await h.handler._evaluate_rules(h.edit_event("owned.txt"))
    assert result.decision == "allow"
    status.assert_not_called()
    result = await h.handler._evaluate_rules(h.edit_event("foreign.txt"))
    assert result.decision == "allow"
    foreign = SessionVariableManager(h.db).get_variables(h.foreign_session.id)
    assert "foreign.txt" not in foreign["session_dirty_files"]
    assert foreign["task_edited_file_checkouts"][h.foreign_task.id][str(h.repo)] == ["foreign.txt"]


@pytest.mark.asyncio
async def test_rule3_checks_write_paths_of_write_kind_calls_only(
    guard_harness: GuardHarness,
) -> None:
    h = guard_harness
    (h.repo / "foreign.txt").write_text("dirty source\n", encoding="utf-8")
    for command in (
        "git add foreign.txt",
        "git restore --staged foreign.txt",
        "git restore -S -- foreign.txt",
        "git switch --detach HEAD",
        "cp foreign.txt clean.txt",
    ):
        result = await h.handler._evaluate_rules(h.event(command))
        assert result.decision == "allow", (command, result.reason)
    with patch(
        "gobby.workflows.commit_guard.task_dirty_paths_async", new=AsyncMock(return_value=None)
    ):
        result = await h.handler._evaluate_rules(h.edit_event("unknown.txt"))
    assert result.decision == "block"
    assert result.reason is not None
    assert "could not verify" in result.reason


@pytest.mark.asyncio
async def test_rule2_blocks_only_other_live_sessions_dirty_paths(
    guard_harness: GuardHarness,
) -> None:
    h = guard_harness
    variables = SessionVariableManager(h.db)
    for path in ("owned.txt", "unowned.txt", "foreign.txt"):
        (h.repo / path).write_text("dirt\n", encoding="utf-8")
        _git(h.repo, "add", path)
    for path in ("owned.txt", "unowned.txt"):
        result = await h.handler._evaluate_rules(h.event(f"git commit --only -m own -- {path}"))
        assert result.decision == "allow"
    variables.merge_variables(h.foreign_session.id, {"claimed_tasks": {}})
    result = await h.handler._evaluate_rules(h.event("git commit -m all"))
    assert result.decision == "block"
    assert result.reason is not None
    assert "rule 2" in result.reason
    assert "no claimed task" in result.reason
    assert "release_task_paths" not in result.reason


@pytest.mark.asyncio
async def test_rule2_own_ledger_read_failure_blocks(guard_harness: GuardHarness) -> None:
    h = guard_harness
    (h.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    _git(h.repo, "add", "--", "foreign.txt")
    original = SessionVariableManager.get_variables

    def read(manager: SessionVariableManager, session_id: str) -> dict[str, Any]:
        if session_id == h.current_session.id:
            raise PoolTimeout("own ledger unavailable")
        return original(manager, session_id)

    with patch.object(SessionVariableManager, "get_variables", read):
        reason = await foreign_staged_commit_conflict(
            h.db,
            h.event("git commit -m x"),
            session_id=h.current_session.id,
            project_id=h.project.id,
            project_path=str(h.repo),
        )
    assert "could not verify staged-path ownership" in reason
    assert "own ledger unavailable" in reason


async def _start_rename_merge(h: GuardHarness) -> None:
    _git(h.repo, "checkout", "-b", "incoming")
    _git(h.repo, "mv", "foreign.txt", "renamed.txt")
    _git(h.repo, "commit", "-m", "rename")
    _git(h.repo, "checkout", "-")
    await _recorded_operation(h, "merge", "--no-ff", "--no-commit", "incoming")


@pytest.mark.asyncio
async def test_rule3_exempts_merge_set_paths_during_merge(guard_harness: GuardHarness) -> None:
    h = guard_harness
    await _start_rename_merge(h)
    for path in ("foreign.txt", "renamed.txt"):
        result = await h.handler._evaluate_rules(h.edit_event(path))
        assert result.decision == "allow"
    (h.repo / "outside.txt").write_text("outside dirt\n", encoding="utf-8")
    result = await h.handler._evaluate_rules(h.edit_event("outside.txt"))
    assert result.decision == "block"
    _git(h.repo, "merge", "--abort")
    (h.repo / "renamed.txt").write_text("after merge dirt\n", encoding="utf-8")
    result = await h.handler._evaluate_rules(h.edit_event("renamed.txt"))
    assert result.decision == "block"


@pytest.mark.asyncio
async def test_rule2_landing_merge_passes_for_merge_set_paths(guard_harness: GuardHarness) -> None:
    h = guard_harness
    await _start_rename_merge(h)
    variables = SessionVariableManager(h.db)
    variables.merge_variables(
        h.foreign_session.id,
        {
            "session_dirty_files": ["foreign.txt", "renamed.txt", "outside.txt"],
            "session_dirty_file_checkouts": {
                str(h.repo): ["foreign.txt", "renamed.txt", "outside.txt"]
            },
        },
    )
    variables.record_edited_files(
        h.foreign_session.id,
        ["foreign.txt", "renamed.txt", "outside.txt"],
        checkout_root=str(h.repo),
        edited_at=0,
    )
    result = await h.handler._evaluate_rules(h.event("git commit -m merge"))
    assert result.decision == "allow"
    (h.repo / "outside.txt").write_text("outside dirt\n", encoding="utf-8")
    _git(h.repo, "add", "outside.txt")
    result = await h.handler._evaluate_rules(h.event("git commit -m merge"))
    assert result.decision == "block"
    assert result.reason is not None
    assert "outside.txt" in result.reason
    assert "renamed.txt" not in result.reason


def _commit_files(repo: Path, message: str, files: Mapping[str, str]) -> None:
    for name, text in files.items():
        (repo / name).write_text(text, encoding="utf-8")
    _git(repo, "add", "--", *files)
    _git(repo, "commit", "-q", "-m", message)


def _git_conflict(repo: Path, *args: str) -> None:
    result = subprocess.run(["git", *args], cwd=repo, capture_output=True, text=True)
    assert result.returncode == 1, result.stderr
    assert _git(repo, "diff", "--name-only", "--diff-filter=U")


async def _recorded_operation(h: GuardHarness, *args: str, conflict: bool = False) -> None:
    variables = SessionVariableManager(h.db)
    variables.record_edited_files(
        h.foreign_session.id, ["foreign.txt"], checkout_root=str(h.repo), edited_at=0
    )
    await variables.begin_git_operation_call(h.current_session.id, "operation", [str(h.repo)])
    if conflict:
        _git_conflict(h.repo, *args)
    else:
        _git(h.repo, *args)
    await SessionVariableManager(h.db).finish_git_operation_call(h.current_session.id, "operation")


async def _stop_at_conflict(h: GuardHarness, operation: str) -> None:
    """Stop `operation` conflicted in conflict.txt after it applied applied.txt."""
    repo = h.repo
    base = _git(repo, "branch", "--show-current")
    _git(repo, "checkout", "-q", "-b", "topic")
    _commit_files(repo, "topic", {"conflict.txt": "topic\n", "applied.txt": "applied\n"})
    if operation == "revert":
        _commit_files(repo, "follow-up", {"conflict.txt": "follow-up\n"})
        await _recorded_operation(h, "revert", "--no-edit", "HEAD~1", conflict=True)
        return
    _git(repo, "checkout", "-q", base)
    _commit_files(repo, "upstream", {"conflict.txt": "upstream\n"})
    if operation == "rebase":
        _git(repo, "checkout", "-q", "topic")
        await _recorded_operation(h, "rebase", base, conflict=True)
    else:
        await _recorded_operation(h, "cherry-pick", "topic", conflict=True)


@pytest.mark.asyncio
@pytest.mark.parametrize("background", [False, True])
async def test_git_operation_reservation_follows_tool_binding_lifetime(
    guard_harness: GuardHarness, background: bool
) -> None:
    h = guard_harness
    manager = SessionVariableManager(h.db)
    bindings = TaskToolBindings(manager, h.current_session.id)
    event = replace(h.event("git merge incoming"), request_id="reserved-operation")
    bindings.start(event)
    manager.record_edited_files(h.current_session.id, ["owned.txt"], checkout_root=str(h.repo))
    manager.snapshot_claimed_shell_edits(h.current_session.id, str(h.repo), "reserved-operation")
    await manager.begin_git_operation_call(
        h.current_session.id, "reserved-operation", [str(h.repo)]
    )
    if background:
        bindings.complete(
            replace(
                event,
                event_type=HookEventType.AFTER_TOOL,
                data={
                    **event.data,
                    "_verification_pending": True,
                    "tool_output": {"session_id": 99},
                },
            )
        )
    bindings.clear_pending("prompt")
    snapshots = manager.get_variables(h.current_session.id).get("claimed_shell_snapshots") or {}
    assert ("reserved-operation" in snapshots) is background
    if background:
        with pytest.raises(ValueError, match="still running"):
            await manager.begin_git_operation_call(h.current_session.id, "retry", [str(h.repo)])
        bindings.clear_pending("session_end")
    await manager.begin_git_operation_call(h.current_session.id, "retry", [str(h.repo)])
    manager.cancel_git_operation_call(h.current_session.id, "retry")
    assert await owned_operation(manager.get_variables(h.current_session.id), str(h.repo)) is None


@pytest.mark.asyncio
async def test_operation_inspection_failure_cannot_reset_a_continuation_start(
    guard_harness: GuardHarness,
) -> None:
    h = guard_harness
    await _start_rename_merge(h)
    manager = SessionVariableManager(h.db)
    original = await owned_operation(manager.get_variables(h.current_session.id), str(h.repo))
    assert original is not None
    failure = GitFailed("failed", ("git", "rev-parse"), 128, "", "inspection unavailable")
    with patch(
        "gobby.workflows.git_operation_ownership.daemon_git.run", AsyncMock(return_value=failure)
    ):
        with pytest.raises(GitOperationInspectionError, match="inspection unavailable"):
            await operation_identity(str(h.repo))
        with pytest.raises(GitOperationInspectionError):
            await manager.begin_git_operation_call(h.current_session.id, "continue", [str(h.repo)])
    assert (
        await owned_operation(manager.get_variables(h.current_session.id), str(h.repo)) == original
    )


@pytest.mark.asyncio
async def test_read_only_continuation_cannot_adopt_unowned_edits(
    guard_harness: GuardHarness,
) -> None:
    h = guard_harness
    await _start_rename_merge(h)
    (h.repo / "renamed.txt").write_text("unrecorded edit after merge\n", encoding="utf-8")
    manager = SessionVariableManager(h.db)
    await manager.begin_git_operation_call(h.current_session.id, "no-op", [str(h.repo)])
    git_result = subprocess.run(["git", "merge", "-h"], cwd=h.repo, capture_output=True, text=True)
    assert git_result.returncode in {0, 129}
    assert "usage: git merge" in git_result.stdout + git_result.stderr
    await manager.finish_git_operation_call(h.current_session.id, "no-op")
    result = await h.handler._evaluate_rules(h.edit_event("renamed.txt"))
    assert result.decision == "block"
    assert result.reason is not None and "renamed.txt" in result.reason


@pytest.mark.asyncio
async def test_operation_marker_from_a_later_unobserved_merge_is_not_owned(
    guard_harness: GuardHarness,
) -> None:
    h = guard_harness
    await _start_rename_merge(h)
    _git(h.repo, "merge", "--abort")
    _git(h.repo, "merge", "--no-ff", "--no-commit", "incoming")
    result = await h.handler._evaluate_rules(h.edit_event("renamed.txt"))
    assert result.decision == "block"


async def test_background_git_call_keeps_its_reservation_until_its_notice_settles_it(
    guard_harness: GuardHarness, tmp_path: Path
) -> None:
    h = guard_harness
    manager = SessionVariableManager(h.db)
    output = str(tmp_path / "bg.output")
    await manager.begin_git_operation_call(h.current_session.id, "bg", [str(h.repo)])
    manager.defer_git_operation_call(h.current_session.id, "bg", output, job_id="bgjob01")
    pending = owner_transcript(
        tmp_path, tool_use_id="bg", job_id="bgjob01", output_path=output, exit_code=None
    )
    await manager.settle_background_git_operations(h.current_session.id, pending)
    with pytest.raises(ValueError, match="still running"):
        await manager.begin_git_operation_call(h.current_session.id, "retry", [str(h.repo)])

    settled = owner_transcript(tmp_path, tool_use_id="bg", job_id="bgjob01", output_path=output)
    await manager.settle_background_git_operations(h.current_session.id, settled)
    assert await manager.begin_git_operation_call(h.current_session.id, "retry", [str(h.repo)])
    manager.cancel_git_operation_call(h.current_session.id, "retry")


@pytest.mark.asyncio
@pytest.mark.parametrize("operation", ["merge", "rebase", "cherry-pick", "revert"])
@pytest.mark.parametrize("rule", ["edit", "commit"])
@pytest.mark.parametrize("current_observation", [False, True])
async def test_operation_does_not_exempt_a_new_foreign_write(
    guard_harness: GuardHarness, operation: str, rule: str, current_observation: bool
) -> None:
    h = guard_harness
    if operation == "merge":
        await _start_rename_merge(h)
        path = "renamed.txt"
    else:
        await _stop_at_conflict(h, operation)
        path = "conflict.txt"
    (h.repo / path).write_text("new foreign work after operation start\n", encoding="utf-8")
    SessionVariableManager(h.db).record_edited_file(
        h.foreign_session.id, path, checkout_root=str(h.repo)
    )
    if current_observation:
        # A delayed local observer can see the same bytes; it cannot erase the foreign write.
        SessionVariableManager(h.db).record_edited_file(
            h.current_session.id, path, checkout_root=str(h.repo)
        )
    if rule == "commit":
        _git(h.repo, "add", path)
        event = h.event("git commit -m resolution")
    else:
        event = h.edit_event(path)
    result = await h.handler._evaluate_rules(event)
    assert result.decision == "block"
    assert result.reason is not None
    assert h.foreign_session.ref in result.reason
    assert path in result.reason


@pytest.mark.asyncio
@pytest.mark.parametrize("operation", ["rebase", "cherry-pick", "revert"])
async def test_rule3_exempts_operation_paths_at_conflict_stop(
    guard_harness: GuardHarness, operation: str
) -> None:
    h = guard_harness
    await _stop_at_conflict(h, operation)
    (h.repo / "outside.txt").write_text("outside dirt\n", encoding="utf-8")
    for path in ("conflict.txt", "applied.txt"):
        result = await h.handler._evaluate_rules(h.edit_event(path))
        assert result.decision == "allow", (path, result.reason)
    for command in (
        "git checkout --ours conflict.txt",
        "git checkout --theirs conflict.txt",
        "git restore --theirs conflict.txt",
    ):
        result = await h.handler._evaluate_rules(h.event(command))
        assert result.decision == "allow", command
    (h.repo / "foreign.txt").write_text("foreign dirt\n", encoding="utf-8")
    for event in (h.edit_event("foreign.txt"), h.event("git checkout --ours foreign.txt")):
        result = await h.handler._evaluate_rules(event)
        assert result.decision == "block"
        assert result.reason is not None
        assert h.foreign_session.ref in result.reason


@pytest.mark.asyncio
@pytest.mark.parametrize("operation", ["rebase", "cherry-pick", "revert"])
async def test_rule3_operation_exemption_ends_on_abort(
    guard_harness: GuardHarness, operation: str
) -> None:
    h = guard_harness
    await _stop_at_conflict(h, operation)
    result = await h.handler._evaluate_rules(h.edit_event("conflict.txt"))
    assert result.decision == "allow"
    _git(h.repo, operation, "--abort")
    (h.repo / "conflict.txt").write_text("after abort dirt\n", encoding="utf-8")
    result = await h.handler._evaluate_rules(h.edit_event("conflict.txt"))
    assert result.decision == "block"
    assert result.reason is not None
    assert "no live session owns it" in result.reason


@pytest.mark.asyncio
async def test_rule3_rebase_exemption_ends_on_continue_despite_stale_rebase_head(
    guard_harness: GuardHarness,
) -> None:
    h = guard_harness
    await _stop_at_conflict(h, "rebase")
    (h.repo / "conflict.txt").write_text("resolved\n", encoding="utf-8")
    _git(h.repo, "add", "conflict.txt")
    _git(h.repo, "-c", "core.editor=true", "rebase", "--continue")
    assert _git(h.repo, "rev-parse", "-q", "--verify", "REBASE_HEAD")
    (h.repo / "conflict.txt").write_text("after rebase dirt\n", encoding="utf-8")
    result = await h.handler._evaluate_rules(h.edit_event("conflict.txt"))
    assert result.decision == "block"
    assert result.reason is not None
    assert "no live session owns it" in result.reason


@pytest.mark.asyncio
async def test_rule3_exempts_rename_followed_cherry_pick_conflict(
    guard_harness: GuardHarness,
) -> None:
    h = guard_harness
    lines = [f"line {number}\n" for number in range(20)]
    _commit_files(h.repo, "story", {"story.txt": "".join(lines)})
    base = _git(h.repo, "branch", "--show-current")
    _git(h.repo, "checkout", "-q", "-b", "topic")
    _commit_files(h.repo, "edit", {"story.txt": "".join([*lines[:5], "topic\n", *lines[6:]])})
    _git(h.repo, "checkout", "-q", base)
    _git(h.repo, "mv", "story.txt", "moved.txt")
    _commit_files(h.repo, "move", {"moved.txt": "".join([*lines[:5], "upstream\n", *lines[6:]])})
    await _recorded_operation(h, "cherry-pick", "topic", conflict=True)
    assert _git(h.repo, "diff-tree", "--no-commit-id", "--name-only", "-r", "topic") == "story.txt"
    assert _git(h.repo, "diff", "--name-only", "--diff-filter=U") == "moved.txt"
    result = await h.handler._evaluate_rules(h.edit_event("moved.txt"))
    assert result.decision == "allow"


@pytest.mark.asyncio
async def test_rule3_merge_exemption_excludes_paths_only_head_changed(
    guard_harness: GuardHarness,
) -> None:
    h = guard_harness
    base = _git(h.repo, "branch", "--show-current")
    _git(h.repo, "checkout", "-q", "-b", "incoming")
    _commit_files(h.repo, "incoming", {"incoming.txt": "incoming\n"})
    _git(h.repo, "checkout", "-q", base)
    _commit_files(h.repo, "head only", {"foreign.txt": "head foreign\n"})
    await _recorded_operation(h, "merge", "-q", "--no-ff", "--no-commit", "incoming")
    assert "foreign.txt" in _git(h.repo, "diff", "--name-only", "HEAD", "MERGE_HEAD")
    result = await h.handler._evaluate_rules(h.edit_event("incoming.txt"))
    assert result.decision == "allow"
    (h.repo / "foreign.txt").write_text("foreign dirt\n", encoding="utf-8")
    result = await h.handler._evaluate_rules(h.edit_event("foreign.txt"))
    assert result.decision == "block"
    assert result.reason is not None
    assert h.foreign_session.ref in result.reason


@pytest.mark.asyncio
async def test_unrelated_history_merge_exempts_everything_it_brings(
    guard_harness: GuardHarness,
) -> None:
    h = guard_harness
    base = _git(h.repo, "branch", "--show-current")
    _git(h.repo, "switch", "-q", "--orphan", "unrelated")
    _commit_files(h.repo, "unrelated", {"conflict.txt": "theirs\n", "brought.txt": "brought\n"})
    _git(h.repo, "switch", "-q", base)
    _commit_files(h.repo, "ours", {"conflict.txt": "ours\n"})
    await _recorded_operation(
        h, "merge", "--allow-unrelated-histories", "--no-edit", "unrelated", conflict=True
    )
    for path in ("conflict.txt", "brought.txt"):
        result = await h.handler._evaluate_rules(h.edit_event(path))
        assert result.decision == "allow", path
    (h.repo / "foreign.txt").write_text("foreign dirt\n", encoding="utf-8")
    result = await h.handler._evaluate_rules(h.edit_event("foreign.txt"))
    assert result.decision == "block"
    assert result.reason is not None
    assert h.foreign_session.ref in result.reason
    ledger = ["conflict.txt", "brought.txt"]
    SessionVariableManager(h.db).merge_variables(
        h.foreign_session.id,
        {"session_dirty_files": ledger, "session_dirty_file_checkouts": {str(h.repo): ledger}},
    )
    SessionVariableManager(h.db).record_edited_files(
        h.foreign_session.id, ledger, checkout_root=str(h.repo), edited_at=0
    )
    (h.repo / "conflict.txt").write_text("resolved\n", encoding="utf-8")
    SessionVariableManager(h.db).record_edited_file(
        h.current_session.id, "conflict.txt", checkout_root=str(h.repo)
    )
    _git(h.repo, "add", "conflict.txt")
    result = await h.handler._evaluate_rules(h.event("git commit -m merge"))
    assert result.decision == "allow"


@pytest.mark.asyncio
@pytest.mark.parametrize("failure", ["exit-128", "timeout"])
async def test_merge_base_failure_fails_closed(guard_harness: GuardHarness, failure: str) -> None:
    h = guard_harness
    base = _git(h.repo, "branch", "--show-current")
    _git(h.repo, "switch", "-q", "-c", "incoming")
    _commit_files(h.repo, "theirs", {"conflict.txt": "theirs\n"})
    _git(h.repo, "switch", "-q", base)
    _commit_files(h.repo, "ours", {"conflict.txt": "ours\n"})
    await _recorded_operation(h, "merge", "--no-edit", "incoming", conflict=True)
    (h.repo / "outside.txt").write_text("outside dirt\n", encoding="utf-8")
    real_run = daemon_git.run
    faked: list[tuple[str, ...]] = []

    async def git_run(args: Sequence[str], **kwargs: Any) -> GitResult:
        argv = ("git", *args)
        if list(args[-3:]) != ["merge-base", "HEAD", "MERGE_HEAD"]:
            return await real_run(args, **kwargs)
        faked.append(argv)
        if failure == "timeout":
            return GitTimeout("timeout", argv, 10.0)
        return GitFailed("failed", argv, 128, "", "fatal: injected merge-base failure")

    with patch.object(daemon_git, "run", side_effect=git_run):
        result = await h.handler._evaluate_rules(h.edit_event("outside.txt"))

    assert faked
    assert result.decision == "block"
    assert result.reason is not None
    assert "git merge-base failed" in result.reason


@pytest.mark.asyncio
async def test_rule2_concluding_cherry_pick_passes_for_its_paths(
    guard_harness: GuardHarness,
) -> None:
    h = guard_harness
    await _stop_at_conflict(h, "cherry-pick")
    ledger = ["conflict.txt", "applied.txt", "outside.txt"]
    SessionVariableManager(h.db).merge_variables(
        h.foreign_session.id,
        {"session_dirty_files": ledger, "session_dirty_file_checkouts": {str(h.repo): ledger}},
    )
    SessionVariableManager(h.db).record_edited_files(
        h.foreign_session.id,
        ledger,
        checkout_root=str(h.repo),
        edited_at=0,
    )
    (h.repo / "conflict.txt").write_text("resolved\n", encoding="utf-8")
    SessionVariableManager(h.db).record_edited_file(
        h.current_session.id, "conflict.txt", checkout_root=str(h.repo)
    )
    _git(h.repo, "add", "conflict.txt")
    result = await h.handler._evaluate_rules(h.event("git commit -m pick"))
    assert result.decision == "allow"
    (h.repo / "outside.txt").write_text("outside dirt\n", encoding="utf-8")
    _git(h.repo, "add", "outside.txt")
    result = await h.handler._evaluate_rules(h.event("git commit -m pick"))
    assert result.decision == "block"
    assert result.reason is not None
    assert "outside.txt" in result.reason
    assert "conflict.txt" not in result.reason


@pytest.mark.asyncio
async def test_rule3_resolves_relative_paths_at_tool_workdir(
    guard_harness: GuardHarness, tmp_path: Path
) -> None:
    from tests.fixtures.isolated_checkout import write_project_marker

    h = guard_harness
    other = tmp_path / "other"
    _git(h.repo, "worktree", "add", "-b", "other", str(other))
    write_project_marker(other, project_id=h.project.id, name=h.project.name)
    (other / "p.py").write_text("other dirt\n", encoding="utf-8")
    result = await h.handler._evaluate_rules(h.edit_event("p.py", cwd=h.repo, workdir=other))
    assert result.decision == "block"
    (other / "p.py").unlink()
    (h.repo / "p.py").write_text("main dirt\n", encoding="utf-8")
    result = await h.handler._evaluate_rules(h.edit_event("p.py", cwd=h.repo, workdir=other))
    assert result.decision == "allow"


@pytest.mark.asyncio
async def test_rule3_allows_writes_under_project_marker_without_git(
    guard_harness: GuardHarness, tmp_path: Path
) -> None:
    from tests.fixtures.isolated_checkout import write_project_marker

    h = guard_harness
    # A git-archive export in a scratchpad carries the project marker but no .git.
    export = tmp_path / "scratchpad" / "export"
    export.mkdir(parents=True)
    write_project_marker(export, project_id=h.project.id, name=h.project.name)
    (export / "a.txt").write_text("exported\n", encoding="utf-8")
    for event in (
        h.event(f"mkdir -p {shlex.quote(str(export))}"),
        h.event(f"touch {shlex.quote(str(export / 'a.txt'))}"),
        h.edit_event(str(export / "a.txt")),
    ):
        result = await h.handler._evaluate_rules(event)
        assert result.decision == "allow", result.reason


@pytest.mark.asyncio
@pytest.mark.parametrize("checkout", ["clone", "worktree"])
async def test_rule3_judges_nested_checkout_under_project_marker_without_git(
    guard_harness: GuardHarness, tmp_path: Path, checkout: str
) -> None:
    from tests.fixtures.isolated_checkout import write_project_marker

    h = guard_harness
    export = tmp_path / "scratchpad" / "export"
    export.mkdir(parents=True)
    write_project_marker(export, project_id=h.project.id, name=h.project.name)
    # The nested checkout carries no marker; its writes are judged by its own Git status.
    nested = export / "nested"
    if checkout == "clone":
        _git(tmp_path, "clone", "-q", str(h.repo), str(nested))
    else:
        _git(h.repo, "worktree", "add", "-q", "--detach", str(nested))
    (nested / "foreign.txt").write_text("nested dirt\n", encoding="utf-8")
    root = str(nested.resolve())
    SessionVariableManager(h.db).merge_variables(
        h.foreign_session.id,
        {
            "session_dirty_files": ["foreign.txt"],
            "session_dirty_file_checkouts": {root: ["foreign.txt"]},
            "task_edited_file_checkouts": {h.foreign_task.id: {root: ["foreign.txt"]}},
        },
    )
    for event in (
        h.event(f"touch {shlex.quote(str(nested / 'fresh.txt'))}"),
        h.edit_event(str(nested / "fresh.txt")),
    ):
        result = await h.handler._evaluate_rules(event)
        assert result.decision == "allow", result.reason
    for event in (
        h.event(f"touch {shlex.quote(str(nested / 'foreign.txt'))}"),
        h.edit_event(str(nested / "foreign.txt")),
    ):
        result = await h.handler._evaluate_rules(event)
        assert result.decision == "block"
        assert h.foreign_session.ref in (result.reason or "")
        assert f"task #{h.foreign_task.seq_num}" in (result.reason or "")
    # A directory write spanning the nested checkout has no Git status at the export root.
    result = await h.handler._evaluate_rules(h.event(f"mkdir -p {shlex.quote(str(export))}"))
    assert result.decision == "block"
    assert "Retry once the repository is responsive" in (result.reason or "")


@pytest.mark.asyncio
async def test_rule3_refuses_directory_write_over_unreadable_subdirectory(
    guard_harness: GuardHarness, tmp_path: Path
) -> None:
    from tests.fixtures.isolated_checkout import write_project_marker

    h = guard_harness
    export = tmp_path / "scratchpad" / "export"
    hidden = export / "hidden"
    hidden.mkdir(parents=True)
    write_project_marker(export, project_id=h.project.id, name=h.project.name)
    # An unreadable subdirectory could hide a nested checkout.
    hidden.chmod(0)
    try:
        if os.access(hidden, os.R_OK):
            pytest.skip("this user reads directories regardless of their mode")
        result = await h.handler._evaluate_rules(h.event(f"mkdir -p {shlex.quote(str(export))}"))
    finally:
        hidden.chmod(0o755)
    assert result.decision == "block"
    assert "Retry once the repository is responsive" in (result.reason or "")


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "operation",
    [
        "restore -- .",
        "checkout -- .",
        "checkout -f",
        "checkout --force HEAD",
        "switch -f --detach HEAD",
        "switch --force --detach HEAD",
        "switch --discard-changes --detach HEAD",
        "restore -S --workt -- foreign.txt",
        "restore -S --w -- foreign.txt",
        "switch --discard --detach HEAD",
        "checkout --for HEAD",
        "checkout --forc HEAD",
        "restore -S --gobby-unproven -- foreign.txt",
        "switch --gobby-unproven --detach HEAD",
        "checkout --gobby-unproven HEAD",
    ],
)
@pytest.mark.parametrize("nested", [False, True])
@pytest.mark.parametrize("owner", ["foreign", "unowned", "requester", "clean"])
async def test_rule3_root_writes_check_dirty_descendants(
    guard_harness: GuardHarness, operation: str, nested: bool, owner: str
) -> None:
    from gobby.workflows.task_claim_state import resolve_edit_pair

    h = guard_harness
    _git(h.repo, "add", ".gobby/project.json")
    _git(h.repo, "commit", "-m", "project marker")
    root = h.repo
    if nested:
        root = h.repo / "nested-checkout"
        _git(h.repo, "worktree", "add", "--detach", str(root), "HEAD")
    variables = SessionVariableManager(h.db)
    for session, path in ((h.current_session, "owned.txt"), (h.foreign_session, "foreign.txt")):
        variables.merge_variables(
            session.id,
            {"session_dirty_file_checkouts": {str(root): [path]}},
        )
    path = "owned.txt" if owner == "requester" else "foreign.txt"
    if owner == "unowned":
        path = "unowned.txt"
        (root / path).write_text("base\n", encoding="utf-8")
        _git(root, "add", path)
        _git(root, "commit", "-m", "unowned base")
    if owner != "clean":
        (root / path).write_text("dirty descendant\n", encoding="utf-8")
    if owner in {"requester", "foreign"}:
        session, task = (
            (h.current_session, h.current_task)
            if owner == "requester"
            else (h.foreign_session, h.foreign_task)
        )
        variables.merge_variables(session.id, _content_ledger(h, task, [path], root=root))
    assert resolve_edit_pair(
        str(root),
        str(root),
        project_id=h.project.id,
        db=h.db,
        variables=variables.get_variables(h.current_session.id),
    ) == (str(root), ".")
    event = h.event(f"git {operation}", checkout=root)
    response = await h.handler._evaluate_rules(event)
    assert event.data["canonical_tool_kind"] == "write"
    assert event.data["canonical_file_paths"] == [str(root)]
    assert event.data.get("canonical_write_file_paths", [str(root)]) == [str(root)]
    assert response.decision == ("block" if owner in {"foreign", "unowned"} else "allow"), (
        response.reason
    )
    if owner in {"foreign", "unowned"}:
        assert path in (response.reason or "")
        expected = h.foreign_session.ref if owner == "foreign" else "no live session owns it"
        assert expected in (response.reason or "")
    if owner == "clean":
        foreign_variables = variables.get_variables(h.foreign_session.id)
        assert "foreign.txt" not in foreign_variables["session_dirty_files"]
        assert foreign_variables["task_edited_files"][h.foreign_task.id] == ["foreign.txt"]


@pytest.mark.asyncio
async def test_rule3_directory_write_allows_requester_owned_child(
    guard_harness: GuardHarness,
) -> None:
    h = guard_harness
    (h.repo / "sub").mkdir()
    (h.repo / "sub/owned.txt").write_text("base\n", encoding="utf-8")
    _git(h.repo, "add", "sub/owned.txt")
    _git(h.repo, "commit", "-m", "owned subdirectory base")
    (h.repo / "sub/owned.txt").write_text("requester dirt\n", encoding="utf-8")
    unrelated = h.repo / "unrelated.txt"
    unrelated.write_text("other owned work\n", encoding="utf-8")
    recorded = ["sub/owned.txt", "unrelated.txt"]
    SessionVariableManager(h.db).merge_variables(
        h.current_session.id,
        {
            "session_dirty_files": recorded,
            "session_dirty_file_checkouts": {str(h.repo): recorded},
            **_content_ledger(h, h.current_task, recorded),
        },
    )
    with patch(
        "gobby.workflows.dirty_edit_grants.file_fingerprint", wraps=file_fingerprint
    ) as digest:
        response = await h.handler._evaluate_rules(h.event("git restore -- sub"))
    assert response.decision == "allow", response.reason
    assert {call.args[0] for call in digest.call_args_list} == {h.repo / "sub/owned.txt"}


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "options",
    [
        "-sSTABLE -- foreign.txt",
        "-s STABLE -- foreign.txt",
        "--source=STABLE -- foreign.txt",
        "--source STABLE -- foreign.txt",
        "--pathspec-from-file -S",
        "--pathspec-from-file=-S",
        "-S --worktree -- foreign.txt",
    ],
)
async def test_rule3_restore_option_values_do_not_disable_write_guard(
    guard_harness: GuardHarness, options: str
) -> None:
    h = guard_harness
    _git(h.repo, "branch", "STABLE")
    (h.repo / "-S").write_text("foreign.txt\n", encoding="utf-8")
    _git(h.repo, "add", "--", "-S", ".gobby/project.json")
    _git(h.repo, "commit", "-m", "pathspec input")
    (h.repo / "foreign.txt").write_text("foreign dirt\n", encoding="utf-8")
    event = h.event(f"git restore {options}")
    response = await h.handler._evaluate_rules(event)
    assert event.data["canonical_tool_kind"] == "write"
    assert response.decision == "block"
    assert "foreign.txt" in (response.reason or "")
    assert h.foreign_session.ref in (response.reason or "")


@pytest.fixture(autouse=True)
def _local_machine_identity() -> Iterator[None]:
    with patch("gobby.utils.machine_id._cached_machine_id", LOCAL_MACHINE_ID):
        yield


def test_format_ref_preserves_full_uuid_fallback() -> None:
    task_id = "12345678-1234-5678-9abc-123456789abc"

    assert format_ref(None, task_id) == task_id


def _git(repo: Path, *args: str, env: Mapping[str, str] | None = None) -> str:
    result = subprocess.run(
        ["git", *args],
        cwd=repo,
        check=True,
        capture_output=True,
        text=True,
        env={**os.environ, **env} if env else None,
    )
    return result.stdout.strip()


def _blob_hash(path: Path) -> str | None:
    """Return git's blob hash of a file as stored in the ledger, or None when it is absent."""
    if not path.exists():
        return None
    return _git(path.parent, "hash-object", "--no-filters", "--", path.name)


def _content_ledger(
    h: GuardHarness, task: Task, paths: Sequence[str], *, root: Path | None = None
) -> dict[str, Any]:
    """Return the hash ledger a Gobby edit by ``task`` leaves for ``paths`` at their current content.

    Call it after the test writes the content, as the edit hook records after the write.
    """
    checkout = h.repo if root is None else root
    fingerprints = {path: _blob_hash(checkout / path) for path in paths}
    return {"task_edited_checkout_hashes": {task.id: {str(checkout): fingerprints}}}


@pytest.fixture
def repo(throwaway_repo: Path) -> Path:
    _git(throwaway_repo, "config", "user.email", "tests@gobby.local")
    _git(throwaway_repo, "config", "user.name", "Gobby Tests")
    (throwaway_repo / "owned.txt").write_text("base owned\n", encoding="utf-8")
    (throwaway_repo / "foreign.txt").write_text("base foreign\n", encoding="utf-8")
    _git(throwaway_repo, "add", "--", "owned.txt", "foreign.txt")
    _git(throwaway_repo, "commit", "-q", "-m", "base")
    return throwaway_repo


@dataclass(frozen=True)
class GuardHarness:
    db: HubDatabase
    handler: WorkflowHookHandler
    session_manager: SessionManager
    project: Project
    current_session: Session
    foreign_session: Session
    current_task: Task
    foreign_task: Task
    repo: Path

    def event(
        self,
        command: str,
        *,
        session: Session | None = None,
        checkout: Path | None = None,
        workdir: Path | None = None,
        source: SessionSource | None = None,
    ) -> HookEvent:
        selected_session = session or self.current_session
        selected_checkout = checkout or self.repo
        selected_source = source or (
            SessionSource.CODEX
            if selected_session.id == self.current_session.id
            else SessionSource.CLAUDE
        )
        if source is SessionSource.CLAUDE:
            tool_name, tool_input = "Bash", {"command": command}
        else:
            tool_name, tool_input = "functions.exec_command", {"cmd": command}
        if workdir is not None:
            tool_input["workdir"] = str(workdir)
        return HookEvent(
            event_type=HookEventType.BEFORE_TOOL,
            session_id=selected_session.external_id,
            source=selected_source,
            timestamp=datetime.now(UTC),
            cwd=str(selected_checkout),
            project_id=self.project.id,
            data={
                "tool_name": tool_name,
                "tool_input": tool_input,
            },
            metadata={
                "_platform_session_id": selected_session.id,
                "project_path": str(selected_checkout),
            },
        )

    def edit_event(
        self,
        file_path: str,
        *,
        checkout: Path | None = None,
        cwd: Path | None = None,
        workdir: Path | None = None,
    ) -> HookEvent:
        selected_checkout = checkout or self.repo
        tool_input = {"file_path": file_path}
        if workdir is not None:
            tool_input["workdir"] = str(workdir)
        return HookEvent(
            event_type=HookEventType.BEFORE_TOOL,
            session_id=self.current_session.external_id,
            source=SessionSource.CODEX,
            timestamp=datetime.now(UTC),
            cwd=str(cwd or selected_checkout),
            project_id=self.project.id,
            data={
                "tool_name": "Edit",
                "tool_input": tool_input,
            },
            metadata={
                "_platform_session_id": self.current_session.id,
                "project_path": str(selected_checkout),
            },
        )

    def foreign_close_event(self) -> HookEvent:
        return HookEvent(
            event_type=HookEventType.BEFORE_TOOL,
            session_id=self.foreign_session.external_id,
            source=SessionSource.CLAUDE,
            timestamp=datetime.now(UTC),
            cwd=str(self.repo),
            project_id=self.project.id,
            data={
                "tool_name": "mcp__gobby__call_tool",
                "tool_input": {
                    "server_name": "gobby-tasks",
                    "tool_name": "close_task",
                    "arguments": {
                        "task_id": f"#{self.foreign_task.seq_num}",
                        "commit_sha": "abc123",
                        "preview": True,
                    },
                },
            },
            metadata={
                "_platform_session_id": self.foreign_session.id,
                "project_path": str(self.repo),
            },
        )


@pytest.fixture
def guard_harness(
    isolated_checkout_factory: IsolatedCheckoutFactory, temp_db: HubDatabase, repo: Path
) -> GuardHarness:
    project = isolated_checkout_factory(temp_db, "commit-guard-test", root=repo).project
    session_manager = SessionManager(temp_db)
    current_session = session_manager.register(
        external_id="current-external",
        machine_id="21000000-0000-4000-8000-000000000002",
        source="codex",
        project_id=project.id,
    )
    foreign_session = session_manager.register(
        external_id="foreign-external",
        machine_id="21000000-0000-4000-8000-000000000002",
        source="claude",
        project_id=project.id,
    )

    task_manager = LocalTaskManager(temp_db)
    current_task = task_manager.create_task(
        project_id=project.id,
        title="Current task",
        task_type="bug",
        category="code",
        implementation_domain="backend",
        validation_criteria="Current task paths commit.",
        claimed_by_session_id=current_session.id,
    )
    foreign_task = task_manager.create_task(
        project_id=project.id,
        title="Foreign task",
        task_type="bug",
        category="code",
        implementation_domain="backend",
        validation_criteria="Foreign task paths remain isolated.",
        claimed_by_session_id=foreign_session.id,
    )

    variables = SessionVariableManager(temp_db)
    variables.merge_variables(
        current_session.id,
        {
            "claimed_tasks": {current_task.id: f"#{current_task.seq_num}"},
            "active_task_id": current_task.id,
            "task_edited_files": {current_task.id: ["owned.txt"]},
            "task_edited_file_checkouts": {
                current_task.id: {str(repo): ["owned.txt"]},
            },
            "session_dirty_files": ["owned.txt"],
            "session_dirty_file_checkouts": {str(repo): ["owned.txt"]},
        },
    )
    variables.merge_variables(
        foreign_session.id,
        {
            "require_commit_before_status": True,
            "loaded_skills": ["tasks"],
            "task_claimed": True,
            "claimed_tasks": {foreign_task.id: f"#{foreign_task.seq_num}"},
            "active_task_id": foreign_task.id,
            "task_edited_files": {foreign_task.id: ["foreign.txt"]},
            "task_edited_file_checkouts": {
                foreign_task.id: {str(repo): ["foreign.txt"]},
            },
            "task_has_commits": True,
            "session_dirty_files": ["foreign.txt"],
            "session_dirty_file_checkouts": {str(repo): ["foreign.txt"]},
        },
    )

    for name, fact in (
        (RULE_NAME, "foreign_staged_commit_conflict"),
        (DIRTY_EDIT_RULE_NAME, "foreign_dirty_edit_conflict"),
    ):
        RuleDefinitionManager(temp_db).create(
            name,
            {
                "event": "before_tool",
                "when": fact,
                "effects": [{"type": "block", "reason": "{{ " + fact + " }}"}],
            },
            tags=["default"],
        )

    engine = RuleEngine(temp_db, task_manager=task_manager)
    handler = WorkflowHookHandler(
        rule_engine=engine,
        task_manager=task_manager,
        session_manager=session_manager,
    )
    return GuardHarness(
        db=temp_db,
        handler=handler,
        session_manager=session_manager,
        project=project,
        current_session=current_session,
        foreign_session=foreign_session,
        current_task=current_task,
        foreign_task=foreign_task,
        repo=repo,
    )


def test_active_owner_lookup_includes_the_current_session(guard_harness: GuardHarness) -> None:
    paths = {"owned.txt", "foreign.txt"}

    foreign_only = foreign_owned_dirty_paths(
        guard_harness.db,
        session_id=guard_harness.current_session.id,
        project_id=guard_harness.project.id,
        checkout_root=str(guard_harness.repo),
        paths=paths,
    )
    all_active = active_owned_dirty_paths(
        guard_harness.db,
        project_id=guard_harness.project.id,
        checkout_root=str(guard_harness.repo),
        paths=paths,
    )

    assert set(foreign_only) == {"foreign.txt"}
    assert set(all_active) == paths
    assert all_active["owned.txt"][0].session_ref == guard_harness.current_session.ref


@pytest.mark.asyncio
async def test_dirty_foreign_edit_blocks_with_recovery_guidance(
    guard_harness: GuardHarness,
) -> None:
    (guard_harness.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")

    response = await guard_harness.handler._evaluate_rules(guard_harness.edit_event("foreign.txt"))

    assert response.decision == "block"
    assert response.reason is not None
    assert "foreign.txt" in response.reason
    assert guard_harness.foreign_session.ref in response.reason
    assert f"#{guard_harness.foreign_task.seq_num}" in response.reason
    assert "gobby-agents:send_message" in response.reason
    assert "Ask each owner" in response.reason
    assert "approve-dirty-paths" not in response.reason


def _record_claimant_edit(h: GuardHarness, path: str, *, edited_at: float | None = None) -> None:
    """Record a Gobby edit of ``path`` by the claimant, as the edit hook does after the write."""
    SessionVariableManager(h.db).record_edited_files(
        h.current_session.id, [path], checkout_root=str(h.repo), edited_at=edited_at
    )


@pytest.mark.asyncio
async def test_same_second_gobby_edit_after_commit_stays_owned(guard_harness: GuardHarness) -> None:
    """A Gobby edit in the commit's own second is still the claimant's dirt (#25161)."""
    h = guard_harness
    (h.repo / "orphan.txt").write_text("team's own earlier edit\n", encoding="utf-8")
    _record_claimant_edit(h, "orphan.txt")
    _commit_files(h.repo, "claimant work", {"orphan.txt": "team's own earlier edit\n"})
    committed_at = float(_git(h.repo, "log", "-1", "--format=%ct"))
    (h.repo / "orphan.txt").write_text("claimant's same-second edit\n", encoding="utf-8")
    _record_claimant_edit(h, "orphan.txt", edited_at=committed_at + 0.4)

    decision = await h.handler._evaluate_rules(h.edit_event("orphan.txt"))

    assert decision.decision == "allow", decision.reason


@pytest.mark.asyncio
async def test_backdated_committer_date_has_no_effect(guard_harness: GuardHarness) -> None:
    """A commit dated before a Gobby edit does not carry a later outside write (#25161)."""
    h = guard_harness
    (h.repo / "orphan.txt").write_text("team's own edit\n", encoding="utf-8")
    _record_claimant_edit(h, "orphan.txt")
    _git(h.repo, "add", "--", "orphan.txt")
    _git(
        h.repo,
        "commit",
        "-q",
        "-m",
        "claimant work",
        env={"GIT_COMMITTER_DATE": "2001-01-01T00:00:00Z"},
    )
    (h.repo / "orphan.txt").write_text("changed outside Gobby\n", encoding="utf-8")

    decision = await h.handler._evaluate_rules(h.edit_event("orphan.txt"))

    assert decision.decision == "block", decision.reason


@pytest.mark.asyncio
async def test_outside_edit_of_uncommitted_gobby_edit_needs_approval(
    guard_harness: GuardHarness,
) -> None:
    """An outside write over the claimant's uncommitted edit needs approval (#25161)."""
    h = guard_harness
    (h.repo / "orphan.txt").write_text("claimant's uncommitted edit\n", encoding="utf-8")
    _record_claimant_edit(h, "orphan.txt")
    (h.repo / "orphan.txt").write_text("changed outside Gobby\n", encoding="utf-8")

    decision = await h.handler._evaluate_rules(h.edit_event("orphan.txt"))

    assert decision.decision == "block", decision.reason


@pytest.mark.asyncio
async def test_claimant_edit_committed_then_changed_outside_gobby_needs_approval(
    guard_harness: GuardHarness,
) -> None:
    """A committed claimant edit does not carry a later write made outside Gobby (#25161)."""
    h = guard_harness
    (h.repo / "orphan.txt").write_text("team's own earlier edit\n", encoding="utf-8")
    _record_claimant_edit(h, "orphan.txt")
    _commit_files(h.repo, "claimant work", {"orphan.txt": "team's own earlier edit\n"})
    (h.repo / "orphan.txt").write_text("changed outside Gobby\n", encoding="utf-8")

    decision = await h.handler._evaluate_rules(h.edit_event("orphan.txt"))

    assert decision.decision == "block", decision.reason


def _predecessor_holding(h: GuardHarness, task: Task, path: str, *, live: bool) -> Session:
    """Register an earlier session that edited `path` for `task`, as a handoff leaves it.

    Write `path` before calling: its ledger records the content present now.
    """
    predecessor = h.session_manager.register(
        external_id=f"predecessor-{path}",
        machine_id=LOCAL_MACHINE_ID,
        source="claude",
        project_id=h.project.id,
    )
    SessionTaskManager(h.db).link_task(predecessor.id, task.id, "claimed")
    SessionVariableManager(h.db).merge_variables(
        predecessor.id,
        {
            "claimed_tasks": {task.id: f"#{task.seq_num}"} if live else {},
            "task_edited_file_checkouts": {task.id: {str(h.repo): [path]}},
            "session_dirty_files": [path],
            "session_dirty_file_checkouts": {str(h.repo): [path]},
            **_content_ledger(h, task, [path]),
        },
    )
    if not live:
        h.session_manager.update_status(predecessor.id, "completed")
    return predecessor


@pytest.mark.asyncio
@pytest.mark.parametrize("predecessor_live", [False, True], ids=["ended", "live"])
async def test_rule3_claim_successor_writes_its_tasks_carriers(
    guard_harness: GuardHarness, predecessor_live: bool
) -> None:
    h = guard_harness
    (h.repo / "carrier.txt").write_text("generated carrier\n", encoding="utf-8")
    _predecessor_holding(h, h.current_task, "carrier.txt", live=predecessor_live)

    claimed = await h.handler._evaluate_rules(h.edit_event("carrier.txt"))
    h.db.execute(
        "UPDATE tasks SET claimed_by_session_id = NULL WHERE id = %s", (h.current_task.id,)
    )
    released = await h.handler._evaluate_rules(h.edit_event("carrier.txt"))

    assert claimed.decision == "allow", claimed.reason
    assert released.decision == "block"


@pytest.mark.asyncio
@pytest.mark.parametrize("predecessor_ends", [False, True], ids=["handed-off", "ended"])
async def test_unlinked_predecessor_dirt_stays_owned_by_the_claimant_task(
    guard_harness: GuardHarness, predecessor_ends: bool
) -> None:
    """Dirt from an unlinked earlier editor of the claimed task stays owned (#25161)."""
    h = guard_harness
    (h.repo / "orphan.txt").write_text("team's own earlier edit\n", encoding="utf-8")
    predecessor = h.session_manager.register(
        external_id="predecessor-unlinked",
        machine_id=LOCAL_MACHINE_ID,
        source="claude",
        project_id=h.project.id,
    )
    SessionVariableManager(h.db).merge_variables(
        predecessor.id,
        {
            "claimed_tasks": {},
            "task_edited_file_checkouts": {h.current_task.id: {str(h.repo): ["orphan.txt"]}},
            "session_dirty_files": ["orphan.txt"],
            "session_dirty_file_checkouts": {str(h.repo): ["orphan.txt"]},
            **_content_ledger(h, h.current_task, ["orphan.txt"]),
        },
    )
    if predecessor_ends:
        h.session_manager.update_status(predecessor.id, "completed")

    decision = await h.handler._evaluate_rules(h.edit_event("orphan.txt"))

    assert decision.decision == "allow", decision.reason


@pytest.mark.asyncio
async def test_claimant_history_only_dirt_stays_owned_by_its_claimed_task(
    guard_harness: GuardHarness,
) -> None:
    """Dirt whose live ledger entry was cleared, with history kept, stays owned (#25161)."""
    h = guard_harness
    (h.repo / "orphan.txt").write_text("team's own earlier edit\n", encoding="utf-8")
    SessionVariableManager(h.db).merge_variables(
        h.current_session.id,
        {
            "task_edited_file_checkouts": {},
            "task_edited_file_checkouts_history": {
                h.current_task.id: {str(h.repo): ["orphan.txt"]},
            },
            "session_dirty_files": [],
            "session_dirty_file_checkouts": {},
            **_content_ledger(h, h.current_task, ["orphan.txt"]),
        },
    )

    decision = await h.handler._evaluate_rules(h.edit_event("orphan.txt"))

    assert decision.decision == "allow", decision.reason


def _key_sorting(order: str, claimant_id: str) -> str:
    """A ledger key that sorts before or after the claimant's id in jsonb key order."""
    # Equal-length keys sort by their first byte: '-' is below every hex digit, 'z' above.
    return ("-" if order == "before" else "z") + claimant_id[1:]


@pytest.mark.asyncio
async def test_claimant_edit_after_its_commit_stays_owned(guard_harness: GuardHarness) -> None:
    """A Gobby edit recorded after the last commit keeps its path owned by the claimant (#25161)."""
    h = guard_harness
    _commit_files(h.repo, "claimant work", {"orphan.txt": "team's own earlier edit\n"})
    (h.repo / "orphan.txt").write_text("claimant's post-commit edit\n", encoding="utf-8")
    _record_claimant_edit(h, "orphan.txt")

    decision = await h.handler._evaluate_rules(h.edit_event("orphan.txt"))

    assert decision.decision == "allow", decision.reason


def _record_apply_patch_without_binding(h: GuardHarness, path: str) -> None:
    """Record an apply_patch write as the edit hook does when no tool-start binding proves a task."""
    manager = MagicMock()
    manager.db = h.db
    handlers = EventHandlers(
        session_manager=manager,
        workflow_handler=MagicMock(),
        session_storage=manager,
        message_processor_resolver=lambda: MagicMock(),
        task_manager=MagicMock(),
        worktree_manager=MagicMock(),
        session_coordinator=MagicMock(),
        logger=logging.getLogger(__name__),
    )
    patch_text = f"*** Begin Patch\n*** Update File: {path}\n@@\n-base\n+edited\n*** End Patch\n"
    event = HookEvent(
        event_type=HookEventType.AFTER_TOOL,
        session_id=h.current_session.external_id,
        source=SessionSource.CODEX,
        timestamp=datetime.now(UTC),
        cwd=str(h.repo),
        project_id=h.project.id,
        data={"tool_name": "apply_patch", "tool_input": {"patch": patch_text}},
        metadata={"_platform_session_id": h.current_session.id, "project_path": str(h.repo)},
    )
    normalize_tool_fields(event.data)
    handlers._record_successful_file_mutation(event, h.current_session.id, is_canonical_edit=True)


@pytest.mark.asyncio
async def test_unbound_apply_patch_stays_owned_by_its_author_through_restore(
    guard_harness: GuardHarness,
) -> None:
    """An apply_patch with no tool-start binding is recorded unattributed; its author may restore it."""
    h = guard_harness
    _commit_files(h.repo, "tracked", {"tracked.txt": "base\n"})
    (h.repo / "tracked.txt").write_text("edited\n", encoding="utf-8")
    _record_apply_patch_without_binding(h, "tracked.txt")

    response = await h.handler._evaluate_rules(h.event("git restore tracked.txt"))

    assert response.decision == "allow", response.reason


@pytest.mark.asyncio
async def test_unbound_apply_patch_changed_after_its_record_stays_refused(
    guard_harness: GuardHarness,
) -> None:
    """Content that changed after an unbound record is no longer the author's recorded content."""
    h = guard_harness
    _commit_files(h.repo, "tracked", {"tracked.txt": "base\n"})
    (h.repo / "tracked.txt").write_text("edited\n", encoding="utf-8")
    _record_apply_patch_without_binding(h, "tracked.txt")
    (h.repo / "tracked.txt").write_text("edited again outside\n", encoding="utf-8")

    response = await h.handler._evaluate_rules(h.event("git restore tracked.txt"))

    assert response.decision == "block"
    assert "tracked.txt" in (response.reason or "")


@pytest.mark.asyncio
async def test_unclaimed_record_of_another_session_stays_refused(
    guard_harness: GuardHarness,
) -> None:
    """Another session's pre-claim record with matching content is not this session's own."""
    h = guard_harness
    _commit_files(h.repo, "tracked", {"tracked.txt": "base\n"})
    (h.repo / "tracked.txt").write_text("edited\n", encoding="utf-8")
    SessionVariableManager(h.db).record_edited_files(
        h.foreign_session.id, ["tracked.txt"], checkout_root=str(h.repo), attribute_to_task=False
    )

    response = await h.handler._evaluate_rules(h.event("git restore tracked.txt"))

    assert response.decision == "block"
    assert "tracked.txt" in (response.reason or "")


@pytest.mark.asyncio
@pytest.mark.parametrize("other_sorts", ["before", "after"])
@pytest.mark.parametrize("claimant_edited_last", [True, False])
async def test_latest_editor_owns_a_shared_path_whatever_the_ledger_key_order(
    guard_harness: GuardHarness, claimant_edited_last: bool, other_sorts: str
) -> None:
    """Ownership follows the newest Gobby edit of the path, not ledger key order (#25161)."""
    h = guard_harness
    claimant = h.current_task.id
    other = _key_sorting(other_sorts, claimant)
    now = datetime.now(UTC).timestamp()
    claimant_stamp, other_stamp = (
        (now - 100, now - 200) if claimant_edited_last else (now - 200, now - 100)
    )
    (h.repo / "shared.txt").write_text("written by a predecessor\n", encoding="utf-8")
    digest = _blob_hash(h.repo / "shared.txt")
    SessionVariableManager(h.db).merge_variables(
        h.foreign_session.id,
        {
            "task_edited_file_checkouts": {},
            "task_edited_file_checkouts_history": {
                claimant: {str(h.repo): ["shared.txt"]},
                other: {str(h.repo): ["shared.txt"]},
            },
            "task_edited_checkout_times": {
                claimant: {str(h.repo): {"shared.txt": claimant_stamp}},
                other: {str(h.repo): {"shared.txt": other_stamp}},
            },
            "task_edited_checkout_hashes": {
                claimant: {str(h.repo): {"shared.txt": digest}},
                other: {str(h.repo): {"shared.txt": digest}},
            },
            "session_dirty_files": ["foreign.txt", "shared.txt"],
            "session_dirty_file_checkouts": {str(h.repo): ["foreign.txt", "shared.txt"]},
        },
    )

    decision = await h.handler._evaluate_rules(h.edit_event("shared.txt"))

    expected = "allow" if claimant_edited_last else "block"
    assert decision.decision == expected, decision.reason


@pytest.mark.asyncio
async def test_same_second_history_only_edit_stays_owned(guard_harness: GuardHarness) -> None:
    """A predecessor's history-only record of a same-second edit still owns it (#25161)."""
    h = guard_harness
    _commit_files(h.repo, "claimant work", {"orphan.txt": "team's own earlier edit\n"})
    committed_at = float(_git(h.repo, "log", "-1", "--format=%ct"))
    (h.repo / "orphan.txt").write_text("claimant's same-second edit\n", encoding="utf-8")
    # A predecessor session recorded the claimant's edit, then its live ledger was cleared.
    SessionVariableManager(h.db).merge_variables(
        h.foreign_session.id,
        {
            "task_edited_file_checkouts": {},
            "task_edited_file_checkouts_history": {
                h.current_task.id: {str(h.repo): ["orphan.txt"]},
            },
            "task_edited_checkout_times": {
                h.current_task.id: {str(h.repo): {"orphan.txt": committed_at + 0.4}},
            },
            "task_edited_checkout_hashes": {
                h.current_task.id: {
                    str(h.repo): {"orphan.txt": _blob_hash(h.repo / "orphan.txt")},
                },
            },
            "session_dirty_files": ["orphan.txt"],
            "session_dirty_file_checkouts": {str(h.repo): ["orphan.txt"]},
        },
    )

    decision = await h.handler._evaluate_rules(h.edit_event("orphan.txt"))

    assert decision.decision == "allow", decision.reason


def test_live_owners_read_history_once_for_all_held_paths(guard_harness: GuardHarness) -> None:
    h = guard_harness
    root = str(h.repo.resolve())

    class History(dict[str, float]):
        scans = 0

        def items(self) -> dict_items[str, float]:
            self.scans += 1
            return super().items()

    starts = History({f"other/{i}": 99.0 for i in range(300)})
    starts["src/"] = 2.0
    times = History(starts)
    times["src/file/deeper"] = 5.0
    paths = ["src/file", "src/next", "other", "src", "src2", "."]
    variables = {
        "session_dirty_files": paths,
        "claimed_tasks": {h.foreign_task.id: f"#{h.foreign_task.seq_num}"},
        "task_live_edit_starts": {h.foreign_task.id: {root: starts}},
        "task_edited_checkout_times": {h.foreign_task.id: {root: times}},
        "session_unclaimed_edits": {root: {"src/next": {"edited_at": 7.0}}},
    }
    with patch.object(SessionVariableManager, "layer_variable_subset", return_value=variables):
        owners = _live_path_owners(
            h.db, checkout_root=root, exclude_session_id=h.current_session.id
        )
    assert {path: holders[0].edited_at for path, holders in owners.items()} == {
        "src/file": 5.0,
        "src/next": 7.0,
        "other": 99.0,
        "src": 7.0,
        "src2": None,
        ".": 99.0,
    }
    assert {path for path, holders in owners.items() if holders[0].owner_task_id} == {
        "src/file",
        "src/next",
    }
    assert starts.scans <= 1 and times.scans <= 1


def test_shell_owner_query_returns_only_the_requested_checkout(
    guard_harness: GuardHarness,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    from gobby.workflows.dirty_edit_grants import claimed_task_owned_paths

    h = guard_harness
    task = h.current_task.id
    root = str(h.repo.resolve())
    marker = "unrelated-history.txt"
    manager = SessionVariableManager(h.db)
    manager.merge_variables(
        h.current_session.id,
        {
            "task_edited_checkout_hashes": {
                task: {root: {"absent.txt": None, "shared.txt": None}, root + "-2": {marker: None}},
            },
            "task_edited_checkout_times": {
                task: {root: {"absent.txt": 1, "shared.txt": 1}, root + "-2": {marker: 2}},
            },
        },
    )
    # Another seat's later matching record in this checkout still wins.
    other = h.foreign_task.id
    manager.merge_variables(
        h.foreign_session.id,
        {
            "task_edited_checkout_hashes": {other: {root: {"shared.txt": None}}},
            "task_edited_checkout_times": {other: {root: {"shared.txt": 3}}},
        },
    )
    returned: list[str] = []
    fetchall = h.db.fetchall

    def fetch(sql: str, params: Sequence[Any] | Mapping[str, Any] = ()) -> list[Row]:
        rows = fetchall(sql, params)
        returned.extend(str(dict(row)) for row in rows)
        return rows

    monkeypatch.setattr(h.db, "fetchall", fetch)
    assert claimed_task_owned_paths(h.db, session_id=h.current_session.id, checkout_root=root) == {
        "absent.txt": (task, None),
    }
    assert all(marker not in row for row in returned)
    # A claimant with no history here need not retrieve the other seat's files.
    manager.merge_variables(h.current_session.id, {"task_edited_checkout_hashes": {}})
    returned.clear()
    assert claimed_task_owned_paths(h.db, session_id=h.current_session.id, checkout_root=root) == {}
    assert all("shared.txt" not in row for row in returned)


def test_shell_snapshot_reads_the_owned_content_once(
    guard_harness: GuardHarness, monkeypatch: pytest.MonkeyPatch
) -> None:
    from gobby.workflows.dirty_edit_grants import claimed_task_owned_paths

    h = guard_harness
    path = h.repo / "owned.txt"
    path.write_bytes(b"recorded")
    _record_claimant_edit(h, path.name)
    expected = file_fingerprint(path)
    reads: list[Path] = []

    def count_read(file: Path) -> str | None:
        reads.append(file)
        return file_fingerprint(file)

    monkeypatch.setattr("gobby.workflows.dirty_edit_grants.file_fingerprint", count_read)
    owned = claimed_task_owned_paths(
        h.db, session_id=h.current_session.id, checkout_root=str(h.repo)
    )
    assert path.name in owned
    assert owned[path.name][1] == expected
    assert reads == [path]


@pytest.mark.asyncio
async def test_claimant_shell_rewrite_keeps_its_edit_owned(guard_harness: GuardHarness) -> None:
    """A claimed task's own shell rewrite of its edited path stays owned (#25161)."""
    h = guard_harness
    (h.repo / "orphan.txt").write_text("claimant's edit\n", encoding="utf-8")
    _record_claimant_edit(h, "orphan.txt")
    manager = SessionVariableManager(h.db)
    manager.snapshot_claimed_shell_edits(h.current_session.id, str(h.repo), call_id="shell-call")
    (h.repo / "orphan.txt").write_text("claimant's formatter output\n", encoding="utf-8")
    manager.adopt_claimed_shell_edits(h.current_session.id, "shell-call")

    decision = await h.handler._evaluate_rules(h.edit_event("orphan.txt"))

    assert decision.decision == "allow", decision.reason


@pytest.mark.asyncio
async def test_outside_edit_before_claimant_shell_call_stays_unowned(
    guard_harness: GuardHarness,
) -> None:
    """A shell call that writes nothing does not adopt an earlier outside write (criterion 3, #25161)."""
    h = guard_harness
    (h.repo / "orphan.txt").write_text("claimant's edit\n", encoding="utf-8")
    _record_claimant_edit(h, "orphan.txt")
    (h.repo / "orphan.txt").write_text("changed outside Gobby\n", encoding="utf-8")
    manager = SessionVariableManager(h.db)
    manager.snapshot_claimed_shell_edits(h.current_session.id, str(h.repo), call_id="shell-call")
    manager.adopt_claimed_shell_edits(h.current_session.id, "shell-call")

    decision = await h.handler._evaluate_rules(h.edit_event("orphan.txt"))

    assert decision.decision == "block", decision.reason


@pytest.mark.asyncio
async def test_overlapping_claimant_shell_calls_keep_their_writes_owned(
    guard_harness: GuardHarness,
) -> None:
    """Two overlapping claimant shell calls each keep their own rewrite owned (#25161)."""
    h = guard_harness
    (h.repo / "orphan.txt").write_text("claimant's edit\n", encoding="utf-8")
    _record_claimant_edit(h, "orphan.txt")
    manager = SessionVariableManager(h.db)
    manager.snapshot_claimed_shell_edits(h.current_session.id, str(h.repo), call_id="call-a")
    manager.snapshot_claimed_shell_edits(h.current_session.id, str(h.repo), call_id="call-b")
    (h.repo / "orphan.txt").write_text("first formatter output\n", encoding="utf-8")
    manager.adopt_claimed_shell_edits(h.current_session.id, "call-a")
    (h.repo / "orphan.txt").write_text("second formatter output\n", encoding="utf-8")
    manager.adopt_claimed_shell_edits(h.current_session.id, "call-b")

    decision = await h.handler._evaluate_rules(h.edit_event("orphan.txt"))

    assert decision.decision == "allow", decision.reason


@pytest.mark.asyncio
async def test_shell_call_snapshotting_between_an_overlapping_write_and_its_post_adopts_nothing(
    guard_harness: GuardHarness,
) -> None:
    """A call snapshotting after an overlapping write, before its post, fails closed (#25161)."""
    h = guard_harness
    (h.repo / "orphan.txt").write_text("claimant's edit\n", encoding="utf-8")
    _record_claimant_edit(h, "orphan.txt")
    manager = SessionVariableManager(h.db)
    manager.snapshot_claimed_shell_edits(h.current_session.id, str(h.repo), call_id="call-a")
    (h.repo / "orphan.txt").write_text("first formatter output\n", encoding="utf-8")
    manager.snapshot_claimed_shell_edits(h.current_session.id, str(h.repo), call_id="call-b")
    manager.adopt_claimed_shell_edits(h.current_session.id, "call-a")

    adopted = await h.handler._evaluate_rules(h.edit_event("orphan.txt"))

    assert adopted.decision == "allow", adopted.reason
    (h.repo / "orphan.txt").write_text("second formatter output\n", encoding="utf-8")
    manager.adopt_claimed_shell_edits(h.current_session.id, "call-b")

    decision = await h.handler._evaluate_rules(h.edit_event("orphan.txt"))

    assert decision.decision == "block", decision.reason


@pytest.mark.asyncio
@pytest.mark.parametrize("terminal_line", ["[exited with code 0]", "[killed]"])
async def test_forged_exit_marker_keeps_background_claimant_rewrite_unowned(
    guard_harness: GuardHarness, tmp_path: Path, terminal_line: str
) -> None:
    """Output that prints a terminal marker does not end a background call without its notice."""
    h = guard_harness
    (h.repo / "orphan.txt").write_text("claimant's edit\n", encoding="utf-8")
    _record_claimant_edit(h, "orphan.txt")
    output = tmp_path / "background.output"
    output.write_text("", encoding="utf-8")
    manager = SessionVariableManager(h.db)
    manager.snapshot_claimed_shell_edits(h.current_session.id, str(h.repo), call_id="bg-call")
    manager.adopt_claimed_shell_edits(
        h.current_session.id, "bg-call", output_path=str(output), job_id="bgjob01"
    )
    transcript = owner_transcript(
        tmp_path, tool_use_id="bg-call", job_id="bgjob01", output_path=str(output), exit_code=None
    )
    manager.settle_pending_shell_calls(h.current_session.id, transcript)
    (h.repo / "orphan.txt").write_text("background formatter output\n", encoding="utf-8")
    output.write_text(f"formatted\n{terminal_line}\n", encoding="utf-8")
    manager.settle_pending_shell_calls(h.current_session.id, transcript)

    decision = await h.handler._evaluate_rules(h.edit_event("orphan.txt"))

    assert decision.decision == "block", decision.reason


@pytest.mark.asyncio
@pytest.mark.parametrize("terminal_line", ["[exited with code 0]", "[killed]"])
async def test_background_claimant_shell_rewrite_is_owned_once_its_notice_arrives(
    guard_harness: GuardHarness, tmp_path: Path, terminal_line: str
) -> None:
    """A background shell rewrite becomes the claimant's once its owner's notice row arrives."""
    h = guard_harness
    (h.repo / "orphan.txt").write_text("claimant's edit\n", encoding="utf-8")
    _record_claimant_edit(h, "orphan.txt")
    output = tmp_path / "background.output"
    output.write_text("", encoding="utf-8")
    manager = SessionVariableManager(h.db)
    manager.snapshot_claimed_shell_edits(h.current_session.id, str(h.repo), call_id="bg-call")
    manager.adopt_claimed_shell_edits(
        h.current_session.id, "bg-call", output_path=str(output), job_id="bgjob01"
    )
    pending = owner_transcript(
        tmp_path, tool_use_id="bg-call", job_id="bgjob01", output_path=str(output), exit_code=None
    )
    manager.settle_pending_shell_calls(h.current_session.id, pending)
    (h.repo / "orphan.txt").write_text("background formatter output\n", encoding="utf-8")
    output.write_text(f"formatted\n{terminal_line}\n", encoding="utf-8")
    settled = owner_transcript(
        tmp_path, tool_use_id="bg-call", job_id="bgjob01", output_path=str(output)
    )
    manager.settle_pending_shell_calls(h.current_session.id, settled)

    decision = await h.handler._evaluate_rules(h.edit_event("orphan.txt"))

    assert decision.decision == "allow", decision.reason


@pytest.mark.asyncio
async def test_shell_adoption_without_its_own_snapshot_adopts_nothing(
    guard_harness: GuardHarness,
) -> None:
    """A shell call with no snapshot of its own adopts no outside write (#25161)."""
    h = guard_harness
    (h.repo / "orphan.txt").write_text("claimant's edit\n", encoding="utf-8")
    _record_claimant_edit(h, "orphan.txt")
    manager = SessionVariableManager(h.db)
    manager.snapshot_claimed_shell_edits(h.current_session.id, str(h.repo), call_id="snapped")
    (h.repo / "orphan.txt").write_text("changed outside Gobby\n", encoding="utf-8")
    manager.adopt_claimed_shell_edits(h.current_session.id, "unsnapped")

    decision = await h.handler._evaluate_rules(h.edit_event("orphan.txt"))

    assert decision.decision == "block", decision.reason


@pytest.mark.asyncio
async def test_file_created_under_a_directory_only_ledger_entry_stays_unowned(
    guard_harness: GuardHarness,
) -> None:
    """A file a shell call creates under a directory-only ledger entry stays unowned (#25161)."""
    h = guard_harness
    (h.repo / "generated").mkdir()
    _record_claimant_edit(h, "generated")
    manager = SessionVariableManager(h.db)
    manager.snapshot_claimed_shell_edits(h.current_session.id, str(h.repo), call_id="mkdir-call")
    (h.repo / "generated" / "output.txt").write_text("script output\n", encoding="utf-8")
    manager.adopt_claimed_shell_edits(h.current_session.id, "mkdir-call")

    decision = await h.handler._evaluate_rules(h.edit_event("generated/output.txt"))

    assert decision.decision == "block", decision.reason


@pytest.mark.asyncio
async def test_background_shell_call_without_an_output_file_adopts_nothing(
    guard_harness: GuardHarness, tmp_path: Path
) -> None:
    """A background rewrite with no output file to settle against stays unowned (#25161)."""
    h = guard_harness
    (h.repo / "orphan.txt").write_text("claimant's edit\n", encoding="utf-8")
    _record_claimant_edit(h, "orphan.txt")
    manager = SessionVariableManager(h.db)
    manager.snapshot_claimed_shell_edits(h.current_session.id, str(h.repo), call_id="lost-call")
    manager.adopt_claimed_shell_edits(
        h.current_session.id, "lost-call", output_path=str(tmp_path / "gone.output")
    )
    (h.repo / "orphan.txt").write_text("written by the lost process\n", encoding="utf-8")
    manager.settle_pending_shell_calls(h.current_session.id, None)

    decision = await h.handler._evaluate_rules(h.edit_event("orphan.txt"))

    assert decision.decision == "block", decision.reason


@pytest.mark.asyncio
async def test_rule3_claim_successor_still_refused_for_another_tasks_live_claim(
    guard_harness: GuardHarness,
) -> None:
    h = guard_harness
    (h.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    (h.repo / "orphan.txt").write_text("other task carrier\n", encoding="utf-8")
    _predecessor_holding(h, h.current_task, "foreign.txt", live=False)
    _predecessor_holding(h, h.foreign_task, "orphan.txt", live=False)

    held = await h.handler._evaluate_rules(h.edit_event("foreign.txt"))
    other_task = await h.handler._evaluate_rules(h.edit_event("orphan.txt"))

    assert held.decision == "block"
    assert held.reason is not None
    assert f"{h.foreign_session.ref}, task #{h.foreign_task.seq_num}" in held.reason
    assert other_task.decision == "block"
    assert other_task.reason is not None
    assert "orphan.txt — no live session owns it" in other_task.reason


@pytest.mark.asyncio
async def test_rule3_unowned_dirt_needs_an_exact_operator_approval(
    guard_harness: GuardHarness,
) -> None:
    h = guard_harness
    _commit_files(h.repo, "tracked", {"tracked.txt": "base\n"})
    (h.repo / "tracked.txt").write_text("orphaned change\n", encoding="utf-8")
    for name in ("approved.txt", "other.txt"):
        (h.repo / name).write_text("orphaned\n", encoding="utf-8")
    (h.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    approved = ["approved.txt", "tracked.txt", "foreign.txt"]

    async def decide(event: HookEvent) -> str:
        return (await h.handler._evaluate_rules(event)).decision

    refused = await h.handler._evaluate_rules(h.edit_event("approved.txt"))
    record_dirty_path_approval(
        h.db,
        h.current_session.id,
        checkout_root=str(h.repo),
        paths=approved,
        approved_by="operator",
        reason="test",
    )

    assert refused.decision == "block"
    assert refused.reason is not None
    assert "approved.txt — no live session owns it" in refused.reason
    assert "approve-dirty-paths" not in refused.reason
    assert "send to your report target" in refused.reason
    assert await decide(h.edit_event("approved.txt")) == "allow"
    assert await decide(h.event("rm approved.txt")) == "allow"
    assert await decide(h.event("git checkout -- tracked.txt")) == "allow"
    assert await decide(h.edit_event("other.txt")) == "block"
    assert await decide(h.event("rm other.txt")) == "block"
    assert await decide(h.edit_event("foreign.txt")) == "block"
    (h.repo / "approved.txt").write_text("changed after approval\n", encoding="utf-8")
    assert await decide(h.edit_event("approved.txt")) == "block"


def _holder_overlap(h: GuardHarness, path: str) -> None:
    """Record ``path`` as an overlap-stranded write of this session, and dirty it on disk."""
    (h.repo / path).write_text("holder rewrite\n", encoding="utf-8")
    SessionVariableManager(h.db).merge_variables(
        h.current_session.id, {OVERLAPS_VARIABLE: {str(h.repo): [path]}}
    )


def _native_write(h: GuardHarness, path: str, *, call_id: str | None = None) -> HookEvent:
    event = h.edit_event(path)
    event.data.update(
        {
            "canonical_tool_kind": "write",
            "canonical_repo_mutation": True,
            "canonical_file_paths": [path],
        }
    )
    if call_id is not None:
        event.data["verification_execution_id"] = call_id
    return event


async def _dirty_edit_reason(h: GuardHarness, event: HookEvent) -> str:
    return await foreign_dirty_edit_conflict(
        h.db,
        event,
        session_id=h.current_session.id,
        project_id=h.project.id,
        project_path=str(h.repo),
    )


@pytest.mark.asyncio
async def test_overlap_holder_native_write_is_allowed_when_no_call_is_in_flight(
    guard_harness: GuardHarness,
) -> None:
    """Nothing in flight in any session, so the holder's native write is not refused (#25356)."""
    h = guard_harness
    _holder_overlap(h, "owned.txt")

    assert await _dirty_edit_reason(h, _native_write(h, "owned.txt")) == ""


@pytest.mark.asyncio
async def test_overlap_holder_native_write_stays_refused_while_another_session_call_runs(
    guard_harness: GuardHarness,
) -> None:
    """A fresh call from another session can still be writing the path, so the write is refused."""
    h = guard_harness
    _holder_overlap(h, "owned.txt")
    SessionVariableManager(h.db).begin_worktree_shell_call(
        h.foreign_session.id,
        str(h.repo),
        "foreign-bash",
        before={},
        attributable=False,
        now=time.time(),
    )

    reason = await _dirty_edit_reason(h, _native_write(h, "owned.txt"))

    assert "owned.txt" in reason
    assert "overlapped" in reason


@pytest.mark.asyncio
async def test_overlap_holder_native_write_stays_refused_while_its_own_shell_call_runs(
    guard_harness: GuardHarness,
) -> None:
    """The holder's own concurrent shell call counts as in flight, so its native write is refused."""
    h = guard_harness
    _holder_overlap(h, "owned.txt")
    SessionVariableManager(h.db).begin_worktree_shell_call(
        h.current_session.id,
        str(h.repo),
        "own-bash",
        before={},
        attributable=False,
        now=time.time(),
    )

    reason = await _dirty_edit_reason(h, _native_write(h, "owned.txt", call_id="edit-call"))

    assert "owned.txt" in reason
    assert "overlapped" in reason


@pytest.mark.asyncio
async def test_overlap_holder_native_write_ignores_its_own_registered_edit(
    guard_harness: GuardHarness,
) -> None:
    """The Edit's own in-flight entry, registered before the rules judge it, does not block it."""
    h = guard_harness
    _holder_overlap(h, "owned.txt")
    # Edits register in-flight entries only in a registered linked worktree, as production does.
    LocalWorktreeManager(h.db).create(
        project_id=h.project.id,
        branch_name="task-own-edit",
        worktree_path=str(h.repo),
        task_id=h.current_task.id,
        agent_session_id=h.current_session.id,
    )
    manager = SessionVariableManager(h.db)
    native = _native_write(h, "owned.txt", call_id="toolu-edit")
    # WorkflowHookHandler registers the edit before its rules judge it, in production order.
    begin_structured_edit_calls(manager, h.current_session.id, native)
    assert any(
        call_id.startswith("edit:toolu-edit:")
        for call_id in manager.worktree_shell_call_entries(h.current_session.id)
    ), "the edit's own entry must be registered, or this test proves nothing"

    reason = await _dirty_edit_reason(h, native)

    assert reason == ""


@pytest.mark.asyncio
async def test_overlap_holder_native_write_ignores_a_stale_call_from_another_session(
    guard_harness: GuardHarness,
) -> None:
    """A call that started long ago has settled or expired, so it no longer blocks the write."""
    h = guard_harness
    _holder_overlap(h, "owned.txt")
    SessionVariableManager(h.db).begin_worktree_shell_call(
        h.foreign_session.id,
        str(h.repo),
        "stale-bash",
        before={},
        attributable=False,
        now=time.time() - 10 * 86400,
    )

    assert await _dirty_edit_reason(h, _native_write(h, "owned.txt")) == ""


@pytest.mark.asyncio
async def test_overlap_holder_native_write_refused_while_live_process_prints_exit_line(
    guard_harness: GuardHarness, live_background_writer: Callable[[str, str], str]
) -> None:
    """A live writer can print an exit line and keep writing, so the holder stays refused."""
    h = guard_harness
    _holder_overlap(h, "owned.txt")
    manager = SessionVariableManager(h.db)
    manager.begin_worktree_shell_call(
        h.foreign_session.id,
        str(h.repo),
        "foreign-bg",
        before={},
        attributable=False,
        now=time.time(),
    )
    output = live_background_writer("foreign-bg.out", "built\n[exited with code 0]\n")
    manager.defer_worktree_shell_call(h.foreign_session.id, "foreign-bg", output_path=output)

    reason = await _dirty_edit_reason(h, _native_write(h, "owned.txt"))

    assert "owned.txt" in reason
    assert "overlapped" in reason


@pytest.mark.asyncio
async def test_overlap_holder_native_write_stays_refused_while_a_background_call_runs(
    guard_harness: GuardHarness, tmp_path: Path
) -> None:
    """A background call whose process has not exited can still write the path."""
    h = guard_harness
    _holder_overlap(h, "owned.txt")
    manager = SessionVariableManager(h.db)
    manager.begin_worktree_shell_call(
        h.foreign_session.id,
        str(h.repo),
        "foreign-bg",
        before={},
        attributable=False,
        now=time.time(),
    )
    output = tmp_path / "foreign-bg.out"
    output.write_text("still building\n", encoding="utf-8")
    manager.defer_worktree_shell_call(h.foreign_session.id, "foreign-bg", output_path=str(output))

    reason = await _dirty_edit_reason(h, _native_write(h, "owned.txt"))

    assert "owned.txt" in reason
    assert "overlapped" in reason
    assert "native Edit or Write tool" in reason


@pytest.mark.asyncio
async def test_overlap_holder_native_write_clears_record_and_unblocks_merge_commit(
    guard_harness: GuardHarness,
) -> None:
    """A stranded merge can commit only after the holder's native write clears its overlap."""
    h = guard_harness
    base = _git(h.repo, "branch", "--show-current")
    _git(h.repo, "checkout", "-b", "incoming")
    _commit_files(h.repo, "incoming", {"merged.txt": "incoming\n"})
    _git(h.repo, "checkout", base)
    await _recorded_operation(h, "merge", "--no-ff", "--no-commit", "incoming")
    assert _git(h.repo, "rev-parse", "--verify", "MERGE_HEAD") == _git(
        h.repo, "rev-parse", "incoming"
    )
    _holder_overlap(h, "merged.txt")
    _git(h.repo, "add", "--", "merged.txt")
    commit = h.event("git commit -m merge")
    refused = await h.handler._evaluate_rules(commit)
    assert refused.decision == "block", refused.reason
    assert "ambiguous overlapping writes: merged.txt" in (refused.reason or "")

    LocalWorktreeManager(h.db).create(
        project_id=h.project.id,
        branch_name="task-merge-edit",
        worktree_path=str(h.repo),
        task_id=h.current_task.id,
        agent_session_id=h.current_session.id,
    )
    manager = SessionVariableManager(h.db)
    assert overlapped_worktree_paths(manager.get_variables(h.current_session.id), str(h.repo)) == {
        "merged.txt"
    }
    native = _native_write(h, "merged.txt", call_id="toolu-merge-edit")
    # Production order: register the edit, judge it, write, then run the after-tool hook.
    begin_structured_edit_calls(manager, h.current_session.id, native)
    assert manager.get_variables(h.current_session.id)["worktree_shell_calls"]
    assert await _dirty_edit_reason(h, native) == ""
    (h.repo / "merged.txt").write_text("native rewrite\n", encoding="utf-8")
    sessions = cast(HookSessionManager, h.session_manager)
    handlers = EventHandlers(session_manager=sessions, session_storage=sessions)
    handlers.handle_after_tool(replace(native, event_type=HookEventType.AFTER_TOOL))

    assert "merged.txt" not in overlapped_worktree_paths(
        manager.get_variables(h.current_session.id), str(h.repo)
    )
    _git(h.repo, "add", "--", "merged.txt")
    allowed = await h.handler._evaluate_rules(commit)
    assert allowed.decision == "allow", allowed.reason
    _git(h.repo, "commit", "-m", "merge")
    assert len(_git(h.repo, "rev-list", "--parents", "-n", "1", "HEAD").split()) == 3


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "command",
    ["git restore -- owned.txt", "rm owned.txt"],
    ids=["git-restore", "rm"],
)
async def test_overlap_shell_write_stays_refused_when_no_call_is_in_flight(
    guard_harness: GuardHarness, command: str
) -> None:
    """Shell restore and deletion of an overlapped path stay refused even with nothing in flight."""
    h = guard_harness
    _holder_overlap(h, "owned.txt")
    event = HookEvent(
        event_type=HookEventType.BEFORE_TOOL,
        session_id=h.current_session.external_id,
        source=SessionSource.CODEX,
        timestamp=datetime.now(UTC),
        cwd=str(h.repo),
        project_id=h.project.id,
        data={"tool_name": "Bash", "tool_input": {"command": command}},
        metadata={"_platform_session_id": h.current_session.id, "project_path": str(h.repo)},
    )
    normalize_tool_fields(event.data)
    assert event.data["canonical_tool_kind"] == "write"

    reason = await _dirty_edit_reason(h, event)

    assert "owned.txt" in reason
    assert "overlapped" in reason


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "ledger_path, requested", [(".", "foreign.txt"), ("sub", "sub/a.txt"), ("sub/a.txt", "sub")]
)
async def test_dirty_directory_owner_blocks_overlapping_edit(
    guard_harness: GuardHarness, ledger_path: str, requested: str
) -> None:
    harness = guard_harness
    manager = SessionVariableManager(harness.db)
    manager.merge_variables(
        harness.foreign_session.id,
        {
            "task_edited_files": {harness.foreign_task.id: [ledger_path]},
            "task_edited_file_checkouts": {
                harness.foreign_task.id: {str(harness.repo): [ledger_path]}
            },
            "session_dirty_files": [ledger_path],
            "session_dirty_file_checkouts": {str(harness.repo): [ledger_path]},
        },
    )
    dirty_path = "foreign.txt" if ledger_path == "." else "sub/a.txt"
    target = harness.repo / dirty_path
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text("foreign change\n")
    response = await harness.handler._evaluate_rules(harness.edit_event(requested))
    assert response.decision == "block", response.reason
    assert f"#{harness.foreign_task.seq_num}" in (response.reason or "")
    assert manager.get_variables(harness.foreign_session.id)["task_edited_files"] == {
        harness.foreign_task.id: [ledger_path],
    }

    # The requester's own unbound edit to the same child stays refused under the holder (#25843).
    await _bound_then_unbound_edit(
        harness,
        harness.current_session,
        dirty_path,
        "requester change\n",
        boundary_before_post=True,
    )
    child_edit = await harness.handler._evaluate_rules(harness.edit_event(dirty_path))
    assert child_edit.decision == "block", child_edit.reason
    _git(harness.repo, "add", dirty_path)
    staged_commit = await harness.handler._evaluate_rules(harness.event("git commit -m mine"))
    assert staged_commit.decision == "block", staged_commit.reason


@pytest.mark.asyncio
@pytest.mark.parametrize("action", ["edit_owned", "commit_only", "commit_staged", "edit_clean"])
async def test_foreign_root_owner_allows_requester_owned_or_clean_child(
    guard_harness: GuardHarness, action: str
) -> None:
    harness = guard_harness
    SessionVariableManager(harness.db).merge_variables(
        harness.foreign_session.id,
        {
            "task_edited_files": {harness.foreign_task.id: ["."]},
            "task_edited_file_checkouts": {harness.foreign_task.id: {str(harness.repo): ["."]}},
            "session_dirty_files": ["."],
            "session_dirty_file_checkouts": {str(harness.repo): ["."]},
        },
    )
    (harness.repo / "foreign.txt").write_text("foreign change\n")
    (harness.repo / "owned.txt").write_text("owned change\n")
    SessionVariableManager(harness.db).merge_variables(
        harness.current_session.id, _content_ledger(harness, harness.current_task, ["owned.txt"])
    )
    if action == "commit_only":
        event = harness.event("git commit --only -m mine -- owned.txt")
    elif action == "commit_staged":
        _git(harness.repo, "add", "owned.txt")
        event = harness.event("git commit -m mine")
    else:
        event = harness.edit_event("new.txt" if action == "edit_clean" else "owned.txt")
    response = await harness.handler._evaluate_rules(event)
    assert response.decision == "allow", response.reason
    ledger = SessionVariableManager(harness.db).get_variables(harness.foreign_session.id)
    assert ledger["task_edited_file_checkouts"][harness.foreign_task.id][str(harness.repo)] == ["."]


@pytest.mark.asyncio
async def test_root_directory_owner_blocks_staged_child_commit(guard_harness: GuardHarness) -> None:
    harness = guard_harness
    SessionVariableManager(harness.db).merge_variables(
        harness.foreign_session.id,
        {
            "task_edited_files": {harness.foreign_task.id: ["."]},
            "task_edited_file_checkouts": {harness.foreign_task.id: {str(harness.repo): ["."]}},
            "session_dirty_files": ["."],
            "session_dirty_file_checkouts": {str(harness.repo): ["."]},
        },
    )
    (harness.repo / "foreign.txt").write_text("foreign change\n")
    _git(harness.repo, "add", "foreign.txt")
    response = await harness.handler._evaluate_rules(harness.event("git commit -m test"))
    assert response.decision == "block", response.reason
    assert f"#{harness.foreign_task.seq_num}" in (response.reason or "")


def test_dirty_edit_reason_lists_every_owner_with_commit_guidance() -> None:
    reason = format_dirty_edit_reason(
        {
            ForeignPathOwner(
                path="docs/a.md",
                session_ref="#2",
                task_ref="#7",
                owner_session_id="session-2",
                owner_task_id="task-7",
            ),
            ForeignPathOwner(
                path="src/b.py",
                session_ref="#2",
                task_ref="#7",
                owner_session_id="session-2",
                owner_task_id="task-7",
            ),
            ForeignPathOwner(
                path="src/c.py",
                session_ref="#3",
                task_ref="#9",
                owner_session_id="session-3",
                owner_task_id="task-9",
            ),
        }
    )

    assert "- docs/a.md — session #2, task #7" in reason
    assert "- src/b.py — session #2, task #7" in reason
    assert "- src/c.py — session #3, task #9" in reason
    assert reason.count("Ask each owner with `gobby-agents:send_message`") == 1
    assert "commit its work" in reason


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "command",
    [
        "printf changed > foreign.txt",
        "git checkout HEAD~0; touch foreign.txt",
        "touch foreign.txt; git checkout HEAD~0",
        'git checkout HEAD~0; for f in foreign.txt; do touch "$f"; done',
        "bash -c 'git checkout HEAD~0; touch foreign.txt'",
    ],
)
async def test_normalized_bash_dirty_foreign_edit_blocks(
    guard_harness: GuardHarness, command: str
) -> None:
    (guard_harness.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    event = guard_harness.event(command)
    event.data = {
        "tool_name": "Bash",
        "tool_input": {"command": command},
    }

    response = await guard_harness.handler._evaluate_rules(event)

    assert response.decision == "block"
    assert response.reason is not None
    assert "foreign.txt" in response.reason


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "operation",
    ["checkout -f HEAD", "switch -f --detach HEAD", "switch --discard-changes --detach HEAD"],
)
@pytest.mark.parametrize("directory_form", ["git_option", "cd"])
@pytest.mark.parametrize("location", ["foreign.txt", "sibling/foreign.txt", "sub/foreign.txt"])
@pytest.mark.parametrize("state", ["dirty", "untracked", "clean"])
async def test_forced_branch_change_checks_dirty_ownership(
    guard_harness: GuardHarness,
    tmp_path: Path,
    operation: str,
    directory_form: str,
    location: str,
    state: str,
) -> None:
    harness = guard_harness
    _git(harness.repo, "add", ".gobby/project.json")
    _git(harness.repo, "commit", "-m", "project marker")
    target = tmp_path / "other"
    _git(harness.repo, "worktree", "add", "--detach", str(target), "HEAD")
    (target / "sub").mkdir()
    if state == "untracked":
        location = str(Path(location).with_name("untracked.txt"))
    path = target / location
    path.parent.mkdir(parents=True, exist_ok=True)
    if state != "untracked":
        path.write_text("base\n", encoding="utf-8")
        _git(target, "add", location)
        _git(target, "commit", "-q", "-m", "foreign base")
    if state != "clean":
        path.write_text("foreign change\n", encoding="utf-8")
    SessionVariableManager(harness.db).merge_variables(
        harness.foreign_session.id,
        {
            "task_edited_files": {harness.foreign_task.id: [location]},
            "task_edited_file_checkouts": {harness.foreign_task.id: {str(target): [location]}},
            "session_dirty_files": [location],
            "session_dirty_file_checkouts": {str(target): [location]},
        },
    )
    directory = target / "sub"
    prefix = f"git -C {directory}" if directory_form == "git_option" else f"cd {directory} && git"
    event = harness.event(f"{prefix} {operation}")
    response = await harness.handler._evaluate_rules(event)
    assert event.data["canonical_file_paths"] == [str(target)]
    assert event.data["canonical_tool_kind"] == "write"
    assert response.decision == ("allow" if state == "clean" else "block")
    if state != "clean":
        assert location in (response.reason or "")
        assert harness.foreign_session.ref in (response.reason or "")


@pytest.mark.asyncio
@pytest.mark.parametrize("operation", ["checkout HEAD", "switch --detach HEAD", "switch -c new"])
async def test_nonforce_branch_change_keeps_git_conflict_handling(
    guard_harness: GuardHarness, operation: str
) -> None:
    (guard_harness.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    response = await guard_harness.handler._evaluate_rules(guard_harness.event(f"git {operation}"))
    assert response.decision == "allow"


@pytest.mark.asyncio
@pytest.mark.parametrize("directory_form", ["workdir", "git_option"])
@pytest.mark.parametrize("foreign_worktree", [False, True])
@pytest.mark.parametrize(
    "operation",
    [
        "checkout foreign.txt",
        "checkout HEAD foreign.txt",
        "checkout .",
        "checkout HEAD .",
        "checkout --ours foreign.txt",
    ],
)
@pytest.mark.parametrize("deleted", [False, True])
async def test_checkout_positional_paths_check_foreign_ownership(
    guard_harness: GuardHarness,
    directory_form: str,
    operation: str,
    deleted: bool,
    foreign_worktree: bool,
) -> None:
    harness = guard_harness
    target = harness.repo
    if foreign_worktree:
        # Keep the worktree inside the known project so the unresolved-project
        # external-path fallback cannot disable repository ownership enforcement.
        target = harness.repo / "other"
        _git(harness.repo, "worktree", "add", "--detach", str(target), "HEAD")
        (target / ".gobby").mkdir()
        shutil.copyfile(harness.repo / ".gobby/project.json", target / ".gobby/project.json")
        SessionVariableManager(harness.db).merge_variables(
            harness.foreign_session.id,
            {
                "task_edited_file_checkouts": {
                    harness.foreign_task.id: {str(target): ["foreign.txt"]}
                },
                "session_dirty_file_checkouts": {str(target): ["foreign.txt"]},
            },
        )
    path = target / "foreign.txt"
    if deleted:
        path.unlink()
    else:
        path.write_text("foreign change\n", encoding="utf-8")
    prefix = f"git -C {target}" if directory_form == "git_option" else "git"
    event = harness.event(f"{prefix} {operation}", checkout=target, workdir=target)
    response = await harness.handler._evaluate_rules(event)
    assert response.decision == "block", response.reason
    assert response.reason is not None
    assert "foreign.txt" in response.reason
    assert event.data["canonical_edit_file_paths"] == []


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "operation",
    [
        "checkout -m HEAD",
        "checkout --merge HEAD",
        "checkout -qm HEAD",
        "switch -m --detach HEAD",
        "switch --merge --detach HEAD",
        "switch -qm --detach HEAD",
    ],
)
@pytest.mark.parametrize("dirty", [False, True])
async def test_merge_branch_change_checks_foreign_ownership(
    guard_harness: GuardHarness, operation: str, dirty: bool
) -> None:
    harness = guard_harness
    _git(harness.repo, "add", ".gobby/project.json")
    _git(harness.repo, "commit", "-m", "project marker")
    if dirty:
        (harness.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    event = harness.event(f"git {operation}", workdir=harness.repo)
    response = await harness.handler._evaluate_rules(event)
    assert event.data["canonical_tool_kind"] == "write"
    assert event.data["canonical_file_paths"] == [str(harness.repo)]
    assert response.decision == ("block" if dirty else "allow"), response.reason
    if dirty:
        assert harness.foreign_session.ref in (response.reason or "")


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "operation", ["checkout -f HEAD", "checkout foreign.txt", "checkout -m HEAD"]
)
async def test_checkout_unverified_cwd_reports_unknown_scope(
    guard_harness: GuardHarness, operation: str
) -> None:
    harness = guard_harness
    (harness.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    event = harness.event(f"git {operation}")
    event.cwd = None
    await harness.handler._evaluate_rules(event)
    assert event.data["canonical_repo_mutation_scope_unknown"] is True


@pytest.mark.asyncio
async def test_nonforce_head_checkout_allows_unverified_cwd(guard_harness: GuardHarness) -> None:
    harness = guard_harness
    harness.db.execute(
        "UPDATE rule_definitions SET enabled = (name IN (%s, %s))",
        (RULE_NAME, DIRTY_EDIT_RULE_NAME),
    )
    (harness.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    response = await harness.handler._evaluate_rules(harness.event("git checkout HEAD"))
    assert response.decision == "allow", response.reason


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "command",
    [
        "git --icase-pathspecs checkout FOREIGN.TXT",
        "git -C {repo} --icase-pathspecs checkout HEAD FOREIGN.TXT",
        "GIT_ICASE_PATHSPECS=1 git checkout FOREIGN.TXT",
        "env GIT_ICASE_PATHSPECS=1 git checkout FOREIGN.TXT",
        "git checkout {foreign,owned}.txt",
        "git checkout ~+/foreign.txt",
        "git --icase-pathspecs checkout -- FOREIGN.TXT",
        "git --icase-pathspecs restore FOREIGN.TXT",
        "GIT_ICASE_PATHSPECS=1 git restore FOREIGN.TXT",
        "GIT_ICASE_PATHSPECS+=1 git checkout FOREIGN.TXT",
        "GIT_ICASE_PATHSPECS+=1 git restore FOREIGN.TXT",
        "git checkout -- 'f*.txt'",
        "git checkout HEAD -- 'f*'",
        "git restore 'f*.txt'",
        "git restore '[f]oreign.txt'",
        "git restore -- 'f?reign.txt'",
        "git rm -f 'f*.txt'",
    ],
)
async def test_checkout_opaque_operands_report_unknown_scope(
    guard_harness: GuardHarness, command: str
) -> None:
    harness = guard_harness
    (harness.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    event = harness.event(command.replace("{repo}", str(harness.repo)), workdir=harness.repo)
    await harness.handler._evaluate_rules(event)
    assert event.data["canonical_repo_mutation_scope_unknown"] is True


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "operation",
    [
        "checkout owned.txt",
        "checkout HEAD~0",
        "checkout -",
        "checkout -- owned.txt",
        "restore owned.txt",
        "restore --source=HEAD owned.txt",
        "--icase-pathspecs add owned.txt",
    ],
)
async def test_checkout_literal_operand_controls_allow(
    guard_harness: GuardHarness, operation: str
) -> None:
    harness = guard_harness
    harness.db.execute(
        "UPDATE rule_definitions SET enabled = (name IN (%s, %s))",
        (RULE_NAME, DIRTY_EDIT_RULE_NAME),
    )
    (harness.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    response = await harness.handler._evaluate_rules(
        harness.event(f"git {operation}", workdir=harness.repo)
    )
    assert response.decision == "allow", response.reason


@pytest.mark.asyncio
@pytest.mark.parametrize("shell", ["bash", "zsh"])
async def test_append_icase_prefix_reports_unknown_scope(
    guard_harness: GuardHarness, shell: str
) -> None:
    if shutil.which(shell) is None:
        pytest.skip(f"{shell} is unavailable")
    harness = guard_harness
    (harness.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    result = subprocess.run(
        [shell, "-c", "GIT_ICASE_PATHSPECS+=1 git ls-files FOREIGN.TXT"],
        cwd=harness.repo,
        capture_output=True,
        text=True,
        check=True,
    )
    assert result.stdout.split() == ["foreign.txt"]
    event = harness.event("GIT_ICASE_PATHSPECS+=1 git checkout FOREIGN.TXT", workdir=harness.repo)
    await harness.handler._evaluate_rules(event)
    assert event.data["canonical_repo_mutation_scope_unknown"] is True


@pytest.mark.asyncio
async def test_clean_foreign_edit_is_allowed(guard_harness: GuardHarness) -> None:
    response = await guard_harness.handler._evaluate_rules(guard_harness.edit_event("foreign.txt"))

    assert response.decision == "allow"


@pytest.mark.asyncio
async def test_clean_foreign_edit_releases_stale_entry_for_reedit(
    guard_harness: GuardHarness,
) -> None:
    """A first edit to a clean foreign-named path releases the stale entry (#22471)."""
    first = await guard_harness.handler._evaluate_rules(guard_harness.edit_event("foreign.txt"))
    assert first.decision == "allow"

    variables = SessionVariableManager(guard_harness.db)
    foreign_vars = variables.get_variables(guard_harness.foreign_session.id)
    assert foreign_vars["task_edited_files"][guard_harness.foreign_task.id] == ["foreign.txt"]
    assert foreign_vars["task_edited_file_checkouts"][guard_harness.foreign_task.id] == {
        str(guard_harness.repo): ["foreign.txt"]
    }
    assert not foreign_vars.get("session_dirty_files")

    # The allowed edit lands. The worker's own dirt must not re-arm the released
    # stale entry against the worker's next edit.
    (guard_harness.repo / "foreign.txt").write_text("worker change\n", encoding="utf-8")
    variables.record_edited_files(
        guard_harness.current_session.id,
        ["foreign.txt"],
        checkout_root=str(guard_harness.repo),
    )
    second = await guard_harness.handler._evaluate_rules(guard_harness.edit_event("foreign.txt"))
    assert second.decision == "allow"


@pytest.mark.asyncio
async def test_foreign_entry_committed_then_modified_again_still_blocks_edit(
    guard_harness: GuardHarness,
) -> None:
    """Committing a path does not license the next edit while newer dirt sits on it."""
    (guard_harness.repo / "foreign.txt").write_text("foreign work\n", encoding="utf-8")
    _git(guard_harness.repo, "add", "--", "foreign.txt")
    _git(guard_harness.repo, "commit", "-q", "-m", "foreign work")
    (guard_harness.repo / "foreign.txt").write_text("more foreign work\n", encoding="utf-8")

    response = await guard_harness.handler._evaluate_rules(guard_harness.edit_event("foreign.txt"))

    assert response.decision == "block"
    assert response.reason is not None
    assert "foreign.txt" in response.reason
    variables = SessionVariableManager(guard_harness.db)
    foreign_vars = variables.get_variables(guard_harness.foreign_session.id)
    assert foreign_vars["task_edited_files"][guard_harness.foreign_task.id] == ["foreign.txt"]
    assert foreign_vars["task_edited_file_checkouts"][guard_harness.foreign_task.id] == {
        str(guard_harness.repo): ["foreign.txt"]
    }


@pytest.mark.asyncio
async def test_stale_release_keeps_the_same_path_in_another_checkout(
    guard_harness: GuardHarness,
    tmp_path: Path,
) -> None:
    """A clean path here says nothing about the same path in the owner's other worktree."""
    foreign_checkout = tmp_path / "foreign-checkout"
    _git(
        guard_harness.repo,
        "worktree",
        "add",
        "-q",
        "-b",
        "foreign-worktree",
        str(foreign_checkout),
    )
    variables = SessionVariableManager(guard_harness.db)
    variables.merge_variables(
        guard_harness.foreign_session.id,
        {
            "task_edited_file_checkouts": {
                guard_harness.foreign_task.id: {
                    str(guard_harness.repo): ["foreign.txt"],
                    str(foreign_checkout): ["foreign.txt"],
                }
            },
            "session_dirty_file_checkouts": {
                str(guard_harness.repo): ["foreign.txt"],
                str(foreign_checkout): ["foreign.txt"],
            },
        },
    )
    (foreign_checkout / "foreign.txt").write_text("foreign worktree work\n", encoding="utf-8")

    response = await guard_harness.handler._evaluate_rules(guard_harness.edit_event("foreign.txt"))

    assert response.decision == "allow"
    foreign_vars = variables.get_variables(guard_harness.foreign_session.id)
    assert foreign_vars["task_edited_file_checkouts"][guard_harness.foreign_task.id] == {
        str(guard_harness.repo): ["foreign.txt"],
        str(foreign_checkout): ["foreign.txt"],
    }
    assert foreign_vars["session_dirty_file_checkouts"] == {str(foreign_checkout): ["foreign.txt"]}
    assert foreign_vars["task_edited_files"][guard_harness.foreign_task.id] == ["foreign.txt"]


@pytest.mark.asyncio
async def test_stale_entry_release_failure_is_skipped_and_edit_allows(
    guard_harness: GuardHarness,
) -> None:
    """The release is ledger cleanup: an infra failure leaves the entry and the edit allowed."""

    def failing_release(
        manager: SessionVariableManager,
        session_id: str,
        repo_relative_paths: list[str],
        *,
        checkout_root: str | None = None,
    ) -> list[str]:
        raise psycopg.OperationalError("ledger unavailable")

    with patch.object(SessionVariableManager, "release_session_dirty_files", failing_release):
        response = await guard_harness.handler._evaluate_rules(
            guard_harness.edit_event("foreign.txt")
        )

    assert response.decision == "allow"
    variables = SessionVariableManager(guard_harness.db)
    foreign_vars = variables.get_variables(guard_harness.foreign_session.id)
    assert foreign_vars["task_edited_files"][guard_harness.foreign_task.id] == ["foreign.txt"]


@pytest.mark.asyncio
async def test_unexpected_stale_entry_release_failure_propagates(
    guard_harness: GuardHarness,
) -> None:
    def failing_release(
        manager: SessionVariableManager,
        session_id: str,
        repo_relative_paths: list[str],
        *,
        checkout_root: str | None = None,
    ) -> list[str]:
        raise RuntimeError("programming error")

    with (
        patch.object(SessionVariableManager, "release_session_dirty_files", failing_release),
        pytest.raises(RuntimeError, match="programming error"),
    ):
        await guard_harness.handler._evaluate_rules(guard_harness.edit_event("foreign.txt"))


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("path", "contents"),
    [("owned.txt", "owned change\n"), ("unattributed.txt", "new change\n")],
)
async def test_dirty_edit_allows_own_path_and_blocks_unattributed_path(
    guard_harness: GuardHarness,
    path: str,
    contents: str,
) -> None:
    (guard_harness.repo / path).write_text(contents, encoding="utf-8")
    if path == "owned.txt":
        SessionVariableManager(guard_harness.db).merge_variables(
            guard_harness.current_session.id,
            _content_ledger(guard_harness, guard_harness.current_task, [path]),
        )

    response = await guard_harness.handler._evaluate_rules(guard_harness.edit_event(path))

    assert response.decision == ("allow" if path == "owned.txt" else "block")
    if path == "unattributed.txt":
        assert response.reason is not None
        assert "unattributed.txt — no live session owns it" in response.reason


@pytest.mark.asyncio
async def test_dirty_foreign_path_in_other_checkout_is_allowed(
    guard_harness: GuardHarness,
    tmp_path: Path,
) -> None:
    other_checkout = tmp_path / "other-checkout"
    _git(
        guard_harness.repo,
        "worktree",
        "add",
        "-q",
        "-b",
        "dirty-edit-other-checkout",
        str(other_checkout),
    )
    (other_checkout / "foreign.txt").write_text("other checkout\n", encoding="utf-8")

    response = await guard_harness.handler._evaluate_rules(
        guard_harness.edit_event("foreign.txt", checkout=other_checkout)
    )

    assert response.decision == "allow"


@pytest.mark.asyncio
async def test_completed_foreign_session_leaves_dirty_edit_unowned(
    guard_harness: GuardHarness,
) -> None:
    guard_harness.session_manager.update_status(guard_harness.foreign_session.id, "completed")
    (guard_harness.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")

    response = await guard_harness.handler._evaluate_rules(guard_harness.edit_event("foreign.txt"))

    assert response.decision == "block"
    assert response.reason is not None
    assert "foreign.txt — no live session owns it" in response.reason


@pytest.mark.asyncio
async def test_tool_cwd_relative_dirty_foreign_edit_blocks(guard_harness: GuardHarness) -> None:
    nested = guard_harness.repo / "nested"
    nested.mkdir()
    nested_file = nested / "foreign.txt"
    nested_file.write_text("base\n", encoding="utf-8")
    _git(guard_harness.repo, "add", "--", "nested/foreign.txt")
    _git(guard_harness.repo, "commit", "-q", "-m", "add nested file")
    SessionVariableManager(guard_harness.db).merge_variables(
        guard_harness.foreign_session.id,
        {
            "task_edited_file_checkouts": {
                guard_harness.foreign_task.id: {
                    str(guard_harness.repo): ["nested/foreign.txt"],
                }
            },
            "session_dirty_file_checkouts": {
                str(guard_harness.repo): ["nested/foreign.txt"],
            },
        },
    )
    nested_file.write_text("dirty\n", encoding="utf-8")

    response = await guard_harness.handler._evaluate_rules(
        guard_harness.edit_event(
            "foreign.txt",
            cwd=guard_harness.repo,
            workdir=nested,
        )
    )

    assert response.decision == "block"
    assert response.reason is not None
    assert "nested/foreign.txt" in response.reason


@pytest.mark.asyncio
@pytest.mark.parametrize("event_kind", ["noncanonical", "outside-checkout"])
async def test_skipped_mutations_do_not_inspect_dirty_files(
    guard_harness: GuardHarness,
    tmp_path: Path,
    event_kind: str,
) -> None:
    event = (
        guard_harness.event("gcode search foreign")
        if event_kind == "noncanonical"
        else guard_harness.edit_event(str(tmp_path / "outside.txt"))
    )

    with patch.object(daemon_git, "status", new_callable=AsyncMock) as mock_status:
        response = await guard_harness.handler._evaluate_rules(event)

    assert response.decision == "allow"
    mock_status.assert_not_awaited()


@pytest.mark.asyncio
async def test_foreign_conflict_verifies_only_candidate_paths(
    guard_harness: GuardHarness,
) -> None:
    """Git is asked about the foreign-claimed path only, never the whole tree."""
    (guard_harness.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    (guard_harness.repo / "owned.txt").write_text("owned change\n", encoding="utf-8")
    (guard_harness.repo / "unrelated.txt").write_text("noise\n", encoding="utf-8")
    real_status = daemon_git.status
    inspected: list[set[str]] = []

    async def spy_status(
        cwd: str | Path,
        paths: Collection[str] = (),
        *,
        timeout: float = 10.0,
        env: Mapping[str, str] | None = None,
    ) -> GitResult:
        inspected.append(set(paths))
        return await real_status(cwd, paths, timeout=timeout, env=env)

    with patch.object(daemon_git, "status", side_effect=spy_status):
        response = await guard_harness.handler._evaluate_rules(
            guard_harness.edit_event("foreign.txt")
        )

    assert response.decision == "block"
    assert inspected == [{"foreign.txt"}]


@pytest.mark.asyncio
async def test_unverifiable_foreign_candidate_blocks(guard_harness: GuardHarness) -> None:
    async def timed_out_status(
        cwd: str | Path,
        paths: Collection[str] = (),
        *,
        timeout: float = 10.0,
        env: Mapping[str, str] | None = None,
    ) -> GitTimeout:
        del cwd, paths, env
        return GitTimeout(status="timeout", argv=("git", "status"), timeout=timeout)

    with patch.object(daemon_git, "status", side_effect=timed_out_status):
        response = await guard_harness.handler._evaluate_rules(
            guard_harness.edit_event("foreign.txt")
        )

    assert response.decision == "block"
    assert response.reason is not None
    assert "could not verify" in response.reason
    assert "foreign.txt" in response.reason


@pytest.mark.asyncio
async def test_shell_git_status_after_external_commit_reconciles_dirt_and_keeps_attribution(
    guard_harness: GuardHarness,
) -> None:
    """A commit made outside the hooks clears session dirt on the next git command."""
    (guard_harness.repo / "owned.txt").write_text("committed elsewhere\n", encoding="utf-8")
    _git(guard_harness.repo, "add", "--", "owned.txt")
    _git(guard_harness.repo, "commit", "-q", "-m", "external commit", "--", "owned.txt")
    event = guard_harness.event("git status")
    event.event_type = HookEventType.AFTER_TOOL
    event.data["tool_output"] = "nothing to commit, working tree clean"
    event.metadata["is_failure"] = False

    response = await guard_harness.handler._evaluate_rules(event)

    assert response.decision == "allow"
    variables = SessionVariableManager(guard_harness.db).get_variables(
        guard_harness.current_session.id
    )
    assert "owned.txt" not in variables["session_dirty_files"]
    assert variables["task_edited_files"][guard_harness.current_task.id] == ["owned.txt"]


@pytest.mark.asyncio
async def test_dirty_edit_ownership_inspection_failure_blocks(
    guard_harness: GuardHarness,
) -> None:
    (guard_harness.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")

    with patch(
        "gobby.workflows.commit_guard._live_path_owners",
        side_effect=DirtyEditOwnershipInspectionError("database unavailable"),
    ):
        response = await guard_harness.handler._evaluate_rules(
            guard_harness.edit_event("foreign.txt")
        )

    assert response.decision == "block"
    assert response.reason is not None
    assert "could not verify dirty-path ownership" in response.reason
    assert "database unavailable" in response.reason
    assert "retry" in response.reason


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("failure", "cause"),
    [
        (PoolTimeout("connection pool timeout"), "connection pool timeout"),
        (
            DirtyEditOwnershipInspectionError(
                "git rev-parse --show-toplevel failed: permission denied"
            ),
            "git rev-parse --show-toplevel failed: permission denied",
        ),
    ],
    ids=["pool-timeout", "git-rev-parse-failure"],
)
async def test_dirty_edit_inspection_failure_names_cause_and_retry(
    guard_harness: GuardHarness,
    failure: Exception,
    cause: str,
) -> None:
    event = guard_harness.edit_event("foreign.txt")
    event.data.update(
        {
            "canonical_tool_kind": "write",
            "canonical_repo_mutation": True,
            "canonical_file_paths": ["foreign.txt"],
        }
    )
    with patch(
        "gobby.workflows.commit_guard._live_path_owners", side_effect=failure
    ) as inspect_owners:
        reason = await foreign_dirty_edit_conflict(
            guard_harness.db,
            event,
            session_id=guard_harness.current_session.id,
            project_id=guard_harness.project.id,
            project_path=str(guard_harness.repo),
        )

    inspect_owners.assert_called_once()
    assert "could not verify dirty-path ownership" in reason
    assert cause in reason
    assert "Fix that cause" in reason
    assert "retry once the daemon and repository are available" in reason


@pytest.mark.asyncio
async def test_unexpected_dirty_edit_ownership_inspection_failure_propagates(
    guard_harness: GuardHarness,
) -> None:
    (guard_harness.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")

    with (
        patch(
            "gobby.workflows.commit_guard._live_path_owners",
            side_effect=RuntimeError("programming error"),
        ),
        pytest.raises(RuntimeError, match="programming error"),
    ):
        await guard_harness.handler._evaluate_rules(guard_harness.edit_event("foreign.txt"))


@pytest.mark.asyncio
@pytest.mark.parametrize("tool_name", ["functions.apply_patch", "Write"])
@pytest.mark.parametrize("placement", ["tool_input", "event"])
async def test_commit_text_in_non_shell_tool_data_is_allowed(
    guard_harness: GuardHarness, tool_name: str, placement: str
) -> None:
    command = "git " + "commit -m $(uv run pytest)"
    event = guard_harness.event(command)
    event.data["tool_name"] = tool_name
    if placement == "event":
        event.data["tool_input"] = {"content": command}
        event.data["command"] = command

    response = await guard_harness.handler._evaluate_rules(event)

    assert response.decision == "allow"


_ROLE_PROSE_PATCH = """*** Begin Patch
*** Add File: tests/test_role_prose.py
+ROLE_PROSE = "Use git commit --only -- <paths> for ordinary commits."
+
+
+def test_role_prose_names_the_scoped_commit() -> None:
+    # Run git commit -m 'wip' only after staging owned paths.
+    assert "git commit --only" in ROLE_PROSE
*** End Patch
"""


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("tool_name", "tool_input"),
    [
        ("functions.apply_patch", {"patch": _ROLE_PROSE_PATCH}),
        ("Write", {"patch": _ROLE_PROSE_PATCH, "file_path": "tests/test_role_prose.py"}),
    ],
    ids=["codex-apply-patch", "normalized-write"],
)
async def test_commit_prose_in_patch_content_allows_while_a_real_commit_blocks(
    guard_harness: GuardHarness, tool_name: str, tool_input: dict[str, str]
) -> None:
    (guard_harness.repo / "owned.txt").write_text("current change\n", encoding="utf-8")
    (guard_harness.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    _git(guard_harness.repo, "add", "--", "owned.txt", "foreign.txt")
    patch_event = guard_harness.event("", workdir=guard_harness.repo)
    patch_event.data["tool_name"] = tool_name
    patch_event.data["tool_input"] = tool_input

    patch_response = await guard_harness.handler.evaluate_async(patch_event)
    commit_response = await guard_harness.handler.evaluate_async(
        guard_harness.event("git commit -m 'unsafe'", workdir=guard_harness.repo)
    )

    assert patch_response.decision == "allow"
    assert commit_response.decision == "block"
    assert commit_response.reason is not None
    assert "foreign.txt" in commit_response.reason


@pytest.mark.asyncio
async def test_unscoped_commit_blocks_foreign_staged_path_with_owner_diagnostic(
    guard_harness: GuardHarness,
) -> None:
    (guard_harness.repo / "owned.txt").write_text("current change\n", encoding="utf-8")
    (guard_harness.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    _git(guard_harness.repo, "add", "--", "owned.txt", "foreign.txt")

    response = await guard_harness.handler._evaluate_rules(
        guard_harness.event("git commit -m 'unsafe'", workdir=guard_harness.repo)
    )

    assert response.decision == "block"
    assert response.reason is not None
    assert "foreign.txt" in response.reason
    assert guard_harness.foreign_session.ref in response.reason
    assert f"#{guard_harness.foreign_task.seq_num}" in response.reason
    assert "gobby-agents:send_message" in response.reason
    assert "ask each owner with `gobby-agents:send_message` to commit first" in response.reason
    assert "git commit --only --" in response.reason
    assert set(_git(guard_harness.repo, "diff", "--cached", "--name-only").splitlines()) == {
        "foreign.txt",
        "owned.txt",
    }


@pytest.mark.asyncio
async def test_commit_uses_tool_workdir_checkout(
    guard_harness: GuardHarness,
    tmp_path: Path,
) -> None:
    external_repo = tmp_path / "external-repo"
    external_repo.mkdir()
    _git(external_repo, "init", "-q")
    _git(external_repo, "config", "user.email", "tests@gobby.local")
    _git(external_repo, "config", "user.name", "Gobby Tests")
    (external_repo / "foreign.txt").write_text("external base\n", encoding="utf-8")
    _git(external_repo, "add", "--", "foreign.txt")
    _git(external_repo, "commit", "-q", "-m", "external base")
    (external_repo / "foreign.txt").write_text("external staged\n", encoding="utf-8")
    _git(external_repo, "add", "--", "foreign.txt")

    (guard_harness.repo / "foreign.txt").write_text("project staged\n", encoding="utf-8")
    _git(guard_harness.repo, "add", "--", "foreign.txt")

    response = await guard_harness.handler._evaluate_rules(
        guard_harness.event("git commit -m external", workdir=external_repo)
    )

    assert response.decision == "allow"
    assert _git(guard_harness.repo, "diff", "--cached", "--name-only") == "foreign.txt"


@pytest.mark.asyncio
async def test_commit_from_non_git_tool_workdir_falls_through(
    guard_harness: GuardHarness,
    tmp_path: Path,
) -> None:
    non_repo = tmp_path / "not-a-repository"
    non_repo.mkdir()
    (guard_harness.repo / "foreign.txt").write_text("project staged\n", encoding="utf-8")
    _git(guard_harness.repo, "add", "--", "foreign.txt")

    response = await guard_harness.handler._evaluate_rules(
        guard_harness.event("git commit -m invalid", workdir=non_repo)
    )

    assert response.decision == "allow"


@pytest.mark.asyncio
async def test_unverifiable_scoped_commit_names_the_git_failure(
    guard_harness: GuardHarness,
    tmp_path: Path,
) -> None:
    # `-F <file>` written after `--` is a pathspec, so a message file outside
    # the checkout makes the ownership query's `git ls-files` fail. The block
    # has to name that: "retry once the daemon is available" on its own sends
    # the caller round a loop no retry can break.
    outside_message = tmp_path / "outside-message.txt"
    outside_message.write_text("subject\n", encoding="utf-8")

    response = await guard_harness.handler._evaluate_rules(
        guard_harness.event(f"git commit --only -- owned.txt -F {outside_message}")
    )

    assert response.decision == "block"
    assert response.reason is not None
    assert "could not verify staged-path ownership" in response.reason
    assert "outside repository" in response.reason


@pytest.mark.asyncio
async def test_unscoped_commit_blocks_awaiting_handoff_owner(
    guard_harness: GuardHarness,
) -> None:
    guard_harness.session_manager.update_status(
        guard_harness.foreign_session.id,
        "awaiting_handoff",
    )
    (guard_harness.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    _git(guard_harness.repo, "add", "--", "foreign.txt")

    response = await guard_harness.handler._evaluate_rules(
        guard_harness.event("git commit -m 'unsafe during handoff'")
    )

    assert response.decision == "block"
    assert response.reason is not None
    assert "foreign.txt" in response.reason
    assert guard_harness.foreign_session.ref in response.reason
    assert f"#{guard_harness.foreign_task.seq_num}" in response.reason


@pytest.mark.asyncio
async def test_unscoped_commit_reports_every_foreign_staged_path(
    guard_harness: GuardHarness,
) -> None:
    foreign_paths = [f"foreign-{index}.txt" for index in range(6)]
    for path in foreign_paths:
        (guard_harness.repo / path).write_text(f"foreign change for {path}\n", encoding="utf-8")
    _git(guard_harness.repo, "add", "--", *foreign_paths)
    SessionVariableManager(guard_harness.db).merge_variables(
        guard_harness.foreign_session.id,
        {
            "task_edited_files": {guard_harness.foreign_task.id: foreign_paths},
            "task_edited_file_checkouts": {
                guard_harness.foreign_task.id: {
                    str(guard_harness.repo): foreign_paths,
                }
            },
            "session_dirty_files": foreign_paths,
            "session_dirty_file_checkouts": {
                str(guard_harness.repo): foreign_paths,
            },
        },
    )

    response = await guard_harness.handler._evaluate_rules(
        guard_harness.event("git commit -m 'unsafe shared-index commit'")
    )

    assert response.decision == "block"
    assert response.reason is not None
    assert all(path in response.reason for path in foreign_paths)
    assert guard_harness.foreign_session.ref in response.reason
    assert f"#{guard_harness.foreign_task.seq_num}" in response.reason
    assert set(_git(guard_harness.repo, "diff", "--cached", "--name-only").splitlines()) == set(
        foreign_paths
    )


@pytest.mark.asyncio
async def test_same_relative_path_commits_from_separate_worktrees(
    guard_harness: GuardHarness,
    tmp_path: Path,
) -> None:
    foreign_checkout = tmp_path / "foreign-checkout"
    _git(
        guard_harness.repo,
        "worktree",
        "add",
        "-q",
        "-b",
        "foreign-checkout",
        str(foreign_checkout),
    )
    variables = SessionVariableManager(guard_harness.db)
    variables.merge_variables(
        guard_harness.current_session.id,
        {
            "task_edited_files": {guard_harness.current_task.id: ["foreign.txt"]},
            "task_edited_file_checkouts": {
                guard_harness.current_task.id: {
                    str(guard_harness.repo): ["foreign.txt"],
                }
            },
            "session_dirty_files": ["foreign.txt"],
            "session_dirty_file_checkouts": {
                str(guard_harness.repo): ["foreign.txt"],
            },
        },
    )
    variables.merge_variables(
        guard_harness.foreign_session.id,
        {
            "task_edited_files": {guard_harness.foreign_task.id: ["foreign.txt"]},
            "task_edited_file_checkouts": {
                guard_harness.foreign_task.id: {
                    str(foreign_checkout): ["foreign.txt"],
                }
            },
            "session_dirty_files": ["foreign.txt"],
            "session_dirty_file_checkouts": {
                str(foreign_checkout): ["foreign.txt"],
            },
        },
    )

    (guard_harness.repo / "foreign.txt").write_text("current checkout\n", encoding="utf-8")
    (foreign_checkout / "foreign.txt").write_text("foreign checkout\n", encoding="utf-8")
    _git(guard_harness.repo, "add", "--", "foreign.txt")
    _git(foreign_checkout, "add", "--", "foreign.txt")

    current_response = await guard_harness.handler._evaluate_rules(
        guard_harness.event("git commit -m 'current checkout'")
    )
    foreign_response = await guard_harness.handler._evaluate_rules(
        guard_harness.event(
            "git commit -m 'foreign checkout'",
            session=guard_harness.foreign_session,
            checkout=foreign_checkout,
        )
    )

    assert current_response.decision == "allow"
    assert foreign_response.decision == "allow"
    _git(guard_harness.repo, "commit", "-q", "-m", "current checkout")
    _git(foreign_checkout, "commit", "-q", "-m", "foreign checkout")
    assert _git(guard_harness.repo, "show", "HEAD:foreign.txt") == "current checkout"
    assert _git(foreign_checkout, "show", "HEAD:foreign.txt") == "foreign checkout"


@pytest.mark.asyncio
@pytest.mark.parametrize("sidecar", ["original.orig", "original.rej", "original.rej.~1~"])
async def test_literal_patch_refuses_foreign_owned_sidecars(
    guard_harness: GuardHarness, sidecar: str
) -> None:
    h = guard_harness
    (h.repo / "source").mkdir()
    (h.repo / "source/original").write_text("before\n", encoding="utf-8")
    relative = f"source/{sidecar}"
    (h.repo / relative).write_text("foreign sidecar\n", encoding="utf-8")
    (h.repo / "change.patch").write_text(
        "--- original\n+++ original\n@@ -1 +1 @@\n-before\n+after\n", encoding="utf-8"
    )
    SessionVariableManager(h.db).merge_variables(
        h.foreign_session.id,
        {
            "session_dirty_files": [relative],
            "session_dirty_file_checkouts": {str(h.repo): [relative]},
            "task_edited_files": {h.foreign_task.id: [relative]},
            "task_edited_file_checkouts": {h.foreign_task.id: {str(h.repo): [relative]}},
        },
    )

    response = await h.handler._evaluate_rules(
        h.event("patch -g0 -z.orig -V numbered source/original change.patch")
    )

    assert response.decision == "block"
    assert relative in (response.reason or "")
    assert h.foreign_session.ref in (response.reason or "")


@pytest.mark.asyncio
@pytest.mark.parametrize("definition_name", ["fixture-coordinator", "fixture-controller"])
@pytest.mark.parametrize("exempt", [False, True])
async def test_definition_exemption_controls_actual_foreign_staged_commit(
    guard_harness: GuardHarness, definition_name: str, exempt: bool
) -> None:
    h = guard_harness
    AgentDefinitionManager(h.db).create(
        name=definition_name,
        source="installed",
        project_id=h.project.id,
        definition_json=json.dumps(
            {
                "name": definition_name,
                "prompts": {"agent": "Handle the assigned work."},
                "workflows": {
                    "rule_selectors": {
                        "include": ["tag:default"],
                        "exclude": [f"name:{RULE_NAME}"] if exempt else [],
                    }
                },
            },
        ),
    )
    SessionVariableManager(h.db).merge_variables(
        h.current_session.id, {"_agent_type": definition_name}
    )
    (h.repo / "owned.txt").write_text("current change\n", encoding="utf-8")
    (h.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    _git(h.repo, "add", "--", "owned.txt", "foreign.txt")
    original_head = _git(h.repo, "rev-parse", "HEAD")

    response = await h.handler._evaluate_rules(h.event("git commit -m 'selected'"))

    assert response.decision == ("allow" if exempt else "block"), response.reason
    if exempt:
        _git(h.repo, "commit", "-m", "selected")
        assert _git(h.repo, "show", "HEAD:foreign.txt") == "foreign change"
        assert _git(h.repo, "show", "HEAD:owned.txt") == "current change"
        assert _git(h.repo, "diff", "--cached", "--name-only") == ""
    else:
        assert _git(h.repo, "rev-parse", "HEAD") == original_head
        assert set(_git(h.repo, "diff", "--cached", "--name-only").splitlines()) == {
            "foreign.txt",
            "owned.txt",
        }


@pytest.mark.asyncio
async def test_owned_path_only_commit_succeeds_and_preserves_foreign_index_entry(
    guard_harness: GuardHarness,
) -> None:
    (guard_harness.repo / "owned.txt").write_text("current change\n", encoding="utf-8")
    (guard_harness.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    (guard_harness.repo / "unowned.txt").write_text("unowned change\n", encoding="utf-8")
    _git(guard_harness.repo, "add", "--", "owned.txt", "foreign.txt", "unowned.txt")
    command = "git commit --only -m 'scoped' -- owned.txt"

    response = await guard_harness.handler._evaluate_rules(guard_harness.event(command))
    assert response.decision == "allow"

    _git(guard_harness.repo, "commit", "--only", "-m", "scoped", "--", "owned.txt")

    assert _git(guard_harness.repo, "show", "HEAD:owned.txt") == "current change"
    assert _git(guard_harness.repo, "show", "HEAD:foreign.txt") == "base foreign"
    assert set(_git(guard_harness.repo, "diff", "--cached", "--name-only").splitlines()) == {
        "foreign.txt",
        "unowned.txt",
    }


@pytest.mark.asyncio
async def test_foreign_path_only_commit_is_blocked(guard_harness: GuardHarness) -> None:
    (guard_harness.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    _git(guard_harness.repo, "add", "--", "foreign.txt")

    response = await guard_harness.handler._evaluate_rules(
        guard_harness.event("git commit --only -m 'wrong owner' -- foreign.txt")
    )

    assert response.decision == "block"
    assert response.reason is not None
    assert "foreign.txt" in response.reason
    assert _git(guard_harness.repo, "diff", "--cached", "--name-only") == "foreign.txt"


@pytest.mark.asyncio
async def test_clean_foreign_pathspec_commit_is_allowed_and_releases_stale_entry(
    guard_harness: GuardHarness,
) -> None:
    """A clean foreign-named path is not a pathspec commit conflict (#22471)."""
    response = await guard_harness.handler._evaluate_rules(
        guard_harness.event("git commit -m 'stale entry' -- foreign.txt")
    )

    assert response.decision == "allow"
    variables = SessionVariableManager(guard_harness.db)
    foreign_vars = variables.get_variables(guard_harness.foreign_session.id)
    assert foreign_vars["task_edited_files"][guard_harness.foreign_task.id] == ["foreign.txt"]
    assert foreign_vars["task_edited_file_checkouts"][guard_harness.foreign_task.id] == {
        str(guard_harness.repo): ["foreign.txt"]
    }
    assert not foreign_vars.get("session_dirty_files")


@pytest.mark.asyncio
async def test_dirty_foreign_pathspec_commit_still_blocked_and_entry_retained(
    guard_harness: GuardHarness,
) -> None:
    """Real uncommitted foreign dirt keeps its ledger entry and blocks the commit."""
    (guard_harness.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    _git(guard_harness.repo, "add", "--", "foreign.txt")
    variables = SessionVariableManager(guard_harness.db)

    response = await guard_harness.handler._evaluate_rules(
        guard_harness.event("git commit --only -m 'foreign dirt' -- foreign.txt")
    )

    assert response.decision == "block"
    assert response.reason is not None
    assert "foreign.txt" in response.reason
    foreign_vars = variables.get_variables(guard_harness.foreign_session.id)
    assert foreign_vars["task_edited_files"][guard_harness.foreign_task.id] == ["foreign.txt"]
    assert foreign_vars["task_edited_file_checkouts"][guard_harness.foreign_task.id] == {
        str(guard_harness.repo): ["foreign.txt"]
    }


@pytest.mark.asyncio
async def test_successful_owner_commit_releases_dirt_and_keeps_attribution(
    guard_harness: GuardHarness,
) -> None:
    (guard_harness.repo / "owned.txt").write_text("committed by owner\n", encoding="utf-8")
    _git(guard_harness.repo, "add", "--", "owned.txt")
    output = _git(
        guard_harness.repo,
        "commit",
        "--only",
        "-m",
        "owner commit",
        "--",
        "owned.txt",
    )
    event = guard_harness.event("git commit --only -m 'owner commit' -- owned.txt")
    event.event_type = HookEventType.AFTER_TOOL
    event.data["tool_output"] = output
    event.metadata["is_failure"] = False

    response = await guard_harness.handler._evaluate_rules(event)

    assert response.decision == "allow"
    variables = SessionVariableManager(guard_harness.db).get_variables(
        guard_harness.current_session.id
    )
    assert "owned.txt" not in variables["session_dirty_files"]
    assert variables["task_edited_files"][guard_harness.current_task.id] == ["owned.txt"]


@pytest.mark.asyncio
async def test_completed_foreign_session_does_not_block_commit(
    guard_harness: GuardHarness,
) -> None:
    guard_harness.session_manager.update_status(
        guard_harness.foreign_session.id,
        "completed",
    )
    (guard_harness.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    _git(guard_harness.repo, "add", "--", "foreign.txt")

    response = await guard_harness.handler._evaluate_rules(
        guard_harness.event("git commit -m 'active owners only'")
    )

    assert response.decision == "allow"


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "pathspec",
    [
        "'*.py'",
        "'[ab].py'",
        "':/'",
        "':(glob)**/*.py'",
        "*.py",
        "[ab].py",
        "{a,b}.py",
        "sub/{a,b}.py",
        "?.py",
        "'b\\.py'",
        "b.py",
    ],
)
@pytest.mark.parametrize("delimiter", ["-- ", ""])
async def test_pattern_pathspec_refuses_foreign_dirty_python_file(
    guard_harness: GuardHarness, pathspec: str, delimiter: str
) -> None:
    for relative in ("a.py", "b.py", "sub/a.py", "sub/b.py"):
        path = guard_harness.repo / relative
        path.parent.mkdir(exist_ok=True)
        path.write_text("base\n", encoding="utf-8")
    _git(guard_harness.repo, "add", "--", "a.py", "b.py", "sub")
    _git(guard_harness.repo, "commit", "-q", "-m", "python fixtures")
    variables = SessionVariableManager(guard_harness.db)
    variables.merge_variables(
        guard_harness.foreign_session.id,
        {
            "task_edited_files": {guard_harness.foreign_task.id: ["b.py", "sub/b.py"]},
            "task_edited_file_checkouts": {
                guard_harness.foreign_task.id: {str(guard_harness.repo): ["b.py", "sub/b.py"]}
            },
            "session_dirty_files": ["b.py", "sub/b.py"],
            "session_dirty_file_checkouts": {str(guard_harness.repo): ["b.py", "sub/b.py"]},
        },
    )
    (guard_harness.repo / "b.py").write_text("foreign change\n", encoding="utf-8")
    (guard_harness.repo / "sub/b.py").write_text("foreign change\n", encoding="utf-8")

    response = await guard_harness.handler._evaluate_rules(
        guard_harness.event(f"git commit --only -m pattern {delimiter}{pathspec}")
    )
    assert response.decision == "block"
    assert response.reason


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "command,stage_foreign",
    [
        ("git commit -a -m x", False),
        ("git commit -am x", False),
        ("git commit --include -m x -- owned.txt", True),
        ("git commit -im x owned.txt", True),
        ("git commit -m x --pathspec-from-file=files.txt", False),
        ("git --icase-pathspecs commit -m x -- FOREIGN.TXT", False),
        ("GIT_ICASE_PATHSPECS=1 git commit -m x -- FOREIGN.TXT", False),
    ],
)
async def test_commit_selection_modes_cannot_hide_foreign_dirty_paths(
    guard_harness: GuardHarness, command: str, stage_foreign: bool
) -> None:
    (guard_harness.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    (guard_harness.repo / "owned.txt").write_text("owned change\n", encoding="utf-8")
    (guard_harness.repo / "files.txt").write_text("foreign.txt\n", encoding="utf-8")
    if stage_foreign:
        _git(guard_harness.repo, "add", "--", "foreign.txt")
    response = await guard_harness.handler._evaluate_rules(guard_harness.event(command))
    assert response.decision == "block"
    assert response.reason


@pytest.mark.asyncio
@pytest.mark.parametrize("message", ["*.py", "{a,b}"])
async def test_positional_owned_path_preserves_pattern_message_data(
    guard_harness: GuardHarness, message: str
) -> None:
    (guard_harness.repo / "owned.txt").write_text("owned change\n", encoding="utf-8")
    (guard_harness.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    command = f"git commit -m '{message}' owned.txt"
    response = await guard_harness.handler._evaluate_rules(guard_harness.event(command))
    assert response.decision == "allow"
    invocations = parse_git_commit_invocations(command)
    assert len(invocations) == 1
    assert invocations[0].pathspecs == ("owned.txt",)
    assert not invocations[0].cwd_unverified


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("setup", "shell"),
    [
        ("export GIT_ICASE_PATHSPECS=1;", "bash"),
        ("export GIT_ICASE_PATHSPECS=1 &&", "bash"),
        ("set -a; GIT_ICASE_PATHSPECS=1;", "bash"),
        ("declare -x GIT_ICASE_PATHSPECS=1;", "bash"),
        ("! export GIT_ICASE_PATHSPECS=1;", "bash"),
        ("set -a; read GIT_ICASE_PATHSPECS <<< 1;", "bash"),
        ("set -a; printf -v GIT_ICASE_PATHSPECS 1;", "bash"),
        ("set -a; let GIT_ICASE_PATHSPECS=1;", "bash"),
        ('set -a; : "${GIT_ICASE_PATHSPECS:=1}";', "bash"),
        ("set -o allexport; read GIT_ICASE_PATHSPECS <<< 1;", "bash"),
        ("shopt -os allexport; read GIT_ICASE_PATHSPECS <<< 1;", "bash"),
        ("shopt -s -o allexport; read GIT_ICASE_PATHSPECS <<< 1;", "bash"),
        ("x=PATHSPECS; export GIT_ICASE_$x=1;", "bash"),
        ('n=GIT_ICASE_PATHSPECS; export "$n=1";', "bash"),
        ('n=GIT_ICASE_PATHSPECS; declare -x "$n"=1;', "bash"),
        ("export GIT_{ICASE,X}_PATHSPECS=1;", "bash"),
        ("export $(echo GIT_ICASE_PATHSPECS)=1;", "bash"),
        ("setopt allexport; read GIT_ICASE_PATHSPECS <<< 1;", "zsh"),
        ("setopt ALL_EXPORT; read GIT_ICASE_PATHSPECS <<< 1;", "zsh"),
        ("setopt -a; read GIT_ICASE_PATHSPECS <<< 1;", "zsh"),
        ("set -o ALL_EXPORT; read GIT_ICASE_PATHSPECS <<< 1;", "zsh"),
        ("set -o all_export; read GIT_ICASE_PATHSPECS <<< 1;", "zsh"),
        ("unsetopt noallexport; read GIT_ICASE_PATHSPECS <<< 1;", "zsh"),
        ("set +o noallexport; read GIT_ICASE_PATHSPECS <<< 1;", "zsh"),
        ("integer -x GIT_ICASE_PATHSPECS=1;", "zsh"),
        ("x=PATHSPECS; export GIT_ICASE_$x=1;", "zsh"),
        ('n=GIT_ICASE_PATHSPECS; export "$n=1";', "zsh"),
        ('n=GIT_ICASE_PATHSPECS; declare -x "$n"=1;', "zsh"),
        ("export GIT_{ICASE,X}_PATHSPECS=1;", "zsh"),
        ("export $(echo GIT_ICASE_PATHSPECS)=1;", "zsh"),
    ],
)
async def test_exported_pathspec_mode_refuses_foreign_capture(
    guard_harness: GuardHarness, setup: str, shell: str
) -> None:
    if shutil.which(shell) is None:
        pytest.skip(f"{shell} is unavailable")
    (guard_harness.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    command = f"{setup} git commit --only -m x -- FOREIGN.TXT"
    response = await guard_harness.handler._evaluate_rules(guard_harness.event(command))
    subprocess.run([shell, "-c", command], cwd=guard_harness.repo, capture_output=True, check=True)
    assert _git(guard_harness.repo, "show", "--format=", "--name-only", "HEAD") == "foreign.txt"
    assert response.decision == "block"


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "command",
    [
        "export GIT_EDITOR=true; git commit -m x -- owned.txt",
        "GIT_AUTHOR_DATE=2026-01-01T00:00:00 git commit -m x owned.txt",
        "! true; git commit -m x owned.txt",
        "set -e; git commit -m x owned.txt",
        "set -euo pipefail; git commit -m x owned.txt",
    ],
)
async def test_unrelated_git_environment_preserves_owned_only_commit(
    guard_harness: GuardHarness, command: str
) -> None:
    (guard_harness.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    (guard_harness.repo / "owned.txt").write_text("owned change\n", encoding="utf-8")
    response = await guard_harness.handler._evaluate_rules(guard_harness.event(command))
    assert response.decision == "allow"
    subprocess.run(["bash", "-c", command], cwd=guard_harness.repo, capture_output=True, check=True)
    assert _git(guard_harness.repo, "show", "--format=", "--name-only", "HEAD") == "owned.txt"


@pytest.mark.asyncio
@pytest.mark.parametrize("selection", ["inline", "exported", "options", "chdir", "negated"])
async def test_linked_worktree_selector_refuses_foreign_capture(
    guard_harness: GuardHarness, tmp_path: Path, selection: str
) -> None:
    linked = tmp_path / "linked"
    _git(guard_harness.repo, "worktree", "add", "--detach", str(linked))
    (guard_harness.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    root = shlex.quote(str(guard_harness.repo))
    git_dir = shlex.quote(str(guard_harness.repo / ".git"))
    prefixes = {
        "inline": f"GIT_DIR={git_dir} GIT_WORK_TREE={root} git",
        "exported": f"export GIT_DIR={git_dir} GIT_WORK_TREE={root}; git",
        "negated": f"! export GIT_DIR={git_dir} GIT_WORK_TREE={root}; git",
        "options": f"git --git-dir={git_dir} --work-tree={root}",
        "chdir": f"git -C {root}",
    }
    command = f"{prefixes[selection]} commit -a -m x"
    response = await guard_harness.handler._evaluate_rules(
        guard_harness.event(command, workdir=linked)
    )
    subprocess.run(["bash", "-c", command], cwd=linked, capture_output=True, check=True)
    assert _git(guard_harness.repo, "show", "--format=", "--name-only", "HEAD") == "foreign.txt"
    assert response.decision == "block"


@pytest.mark.asyncio
async def test_git_c_worktree_commit_does_not_inspect_primary_index(
    guard_harness: GuardHarness,
    tmp_path: Path,
) -> None:
    worktree = tmp_path / "agent-worktree"
    _git(
        guard_harness.repo,
        "worktree",
        "add",
        "-q",
        "-b",
        "agent-worktree",
        str(worktree),
    )
    (guard_harness.repo / "foreign.txt").write_text("staged on primary\n", encoding="utf-8")
    _git(guard_harness.repo, "add", "--", "foreign.txt")

    response = await guard_harness.handler._evaluate_rules(
        guard_harness.event(f"git -C {worktree} commit -m 'worktree commit'")
    )

    assert response.decision == "allow"
    assert set(_git(guard_harness.repo, "diff", "--cached", "--name-only").splitlines()) == {
        "foreign.txt"
    }


@pytest.mark.asyncio
@pytest.mark.parametrize("separator", [" && ", ";", "\n"])
@pytest.mark.parametrize("commit_foreign_checkout", [False, True])
async def test_shell_cd_commit_inspects_actual_checkout(
    guard_harness: GuardHarness,
    tmp_path: Path,
    separator: str,
    commit_foreign_checkout: bool,
) -> None:
    worktree = tmp_path / "agent worktree"
    _git(guard_harness.repo, "worktree", "add", "-q", "-b", "shell-cd", str(worktree))
    variables = SessionVariableManager(guard_harness.db)
    variables.merge_variables(
        guard_harness.current_session.id,
        {
            "task_edited_files": {guard_harness.current_task.id: ["foreign.txt"]},
            "task_edited_file_checkouts": {
                guard_harness.current_task.id: {str(worktree): ["foreign.txt"]},
            },
            "session_dirty_files": ["foreign.txt"],
            "session_dirty_file_checkouts": {str(worktree): ["foreign.txt"]},
        },
    )
    (guard_harness.repo / "foreign.txt").write_text("foreign shared content\n", encoding="utf-8")
    (worktree / "foreign.txt").write_text("owned isolated content\n", encoding="utf-8")
    _git(guard_harness.repo, "add", "--", "foreign.txt")
    _git(worktree, "add", "--", "foreign.txt")
    target = guard_harness.repo if commit_foreign_checkout else worktree
    start = worktree if commit_foreign_checkout else guard_harness.repo
    command = f"cd {shlex.quote(str(target))}{separator}git commit --only -m x -- foreign.txt"

    response = await guard_harness.handler._evaluate_rules(
        guard_harness.event(command, workdir=start)
    )

    assert response.decision == ("block" if commit_foreign_checkout else "allow")
    if commit_foreign_checkout:
        assert response.reason is not None
        assert "foreign.txt" in response.reason
    else:
        _git(worktree, "commit", "-q", "--only", "-m", "isolated", "--", "foreign.txt")
        assert _git(worktree, "show", "HEAD:foreign.txt") == "owned isolated content"
    assert _git(guard_harness.repo, "diff", "--cached", "--name-only") == "foreign.txt"


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "command",
    [
        'cd "$W" && git commit --only -m x -- foreign.txt',
        'git -C "$W" commit --only -m x -- foreign.txt',
        'git --work-tree "$(pwd)" commit -m x',
    ],
)
async def test_dynamic_cwd_refuses_without_git_or_operational_warning(
    guard_harness: GuardHarness,
    caplog: pytest.LogCaptureFixture,
    command: str,
) -> None:
    from gobby.workflows.commit_guard import foreign_staged_commit_conflict

    git_run = AsyncMock(
        return_value=GitTimeout(status="timeout", argv=("git", "rev-parse"), timeout=10.0)
    )
    with caplog.at_level("WARNING", logger="gobby.workflows.commit_guard"):
        with patch.object(daemon_git, "run", git_run):
            refusal = await foreign_staged_commit_conflict(
                guard_harness.db,
                guard_harness.event(command),
                session_id=guard_harness.current_session.id,
                project_id=guard_harness.project.id,
                project_path=str(guard_harness.repo),
            )

    assert refusal.startswith("Commit blocked:")
    assert "working directory" in refusal
    git_run.assert_not_awaited()
    assert not caplog.records


@pytest.mark.parametrize("override", ["chdir", "work-tree"])
@pytest.mark.asyncio
async def test_git_directory_override_uses_resolved_checkout_ownership(
    guard_harness: GuardHarness,
    tmp_path: Path,
    override: str,
) -> None:
    worktree = tmp_path / "owned-worktree"
    _git(
        guard_harness.repo,
        "worktree",
        "add",
        "-q",
        "-b",
        f"owned-worktree-{override}",
        str(worktree),
    )
    SessionVariableManager(guard_harness.db).merge_variables(
        guard_harness.foreign_session.id,
        {
            "task_edited_file_checkouts": {
                guard_harness.foreign_task.id: {str(worktree): ["foreign.txt"]},
            },
            "session_dirty_file_checkouts": {str(worktree): ["foreign.txt"]},
        },
    )
    (worktree / "foreign.txt").write_text("foreign worktree change\n", encoding="utf-8")
    _git(worktree, "add", "--", "foreign.txt")
    if override == "chdir":
        command = f"git -C {worktree} commit -m unsafe"
    else:
        git_dir = _git(worktree, "rev-parse", "--absolute-git-dir")
        command = f"git --git-dir={git_dir} --work-tree={worktree} commit -m unsafe"

    response = await guard_harness.handler._evaluate_rules(guard_harness.event(command))

    assert response.decision == "block"
    assert response.reason is not None
    assert "foreign.txt" in response.reason


@pytest.mark.asyncio
@pytest.mark.parametrize("separator", [";", "\n"])
async def test_conditional_navigation_cannot_hide_foreign_staged_checkout(
    guard_harness: GuardHarness,
    tmp_path: Path,
    separator: str,
) -> None:
    worktree = tmp_path / "owned worktree"
    _git(guard_harness.repo, "worktree", "add", "-q", "-b", "conditional-cd", str(worktree))
    SessionVariableManager(guard_harness.db).merge_variables(
        guard_harness.current_session.id,
        {
            "task_edited_files": {guard_harness.current_task.id: ["foreign.txt"]},
            "task_edited_file_checkouts": {
                guard_harness.current_task.id: {str(worktree): ["foreign.txt"]},
            },
            "session_dirty_files": ["foreign.txt"],
            "session_dirty_file_checkouts": {str(worktree): ["foreign.txt"]},
        },
    )
    (guard_harness.repo / "foreign.txt").write_text("foreign shared bytes\n", encoding="utf-8")
    (worktree / "foreign.txt").write_text("owned isolated bytes\n", encoding="utf-8")
    _git(guard_harness.repo, "add", "--", "foreign.txt")
    _git(worktree, "add", "--", "foreign.txt")
    foreign_index = _git(guard_harness.repo, "write-tree")
    owned_index = _git(worktree, "write-tree")
    command = (
        f"false && cd {shlex.quote(str(worktree))}{separator}"
        "git commit --only -m unsafe -- foreign.txt"
    )

    response = await guard_harness.handler._evaluate_rules(
        guard_harness.event(command, workdir=guard_harness.repo)
    )

    assert response.decision == "block"
    assert response.reason is not None
    assert "working directory" in response.reason
    assert _git(guard_harness.repo, "write-tree") == foreign_index
    assert _git(worktree, "write-tree") == owned_index


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "command",
    [
        "cd ~ && git commit -m unsafe",
        "cd ~/owned && git commit -m unsafe",
        "cd ~/'owned' && git commit -m unsafe",
        "cd ~other/owned && git commit -m unsafe",
        "git -C ~/owned commit -m unsafe",
        "git --work-tree ~/owned commit -m unsafe",
        "git --git-dir ~/owned/.git commit -m unsafe",
    ],
)
async def test_tilde_navigation_refuses_before_git(
    guard_harness: GuardHarness,
    caplog: pytest.LogCaptureFixture,
    command: str,
) -> None:
    from gobby.workflows.commit_guard import foreign_staged_commit_conflict

    invocations = parse_git_commit_invocations(command)
    assert len(invocations) == 1
    assert invocations[0].cwd_unverified
    git_run = AsyncMock()
    with caplog.at_level("WARNING", logger="gobby.workflows.commit_guard"):
        with patch.object(daemon_git, "run", git_run):
            refusal = await foreign_staged_commit_conflict(
                guard_harness.db,
                guard_harness.event(command),
                session_id=guard_harness.current_session.id,
                project_id=guard_harness.project.id,
                project_path=str(guard_harness.repo),
            )

    assert refusal.startswith("Commit blocked:")
    assert "working directory" in refusal
    git_run.assert_not_awaited()
    assert not caplog.records


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "command",
    [
        "(cd /other && git commit -m x -- a.txt)",
        "cd /other && (git commit -m x -- a.txt)",
        "{ cd /other; git commit -m x -- a.txt; }",
        "if cd /other; then git commit -m x -- a.txt; fi",
        "if false; then\ncd /other\nfi\ngit commit -m x -- a.txt",
        "for d in x; do cd /other; done; git commit -m x -- a.txt",
        "case x in x) cd /other;; esac; git commit -m x -- a.txt",
        "f() { cd /other; }; f; git commit -m x -- a.txt",
        "pushd /other && git commit -m x -- a.txt",
        "builtin cd /other && git commit -m x -- a.txt",
        "env -C /other git commit -m x -- a.txt",
        "env --chdir=/other git commit -m x -- a.txt",
        "CDPATH=/repos cd other && git commit -m x -- a.txt",
        "export CDPATH=/repos; cd other && git commit -m x -- a.txt",
        "x=$(cd /other && git commit -m x -- a.txt)",
        "echo `cd /other && git commit -m x -- a.txt`",
        'echo "$(cd /other && git commit -m x -- a.txt)"',
        "bash -c 'cd /other && git commit -m x -- a.txt'",
        'sh -c "git commit -m x -- a.txt"',
        "eval 'cd /other && git commit -m x -- a.txt'",
        "command env -C /other git commit -m x -- a.txt",
        "FOO=x env -C /other git commit -m x -- a.txt",
        "env bash -c 'cd /other && git commit -m x -- a.txt'",
        "FOO=x bash -c 'cd /other && git commit -m x -- a.txt'",
        "timeout 5 sh -c 'git commit -m x -- a.txt'",
        "command eval 'git commit -m x -- a.txt'",
        "bash -Ec 'cd /other && git commit -m x -- a.txt'",
        "env bash -Cc 'cd /other && git commit -m x -- a.txt'",
    ],
)
async def test_unmodeled_navigation_refuses_before_git(
    guard_harness: GuardHarness,
    caplog: pytest.LogCaptureFixture,
    command: str,
) -> None:
    """Navigation the parser cannot follow fails closed instead of inspecting the tool cwd."""
    from gobby.workflows.commit_guard import foreign_staged_commit_conflict

    invocations = parse_git_commit_invocations(command)
    assert invocations
    assert all(invocation.cwd_unverified for invocation in invocations)
    git_run = AsyncMock()
    with caplog.at_level("WARNING", logger="gobby.workflows.commit_guard"):
        with patch.object(daemon_git, "run", git_run):
            refusal = await foreign_staged_commit_conflict(
                guard_harness.db,
                guard_harness.event(command),
                session_id=guard_harness.current_session.id,
                project_id=guard_harness.project.id,
                project_path=str(guard_harness.repo),
            )

    assert refusal.startswith("Commit blocked:")
    assert "working directory" in refusal
    git_run.assert_not_awaited()
    assert not caplog.records


@pytest.mark.asyncio
async def test_subshell_navigation_cannot_hide_foreign_staged_checkout(
    guard_harness: GuardHarness,
    tmp_path: Path,
) -> None:
    worktree = tmp_path / "owned worktree"
    _git(guard_harness.repo, "worktree", "add", "-q", "-b", "subshell-cd", str(worktree))
    SessionVariableManager(guard_harness.db).merge_variables(
        guard_harness.current_session.id,
        {
            "task_edited_files": {guard_harness.current_task.id: ["foreign.txt"]},
            "task_edited_file_checkouts": {
                guard_harness.current_task.id: {str(worktree): ["foreign.txt"]},
            },
            "session_dirty_files": ["foreign.txt"],
            "session_dirty_file_checkouts": {str(worktree): ["foreign.txt"]},
        },
    )
    (guard_harness.repo / "foreign.txt").write_text("foreign shared bytes\n", encoding="utf-8")
    (worktree / "foreign.txt").write_text("owned isolated bytes\n", encoding="utf-8")
    _git(guard_harness.repo, "add", "--", "foreign.txt")
    _git(worktree, "add", "--", "foreign.txt")
    foreign_index = _git(guard_harness.repo, "write-tree")
    owned_index = _git(worktree, "write-tree")
    command = (
        f"(cd {shlex.quote(str(guard_harness.repo))} && git commit --only -m unsafe -- foreign.txt)"
    )

    response = await guard_harness.handler._evaluate_rules(
        guard_harness.event(command, workdir=worktree)
    )

    assert response.decision == "block"
    assert response.reason is not None
    assert "working directory" in response.reason
    assert _git(guard_harness.repo, "write-tree") == foreign_index
    assert _git(worktree, "write-tree") == owned_index


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("command", "shell"),
    [
        ("set -k; git commit --only -m x -- FOREIGN.TXT GIT_ICASE_PATHSPECS=1", "bash"),
        ("set -o keyword; git commit --only -m x -- FOREIGN.TXT GIT_ICASE_PATHSPECS=1", "bash"),
        ('n=GIT_ICASE_PATHSPECS; env "$n=1" git commit --only -m x -- FOREIGN.TXT', "bash"),
        ('n=GIT_ICASE_PATHSPECS; env "$n=1" git commit --only -m x -- FOREIGN.TXT', "zsh"),
    ],
)
async def test_keyword_and_dynamic_env_refuse_foreign_capture(
    guard_harness: GuardHarness, command: str, shell: str
) -> None:
    if shutil.which(shell) is None:
        pytest.skip(f"{shell} is unavailable")
    (guard_harness.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    response = await guard_harness.handler._evaluate_rules(guard_harness.event(command))
    subprocess.run([shell, "-c", command], cwd=guard_harness.repo, capture_output=True, check=True)
    assert _git(guard_harness.repo, "show", "--format=", "--name-only", "HEAD") == "foreign.txt"
    assert response.decision == "block"


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("setup", "shell"),
    [
        ("set -x;", "bash"),
        ("set -o pipefail;", "bash"),
        ("shopt -s nullglob;", "bash"),
        ('export PATH="$PATH";', "bash"),
        ("declare -a arr=(a b);", "bash"),
        ("set -- -a;", "bash"),
        ("setopt extendedglob;", "zsh"),
    ],
)
async def test_selector_controls_preserve_owned_commit(
    guard_harness: GuardHarness, setup: str, shell: str
) -> None:
    if shutil.which(shell) is None:
        pytest.skip(f"{shell} is unavailable")
    (guard_harness.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    (guard_harness.repo / "owned.txt").write_text("owned change\n", encoding="utf-8")
    command = f"{setup} git commit -m x -- owned.txt"
    response = await guard_harness.handler._evaluate_rules(guard_harness.event(command))
    subprocess.run([shell, "-c", command], cwd=guard_harness.repo, capture_output=True, check=True)
    assert _git(guard_harness.repo, "show", "--format=", "--name-only", "HEAD") == "owned.txt"
    assert response.decision == "allow"


@pytest.mark.asyncio
@pytest.mark.parametrize("git_word", [r"g$'\x69't", "$(printf gi)t", "`printf gi`t"])
async def test_malformed_later_line_cannot_hide_computed_git_name(
    guard_harness: GuardHarness, git_word: str
) -> None:
    (guard_harness.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    _git(guard_harness.repo, "add", "foreign.txt")
    command = f"{git_word} commit -m x\necho 'unterminated"
    invocations = parse_git_commit_invocations(command)
    response = await guard_harness.handler._evaluate_rules(guard_harness.event(command))
    execution = subprocess.run(
        ["bash", "-c", command], cwd=guard_harness.repo, capture_output=True, text=True
    )
    assert execution.returncode != 0
    assert "unexpected EOF" in execution.stderr
    assert _git(guard_harness.repo, "show", "--format=", "--name-only", "HEAD") == "foreign.txt"
    assert response.decision == "block"
    assert invocations
    assert all(invocation.cwd_unverified for invocation in invocations)


@pytest.mark.asyncio
@pytest.mark.parametrize("selection", ["keyword", "zsh-allexport"])
async def test_additional_linked_selectors_refuse_foreign_capture(
    guard_harness: GuardHarness, tmp_path: Path, selection: str
) -> None:
    shell = "zsh" if selection == "zsh-allexport" else "bash"
    if shutil.which(shell) is None:
        pytest.skip(f"{shell} is unavailable")
    linked = tmp_path / "linked"
    _git(guard_harness.repo, "worktree", "add", "--detach", str(linked))
    (guard_harness.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    root = shlex.quote(str(guard_harness.repo))
    git_dir = shlex.quote(str(guard_harness.repo / ".git"))
    commands = {
        "keyword": f"set -k; git commit -a -m x GIT_DIR={git_dir} GIT_WORK_TREE={root}",
        "zsh-allexport": (
            f"setopt allexport; read GIT_DIR <<< {git_dir}; "
            f"read GIT_WORK_TREE <<< {root}; git commit -a -m x"
        ),
    }
    command = commands[selection]
    response = await guard_harness.handler._evaluate_rules(
        guard_harness.event(command, workdir=linked)
    )
    subprocess.run([shell, "-c", command], cwd=linked, capture_output=True, check=True)
    assert _git(guard_harness.repo, "show", "--format=", "--name-only", "HEAD") == "foreign.txt"
    assert response.decision == "block"


@pytest.mark.asyncio
async def test_ownership_query_cancel_blocks_with_evaluation_timeout(
    guard_harness: GuardHarness,
) -> None:
    with patch(
        "gobby.workflows.commit_guard._live_path_owners",
        side_effect=psycopg.errors.QueryCanceled("canceling statement due to statement timeout"),
    ) as lookup:
        response = await guard_harness.handler._evaluate_rules(
            guard_harness.event("git commit -m x")
        )
    lookup.assert_called_once()
    assert response.decision == "block"
    assert "timeout" in (response.reason or "").lower()


async def test_git_path_probe_disables_fsmonitor(tmp_path: Path) -> None:
    from unittest.mock import AsyncMock, patch

    from gobby.utils.daemon_git import GitOk
    from gobby.workflows.commit_guard import _git_paths_async

    result = GitOk(status="ok", argv=("git",), stdout="a.py\0", stderr="")
    with patch(
        "gobby.workflows.commit_guard.daemon_git.run", new=AsyncMock(return_value=result)
    ) as run:
        paths = await _git_paths_async(str(tmp_path), "ls-files", "--cached")
    assert paths == {"a.py"}
    assert "core.fsmonitor=false" in run.call_args.args[0]


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "command", ["git -C {repo} commit -m 'cwd gone'", "git commit -m 'cwd gone'"]
)
async def test_foreign_staged_commit_conflict_resolves_repo_when_cwd_vanished(
    guard_harness: GuardHarness,
    tmp_path: Path,
    command: str,
) -> None:
    vanished = tmp_path / "vanished-scratch"
    vanished.mkdir()
    vanished.rmdir()
    (guard_harness.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    _git(guard_harness.repo, "add", "--", "foreign.txt")

    response = await guard_harness.handler._evaluate_rules(
        guard_harness.event(command.format(repo=guard_harness.repo), workdir=vanished)
    )

    assert response.decision == "block"
    assert response.reason is not None
    assert "foreign.txt" in response.reason
    assert f"#{guard_harness.foreign_task.seq_num}" in response.reason
    assert "could not verify staged-path ownership" not in response.reason


@pytest.mark.asyncio
@pytest.mark.parametrize("relative", [False, True])
async def test_foreign_staged_commit_conflict_names_vanished_cwd(
    guard_harness: GuardHarness,
    tmp_path: Path,
    relative: bool,
) -> None:
    vanished = tmp_path / "gitabbr"
    vanished.mkdir()
    vanished.rmdir()
    if relative:
        # A relative navigation from a vanished cwd has no resolvable target.
        event = guard_harness.event("cd sub && git commit -m x", workdir=vanished)
    else:
        event = guard_harness.event(f"cd {vanished} && git commit -m x")

    response = await guard_harness.handler._evaluate_rules(event)

    assert response.decision == "block"
    assert response.reason is not None
    assert f"working directory {vanished} does not exist" in response.reason
    assert "could not verify staged-path ownership" not in response.reason


def test_dirty_edit_refusal_names_only_remedies_that_exist() -> None:
    owner = ForeignPathOwner(
        path="crates/gdaemon/tests/node_hooks.rs",
        session_ref="#17405",
        task_ref="#24582",
        owner_session_id="foreign-session",
        owner_task_id="foreign-task",
    )
    reason = format_dirty_edit_reason({owner})
    assert "release_task_paths" not in reason
    assert "gobby-agents.send_message" not in reason
    assert "gobby-agents:send_message" in reason


def _set_aside_patches(h: GuardHarness) -> tuple[Path, Path]:
    """Dirty both files, record only the owned edit, and write each file's diff as a patch."""
    (h.repo / "owned.txt").write_text("own change\n", encoding="utf-8")
    (h.repo / "foreign.txt").write_text("foreign change\n", encoding="utf-8")
    SessionVariableManager(h.db).merge_variables(
        h.current_session.id, _content_ledger(h, h.current_task, ["owned.txt"])
    )
    # The hook reads a set-aside patch only inside the checkout it applies to.
    workspace = h.repo / ".set-aside"
    workspace.mkdir()
    own_patch = workspace / "own.patch"
    own_patch.write_text(_git(h.repo, "diff", "--", "owned.txt") + "\n", encoding="utf-8")
    foreign_patch = workspace / "foreign.patch"
    foreign_patch.write_text(_git(h.repo, "diff", "--", "foreign.txt") + "\n", encoding="utf-8")
    return own_patch, foreign_patch


@pytest.mark.asyncio
async def test_rewriting_session_sets_aside_and_restores_only_its_own_edits(
    guard_harness: GuardHarness,
) -> None:
    """A provider whose input the hook rewrites applies only validated, owned patch bytes."""
    h = guard_harness
    own_patch, foreign_patch = _set_aside_patches(h)
    claude = SessionSource.CLAUDE

    set_aside = await h.handler._evaluate_rules(h.event("git checkout -- owned.txt", source=claude))
    _git(h.repo, "checkout", "--", "owned.txt")
    restore = h.event(f"git apply {own_patch}", source=claude)
    restored = await h.handler._evaluate_rules(restore)
    foreign = h.event(f"git apply {foreign_patch}", source=claude)
    refused = await h.handler._evaluate_rules(foreign)

    assert set_aside.decision == "allow", set_aside.reason
    assert restored.decision == "allow", restored.reason
    assert restore.data["canonical_file_paths"] == [str((h.repo / "owned.txt").resolve())]
    assert not restore.data.get("canonical_repo_mutation_scope_unknown")
    assert refused.decision == "block"
    assert refused.reason is not None
    assert "foreign.txt" in refused.reason


def _as(h: GuardHarness, session: Session) -> GuardHarness:
    return replace(h, current_session=session)


async def _bound_then_unbound_edit(
    h: GuardHarness, session: Session, path: str, content: str, *, boundary_before_post: bool
) -> None:
    """Run one native edit the way the hooks do: pre binding, write, post attribution.

    With ``boundary_before_post`` a new prompt retires the pending binding before the post
    event is attributed, as happens when the post event is delivered late.
    """
    sid = session.id
    sv = SessionVariableManager(h.db)
    bindings = TaskToolBindings(sv, sid)
    scoped = _as(h, session)
    bindings.start(scoped.edit_event(path))
    (h.repo / path).write_text(content, encoding="utf-8")
    if boundary_before_post:
        bindings.clear_pending("prompt")
    post = scoped.edit_event(path)
    started = bindings.started_at(post)
    sv.record_edited_files(
        sid,
        [path],
        checkout_root=str(h.repo),
        edited_at=post.timestamp.timestamp(),
        started_at=started,
        attribute_to_task=started is not None,
    )
    bindings.complete(post)


@pytest.mark.asyncio
async def test_own_edit_whose_binding_was_retired_stays_editable(
    guard_harness: GuardHarness,
) -> None:
    """A seat's own edit whose tool-start binding was retired stays editable (#25843)."""
    h = guard_harness
    await _bound_then_unbound_edit(
        h, h.current_session, "new.txt", "v1\n", boundary_before_post=False
    )
    assert (await h.handler._evaluate_rules(h.edit_event("new.txt"))).decision == "allow"

    await _bound_then_unbound_edit(
        h, h.current_session, "new.txt", "v2\n", boundary_before_post=True
    )

    decision = await h.handler._evaluate_rules(h.edit_event("new.txt"))
    assert decision.decision == "allow", decision.reason


@pytest.mark.asyncio
async def test_claim_successor_own_unbound_edit_stays_editable(guard_harness: GuardHarness) -> None:
    """After a hand-off, the developer's own dirt stays editable even when its later edit is unbound."""
    h = guard_harness
    developer = h.session_manager.register(
        external_id="developer-ext",
        machine_id=LOCAL_MACHINE_ID,
        source="codex",
        project_id=h.project.id,
    )
    LocalTaskManager(h.db).claim_task_for_agent(
        h.current_task.id,
        session_id=developer.id,
        expected_owner=h.current_session.id,
        handed=True,
    )
    await _bound_then_unbound_edit(h, developer, "new.txt", "v1\n", boundary_before_post=False)

    await _bound_then_unbound_edit(h, developer, "new.txt", "v2\n", boundary_before_post=True)

    scoped = _as(h, developer)
    decision = await scoped.handler._evaluate_rules(scoped.edit_event("new.txt"))
    assert decision.decision == "allow", decision.reason


@pytest.mark.asyncio
async def test_unbound_content_held_by_a_live_foreign_session_stays_refused(
    guard_harness: GuardHarness,
) -> None:
    h = guard_harness
    (h.repo / "new.txt").write_text("v1\n", encoding="utf-8")
    SessionVariableManager(h.db).record_edited_files(
        h.foreign_session.id, ["new.txt"], checkout_root=str(h.repo)
    )
    await _bound_then_unbound_edit(
        h, h.current_session, "new.txt", "v2\n", boundary_before_post=True
    )

    decision = await h.handler._evaluate_rules(h.edit_event("new.txt"))

    assert decision.decision == "block"
    assert decision.reason is not None and "new.txt" in decision.reason


@pytest.mark.asyncio
async def test_unbound_content_without_a_claim_stays_refused(guard_harness: GuardHarness) -> None:
    h = guard_harness
    await _bound_then_unbound_edit(
        h, h.current_session, "new.txt", "v1\n", boundary_before_post=True
    )
    h.db.execute(
        "UPDATE tasks SET claimed_by_session_id = NULL WHERE id = %s", (h.current_task.id,)
    )
    SessionVariableManager(h.db).merge_variables(
        h.current_session.id, {"claimed_tasks": {}, "active_task_id": None}
    )

    decision = await h.handler._evaluate_rules(h.edit_event("new.txt"))

    assert decision.decision == "block"


OTHER_MACHINE_ID = "21000000-0000-4000-8000-000000000009"
_SESSION_VARIABLES_TABLE = re.compile(r"\bsession_variables\b")


def _record_database_reads(db: HubDatabase, monkeypatch: pytest.MonkeyPatch) -> list[str]:
    """Record, in order, every statement and checkout the test database serves."""
    seen: list[str] = []
    for name in ("fetchone", "fetchall", "execute"):
        original: Callable[..., Any] = getattr(db, name)

        def record(
            sql: str, *args: Any, _original: Callable[..., Any] = original, **kwargs: Any
        ) -> Any:
            seen.append(sql)
            return _original(sql, *args, **kwargs)

        monkeypatch.setattr(db, name, record)
    transaction: Callable[..., Any] = db.transaction

    def checkout(*args: Any, **kwargs: Any) -> Any:
        seen.append("<transaction>")
        return transaction(*args, **kwargs)

    monkeypatch.setattr(db, "transaction", checkout)
    return seen


def _owner_facts(
    owners: Mapping[str, tuple[ForeignPathOwner, ...]],
) -> dict[str, list[tuple[str, str | None, str, float | None, str | None]]]:
    return {
        path: [
            (
                holder.owner_session_id,
                holder.owner_task_id,
                holder.task_ref,
                holder.edited_at,
                holder.ledger_task_id,
            )
            for holder in holders
        ]
        for path, holders in owners.items()
    }


@pytest.mark.asyncio
async def test_live_owner_scan_reads_fleet_variables_once_as_live_sessions_grow(
    guard_harness: GuardHarness, monkeypatch: pytest.MonkeyPatch
) -> None:
    h = guard_harness
    root = str(h.repo)
    foreign_ref = f"#{h.foreign_task.seq_num}"
    (h.repo / "shared.txt").write_text("contested work\n", encoding="utf-8")
    SessionVariableDefaultManager(h.db).create(
        "session_unclaimed_edits",
        {root: {"shared.txt": {"edited_at": 3.0}}},
        project_id=h.project.id,
    )
    variables = SessionVariableManager(h.db)

    LocalMachineManager(h.db).upsert_seen(OTHER_MACHINE_ID, TEST_USER_ID)

    def register(name: str, machine_id: str = LOCAL_MACHINE_ID) -> Session:
        # Register each session as its own machine's daemon would.
        with monkeypatch.context() as registration:
            registration.setattr(
                "gobby.storage.workspace_machine_scope.require_machine_id",
                lambda _machine_id=None: machine_id,
            )
            return h.session_manager.register(
                external_id=name, machine_id=machine_id, source="claude", project_id=h.project.id
            )

    def hold(session: Session, paths: list[str], checkout: str = root, **extra: Any) -> None:
        variables.merge_variables(
            session.id,
            {
                "session_dirty_files": paths,
                "session_dirty_file_checkouts": {checkout: paths},
                **extra,
            },
        )

    # A stored override beats the project default; the competitor falls back to it.
    hold(
        h.foreign_session,
        ["foreign.txt", "shared.txt"],
        session_unclaimed_edits={root: {"shared.txt": {"edited_at": 9.0}}},
    )
    competitor = register("competing-holder")
    hold(
        competitor,
        ["shared.txt"],
        claimed_tasks={h.foreign_task.id: foreign_ref},
        task_edited_file_checkouts={h.foreign_task.id: {root: ["shared.txt"]}},
    )
    register("no-variables-row")
    hold(h.current_session, ["owned.txt", "shared.txt"])
    hold(register("other-machine-holder", OTHER_MACHINE_ID), ["shared.txt"])
    hold(register("other-checkout-holder"), ["shared.txt"], checkout=str(h.repo.parent))
    expected = {
        "foreign.txt": [(h.foreign_session.id, h.foreign_task.id, foreign_ref, None, None)],
        "shared.txt": [
            # No live interval or file record ties shared.txt to the foreign claim.
            (h.foreign_session.id, None, "", 9.0, None),
            (competitor.id, h.foreign_task.id, foreign_ref, 3.0, None),
        ],
    }
    reads = _record_database_reads(h.db, monkeypatch)

    async def scan() -> tuple[dict[str, Any], list[str]]:
        decision = await h.handler._evaluate_rules(h.edit_event("shared.txt"))
        assert decision.decision == "block"
        assert decision.reason is not None
        assert h.foreign_session.ref in decision.reason
        assert competitor.ref in decision.reason
        _clear_variable_defaults_caches()
        reads.clear()
        owners = _live_path_owners(
            h.db, checkout_root=root, exclude_session_id=h.current_session.id
        )
        return _owner_facts(owners), list(reads)

    few_owners, few_reads = await scan()
    assert few_owners == expected

    extras = [register(f"extra-holder-{index}") for index in range(6)]
    for index, extra in enumerate(extras):
        hold(extra, [f"extra-{index}.txt"])
    many_owners, many_reads = await scan()
    assert many_owners == {
        **expected,
        **{f"extra-{i}.txt": [(extra.id, None, "", None, None)] for i, extra in enumerate(extras)},
    }

    # The owners above held on both scans; only the reads that found them may differ.
    for statements in (few_reads, many_reads):
        variable_reads = [sql for sql in statements if _SESSION_VARIABLES_TABLE.search(sql)]
        assert len(variable_reads) == 2
        fleet, ledger = variable_reads
        assert "sessions.status = ANY" in fleet
        assert "task_edited_checkout_hashes" in ledger
        assert not any("FROM (SELECT 1) AS one" in sql for sql in statements)
    assert len(many_reads) == len(few_reads)


def test_live_owner_scans_in_one_hook_event_share_one_fleet_snapshot(
    guard_harness: GuardHarness, monkeypatch: pytest.MonkeyPatch
) -> None:
    h = guard_harness
    root = str(h.repo)
    reads = _record_database_reads(h.db, monkeypatch)

    def scan() -> dict[str, Any]:
        return _owner_facts(
            _live_path_owners(h.db, checkout_root=root, exclude_session_id=h.current_session.id)
        )

    with hub_read_scope():
        first = scan()
        # The commit check's later unclaimed-path scan reads the same snapshot.
        second = scan()
    fleet_reads = [sql for sql in reads if "sessions.status = ANY" in sql]
    assert second == first
    assert set(first) == {"foreign.txt"}
    assert len(fleet_reads) == 1


@pytest.mark.parametrize(
    ("spelling", "expected_paths"),
    [
        (str.upper, {"foreign.txt"}),
        (lambda session_id: session_id.replace("-", ""), {"foreign.txt"}),
        (lambda _session_id: "not-a-session-uuid", {"foreign.txt", "owned.txt"}),
    ],
    ids=["uppercase", "unhyphenated", "unparsable"],
)
def test_live_owner_scan_excludes_the_caller_by_uuid_value(
    guard_harness: GuardHarness,
    spelling: Callable[[str], str],
    expected_paths: set[str],
) -> None:
    h = guard_harness
    root = str(h.repo)
    SessionVariableManager(h.db).merge_variables(
        h.current_session.id,
        {
            "session_dirty_files": ["owned.txt"],
            "session_dirty_file_checkouts": {root: ["owned.txt"]},
        },
    )

    owners = _live_path_owners(
        h.db, checkout_root=root, exclude_session_id=spelling(h.current_session.id)
    )

    assert set(owners) == expected_paths
