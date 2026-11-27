"""A knowledge-graph rebuild and the background extraction queue share one memory table."""

from __future__ import annotations

import asyncio
import logging
import threading
from collections.abc import Awaitable, Callable, Iterable, Iterator
from contextlib import contextmanager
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
from gobby.storage.memories_graph_ownership import reset_graph_ownership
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
def _fresh_graph_ownership() -> Iterator[None]:
    """Reset process-wide graph ownership around each test.

    Memory ids here are deterministic, so a hold or claim one test leaked would
    otherwise refuse or stall the next test's ownership of the same id.
    """
    reset_graph_ownership()
    yield
    reset_graph_ownership()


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


class QueueMemoryManager:
    """The memory manager surface the lifecycle queue pass reads, over real storage."""

    def __init__(self, storage: LocalMemoryManager, kg_service: ScriptedExtraction) -> None:
        self.storage = storage
        self.kg_service = kg_service

    async def run_db(self, func: Callable[..., _T], *args: Any, **kwargs: Any) -> _T:
        return func(*args, **kwargs)

    def get_pending_graph_memories(self, limit: int = 20) -> list[Memory]:
        return self.storage.get_pending_graph_memories(limit=limit)

    @contextmanager
    def claim_graph_memory(self, memory_id: str) -> Iterator[bool]:
        with self.storage.claim_graph_memory(memory_id) as claimed:
            yield claimed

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

    @contextmanager
    def claim_graph_memory(self, memory_id: str) -> Iterator[bool]:
        self.served.append("claim_graph_memory")
        with super().claim_graph_memory(memory_id) as claimed:
            yield claimed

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


async def test_queue_pass_during_rebuild_extracts_each_memory_once(temp_db: HubDatabase) -> None:
    """A queue pass that runs mid-rebuild leaves the rebuild's memories to the rebuild."""
    storage = LocalMemoryManager(temp_db)
    held_first = storage.create_memory("Rebuild holds this first memory", PERSONAL_PROJECT_ID)
    held_second = storage.create_memory("Rebuild holds this second memory", PERSONAL_PROJECT_ID)
    unheld = storage.create_memory("A fresh write waits for the queue", PERSONAL_PROJECT_ID)
    storage.mark_graph_processed(held_first.id)
    storage.mark_graph_processed(held_second.id)
    storage.mark_pending_graph(unheld.id)

    extraction = ScriptedExtraction(park=[held_first.id])
    rebuild = _rebuild_service(storage, extraction, [held_first, held_second])
    lifecycle = _queue_lifecycle(storage, extraction)

    rebuild_task = asyncio.create_task(
        rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
    )
    try:
        await asyncio.wait_for(extraction.started[held_first.id].wait(), timeout=_STEP_TIMEOUT)
        queue_processed = await asyncio.wait_for(
            lifecycle._process_pending_graph_memories(_QUEUE_CONFIG), timeout=_STEP_TIMEOUT
        )
        extraction.release_all()
        report = await asyncio.wait_for(rebuild_task, timeout=_STEP_TIMEOUT)
    finally:
        await _settle_test_tasks(extraction)

    assert extraction.calls == {held_first.id: 1, held_second.id: 1, unheld.id: 1}
    assert extraction.overlaps == []
    assert queue_processed == 1
    assert report["success"] is True
    assert report["memories_processed"] == 2
    assert report["memories_marked_pending"] == 2
    assert report["memories_marked_processed"] == 2
    assert report["status_counts"] == _status_counts(success=2)
    assert report["errors"] == 0
    assert report["failed_memories"] == []
    for memory in (held_first, held_second, unheld):
        assert _graph_row(temp_db, memory.id) == (True, 0, "completed")


