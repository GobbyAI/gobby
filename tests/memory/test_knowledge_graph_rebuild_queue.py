"""A knowledge-graph rebuild and the background extraction queue share one memory table."""

from __future__ import annotations

import asyncio
import logging
import threading
from collections.abc import Awaitable, Callable, Iterable, Iterator
from dataclasses import dataclass
from types import SimpleNamespace
from typing import TYPE_CHECKING, Any, TypeVar, cast
from unittest.mock import MagicMock, patch

import pytest

from gobby.config.features import KnowledgeGraphQueueConfig
from gobby.config.sessions import SessionLifecycleConfig
from gobby.memory.services.knowledge_graph import (
    KnowledgeGraphRebuildService,
    KnowledgeGraphResult,
    KnowledgeGraphStatus,
)
from gobby.memory.services.knowledge_graph.rebuild import reset_graph_rebuild_pause
from gobby.sessions.lifecycle import SessionLifecycleManager
from gobby.storage.executor import DatabaseExecutor
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.memories import LocalMemoryManager, Memory
from gobby.storage.projects import PERSONAL_PROJECT_ID
from tests.config_runtime_helpers import static_session_capture

if TYPE_CHECKING:
    from gobby.memory.services.knowledge_graph.service import KnowledgeGraphService

pytestmark = pytest.mark.unit

_T = TypeVar("_T")
_STEP_TIMEOUT = 5.0
# Every storage call in these tests runs inline, so a rebuild reaches its next
# extraction within a bounded number of event-loop turns.
_LOOP_TURNS = 200
_QUEUE_CONFIG = KnowledgeGraphQueueConfig(batch_size=20, max_deterministic_attempts=3)
_RunDb = Callable[..., Awaitable[Any]]


def _scripted_failure(memory_id: str) -> str:
    return f"scripted extraction failure for {memory_id}"


@pytest.fixture(autouse=True)
def _no_graph_rebuild_running() -> Iterator[None]:
    """Start and end each test with no rebuild pausing the background graph job.

    The pause is process-wide, so a rebuild one test left counted would pause
    every later test's background pass.
    """
    reset_graph_rebuild_pause()
    yield
    reset_graph_rebuild_pause()


class ScriptedExtraction:
    """Answer each memory's extraction once, the way a pinned provider page does.

    The first call for a parked memory waits until released, so another pass can
    run while that call is in flight. A repeat call for a memory finds its page
    already spent and answers with ``repeat_status``. Two calls for one memory in
    flight at once are recorded as an overlap. Every task that calls it is kept,
    so a test can retrieve the outcome of one that finished unobserved.
    """

    def __init__(
        self,
        park: Iterable[str] = (),
        repeat_status: KnowledgeGraphStatus = KnowledgeGraphStatus.DETERMINISTIC_FAILURE,
        raise_on: Iterable[str] = (),
    ) -> None:
        self.calls: dict[str, int] = {}
        self.overlaps: list[str] = []
        # Memories whose parked first call was cancelled before its release.
        self.cancelled: list[str] = []
        self.started = {memory_id: asyncio.Event() for memory_id in park}
        self.release = {memory_id: asyncio.Event() for memory_id in self.started}
        self._repeat_status = repeat_status
        self._raise_on = frozenset(raise_on)
        self._in_flight: set[str] = set()
        self.caller_tasks: set[asyncio.Task[Any]] = set()

    async def add_to_graph(
        self,
        content: str,
        *,
        memory_id: str,
        project_id: str,
        is_global: bool,
    ) -> KnowledgeGraphResult:
        assert content
        assert project_id == PERSONAL_PROJECT_ID
        assert is_global is False
        caller = asyncio.current_task()
        if caller is not None:
            self.caller_tasks.add(caller)
        if memory_id in self._in_flight:
            self.overlaps.append(memory_id)
        self._in_flight.add(memory_id)
        try:
            self.calls[memory_id] = self.calls.get(memory_id, 0) + 1
            attempt = self.calls[memory_id]
            if attempt == 1 and memory_id in self.started:
                self.started[memory_id].set()
                try:
                    await self.release[memory_id].wait()
                except asyncio.CancelledError:
                    self.cancelled.append(memory_id)
                    raise
        finally:
            self._in_flight.discard(memory_id)
        if attempt == 1 and memory_id in self._raise_on:
            raise RuntimeError(_scripted_failure(memory_id))
        if attempt == 1:
            return KnowledgeGraphResult(KnowledgeGraphStatus.SUCCESS)
        return KnowledgeGraphResult(
            self._repeat_status, errors=[f"no scripted page left for {memory_id}"]
        )

    def release_all(self) -> None:
        for event in self.release.values():
            event.set()


@dataclass(frozen=True)
class GraphProjection:
    """What the graph backend holds: entities, their vectors, relations and memory links."""

    entities: frozenset[str]
    vectors: frozenset[str]
    relations: frozenset[tuple[str, str, str]]
    mentions: frozenset[tuple[str, str]]


class GraphBackendExtraction(ScriptedExtraction):
    """Merge each memory's pinned entities and relations into an in-memory graph backend.

    Every call for a memory answers the same pinned page, so extracting a memory
    again is not a failure. Writes merge by key, as the graph service's writes
    do: entities, entity vectors, relations, and each entity's link to the
    memory it was extracted from. The first call for a parked memory waits
    until released before it writes.
    """

    def __init__(self, park: Iterable[str] = ()) -> None:
        super().__init__(park=park)
        self._entities: set[str] = set()
        self._vectors: set[str] = set()
        self._relations: set[tuple[str, str, str]] = set()
        self._mentions: set[tuple[str, str]] = set()

    async def add_to_graph(
        self,
        content: str,
        *,
        memory_id: str,
        project_id: str,
        is_global: bool,
    ) -> KnowledgeGraphResult:
        assert content
        assert project_id == PERSONAL_PROJECT_ID
        assert is_global is False
        caller = asyncio.current_task()
        if caller is not None:
            self.caller_tasks.add(caller)
        if memory_id in self._in_flight:
            self.overlaps.append(memory_id)
        self._in_flight.add(memory_id)
        try:
            self.calls[memory_id] = self.calls.get(memory_id, 0) + 1
            if self.calls[memory_id] == 1 and memory_id in self.started:
                self.started[memory_id].set()
                try:
                    await self.release[memory_id].wait()
                except asyncio.CancelledError:
                    self.cancelled.append(memory_id)
                    raise
            subject, target = f"{memory_id}:subject", f"{memory_id}:target"
            for entity in (subject, target):
                self._entities.add(entity)
                self._vectors.add(entity)
                self._mentions.add((entity, memory_id))
            self._relations.add((subject, "relates_to", target))
        finally:
            self._in_flight.discard(memory_id)
        return KnowledgeGraphResult(KnowledgeGraphStatus.SUCCESS)

    def graph(self) -> GraphProjection:
        return GraphProjection(
            entities=frozenset(self._entities),
            vectors=frozenset(self._vectors),
            relations=frozenset(self._relations),
            mentions=frozenset(self._mentions),
        )


class QueueMemoryManager:
    """The memory manager surface the lifecycle queue pass reads, over real storage."""

    def __init__(self, storage: LocalMemoryManager, kg_service: ScriptedExtraction) -> None:
        self.storage = storage
        self.kg_service = kg_service

    async def run_db(self, func: Callable[..., _T], *args: Any, **kwargs: Any) -> _T:
        return func(*args, **kwargs)

    def get_pending_graph_memories(self, limit: int = 20) -> list[Memory]:
        return self.storage.get_pending_graph_memories(limit=limit)

    def is_graph_pending(self, memory_id: str) -> bool:
        return self.storage.is_graph_pending(memory_id)

    def mark_graph_processed(self, memory_id: str) -> None:
        self.storage.mark_graph_processed(memory_id)

    def record_graph_failure(
        self,
        memory_id: str,
        *,
        deterministic: bool,
        max_attempts: int,
    ) -> str:
        return self.storage.record_graph_failure(
            memory_id, deterministic=deterministic, max_attempts=max_attempts
        )


