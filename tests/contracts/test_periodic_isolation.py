"""Corpus cases for the isolation module's periodic group.

The expiry loop is recorded by running it for two iterations on one retained instance, with the
arguments ``start_periodic_tasks`` passes it. The same seed is then replayed through the worker's
periodic ops on the real facade, observed live. A case passes when the replay's per-iteration
table deltas equal the recording's and the worker's ``finished`` reply carries the loop's next
delay.

The loop sleeps before each pass, so the recording skips its first sleep, and the recording's
sleep ends the loop once the last iteration is recorded.

The owner is a stand-in for the runner with the attribute names ``start_periodic_tasks`` reads.
The seeded project is the checkout-free personal project, so every Git-verified deletion is refused;
only records whose directory is gone are removed, and no directory is deleted.
"""

from __future__ import annotations

import asyncio
import json
from collections.abc import AsyncIterator, Iterator
from contextlib import asynccontextmanager, contextmanager
from dataclasses import dataclass
from pathlib import Path
from types import ModuleType, SimpleNamespace
from typing import Any
from unittest import mock

import pytest

from gobby.agents.build_root import agent_build_root
from gobby.paths import get_gobby_home
from gobby.runner_lifecycle_periodic import HUB_ONLY_PERIODIC_TASKS
from gobby.runner_maintenance import isolation as isolation_loops
from gobby.runner_maintenance.isolation import cleanup_expired_isolation_loop
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.projects import PERSONAL_PROJECT_ID
from gobby.storage.sessions import SessionManager
from gobby.utils.machine_id import require_machine_id
from gobby.worker.periodic import isolation
from gobby.worker.periodic.runtime import AttemptRunner, GroupDef, Reply
from gobby.worker.periodic.schedule import first_run_ms
from tests.contracts import periodic_corpus
from tests.contracts.periodic_corpus import IsShutdownRequested, Iteration, LoopRun, Sleep
from tests.contracts.recorder_v3 import RunDatabase, snapshot_files

pytestmark = pytest.mark.integration

ROOT = Path(__file__).resolve().parent / "periodic"
CASES: dict[str, Any] = json.loads((ROOT / "cases" / "isolation.json").read_text())
LOOP_LIST: dict[str, Any] = json.loads((ROOT / "loop_list.json").read_text())
LISTED = {row["group"]: row for row in LOOP_LIST["groups"] if row.get("module") == "isolation"}
GROUPS = sorted(CASES["groups"])
GROUP = "expired-isolation-cleanup"
ITERATIONS = 2
GENERATION = 7
FAILURE = "synthetic isolation failure"
ATTEMPT_BOUND_SECONDS = 60.0
POLL_SECONDS = 0.01


@dataclass(frozen=True)
class _Paths:
    """A workspace directory that exists and one that does not."""

    present: Path
    absent: Path


class _SleepProxy:
    """A loop module's ``asyncio`` name with ``sleep`` replaced, for loops with no sleep seam."""

    def __init__(self, sleep: Sleep) -> None:
        self.sleep = sleep

    def __getattr__(self, name: str) -> Any:
        return getattr(asyncio, name)


@contextmanager
def _sleep_seam(module: ModuleType, sleep: Sleep) -> Iterator[None]:
    with mock.patch.object(module, "asyncio", _SleepProxy(sleep)):
        yield


def _ending(sleep: Sleep, shutdown: IsShutdownRequested) -> Sleep:
    """The recorder's sleep, which ends the loop once the last iteration is recorded."""

    async def ending(seconds: float) -> None:
        await sleep(seconds)
        if shutdown():
            raise asyncio.CancelledError

    return ending


def _owner(db: HubDatabase, *, mode: str = "hub") -> SimpleNamespace:
    """A runner stand-in carrying the instances ``start_periodic_tasks`` reads."""
    return SimpleNamespace(
        effects=[],
        database=db,
        db_executor=None,
        worktree_delete_executor=None,
        bootstrap_config=SimpleNamespace(run_mode=lambda: mode),
        _shutdown_requested=False,
    )


def _original_loop(group: str, owner: SimpleNamespace) -> LoopRun:
    """The group's Python loop, started with the arguments ``start_periodic_tasks`` passes."""

    async def run(shutdown: IsShutdownRequested, sleep: Sleep) -> None:
        if group != GROUP:
            raise AssertionError(f"no original loop is wired for {group!r}")
        with _sleep_seam(isolation_loops, _ending(sleep, shutdown)):
            await cleanup_expired_isolation_loop(
                owner.database,
                shutdown,
                run_db=None,
                worktree_delete_executor=owner.worktree_delete_executor,
            )

    return run


