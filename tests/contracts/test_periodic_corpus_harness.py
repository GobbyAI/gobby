"""Self-test of the periodic corpus harness on a synthetic loop (R4-27).

The synthetic loop keeps state across iterations, as the real loops do: each iteration writes
the next tally row. The harness records two iterations of the original loop body on one
retained instance, then replays a group that calls the same callee through the real facade on
a fresh database. A replay whose step writes something else must differ, which shows the
replay observes the database live rather than reading the recording back.
"""

from __future__ import annotations

import contextlib
from collections.abc import Callable, Iterator
from urllib.parse import urlsplit

import psycopg
import pytest

from gobby.worker.periodic.runtime import GroupDef, StepContext, StepDef
from gobby.worker.periodic.schedule import Immediate
from tests.contracts import periodic_corpus
from tests.contracts.periodic_corpus import GroupBuilder, IsShutdownRequested, Sleep
from tests.contracts.recorder_v3 import RunDatabase, snapshot_table
from tests.fixtures.postgres import isolated_test_database

TABLE = "periodic_harness_tally"
GROUP = "synthetic-tally"
WATCH = {"table": TABLE, "key": ["id"], "columns": "all", "order": "set"}
NEXT_DELAY_MS = 60_000


class TallyLoop:
    """A synthetic loop: iteration ``n`` inserts row ``n`` with total ``n * per_row``."""

    def __init__(self, url: str, *, per_row: int = 10) -> None:
        self.url = url
        self.per_row = per_row
        self.count = 0

    async def iteration(self) -> None:
        self.count += 1
        with psycopg.connect(self.url, autocommit=True) as connection:
            connection.execute(
                "INSERT INTO periodic_harness_tally (id, total) VALUES (%s, %s)",
                (self.count, self.count * self.per_row),
            )

    async def run(self, is_shutdown_requested: IsShutdownRequested, sleep: Sleep) -> None:
        while not is_shutdown_requested():
            await self.iteration()
            await sleep(NEXT_DELAY_MS / 1000)


def tally_groups(loop: TallyLoop) -> GroupBuilder:
    """A one-step group that calls the loop's callee on the retained instance."""

    async def tally(context: StepContext) -> None:
        await loop.iteration()

    async def capture() -> object:
        return {"delay_ms": NEXT_DELAY_MS}

    def build(owner: object) -> tuple[GroupDef, ...]:
        return (
            GroupDef(
                name=GROUP,
                steps=(StepDef(name="tally", body=tally),),
                first_run=Immediate(),
                capture=capture,
                next_delay_ms=lambda captured: NEXT_DELAY_MS,
            ),
        )

    return build


@pytest.fixture
def fresh_database(postgres_database_url: str) -> Iterator[Callable[[], RunDatabase]]:
    """Open fresh databases, each with the tally table; all are dropped at teardown."""
    with contextlib.ExitStack() as stack:

        def open_one() -> RunDatabase:
            url = stack.enter_context(isolated_test_database(postgres_database_url))
            with psycopg.connect(url, autocommit=True) as connection:
                connection.execute(
                    "CREATE TABLE periodic_harness_tally "
                    "(id integer PRIMARY KEY, total integer NOT NULL)"
                )
            name = urlsplit(url).path.lstrip("/")
            return RunDatabase(name=name, url=url, base_url=postgres_database_url)

        yield open_one


async def test_recording_takes_two_iterations_of_one_retained_loop(
    fresh_database: Callable[[], RunDatabase],
) -> None:
    run = fresh_database()
    loop = TallyLoop(run.url)

    recorded = await periodic_corpus.record_loop(run, loop.run, iterations=2, watches=[WATCH])

    assert len(recorded) == 2
    assert recorded == [
        {TABLE: {"added": [{"id": 1, "total": 10}], "removed": [], "changed": []}},
        {TABLE: {"added": [{"id": 2, "total": 20}], "removed": [], "changed": []}},
    ]
    assert loop.count == 2


async def test_replay_through_the_facade_matches_the_recording(
    fresh_database: Callable[[], RunDatabase],
) -> None:
    recording_run, replay_run = fresh_database(), fresh_database()
    recorded = await periodic_corpus.record_loop(
        recording_run, TallyLoop(recording_run.url).run, iterations=2, watches=[WATCH]
    )
    replayed_loop = TallyLoop(replay_run.url)

    observed = await periodic_corpus.replay_group(
        replay_run, tally_groups(replayed_loop), group=GROUP, iterations=2, watches=[WATCH]
    )

    assert len(observed) == 2
    assert observed == recorded
    assert periodic_corpus.diff_iterations(recorded, observed) == []
    assert replayed_loop.count == 2
    assert snapshot_table(replay_run, WATCH) == [
        {"id": 1, "total": 10},
        {"id": 2, "total": 20},
    ]


async def test_replay_observes_the_database_live(
    fresh_database: Callable[[], RunDatabase],
) -> None:
    recording_run, replay_run = fresh_database(), fresh_database()
    recorded = await periodic_corpus.record_loop(
        recording_run, TallyLoop(recording_run.url).run, iterations=2, watches=[WATCH]
    )
    drifted = TallyLoop(replay_run.url, per_row=11)

    observed = await periodic_corpus.replay_group(
        replay_run, tally_groups(drifted), group=GROUP, iterations=2, watches=[WATCH]
    )

    assert len(observed) == 2
    assert observed == [
        {TABLE: {"added": [{"id": 1, "total": 11}], "removed": [], "changed": []}},
        {TABLE: {"added": [{"id": 2, "total": 22}], "removed": [], "changed": []}},
    ]
    differences = periodic_corpus.diff_iterations(recorded, observed)
    assert len(differences) == 2
    assert all(TABLE in line for line in differences)
