"""The cron startup reconcile op and the cron tick and cleanup groups.

The startup reconcile op runs on this machine's active cron rows in one admission-locked
transaction: a spawn-identity pre-pass links an unlinked agent spawn row to the one verified
agent run launched under its cron session, holds the row as failed when the candidates
cannot be verified, and leaves every other row to Python's unchanged reconcile, which
interrupts and requeues it. The op's cases run the real op on the isolated test hub; the
startup reconcile corpus cases compare its outcome per seeded row with Python's startup
reconcile on the same rows, which differs only in the named known difference.

The tick and cleanup cases in ``periodic/cases/cron.json`` record the original scheduler loop on
one retained scheduler and replay the group through the worker facade on a fresh schema, with
the worker owner holding a long-lived scheduler and executor.
"""

from __future__ import annotations

import asyncio
import contextlib
import json
import uuid
from collections.abc import Callable, Iterator, Mapping
from dataclasses import dataclass
from datetime import UTC, datetime, timedelta
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from unittest import mock

import pytest

from gobby.config.cron import CronConfig
from gobby.scheduler import scheduler as scheduler_module
from gobby.scheduler.executor import CronExecutor
from gobby.scheduler.scheduler import CronScheduler
from gobby.storage.cron import CronJobStorage
from gobby.storage.cron_children import (
    INTERRUPTED_RUN_ERROR,
    INTERRUPTED_RUN_RETRY_DELAY_SECONDS,
)
from gobby.storage.cron_models import CronJob, CronRun
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.schema_contract import apply_schema
from gobby.worker.encode import encode_value
from gobby.worker.gate import owner_scope
from gobby.worker.periodic import cron, runtime, steps
from gobby.worker.periodic.cron import CronReconcileOutput, HeldRun
from tests.config_runtime_helpers import static_cron_capture
from tests.contracts import periodic_corpus
from tests.contracts.periodic_corpus import IsShutdownRequested, LoopRun, Sleep
from tests.contracts.recorder_v3 import RunDatabase
from tests.fixtures.postgres import isolated_test_schema

PERIODIC = Path(__file__).parent / "periodic"
CASES: dict[str, Any] = json.loads((PERIODIC / "cases" / "cron.json").read_text())
SEED: dict[str, str] = CASES["seed"]
TICK: dict[str, Any] = CASES["tick"]
CLEANUP: dict[str, Any] = CASES["cleanup"]
RECONCILE: dict[str, Any] = CASES["startup_reconcile"]
MACHINE = SEED["machine"]
FOREIGN_MACHINE = SEED["foreign_machine"]
PROJECT = SEED["project"]
OTHER_PROJECT = SEED["other_project"]
HELD_PREFIX = "cron_spawn_identity_held:"
REQUEUE_BOUND = timedelta(seconds=INTERRUPTED_RUN_RETRY_DELAY_SECONDS + 5)
NEXT_RUN_AHEAD = timedelta(days=1)
STARTED_BEFORE_RESTART = timedelta(minutes=5)
GENERATION = 1

Hub = tuple[RunDatabase, PostgresHubDatabase]


@pytest.fixture(autouse=True)
def _seed_machine_identity() -> Iterator[None]:
    with mock.patch("gobby.utils.machine_id._cached_machine_id", MACHINE):
        yield


@pytest.fixture(autouse=True)
def _gate_closed(monkeypatch: pytest.MonkeyPatch) -> None:
    """Each test starts as a new worker process does: the manual-run gate is closed."""
    monkeypatch.setattr(cron, "_RECONCILED", False)


def seed_base(db: HubDatabase) -> None:
    """The case seed's user, this machine and another, and two projects."""
    db.execute(
        "INSERT INTO users (id, email, name, password_hash) VALUES (%s, %s, %s, %s)",
        (SEED["user"], "cron-corpus@example.invalid", "cron corpus", "unused"),
    )
    for machine in (MACHINE, FOREIGN_MACHINE):
        db.execute(
            "INSERT INTO machines (id, owner_user_id) VALUES (%s, %s)", (machine, SEED["user"])
        )
    for project, name in ((PROJECT, "synthetic-home"), (OTHER_PROJECT, "synthetic-other")):
        db.execute("INSERT INTO projects (id, name) VALUES (%s, %s)", (project, name))
        # A run resolves its job's project context through this machine's checkout.
        db.execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path) VALUES (%s, %s, %s)",
            (MACHINE, project, f"/nonexistent/{name}"),
        )


