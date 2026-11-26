"""Corpus cases for the messaging module's periodic groups (R4-21, R4-26, R4-27).

Each group is recorded by running its original Python loop for two iterations on one retained
instance, with the arguments ``start_periodic_tasks`` passes it. The same seed is then replayed
through the worker's periodic ops on the real facade, observed live. A case passes when the
replay's per-iteration table deltas, file changes and owner effects equal the recording's, and
the worker's ``finished`` reply carries the loop's next delay.

The run-first loops would start one more pass after the last recorded sleep, so the recording's
sleep ends the loop there: a recorded run holds exactly the passes it observes.

The owner is a stand-in for the runner with the attribute names ``start_periodic_tasks`` reads.
Every directory the loops touch, the hook inbox and the communication attachment store, lives
under the test's temporary home, and the bootstrap carries no API key, so no hook is replayed.
"""

from __future__ import annotations

import asyncio
import json
import os
import shutil
from collections.abc import AsyncIterator, Callable, Iterator
from contextlib import AsyncExitStack, asynccontextmanager, contextmanager
from dataclasses import dataclass
from datetime import datetime
from pathlib import Path
from types import ModuleType, SimpleNamespace
from typing import Any
from unittest import mock

import pytest

from gobby.communications.attachments import AttachmentManager
from gobby.hooks import inbox_maintenance, quarantine_retention
from gobby.hooks.inbox_envelopes import get_hook_inbox_dir
from gobby.paths import get_gobby_home
from gobby.runner_lifecycle_periodic import HUB_ONLY_PERIODIC_TASKS
from gobby.runner_maintenance import messaging as messaging_loops
from gobby.runner_maintenance.messaging import (
    cleanup_comms_messages_loop,
    cleanup_zombie_messages_loop,
    drain_hook_inbox_loop,
    hook_quarantine_retention_loop,
    hook_receipt_retention_loop,
)
from gobby.runner_maintenance_recurring import _deterministic_startup_delay
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.projects import PERSONAL_PROJECT_ID
from gobby.storage.sessions import SessionManager
from gobby.utils.local_token import daemon_bootstrap_path, read_local_api_token
from gobby.utils.machine_id import require_machine_id
from gobby.worker.periodic import messaging
from gobby.worker.periodic.runtime import AttemptRunner, GroupDef, Reply
from gobby.worker.periodic.schedule import first_run_ms
from tests.contracts import periodic_corpus
from tests.contracts.periodic_corpus import IsShutdownRequested, Iteration, LoopRun, Sleep
from tests.contracts.recorder_v3 import RunDatabase, files_delta, snapshot_files

pytestmark = pytest.mark.integration

ROOT = Path(__file__).resolve().parent / "periodic"
CASES: dict[str, Any] = json.loads((ROOT / "cases" / "messaging.json").read_text())
LOOP_LIST: dict[str, Any] = json.loads((ROOT / "loop_list.json").read_text())
LISTED = {row["group"]: row for row in LOOP_LIST["groups"] if row.get("module") == "messaging"}
GROUPS = sorted(CASES["groups"])
ITERATIONS = 2
GENERATION = 7
FAILURE = "synthetic messaging failure"
ATTEMPT_BOUND_SECONDS = 60.0
POLL_SECONDS = 0.01
AGES = {
    "aged": datetime.fromisoformat(CASES["aged"]).timestamp(),
    "fresh": datetime.fromisoformat(CASES["fresh"]).timestamp(),
}
# The groups whose first step failing skips every later step of the pass.
SKIP_REST_GROUPS = ("comms-message-cleanup", "hook-inbox-drain")
INBOX_GROUP = "hook-inbox-drain"
INBOX_ITERATIONS = 3

Files = dict[str, str]


@dataclass(frozen=True)
class _Home:
    """The temporary home the loops resolve their directories from."""

    inbox: Path
    attachments: Path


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
        http_server=SimpleNamespace(app=SimpleNamespace(state=SimpleNamespace())),
        bootstrap_config=SimpleNamespace(run_mode=lambda: mode),
        _shutdown_requested=False,
    )


