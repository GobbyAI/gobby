"""Corpus cases for the system automation group.

One iteration of ``SystemAutomationLoop`` is the stale-claim sweep, then pipeline maintenance,
both under the loop's tick lock, with a claim-sweep failure skipping pipeline maintenance and a
tick timeout. The cases in ``periodic/cases/automation.json`` record the original loop on one
retained instance and replay the group through the worker facade on a fresh schema, observed
live. The direct tests drive ``periodic.schedule``, ``start`` and ``poll`` to read each
segment's ``finished`` reply, which the corpus replay does not return, and to pass the
iteration deadline the driver sends.

Every fault enters through the loop's constructor seams (``run_db``, ``pipeline_heartbeat``,
``capture_bundle``), so the original loop and the group meet the same fault on the same
retained instance.
"""

from __future__ import annotations

import asyncio
import contextlib
import json
import logging
from collections.abc import AsyncIterator, Callable, Iterator, Mapping
from dataclasses import dataclass, field
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from unittest import mock

import pytest

from gobby import system_automation
from gobby.config.app import DaemonConfig
from gobby.storage.agents import LocalAgentRunManager
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.pipelines import LocalPipelineExecutionManager
from gobby.storage.schema_contract import apply_schema
from gobby.storage.sessions import SessionManager
from gobby.storage.tasks import LocalTaskManager
from gobby.system_automation import SystemAutomationLoop
from gobby.worker.gate import owner_scope
from gobby.worker.periodic import automation, runtime, steps
from gobby.workflows.pipeline_heartbeat import PipelineHeartbeat
from tests.config_runtime_helpers import static_runtime_capture
from tests.contracts import periodic_corpus
from tests.contracts.periodic_corpus import IsShutdownRequested, LoopRun, Sleep
from tests.contracts.recorder_v3 import RunDatabase
from tests.fixtures.postgres import isolated_test_schema

PERIODIC = Path(__file__).parent / "periodic"
CASES: dict[str, Any] = json.loads((PERIODIC / "cases" / "automation.json").read_text())
LOOP_LIST: dict[str, Any] = json.loads((PERIODIC / "loop_list.json").read_text())
GROUP: str = CASES["group"]
WATCHES: list[dict[str, Any]] = CASES["watches"]
SEED: dict[str, Any] = CASES["seed"]
STALE_TASK, LIVE_TASK = (task["id"] for task in SEED["tasks"])
STALLED_EXECUTION = SEED["pipeline_executions"][0]["id"]

CLAIM_SWEEP = "sweep_stale_claims"
CLAIM_FAILURE = "synthetic claim sweep failure"
TIMEOUT_ERROR = f"automation_tick_timeout:{system_automation.AUTOMATION_TICK_TIMEOUT_SECONDS:g}s"
GENERATION = 1
TICK_BUDGET_MS = 120_000
SHORT_BUDGET_MS = 200
FINISH_BOUND_SECONDS = 60.0
POLL_SECONDS = 0.01

Hub = tuple[RunDatabase, PostgresHubDatabase]
Call = tuple[str, bool]