class CompletingExecutor(CronExecutor):
    """The executor a worker retains, standing in for each action: it completes every run it is
    given and counts each dispatch."""

    def __init__(self, storage: CronJobStorage) -> None:
        super().__init__(storage=storage)
        self.executed: list[str] = []

    async def execute(self, job: CronJob, run: CronRun) -> CronRun:
        self.executed.append(job.id)
        updated = await asyncio.to_thread(
            self.storage.update_run, run.id, status="completed", completed_at=datetime.now(UTC)
        )
        return updated or run


def fail_first_call(storage: CronJobStorage, method: str) -> None:
    """``storage``'s ``method`` raises on its first call and runs normally after it."""
    original = getattr(storage, method)
    calls = 0

    def failing_once(*args: Any, **kwargs: Any) -> Any:
        nonlocal calls
        calls += 1
        if calls == 1:
            raise RuntimeError(f"synthetic {method} failure")
        return original(*args, **kwargs)

    setattr(storage, method, failing_once)


def build_scheduler(
    db: HubDatabase, *, enabled: bool = True, fault: str | None = None
) -> CronScheduler:
    """A scheduler wired as the runner wires it, with a completing executor. With ``fault``,
    that storage method fails on its first call."""
    storage = CronJobStorage(db)
    if fault is not None:
        fail_first_call(storage, fault)
    return CronScheduler(
        storage=storage,
        executor=CompletingExecutor(storage),
        capture_bundle=static_cron_capture(CronConfig(enabled=enabled)),
    )


def build_spawning_scheduler(db: HubDatabase) -> CronScheduler:
    """A scheduler whose executor runs each action as the runner's does, with no agent runner
    behind it: an agent spawn that passes the overlap skip fails, and one that the skip covers
    ends skipped."""
    storage = CronJobStorage(db)
    return CronScheduler(
        storage=storage,
        executor=CronExecutor(storage=storage),
        capture_bundle=static_cron_capture(CronConfig(enabled=True)),
    )


def owner_of(scheduler: CronScheduler) -> SimpleNamespace:
    """The worker owner, holding the scheduler where the runner holds it."""
    return SimpleNamespace(cron_scheduler=scheduler)


async def settle(scheduler: CronScheduler) -> None:
    """Await every run task the scheduler started."""
    if scheduler._active_tasks:
        await asyncio.gather(*list(scheduler._active_tasks), return_exceptions=True)


async def reconcile(scheduler: CronScheduler) -> CronReconcileOutput:
    """The real cron startup reconcile op, run for ``scheduler``'s worker owner."""
    with owner_scope(owner_of(scheduler)):
        return await cron.startup_reconcile()


