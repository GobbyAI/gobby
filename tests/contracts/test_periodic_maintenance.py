"""Corpus cases for the maintenance module's periodic groups (R4-21, R4-26, R4-27).

Each group is recorded by running its original Python loop for two iterations on one retained
instance, with the arguments ``start_periodic_tasks`` passes it. The same seed is then replayed
through the worker's periodic ops on the real facade, observed live. A case passes when the
replay's per-iteration table deltas, file changes and owner effects equal the recording's, and
the worker's ``finished`` reply carries the loop's next delay.

The owner is a stand-in for the runner with the attribute names ``start_periodic_tasks`` reads.
"""

from __future__ import annotations

import asyncio
import json
from collections.abc import AsyncIterator, Callable, Iterator
from contextlib import asynccontextmanager, contextmanager
from pathlib import Path
from types import MappingProxyType, ModuleType, SimpleNamespace
from typing import TYPE_CHECKING, Any, cast
from unittest import mock

import pytest

from gobby import runner_maintenance_resources
from gobby.config.app import DaemonConfig
from gobby.config.logging import RUNTIME_LOG_FILENAME, LoggingSettings
from gobby.config.runtime import RuntimeActiveBundle
from gobby.config.runtime_models import ConfigSnapshot
from gobby.mcp_proxy.metrics import ToolMetricsManager
from gobby.mcp_proxy.metrics_events import MetricsEventStore
from gobby.paths import get_gobby_home
from gobby.runner_lifecycle_periodic import HUB_ONLY_PERIODIC_TASKS, _current_memory_manager
from gobby.runner_maintenance import (
    cleanup_chat_attachments_loop,
    expire_approval_timeouts_loop,
    loop_progress_cleanup_loop,
    memory_reconcile_loop,
    metric_snapshot_loop,
    metrics_archive_loop,
    metrics_cleanup_loop,
    purge_deleted_skills_loop,
    span_cleanup_loop,
    storage_hygiene,
    telemetry_loops,
    unmodeled_observation_cleanup_loop,
)
from gobby.runner_maintenance_audit import workflow_audit_cleanup_loop
from gobby.runner_maintenance_recurring import (
    _deterministic_startup_delay,
    tool_result_cleanup_loop,
)
from gobby.runner_maintenance_resources import resource_monitor_loop
from gobby.servers.chat_attachment_files import attachment_relative_locator
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.pipelines import LocalPipelineExecutionManager
from gobby.storage.projects import PERSONAL_PROJECT_ID
from gobby.storage.sessions import SessionManager
from gobby.utils.machine_id import require_machine_id
from gobby.worker.periodic import maintenance
from gobby.worker.periodic.runtime import AttemptRunner, GroupDef, Reply
from gobby.worker.periodic.schedule import first_run_ms
from tests.contracts import periodic_corpus
from tests.contracts.periodic_corpus import IsShutdownRequested, Iteration, LoopRun, Sleep
from tests.contracts.recorder_v3 import RunDatabase, files_delta, snapshot_files

if TYPE_CHECKING:
    from gobby.runner import GobbyRunner

pytestmark = pytest.mark.integration

ROOT = Path(__file__).resolve().parent / "periodic"
CASES: dict[str, Any] = json.loads((ROOT / "cases" / "maintenance.json").read_text())
LOOP_LIST: dict[str, Any] = json.loads((ROOT / "loop_list.json").read_text())
LISTED = {row["group"]: row for row in LOOP_LIST["groups"] if row.get("module") == "maintenance"}
GROUPS = sorted(CASES["groups"])
ITERATIONS = 2
GENERATION = 7
FAILURE = "synthetic maintenance failure"
OVER_LIMIT_SERVICE = "runtime_output_over_limit"
ATTEMPT_BOUND_SECONDS = 60.0
POLL_SECONDS = 0.01
RUNTIME_LOG_BYTES = 2 * 1024 * 1024


class _EffectSet(set[str]):
    """The owner's degraded-service set, logging each add and discard in order."""

    def __init__(self, effects: list[tuple[str, ...]]) -> None:
        super().__init__()
        self._effects = effects

    def add(self, element: str) -> None:
        self._effects.append(("degraded.add", element))
        super().add(element)

    def discard(self, element: str) -> None:
        self._effects.append(("degraded.discard", element))
        super().discard(element)


