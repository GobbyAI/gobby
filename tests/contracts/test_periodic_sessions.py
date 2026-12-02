"""Corpus cases for the session lifecycle groups: the expiry pass, transcript processing and
the knowledge graph queue.

Each case is recorded by running the original loop body of ``SessionLifecycleManager`` for
successive iterations on one retained manager, then replayed through the worker's periodic
ops on a fresh database with a fresh retained manager, observed live. The case file
``periodic/cases/sessions.json`` holds the seeds and each iteration's expected deltas, so a
recording that stops showing the behavior a case names fails before the replay is compared.

The loop's ``asyncio`` module attribute is swapped for one whose sleep ends an iteration, so
the loop runs unedited. The prompt-file clock is data: the k-th read of the loop module's
``time.time()`` returns the case's k-th offset from the seeding time, in both runs.
"""

from __future__ import annotations

import asyncio
import contextlib
import json
import os
import tempfile
import time
from collections.abc import Awaitable, Callable, Iterator, Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any
from unittest import mock
from urllib.parse import urlsplit

import psycopg
import pytest
from psycopg import sql
from psycopg.types.json import Jsonb

from gobby.config.bootstrap import BootstrapConfig
from gobby.config.features import KnowledgeGraphQueueConfig
from gobby.config.runtime import RuntimeActiveBundle
from gobby.config.sessions import SessionLifecycleConfig
from gobby.sessions import lifecycle
from gobby.sessions.lifecycle import SessionLifecycleManager
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.memories import LocalMemoryManager
from gobby.storage.memories_models import Memory
from gobby.storage.schema_contract import apply_schema
from gobby.storage.sessions import SessionManager
from gobby.utils.machine_id import get_machine_id
from gobby.worker.periodic import sessions
from gobby.worker.periodic.runtime import AttemptRunner, Reply
from tests.config_runtime_helpers import static_session_capture
from tests.contracts import periodic_corpus
from tests.contracts.periodic_corpus import IsShutdownRequested, Iteration, LoopRun, Sleep
from tests.contracts.recorder_v3 import RunDatabase
from tests.fixtures.postgres import isolated_test_database

CASE_FILE = Path(__file__).parent / "periodic" / "cases" / "sessions.json"
CORPUS: dict[str, Any] = json.loads(CASE_FILE.read_text())
CASES: dict[str, dict[str, Any]] = {case["name"]: case for case in CORPUS["cases"]}
MACHINE = "@machine"
CORRUPT_TRANSCRIPT = "this is not a transcript record\n"
FAILURE = "periodic case failure"
GENERATION = 1
ATTEMPT_BOUND_SECONDS = 60.0
POLL_SECONDS = 0.01
SESSION_GROUPS = ("session-expire", "session-process", "session-kg")


def _value(value: Any) -> Any:
    """A case value as a query parameter: the machine placeholder resolved, objects as jsonb."""
    if value == MACHINE:
        return get_machine_id()
    if isinstance(value, dict | list):
        return Jsonb(value)
    return value


def _insert(
    connection: psycopg.Connection[Any], table: str, row: Mapping[str, Any], ages: Mapping[str, str]
) -> None:
    columns = [*row, *ages]
    values = [sql.Placeholder() for _ in row] + [
        sql.SQL("NOW() - {}::interval").format(sql.Placeholder()) for _ in ages
    ]
    query = sql.SQL("INSERT INTO {table} ({columns}) VALUES ({values})").format(
        table=sql.Identifier(table),
        columns=sql.SQL(", ").join(sql.Identifier(column) for column in columns),
        values=sql.SQL(", ").join(values),
    )
    connection.execute(query, [*(_value(value) for value in row.values()), *ages.values()])


def _seed_fixture(url: str) -> None:
    """The user, this machine and the project every seeded row belongs to."""
    fixture = CORPUS["fixture"]
    with psycopg.connect(url, autocommit=True) as connection:
        _insert(connection, "users", fixture["user"], {})
        _insert(
            connection,
            "machines",
            {"id": fixture["machine"], "owner_user_id": fixture["user"]["id"]},
            {},
        )
        _insert(connection, "projects", fixture["project"], {})


