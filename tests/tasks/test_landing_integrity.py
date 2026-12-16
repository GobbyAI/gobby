"""Integration conflicts and registered worktree marking without a fixed roster."""

from __future__ import annotations

import asyncio
import json
from pathlib import Path
from threading import Event
from typing import Any

import pytest

from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.tasks import LocalTaskManager
from gobby.storage.worktrees import LocalWorktreeManager, Worktree, WorktreeStatus
from gobby.tasks.close_receipts import LANDING, list_close_receipts
from gobby.tasks.landing_policy import write_freeze
from tests.fixtures.landing_case import LandingCase, make_landing_case

pytestmark = pytest.mark.integration


@pytest.fixture
def case(temp_db: HubDatabase, sample_project: dict[str, Any], tmp_path: Path) -> LandingCase:
    return make_landing_case(temp_db, sample_project, tmp_path)


@pytest.mark.parametrize(
    "scenario",
    ["disjoint", "shared_paths", "in_flight_peer", "frozen_conflict", "unauthorized_conflict"],
)
async def test_disjoint_and_overlapping_landings(case: LandingCase, scenario: str) -> None:
    if scenario == "in_flight_peer":
        # Only the integration tip counts: an unlanded peer never blocks the first lander.
        sha = case.candidate("lane", {"docs/shared.md": "lane\n"})
        other = case.candidate("other", {"docs/shared.md": "other\n"})
        other_task = case.reviewed(other, "Other in-flight candidate")
        tip = case.base
    else:
        sha = case.candidate("lane", {"docs/shared.md": "lane\n", "tests/test_lane.py": "x = 1\n"})
        moved = "docs/moved.md" if scenario == "disjoint" else "docs/shared.md"
        tip = case.direct({moved: "moved\n"})
    task = case.reviewed(sha)
    if scenario == "frozen_conflict":
        write_freeze(case.repo / ".git", on=True, reason="release window", session_id=case.creator)
    caller = case.delegator if scenario == "unauthorized_conflict" else case.manager_for(task)

    result = await case.land(task, sha, caller=caller)

    after = LocalTaskManager(case.db).get_task(task.id)
    if scenario == "in_flight_peer":
        assert (result["landed"], result["mode"]) == (True, "ff"), result
        assert "overlaps" not in result
        # The later lander's path changed in between, so it escalates against the tip.
        later = await case.land(other_task, other)
        assert later["blockers"] == ["base_update_required"]
        assert later["escalated"] is True
        assert case.git("rev-parse", "trunk") == sha
        return
    if scenario == "disjoint":
        merge = case.git("rev-parse", "trunk")
        assert result["landed"] is True, result
        assert result["mode"] == "merge"
        assert "retest_required" not in result
        assert "retest_procedure" not in result
        assert result["landed_tip"] == result["merge_commit"] == merge
        assert case.git("rev-list", "--parents", "-n", "1", merge).split() == [merge, tip, sha]
        assert (case.repo / "docs/shared.md").read_text() == "lane\n"
        assert after.is_escalated is False
        return
    expected = {
        "shared_paths": ["base_update_required"],
        "frozen_conflict": ["landing_frozen", "base_update_required"],
        "unauthorized_conflict": ["landing_authority_required", "base_update_required"],
    }[scenario]
    assert result["landed"] is False
    assert result["blockers"] == expected
    assert case.git("rev-parse", "trunk") == tip
    assert result["shared_paths"] == ["docs/shared.md"]
    if scenario in {"frozen_conflict", "unauthorized_conflict"}:
        assert "escalated" not in result
        assert after.is_escalated is False
        assert after.claimed_by_session_id == case.claimant
        return
    assert result["escalated"] is True
    assert after.is_escalated is True
    assert after.claimed_by_session_id is None
    assert json.loads(after.escalation_reason or "") == {
        "kind": "landing_conflict",
        "commit_sha": sha,
        "blockers": expected,
        "shared_paths": ["docs/shared.md"],
    }