class RecordingQueueManager(QueueMemoryManager):
    """A queue manager that logs every call it serves, so a pass can show which one it used."""

    def __init__(
        self,
        storage: LocalMemoryManager,
        kg_service: ScriptedExtraction,
        on_select: Callable[[], None] | None = None,
    ) -> None:
        super().__init__(storage, kg_service)
        self.served: list[str] = []
        self._on_select = on_select

    async def run_db(self, func: Callable[..., _T], *args: Any, **kwargs: Any) -> _T:
        self.served.append("run_db")
        return func(*args, **kwargs)

    def get_pending_graph_memories(self, limit: int = 20) -> list[Memory]:
        self.served.append("get_pending_graph_memories")
        pending = super().get_pending_graph_memories(limit=limit)
        if self._on_select is not None:
            self._on_select()
        return pending

    def is_graph_pending(self, memory_id: str) -> bool:
        self.served.append("is_graph_pending")
        return super().is_graph_pending(memory_id)

    def mark_graph_processed(self, memory_id: str) -> None:
        self.served.append("mark_graph_processed")
        super().mark_graph_processed(memory_id)

    def record_graph_failure(
        self,
        memory_id: str,
        *,
        deterministic: bool,
        max_attempts: int,
    ) -> str:
        self.served.append("record_graph_failure")
        return super().record_graph_failure(
            memory_id, deterministic=deterministic, max_attempts=max_attempts
        )


class FlakyLookupManager(QueueMemoryManager):
    """A queue manager whose pending re-read fails once for one memory, like a dropped connection."""

    def __init__(
        self, storage: LocalMemoryManager, kg_service: ScriptedExtraction, failing_id: str
    ) -> None:
        super().__init__(storage, kg_service)
        self.failing_id = failing_id

    def is_graph_pending(self, memory_id: str) -> bool:
        if memory_id == self.failing_id:
            raise RuntimeError(f"connection dropped reading {memory_id}")
        return super().is_graph_pending(memory_id)


class WriteGate:
    """Hold one storage call on the executor thread until the test opens the gate.

    The call waits before it touches the database, so it takes no row lock while
    held. The wait is bounded, so a test that fails early never strands a thread.
    """

    def __init__(self, gated_name: str) -> None:
        self.gated_name = gated_name
        self.started = asyncio.Event()
        self._loop = asyncio.get_running_loop()
        self._open = threading.Event()

    def wrap(self, func: Callable[..., _T]) -> Callable[..., _T]:
        if getattr(func, "__name__", "") != self.gated_name:
            return func

        def gated(*args: Any, **kwargs: Any) -> _T:
            self._loop.call_soon_threadsafe(self.started.set)
            self._open.wait(timeout=_STEP_TIMEOUT * 4)
            return func(*args, **kwargs)

        return gated

    def open(self) -> None:
        self._open.set()


def _gated_run_db(executor: DatabaseExecutor, gate: WriteGate) -> _RunDb:
    """The daemon's bounded executor bridge, with the gate in front of one storage call."""

    async def run_db(func: Callable[..., _T], *args: Any, **kwargs: Any) -> _T:
        return await executor.run(gate.wrap(func), *args, **kwargs)

    return run_db


class ExecutorQueueManager(QueueMemoryManager):
    """A queue manager whose storage calls run on a real executor, as in the daemon."""

    def __init__(
        self,
        storage: LocalMemoryManager,
        kg_service: ScriptedExtraction,
        run_db: _RunDb,
    ) -> None:
        super().__init__(storage, kg_service)
        self._executor_run_db = run_db

    async def run_db(self, func: Callable[..., _T], *args: Any, **kwargs: Any) -> _T:
        return cast(_T, await self._executor_run_db(func, *args, **kwargs))


async def _inline_run_db[R](func: Callable[..., R], *args: Any, **kwargs: Any) -> R:
    return func(*args, **kwargs)


def _rebuild_service(
    storage: LocalMemoryManager,
    extraction: ScriptedExtraction,
    memories: list[Memory],
    *,
    run_db: _RunDb = _inline_run_db,
    concurrency: int = 1,
) -> KnowledgeGraphRebuildService:
    async def fetch_project(project_id: str) -> list[Memory]:
        assert project_id == PERSONAL_PROJECT_ID
        return list(memories)

    return KnowledgeGraphRebuildService(
        storage_provider=lambda: storage,
        kg_service_provider=lambda: cast("KnowledgeGraphService", extraction),
        falkor_client_provider=lambda: None,
        run_db=run_db,
        list_memories=lambda *_args: list(memories),
        fetch_all_project_memories=fetch_project,
        mark_graph_processed=storage.mark_graph_processed,
        record_graph_failure=storage.record_graph_failure,
        max_rebuild_concurrency=concurrency,
        max_deterministic_attempts=3,
    )


def _lifecycle_over(services: dict[str, object]) -> SessionLifecycleManager:
    """A lifecycle manager reading the live services map, which a test may swap mid-run."""
    with patch("gobby.sessions.lifecycle.SessionManager"):
        return SessionLifecycleManager(
            MagicMock(),
            static_session_capture(
                SessionLifecycleConfig(), kg_queue=_QUEUE_CONFIG, services=services
            ),
        )


def _memory_services(manager: QueueMemoryManager) -> SimpleNamespace:
    return SimpleNamespace(memory_manager=manager)


def _queue_lifecycle(
    storage: LocalMemoryManager, extraction: ScriptedExtraction
) -> SessionLifecycleManager:
    return _lifecycle_over(
        {"memory_services": _memory_services(QueueMemoryManager(storage, extraction))}
    )


def _leaf_errors(error: BaseException) -> list[BaseException]:
    if isinstance(error, BaseExceptionGroup):
        return [leaf for inner in error.exceptions for leaf in _leaf_errors(inner)]
    return [error]


async def _settle_test_tasks(extraction: ScriptedExtraction) -> None:
    """Release every parked extraction, then wait, bounded, for this test's other tasks.

    A rebuild that leaves its workers running strands tasks no test variable
    holds; they are found here, given the bound to finish, then cancelled. A
    task that already finished is gone from the running set, so every task that
    called the extraction is included too, and each finished task's exception
    is retrieved.
    """
    extraction.release_all()
    current = asyncio.current_task()
    others = {task for task in asyncio.all_tasks() | extraction.caller_tasks if task is not current}
    if not others:
        return
    done, pending = await asyncio.wait(others, timeout=_STEP_TIMEOUT)
    for task in pending:
        task.cancel()
    if pending:
        finished, _still_pending = await asyncio.wait(pending, timeout=_STEP_TIMEOUT)
        done |= finished
    for task in done:
        if not task.cancelled():
            task.exception()


async def _close_executor(executor: DatabaseExecutor, gate: WriteGate) -> None:
    gate.open()
    executor.shutdown(cancel_futures=True)
    await asyncio.wait_for(asyncio.to_thread(executor.join), timeout=_STEP_TIMEOUT * 4)


def _status_counts(**counts: int) -> dict[str, int]:
    return {status.value: counts.get(status.name.lower(), 0) for status in KnowledgeGraphStatus}


def _graph_row(db: HubDatabase, memory_id: str) -> tuple[bool, int, str]:
    row = db.fetchone(
        "SELECT graph_processed, graph_attempts, graph_status FROM memories WHERE id = %s",
        (memory_id,),
    )
    assert row is not None
    return (row["graph_processed"], row["graph_attempts"], row["graph_status"])


async def _turn_loop() -> None:
    for _ in range(_LOOP_TURNS):
        await asyncio.sleep(0)


def _rebuild_outcome(task: asyncio.Task[dict[str, Any]]) -> str:
    if not task.done():
        return "running"
    if task.cancelled():
        return "cancelled"
    return "returned" if task.exception() is None else "raised"


@dataclass(frozen=True)
class RebuildExit:
    """One way a rebuild ends, and what the background pass finds after it."""

    cancel: bool
    worker_raises: bool
    outcome: str
    # A rebuild that ends before its state write leaves its memory pending, so
    # the next pass extracts that memory again besides the one it was waiting on.
    processed_after: int
    rebuilt_calls: int


_REBUILD_EXITS = {
    "returns": RebuildExit(
        cancel=False, worker_raises=False, outcome="returned", processed_after=1, rebuilt_calls=1
    ),
    "worker_raises": RebuildExit(
        cancel=False, worker_raises=True, outcome="raised", processed_after=2, rebuilt_calls=2
    ),
    "cancelled": RebuildExit(
        cancel=True, worker_raises=False, outcome="cancelled", processed_after=2, rebuilt_calls=2
    ),
}


