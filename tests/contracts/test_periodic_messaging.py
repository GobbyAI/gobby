"""Corpus cases for the messaging module's periodic groups.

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

Each group also has a dependency case: a file root it reads is absent, or a pair of labelled
cases in which the owner holds a database executor and holds none. The hook inbox drain's API
key gate has a case
with a key, in which the drain consumes only delivery receipts and posts no hook. When the comms
cleanup's stores fail to build, only that group fails.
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
from tests.contracts.recorder_v3 import RunDatabase, files_delta, snapshot_files, snapshot_table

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
COMMS_GROUP = "comms-message-cleanup"
DEPENDENCY_KINDS = ("absent_root", "db_executor")
ABSENT_ROOT_GROUPS = [
    g for g in GROUPS if CASES["groups"][g]["dependency"]["kind"] == "absent_root"
]
EXECUTOR_GROUPS = [g for g in GROUPS if CASES["groups"][g]["dependency"]["kind"] == "db_executor"]
EXECUTOR_LABELS = ["executor-absent", "executor-present"]
EXECUTOR_CASES = [
    pytest.param(g, labelled, id=f"{g}-{labelled['name']}")
    for g in EXECUTOR_GROUPS
    for labelled in CASES["groups"][g]["dependency"]["cases"]
]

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


class _Executor:
    """A database executor stand-in that counts the calls handed to it."""

    def __init__(self) -> None:
        self.calls = 0

    async def run(self, func: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
        self.calls += 1
        return await asyncio.to_thread(func, *args, **kwargs)


def _owner(
    db: HubDatabase, *, mode: str = "hub", executor: _Executor | None = None
) -> SimpleNamespace:
    """A runner stand-in carrying the instances ``start_periodic_tasks`` reads."""
    return SimpleNamespace(
        effects=[],
        database=db,
        db_executor=executor,
        http_server=SimpleNamespace(app=SimpleNamespace(state=SimpleNamespace())),
        bootstrap_config=SimpleNamespace(run_mode=lambda: mode),
        _shutdown_requested=False,
    )


def _original_loop(group: str, owner: SimpleNamespace) -> LoopRun:
    """The group's Python loop, started with the arguments ``start_periodic_tasks`` passes."""
    db = owner.database
    run_db = getattr(owner.db_executor, "run", None)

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
                    await hook_receipt_retention_loop(db, shutdown, run_db=run_db)
            case "zombie-message-cleanup":
                with _sleep_seam(messaging_loops, ending):
                    await cleanup_zombie_messages_loop(db, shutdown)
            case "comms-message-cleanup":
                await cleanup_comms_messages_loop(db, shutdown, run_db=run_db, sleep=ending)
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


@pytest.fixture(autouse=True)
def _case_mailbox_view_dropped(temp_db: HubDatabase) -> Iterator[None]:
    """Drop the view the zombie-message case seed creates. The per-test schema reset empties
    tables only, so the view would outlive the test; this runs after every test, pass or fail."""
    try:
        yield
    finally:
        temp_db.execute("DROP VIEW IF EXISTS periodic_case_mailbox")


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
    groups: tuple[GroupDef, ...] | None = None,
) -> list[Reply]:
    """Run ``count`` attempts of ``group`` on one attempt runner; return each finished reply.

    ``before_attempt`` and ``after_attempt`` are called with each attempt's sequence number.
    ``groups`` is the group table already built for ``owner``, built here when not given.
    """
    runner = AttemptRunner(GENERATION, messaging.groups(owner) if groups is None else groups)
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


@pytest.mark.usefixtures("home")
def test_cases_cover_every_messaging_group_of_the_loop_list(temp_db: HubDatabase) -> None:
    built = _built(_owner(temp_db))

    assert sorted(built) == sorted(LISTED), "the hub owner serves every messaging group"
    assert sorted(CASES["groups"]) == sorted(LISTED), "every messaging group has a case set"
    for name, row in LISTED.items():
        case = CASES["groups"][name]
        assert case["dependency"]["kind"] in DEPENDENCY_KINDS, f"{name}: a dependency case"
        if case["dependency"]["kind"] == "db_executor":
            assert sorted(c["name"] for c in case["dependency"]["cases"]) == EXECUTOR_LABELS, (
                f"{name}: an executor-present and an executor-absent case"
            )
        assert case["failure_outcome"]["attempt"]["ok"] is False, f"{name}: failure outcome"
        assert row["gates"]["config"] == [], f"{name}: the loop reads no config gate"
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
    expected = case["failure_outcome"]["attempt"]
    for reply in replies:
        assert {key: reply[key] for key in expected} == expected, f"{group}: {reply}"
        assert FAILURE in str(reply["error"]), f"{group}: {reply}"
        _assert_next_delay(reply, case, "failure_next_delay_ms", group)
    assert len(replies) == ITERATIONS, f"{group}: the attempt after a failure still runs"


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