class _MemoryManager:
    """A memory manager whose reconciliation returns a fixed report and logs each call."""

    def __init__(self, effects: list[tuple[str, ...]], report: dict[str, Any]) -> None:
        self._effects = effects
        self.report = report

    async def reconcile_stores(self, dry_run: bool = False) -> dict[str, Any]:
        self._effects.append(("memory.reconcile_stores", f"dry_run={dry_run}"))
        return self.report


class _Capture:
    """A runtime capture whose config the test may replace between attempts."""

    def __init__(self, config: DaemonConfig, services: dict[str, object]) -> None:
        self.config = config
        self.services = services

    def __call__(self) -> RuntimeActiveBundle:
        snapshot = ConfigSnapshot(
            revision=1,
            desired=self.config,
            active=self.config,
            row_revisions={},
            pending_restart_keys=frozenset(),
            failed_live_keys={},
        )
        return RuntimeActiveBundle(snapshot=snapshot, services=MappingProxyType(self.services))


class _SleepProxy:
    """A loop module's ``asyncio`` name with ``sleep`` replaced, for loops with no sleep seam."""

    def __init__(self, sleep: Sleep) -> None:
        self.sleep = sleep

    def __getattr__(self, name: str) -> Any:
        return getattr(asyncio, name)


def _config(logs_dir: Path, *, gc_minutes: int = 60) -> DaemonConfig:
    return DaemonConfig(
        logging=LoggingSettings(dir=str(logs_dir), runtime_max_size_mb=1),
        chat={"attachment_gc_interval_minutes": gc_minutes},
    )


def _owner(
    db: HubDatabase,
    logs_dir: Path,
    *,
    mode: str = "hub",
    with_memory: bool = True,
    current_memory: bool = True,
    report: dict[str, Any] | None = None,
    gc_minutes: int = 60,
) -> SimpleNamespace:
    """A runner stand-in carrying the instances ``start_periodic_tasks`` reads."""
    effects: list[tuple[str, ...]] = []
    manager = _MemoryManager(effects, report if report is not None else {}) if with_memory else None
    services: dict[str, object] = {
        "memory_services": SimpleNamespace(memory_manager=manager if current_memory else None)
    }
    return SimpleNamespace(
        effects=effects,
        database=db,
        db_executor=None,
        metrics_manager=ToolMetricsManager(db),
        metrics_event_store=MetricsEventStore(db),
        memory_manager=manager,
        config_runtime=SimpleNamespace(
            capture=_Capture(_config(logs_dir, gc_minutes=gc_minutes), services)
        ),
        bootstrap_config=SimpleNamespace(run_mode=lambda: mode),
        degraded_services=_EffectSet(effects),
        http_server=None,
        _shutdown_requested=False,
    )


@contextmanager
def _sleep_seam(module: ModuleType, sleep: Sleep) -> Iterator[None]:
    with mock.patch.object(module, "asyncio", _SleepProxy(sleep)):
        yield


def _set_over_limit(owner: SimpleNamespace) -> Callable[[bool], None]:
    """The flag setter ``start_periodic_tasks`` hands the resource monitor."""

    def set_runtime_output_over_limit(over_limit: bool) -> None:
        if over_limit:
            owner.degraded_services.add(OVER_LIMIT_SERVICE)
        else:
            owner.degraded_services.discard(OVER_LIMIT_SERVICE)

    return set_runtime_output_over_limit