@dataclass
class Seams:
    """The loop's ``run_db`` seam: logs each callee with the tick lock's state, and injects
    the case's fault into the claim sweep."""

    fault: str | None = None
    calls: list[Call] = field(default_factory=list)
    loop: SystemAutomationLoop | None = None
    release: asyncio.Event = field(default_factory=asyncio.Event)

    def tick_lock_held(self) -> bool:
        return self.loop is not None and self.loop._tick_lock.locked()

    async def run_db(self, func: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
        name = getattr(func, "__name__", repr(func))
        self.calls.append((name, self.tick_lock_held()))
        if name == CLAIM_SWEEP and self.fault == "claim_sweep_raises":
            raise RuntimeError(CLAIM_FAILURE)
        if name == CLAIM_SWEEP and self.fault == "claim_sweep_hangs":
            await self.release.wait()
        return await asyncio.to_thread(func, *args, **kwargs)


def build_loop(
    db: PostgresHubDatabase,
    seams: Seams,
    *,
    enabled: bool = True,
    interval_seconds: int = 60,
    heartbeat: bool = True,
) -> SystemAutomationLoop:
    """A loop wired as ``runner_init/cron.py`` wires it, with ``seams`` as its ``run_db``."""
    config = DaemonConfig(
        system_loops={"automation": {"enabled": enabled, "interval_seconds": interval_seconds}}
    )
    pipeline_heartbeat = (
        PipelineHeartbeat(
            execution_manager=LocalPipelineExecutionManager(db=db, project_id=None),
            task_manager=LocalTaskManager(db),
            agent_run_manager=LocalAgentRunManager(db),
            session_manager=SessionManager(db),
            run_db=seams.run_db,
        )
        if heartbeat
        else None
    )
    loop = SystemAutomationLoop(
        db=db,
        capture_bundle=static_runtime_capture(config),
        pipeline_heartbeat=pipeline_heartbeat,
        run_db=seams.run_db,
    )
    seams.loop = loop
    return loop


def seed(db: PostgresHubDatabase) -> None:
    """The case seed: a stale and a live claim, and an execution stalled while pending."""
    db.execute(
        "INSERT INTO users (id, email, name, password_hash) VALUES (%s, %s, %s, %s)",
        (SEED["user"], "corpus@example.invalid", "corpus", "unused"),
    )
    db.execute(
        "INSERT INTO machines (id, owner_user_id) VALUES (%s, %s)", (SEED["machine"], SEED["user"])
    )
    db.execute(
        "INSERT INTO projects (id, name) VALUES (%s, %s)", (SEED["project"], "synthetic-project")
    )
    for session in SEED["sessions"]:
        db.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status) "
            "VALUES (%s, %s, %s, %s, %s, %s)",
            (
                session["id"],
                f"external-{session['id']}",
                SEED["machine"],
                "claude",
                SEED["project"],
                session["status"],
            ),
        )
    for task in SEED["tasks"]:
        db.execute(
            "INSERT INTO tasks (id, project_id, title, claimed_by_session_id) "
            "VALUES (%s, %s, %s, %s)",
            (task["id"], SEED["project"], f"task {task['id']}", task["claimed_by"]),
        )
    for execution in SEED["pipeline_executions"]:
        db.execute(
            "INSERT INTO pipeline_executions (id, pipeline_name, project_id, status, updated_at) "
            "VALUES (%s, %s, %s, %s, now() - make_interval(secs => %s))",
            (
                execution["id"],
                execution["pipeline_name"],
                SEED["project"],
                execution["status"],
                execution["age_seconds"],
            ),
        )


@pytest.fixture
def fresh_hub(postgres_database_url: str) -> Iterator[Callable[[], Hub]]:
    """Open fresh migrated, seeded schemas; each is dropped at teardown."""
    with contextlib.ExitStack() as stack:

        def open_one() -> Hub:
            schema = stack.enter_context(isolated_test_schema(postgres_database_url, "automation"))
            apply_schema(postgres_database_url, schema=schema)
            url = postgres_database_url + f"?options=-csearch_path%3D{schema}"
            db = PostgresHubDatabase(url)
            stack.callback(db.close)
            seed(db)
            return RunDatabase(name=schema, url=url, base_url=postgres_database_url), db

        yield open_one


def recorded_run(loop: SystemAutomationLoop) -> LoopRun:
    """The original ``_run_loop`` through ``start``/``stop``, its sleep given to the harness.

    The module's ``asyncio`` name is replaced by a copy whose ``sleep`` is the harness's, so
    the harness's own sleeps are untouched. The last sleep raises the cancellation the loop
    breaks on.
    """

    async def run(is_shutdown_requested: IsShutdownRequested, sleep: Sleep) -> None:
        done = asyncio.Event()

        async def loop_sleep(seconds: float) -> None:
            await sleep(seconds)
            if is_shutdown_requested():
                done.set()
                raise asyncio.CancelledError

        shim = SimpleNamespace(
            **{name: getattr(asyncio, name) for name in dir(asyncio) if not name.startswith("_")}
        )
        shim.sleep = loop_sleep
        with mock.patch.object(system_automation, "asyncio", shim):
            await loop.start()
            await done.wait()
            await loop.stop()

    return run


def effect_counts(iteration: Mapping[str, Mapping[str, list[Any]]]) -> dict[str, int]:
    return {
        table: len(delta["added"]) + len(delta["removed"]) + len(delta["changed"])
        for table, delta in iteration.items()
    }


def owner_of(loop: SystemAutomationLoop) -> SimpleNamespace:
    """The worker owner, holding the retained loop where the runner holds it."""
    return SimpleNamespace(system_automation_loop=loop)