@pytest.fixture
def isolation_run(
    temp_db: HubDatabase, postgres_database_url: str, postgres_schema: str
) -> RunDatabase:
    """The per-test migrated schema as a recorder run database."""
    scoped = postgres_database_url + f"?options=-csearch_path%3D{postgres_schema}"
    return RunDatabase(name=postgres_schema, url=scoped, base_url=postgres_database_url)


@pytest.fixture
def paths(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> _Paths:
    """A temporary account and Gobby home, with one present and one absent workspace path."""
    monkeypatch.setenv("HOME", str(tmp_path / "account"))
    monkeypatch.setenv("GOBBY_HOME", str(tmp_path / "gobby-home"))
    get_gobby_home().mkdir(parents=True, exist_ok=True)
    for path in (get_gobby_home(), agent_build_root()):
        assert path.is_relative_to(tmp_path), f"{path} is outside the test's temporary home"
    present = tmp_path / "workspaces" / "present"
    present.mkdir(parents=True)
    (present / "kept.txt").write_text("a workspace that still exists", encoding="utf-8")
    return _Paths(present=present, absent=tmp_path / "workspaces" / "absent")


def _seed(db: HubDatabase, case: dict[str, Any], paths: _Paths) -> None:
    """Clear the case's tables, then apply its seed."""
    for table in case["tables"]:
        assert table.isidentifier(), f"case table {table!r} is not a plain identifier"
        db.execute(f"DELETE FROM {table}")
    session = SessionManager(db).register(
        external_id="periodic-isolation-case",
        machine_id=require_machine_id(),
        source="claude",
        project_id=PERSONAL_PROJECT_ID,
    )
    params = {
        "project_id": PERSONAL_PROJECT_ID,
        "machine_id": require_machine_id(),
        "session_id": session.id,
        "present_path": str(paths.present),
        "absent_path": str(paths.absent),
    }
    for statement in case["seed"]:
        db.execute(statement, params)


def _built(owner: SimpleNamespace) -> dict[str, GroupDef]:
    return {definition.name: definition for definition in isolation.groups(owner)}


def _changed(iteration: Iteration) -> bool:
    return any(
        delta["added"] or delta["removed"] or delta["changed"] for delta in iteration.values()
    )


def _removed_ids(iteration: Iteration, table: str) -> list[str]:
    return [row["id"] for row in iteration[table]["removed"]]


async def _record(
    run: RunDatabase, owner: SimpleNamespace, case: dict[str, Any]
) -> list[Iteration]:
    return await periodic_corpus.record_loop(
        run,
        _original_loop(GROUP, owner),
        iterations=ITERATIONS,
        watches=case["watches"],
        leading_sleeps=case["leading_sleeps"],
    )


async def _replay(
    run: RunDatabase, owner: SimpleNamespace, case: dict[str, Any]
) -> list[Iteration]:
    return await periodic_corpus.replay_group(
        run,
        isolation.groups,
        group=GROUP,
        iterations=ITERATIONS,
        watches=case["watches"],
        owner=owner,
    )


async def _attempts(owner: SimpleNamespace, count: int) -> list[Reply]:
    """Run ``count`` attempts of the group on one attempt runner; return each finished reply."""
    runner = AttemptRunner(GENERATION, isolation.groups(owner))
    runner.schedule([])
    replies: list[Reply] = []
    try:
        for seq in range(1, count + 1):
            attempt = f"{GENERATION}:{GROUP}:{seq}"
            reply = await runner.start(GROUP, attempt, 0, None)
            async with asyncio.timeout(ATTEMPT_BOUND_SECONDS):
                while reply.get("status") != "finished":
                    assert reply.get("status") in {"started", "running"}, f"{GROUP}: {reply}"
                    await asyncio.sleep(POLL_SECONDS)
                    reply = runner.poll(GROUP, attempt, 0)
            replies.append(reply)
    finally:
        await runner.close()
    return replies


@asynccontextmanager
async def _failing(case: dict[str, Any]) -> AsyncIterator[mock.MagicMock]:
    """Make the case's failure callee raise for the duration of the block."""
    with mock.patch(case["failure"], autospec=True, side_effect=RuntimeError(FAILURE)) as patched:
        yield patched


def _workspace_files(paths: _Paths) -> dict[str, str]:
    return snapshot_files(paths.present.parent, "**/*")


def test_the_case_covers_the_isolation_group_of_the_loop_list(temp_db: HubDatabase) -> None:
    built = _built(_owner(temp_db))

    assert sorted(built) == sorted(LISTED), "the hub owner serves the isolation group"
    assert GROUPS == sorted(LISTED), "the isolation group has a case set"
    row = LISTED[GROUP]
    definition = built[GROUP]
    listed_steps = [step for segment in row["segments"] for step in segment["steps"]]
    assert [step.name for step in definition.steps] == [s["step"] for s in listed_steps]
    assert [step.skip_rest_on_error for step in definition.steps] == [
        s["skip_rest_on_error"] for s in listed_steps
    ], "skip rules follow the loop list"
    assert row["cadence"]["first_run"] == "delay", "the loop sleeps before its first pass"
    assert first_run_ms(definition.first_run) == row["cadence"]["first_run_ms"], "first run"


async def test_two_iterations_replay_the_recorded_loop(
    temp_db: HubDatabase, isolation_run: RunDatabase, paths: _Paths
) -> None:
    case = CASES["groups"][GROUP]
    _seed(temp_db, case, paths)
    files_before = _workspace_files(paths)
    recorded = await _record(isolation_run, _owner(temp_db), case)
    assert _changed(recorded[0]), "the seed gives the loop's first pass work to do"
    assert case["expired_clone"] in _removed_ids(recorded[0], "clones"), (
        "a refused expiry delete does not end the pass: the later step removes the record"
    )
    assert _workspace_files(paths) == files_before, "no workspace directory is deleted"

    _seed(temp_db, case, paths)
    replay_owner = _owner(temp_db)
    assert GROUP in _built(replay_owner), "the worker serves the isolation group"
    observed = await _replay(isolation_run, replay_owner, case)
    assert periodic_corpus.diff_iterations(recorded, observed) == [], "table deltas"
    assert _workspace_files(paths) == files_before, "no workspace directory is deleted"

    _seed(temp_db, case, paths)
    (reply,) = await _attempts(_owner(temp_db), 1)
    assert reply["ok"] is True, f"{reply}"
    assert reply["next_delay_ms"] == case["next_delay_ms"], "next delay"


async def test_a_failing_candidate_query_ends_the_pass_and_the_next_still_runs(
    temp_db: HubDatabase, isolation_run: RunDatabase, paths: _Paths
) -> None:
    case = CASES["groups"][GROUP]
    _seed(temp_db, case, paths)
    async with _failing(case) as failing:
        recorded = await _record(isolation_run, _owner(temp_db), case)
    assert failing.call_count == ITERATIONS, "the loop retried its callee each pass"
    assert not any(_changed(iteration) for iteration in recorded), "the rest of the pass skipped"

    _seed(temp_db, case, paths)
    replay_owner = _owner(temp_db)
    assert GROUP in _built(replay_owner), "the worker serves the isolation group"
    async with _failing(case) as failing:
        observed = await _replay(isolation_run, replay_owner, case)
    assert failing.call_count == ITERATIONS, "the replay ran its callee each attempt"
    assert periodic_corpus.diff_iterations(recorded, observed) == [], "table deltas"

    _seed(temp_db, case, paths)
    async with _failing(case):
        replies = await _attempts(_owner(temp_db), ITERATIONS)
    expected = case["failure_outcome"]["attempt"]
    assert [{key: reply[key] for key in expected} for reply in replies] == [
        expected
    ] * ITERATIONS, f"each attempt finishes not ok and the next still runs: {replies}"
    assert all(FAILURE in str(reply["error"]) for reply in replies), f"{replies}"
    assert [reply["next_delay_ms"] for reply in replies] == [
        case["failure_next_delay_ms"]
    ] * ITERATIONS, "next delay after a failure"


def test_a_node_owner_builds_the_machine_local_isolation_group(temp_db: HubDatabase) -> None:
    assert not LISTED[GROUP]["gates"]["hub_only"], "the loop list keeps isolation per machine"
    assert GROUP not in HUB_ONLY_PERIODIC_TASKS, "Python runs it on a node too"

    assert set(_built(_owner(temp_db, mode="hub"))) == {GROUP}, "a hub owner builds it"
    assert set(_built(_owner(temp_db, mode="node"))) == {GROUP}, "a node owner builds it"