def _original_loop(group: str, owner: SimpleNamespace) -> LoopRun:
    """The group's Python loop, started with the arguments ``start_periodic_tasks`` passes."""
    db, capture = owner.database, owner.config_runtime.capture

    async def run(shutdown: IsShutdownRequested, sleep: Sleep) -> None:
        match group:
            case "metrics-cleanup":
                await metrics_cleanup_loop(owner.metrics_manager, shutdown, sleep=sleep)
            case "tool-result-cleanup":
                await tool_result_cleanup_loop(db, shutdown, capture_bundle=capture, sleep=sleep)
            case "workflow-audit-cleanup":
                await workflow_audit_cleanup_loop(db, shutdown, capture_bundle=capture, sleep=sleep)
            case "metrics-archive":
                await metrics_archive_loop(owner.metrics_event_store, shutdown, sleep=sleep)
            case "span-cleanup":
                with _sleep_seam(telemetry_loops, sleep):
                    await span_cleanup_loop(db, shutdown, capture_bundle=capture)
            case "unmodeled-observation-cleanup":
                with _sleep_seam(telemetry_loops, sleep):
                    await unmodeled_observation_cleanup_loop(db, shutdown)
            case "loop-progress-cleanup":
                with _sleep_seam(telemetry_loops, sleep):
                    await loop_progress_cleanup_loop(db, shutdown)
            case "memory-reconcile":
                await memory_reconcile_loop(
                    lambda: _current_memory_manager(cast("GobbyRunner", owner)),
                    shutdown,
                    sleep=sleep,
                )
            case "skill-retention-purge":
                await purge_deleted_skills_loop(db, shutdown, capture_bundle=capture, sleep=sleep)
            case "chat-attachment-cleanup":
                await cleanup_chat_attachments_loop(
                    db, shutdown, capture_bundle=capture, sleep=sleep
                )
            case "metric-snapshot":
                with _sleep_seam(telemetry_loops, sleep):
                    await metric_snapshot_loop(db, shutdown)
            case "resource-monitor":
                with _sleep_seam(runner_maintenance_resources, sleep):
                    await resource_monitor_loop(
                        shutdown, _set_over_limit(owner), capture_bundle=capture
                    )
            case "approval-timeout-expiry":
                manager = LocalPipelineExecutionManager(db, project_id=None)
                with _sleep_seam(storage_hygiene, sleep):
                    await expire_approval_timeouts_loop(manager, shutdown)
            case _:
                raise AssertionError(f"no original loop is wired for {group!r}")

    return run


@pytest.fixture
def maintenance_run(
    temp_db: HubDatabase, postgres_database_url: str, postgres_schema: str
) -> RunDatabase:
    """The per-test migrated schema as a recorder run database."""
    scoped = postgres_database_url + f"?options=-csearch_path%3D{postgres_schema}"
    return RunDatabase(name=postgres_schema, url=scoped, base_url=postgres_database_url)


@pytest.fixture
def logs_dir(tmp_path: Path) -> Path:
    path = tmp_path / "logs"
    path.mkdir()
    return path