@dataclass(frozen=True)
class Scheduled:
    """This generation's segment plan for the group, as ``periodic.schedule`` returned it."""

    segments: tuple[int, ...]

    async def run_attempt(self, seq: int, deadline_ms: int) -> list[dict[str, Any]]:
        """Run attempt ``seq`` segment by segment under the remaining budget ``deadline_ms``.

        Returns each segment's ``finished`` reply, stopping after one that skips the rest.
        """
        attempt = f"{GENERATION}:{GROUP}:{seq}"
        finished: list[dict[str, Any]] = []
        for segment in self.segments:
            reply = await runtime.periodic_start(
                group=GROUP, attempt=attempt, segment=segment, deadline_ms=deadline_ms
            )
            async with asyncio.timeout(FINISH_BOUND_SECONDS):
                while reply["status"] != "finished":
                    await asyncio.sleep(POLL_SECONDS)
                    reply = await runtime.periodic_poll(
                        group=GROUP, attempt=attempt, segment=segment
                    )
            finished.append(reply)
            if reply["skip_rest"]:
                break
        return finished


@contextlib.asynccontextmanager
async def scheduled(loop: SystemAutomationLoop) -> AsyncIterator[Scheduled]:
    """``periodic.schedule`` for this generation, with ``loop`` as the owner's instance."""
    with mock.patch.object(steps, "build_groups", automation.groups):
        with owner_scope(owner_of(loop)):
            reply = await runtime.periodic_schedule(generation=GENERATION, bound_natives=())
    groups = reply["groups"]
    assert isinstance(groups, list)
    try:
        plans = {entry["group"]: entry["segments"] for entry in groups}
        yield Scheduled(segments=tuple(entry["segment"] for entry in plans[GROUP]))
    finally:
        await runtime.close_current()


def row(db: PostgresHubDatabase, table: str, key: str) -> dict[str, Any]:
    found = db.fetchone(f"SELECT * FROM {table} WHERE id = %s", (key,))  # nosec B608
    assert found is not None
    return dict(found)


async def original_calls(fresh_hub: Callable[[], Hub]) -> list[Call]:
    """The callees one tick of the original loop makes on a fresh seeded schema."""
    _, db = fresh_hub()
    seams = Seams()
    await build_loop(db, seams).run_once(reason="interval")
    return seams.calls


CORPUS_CASES = [pytest.param(case, id=case["name"]) for case in CASES["cases"]]


@pytest.mark.parametrize("case", CORPUS_CASES)
async def test_case_replays_equal(case: dict[str, Any], fresh_hub: Callable[[], Hub]) -> None:
    config = case["config"]
    options: dict[str, Any] = {
        "enabled": config["enabled"],
        "interval_seconds": config["interval_seconds"],
        "heartbeat": case["heartbeat"],
    }
    recording_run, recording_db = fresh_hub()
    recording_seams = Seams(fault=case["fault"])
    recorded = await periodic_corpus.record_loop(
        recording_run,
        recorded_run(build_loop(recording_db, recording_seams, **options)),
        iterations=case["iterations"],
        watches=WATCHES,
    )
    replay_run, replay_db = fresh_hub()
    replay_seams = Seams(fault=case["fault"])

    observed = await periodic_corpus.replay_group(
        replay_run,
        automation.groups,
        group=GROUP,
        iterations=case["iterations"],
        watches=WATCHES,
        owner=owner_of(build_loop(replay_db, replay_seams, **options)),
    )

    assert replay_seams.calls == recording_seams.calls
    assert periodic_corpus.diff_iterations(recorded, observed) == []
    assert observed == recorded
    assert [effect_counts(iteration) for iteration in recorded] == case["effects"]
    if case["control"] is not None:
        # The zero-effect case's positive control: one enabled, fault-free iteration on the
        # replay schema the case left behind.
        control_seams = Seams()
        control = await periodic_corpus.replay_group(
            replay_run,
            automation.groups,
            group=GROUP,
            iterations=1,
            watches=WATCHES,
            owner=owner_of(build_loop(replay_db, control_seams, heartbeat=case["heartbeat"])),
        )
        assert [effect_counts(iteration) for iteration in control] == [case["control"]["effects"]]