async def test_rebuild_after_queue_selection_keeps_its_memories(temp_db: HubDatabase) -> None:
    """A rebuild that starts after a queue pass chose its batch still owns its memories."""
    storage = LocalMemoryManager(temp_db)
    queue_first = storage.create_memory("The queue is extracting this one", PERSONAL_PROJECT_ID)
    rebuilt = storage.create_memory("A rebuild takes this one mid-pass", PERSONAL_PROJECT_ID)
    storage.mark_pending_graph(queue_first.id)
    storage.mark_pending_graph(rebuilt.id)

    extraction = ScriptedExtraction(park=[queue_first.id])
    rebuild = _rebuild_service(storage, extraction, [rebuilt])
    lifecycle = _queue_lifecycle(storage, extraction)

    queue_task = asyncio.create_task(lifecycle._process_pending_graph_memories(_QUEUE_CONFIG))
    try:
        await asyncio.wait_for(extraction.started[queue_first.id].wait(), timeout=_STEP_TIMEOUT)
        report = await asyncio.wait_for(
            rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID),
            timeout=_STEP_TIMEOUT,
        )
    finally:
        extraction.release_all()
    queue_processed = await asyncio.wait_for(queue_task, timeout=_STEP_TIMEOUT)

    assert extraction.calls == {queue_first.id: 1, rebuilt.id: 1}
    assert extraction.overlaps == []
    assert queue_processed == 1
    assert report["memories_processed"] == 1
    assert report["memories_marked_processed"] == 1
    assert report["status_counts"] == _status_counts(success=1)
    assert report["failed_memories"] == []
    for memory in (queue_first, rebuilt):
        assert _graph_row(temp_db, memory.id) == (True, 0, "completed")


async def test_rebuild_waits_for_the_queue_extraction_already_in_flight(
    temp_db: HubDatabase,
) -> None:
    """A rebuild never extracts a memory while the queue's extraction of it is in flight.

    The queue started first, so it finishes its own extraction; the rebuild then
    extracts the memory again and its result is the one the row and report keep.
    """
    storage = LocalMemoryManager(temp_db)
    in_flight = storage.create_memory("The queue is mid-extraction here", PERSONAL_PROJECT_ID)
    unheld = storage.create_memory("Only the queue wants this one", PERSONAL_PROJECT_ID)
    storage.mark_pending_graph(in_flight.id)
    storage.mark_pending_graph(unheld.id)

    extraction = ScriptedExtraction(
        park=[in_flight.id], repeat_status=KnowledgeGraphStatus.NOOP_NO_ENTITIES
    )
    rebuild = _rebuild_service(storage, extraction, [in_flight])
    lifecycle = _queue_lifecycle(storage, extraction)

    queue_task = asyncio.create_task(lifecycle._process_pending_graph_memories(_QUEUE_CONFIG))
    rebuild_task: asyncio.Task[dict[str, Any]] | None = None
    try:
        await asyncio.wait_for(extraction.started[in_flight.id].wait(), timeout=_STEP_TIMEOUT)
        rebuild_task = asyncio.create_task(
            rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
        )
        await _turn_loop()
        calls_while_queue_in_flight = dict(extraction.calls)
    finally:
        extraction.release_all()
    queue_processed = await asyncio.wait_for(queue_task, timeout=_STEP_TIMEOUT)
    assert rebuild_task is not None
    report = await asyncio.wait_for(rebuild_task, timeout=_STEP_TIMEOUT)

    assert calls_while_queue_in_flight == {in_flight.id: 1}
    assert extraction.overlaps == []
    assert extraction.calls == {in_flight.id: 2, unheld.id: 1}
    assert queue_processed == 2
    assert report["memories_marked_processed"] == 1
    assert report["status_counts"] == _status_counts(noop_no_entities=1)
    assert report["failed_memories"] == []
    for memory in (in_flight, unheld):
        assert _graph_row(temp_db, memory.id) == (True, 0, "completed")