def _seed_case(run: RunDatabase, case: Mapping[str, Any], transcripts: Path) -> None:
    """Insert the case's seed rows; a ``transcript`` row gets a transcript file in ``transcripts``."""
    defaults = CORPUS["row_defaults"]
    with psycopg.connect(run.url, autocommit=True) as connection:
        for block in CORPUS["seeds"][case["seed"]]:
            table = block["table"]
            for spec in block["rows"]:
                row = {**defaults.get(table, {}), **spec}
                ages = row.pop("ages")
                transcript = row.pop("transcript", None)
                if transcript == "corrupt":
                    path = transcripts / f"{row['external_id']}.jsonl"
                    path.write_text(CORRUPT_TRANSCRIPT)
                    row["transcript_path"] = str(path)
                _insert(connection, table, row, ages)


@pytest.fixture
def fresh_database(postgres_database_url: str) -> Iterator[Callable[[], RunDatabase]]:
    """Open fresh migrated databases holding the case fixture; all are dropped at teardown."""
    with contextlib.ExitStack() as stack:

        def open_one() -> RunDatabase:
            url = stack.enter_context(isolated_test_database(postgres_database_url))
            apply_schema(url)
            _seed_fixture(url)
            name = urlsplit(url).path.lstrip("/")
            return RunDatabase(name=name, url=url, base_url=postgres_database_url)

        yield open_one


class PromptClock:
    """The loop module's ``time``: the k-th ``time()`` read is the case's k-th offset.

    Each read also records the prompt directory's listing, which is the state the previous
    iteration left, so the files are observed live in both runs.
    """

    def __init__(self, prompt_dir: Path, base: float, advances: Sequence[int]) -> None:
        self._prompt_dir = prompt_dir
        self._base = base
        self._advances = list(advances)
        self.reads = 0
        self.listings: list[list[str]] = []

    def listing(self) -> list[str]:
        return sorted(path.name for path in self._prompt_dir.iterdir())

    def time(self) -> float:
        self.listings.append(self.listing())
        advance = self._advances[min(self.reads, len(self._advances) - 1)]
        self.reads += 1
        return self._base + advance


@dataclass
class GraphResult:
    status: str


@dataclass
class GraphService:
    """A graph service for the queue.

    ``mode`` is ``open`` (accepts every memory), ``closes_after_first_call`` (accepts, then
    leaves the memory manager) or ``fails_deterministically`` (every call reports a
    deterministic failure).
    """

    holder: GraphMemoryManager
    mode: str
    calls: list[str] = field(default_factory=list)

    async def add_to_graph(
        self, content: str, *, memory_id: str, project_id: str, is_global: bool
    ) -> GraphResult:
        self.calls.append(memory_id)
        if self.mode == "fails_deterministically":
            return GraphResult(status="deterministic_failure")
        if self.mode == "closes_after_first_call":
            self.holder.kg_service = None
        return GraphResult(status="success")


class GraphMemoryManager:
    """The memory manager surface the session loops read, over the real memory storage.

    Every dream-hidden purge call is recorded as ``(action, grace_days)``.
    """

    def __init__(self, db: PostgresHubDatabase) -> None:
        self._storage = LocalMemoryManager(db)
        self.kg_service: GraphService | None = None
        self.dream_purges: list[list[object]] = []

    def get_pending_graph_memories(self, limit: int = 20) -> list[Memory]:
        return self._storage.get_pending_graph_memories(limit=limit)

    def is_graph_pending(self, memory_id: str) -> bool:
        return self._storage.is_graph_pending(memory_id)

    def mark_graph_processed(self, memory_id: str) -> None:
        self._storage.mark_graph_processed(memory_id)

    def record_graph_failure(
        self, memory_id: str, *, deterministic: bool, max_attempts: int
    ) -> str:
        return self._storage.record_graph_failure(
            memory_id, deterministic=deterministic, max_attempts=max_attempts
        )

    def purge_dream_hidden(self, action: str, grace_days: int) -> int:
        self.dream_purges.append([action, grace_days])
        return 0


@dataclass(frozen=True)
class MemoryServices:
    memory_manager: GraphMemoryManager