@pytest.fixture
def files_home(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Path:
    """A local-mode bootstrap whose files_home is a temporary directory."""
    path = tmp_path / "files_home"
    path.mkdir()
    monkeypatch.setenv("GOBBY_HOME", str(tmp_path / "gobby-home"))
    _write_bootstrap(f"datastore_mode: local\nfiles_home: {path}\n")
    return path


def _write_bootstrap(text: str) -> None:
    home = get_gobby_home()
    home.mkdir(parents=True, exist_ok=True)
    bootstrap = home / "bootstrap.yaml"
    bootstrap.write_text(text, encoding="utf-8")
    bootstrap.chmod(0o600)


def _seed(db: HubDatabase, case: dict[str, Any], files_root: Path | None, logs: Path) -> None:
    """Clear the case's tables and files, then apply its seed."""
    for table in case["tables"]:
        assert table.isidentifier(), f"case table {table!r} is not a plain identifier"
        db.execute(f"DELETE FROM {table}")
    session = SessionManager(db).register(
        external_id="periodic-maintenance-case",
        machine_id=require_machine_id(),
        source="claude",
        project_id=PERSONAL_PROJECT_ID,
    )
    params = {
        "project_id": PERSONAL_PROJECT_ID,
        "machine_id": require_machine_id(),
        "session_id": session.id,
    }
    for statement in case["seed"]:
        db.execute(statement, params)
    if files_root is not None:
        for entry in case.get("files", []):
            path = files_root / attachment_relative_locator(
                PERSONAL_PROJECT_ID, entry["attachment_id"], entry["filename"]
            )
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(entry["content"])
    runtime_log = logs / RUNTIME_LOG_FILENAME
    runtime_log.unlink(missing_ok=True)
    if case.get("environment") == "logs_dir":
        runtime_log.write_bytes(b"\0" * RUNTIME_LOG_BYTES)


def _files(root: Path | None) -> dict[str, str]:
    return {} if root is None else snapshot_files(root, "**/*")


def _built(owner: SimpleNamespace) -> dict[str, GroupDef]:
    return {definition.name: definition for definition in maintenance.groups(owner)}


def _changed(iteration: Iteration) -> bool:
    return any(
        delta["added"] or delta["removed"] or delta["changed"] for delta in iteration.values()
    )


async def _record(
    run: RunDatabase, group: str, owner: SimpleNamespace, case: dict[str, Any]
) -> list[Iteration]:
    return await periodic_corpus.record_loop(
        run,
        _original_loop(group, owner),
        iterations=ITERATIONS,
        watches=case["watches"],
        leading_sleeps=case["leading_sleeps"],
    )


async def _replay(
    run: RunDatabase, group: str, owner: SimpleNamespace, case: dict[str, Any]
) -> list[Iteration]:
    return await periodic_corpus.replay_group(
        run,
        maintenance.groups,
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
) -> list[Reply]:
    """Run ``count`` attempts of ``group`` on one attempt runner; return each finished reply.

    ``before_attempt`` is called with each attempt's sequence number before it starts.
    """
    runner = AttemptRunner(GENERATION, maintenance.groups(owner))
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
    finally:
        await runner.close()
    return replies


@asynccontextmanager
async def _failing(case: dict[str, Any], owner: SimpleNamespace) -> AsyncIterator[mock.MagicMock]:
    """Make the case's failure callee raise for the duration of the block."""
    target: str = case["failure"]
    error = RuntimeError(FAILURE)
    if target.startswith("owner:"):
        attribute, method = target.removeprefix("owner:").split(".")
        with mock.patch.object(
            getattr(owner, attribute), method, autospec=True, side_effect=error
        ) as patched:
            yield patched
    else:
        with mock.patch(target, autospec=True, side_effect=error) as patched:
            yield patched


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


def test_cases_cover_every_maintenance_group_of_the_loop_list(
    temp_db: HubDatabase, logs_dir: Path
) -> None:
    built = _built(_owner(temp_db, logs_dir))

    assert sorted(built) == sorted(LISTED), "the hub owner serves every maintenance group"
    assert sorted(CASES["groups"]) == sorted(LISTED), "every maintenance group has a case set"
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
    group: str,
    temp_db: HubDatabase,
    maintenance_run: RunDatabase,
    logs_dir: Path,
    files_home: Path,
) -> None:
    case = CASES["groups"][group]
    files_root = files_home if case.get("environment") == "files_home" else None
    _seed(temp_db, case, files_root, logs_dir)
    recording_owner = _owner(temp_db, logs_dir)
    files_before = _files(files_root)
    recorded = await _record(maintenance_run, group, recording_owner, case)
    recorded_files = files_delta(files_before, _files(files_root))
    assert _changed(recorded[0]) or recording_owner.effects, (
        f"{group}: the seed gives the loop's first iteration work to do"
    )

    _seed(temp_db, case, files_root, logs_dir)
    replay_owner = _owner(temp_db, logs_dir)
    assert group in _built(replay_owner), f"{group}: the worker serves the group"
    files_before = _files(files_root)
    observed = await _replay(maintenance_run, group, replay_owner, case)

    assert periodic_corpus.diff_iterations(recorded, observed) == [], f"{group}: table deltas"
    assert files_delta(files_before, _files(files_root)) == recorded_files, f"{group}: files"
    assert replay_owner.effects == recording_owner.effects, f"{group}: owner effects"

    _seed(temp_db, case, files_root, logs_dir)
    replies = await _attempts(_owner(temp_db, logs_dir), group, 1)
    assert replies[0]["ok"] is True, f"{group}: {replies[0]}"
    assert replies[0]["next_delay_ms"] == case["next_delay_ms"], f"{group}: next delay"