def _original_loop(group: str, owner: SimpleNamespace) -> LoopRun:
    """The group's Python loop, started with the arguments ``start_periodic_tasks`` passes."""
    db = owner.database

    async def run(shutdown: IsShutdownRequested, sleep: Sleep) -> None:
        ending = _ending(sleep, shutdown)
        match group:
            case "hook-inbox-drain":
                with _sleep_seam(inbox_maintenance, ending):
                    await drain_hook_inbox_loop(owner.http_server.app, shutdown)
            case "hook-quarantine-retention":
                with _sleep_seam(quarantine_retention, ending):
                    await hook_quarantine_retention_loop(shutdown)
            case "hook-receipt-retention":
                with _sleep_seam(messaging_loops, ending):
                    await hook_receipt_retention_loop(db, shutdown, run_db=None)
            case "zombie-message-cleanup":
                with _sleep_seam(messaging_loops, ending):
                    await cleanup_zombie_messages_loop(db, shutdown)
            case "comms-message-cleanup":
                await cleanup_comms_messages_loop(db, shutdown, run_db=None, sleep=ending)
            case _:
                raise AssertionError(f"no original loop is wired for {group!r}")

    return run


@pytest.fixture
def messaging_run(
    temp_db: HubDatabase, postgres_database_url: str, postgres_schema: str
) -> RunDatabase:
    """The per-test migrated schema as a recorder run database."""
    scoped = postgres_database_url + f"?options=-csearch_path%3D{postgres_schema}"
    return RunDatabase(name=postgres_schema, url=scoped, base_url=postgres_database_url)