async def test_a_rebuild_pause_outlives_a_memory_services_swap(
    temp_db: HubDatabase,
) -> None:
    """A rebuild's pause outlives a memory-services swap that gives the queue new storage."""
    old_storage = LocalMemoryManager(temp_db)
    rebuilt = old_storage.create_memory(
        "A rebuild on the old services is extracting this", PERSONAL_PROJECT_ID
    )
    old_storage.mark_graph_processed(rebuilt.id)

    extraction = ScriptedExtraction(park=[rebuilt.id])
    rebuild = _rebuild_service(old_storage, extraction, [rebuilt])
    services: dict[str, object] = {
        "memory_services": _memory_services(QueueMemoryManager(old_storage, extraction))
    }
    lifecycle = _lifecycle_over(services)

    rebuild_task = asyncio.create_task(
        rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
    )
    try:
        await asyncio.wait_for(extraction.started[rebuilt.id].wait(), timeout=_STEP_TIMEOUT)
        # A config change or embedding re-preparation rebuilds the services bundle,
        # and the new bundle carries its own storage instance.
        services["memory_services"] = _memory_services(
            QueueMemoryManager(LocalMemoryManager(temp_db), extraction)
        )
        queue_processed = await asyncio.wait_for(
            lifecycle._process_pending_graph_memories(_QUEUE_CONFIG), timeout=_STEP_TIMEOUT
        )
        calls_during_rebuild = dict(extraction.calls)
        extraction.release_all()
        report = await asyncio.wait_for(rebuild_task, timeout=_STEP_TIMEOUT)
    finally:
        await _settle_test_tasks(extraction)

    assert calls_during_rebuild == {rebuilt.id: 1}
    assert extraction.overlaps == []
    assert queue_processed == 0
    assert report["memories_marked_processed"] == 1
    assert report["status_counts"] == _status_counts(success=1)
    assert report["failed_memories"] == []
    assert _graph_row(temp_db, rebuilt.id) == (True, 0, "completed")


async def test_queue_pass_uses_one_memory_manager_from_selection_to_state_write(
    temp_db: HubDatabase,
) -> None:
    """A services swap mid-pass leaves the pass on the manager and graph service it began with."""
    storage = LocalMemoryManager(temp_db)
    pending = storage.create_memory("The queue selects this before a swap", PERSONAL_PROJECT_ID)
    storage.mark_pending_graph(pending.id)

    first_extraction = ScriptedExtraction()
    second_extraction = ScriptedExtraction()
    services: dict[str, object] = {}
    second = RecordingQueueManager(LocalMemoryManager(temp_db), second_extraction)

    def swap_services() -> None:
        services["memory_services"] = _memory_services(second)

    first = RecordingQueueManager(storage, first_extraction, on_select=swap_services)
    services["memory_services"] = _memory_services(first)
    lifecycle = _lifecycle_over(services)

    queue_processed = await asyncio.wait_for(
        lifecycle._process_pending_graph_memories(_QUEUE_CONFIG), timeout=_STEP_TIMEOUT
    )

    assert second.served == []
    assert second_extraction.calls == {}
    assert first_extraction.calls == {pending.id: 1}
    assert "mark_graph_processed" in first.served
    assert queue_processed == 1
    assert _graph_row(temp_db, pending.id) == (True, 0, "completed")


async def test_cancelling_a_rebuild_stops_its_workers_before_lifting_the_pause(
    temp_db: HubDatabase,
) -> None:
    """A cancelled rebuild leaves no extraction running, and the queue may then take the memory."""
    old_storage = LocalMemoryManager(temp_db)
    parked = old_storage.create_memory("The rebuild worker is mid-extraction", PERSONAL_PROJECT_ID)
    old_storage.mark_graph_processed(parked.id)

    extraction = ScriptedExtraction(
        park=[parked.id], repeat_status=KnowledgeGraphStatus.NOOP_NO_ENTITIES
    )
    rebuild = _rebuild_service(old_storage, extraction, [parked])
    lifecycle = _queue_lifecycle(LocalMemoryManager(temp_db), extraction)

    rebuild_task = asyncio.create_task(
        rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
    )
    try:
        await asyncio.wait_for(extraction.started[parked.id].wait(), timeout=_STEP_TIMEOUT)
        rebuild_task.cancel()
        rebuild_done, _ = await asyncio.wait({rebuild_task}, timeout=_STEP_TIMEOUT)
        cancelled_before_queue = list(extraction.cancelled)
        queue_processed = await asyncio.wait_for(
            lifecycle._process_pending_graph_memories(_QUEUE_CONFIG), timeout=_STEP_TIMEOUT
        )
    finally:
        await _settle_test_tasks(extraction)

    assert cancelled_before_queue == [parked.id]
    assert extraction.overlaps == []
    assert rebuild_done == {rebuild_task}
    assert rebuild_task.cancelled()
    assert queue_processed == 1
    assert extraction.calls == {parked.id: 2}
    assert _graph_row(temp_db, parked.id) == (True, 0, "completed")


async def test_a_raising_rebuild_worker_cancels_its_siblings_and_lifts_the_pause(
    temp_db: HubDatabase,
) -> None:
    """One worker's error ends the rebuild within the bound, with no sibling left extracting."""
    old_storage = LocalMemoryManager(temp_db)
    failing = old_storage.create_memory("This extraction raises", PERSONAL_PROJECT_ID)
    sibling = old_storage.create_memory("A sibling worker is mid-extraction", PERSONAL_PROJECT_ID)
    for memory in (failing, sibling):
        old_storage.mark_graph_processed(memory.id)

    extraction = ScriptedExtraction(
        park=[failing.id, sibling.id],
        repeat_status=KnowledgeGraphStatus.NOOP_NO_ENTITIES,
        raise_on=[failing.id],
    )
    rebuild = _rebuild_service(old_storage, extraction, [failing, sibling], concurrency=2)
    lifecycle = _queue_lifecycle(LocalMemoryManager(temp_db), extraction)

    rebuild_task = asyncio.create_task(
        rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
    )
    queue_processed: int | None = None
    try:
        for memory in (failing, sibling):
            await asyncio.wait_for(extraction.started[memory.id].wait(), timeout=_STEP_TIMEOUT)
        extraction.release[failing.id].set()
        rebuild_done, _ = await asyncio.wait({rebuild_task}, timeout=_STEP_TIMEOUT)
        cancelled_siblings = list(extraction.cancelled)
        if rebuild_done:
            queue_processed = await asyncio.wait_for(
                lifecycle._process_pending_graph_memories(_QUEUE_CONFIG), timeout=_STEP_TIMEOUT
            )
    finally:
        await _settle_test_tasks(extraction)

    assert rebuild_done == {rebuild_task}, "the rebuild was still waiting on its workers"
    rebuild_error = rebuild_task.exception()
    assert rebuild_error is not None
    assert [
        str(leaf) for leaf in _leaf_errors(rebuild_error) if isinstance(leaf, RuntimeError)
    ] == [_scripted_failure(failing.id)]
    assert cancelled_siblings == [sibling.id]
    assert extraction.overlaps == []
    assert queue_processed == 2
    assert extraction.calls == {failing.id: 2, sibling.id: 2}
    for memory in (failing, sibling):
        assert _graph_row(temp_db, memory.id) == (True, 0, "completed")


