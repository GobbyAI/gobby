"""A knowledge-graph rebuild and the background extraction queue share one memory table."""

from __future__ import annotations

import asyncio
from collections.abc import Callable, Iterable, Iterator
from contextlib import contextmanager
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
from gobby.sessions.lifecycle import SessionLifecycleManager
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


class ScriptedExtraction:
    """Answer each memory's extraction once, the way a pinned provider page does.

    The first call for a parked memory waits until released, so another pass can
    run while that call is in flight. A repeat call for a memory finds its page
    already spent and answers with ``repeat_status``. Two calls for one memory in
    flight at once are recorded as an overlap.
    """

    def __init__(
        self,
        park: Iterable[str] = (),
        repeat_status: KnowledgeGraphStatus = KnowledgeGraphStatus.DETERMINISTIC_FAILURE,
    ) -> None:
        self.calls: dict[str, int] = {}
        self.overlaps: list[str] = []
        self.started = {memory_id: asyncio.Event() for memory_id in park}
        self.release = {memory_id: asyncio.Event() for memory_id in self.started}
        self._repeat_status = repeat_status
        self._in_flight: set[str] = set()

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
        if memory_id in self._in_flight:
            self.overlaps.append(memory_id)
        self._in_flight.add(memory_id)
        try:
            self.calls[memory_id] = self.calls.get(memory_id, 0) + 1
            attempt = self.calls[memory_id]
            if attempt == 1 and memory_id in self.started:
                self.started[memory_id].set()
                await self.release[memory_id].wait()
        finally:
            self._in_flight.discard(memory_id)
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


def _rebuild_service(
    storage: LocalMemoryManager, extraction: ScriptedExtraction, memories: list[Memory]
) -> KnowledgeGraphRebuildService:
    async def run_db(func: Callable[..., _T], *args: Any, **kwargs: Any) -> _T:
        return func(*args, **kwargs)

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
        max_rebuild_concurrency=1,
        max_deterministic_attempts=3,
    )


def _queue_lifecycle(
    storage: LocalMemoryManager, extraction: ScriptedExtraction
) -> SessionLifecycleManager:
    with patch("gobby.sessions.lifecycle.SessionManager"):
        return SessionLifecycleManager(
            MagicMock(),
            static_session_capture(
                SessionLifecycleConfig(),
                kg_queue=_QUEUE_CONFIG,
                services={
                    "memory_services": SimpleNamespace(
                        memory_manager=QueueMemoryManager(storage, extraction)
                    )
                },
            ),
        )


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
    await asyncio.wait_for(extraction.started[held_first.id].wait(), timeout=_STEP_TIMEOUT)
    try:
        queue_processed = await asyncio.wait_for(
            lifecycle._process_pending_graph_memories(_QUEUE_CONFIG), timeout=_STEP_TIMEOUT
        )
    finally:
        extraction.release_all()
    report = await asyncio.wait_for(rebuild_task, timeout=_STEP_TIMEOUT)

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