class World:
    """Rows for one startup reconcile case on the test hub."""

    def __init__(self, db: HubDatabase) -> None:
        self.db = db
        seed_base(db)

    def job(self, *, project: str = PROJECT, action_type: str = "agent_spawn") -> str:
        job_id = str(uuid.uuid4())
        self.db.execute(
            "INSERT INTO cron_jobs (id, project_id, name, schedule_type, interval_seconds, "
            "action_type, action_config, enabled, next_run_at) "
            "VALUES (%s, %s, %s, 'interval', 3600, %s, %s, TRUE, %s)",
            (
                job_id,
                project,
                f"synthetic-{job_id}",
                action_type,
                json.dumps({"synthetic": True}),
                datetime.now(UTC) + NEXT_RUN_AHEAD,
            ),
        )
        return job_id

    def run(self, job: str, *, machine: str = MACHINE, status: str = "running") -> str:
        run_id = str(uuid.uuid4())
        started = datetime.now(UTC) - STARTED_BEFORE_RESTART
        self.db.execute(
            "INSERT INTO cron_runs (id, cron_job_id, machine_id, triggered_at, started_at, "
            "status) VALUES (%s, %s, %s, %s, %s, %s)",
            (run_id, job, machine, started, started if status == "running" else None, status),
        )
        return run_id

    def session(
        self,
        external_id: str,
        *,
        source: str = "cron",
        project: str = PROJECT,
        machine: str = MACHINE,
    ) -> str:
        session_id = str(uuid.uuid4())
        self.db.execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status) "
            "VALUES (%s, %s, %s, %s, %s, 'active')",
            (session_id, external_id, machine, source, project),
        )
        return session_id

    def cron_session(
        self, job: str, run: str, *, project: str = PROJECT, machine: str = MACHINE
    ) -> str:
        """The cron session the executor writes before it spawns the run's agent."""
        return self.session(f"cron-{job}-{run}-agent-spawn", project=project, machine=machine)

    def terminal(
        self,
        *,
        state: str = "live",
        machine: str = MACHINE,
        project: str = PROJECT,
        agent_run: str | None = None,
    ) -> str:
        terminal_id = str(uuid.uuid4())
        attachable = state in ("live", "orphaned")
        self.db.execute(
            "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, "
            "locator, locator_key, host_epoch, project_id, agent_run_id) "
            "VALUES (%s, 'native', 'gobby', %s, %s, %s, %s, %s, %s, %s, %s)",
            (
                terminal_id,
                state,
                f"spawn-{terminal_id}",
                machine,
                json.dumps({"session": f"synthetic-{terminal_id}"}) if attachable else None,
                f"native:synthetic-{terminal_id}" if attachable else None,
                "synthetic-epoch" if attachable else None,
                project,
                agent_run,
            ),
        )
        return terminal_id

    def agent_run(
        self,
        parent_session: str,
        *,
        status: str = "running",
        terminal: str | None = None,
        machine: str = MACHINE,
        fenced: bool = False,
    ) -> str:
        run_id = str(uuid.uuid4())
        self.db.execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt, "
            "status, terminal_id, resume_metadata_json) "
            "VALUES (%s, %s, %s, 'claude', 'synthetic prompt', %s, %s, %s)",
            (
                run_id,
                machine,
                parent_session,
                status,
                terminal,
                json.dumps({"reconciliation_pending": True}) if fenced else None,
            ),
        )
        return run_id

    def live_agent_run(
        self, parent_session: str, *, machine: str = MACHINE, project: str = PROJECT
    ) -> str:
        """An active agent run whose terminal is live on ``machine``: a verified candidate."""
        terminal = self.terminal(machine=machine, project=project)
        return self.agent_run(parent_session, terminal=terminal, machine=machine)

    def row(self, table: str, key: str) -> dict[str, Any]:
        found = self.db.fetchone(f"SELECT * FROM {table} WHERE id = %s", (key,))  # nosec B608
        assert found is not None
        return dict(found)


@dataclass(frozen=True)
class Seeded:
    """The unlinked cron rows a case seeded, each with its job, and the verified candidate."""

    pairs: tuple[tuple[str, str], ...]
    candidate: str | None = None


def seed_verified(world: World, terminal_state: str = "live") -> Seeded:
    job = world.job()
    run = world.run(job)
    terminal = world.terminal(state=terminal_state)
    candidate = world.agent_run(world.cron_session(job, run), terminal=terminal)
    return Seeded(pairs=((job, run),), candidate=candidate)


def seed_no_candidate(world: World) -> Seeded:
    job = world.job()
    run = world.run(job)
    world.cron_session(job, run)
    return Seeded(pairs=((job, run),))


def seed_ended_candidate(world: World) -> Seeded:
    job = world.job()
    run = world.run(job)
    terminal = world.terminal()
    world.agent_run(world.cron_session(job, run), status="completed", terminal=terminal)
    return Seeded(pairs=((job, run),))


def seed_foreign_machine(world: World) -> Seeded:
    foreign_job = world.job()
    foreign_run = world.run(foreign_job, machine=FOREIGN_MACHINE)
    world.live_agent_run(
        world.cron_session(foreign_job, foreign_run, machine=FOREIGN_MACHINE),
        machine=FOREIGN_MACHINE,
    )
    local = seed_no_candidate(world)
    return Seeded(pairs=((foreign_job, foreign_run), *local.pairs))