async def test_a_cancelled_queue_state_write_lands_before_a_rebuild_takes_the_memory(
    temp_db: HubDatabase,
) -> None:
    """A queue extraction stays in flight until its state write lands, even when cancelled.

    A rebuild that starts meanwhile waits, so the queue's late write never
    overwrites the state the rebuild's extraction leaves.
    """
    queue_storage = LocalMemoryManager(temp_db)
    memory = queue_storage.create_memory("The queue's write is on a DB thread", PERSONAL_PROJECT_ID)
    queue_storage.mark_pending_graph(memory.id)

    extraction = ScriptedExtraction()
    executor = DatabaseExecutor(max_workers=2, thread_name_prefix="kg-queue-test-db")
    gate = WriteGate("mark_graph_processed")
    lifecycle = _lifecycle_over(
        {
            "memory_services": _memory_services(
                ExecutorQueueManager(queue_storage, extraction, _gated_run_db(executor, gate))
            )
        }
    )
    rebuild = _rebuild_service(LocalMemoryManager(temp_db), extraction, [memory])

    queue_task = asyncio.create_task(lifecycle._process_pending_graph_memories(_QUEUE_CONFIG))
    rebuild_task: asyncio.Task[dict[str, Any]] | None = None
    try:
        await asyncio.wait_for(gate.started.wait(), timeout=_STEP_TIMEOUT)
        queue_task.cancel()
        await _turn_loop()
        rebuild_task = asyncio.create_task(
            rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
        )
        await _turn_loop()
        calls_while_write_in_flight = dict(extraction.calls)
        gate.open()
        queue_done, _ = await asyncio.wait({queue_task}, timeout=_STEP_TIMEOUT)
        report = await asyncio.wait_for(rebuild_task, timeout=_STEP_TIMEOUT)
    finally:
        gate.open()
        await _settle_test_tasks(extraction)
        await _close_executor(executor, gate)

    assert calls_while_write_in_flight == {memory.id: 1}
    assert queue_done == {queue_task}
    assert queue_task.cancelled()
    assert extraction.calls == {memory.id: 2}
    assert report["status_counts"] == _status_counts(deterministic_failure=1)
    assert report["errors"] == 1
    assert _graph_row(temp_db, memory.id) == (False, 1, "pending")


async def test_a_cancelled_rebuild_keeps_its_memories_until_its_pending_write_lands(
    temp_db: HubDatabase,
) -> None:
    """A rebuild cancelled while marking pending keeps the pause until that write lands."""
    rebuild_storage = LocalMemoryManager(temp_db)
    memory = rebuild_storage.create_memory(
        "The rebuild's mark is on a DB thread", PERSONAL_PROJECT_ID
    )
    rebuild_storage.mark_pending_graph(memory.id)

    extraction = ScriptedExtraction()
    executor = DatabaseExecutor(max_workers=2, thread_name_prefix="kg-rebuild-test-db")
    gate = WriteGate("mark_pending_graph")
    rebuild = _rebuild_service(
        rebuild_storage, extraction, [memory], run_db=_gated_run_db(executor, gate)
    )
    lifecycle = _queue_lifecycle(LocalMemoryManager(temp_db), extraction)

    rebuild_task = asyncio.create_task(
        rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
    )
    try:
        await asyncio.wait_for(gate.started.wait(), timeout=_STEP_TIMEOUT)
        rebuild_task.cancel()
        await _turn_loop()
        processed_while_write_in_flight = await asyncio.wait_for(
            lifecycle._process_pending_graph_memories(_QUEUE_CONFIG), timeout=_STEP_TIMEOUT
        )
        calls_while_write_in_flight = dict(extraction.calls)
        gate.open()
        rebuild_done, _ = await asyncio.wait({rebuild_task}, timeout=_STEP_TIMEOUT)
        processed_after = await asyncio.wait_for(
            lifecycle._process_pending_graph_memories(_QUEUE_CONFIG), timeout=_STEP_TIMEOUT
        )
    finally:
        gate.open()
        await _settle_test_tasks(extraction)
        await _close_executor(executor, gate)

    assert calls_while_write_in_flight == {}
    assert processed_while_write_in_flight == 0
    assert rebuild_done == {rebuild_task}
    assert rebuild_task.cancelled()
    assert processed_after == 1
    assert extraction.calls == {memory.id: 1}
    assert _graph_row(temp_db, memory.id) == (True, 0, "completed")


async def test_a_failed_pending_lookup_skips_only_that_memory(
    temp_db: HubDatabase, caplog: pytest.LogCaptureFixture
) -> None:
    """A transient re-read failure defers one memory; the rest of the batch is extracted."""
    queue_storage = LocalMemoryManager(temp_db)
    before = queue_storage.create_memory("Extracted before the failed read", PERSONAL_PROJECT_ID)
    unreadable = queue_storage.create_memory("Its pending re-read fails", PERSONAL_PROJECT_ID)
    after = queue_storage.create_memory("Extracted after the failed read", PERSONAL_PROJECT_ID)
    for memory in (before, unreadable, after):
        queue_storage.mark_pending_graph(memory.id)

    extraction = ScriptedExtraction()
    lifecycle = _lifecycle_over(
        {
            "memory_services": _memory_services(
                FlakyLookupManager(queue_storage, extraction, failing_id=unreadable.id)
            )
        }
    )
    rebuild = _rebuild_service(LocalMemoryManager(temp_db), extraction, [unreadable])

    with caplog.at_level(logging.WARNING, logger="gobby.sessions.lifecycle"):
        outcome = await asyncio.wait_for(
            asyncio.gather(
                lifecycle._process_pending_graph_memories(_QUEUE_CONFIG),
                return_exceptions=True,
            ),
            timeout=_STEP_TIMEOUT,
        )
    calls_after_pass = dict(extraction.calls)
    unreadable_row_after_pass = _graph_row(temp_db, unreadable.id)
    report = await asyncio.wait_for(
        rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID), timeout=_STEP_TIMEOUT
    )

    assert list(outcome) == [2]
    assert calls_after_pass == {before.id: 1, after.id: 1}
    assert unreadable_row_after_pass == (False, 0, "pending")
    assert any(
        record.levelno == logging.WARNING and unreadable.id in record.getMessage()
        for record in caplog.records
    )
    assert report["status_counts"] == _status_counts(success=1)
    assert extraction.calls == {before.id: 1, unreadable.id: 1, after.id: 1}
    for memory in (before, unreadable, after):
        assert _graph_row(temp_db, memory.id) == (True, 0, "completed")


async def test_a_rebuild_re_extracts_a_memory_after_the_queue_extraction_it_waited_for_completes(
    temp_db: HubDatabase,
) -> None:
    """A rebuild waits on the queue's extraction of its memory, then extracts that memory again.

    The queue started first, so its extraction finishes normally and lands its
    state write; only then does the rebuild extract the memory, and the
    rebuild's result is the one the row and report keep.
    """
    storage = LocalMemoryManager(temp_db)
    in_flight = storage.create_memory("The queue is mid-extraction here", PERSONAL_PROJECT_ID)
    storage.mark_pending_graph(in_flight.id)

    extraction = ScriptedExtraction(
        park=[in_flight.id], repeat_status=KnowledgeGraphStatus.NOOP_NO_ENTITIES
    )
    lifecycle = _queue_lifecycle(storage, extraction)
    rebuild = _rebuild_service(storage, extraction, [in_flight])

    queue_task = asyncio.create_task(lifecycle._process_pending_graph_memories(_QUEUE_CONFIG))
    rebuild_task: asyncio.Task[dict[str, Any]] | None = None
    try:
        await asyncio.wait_for(extraction.started[in_flight.id].wait(), timeout=_STEP_TIMEOUT)
        rebuild_task = asyncio.create_task(
            rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
        )
        await _turn_loop()
        calls_while_queue_in_flight = dict(extraction.calls)
        rebuild_outcome_while_queue_in_flight = _rebuild_outcome(rebuild_task)
        extraction.release[in_flight.id].set()
        queue_done, _ = await asyncio.wait({queue_task}, timeout=_STEP_TIMEOUT)
        rebuild_done, _ = await asyncio.wait({rebuild_task}, timeout=_STEP_TIMEOUT)
    finally:
        await _settle_test_tasks(extraction)

    assert calls_while_queue_in_flight == {in_flight.id: 1}
    assert rebuild_outcome_while_queue_in_flight == "running"
    assert queue_done == {queue_task}, "the queue pass did not return after its extraction"
    assert not queue_task.cancelled()
    assert queue_task.exception() is None
    assert queue_task.result() == 1
    assert rebuild_task is not None
    assert rebuild_done == {rebuild_task}, "the rebuild was still waiting on the queue's extraction"
    report = rebuild_task.result()
    assert extraction.cancelled == []
    assert extraction.overlaps == []
    assert extraction.calls == {in_flight.id: 2}
    assert report["memories_marked_processed"] == 1
    assert report["status_counts"] == _status_counts(noop_no_entities=1)
    assert report["failed_memories"] == []
    assert _graph_row(temp_db, in_flight.id) == (True, 0, "completed")