@pytest.mark.parametrize("group", GROUPS)
async def test_a_failing_iteration_is_reported_and_the_next_still_runs(
    group: str,
    temp_db: HubDatabase,
    maintenance_run: RunDatabase,
    logs_dir: Path,
    files_home: Path,
) -> None:
    case = CASES["groups"][group]
    files_root = files_home if case.get("environment") == "files_home" else None
    _seed(temp_db, case, files_root, logs_dir)
    recording_owner = _owner(temp_db, logs_dir)
    async with _failing(case, recording_owner) as failing:
        recorded = await _record(maintenance_run, group, recording_owner, case)
    recorded_calls = case.get("failure_recorded_calls", ITERATIONS)
    assert failing.call_count == recorded_calls, f"{group}: the loop retried its callee each pass"

    _seed(temp_db, case, files_root, logs_dir)
    replay_owner = _owner(temp_db, logs_dir)
    assert group in _built(replay_owner), f"{group}: the worker serves the group"
    async with _failing(case, replay_owner) as failing:
        observed = await _replay(maintenance_run, group, replay_owner, case)
    assert failing.call_count == ITERATIONS, f"{group}: the replay ran its callee each attempt"
    assert periodic_corpus.diff_iterations(recorded, observed) == [], f"{group}: table deltas"
    assert replay_owner.effects == recording_owner.effects, f"{group}: owner effects"

    _seed(temp_db, case, files_root, logs_dir)
    attempt_owner = _owner(temp_db, logs_dir)
    async with _failing(case, attempt_owner):
        replies = await _attempts(attempt_owner, group, ITERATIONS)
    assert [reply["ok"] for reply in replies] == [False, False], f"{group}: {replies}"
    assert all(FAILURE in str(reply["error"]) for reply in replies), f"{group}: {replies}"
    assert [reply["next_delay_ms"] for reply in replies] == [
        case["failure_next_delay_ms"]
    ] * ITERATIONS, f"{group}: next delay after a failure"


def test_a_node_owner_builds_only_the_machine_local_groups(
    temp_db: HubDatabase, logs_dir: Path
) -> None:
    machine_local = {name for name, row in LISTED.items() if not row["gates"]["hub_only"]}
    assert machine_local == set(LISTED) - HUB_ONLY_PERIODIC_TASKS, "the list follows Python"

    hub = set(_built(_owner(temp_db, logs_dir, mode="hub")))
    assert hub == set(LISTED), "a hub owner builds every maintenance group"
    node = set(_built(_owner(temp_db, logs_dir, mode="node")))
    assert node == machine_local, "a node owner skips the hub-only groups"


def test_memory_reconcile_is_built_only_with_a_memory_manager(
    temp_db: HubDatabase, logs_dir: Path
) -> None:
    with_manager = set(_built(_owner(temp_db, logs_dir, with_memory=True)))
    assert "memory-reconcile" in with_manager, "a memory manager at build time builds the group"
    without = set(_built(_owner(temp_db, logs_dir, with_memory=False)))
    assert without == with_manager - {"memory-reconcile"}, "no manager, no memory reconcile"


async def test_memory_reconcile_with_no_current_manager_reconciles_nothing(
    temp_db: HubDatabase, maintenance_run: RunDatabase, logs_dir: Path
) -> None:
    case = CASES["groups"]["memory-reconcile"]
    control = _owner(temp_db, logs_dir)
    await _record(maintenance_run, "memory-reconcile", control, case)
    assert len(control.effects) == ITERATIONS, "the current manager is reconciled each pass"
    recording_owner = _owner(temp_db, logs_dir, current_memory=False)
    await _record(maintenance_run, "memory-reconcile", recording_owner, case)
    assert recording_owner.effects == [], "a pass with no current manager reconciles nothing"

    replay_owner = _owner(temp_db, logs_dir, current_memory=False)
    assert "memory-reconcile" in _built(replay_owner), "the build-time manager builds the group"
    replies = await _attempts(replay_owner, "memory-reconcile", ITERATIONS)
    assert [reply["ok"] for reply in replies] == [True, True], f"{replies}"
    assert replay_owner.effects == [], "the worker resolves the manager per attempt"