SEEDS: dict[str, Callable[[World], Seeded]] = {
    "verified": seed_verified,
    "no_candidate": seed_no_candidate,
    "ended_candidate": seed_ended_candidate,
    "foreign_machine": seed_foreign_machine,
}


def outcome(world: World, job: str, run: str, next_run_before: datetime) -> dict[str, Any]:
    """A seeded row's outcome: its status, whether it is linked, and whether its job moved
    forward to a near-term retry."""
    run_row = world.row("cron_runs", run)
    job_row = world.row("cron_jobs", job)
    return {
        "status": run_row["status"],
        "linked": run_row["agent_run_id"] is not None,
        "requeued": job_row["next_run_at"] < next_run_before,
    }


class _RolledBack(Exception):
    """Ends the transaction Python's reference reconcile ran in."""


def python_outcomes(world: World, seeded: Seeded) -> list[dict[str, Any]]:
    """Python's startup reconcile on the seeded rows, read inside its own transaction, which is
    then rolled back so the worker op meets the same rows."""
    scheduler = build_scheduler(world.db)
    before = {job: world.row("cron_jobs", job)["next_run_at"] for job, _ in seeded.pairs}
    outcomes: list[dict[str, Any]] = []
    with contextlib.suppress(_RolledBack), world.db.transaction():
        scheduler._reconcile_interrupted_runs_on_startup()
        outcomes.extend(outcome(world, job, run, before[job]) for job, run in seeded.pairs)
        raise _RolledBack
    return outcomes


# The startup reconcile corpus: the worker op against Python's reconcile on the same rows.

RECONCILE_CASES = [pytest.param(case, id=case["name"]) for case in RECONCILE["cases"]]


@pytest.mark.parametrize("case", RECONCILE_CASES)
async def test_startup_reconcile_case_matches_python_but_for_its_named_difference(
    case: dict[str, Any], temp_db: HubDatabase
) -> None:
    world = World(temp_db)
    seeded = SEEDS[case["seed"]](world)
    before = {job: world.row("cron_jobs", job)["next_run_at"] for job, _ in seeded.pairs}
    python = python_outcomes(world, seeded)

    await reconcile(build_scheduler(temp_db))
    worker = [outcome(world, job, run, before[job]) for job, run in seeded.pairs]

    difference = case["difference"]
    if difference is None:
        assert worker == python
    else:
        assert difference["label"] == "known-difference: cron-spawn-identity-link"
        assert python == [difference["python"]]
        assert worker == [difference["worker"]]


# The spawn-identity pre-pass, through the real op.


@pytest.mark.parametrize("terminal_state", ["live", "pending"])
async def test_one_verified_candidate_is_linked_dispatched_and_not_requeued(
    terminal_state: str, temp_db: HubDatabase
) -> None:
    world = World(temp_db)
    seeded = seed_verified(world, terminal_state)
    ((job, run),) = seeded.pairs
    next_run_at = world.row("cron_jobs", job)["next_run_at"]
    candidate_before = world.row("agent_runs", str(seeded.candidate))
    scheduler = build_spawning_scheduler(temp_db)

    output = await reconcile(scheduler)

    assert output == CronReconcileOutput(linked=1, held=(), interrupted=0, requeued=0)
    run_row = world.row("cron_runs", run)
    assert run_row["agent_run_id"] == seeded.candidate
    assert run_row["status"] == "dispatched"
    assert world.row("cron_jobs", job)["next_run_at"] == next_run_at
    assert world.row("agent_runs", str(seeded.candidate)) == candidate_before
    children = scheduler.storage.active_children_for_job(job, "agent_spawn")
    assert [child["id"] for child in children] == [seeded.candidate]
    assert cron.manual_admission_open() is True

    # The next tick spawns nothing: the job comes due, and the scheduler's own due-jobs check
    # dispatches the occurrence to an executor whose overlap skip sees the linked live run.
    world.db.execute(
        "UPDATE cron_jobs SET next_run_at = %s WHERE id = %s",
        (datetime.now(UTC) - STARTED_BEFORE_RESTART, job),
    )
    agent_runs_before = world.db.fetchall("SELECT id FROM agent_runs ORDER BY id")
    await scheduler._check_due_jobs(scheduler._capture_config())
    await settle(scheduler)
    next_runs = world.db.fetchall(
        "SELECT status, output FROM cron_runs WHERE cron_job_id = %s AND id <> %s", (job, run)
    )
    assert [row["status"] for row in next_runs] == ["skipped"]
    assert str(seeded.candidate) in str(next_runs[0]["output"])
    assert world.db.fetchall("SELECT id FROM agent_runs ORDER BY id") == agent_runs_before