async def test_queue_pass_after_a_service_swap_leaves_the_rebuild_its_memories(
    temp_db: HubDatabase,
) -> None:
    """A rebuild's hold outlives a memory-services swap that gives the queue new storage."""
    old_storage = LocalMemoryManager(temp_db)
    held = old_storage.create_memory(
        "A rebuild on the old services holds this", PERSONAL_PROJECT_ID
    )
    old_storage.mark_graph_processed(held.id)

    extraction = ScriptedExtraction(park=[held.id])
    rebuild = _rebuild_service(old_storage, extraction, [held])
    services: dict[str, object] = {
        "memory_services": _memory_services(QueueMemoryManager(old_storage, extraction))
    }
    lifecycle = _lifecycle_over(services)

    rebuild_task = asyncio.create_task(
        rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
    )
    try:
        await asyncio.wait_for(extraction.started[held.id].wait(), timeout=_STEP_TIMEOUT)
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

    assert calls_during_rebuild == {held.id: 1}
    assert extraction.overlaps == []
    assert queue_processed == 0
    assert report["memories_marked_processed"] == 1
    assert report["status_counts"] == _status_counts(success=1)
    assert report["failed_memories"] == []
    assert _graph_row(temp_db, held.id) == (True, 0, "completed")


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


async def test_cancelling_a_rebuild_stops_its_workers_before_releasing_its_memories(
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


async def test_a_raising_rebuild_worker_cancels_its_siblings_and_releases_the_memories(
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


async def test_a_second_rebuild_waits_for_the_first_rebuilds_memory(temp_db: HubDatabase) -> None:
    """Two rebuilds of one memory extract it one after the other, never at once."""
    first_storage = LocalMemoryManager(temp_db)
    shared = first_storage.create_memory("Two rebuilds both want this", PERSONAL_PROJECT_ID)
    first_storage.mark_graph_processed(shared.id)

    extraction = ScriptedExtraction(
        park=[shared.id], repeat_status=KnowledgeGraphStatus.NOOP_NO_ENTITIES
    )
    first_rebuild = _rebuild_service(first_storage, extraction, [shared])
    second_rebuild = _rebuild_service(LocalMemoryManager(temp_db), extraction, [shared])

    first_task = asyncio.create_task(
        first_rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
    )
    second_task: asyncio.Task[dict[str, Any]] | None = None
    try:
        await asyncio.wait_for(extraction.started[shared.id].wait(), timeout=_STEP_TIMEOUT)
        second_task = asyncio.create_task(
            second_rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
        )
        await _turn_loop()
        calls_while_first_in_flight = dict(extraction.calls)
        extraction.release_all()
        first_report = await asyncio.wait_for(first_task, timeout=_STEP_TIMEOUT)
        second_report = await asyncio.wait_for(second_task, timeout=_STEP_TIMEOUT)
    finally:
        await _settle_test_tasks(extraction)

    assert calls_while_first_in_flight == {shared.id: 1}
    assert extraction.overlaps == []
    assert extraction.calls == {shared.id: 2}
    assert first_report["status_counts"] == _status_counts(success=1)
    assert second_report["status_counts"] == _status_counts(noop_no_entities=1)
    assert second_report["failed_memories"] == []
    assert _graph_row(temp_db, shared.id) == (True, 0, "completed")


async def test_a_cancelled_queue_state_write_lands_before_a_rebuild_takes_the_memory(
    temp_db: HubDatabase,
) -> None:
    """The queue keeps its claim until its submitted state write lands, even when cancelled.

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
    """A rebuild cancelled while marking pending holds the memory until that write lands."""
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


async def test_cancelling_a_queue_extraction_releases_its_claim_to_a_waiting_rebuild(
    temp_db: HubDatabase,
) -> None:
    """A rebuild on newer services waits on the queue's claim and proceeds once it is cancelled."""
    queue_storage = LocalMemoryManager(temp_db)
    claimed = queue_storage.create_memory(
        "The queue on old services claimed this", PERSONAL_PROJECT_ID
    )
    queue_storage.mark_pending_graph(claimed.id)

    extraction = ScriptedExtraction(
        park=[claimed.id], repeat_status=KnowledgeGraphStatus.NOOP_NO_ENTITIES
    )
    lifecycle = _queue_lifecycle(queue_storage, extraction)
    rebuild = _rebuild_service(LocalMemoryManager(temp_db), extraction, [claimed])

    queue_task = asyncio.create_task(lifecycle._process_pending_graph_memories(_QUEUE_CONFIG))
    rebuild_task: asyncio.Task[dict[str, Any]] | None = None
    try:
        await asyncio.wait_for(extraction.started[claimed.id].wait(), timeout=_STEP_TIMEOUT)
        rebuild_task = asyncio.create_task(
            rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
        )
        await _turn_loop()
        calls_while_claimed = dict(extraction.calls)
        queue_task.cancel()
        queue_done, _ = await asyncio.wait({queue_task}, timeout=_STEP_TIMEOUT)
        report = await asyncio.wait_for(rebuild_task, timeout=_STEP_TIMEOUT)
    finally:
        await _settle_test_tasks(extraction)

    assert calls_while_claimed == {claimed.id: 1}
    assert extraction.overlaps == []
    assert queue_done == {queue_task}
    assert queue_task.cancelled()
    assert extraction.cancelled == [claimed.id]
    assert extraction.calls == {claimed.id: 2}
    assert report["status_counts"] == _status_counts(noop_no_entities=1)
    assert report["failed_memories"] == []
    assert _graph_row(temp_db, claimed.id) == (True, 0, "completed")


async def test_a_raising_queue_extraction_releases_its_claim_to_a_waiting_rebuild(
    temp_db: HubDatabase,
) -> None:
    """A rebuild on newer services waits on the queue's claim until the extraction raises.

    The queue records the failure and returns; its claim is released on that
    exception path, so the waiting rebuild extracts the memory and nothing is
    left owning it afterwards.
    """
    queue_storage = LocalMemoryManager(temp_db)
    claimed = queue_storage.create_memory(
        "The queue on old services claimed this and its extraction raises", PERSONAL_PROJECT_ID
    )
    queue_storage.mark_pending_graph(claimed.id)

    extraction = ScriptedExtraction(
        park=[claimed.id],
        repeat_status=KnowledgeGraphStatus.NOOP_NO_ENTITIES,
        raise_on=[claimed.id],
    )
    lifecycle = _queue_lifecycle(queue_storage, extraction)
    rebuild = _rebuild_service(LocalMemoryManager(temp_db), extraction, [claimed])

    queue_task = asyncio.create_task(lifecycle._process_pending_graph_memories(_QUEUE_CONFIG))
    rebuild_task: asyncio.Task[dict[str, Any]] | None = None
    try:
        await asyncio.wait_for(extraction.started[claimed.id].wait(), timeout=_STEP_TIMEOUT)
        rebuild_task = asyncio.create_task(
            rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
        )
        await _turn_loop()
        calls_while_claimed = dict(extraction.calls)
        extraction.release[claimed.id].set()
        queue_done, _ = await asyncio.wait({queue_task}, timeout=_STEP_TIMEOUT)
        rebuild_done, _ = await asyncio.wait({rebuild_task}, timeout=_STEP_TIMEOUT)
    finally:
        await _settle_test_tasks(extraction)

    assert calls_while_claimed == {claimed.id: 1}
    assert extraction.overlaps == []
    assert queue_done == {queue_task}, "the queue pass did not return after its extraction raised"
    assert queue_task.exception() is None
    assert queue_task.result() == 0
    assert rebuild_task is not None
    assert rebuild_done == {rebuild_task}, "the rebuild was still waiting on the queue's claim"
    report = rebuild_task.result()
    assert extraction.calls == {claimed.id: 2}
    assert report["status_counts"] == _status_counts(noop_no_entities=1)
    assert report["failed_memories"] == []
    assert _graph_row(temp_db, claimed.id) == (True, 0, "completed")
    with LocalMemoryManager(temp_db).claim_graph_memory(claimed.id) as claimed_afterwards:
        assert claimed_afterwards is True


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
    """Rebuilds nest: the first one ending leaves the pause in place while the second runs."""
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
    second_task = asyncio.create_task(
        second_rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
    )
    try:
        for memory in (first, second):
            await asyncio.wait_for(extraction.started[memory.id].wait(), timeout=_STEP_TIMEOUT)
        extraction.release[first.id].set()
        first_done, _ = await asyncio.wait({first_task}, timeout=_STEP_TIMEOUT)
        first_outcome = _rebuild_outcome(first_task)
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