async def test_cancelling_a_queue_extraction_lets_a_waiting_rebuild_start(
    temp_db: HubDatabase,
) -> None:
    """A rebuild on newer services waits on the queue's extraction until it is cancelled."""
    queue_storage = LocalMemoryManager(temp_db)
    in_flight = queue_storage.create_memory(
        "The queue on old services is extracting this", PERSONAL_PROJECT_ID
    )
    queue_storage.mark_pending_graph(in_flight.id)

    extraction = ScriptedExtraction(
        park=[in_flight.id], repeat_status=KnowledgeGraphStatus.NOOP_NO_ENTITIES
    )
    lifecycle = _queue_lifecycle(queue_storage, extraction)
    rebuild = _rebuild_service(LocalMemoryManager(temp_db), extraction, [in_flight])

    queue_task = asyncio.create_task(lifecycle._process_pending_graph_memories(_QUEUE_CONFIG))
    rebuild_task: asyncio.Task[dict[str, Any]] | None = None
    try:
        await asyncio.wait_for(extraction.started[in_flight.id].wait(), timeout=_STEP_TIMEOUT)
        rebuild_task = asyncio.create_task(
            rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
        )
        await _turn_loop()
        calls_while_in_flight = dict(extraction.calls)
        queue_task.cancel()
        queue_done, _ = await asyncio.wait({queue_task}, timeout=_STEP_TIMEOUT)
        report = await asyncio.wait_for(rebuild_task, timeout=_STEP_TIMEOUT)
    finally:
        await _settle_test_tasks(extraction)

    assert calls_while_in_flight == {in_flight.id: 1}
    assert extraction.overlaps == []
    assert queue_done == {queue_task}
    assert queue_task.cancelled()
    assert extraction.cancelled == [in_flight.id]
    assert extraction.calls == {in_flight.id: 2}
    assert report["status_counts"] == _status_counts(noop_no_entities=1)
    assert report["failed_memories"] == []
    assert _graph_row(temp_db, in_flight.id) == (True, 0, "completed")


async def test_a_raising_queue_extraction_lets_a_waiting_rebuild_start(
    temp_db: HubDatabase,
) -> None:
    """A rebuild on newer services waits on the queue's extraction until it raises.

    The queue records the failure and returns; the extraction leaves flight on
    that exception path, so the waiting rebuild then extracts the memory.
    """
    queue_storage = LocalMemoryManager(temp_db)
    in_flight = queue_storage.create_memory(
        "The queue on old services is extracting this and it raises", PERSONAL_PROJECT_ID
    )
    queue_storage.mark_pending_graph(in_flight.id)

    extraction = ScriptedExtraction(
        park=[in_flight.id],
        repeat_status=KnowledgeGraphStatus.NOOP_NO_ENTITIES,
        raise_on=[in_flight.id],
    )
    lifecycle = _queue_lifecycle(queue_storage, extraction)
    rebuild = _rebuild_service(LocalMemoryManager(temp_db), extraction, [in_flight])

    queue_task = asyncio.create_task(lifecycle._process_pending_graph_memories(_QUEUE_CONFIG))
    rebuild_task: asyncio.Task[dict[str, Any]] | None = None
    try:
        await asyncio.wait_for(extraction.started[in_flight.id].wait(), timeout=_STEP_TIMEOUT)
        rebuild_task = asyncio.create_task(
            rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
        )
        await _turn_loop()
        calls_while_in_flight = dict(extraction.calls)
        extraction.release[in_flight.id].set()
        queue_done, _ = await asyncio.wait({queue_task}, timeout=_STEP_TIMEOUT)
        rebuild_done, _ = await asyncio.wait({rebuild_task}, timeout=_STEP_TIMEOUT)
    finally:
        await _settle_test_tasks(extraction)

    assert calls_while_in_flight == {in_flight.id: 1}
    assert extraction.overlaps == []
    assert queue_done == {queue_task}, "the queue pass did not return after its extraction raised"
    assert queue_task.exception() is None
    assert queue_task.result() == 0
    assert rebuild_task is not None
    assert rebuild_done == {rebuild_task}, "the rebuild was still waiting on the queue's extraction"
    report = rebuild_task.result()
    assert extraction.calls == {in_flight.id: 2}
    assert report["status_counts"] == _status_counts(noop_no_entities=1)
    assert report["failed_memories"] == []
    assert _graph_row(temp_db, in_flight.id) == (True, 0, "completed")


async def test_a_background_pass_during_a_rebuild_extracts_nothing(temp_db: HubDatabase) -> None:
    """While a rebuild runs, a background pass extracts no memory, even one the rebuild left out.

    The pass reads its own storage instance, as it does after a memory-services
    swap, so the pause cannot depend on sharing the rebuild's storage.
    """
    rebuild_storage = LocalMemoryManager(temp_db)
    rebuilt = rebuild_storage.create_memory("The rebuild is extracting this", PERSONAL_PROJECT_ID)
    waiting = rebuild_storage.create_memory(
        "A fresh write the rebuild left out", PERSONAL_PROJECT_ID
    )
    rebuild_storage.mark_graph_processed(rebuilt.id)
    rebuild_storage.mark_pending_graph(waiting.id)

    extraction = ScriptedExtraction(park=[rebuilt.id])
    rebuild = _rebuild_service(rebuild_storage, extraction, [rebuilt])
    lifecycle = _queue_lifecycle(LocalMemoryManager(temp_db), extraction)

    rebuild_task = asyncio.create_task(
        rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
    )
    try:
        await asyncio.wait_for(extraction.started[rebuilt.id].wait(), timeout=_STEP_TIMEOUT)
        processed_during = await asyncio.wait_for(
            lifecycle._process_pending_graph_memories(_QUEUE_CONFIG), timeout=_STEP_TIMEOUT
        )
        calls_during = dict(extraction.calls)
        extraction.release_all()
        rebuild_done, _ = await asyncio.wait({rebuild_task}, timeout=_STEP_TIMEOUT)
        processed_after = await asyncio.wait_for(
            lifecycle._process_pending_graph_memories(_QUEUE_CONFIG), timeout=_STEP_TIMEOUT
        )
    finally:
        await _settle_test_tasks(extraction)

    assert calls_during == {rebuilt.id: 1}, "the background pass extracted during the rebuild"
    assert processed_during == 0
    assert rebuild_done == {rebuild_task}
    assert rebuild_task.result()["status_counts"] == _status_counts(success=1)
    assert processed_after == 1
    assert extraction.calls == {rebuilt.id: 1, waiting.id: 1}
    assert extraction.overlaps == []
    for memory in (rebuilt, waiting):
        assert _graph_row(temp_db, memory.id) == (True, 0, "completed")


async def test_a_rebuild_waits_for_the_background_extraction_in_flight_before_its_workers_start(
    temp_db: HubDatabase,
) -> None:
    """A rebuild extracts nothing until the memory the background pass has in flight is done.

    The in-flight memory is not one the rebuild covers, so only the pause makes
    the rebuild wait. Once that extraction ends, the pass stops before its next
    memory and leaves it pending while the rebuild runs.
    """
    queue_storage = LocalMemoryManager(temp_db)
    in_flight = queue_storage.create_memory(
        "The background pass is extracting this", PERSONAL_PROJECT_ID
    )
    next_in_batch = queue_storage.create_memory(
        "The pass would take this next", PERSONAL_PROJECT_ID
    )
    rebuilt = queue_storage.create_memory("Only the rebuild covers this one", PERSONAL_PROJECT_ID)
    queue_storage.mark_pending_graph(in_flight.id)
    queue_storage.mark_pending_graph(next_in_batch.id)
    queue_storage.mark_graph_processed(rebuilt.id)

    extraction = ScriptedExtraction(park=[in_flight.id, rebuilt.id])
    lifecycle = _queue_lifecycle(queue_storage, extraction)
    rebuild = _rebuild_service(LocalMemoryManager(temp_db), extraction, [rebuilt])

    queue_task = asyncio.create_task(lifecycle._process_pending_graph_memories(_QUEUE_CONFIG))
    rebuild_task: asyncio.Task[dict[str, Any]] | None = None
    try:
        await asyncio.wait_for(extraction.started[in_flight.id].wait(), timeout=_STEP_TIMEOUT)
        rebuild_task = asyncio.create_task(
            rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
        )
        await _turn_loop()
        calls_while_in_flight = dict(extraction.calls)
        extraction.release[in_flight.id].set()
        queue_done, _ = await asyncio.wait({queue_task}, timeout=_STEP_TIMEOUT)
        await asyncio.wait_for(extraction.started[rebuilt.id].wait(), timeout=_STEP_TIMEOUT)
        calls_while_rebuild_runs = dict(extraction.calls)
        next_row_while_rebuild_runs = _graph_row(temp_db, next_in_batch.id)
        extraction.release[rebuilt.id].set()
        rebuild_done, _ = await asyncio.wait({rebuild_task}, timeout=_STEP_TIMEOUT)
        processed_after = await asyncio.wait_for(
            lifecycle._process_pending_graph_memories(_QUEUE_CONFIG), timeout=_STEP_TIMEOUT
        )
    finally:
        await _settle_test_tasks(extraction)

    assert calls_while_in_flight == {in_flight.id: 1}, (
        "the rebuild started a worker while the background extraction was in flight"
    )
    assert queue_done == {queue_task}
    assert queue_task.result() == 1
    assert calls_while_rebuild_runs == {in_flight.id: 1, rebuilt.id: 1}
    assert next_row_while_rebuild_runs == (False, 0, "pending")
    assert rebuild_task is not None
    assert rebuild_done == {rebuild_task}
    assert rebuild_task.result()["status_counts"] == _status_counts(success=1)
    assert processed_after == 1
    assert extraction.calls == {in_flight.id: 1, rebuilt.id: 1, next_in_batch.id: 1}
    assert extraction.overlaps == []
    for memory in (in_flight, next_in_batch, rebuilt):
        assert _graph_row(temp_db, memory.id) == (True, 0, "completed")