@pytest.mark.usefixtures("home")
def test_a_node_owner_builds_only_the_machine_local_groups(temp_db: HubDatabase) -> None:
    machine_local = {name for name, row in LISTED.items() if not row["gates"]["hub_only"]}
    assert machine_local == set(LISTED) - HUB_ONLY_PERIODIC_TASKS, "the list follows Python"

    hub = set(_built(_owner(temp_db, mode="hub")))
    assert hub == set(LISTED), "a hub owner builds every messaging group"
    node = set(_built(_owner(temp_db, mode="node")))
    assert node == machine_local, "a node owner skips the hub-only groups"


@pytest.mark.parametrize("group", ABSENT_ROOT_GROUPS)
async def test_a_missing_file_root_gives_the_pass_nothing_to_change(
    group: str, temp_db: HubDatabase, messaging_run: RunDatabase, home: _Home
) -> None:
    case = CASES["groups"][group]
    root = _root(home, case["dependency"]["root"])

    _seed(temp_db, case, home)
    shutil.rmtree(root)
    recorded = await _record(messaging_run, group, _owner(temp_db), case)
    assert not any(_changed(iteration) for iteration in recorded), f"{group}: no table change"
    assert _files(home) == {}, f"{group}: the loop finds and creates no file"

    _seed(temp_db, case, home)
    shutil.rmtree(root)
    observed = await _replay(messaging_run, group, _owner(temp_db), case)
    assert periodic_corpus.diff_iterations(recorded, observed) == [], f"{group}: table deltas"
    assert _files(home) == {}, f"{group}: the group finds and creates no file"

    _seed(temp_db, case, home)
    shutil.rmtree(root)
    replies = await _attempts(_owner(temp_db), group, ITERATIONS)
    assert [reply["ok"] for reply in replies] == [True] * ITERATIONS, f"{group}: {replies}"
    for reply in replies:
        _assert_next_delay(reply, case, "next_delay_ms", group)


@pytest.mark.parametrize(("group", "labelled"), EXECUTOR_CASES)
async def test_the_group_hands_a_database_executor_what_the_loop_hands_it(
    group: str,
    labelled: dict[str, Any],
    temp_db: HubDatabase,
    messaging_run: RunDatabase,
    home: _Home,
) -> None:
    case = CASES["groups"][group]
    held: bool = labelled["executor"]
    calls = case["dependency"]["executor_calls_per_pass"] * ITERATIONS if held else 0
    where = f"{group} {labelled['name']}"

    def owner_and_executor() -> tuple[SimpleNamespace, _Executor]:
        """The owner, holding the counting executor only when the case gives it one."""
        executor = _Executor()
        return _owner(temp_db, executor=executor if held else None), executor

    _seed(temp_db, case, home)
    recording_owner, recording_executor = owner_and_executor()
    files_before = _files(home)
    recorded = await _record(messaging_run, group, recording_owner, case)
    recorded_files = files_delta(files_before, _files(home))
    assert (recording_owner.db_executor is not None) is held, f"{where}: the owner's executor"
    assert _changed(recorded[0]) or not _no_files_change(recorded_files), (
        f"{where}: the seed still gives the loop work to do"
    )
    assert recording_executor.calls == calls, f"{where}: the loop's executor calls"

    _seed(temp_db, case, home)
    replay_owner, replay_executor = owner_and_executor()
    files_before = _files(home)
    observed = await _replay(messaging_run, group, replay_owner, case)
    assert periodic_corpus.diff_iterations(recorded, observed) == [], f"{where}: table deltas"
    assert files_delta(files_before, _files(home)) == recorded_files, f"{where}: files"
    assert replay_executor.calls == calls, f"{where}: the group's executor calls"