@pytest.mark.parametrize(
    "scenario",
    [
        "ff",
        "replay",
        "stale_branch",
        "head_lacks_sha",
        "head_ahead",
        "restart_class",
        "schema_carrier_missing",
        "project_sync",
    ],
)
async def test_landing_marks_bound_worktree(
    case: LandingCase, tmp_path: Path, scenario: str
) -> None:
    files = {
        "restart_class": {"src/gobby/example.py": "example = 1\n"},
        "schema_carrier_missing": {
            "crates/gcore/assets/schema/migrations/999-test.sql": "SELECT 1;\n"
        },
        "project_sync": {".gobby/workflows/rules/operating-policy.yaml": "name: example\n"},
    }.get(scenario, {"docs/change.md": "land me\n"})
    sha = case.candidate("lane", files)
    task = case.reviewed(sha)
    tree = tmp_path / "task-tree"
    if scenario == "head_lacks_sha":
        case.git("worktree", "add", "-b", "elsewhere", str(tree), case.base)
    else:
        case.git("worktree", "add", str(tree), "lane")
    if scenario == "head_ahead":
        (tree / "docs" / "later.md").write_text("unlanded\n")
        case.git("-C", str(tree), "add", "docs/later.md")
        case.git("-C", str(tree), "commit", "-m", "later work")
    worktrees = LocalWorktreeManager(case.db)
    row = worktrees.create(
        case.project_id,
        "renamed-lane" if scenario == "stale_branch" else "lane",
        str(tree),
        base_branch="trunk",
        task_id=task.id,
    )

    result = await case.land(task, sha)
    marked = worktrees.get(row.id)
    assert marked is not None

    if scenario == "schema_carrier_missing":
        assert result["landed"] is False
        assert result["blockers"] == ["schema_carriers_missing"]
        assert result["missing_schema_carriers"] == [
            "src/gobby/storage/schema_expected_identity.json"
        ]
        assert marked.status == WorktreeStatus.ACTIVE.value
        assert LocalTaskManager(case.db).get_task(task.id).is_escalated is False
        return
    assert result["landed"] is True, result
    assert case.git("rev-parse", "trunk") == sha
    assert all(r.kind == LANDING for r in list_close_receipts(case.db, task.id))
    if scenario in {"head_lacks_sha", "head_ahead"}:
        assert result["worktree_merged"] is False
        assert marked.status == WorktreeStatus.ACTIVE.value
        assert marked.merged_at is None
        return
    assert result["worktree_merged"] is True
    assert marked.status == WorktreeStatus.MERGED.value
    assert marked.branch_name == "lane"
    assert marked.merged_at is not None
    assert marked.cleanup_after is not None and marked.cleanup_after <= marked.merged_at
    assert result["activation_class"] == {
        "restart_class": "restart",
        "project_sync": "restart",
    }.get(scenario, "none")
    assert "project_sync_required" not in result
    if scenario == "replay":
        replay = await case.land(task, sha, caller=case.orchestrator())
        again = worktrees.get(row.id)
        assert again is not None
        assert (replay["already_landed"], replay["worktree_merged"]) == (True, True)
        assert again.merged_at == marked.merged_at


@pytest.mark.parametrize("delete_row", [False, True], ids=["release", "delete"])
async def test_landing_worktree_write_leaves_loop_free_during_removal(
    case: LandingCase, tmp_path: Path, monkeypatch: pytest.MonkeyPatch, delete_row: bool
) -> None:
    sha = case.candidate("lane", {"docs/change.md": "land me\n"})
    task = case.reviewed(sha)
    tree = tmp_path / "task-tree"
    case.git("worktree", "add", str(tree), "lane")
    worktrees = LocalWorktreeManager(case.db)
    row = worktrees.create(
        case.project_id,
        "old-lane" if delete_row else "lane",
        str(tree),
        base_branch="trunk",
        task_id=task.id,
    )
    loop = asyncio.get_running_loop()
    locked = asyncio.Event()
    release = Event()

    def hold_removal_guard() -> bool:
        with worktrees.lock_for_removal(row.id) as locked_row:
            assert locked_row is not None
            loop.call_soon_threadsafe(locked.set)
            # Bound the wait even if landing blocks the event loop.
            loop_progressed = release.wait(timeout=5)
            if delete_row:
                assert worktrees.delete(row.id)
            return loop_progressed

    update = LocalWorktreeManager.update

    def signal_worktree_write(
        manager: LocalWorktreeManager, worktree_id: str, **fields: object
    ) -> Worktree | None:
        if worktree_id == row.id:
            loop.call_soon_threadsafe(release.set)
        return update(manager, worktree_id, **fields)

    monkeypatch.setattr(LocalWorktreeManager, "update", signal_worktree_write)
    holder = asyncio.create_task(asyncio.to_thread(hold_removal_guard))
    try:
        await asyncio.wait_for(locked.wait(), timeout=5)
        result = await case.land(task, sha)
    finally:
        release.set()
        loop_progressed = await holder

    assert loop_progressed, "Landing blocked the event loop while the removal guard was held"
    assert result["landed"] is True, result
    assert "error" not in result
    assert result["worktree_merged"] is (not delete_row)
    if delete_row:
        assert worktrees.get(row.id) is None
        replay = await case.land(task, sha)
        assert replay["landed"] is True, replay
        assert replay["already_landed"] is True
        assert replay["worktree_merged"] is False
        assert "error" not in replay