@dataclass(frozen=True)
class HeldCase:
    """One unverifiable shape: its seed builds the candidates under the cron session."""

    name: str
    build: Callable[[World, str], tuple[str, ...]]


def _no_terminal(world: World, session: str) -> tuple[str, ...]:
    return (world.agent_run(session),)


def _terminal_in(state: str) -> Callable[[World, str], tuple[str, ...]]:
    def build(world: World, session: str) -> tuple[str, ...]:
        return (world.agent_run(session, terminal=world.terminal(state=state)),)

    return build


def _terminal_bound_elsewhere(world: World, session: str) -> tuple[str, ...]:
    other = world.agent_run(world.session(f"synthetic-{uuid.uuid4()}", source="claude"))
    return (world.agent_run(session, terminal=world.terminal(agent_run=other)),)


def _fenced(world: World, session: str) -> tuple[str, ...]:
    return (world.agent_run(session, terminal=world.terminal(), fenced=True),)


def _foreign_machine_terminal(world: World, session: str) -> tuple[str, ...]:
    return (world.agent_run(session, terminal=world.terminal(machine=FOREIGN_MACHINE)),)


def _two_candidates(world: World, session: str) -> tuple[str, ...]:
    return (world.live_agent_run(session), world.live_agent_run(session))


# A candidate whose terminal_id names no terminal row is not seeded: the foreign key from
# agent_runs.terminal_id to terminals, with no ON DELETE action, rejects that row and any delete
# of a terminal an agent run still names, so the state cannot exist on a migrated schema.
HELD_CASES = [
    pytest.param(HeldCase(name, build), id=name)
    for name, build in (
        ("no-terminal", _no_terminal),
        ("exited-terminal", _terminal_in("exited")),
        ("orphaned-terminal", _terminal_in("orphaned")),
        ("terminal-bound-to-another-run", _terminal_bound_elsewhere),
        ("fenced-run", _fenced),
        ("terminal-on-another-machine", _foreign_machine_terminal),
        ("two-candidates", _two_candidates),
    )
]


@pytest.mark.parametrize("case", HELD_CASES)
async def test_an_unverifiable_candidate_set_is_held_failed_with_its_reason(
    case: HeldCase, temp_db: HubDatabase
) -> None:
    world = World(temp_db)
    job = world.job()
    run = world.run(job)
    candidates = case.build(world, world.cron_session(job, run))
    next_run_at = world.row("cron_jobs", job)["next_run_at"]

    output = await reconcile(build_scheduler(temp_db))

    assert (output.linked, output.interrupted, output.requeued) == (0, 0, 0)
    assert len(output.held) == 1
    held = output.held[0]
    assert isinstance(held, HeldRun)
    assert held.cron_run_id == run
    assert held.reason
    assert sorted(held.candidates) == sorted(candidates)
    run_row = world.row("cron_runs", run)
    assert run_row["status"] == "failed"
    assert run_row["agent_run_id"] is None
    error = run_row["error"]
    assert error.startswith(f"{HELD_PREFIX}{held.reason}:")
    assert all(candidate in error for candidate in candidates)
    assert world.row("cron_jobs", job)["next_run_at"] == next_run_at
    encoded = encode_value(output)
    assert isinstance(encoded, dict)
    assert set(encoded) == {"_type", "linked", "held", "interrupted", "requeued"}


async def test_a_row_with_nothing_active_is_interrupted_and_requeued_as_python_does(
    temp_db: HubDatabase,
) -> None:
    world = World(temp_db)
    seeded = seed_no_candidate(world)
    ((job, run),) = seeded.pairs
    before = datetime.now(UTC)

    output = await reconcile(build_scheduler(temp_db))

    assert output == CronReconcileOutput(linked=0, held=(), interrupted=1, requeued=1)
    run_row = world.row("cron_runs", run)
    assert (run_row["status"], run_row["error"]) == ("interrupted", INTERRUPTED_RUN_ERROR)
    assert run_row["agent_run_id"] is None
    next_run_at = world.row("cron_jobs", job)["next_run_at"]
    assert before <= next_run_at <= before + REQUEUE_BOUND