@dataclass(frozen=True)
class Owner:
    """The worker owner's long-lived instances the session groups bind to."""

    lifecycle_manager: SessionLifecycleManager
    bootstrap_config: BootstrapConfig


class SwitchableCapture:
    """The manager's config capture: ``select`` picks which of the case's configs it answers."""

    def __init__(self, captures: Sequence[Callable[[], RuntimeActiveBundle]]) -> None:
        self._captures = list(captures)
        self._index = 0

    @property
    def count(self) -> int:
        return len(self._captures)

    def select(self, index: int) -> None:
        self._index = index

    def __call__(self) -> RuntimeActiveBundle:
        return self._captures[self._index]()


@dataclass
class CaseRun:
    """One run of a case: its database, its retained manager and its observers."""

    run: RunDatabase
    owner: Owner
    capture: SwitchableCapture
    clock: PromptClock | None
    memory: GraphMemoryManager | None
    graph: GraphService | None

    @property
    def manager(self) -> SessionLifecycleManager:
        return self.owner.lifecycle_manager


def _bootstrap(mode: str) -> BootstrapConfig:
    if mode == "node":
        return BootstrapConfig(datastore_mode="remote")
    return BootstrapConfig(hub=True)


def _captures(
    case: Mapping[str, Any], archive: Path, services: dict[str, object]
) -> SwitchableCapture:
    """One capture per entry of the case's ``configs``, or one default capture."""
    batch_size = case.get("batch_size", 10)
    captures = []
    for intervals in case.get("configs", [{}]):
        captures.append(
            static_session_capture(
                SessionLifecycleConfig(
                    transcript_processing_batch_size=batch_size,
                    transcript_archive_dir=str(archive),
                    **{
                        key: value
                        for key, value in intervals.items()
                        if key != "kg_interval_minutes"
                    },
                ),
                kg_queue=KnowledgeGraphQueueConfig(
                    batch_size=batch_size,
                    interval_minutes=intervals.get("kg_interval_minutes", 30),
                ),
                services=services,
            )
        )
    return SwitchableCapture(captures)


@contextlib.contextmanager
def _failing(case: Mapping[str, Any]) -> Iterator[None]:
    """Make the case's ``fail_callee`` raise on its first ``fail_calls`` calls, or on every call."""
    if "fail_callee" not in case:
        yield
        return
    owner_name, method = case["fail_callee"].split(".")
    owner_class = {"SessionManager": SessionManager, "GraphMemoryManager": GraphMemoryManager}[
        owner_name
    ]
    original = getattr(owner_class, method)
    limit: int | None = case.get("fail_calls")
    calls = 0

    def failing(self: object, *args: Any, **kwargs: Any) -> Any:
        nonlocal calls
        calls += 1
        if limit is None or calls <= limit:
            raise RuntimeError(FAILURE)
        return original(self, *args, **kwargs)

    with mock.patch.object(owner_class, method, failing):
        yield


@contextlib.contextmanager
def _case_run(run: RunDatabase, case: Mapping[str, Any], workdir: Path) -> Iterator[CaseRun]:
    """Seed ``run`` for ``case`` and hold the case's seams while the run executes."""
    prompt_root, transcripts, archive = (
        workdir / "tmp",
        workdir / "transcripts",
        workdir / "archive",
    )
    for directory in (prompt_root, transcripts, archive):
        directory.mkdir(parents=True)
    _seed_case(run, case, transcripts)
    db = PostgresHubDatabase(run.url)
    services: dict[str, object] = {}
    memory: GraphMemoryManager | None = None
    graph: GraphService | None = None
    if "graph" in case or case.get("memory_manager"):
        memory = GraphMemoryManager(db)
        services["memory_services"] = MemoryServices(memory_manager=memory)
    if memory is not None and "graph" in case:
        graph = GraphService(holder=memory, mode=case["graph"])
        memory.kg_service = graph
    capture = _captures(case, archive, services)
    owner = Owner(
        lifecycle_manager=SessionLifecycleManager(db, capture),
        bootstrap_config=_bootstrap(case.get("mode", "hub")),
    )
    clock: PromptClock | None = None
    with contextlib.ExitStack() as stack:
        stack.enter_context(mock.patch.object(tempfile, "tempdir", str(prompt_root)))
        if "prompt_files" in case:
            prompt_dir = prompt_root / "gobby-prompts"
            prompt_dir.mkdir()
            base = time.time()
            for entry in case["prompt_files"]:
                path = prompt_dir / entry["name"]
                path.write_text("prompt")
                stamp = base - entry["age_seconds"]
                os.utime(path, (stamp, stamp))
            clock = PromptClock(prompt_dir, base, case["prompt_clock_advance_seconds"])
            stack.enter_context(mock.patch.object(lifecycle, "time", clock))
        stack.enter_context(_failing(case))
        try:
            yield CaseRun(
                run=run, owner=owner, capture=capture, clock=clock, memory=memory, graph=graph
            )
        finally:
            db.close()