@pytest.mark.parametrize("exit_name", list(_REBUILD_EXITS))
async def test_a_rebuild_pauses_the_background_job_until_it_exits_on_every_path(
    temp_db: HubDatabase, exit_name: str
) -> None:
    """The pause holds while the rebuild runs and lifts on return, on a raise and on cancellation."""
    rebuild_exit = _REBUILD_EXITS[exit_name]
    rebuild_storage = LocalMemoryManager(temp_db)
    rebuilt = rebuild_storage.create_memory("The rebuild is extracting this", PERSONAL_PROJECT_ID)
    waiting = rebuild_storage.create_memory(
        "A fresh write the rebuild left out", PERSONAL_PROJECT_ID
    )
    rebuild_storage.mark_graph_processed(rebuilt.id)
    rebuild_storage.mark_pending_graph(waiting.id)

    extraction = ScriptedExtraction(
        park=[rebuilt.id],
        repeat_status=KnowledgeGraphStatus.NOOP_NO_ENTITIES,
        raise_on=[rebuilt.id] if rebuild_exit.worker_raises else (),
    )
    rebuild = _rebuild_service(rebuild_storage, extraction, [rebuilt])
    lifecycle = _queue_lifecycle(LocalMemoryManager(temp_db), extraction)

    rebuild_task = asyncio.create_task(
        rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
    )
    try:
        await asyncio.wait_for(extraction.started[rebuilt.id].wait(), timeout=_STEP_TIMEOUT)
        processed_during = await asyncio.wait_for(
            lifecycle._process_pending_graph_memories(_QUEUE_CONFIG), timeout=_STEP_TIMEOUT
        )
        calls_during = dict(extraction.calls)
        if rebuild_exit.cancel:
            rebuild_task.cancel()
        else:
            extraction.release[rebuilt.id].set()
        rebuild_done, _ = await asyncio.wait({rebuild_task}, timeout=_STEP_TIMEOUT)
        # Read now, so a raised rebuild's error is retrieved whichever assertion fails.
        rebuild_outcome = _rebuild_outcome(rebuild_task)
        processed_after = await asyncio.wait_for(
            lifecycle._process_pending_graph_memories(_QUEUE_CONFIG), timeout=_STEP_TIMEOUT
        )
    finally:
        await _settle_test_tasks(extraction)

    assert calls_during == {rebuilt.id: 1}, "the background pass extracted during the rebuild"
    assert processed_during == 0
    assert rebuild_done == {rebuild_task}
    assert rebuild_outcome == rebuild_exit.outcome
    assert processed_after == rebuild_exit.processed_after, "the pause outlived the rebuild"
    assert extraction.calls == {rebuilt.id: rebuild_exit.rebuilt_calls, waiting.id: 1}
    assert extraction.overlaps == []
    for memory in (rebuilt, waiting):
        assert _graph_row(temp_db, memory.id) == (True, 0, "completed")


async def test_a_rebuild_cancelled_while_waiting_for_the_in_flight_extraction_lifts_the_pause(
    temp_db: HubDatabase,
) -> None:
    """A rebuild cancelled before its workers start leaves the background pass free to go on."""
    queue_storage = LocalMemoryManager(temp_db)
    in_flight = queue_storage.create_memory(
        "The background pass is extracting this", PERSONAL_PROJECT_ID
    )
    next_in_batch = queue_storage.create_memory("The pass takes this next", PERSONAL_PROJECT_ID)
    rebuilt = queue_storage.create_memory("Only the rebuild covers this one", PERSONAL_PROJECT_ID)
    queue_storage.mark_pending_graph(in_flight.id)
    queue_storage.mark_pending_graph(next_in_batch.id)
    queue_storage.mark_graph_processed(rebuilt.id)

    extraction = ScriptedExtraction(park=[in_flight.id])
    lifecycle = _queue_lifecycle(queue_storage, extraction)
    rebuild = _rebuild_service(LocalMemoryManager(temp_db), extraction, [rebuilt])

    queue_task = asyncio.create_task(lifecycle._process_pending_graph_memories(_QUEUE_CONFIG))
    rebuild_task: asyncio.Task[dict[str, Any]] | None = None
    try:
        await asyncio.wait_for(extraction.started[in_flight.id].wait(), timeout=_STEP_TIMEOUT)
        rebuild_task = asyncio.create_task(
            rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
        )
        await _turn_loop()
        calls_while_waiting = dict(extraction.calls)
        rebuild_task.cancel()
        rebuild_done, _ = await asyncio.wait({rebuild_task}, timeout=_STEP_TIMEOUT)
        rebuild_outcome = _rebuild_outcome(rebuild_task)
        extraction.release[in_flight.id].set()
        queue_done, _ = await asyncio.wait({queue_task}, timeout=_STEP_TIMEOUT)
    finally:
        await _settle_test_tasks(extraction)

    assert calls_while_waiting == {in_flight.id: 1}, (
        "the rebuild started a worker while the background extraction was in flight"
    )
    assert rebuild_done == {rebuild_task}
    assert rebuild_outcome == "cancelled"
    assert queue_done == {queue_task}
    assert queue_task.result() == 2, "the cancelled rebuild left the background job paused"
    assert extraction.calls == {in_flight.id: 1, next_in_batch.id: 1}
    for memory in (in_flight, next_in_batch):
        assert _graph_row(temp_db, memory.id) == (True, 0, "completed")