async def test_a_candidate_from_another_project_is_never_linked(temp_db: HubDatabase) -> None:
    """The match takes the row's own project: a session or terminal of another project is not
    a candidate, so the row takes Python's path and the candidate's rows are untouched."""
    world = World(temp_db)
    job = world.job()
    run = world.run(job)
    session = world.cron_session(job, run, project=OTHER_PROJECT)
    candidate = world.live_agent_run(session, project=OTHER_PROJECT)
    terminal = str(world.row("agent_runs", candidate)["terminal_id"])
    candidate_before = world.row("agent_runs", candidate)
    terminal_before = world.row("terminals", terminal)

    output = await reconcile(build_scheduler(temp_db))

    assert output.linked == 0
    assert output.held == ()
    run_row = world.row("cron_runs", run)
    assert run_row["agent_run_id"] is None
    assert (run_row["status"], run_row["error"]) == ("interrupted", INTERRUPTED_RUN_ERROR)
    assert world.row("agent_runs", candidate) == candidate_before
    assert world.row("terminals", terminal) == terminal_before


async def test_a_same_machine_row_of_another_projects_job_is_still_interrupted(
    temp_db: HubDatabase,
) -> None:
    """Python's interrupt pass is machine-wide, so it still closes a pending row whose job
    belongs to another project."""
    world = World(temp_db)
    job = world.job(project=OTHER_PROJECT)
    run = world.run(job, status="pending")
    before = datetime.now(UTC)

    output = await reconcile(build_scheduler(temp_db))

    assert (output.interrupted, output.requeued) == (1, 1)
    run_row = world.row("cron_runs", run)
    assert (run_row["status"], run_row["error"]) == ("interrupted", INTERRUPTED_RUN_ERROR)
    assert before <= world.row("cron_jobs", job)["next_run_at"] <= before + REQUEUE_BOUND


async def test_another_machines_rows_are_untouched(temp_db: HubDatabase) -> None:
    world = World(temp_db)
    seeded = seed_foreign_machine(world)
    (foreign_job, foreign_run), (_, local_run) = seeded.pairs
    foreign_before = world.row("cron_runs", foreign_run)
    foreign_next = world.row("cron_jobs", foreign_job)["next_run_at"]

    output = await reconcile(build_scheduler(temp_db))

    assert world.row("cron_runs", foreign_run) == foreign_before
    assert world.row("cron_jobs", foreign_job)["next_run_at"] == foreign_next
    assert world.row("cron_runs", local_run)["status"] == "interrupted"
    assert (output.linked, output.held, output.interrupted) == (0, (), 1)


async def test_a_pipeline_row_is_never_linked_by_the_pre_pass(temp_db: HubDatabase) -> None:
    """Only agent spawn jobs are matched, even when a pipeline row's cron session carries a
    live agent run; the row takes Python's path."""
    world = World(temp_db)
    job = world.job(action_type="pipeline")
    run = world.run(job)
    world.live_agent_run(world.cron_session(job, run))

    output = await reconcile(build_scheduler(temp_db))

    run_row = world.row("cron_runs", run)
    assert run_row["agent_run_id"] is None
    assert run_row["status"] == "interrupted"
    assert (output.linked, output.held, output.interrupted) == (0, (), 1)


# The tick and cleanup groups.


def test_the_cron_groups_are_built_only_on_a_retained_scheduler(temp_db: HubDatabase) -> None:
    """With no retained scheduler, as when its construction failed, the runner starts no cron
    loop, so neither group is built; a retained scheduler builds both."""
    built = cron.groups(owner_of(build_scheduler(temp_db)))
    missing = cron.groups(SimpleNamespace(cron_scheduler=None))

    assert [group.name for group in built] == [TICK["group"], CLEANUP["group"]]
    assert missing == ()


def assert_built(group: str, owner: object) -> None:
    """The case's group is built for ``owner``, so a replay reaches the facade."""
    built = [built_group.name for built_group in cron.groups(owner)]
    assert group in built, f"{group} is not built for this owner: {built}"


