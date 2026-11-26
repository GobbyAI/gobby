"""A knowledge-graph rebuild and the background extraction queue share one memory table."""

from __future__ import annotations

import asyncio
from collections.abc import Callable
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


class ScriptedExtraction:
    """Answer each memory's extraction once, the way a pinned provider page does.

    The first call overall parks until released so another pass can run while the
    rebuild is mid-flight. A repeat call for a memory finds its page already spent
    and answers with a deterministic failure.
    """

    def __init__(self) -> None:
        self.calls: dict[str, int] = {}
        self.first_started = asyncio.Event()
        self.release_first = asyncio.Event()
        self._parked = False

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
        self.calls[memory_id] = self.calls.get(memory_id, 0) + 1
        attempt = self.calls[memory_id]
        if not self._parked:
            self._parked = True
            self.first_started.set()
            await self.release_first.wait()
        if attempt == 1:
            return KnowledgeGraphResult(KnowledgeGraphStatus.SUCCESS)
        return KnowledgeGraphResult(
            KnowledgeGraphStatus.DETERMINISTIC_FAILURE,
            errors=[f"no scripted page left for {memory_id}"],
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


def _graph_row(db: HubDatabase, memory_id: str) -> tuple[bool, int, str]:
    row = db.fetchone(
        "SELECT graph_processed, graph_attempts, graph_status FROM memories WHERE id = %s",
        (memory_id,),
    )
    assert row is not None
    return (row["graph_processed"], row["graph_attempts"], row["graph_status"])


async def test_queue_pass_during_rebuild_extracts_each_memory_once(temp_db: HubDatabase) -> None:
    """A queue pass that runs mid-rebuild leaves the rebuild's memories to the rebuild."""
    storage = LocalMemoryManager(temp_db)
    held_first = storage.create_memory("Rebuild holds this first memory", PERSONAL_PROJECT_ID)
    held_second = storage.create_memory("Rebuild holds this second memory", PERSONAL_PROJECT_ID)
    unheld = storage.create_memory("A fresh write waits for the queue", PERSONAL_PROJECT_ID)
    storage.mark_graph_processed(held_first.id)
    storage.mark_graph_processed(held_second.id)
    storage.mark_pending_graph(unheld.id)

    extraction = ScriptedExtraction()

    async def run_db(func: Callable[..., _T], *args: Any, **kwargs: Any) -> _T:
        return func(*args, **kwargs)

    async def fetch_held(project_id: str) -> list[Memory]:
        assert project_id == PERSONAL_PROJECT_ID
        return [held_first, held_second]

    rebuild = KnowledgeGraphRebuildService(
        storage_provider=lambda: storage,
        kg_service_provider=lambda: cast("KnowledgeGraphService", extraction),
        falkor_client_provider=lambda: None,
        run_db=run_db,
        list_memories=lambda *_args: [held_first, held_second],
        fetch_all_project_memories=fetch_held,
        mark_graph_processed=storage.mark_graph_processed,
        record_graph_failure=storage.record_graph_failure,
        max_rebuild_concurrency=1,
        max_deterministic_attempts=3,
    )
    queue_config = KnowledgeGraphQueueConfig(batch_size=20, max_deterministic_attempts=3)
    with patch("gobby.sessions.lifecycle.SessionManager"):
        lifecycle = SessionLifecycleManager(
            MagicMock(),
            static_session_capture(
                SessionLifecycleConfig(),
                kg_queue=queue_config,
                services={
                    "memory_services": SimpleNamespace(
                        memory_manager=QueueMemoryManager(storage, extraction)
                    )
                },
            ),
        )

    rebuild_task = asyncio.create_task(
        rebuild.rebuild_knowledge_graph(project_id=PERSONAL_PROJECT_ID)
    )
    await asyncio.wait_for(extraction.first_started.wait(), timeout=_STEP_TIMEOUT)
    try:
        queue_processed = await asyncio.wait_for(
            lifecycle._process_pending_graph_memories(queue_config), timeout=_STEP_TIMEOUT
        )
    finally:
        extraction.release_first.set()
    report = await asyncio.wait_for(rebuild_task, timeout=_STEP_TIMEOUT)

    assert extraction.calls == {held_first.id: 1, held_second.id: 1, unheld.id: 1}
    assert queue_processed == 1
    assert report["success"] is True
    assert report["memories_processed"] == 2
    assert report["memories_marked_pending"] == 2
    assert report["memories_marked_processed"] == 2
    assert report["status_counts"] == {
        KnowledgeGraphStatus.SUCCESS.value: 2,
        KnowledgeGraphStatus.NOOP_NO_ENTITIES.value: 0,
        KnowledgeGraphStatus.PARTIAL_FAILURE.value: 0,
        KnowledgeGraphStatus.RETRYABLE_FAILURE.value: 0,
        KnowledgeGraphStatus.DETERMINISTIC_FAILURE.value: 0,
    }
    assert report["errors"] == 0
    assert report["failed_memories"] == []
    for memory in (held_first, held_second, unheld):
        assert _graph_row(temp_db, memory.id) == (True, 0, "completed")