async def test_overlapping_rebuilds_pause_the_background_job_until_the_last_one_ends(
    temp_db: HubDatabase,
) -> None:
    """A rebuild queued behind another keeps the background job paused until the last one ends.

    The second rebuild is requested while the first runs. Rebuilds run one at a
    time, so the second extracts only after the first releases; the background
    job stays paused while the first runs and while the second runs, and
    resumes once the second ends. When the second starts is pinned by its own
    test, so this one waits for the second's extraction only after releasing
    the first.
    """
    storage = LocalMemoryManager(temp_db)
    first = storage.create_memory("The first rebuild covers this", PERSONAL_PROJECT_ID)
    second = storage.create_memory("The second rebuild covers this", PERSONAL_PROJECT_ID)
    waiting = storage.create_memory("A fresh write neither rebuild covers", PERSONAL_PROJECT_ID)
    storage.mark_graph_processed(first.id)
    storage.mark_graph_processed(second.id)
    storage.mark_pending_graph(waiting.id)

    extraction = ScriptedExtraction(park=[first.id, second.id])
    first_rebuild = _rebuild_service(LocalMemoryManager(temp_db), extraction, [first])
    second_rebuild = _rebuild_service(LocalMemoryManager(temp_db), extraction, [second])
    lifecycle = _queue_lifecycle(LocalMemoryManager(temp_db), extraction)

    first_task = asyncio.create_task(
        first_rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
    )
    second_task: asyncio.Task[dict[str, Any]] | None = None
    try:
        await asyncio.wait_for(extraction.started[first.id].wait(), timeout=_STEP_TIMEOUT)
        second_task = asyncio.create_task(
            second_rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
        )
        await _turn_loop()
        processed_while_first_runs = await asyncio.wait_for(
            lifecycle._process_pending_graph_memories(_QUEUE_CONFIG), timeout=_STEP_TIMEOUT
        )
        extraction.release[first.id].set()
        first_done, _ = await asyncio.wait({first_task}, timeout=_STEP_TIMEOUT)
        first_outcome = _rebuild_outcome(first_task)
        await asyncio.wait_for(extraction.started[second.id].wait(), timeout=_STEP_TIMEOUT)
        processed_while_second_runs = await asyncio.wait_for(
            lifecycle._process_pending_graph_memories(_QUEUE_CONFIG), timeout=_STEP_TIMEOUT
        )
        calls_while_second_runs = dict(extraction.calls)
        extraction.release[second.id].set()
        second_done, _ = await asyncio.wait({second_task}, timeout=_STEP_TIMEOUT)
        second_outcome = _rebuild_outcome(second_task)
        processed_after = await asyncio.wait_for(
            lifecycle._process_pending_graph_memories(_QUEUE_CONFIG), timeout=_STEP_TIMEOUT
        )
    finally:
        await _settle_test_tasks(extraction)

    assert processed_while_first_runs == 0, "the background pass extracted while the first ran"
    assert calls_while_second_runs == {first.id: 1, second.id: 1}, (
        "the background pass extracted while the second rebuild still ran"
    )
    assert processed_while_second_runs == 0
    assert first_done == {first_task}
    assert second_done == {second_task}
    assert first_outcome == "returned"
    assert second_outcome == "returned"
    assert processed_after == 1
    assert extraction.calls == {first.id: 1, second.id: 1, waiting.id: 1}
    assert extraction.overlaps == []
    for memory in (first, second, waiting):
        assert _graph_row(temp_db, memory.id) == (True, 0, "completed")


def _assert_clean_report(report: dict[str, Any]) -> None:
    assert report["success"] is True
    assert report["errors"] == 0
    assert report["failed_memories"] == []
    assert report["status_counts"] == _status_counts(success=1)


async def test_overlapping_rebuilds_of_one_memory_leave_the_graph_one_rebuild_leaves(
    temp_db: HubDatabase,
) -> None:
    """A rebuild of a memory another rebuild is mid-extracting waits, then leaves one graph.

    The second rebuild extracts nothing while the first is mid-extraction. Both
    reports are clean, the backend holds exactly what one rebuild of the memory
    leaves, and the background job resumes once both end.
    """
    storage = LocalMemoryManager(temp_db)
    memory = storage.create_memory("Both rebuilds cover this memory", PERSONAL_PROJECT_ID)
    storage.mark_graph_processed(memory.id)

    single = GraphBackendExtraction()
    single_report = await asyncio.wait_for(
        _rebuild_service(storage, single, [memory]).rebuild_knowledge_graph(
            project_id=PERSONAL_PROJECT_ID
        ),
        timeout=_STEP_TIMEOUT,
    )
    one_rebuild_graph = single.graph()
    waiting = storage.create_memory("A fresh write neither rebuild covers", PERSONAL_PROJECT_ID)
    storage.mark_pending_graph(waiting.id)

    extraction = GraphBackendExtraction(park=[memory.id])
    first_rebuild = _rebuild_service(LocalMemoryManager(temp_db), extraction, [memory])
    second_rebuild = _rebuild_service(LocalMemoryManager(temp_db), extraction, [memory])
    lifecycle = _queue_lifecycle(LocalMemoryManager(temp_db), extraction)

    first_task = asyncio.create_task(
        first_rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
    )
    second_task: asyncio.Task[dict[str, Any]] | None = None
    processed_after: int | None = None
    try:
        await asyncio.wait_for(extraction.started[memory.id].wait(), timeout=_STEP_TIMEOUT)
        second_task = asyncio.create_task(
            second_rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
        )
        await _turn_loop()
        calls_while_first_extracts = dict(extraction.calls)
        extraction.release_all()
        rebuilds_done, _ = await asyncio.wait({first_task, second_task}, timeout=_STEP_TIMEOUT)
        calls_after_rebuilds = dict(extraction.calls)
        graph_after_rebuilds = extraction.graph()
        if rebuilds_done == {first_task, second_task}:
            processed_after = await asyncio.wait_for(
                lifecycle._process_pending_graph_memories(_QUEUE_CONFIG), timeout=_STEP_TIMEOUT
            )
    finally:
        await _settle_test_tasks(extraction)

    assert calls_while_first_extracts == {memory.id: 1}, (
        "the second rebuild extracted the memory while the first was mid-extraction"
    )
    assert extraction.overlaps == []
    assert second_task is not None
    assert rebuilds_done == {first_task, second_task}, "a rebuild was still running"
    _assert_clean_report(single_report)
    _assert_clean_report(first_task.result())
    _assert_clean_report(second_task.result())
    assert calls_after_rebuilds == {memory.id: 2}
    assert graph_after_rebuilds == one_rebuild_graph
    assert processed_after == 1, "the pause outlived the overlapping rebuilds"
    for row_memory in (memory, waiting):
        assert _graph_row(temp_db, row_memory.id) == (True, 0, "completed")


async def test_rebuilds_of_different_memories_run_one_after_the_other(
    temp_db: HubDatabase,
) -> None:
    """A rebuild requested while another runs starts only after the running one releases.

    Until then it neither marks its memory pending nor extracts it.
    """
    storage = LocalMemoryManager(temp_db)
    first = storage.create_memory("The running rebuild covers this", PERSONAL_PROJECT_ID)
    second = storage.create_memory("The queued rebuild covers this", PERSONAL_PROJECT_ID)
    for memory in (first, second):
        storage.mark_graph_processed(memory.id)

    extraction = ScriptedExtraction(park=[first.id, second.id])
    first_rebuild = _rebuild_service(LocalMemoryManager(temp_db), extraction, [first])
    second_rebuild = _rebuild_service(LocalMemoryManager(temp_db), extraction, [second])

    first_task = asyncio.create_task(
        first_rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
    )
    second_task: asyncio.Task[dict[str, Any]] | None = None
    try:
        await asyncio.wait_for(extraction.started[first.id].wait(), timeout=_STEP_TIMEOUT)
        second_task = asyncio.create_task(
            second_rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
        )
        await _turn_loop()
        calls_while_first_runs = dict(extraction.calls)
        second_row_while_first_runs = _graph_row(temp_db, second.id)
        extraction.release[first.id].set()
        first_done, _ = await asyncio.wait({first_task}, timeout=_STEP_TIMEOUT)
        await asyncio.wait_for(extraction.started[second.id].wait(), timeout=_STEP_TIMEOUT)
        extraction.release[second.id].set()
        second_done, _ = await asyncio.wait({second_task}, timeout=_STEP_TIMEOUT)
    finally:
        await _settle_test_tasks(extraction)

    assert calls_while_first_runs == {first.id: 1}, (
        "the second rebuild extracted before the first released"
    )
    assert second_row_while_first_runs == (True, 0, "completed"), (
        "the second rebuild marked its memory pending before the first released"
    )
    assert second_task is not None
    assert first_done == {first_task}
    assert second_done == {second_task}
    _assert_clean_report(first_task.result())
    _assert_clean_report(second_task.result())
    assert extraction.calls == {first.id: 1, second.id: 1}
    assert extraction.overlaps == []
    for memory in (first, second):
        assert _graph_row(temp_db, memory.id) == (True, 0, "completed")