def seed_tick(db: HubDatabase) -> None:
    """A one-shot job that came due before the run."""
    job = TICK["job"]
    db.execute(
        "INSERT INTO cron_jobs (id, project_id, name, schedule_type, run_at, action_type, "
        "action_config, enabled, next_run_at) "
        "VALUES (%s, %s, 'synthetic-tick', 'once', %s, 'handler', %s, TRUE, %s)",
        (
            job["id"],
            PROJECT,
            job["run_at"],
            json.dumps({"handler": "synthetic.tick"}),
            job["run_at"],
        ),
    )


def seed_cleanup(db: HubDatabase) -> None:
    """A job with one run past the retention and one fresh run, both finished."""
    db.execute(
        "INSERT INTO cron_jobs (id, project_id, name, schedule_type, interval_seconds, "
        "action_type, action_config, enabled, next_run_at) "
        "VALUES (%s, %s, 'synthetic-cleanup', 'interval', 3600, 'handler', %s, TRUE, %s)",
        (
            CLEANUP["job"]["id"],
            PROJECT,
            json.dumps({"handler": "synthetic.cleanup"}),
            datetime.now(UTC) + NEXT_RUN_AHEAD,
        ),
    )
    for run in CLEANUP["runs"]:
        created = run["created_at"] or datetime.now(UTC)
        db.execute(
            "INSERT INTO cron_runs (id, cron_job_id, machine_id, triggered_at, completed_at, "
            "status, created_at) VALUES (%s, %s, %s, %s, %s, %s, %s)",
            (run["id"], CLEANUP["job"]["id"], MACHINE, created, created, run["status"], created),
        )


@pytest.fixture
def fresh_hub(
    postgres_database_url: str,
) -> Iterator[Callable[[Callable[[HubDatabase], None]], Hub]]:
    """Open fresh migrated schemas seeded by the given seed; each is dropped at teardown."""
    with contextlib.ExitStack() as stack:

        def open_one(seed: Callable[[HubDatabase], None]) -> Hub:
            schema = stack.enter_context(isolated_test_schema(postgres_database_url, "cron"))
            apply_schema(postgres_database_url, schema=schema)
            url = postgres_database_url + f"?options=-csearch_path%3D{schema}"
            db = PostgresHubDatabase(url)
            stack.callback(db.close)
            seed_base(db)
            seed(db)
            return RunDatabase(name=schema, url=url, base_url=postgres_database_url), db

        yield open_one


def recorded_loop(scheduler: CronScheduler, loop: str) -> LoopRun:
    """One of the scheduler's original loops, its sleep given to the harness.

    The module's ``asyncio`` name is replaced by a copy whose ``sleep`` is the harness's, so the
    harness's own sleeps are untouched. The last sleep raises the cancellation the loop breaks
    on, and every run task the loop started is awaited.
    """

    async def run(is_shutdown_requested: IsShutdownRequested, sleep: Sleep) -> None:
        async def loop_sleep(seconds: float) -> None:
            await sleep(seconds)
            if is_shutdown_requested():
                raise asyncio.CancelledError

        shim = SimpleNamespace(
            **{name: getattr(asyncio, name) for name in dir(asyncio) if not name.startswith("_")}
        )
        shim.sleep = loop_sleep
        body = scheduler._check_loop if loop == "check" else scheduler._cleanup_loop
        with mock.patch.object(scheduler_module, "asyncio", shim):
            scheduler._running = True
            try:
                await body()
            finally:
                scheduler._running = False
        await settle(scheduler)

    return run


def effect_counts(iteration: Mapping[str, Mapping[str, list[Any]]]) -> dict[str, int]:
    return {
        table: len(delta["added"]) + len(delta["removed"]) + len(delta["changed"])
        for table, delta in iteration.items()
    }


async def replay(
    run: RunDatabase, scheduler: CronScheduler, *, group: str, iterations: int, watches: Any
) -> list[dict[str, dict[str, Any]]]:
    observed = await periodic_corpus.replay_group(
        run,
        cron.groups,
        group=group,
        iterations=iterations,
        watches=watches,
        owner=owner_of(scheduler),
    )
    await settle(scheduler)
    return observed