async def test_claim_sweep_then_pipeline_maintenance_under_the_tick_lock(
    fresh_hub: Callable[[], Hub],
) -> None:
    expected_calls = await original_calls(fresh_hub)
    _, db = fresh_hub()
    seams = Seams()
    loop = build_loop(db, seams, interval_seconds=7)

    async with scheduled(loop) as plan:
        finished = await plan.run_attempt(1, TICK_BUDGET_MS)

    assert seams.calls == expected_calls
    assert seams.calls[0] == (CLAIM_SWEEP, True)
    assert len(seams.calls) > 1
    assert all(held for _, held in seams.calls)
    assert [(reply["ok"], reply["skip_rest"]) for reply in finished] == [(True, False)]
    assert finished[-1]["next_delay_ms"] == 7_000
    assert not seams.tick_lock_held()
    assert row(db, "tasks", STALE_TASK)["claimed_by_session_id"] is None
    assert row(db, "tasks", LIVE_TASK)["claimed_by_session_id"] is not None
    assert row(db, "pipeline_executions", STALLED_EXECUTION)["status"] == "failed"


async def test_claim_sweep_failure_skips_pipeline_maintenance(
    fresh_hub: Callable[[], Hub],
) -> None:
    _, db = fresh_hub()
    seams = Seams(fault="claim_sweep_raises")
    loop = build_loop(db, seams)

    async with scheduled(loop) as plan:
        finished = await plan.run_attempt(1, TICK_BUDGET_MS)

    assert seams.calls == [(CLAIM_SWEEP, True)]
    assert len(finished) == 1
    assert finished[0]["ok"] is False
    assert finished[0]["skip_rest"] is True
    assert CLAIM_FAILURE in finished[0]["error"]
    assert not seams.tick_lock_held()
    assert row(db, "tasks", STALE_TASK)["claimed_by_session_id"] is not None
    assert row(db, "pipeline_executions", STALLED_EXECUTION)["status"] == "pending"


async def test_tick_timeout_skips_the_rest_and_releases_the_tick_lock(
    fresh_hub: Callable[[], Hub],
) -> None:
    _, db = fresh_hub()
    seams = Seams(fault="claim_sweep_hangs")
    loop = build_loop(db, seams)
    group = next(entry for entry in LOOP_LIST["groups"] if entry["group"] == GROUP)

    async with scheduled(loop) as plan:
        timed_out = await plan.run_attempt(1, SHORT_BUDGET_MS)
        hung_calls = list(seams.calls)
        lock_held_after_timeout = seams.tick_lock_held()
        status_after_timeout = loop.status_snapshot()
        seams.fault = None
        seams.release.set()
        seams.calls.clear()
        after = await plan.run_attempt(2, TICK_BUDGET_MS)

    assert hung_calls == [(CLAIM_SWEEP, True)]
    assert len(timed_out) == 1
    assert timed_out[0]["timed_out"] is True
    assert timed_out[0]["ok"] is False
    assert timed_out[0]["skip_rest"] is True
    assert lock_held_after_timeout is False
    assert status_after_timeout["tick_count"] == 1
    assert status_after_timeout["last_error"] == TIMEOUT_ERROR
    assert [reply["ok"] for reply in after] == [True]
    assert seams.calls[0] == (CLAIM_SWEEP, True)
    assert row(db, "tasks", STALE_TASK)["claimed_by_session_id"] is None
    assert row(db, "pipeline_executions", STALLED_EXECUTION)["status"] == "failed"
    assert group["iteration_timeout_ms"] == system_automation.AUTOMATION_TICK_TIMEOUT_SECONDS * 1000


async def test_a_worker_stop_records_no_tick_and_logs_no_timeout(
    fresh_hub: Callable[[], Hub], caplog: pytest.LogCaptureFixture
) -> None:
    _, db = fresh_hub()
    seams = Seams(fault="claim_sweep_hangs")
    loop = build_loop(db, seams)

    with caplog.at_level(logging.ERROR, logger=automation.__name__):
        async with scheduled(loop) as plan:
            started = await runtime.periodic_start(
                group=GROUP,
                attempt=f"{GENERATION}:{GROUP}:1",
                segment=plan.segments[0],
                deadline_ms=TICK_BUDGET_MS,
            )
            hung_calls = list(seams.calls)
            async with asyncio.timeout(FINISH_BOUND_SECONDS):
                await runtime.close_current()

    status = loop.status_snapshot()
    assert started["status"] == "started"
    assert hung_calls == [(CLAIM_SWEEP, True)]
    assert status["tick_count"] == 0
    assert status["last_error"] is None
    assert [r.getMessage() for r in caplog.records if r.name == automation.__name__] == []
    assert not seams.tick_lock_held()
    assert row(db, "tasks", STALE_TASK)["claimed_by_session_id"] is not None