async def test_a_rebuild_cancelled_while_queued_leaves_the_lock_free_and_the_job_unpaused(
    temp_db: HubDatabase,
) -> None:
    """A rebuild cancelled while it waits for the running one leaves nothing held.

    It never extracts. After the running rebuild ends, the background pass
    extracts again and a later rebuild runs to completion.
    """
    storage = LocalMemoryManager(temp_db)
    running = storage.create_memory("The running rebuild covers this", PERSONAL_PROJECT_ID)
    queued = storage.create_memory("The cancelled rebuild covered this", PERSONAL_PROJECT_ID)
    waiting = storage.create_memory("A fresh write no rebuild covers", PERSONAL_PROJECT_ID)
    for memory in (running, queued):
        storage.mark_graph_processed(memory.id)
    storage.mark_pending_graph(waiting.id)

    extraction = GraphBackendExtraction(park=[running.id])
    running_rebuild = _rebuild_service(LocalMemoryManager(temp_db), extraction, [running])
    queued_rebuild = _rebuild_service(LocalMemoryManager(temp_db), extraction, [queued])
    later_rebuild = _rebuild_service(LocalMemoryManager(temp_db), extraction, [queued])
    lifecycle = _queue_lifecycle(LocalMemoryManager(temp_db), extraction)

    running_task = asyncio.create_task(
        running_rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
    )
    queued_task: asyncio.Task[dict[str, Any]] | None = None
    later_task: asyncio.Task[dict[str, Any]] | None = None
    try:
        await asyncio.wait_for(extraction.started[running.id].wait(), timeout=_STEP_TIMEOUT)
        queued_task = asyncio.create_task(
            queued_rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
        )
        await _turn_loop()
        calls_before_cancel = dict(extraction.calls)
        queued_task.cancel()
        queued_done, _ = await asyncio.wait({queued_task}, timeout=_STEP_TIMEOUT)
        queued_outcome = _rebuild_outcome(queued_task)
        processed_while_running = await asyncio.wait_for(
            lifecycle._process_pending_graph_memories(_QUEUE_CONFIG), timeout=_STEP_TIMEOUT
        )
        extraction.release_all()
        running_done, _ = await asyncio.wait({running_task}, timeout=_STEP_TIMEOUT)
        processed_after = await asyncio.wait_for(
            lifecycle._process_pending_graph_memories(_QUEUE_CONFIG), timeout=_STEP_TIMEOUT
        )
        later_task = asyncio.create_task(
            later_rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
        )
        later_done, _ = await asyncio.wait({later_task}, timeout=_STEP_TIMEOUT)
    finally:
        await _settle_test_tasks(extraction)

    assert calls_before_cancel == {running.id: 1}, (
        "the queued rebuild extracted before the running one released"
    )
    assert queued_done == {queued_task}
    assert queued_outcome == "cancelled"
    assert processed_while_running == 0, "the background pass extracted while a rebuild ran"
    assert running_done == {running_task}
    _assert_clean_report(running_task.result())
    assert processed_after == 1, "the cancelled rebuild left the background job paused"
    assert later_task is not None
    assert later_done == {later_task}, "the cancelled rebuild left the rebuild lock held"
    _assert_clean_report(later_task.result())
    assert extraction.overlaps == []
    for memory in (running, queued, waiting):
        assert _graph_row(temp_db, memory.id) == (True, 0, "completed")


class ClearableExtraction(ScriptedExtraction):
    """A scripted extraction whose graph clear is recorded and can be parked once."""

    def __init__(self, park: Iterable[str] = (), *, park_clear: bool = False) -> None:
        super().__init__(park=park)
        self.clears: list[str | None] = []
        self.clear_started = asyncio.Event()
        self.clear_release = asyncio.Event()
        if not park_clear:
            self.clear_release.set()

    async def clear_graph(self, project_id: str | None = None) -> dict[str, Any]:
        self.clears.append(project_id)
        self.clear_started.set()
        await self.clear_release.wait()
        return {"graph_cleared": True}

    def release_all(self) -> None:
        super().release_all()
        self.clear_release.set()


async def test_a_graph_clear_waits_for_the_background_extraction_in_flight(
    temp_db: HubDatabase,
) -> None:
    """A clear that starts while the background pass extracts a memory leaves that memory pending.

    Without the exclusion, the clear deletes the graph and requeues the row, then
    the in-flight extraction marks it completed over the requeue, so the row
    reports complete with no graph and the queue never restores it.
    """
    storage = LocalMemoryManager(temp_db)
    in_flight = storage.create_memory("The background pass is extracting this", PERSONAL_PROJECT_ID)
    storage.mark_pending_graph(in_flight.id)
    extraction = ClearableExtraction(park=[in_flight.id])
    lifecycle = _queue_lifecycle(storage, extraction)
    service = _rebuild_service(LocalMemoryManager(temp_db), extraction, [in_flight])

    queue_task = asyncio.create_task(lifecycle._process_pending_graph_memories(_QUEUE_CONFIG))
    clear_task: asyncio.Task[dict[str, Any]] | None = None
    try:
        await asyncio.wait_for(extraction.started[in_flight.id].wait(), timeout=_STEP_TIMEOUT)
        clear_task = asyncio.create_task(
            service.clear_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
        )
        await _turn_loop()
        clears_while_in_flight = list(extraction.clears)
        extraction.release[in_flight.id].set()
        done, _ = await asyncio.wait({queue_task, clear_task}, timeout=_STEP_TIMEOUT)
    finally:
        await _settle_test_tasks(extraction)

    assert clears_while_in_flight == [], (
        "the clear ran while the background extraction was in flight"
    )
    assert clear_task is not None
    assert done == {queue_task, clear_task}
    assert clear_task.result()["memories_marked_pending"] == 1
    assert _graph_row(temp_db, in_flight.id) == (False, 0, "pending")


async def test_a_graph_clear_waits_for_a_running_rebuild(temp_db: HubDatabase) -> None:
    """A clear queues behind a rebuild, so the rebuild's state write cannot land over the requeue."""
    storage = LocalMemoryManager(temp_db)
    memory = storage.create_memory("The rebuild is extracting this", PERSONAL_PROJECT_ID)
    extraction = ClearableExtraction(park=[memory.id])
    service = _rebuild_service(storage, extraction, [memory])

    rebuild_task = asyncio.create_task(
        service.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
    )
    clear_task: asyncio.Task[dict[str, Any]] | None = None
    try:
        await asyncio.wait_for(extraction.started[memory.id].wait(), timeout=_STEP_TIMEOUT)
        clear_task = asyncio.create_task(
            service.clear_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
        )
        await _turn_loop()
        clears_while_rebuilding = list(extraction.clears)
        extraction.release[memory.id].set()
        done, _ = await asyncio.wait({rebuild_task, clear_task}, timeout=_STEP_TIMEOUT)
    finally:
        await _settle_test_tasks(extraction)

    assert clears_while_rebuilding == [], "the clear ran while a rebuild worker was extracting"
    assert clear_task is not None
    assert done == {rebuild_task, clear_task}
    _assert_clean_report(rebuild_task.result())
    assert clear_task.result()["memories_marked_pending"] == 1
    assert _graph_row(temp_db, memory.id) == (False, 0, "pending")


async def test_a_cancelled_graph_clear_still_requeues_and_releases_the_exclusion(
    temp_db: HubDatabase,
) -> None:
    """A clear cancelled after its graph delete starts still requeues, then frees the lock and pause."""
    storage = LocalMemoryManager(temp_db)
    memory = storage.create_memory("Its graph is being cleared", PERSONAL_PROJECT_ID)
    storage.mark_graph_processed(memory.id)
    extraction = ClearableExtraction(park_clear=True)
    service = _rebuild_service(storage, extraction, [memory])
    lifecycle = _queue_lifecycle(storage, extraction)

    clear_task = asyncio.create_task(service.clear_knowledge_graph(project_id=PERSONAL_PROJECT_ID))
    try:
        await asyncio.wait_for(extraction.clear_started.wait(), timeout=_STEP_TIMEOUT)
        clear_task.cancel()
        await _turn_loop()
        extraction.clear_release.set()
        done, _ = await asyncio.wait({clear_task}, timeout=_STEP_TIMEOUT)
        row_after_cancel = _graph_row(temp_db, memory.id)
        processed_after = await asyncio.wait_for(
            lifecycle._process_pending_graph_memories(_QUEUE_CONFIG), timeout=_STEP_TIMEOUT
        )
        later = await asyncio.wait_for(
            service.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID), timeout=_STEP_TIMEOUT
        )
    finally:
        await _settle_test_tasks(extraction)

    assert done == {clear_task}
    assert clear_task.cancelled()
    assert row_after_cancel == (False, 0, "pending"), "the cancelled clear skipped its requeue"
    assert processed_after == 1, "the cancelled clear left the background job paused"
    assert (
        later["status_counts"]["success"] + later["status_counts"]["deterministic_failure"] == 1
    ), "the cancelled clear left the rebuild lock held"