class _LoopAsyncio:
    """The loop module's ``asyncio``: its sleep ends an iteration, the rest is asyncio's."""

    CancelledError = asyncio.CancelledError

    def __init__(self, sleep: Callable[[float], Awaitable[None]]) -> None:
        self.sleep = sleep

    @staticmethod
    async def to_thread(func: Callable[..., Any], /, *args: Any, **kwargs: Any) -> Any:
        return await asyncio.to_thread(func, *args, **kwargs)


_LOOP_BODIES: dict[str, Callable[[SessionLifecycleManager], Callable[[], Awaitable[None]]]] = {
    "session-expire": lambda manager: manager._expire_loop,
    "session-process": lambda manager: manager._process_loop,
    "session-kg": lambda manager: manager._kg_queue_loop,
}


def _original_loop(manager: SessionLifecycleManager, group: str, *, mode: str) -> LoopRun:
    """The group's unedited loop body on ``manager``, ended by the harness's shutdown flag.

    A node starts the manager machine-local only, so the loop sees that flag.
    """
    body = _LOOP_BODIES[group](manager)

    async def run(is_shutdown_requested: IsShutdownRequested, sleep: Sleep) -> None:
        async def loop_sleep(seconds: float) -> None:
            await sleep(seconds)
            if is_shutdown_requested():
                manager._running = False

        manager._running = True
        manager._machine_local_only = mode == "node"
        with mock.patch.object(lifecycle, "asyncio", _LoopAsyncio(loop_sleep)):
            await body()

    return run


def _watches(case: Mapping[str, Any]) -> list[dict[str, Any]]:
    return [CORPUS["watches"][name] for name in case["watches"]]


def _named(case: Mapping[str, Any], iterations: Sequence[Iteration]) -> list[dict[str, Any]]:
    """Each iteration keyed by the case's watch names, as the case file writes them."""
    tables = [CORPUS["watches"][name]["table"] for name in case["watches"]]
    if len(set(tables)) != len(tables):
        raise ValueError(f"case {case['name']} watches one table twice: {tables}")
    return [
        {name: iteration[table] for name, table in zip(case["watches"], tables, strict=True)}
        for iteration in iterations
    ]


@dataclass(frozen=True)
class Outcome:
    iterations: list[dict[str, Any]]
    prompt_files: list[list[str]] | None
    graph_calls: list[str] | None
    dream_purges: list[list[object]] | None


def _outcome(case: Mapping[str, Any], done: CaseRun, iterations: Sequence[Iteration]) -> Outcome:
    """The run's observations; dream purges are an expiry-pass effect, so only that group's."""
    prompt_files = None
    if done.clock is not None:
        prompt_files = [*done.clock.listings, done.clock.listing()]
    dream_purges = None
    if done.memory is not None and case["group"] == "session-expire":
        dream_purges = list(done.memory.dream_purges)
    return Outcome(
        iterations=_named(case, iterations),
        prompt_files=prompt_files,
        graph_calls=None if done.graph is None else list(done.graph.calls),
        dream_purges=dream_purges,
    )


async def _record(case: Mapping[str, Any], run: RunDatabase, workdir: Path) -> Outcome:
    with _case_run(run, case, workdir) as recording:
        iterations = await periodic_corpus.record_loop(
            run,
            _original_loop(recording.manager, case["group"], mode=case.get("mode", "hub")),
            iterations=case["iterations"],
            watches=_watches(case),
        )
        return _outcome(case, recording, iterations)