TICK_CASES = [pytest.param(case, id=case["name"]) for case in TICK["cases"]]
CLEANUP_CASES = [pytest.param(case, id=case["name"]) for case in CLEANUP["cases"]]


@pytest.mark.parametrize("case", TICK_CASES)
async def test_tick_case_replays_equal_on_the_long_lived_scheduler(
    case: dict[str, Any], fresh_hub: Callable[[Callable[[HubDatabase], None]], Hub]
) -> None:
    recording_run, recording_db = fresh_hub(seed_tick)
    assert_built(TICK["group"], owner_of(build_scheduler(recording_db)))
    recorded = await periodic_corpus.record_loop(
        recording_run,
        recorded_loop(
            build_scheduler(recording_db, enabled=case["enabled"], fault=case["fault"]), "check"
        ),
        iterations=case["iterations"],
        watches=TICK["watches"],
    )
    replay_run, replay_db = fresh_hub(seed_tick)
    scheduler = build_scheduler(replay_db, enabled=case["enabled"], fault=case["fault"])

    observed = await replay(
        replay_run,
        scheduler,
        group=TICK["group"],
        iterations=case["iterations"],
        watches=TICK["watches"],
    )

    assert [effect_counts(iteration) for iteration in recorded] == case["effects"]
    assert periodic_corpus.diff_iterations(recorded, observed) == []
    assert observed == recorded
    executor = scheduler.executor
    assert isinstance(executor, CompletingExecutor)
    if case["control"] is None:
        # One dispatch per occurrence, through the retained executor, for the retained scheduler.
        assert executor.executed == [TICK["job"]["id"]]
        owners = replay_db.fetchall("SELECT scheduler_owner FROM cron_runs")
        assert [row["scheduler_owner"] for row in owners] == [scheduler._scheduler_owner]
    else:
        control_scheduler = build_scheduler(replay_db)
        control = await replay(
            replay_run,
            control_scheduler,
            group=TICK["group"],
            iterations=1,
            watches=TICK["watches"],
        )
        assert executor.executed == []
        assert [effect_counts(iteration) for iteration in control] == [case["control"]["effects"]]


@pytest.mark.parametrize("case", CLEANUP_CASES)
async def test_cleanup_case_replays_equal_and_first_runs_after_six_hours(
    case: dict[str, Any], fresh_hub: Callable[[Callable[[HubDatabase], None]], Hub]
) -> None:
    recording_run, recording_db = fresh_hub(seed_cleanup)
    assert_built(CLEANUP["group"], owner_of(build_scheduler(recording_db)))
    recorded = await periodic_corpus.record_loop(
        recording_run,
        recorded_loop(
            build_scheduler(recording_db, enabled=case["enabled"], fault=case["fault"]), "cleanup"
        ),
        iterations=case["iterations"],
        watches=CLEANUP["watches"],
        leading_sleeps=1,
    )
    replay_run, replay_db = fresh_hub(seed_cleanup)
    scheduler = build_scheduler(replay_db, enabled=case["enabled"], fault=case["fault"])

    observed = await replay(
        replay_run,
        scheduler,
        group=CLEANUP["group"],
        iterations=case["iterations"],
        watches=CLEANUP["watches"],
    )
    with mock.patch.object(steps, "build_groups", cron.groups), owner_scope(owner_of(scheduler)):
        schedule = await runtime.periodic_schedule(generation=GENERATION, bound_natives=())
    await runtime.close_current()

    assert [effect_counts(iteration) for iteration in recorded] == case["effects"]
    assert periodic_corpus.diff_iterations(recorded, observed) == []
    assert observed == recorded
    scheduled = schedule["groups"]
    assert isinstance(scheduled, list)
    first_runs = {entry["group"]: entry["first_run_ms"] for entry in scheduled}
    assert first_runs[CLEANUP["group"]] == CLEANUP["first_run_ms"]
    if case["control"] is not None:
        control = await replay(
            replay_run,
            build_scheduler(replay_db),
            group=CLEANUP["group"],
            iterations=1,
            watches=CLEANUP["watches"],
        )
        assert [effect_counts(iteration) for iteration in control] == [case["control"]["effects"]]