async def test_the_hook_inbox_drain_consumes_receipts_only_with_an_api_key(
    temp_db: HubDatabase, messaging_run: RunDatabase, home: _Home
) -> None:
    case = CASES["groups"][INBOX_GROUP]
    token: dict[str, Any] = case["token"]
    token_case = {**case, "files": token["files"]}
    posted = mock.patch(
        "gobby.hooks.inbox._post_envelope",
        autospec=True,
        side_effect=AssertionError("a delivery receipt posts no hook"),
    )

    with posted as post:
        _seed(temp_db, token_case, home)
        files_before = _files(home)
        await _record(messaging_run, INBOX_GROUP, _owner(temp_db), token_case)
        assert _files(home) == files_before, "with no API key the loop leaves the receipt"

        _seed(temp_db, token_case, home)
        await _replay(messaging_run, INBOX_GROUP, _owner(temp_db), token_case)
        assert _files(home) == files_before, "with no API key the group leaves the receipt"

        bootstrap = daemon_bootstrap_path()
        bootstrap.write_text(
            bootstrap.read_text(encoding="utf-8") + f"api_key: {token['api_key']}\n",
            encoding="utf-8",
        )
        assert read_local_api_token() == token["api_key"], "the bootstrap now carries a key"

        _seed(temp_db, token_case, home)
        files_before = _files(home)
        await _record(messaging_run, INBOX_GROUP, _owner(temp_db), token_case)
        recorded_files = files_delta(files_before, _files(home))
        assert token["consumed"] in recorded_files["removed"], "the loop consumes the receipt"

        _seed(temp_db, token_case, home)
        files_before = _files(home)
        await _replay(messaging_run, INBOX_GROUP, _owner(temp_db), token_case)
        assert files_delta(files_before, _files(home)) == recorded_files, "the group consumes it"
    assert post.call_count == 0, "no hook envelope was posted"


async def _unreached_sleep(seconds: float) -> None:
    raise AssertionError(f"the loop slept {seconds} s after its stores failed to build")


async def test_a_comms_store_build_failure_fails_only_the_comms_group(
    temp_db: HubDatabase, messaging_run: RunDatabase, home: _Home
) -> None:
    case = CASES["groups"][COMMS_GROUP]
    build_failure: dict[str, Any] = case["build_failure"]
    blocked = _root(home, build_failure["root"])

    def seed_blocked() -> list[list[dict[str, Any]]]:
        if blocked.is_file():
            blocked.unlink()
        _seed(temp_db, case, home)
        shutil.rmtree(blocked)
        blocked.write_text(build_failure["content"], encoding="utf-8")
        return [snapshot_table(messaging_run, watch) for watch in case["watches"]]

    before = seed_blocked()
    with pytest.raises(FileExistsError):
        await _original_loop(COMMS_GROUP, _owner(temp_db))(lambda: False, _unreached_sleep)
    after = [snapshot_table(messaging_run, watch) for watch in case["watches"]]
    assert after == before, "the loop's task dies at its start and changes nothing"

    seed_blocked()
    owner = _owner(temp_db)
    assert sorted(_built(owner)) == sorted(LISTED), "every group still builds"
    observed = await _replay(messaging_run, COMMS_GROUP, owner, case)
    assert not any(_changed(iteration) for iteration in observed), "the comms group changes nothing"

    before = seed_blocked()
    replies = await _attempts(_owner(temp_db), COMMS_GROUP, ITERATIONS)
    expected = case["failure_outcome"]["attempt"]
    for reply in replies:
        assert {key: reply[key] for key in expected} == expected, f"{reply}"
        assert str(blocked) in str(reply["error"]), f"the build error is reported: {reply}"
    after = [snapshot_table(messaging_run, watch) for watch in case["watches"]]
    assert after == before, "no comms step ran"

    other = next(name for name in GROUPS if name != COMMS_GROUP)
    (reply,) = await _attempts(_owner(temp_db), other, 1)
    assert reply["ok"] is True, f"{other} still runs: {reply}"


async def test_the_comms_stores_exist_before_the_first_comms_step(
    temp_db: HubDatabase, messaging_run: RunDatabase, home: _Home
) -> None:
    case = CASES["groups"][COMMS_GROUP]
    messages = next(watch for watch in case["watches"] if watch["table"] == "comms_messages")
    _seed(temp_db, case, home)
    shutil.rmtree(home.attachments)
    owner = _owner(temp_db)

    groups = messaging.groups(owner)
    assert home.attachments.is_dir(), "building the groups creates the attachment directory"
    before = snapshot_table(messaging_run, messages)
    (reply,) = await _attempts(owner, COMMS_GROUP, 1, groups=groups)
    assert reply["ok"] is True, f"{reply}"
    assert len(snapshot_table(messaging_run, messages)) < len(before), "the aged message is gone"