@pytest.fixture
def home(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> _Home:
    """A temporary account and Gobby home whose bootstrap carries no API key."""
    monkeypatch.setenv("HOME", str(tmp_path / "account"))
    monkeypatch.setenv("GOBBY_HOME", str(tmp_path / "gobby-home"))
    files_home = tmp_path / "files_home"
    files_home.mkdir()
    gobby_home = get_gobby_home()
    gobby_home.mkdir(parents=True, exist_ok=True)
    bootstrap = gobby_home / "bootstrap.yaml"
    bootstrap.write_text(f"datastore_mode: local\nfiles_home: {files_home}\n", encoding="utf-8")
    bootstrap.chmod(0o600)
    resolved = _Home(inbox=get_hook_inbox_dir(), attachments=AttachmentManager().storage_dir)
    for path in (resolved.inbox, resolved.attachments, daemon_bootstrap_path()):
        assert path.is_relative_to(tmp_path), f"{path} is outside the test's temporary home"
    assert read_local_api_token() is None, "no API key, so the drain replays no hook"
    return resolved


def _root(home: _Home, name: str) -> Path:
    match name:
        case "inbox":
            return home.inbox
        case "attachments":
            return home.attachments
    raise AssertionError(f"unknown case file root {name!r}")


def _write_file(home: _Home, entry: dict[str, Any]) -> None:
    path = _root(home, entry["root"]) / entry["path"]
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(entry["content"], encoding="utf-8")
    age = AGES[entry["age"]]
    os.utime(path, (age, age))


def _seed(db: HubDatabase, case: dict[str, Any], home: _Home) -> None:
    """Clear the case's tables and files, then apply its seed."""
    for table in case["tables"]:
        assert table.isidentifier(), f"case table {table!r} is not a plain identifier"
        db.execute(f"DELETE FROM {table}")
    sessions = SessionManager(db)
    sender = sessions.register(
        external_id="periodic-messaging-case",
        machine_id=require_machine_id(),
        source="claude",
        project_id=PERSONAL_PROJECT_ID,
    )
    target = sessions.register(
        external_id="periodic-messaging-target",
        machine_id=require_machine_id(),
        source="claude",
        project_id=PERSONAL_PROJECT_ID,
    )
    params = {
        "project_id": PERSONAL_PROJECT_ID,
        "machine_id": require_machine_id(),
        "session_id": sender.id,
        "target_session_id": target.id,
        "attachments_dir": str(home.attachments),
    }
    for statement in case["seed"]:
        db.execute(statement, params)
    shutil.rmtree(home.inbox, ignore_errors=True)
    shutil.rmtree(home.attachments, ignore_errors=True)
    home.attachments.mkdir(parents=True)
    for entry in case.get("files", []):
        _write_file(home, entry)


def _files(home: _Home) -> Files:
    found: Files = {}
    for name, root in (("inbox", home.inbox), ("attachments", home.attachments)):
        if root.is_dir():
            found.update(
                {f"{name}/{path}": digest for path, digest in snapshot_files(root, "**/*").items()}
            )
    return found


def _built(owner: SimpleNamespace) -> dict[str, GroupDef]:
    return {definition.name: definition for definition in messaging.groups(owner)}


def _changed(iteration: Iteration) -> bool:
    return any(
        delta["added"] or delta["removed"] or delta["changed"] for delta in iteration.values()
    )


def _no_files_change(delta: dict[str, list[str]]) -> bool:
    return not any(delta.values())


async def _record(
    run: RunDatabase,
    group: str,
    owner: SimpleNamespace,
    case: dict[str, Any],
    *,
    iterations: int = ITERATIONS,
    loop: LoopRun | None = None,
) -> list[Iteration]:
    return await periodic_corpus.record_loop(
        run,
        loop if loop is not None else _original_loop(group, owner),
        iterations=iterations,
        watches=case["watches"],
        leading_sleeps=case["leading_sleeps"],
    )


async def _replay(
    run: RunDatabase, group: str, owner: SimpleNamespace, case: dict[str, Any]
) -> list[Iteration]:
    return await periodic_corpus.replay_group(
        run,
        messaging.groups,
        group=group,
        iterations=ITERATIONS,
        watches=case["watches"],
        owner=owner,
    )


async def _attempts(
    owner: SimpleNamespace,
    group: str,
    count: int,
    *,
    before_attempt: Callable[[int], None] | None = None,
    after_attempt: Callable[[int], None] | None = None,
) -> list[Reply]:
    """Run ``count`` attempts of ``group`` on one attempt runner; return each finished reply.

    ``before_attempt`` and ``after_attempt`` are called with each attempt's sequence number.
    """
    runner = AttemptRunner(GENERATION, messaging.groups(owner))
    runner.schedule([])
    replies: list[Reply] = []
    try:
        for seq in range(1, count + 1):
            if before_attempt is not None:
                before_attempt(seq)
            attempt = f"{GENERATION}:{group}:{seq}"
            reply = await runner.start(group, attempt, 0, None)
            async with asyncio.timeout(ATTEMPT_BOUND_SECONDS):
                while reply.get("status") != "finished":
                    assert reply.get("status") in {"started", "running"}, f"{group}: {reply}"
                    await asyncio.sleep(POLL_SECONDS)
                    reply = runner.poll(group, attempt, 0)
            replies.append(reply)
            if after_attempt is not None:
                after_attempt(seq)
    finally:
        await runner.close()
    return replies


@asynccontextmanager
async def _failing(
    case: dict[str, Any], owner: SimpleNamespace
) -> AsyncIterator[Callable[[], int]]:
    """Make the case's failure callees raise; yield the total count of calls to them."""
    error = RuntimeError(FAILURE)
    patched: list[mock.MagicMock] = []
    async with AsyncExitStack() as stack:
        for target in case["failure"]:
            if target.startswith("owner:"):
                attribute, method = target.removeprefix("owner:").split(".")
                patcher = mock.patch.object(
                    getattr(owner, attribute), method, autospec=True, side_effect=error
                )
            else:
                patcher = mock.patch(target, autospec=True, side_effect=error)
            patched.append(stack.enter_context(patcher))
        yield lambda: sum(item.call_count for item in patched)


def _expected_first_run_ms(row: dict[str, Any]) -> int:
    cadence = row["cadence"]
    match cadence["first_run"]:
        case "immediate":
            return 0
        case "delay":
            return int(cadence["first_run_ms"])
        case "deterministic_offset":
            seconds = _deterministic_startup_delay(cadence["offset_name"], window_seconds=300)
            return round(seconds * 1000)
    raise AssertionError(f"unknown first-run rule {cadence['first_run']!r}")


def _assert_next_delay(reply: Reply, case: dict[str, Any], key: str, group: str) -> None:
    """The reply's next delay is the loop's, within the loop's own jitter."""
    delay = reply["next_delay_ms"]
    assert isinstance(delay, int), f"{group}: {reply}"
    assert abs(delay - case[key]) <= case.get("next_jitter_ms", 0), f"{group}: {key} {reply}"


def test_cases_cover_every_messaging_group_of_the_loop_list(temp_db: HubDatabase) -> None:
    built = _built(_owner(temp_db))

    assert sorted(built) == sorted(LISTED), "the hub owner serves every messaging group"
    assert sorted(CASES["groups"]) == sorted(LISTED), "every messaging group has a case set"
    for name, row in LISTED.items():
        definition = built[name]
        listed_steps = [step for segment in row["segments"] for step in segment["steps"]]
        assert [step.name for step in definition.steps] == [s["step"] for s in listed_steps], name
        assert [step.skip_rest_on_error for step in definition.steps] == [
            s["skip_rest_on_error"] for s in listed_steps
        ], f"{name}: skip rules follow the loop list"
        assert first_run_ms(definition.first_run) == _expected_first_run_ms(row), (
            f"{name}: first run follows the loop's rule"
        )


@pytest.mark.parametrize("group", GROUPS)
async def test_two_iterations_replay_the_recorded_loop(
    group: str, temp_db: HubDatabase, messaging_run: RunDatabase, home: _Home
) -> None:
    case = CASES["groups"][group]
    _seed(temp_db, case, home)
    recording_owner = _owner(temp_db)
    files_before = _files(home)
    recorded = await _record(messaging_run, group, recording_owner, case)
    recorded_files = files_delta(files_before, _files(home))
    assert _changed(recorded[0]) or not _no_files_change(recorded_files), (
        f"{group}: the seed gives the loop work to do"
    )

    _seed(temp_db, case, home)
    replay_owner = _owner(temp_db)
    assert group in _built(replay_owner), f"{group}: the worker serves the group"
    files_before = _files(home)
    observed = await _replay(messaging_run, group, replay_owner, case)

    assert periodic_corpus.diff_iterations(recorded, observed) == [], f"{group}: table deltas"
    assert files_delta(files_before, _files(home)) == recorded_files, f"{group}: files"
    assert replay_owner.effects == recording_owner.effects, f"{group}: owner effects"

    _seed(temp_db, case, home)
    (reply,) = await _attempts(_owner(temp_db), group, 1)
    assert reply["ok"] is True, f"{group}: {reply}"
    _assert_next_delay(reply, case, "next_delay_ms", group)


@pytest.mark.parametrize("group", GROUPS)
async def test_a_failing_iteration_is_reported_and_the_next_still_runs(
    group: str, temp_db: HubDatabase, messaging_run: RunDatabase, home: _Home
) -> None:
    case = CASES["groups"][group]
    _seed(temp_db, case, home)
    recording_owner = _owner(temp_db)
    files_before = _files(home)
    async with _failing(case, recording_owner) as calls:
        recorded = await _record(messaging_run, group, recording_owner, case)
    recorded_files = files_delta(files_before, _files(home))
    assert calls() == ITERATIONS, f"{group}: the loop retried its callee each pass"

    _seed(temp_db, case, home)
    replay_owner = _owner(temp_db)
    assert group in _built(replay_owner), f"{group}: the worker serves the group"
    files_before = _files(home)
    async with _failing(case, replay_owner) as calls:
        observed = await _replay(messaging_run, group, replay_owner, case)
    assert calls() == ITERATIONS, f"{group}: the replay ran its callee each attempt"
    assert periodic_corpus.diff_iterations(recorded, observed) == [], f"{group}: table deltas"
    assert files_delta(files_before, _files(home)) == recorded_files, f"{group}: files"
    assert replay_owner.effects == recording_owner.effects, f"{group}: owner effects"

    _seed(temp_db, case, home)
    attempt_owner = _owner(temp_db)
    async with _failing(case, attempt_owner):
        replies = await _attempts(attempt_owner, group, ITERATIONS)
    assert [reply["ok"] for reply in replies] == [False, False], f"{group}: {replies}"
    assert all(FAILURE in str(reply["error"]) for reply in replies), f"{group}: {replies}"
    for reply in replies:
        _assert_next_delay(reply, case, "failure_next_delay_ms", group)


@pytest.mark.parametrize("group", SKIP_REST_GROUPS)
async def test_a_failing_first_step_skips_the_rest_of_the_pass(
    group: str, temp_db: HubDatabase, messaging_run: RunDatabase, home: _Home
) -> None:
    case = CASES["groups"][group]
    _seed(temp_db, case, home)
    files_before = _files(home)
    control = await _record(messaging_run, group, _owner(temp_db), case)
    control_files = files_delta(files_before, _files(home))
    assert any(_changed(iteration) for iteration in control) or not _no_files_change(
        control_files
    ), f"{group}: with no failure the later steps change the seed"

    _seed(temp_db, case, home)
    recording_owner = _owner(temp_db)
    files_before = _files(home)
    async with _failing(case, recording_owner):
        recorded = await _record(messaging_run, group, recording_owner, case)
    assert not any(_changed(iteration) for iteration in recorded), f"{group}: rest skipped"
    assert _no_files_change(files_delta(files_before, _files(home))), f"{group}: rest skipped"

    _seed(temp_db, case, home)
    replay_owner = _owner(temp_db)
    assert group in _built(replay_owner), f"{group}: the worker serves the group"
    files_before = _files(home)
    async with _failing(case, replay_owner):
        observed = await _replay(messaging_run, group, replay_owner, case)
    assert periodic_corpus.diff_iterations(recorded, observed) == [], f"{group}: table deltas"
    assert _no_files_change(files_delta(files_before, _files(home))), f"{group}: rest skipped"


async def test_hook_inbox_prunes_on_the_first_loop_pass_and_then_holds_its_cursor(
    temp_db: HubDatabase, messaging_run: RunDatabase, home: _Home
) -> None:
    case = CASES["groups"][INBOX_GROUP]
    late_file: dict[str, Any] = case["late_file"]
    late_path = f"{late_file['root']}/{late_file['path']}"

    def per_iteration(snapshots: list[Files]) -> list[dict[str, list[str]]]:
        return [files_delta(a, b) for a, b in zip(snapshots, snapshots[1:], strict=False)]

    _seed(temp_db, case, home)
    recording_owner = _owner(temp_db)
    recorded_snapshots = [_files(home)]

    async def recorded_loop(shutdown: IsShutdownRequested, sleep: Sleep) -> None:
        async def observing(seconds: float) -> None:
            recorded_snapshots.append(_files(home))
            if len(recorded_snapshots) == ITERATIONS + 1:
                _write_file(home, late_file)
            await sleep(seconds)

        await _original_loop(INBOX_GROUP, recording_owner)(shutdown, observing)

    await _record(
        messaging_run,
        INBOX_GROUP,
        recording_owner,
        case,
        iterations=INBOX_ITERATIONS,
        loop=recorded_loop,
    )
    recorded = per_iteration(recorded_snapshots)
    assert len(recorded) == INBOX_ITERATIONS, f"{recorded}"
    assert recorded[0]["created"] and recorded[0]["removed"], "the first pass restores a claim"
    assert "inbox/processed/aged-marker" in recorded[1]["removed"], "the first loop pass prunes"
    assert late_path not in recorded[2]["removed"], "the prune cursor is not due again yet"

    _seed(temp_db, case, home)
    replay_owner = _owner(temp_db)
    assert INBOX_GROUP in _built(replay_owner), "the worker serves the hook inbox drain"
    replay_snapshots = [_files(home)]

    def before_attempt(seq: int) -> None:
        if seq == ITERATIONS + 1:
            _write_file(home, late_file)

    def after_attempt(seq: int) -> None:
        replay_snapshots.append(_files(home))

    await _attempts(
        replay_owner,
        INBOX_GROUP,
        INBOX_ITERATIONS,
        before_attempt=before_attempt,
        after_attempt=after_attempt,
    )
    assert per_iteration(replay_snapshots) == recorded, (
        "each attempt changes the files its pass did"
    )


def test_a_node_owner_builds_only_the_machine_local_groups(temp_db: HubDatabase) -> None:
    machine_local = {name for name, row in LISTED.items() if not row["gates"]["hub_only"]}
    assert machine_local == set(LISTED) - HUB_ONLY_PERIODIC_TASKS, "the list follows Python"

    hub = set(_built(_owner(temp_db, mode="hub")))
    assert hub == set(LISTED), "a hub owner builds every messaging group"
    node = set(_built(_owner(temp_db, mode="node")))
    assert node == machine_local, "a node owner skips the hub-only groups"