def _assert_built(group: str, owner: object) -> None:
    built = [built_group.name for built_group in sessions.groups(owner)]
    assert group in built, f"{group} is not built for this owner: {built}"


async def _replay(case: Mapping[str, Any], run: RunDatabase, workdir: Path) -> Outcome:
    with _case_run(run, case, workdir) as replay:
        _assert_built(case["group"], replay.owner)
        iterations = await periodic_corpus.replay_group(
            run,
            sessions.groups,
            group=case["group"],
            iterations=case["iterations"],
            watches=_watches(case),
            owner=replay.owner,
        )
        return _outcome(case, replay, iterations)


async def _record_and_replay(
    name: str, fresh_database: Callable[[], RunDatabase], tmp_path: Path
) -> tuple[Outcome, Outcome]:
    case = CASES[name]
    recorded = await _record(case, fresh_database(), tmp_path / "recording")
    observed = await _replay(case, fresh_database(), tmp_path / "replay")
    return recorded, observed


def _assert_case(name: str, recorded: Outcome, observed: Outcome) -> None:
    case = CASES[name]
    expected = case["expected"]
    assert recorded.iterations == expected["iterations"], f"{name}: the recording drifted"
    assert recorded.prompt_files == expected.get("prompt_files")
    assert recorded.dream_purges == expected.get("dream_purges")
    assert observed.iterations == recorded.iterations, f"{name}: the replay differs"
    assert observed.prompt_files == recorded.prompt_files, f"{name}: prompt files differ"
    assert observed.graph_calls == recorded.graph_calls, f"{name}: graph calls differ"
    assert observed.dream_purges == recorded.dream_purges, f"{name}: dream purges differ"


async def _attempts(done: CaseRun, group: str, count: int) -> list[Reply]:
    """Run ``count`` attempts of ``group`` on one attempt runner; return each finished reply.

    Before attempt k the capture answers the case's k-th config, when the case has several.
    """
    _assert_built(group, done.owner)
    runner = AttemptRunner(GENERATION, sessions.groups(done.owner))
    runner.schedule([])
    replies: list[Reply] = []
    try:
        for seq in range(1, count + 1):
            done.capture.select(min(seq - 1, done.capture.count - 1))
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


def _built(owner_case: Mapping[str, Any], run: RunDatabase, workdir: Path) -> list[str]:
    with _case_run(run, owner_case, workdir) as done:
        return [group.name for group in sessions.groups(done.owner)]


async def test_expire_pass_runs_in_loop_order_with_compact_prune_before_state_cleanup(
    fresh_database: Callable[[], RunDatabase], tmp_path: Path
) -> None:
    name = "expire-pass-in-loop-order"
    recorded, observed = await _record_and_replay(name, fresh_database, tmp_path)

    _assert_case(name, recorded, observed)


async def test_expire_pass_failure_skips_the_rest_of_the_pass_only(
    fresh_database: Callable[[], RunDatabase], tmp_path: Path
) -> None:
    name = "expire-pass-failure-skips-the-rest-of-the-pass"
    recorded, observed = await _record_and_replay(name, fresh_database, tmp_path)

    _assert_case(name, recorded, observed)


async def test_expire_pass_on_a_node_runs_only_the_prompt_file_cleanup(
    fresh_database: Callable[[], RunDatabase], tmp_path: Path
) -> None:
    name = "expire-pass-on-a-node"
    recorded, observed = await _record_and_replay(name, fresh_database, tmp_path)

    _assert_case(name, recorded, observed)


async def test_expire_pass_purges_dream_hidden_memories_when_a_memory_manager_is_present(
    fresh_database: Callable[[], RunDatabase], tmp_path: Path
) -> None:
    name = "expire-pass-with-a-memory-manager"
    recorded, observed = await _record_and_replay(name, fresh_database, tmp_path)

    _assert_case(name, recorded, observed)


async def test_process_keeps_its_cursor_across_iterations(
    fresh_database: Callable[[], RunDatabase], tmp_path: Path
) -> None:
    name = "process-keeps-its-cursor"
    recorded, observed = await _record_and_replay(name, fresh_database, tmp_path)

    _assert_case(name, recorded, observed)