async def test_memory_reconcile_backs_off_after_a_reported_vector_store_error(
    temp_db: HubDatabase, logs_dir: Path
) -> None:
    control = _owner(temp_db, logs_dir)
    assert "memory-reconcile" in _built(control), "the worker serves memory reconcile"
    (clean,) = await _attempts(control, "memory-reconcile", 1)
    assert (clean["ok"], clean["next_delay_ms"]) == (True, 86_400_000), f"{clean}"

    erring = _owner(temp_db, logs_dir, report={"qdrant": {"error": "synthetic store error"}})
    (backed_off,) = await _attempts(erring, "memory-reconcile", 1)
    assert (backed_off["ok"], backed_off["next_delay_ms"]) == (True, 300_000), f"{backed_off}"


async def test_chat_attachment_sweep_without_a_local_files_home_changes_nothing(
    temp_db: HubDatabase,
    maintenance_run: RunDatabase,
    logs_dir: Path,
    files_home: Path,
) -> None:
    group = "chat-attachment-cleanup"
    case = CASES["groups"][group]
    _seed(temp_db, case, files_home, logs_dir)
    control = await _record(maintenance_run, group, _owner(temp_db, logs_dir), case)
    assert _changed(control[0]), "with files_home the aged attachment is removed"

    # A remote-mode daemon has no local files_home, so the sweep has nothing to own.
    _write_bootstrap("datastore_mode: remote\nhub_daemon_url: http://hub.example.test:60887\n")
    _seed(temp_db, case, None, logs_dir)
    recorded = await _record(maintenance_run, group, _owner(temp_db, logs_dir), case)
    assert not any(_changed(iteration) for iteration in recorded), "no files_home, no sweep"

    _seed(temp_db, case, None, logs_dir)
    replay_owner = _owner(temp_db, logs_dir)
    assert group in _built(replay_owner), "the worker serves the attachment sweep"
    observed = await _replay(maintenance_run, group, replay_owner, case)
    assert periodic_corpus.diff_iterations(recorded, observed) == [], "the replay changes nothing"


async def test_chat_attachment_interval_follows_each_attempts_config(
    temp_db: HubDatabase, logs_dir: Path, files_home: Path
) -> None:
    owner = _owner(temp_db, logs_dir, gc_minutes=15)
    assert "chat-attachment-cleanup" in _built(owner), "the worker serves the attachment sweep"
    minutes = {1: 15, 2: 30}

    def reconfigure(seq: int) -> None:
        owner.config_runtime.capture.config = _config(logs_dir, gc_minutes=minutes[seq])

    replies = await _attempts(
        owner, "chat-attachment-cleanup", ITERATIONS, before_attempt=reconfigure
    )
    delays = [reply["next_delay_ms"] for reply in replies]
    assert delays == [900_000, 1_800_000], "each attempt sleeps by its own captured interval"


async def test_resource_monitor_with_no_runtime_log_clears_the_flag(
    temp_db: HubDatabase, maintenance_run: RunDatabase, logs_dir: Path
) -> None:
    group = "resource-monitor"
    case = CASES["groups"][group]
    _seed(temp_db, case, None, logs_dir)
    control = _owner(temp_db, logs_dir)
    await _record(maintenance_run, group, control, case)
    assert control.effects == [("degraded.add", OVER_LIMIT_SERVICE)] * ITERATIONS, "control"

    missing = {**case, "environment": None}
    _seed(temp_db, missing, None, logs_dir)
    recording_owner = _owner(temp_db, logs_dir)
    await _record(maintenance_run, group, recording_owner, missing)
    assert recording_owner.effects == [("degraded.discard", OVER_LIMIT_SERVICE)] * ITERATIONS

    replay_owner = _owner(temp_db, logs_dir)
    assert group in _built(replay_owner), "the worker serves the resource monitor"
    await _replay(maintenance_run, group, replay_owner, missing)
    assert replay_owner.effects == recording_owner.effects, "the replay clears the flag the same"