async def test_process_failure_ends_its_pass_and_the_next_pass_runs(
    fresh_database: Callable[[], RunDatabase], tmp_path: Path
) -> None:
    name = "process-failure-then-next-pass"
    recorded, observed = await _record_and_replay(name, fresh_database, tmp_path)

    _assert_case(name, recorded, observed)


async def test_kg_queue_takes_one_memory_per_pass_and_checks_its_gate_each_pass(
    fresh_database: Callable[[], RunDatabase], tmp_path: Path
) -> None:
    open_recorded, open_observed = await _record_and_replay(
        "kg-queue-two-passes", fresh_database, tmp_path / "open"
    )
    gated_recorded, gated_observed = await _record_and_replay(
        "kg-queue-per-pass-gate", fresh_database, tmp_path / "gated"
    )

    _assert_case("kg-queue-two-passes", open_recorded, open_observed)
    _assert_case("kg-queue-per-pass-gate", gated_recorded, gated_observed)
    assert open_recorded.graph_calls == [
        "5e550000-0000-4000-8000-000000000101",
        "5e550000-0000-4000-8000-000000000102",
    ]
    assert gated_recorded.graph_calls == ["5e550000-0000-4000-8000-000000000101"]


async def test_kg_queue_counts_a_deterministic_graph_failure_and_retries_the_memory(
    fresh_database: Callable[[], RunDatabase], tmp_path: Path
) -> None:
    name = "kg-queue-graph-call-fails"
    recorded, observed = await _record_and_replay(name, fresh_database, tmp_path)

    _assert_case(name, recorded, observed)
    assert recorded.graph_calls == [
        "5e550000-0000-4000-8000-000000000101",
        "5e550000-0000-4000-8000-000000000101",
    ]


@pytest.mark.parametrize(
    "name",
    [
        "expire-pass-failure-skips-the-rest-of-the-pass",
        "process-failure-then-next-pass",
        "kg-queue-pass-fails",
    ],
)
async def test_a_failing_pass_finishes_not_ok_with_its_message(
    name: str, fresh_database: Callable[[], RunDatabase], tmp_path: Path
) -> None:
    case = CASES[name]
    with _case_run(fresh_database(), case, tmp_path) as done:
        replies = await _attempts(done, case["group"], case["iterations"])

    assert [reply["ok"] for reply in replies] == case["expected"]["ok"], name
    assert FAILURE in str(replies[0]["error"]), f"{name}: {replies[0]}"


async def test_each_attempt_finishes_with_the_interval_its_own_config_names(
    fresh_database: Callable[[], RunDatabase], tmp_path: Path
) -> None:
    case = CASES["intervals-follow-each-attempts-config"]
    expected = case["expected"]["next_delay_ms"]
    delays: dict[str, list[object]] = {}
    with _case_run(fresh_database(), case, tmp_path) as done:
        for group in SESSION_GROUPS:
            replies = await _attempts(done, group, len(case["configs"]))
            delays[group] = [reply["next_delay_ms"] for reply in replies]

    assert delays == expected


def test_kg_queue_is_built_only_on_a_hub_whose_memory_manager_has_a_graph_service(
    fresh_database: Callable[[], RunDatabase], tmp_path: Path
) -> None:
    run = fresh_database()
    owners: dict[str, dict[str, Any]] = {
        "hub with a graph service": {"seed": "empty", "graph": "open"},
        "hub with no memory manager": {"seed": "empty"},
        "hub whose memory manager has no graph service": {"seed": "empty", "memory_manager": True},
        "node with a graph service": {"seed": "empty", "graph": "open", "mode": "node"},
    }

    built = {
        label: _built(owner_case, run, tmp_path / str(index))
        for index, (label, owner_case) in enumerate(owners.items())
    }

    assert built == {
        "hub with a graph service": list(SESSION_GROUPS),
        "hub with no memory manager": ["session-expire", "session-process"],
        "hub whose memory manager has no graph service": ["session-expire", "session-process"],
        "node with a graph service": ["session-expire", "session-process"],
    }
