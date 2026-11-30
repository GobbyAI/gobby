"""Knowledge graph rebuild and read orchestration."""

from __future__ import annotations

import asyncio
import logging
from collections.abc import AsyncIterator, Awaitable, Callable, Iterator
from contextlib import asynccontextmanager, contextmanager
from typing import TYPE_CHECKING, Any

from gobby.llm.base import LLMProviderCancellation
from gobby.memory.services.knowledge_graph.models import (
    KnowledgeGraphResult,
    KnowledgeGraphStatus,
)
from gobby.storage.memories import Memory
from gobby.storage.memories_scope import ALL_MEMORIES, MemoryScope

if TYPE_CHECKING:
    from gobby.memory.falkor_client import FalkorClient
    from gobby.memory.services.knowledge_graph.service import KnowledgeGraphService
    from gobby.storage.memories import LocalMemoryManager

logger = logging.getLogger(__name__)

MAX_REINDEX_LIMIT = 100_000
DEFAULT_GRAPH_LIMIT = 500
DEFAULT_RELATIONSHIP_LIMIT = 2000


# Rebuilds run one at a time: every caller (the HTTP route, the MCP tool and the
# index rebuild) queues on this lock at the shared entry. Rebuilds run only in
# the daemon process, on its event loop, and a memory-services swap builds a new
# rebuild service, so the lock is kept per process rather than per service
# instance. It is not re-entrant: no call path enters a rebuild from inside one.
_rebuild_lock = asyncio.Lock()
# While a rebuild runs, the background graph job extracts nothing. The pause is
# kept per process for the same reason, and every read and write happens on the
# event loop thread.
_running_rebuilds = 0
# One event per background extraction in flight, set once its state write lands.
_background_extractions: set[asyncio.Event] = set()


@contextmanager
def background_graph_extraction() -> Iterator[bool]:
    """Mark one background extraction in flight; yields False while a rebuild runs.

    A rebuild that starts meanwhile waits for the block to exit before its
    workers start, so the block spans the pending re-read, the extraction and
    its state write.
    """
    if _running_rebuilds:
        yield False
        return
    done = asyncio.Event()
    _background_extractions.add(done)
    try:
        yield True
    finally:
        _background_extractions.discard(done)
        done.set()


@asynccontextmanager
async def _pause_background_graph_job() -> AsyncIterator[None]:
    """Pause the background graph job for the block, after its in-flight extraction ends.

    The job resumes when the block exits, on every exit path.
    """
    global _running_rebuilds
    _running_rebuilds += 1
    try:
        for done in list(_background_extractions):
            await done.wait()
        yield
    finally:
        _running_rebuilds -= 1


async def finish_before_release[T](write: Awaitable[T]) -> T:
    """Await a graph state write, letting it land even when its awaiter is cancelled.

    A write submitted to a DB thread keeps running when its awaiter is
    cancelled. A rebuild must not lift the pause, and a background extraction
    must not leave flight, until that write lands, or it could overwrite the
    state the other side's extraction leaves. So on cancellation this waits for
    the write to finish, then re-raises the cancellation.
    """
    task = asyncio.ensure_future(write)
    try:
        return await asyncio.shield(task)
    except asyncio.CancelledError:
        while not task.done():
            try:
                await asyncio.wait({task})
            except asyncio.CancelledError:
                continue
        if not task.cancelled() and task.exception() is not None:
            logger.warning(
                "Knowledge-graph state write failed after its awaiter was cancelled: %s",
                task.exception(),
            )
        raise


def reset_graph_rebuild_pause() -> None:
    """Forget every running rebuild and background graph extraction. For test isolation only.

    The rebuild lock is replaced with a free one, since a lock that waited on
    one test's event loop cannot be waited on from another's.
    """
    global _rebuild_lock, _running_rebuilds
    _rebuild_lock = asyncio.Lock()
    _running_rebuilds = 0
    _background_extractions.clear()


class KnowledgeGraphRebuildService:
    """Coordinate knowledge graph clearing, counting, reading, and rebuilds."""

    def __init__(
        self,
        *,
        storage_provider: Callable[[], LocalMemoryManager],
        kg_service_provider: Callable[[], KnowledgeGraphService | None],
        falkor_client_provider: Callable[[], FalkorClient | None],
        run_db: Callable[..., Awaitable[Any]],
        list_memories: Callable[..., list[Memory]],
        fetch_all_project_memories: Callable[[str], Awaitable[list[Memory]]],
        mark_graph_processed: Callable[[str], None],
        record_graph_failure: Callable[..., str],
        max_rebuild_concurrency: int = 2,
        max_deterministic_attempts: int = 3,
    ) -> None:
        if max_rebuild_concurrency < 1:
            raise ValueError("max_rebuild_concurrency must be >= 1")
        if max_deterministic_attempts < 1:
            raise ValueError("max_deterministic_attempts must be >= 1")
        self._storage_provider = storage_provider
        self._kg_service_provider = kg_service_provider
        self._falkor_client_provider = falkor_client_provider
        self._run_db = run_db
        self._list_memories = list_memories
        self._fetch_all_project_memories = fetch_all_project_memories
        self._mark_graph_processed = mark_graph_processed
        self._record_graph_failure = record_graph_failure
        self._max_rebuild_concurrency = max_rebuild_concurrency
        self._max_deterministic_attempts = max_deterministic_attempts

    @property
    def storage(self) -> LocalMemoryManager:
        return self._storage_provider()

    async def clear_knowledge_graph(self, project_id: str | None = None) -> dict[str, Any]:
        """Clear the FalkorDB graph projection and requeue affected memories."""
        kg_service = self._kg_service_provider()
        if not kg_service:
            return {"success": False, "error": "KnowledgeGraphService not initialized"}
        cleared, pending = await self._clear_under_exclusion(kg_service, project_id)
        return {"success": True, "memories_marked_pending": pending, **cleared}

    async def clear_graph_projection(self, project_id: str | None = None) -> dict[str, Any] | None:
        """Clear and requeue as ``clear_knowledge_graph`` does; return the graph clear's counts.

        The index wipe reports these counts. None when no graph service is initialized.
        """
        kg_service = self._kg_service_provider()
        if not kg_service:
            return None
        cleared, _pending = await self._clear_under_exclusion(kg_service, project_id)
        return cleared

    async def _clear_under_exclusion(
        self, kg_service: KnowledgeGraphService, project_id: str | None
    ) -> tuple[dict[str, Any], int]:
        # A clear excludes rebuilds and the background job's extractions like a
        # rebuild does, so no extraction in flight marks a memory processed over
        # the requeue. The clear and the requeue run as one shielded unit: a
        # cancelled clear still requeues before the exclusion is released.
        async with _rebuild_lock, _pause_background_graph_job():
            return await finish_before_release(self._clear_and_requeue(kg_service, project_id))

    async def _clear_and_requeue(
        self, kg_service: KnowledgeGraphService, project_id: str | None
    ) -> tuple[dict[str, Any], int]:
        cleared = await kg_service.clear_graph(project_id=project_id)
        # The project clear deletes Memory nodes by their owning project_id, so the
        # requeue uses the owner scope rather than the project's visible memories.
        scope = ALL_MEMORIES if project_id is None else MemoryScope.owner(project_id)
        pending = await self._run_db(self.storage.mark_pending_graphs, scope)
        return cleared, pending

    async def get_knowledge_graph_counts(
        self,
        project_id: str | None = None,
    ) -> dict[str, Any]:
        """Return actual FalkorDB knowledge-graph counts."""
        kg_service = self._kg_service_provider()
        if kg_service:
            return await kg_service.get_graph_counts(project_id=project_id)
        falkor_client = self._falkor_client_provider()
        if falkor_client:
            return await falkor_client.get_graph_counts(project_id=project_id)
        return {"success": False, "error": "FalkorDB not configured"}

    async def rebuild_knowledge_graph(
        self,
        project_id: str | None = None,
        limit: int = MAX_REINDEX_LIMIT,
        progress_callback: Callable[[dict[str, Any]], Awaitable[None] | None] | None = None,
    ) -> dict[str, Any]:
        """Rebuild the FalkorDB knowledge-graph projection from stored memories."""
        kg_service = self._kg_service_provider()
        if not kg_service:
            return {"success": False, "error": "KnowledgeGraphService not initialized"}

        # A rebuild requested while another runs waits here and reads its
        # memories only once that one ends; one cancelled while waiting holds
        # nothing. The pause takes effect once the lock is held and lasts through
        # the last extraction and its state write. The memory read and the
        # workers wait for the background job's in-flight extraction, so no
        # memory is extracted by both at once.
        async with _rebuild_lock, _pause_background_graph_job():
            if project_id:
                all_memories = (await self._fetch_all_project_memories(project_id))[:limit]
            else:
                all_memories = await self._run_db(self._list_memories, None, None, limit)
            return await self._rebuild_memories(
                kg_service, all_memories, project_id, progress_callback
            )

    async def _rebuild_memories(
        self,
        kg_service: KnowledgeGraphService,
        all_memories: list[Memory],
        project_id: str | None,
        progress_callback: Callable[[dict[str, Any]], Awaitable[None] | None] | None,
    ) -> dict[str, Any]:
        """Mark the memories pending, extract each one, and report the outcome."""
        memories_marked_pending = 0
        for memory in all_memories:
            await finish_before_release(self._run_db(self.storage.mark_pending_graph, memory.id))
            memories_marked_pending += 1

        status_counts = {status.value: 0 for status in KnowledgeGraphStatus}
        errors = 0
        processed = 0
        failed_memories: list[dict[str, Any]] = []

        kg_worker_count = min(self._max_rebuild_concurrency, len(all_memories))
        kg_done = 0
        kg_done_lock = asyncio.Lock()

        async def _emit_progress() -> None:
            if progress_callback is None:
                return
            progress = {
                "project_id": project_id,
                "memories_total": len(all_memories),
                "memories_completed": kg_done,
                "memories_marked_processed": processed,
                "memories_marked_pending": memories_marked_pending,
                "status_counts": dict(status_counts),
                "errors": errors,
                "failed_memories": list(failed_memories),
            }
            maybe_awaitable = progress_callback(progress)
            if maybe_awaitable is not None:
                await maybe_awaitable

        async def _rebuild_kg(mem: Memory) -> KnowledgeGraphResult:
            nonlocal errors, kg_done, processed
            try:
                result = await kg_service.add_to_graph(
                    mem.content,
                    memory_id=mem.id,
                    project_id=mem.project_id,
                    is_global=mem.is_global,
                )
            except LLMProviderCancellation as e:
                logger.info("KG extraction cancelled for memory %s: %s", mem.id, e)
                result = KnowledgeGraphResult(
                    KnowledgeGraphStatus.RETRYABLE_FAILURE,
                    errors=[str(e) or e.__class__.__name__],
                )
            async with kg_done_lock:
                status_counts[result.status.value] += 1
                kg_done += 1
                if result.status in (
                    KnowledgeGraphStatus.SUCCESS,
                    KnowledgeGraphStatus.NOOP_NO_ENTITIES,
                ):
                    await finish_before_release(self._run_db(self._mark_graph_processed, mem.id))
                    processed += 1
                else:
                    failure_errors = list(result.errors)
                    try:
                        await finish_before_release(
                            self._run_db(
                                self._record_graph_failure,
                                mem.id,
                                deterministic=(
                                    result.status == KnowledgeGraphStatus.DETERMINISTIC_FAILURE
                                ),
                                max_attempts=self._max_deterministic_attempts,
                            )
                        )
                    except Exception as state_error:
                        logger.warning(
                            "Failed to persist KG retry state for memory %s: %s",
                            mem.id,
                            state_error,
                        )
                        failure_errors.append(f"Failed to persist graph retry state: {state_error}")
                    errors += 1
                    failed_memories.append(
                        {
                            "memory_id": mem.id,
                            "project_id": mem.project_id,
                            "status": result.status.value,
                            "errors": failure_errors,
                        }
                    )
                await _emit_progress()
                if kg_done % 50 == 0 or kg_done == len(all_memories):
                    logger.info("KG extraction progress: %s/%s", kg_done, len(all_memories))
            return result

        await _emit_progress()
        remaining = iter(all_memories)

        async def _worker() -> None:
            for memory in remaining:
                await _rebuild_kg(memory)

        # The task group ends only when every worker has: a cancelled rebuild or
        # one worker's error cancels the others and waits for them, so no worker
        # still extracts once the pause lifts.
        try:
            async with asyncio.TaskGroup() as workers:
                for _ in range(kg_worker_count):
                    workers.create_task(_worker())
        except ExceptionGroup as failed:
            raise failed.exceptions[0] from failed

        logger.info(
            "KG rebuild complete for %s: %s",
            f"project {project_id}" if project_id else "all projects",
            status_counts,
        )
        return {
            "success": True,
            "memories_processed": len(all_memories),
            "memories_marked_pending": memories_marked_pending,
            "memories_marked_processed": processed,
            "status_counts": status_counts,
            "memories_extracted": status_counts[KnowledgeGraphStatus.SUCCESS.value],
            "noop_no_entities": status_counts[KnowledgeGraphStatus.NOOP_NO_ENTITIES.value],
            "errors": errors,
            "failed_memories": failed_memories,
        }

    async def get_entity_graph(
        self,
        limit: int = DEFAULT_GRAPH_LIMIT,
        relationship_limit: int = DEFAULT_RELATIONSHIP_LIMIT,
        project_id: str | None = None,
    ) -> dict[str, Any] | None:
        """Get the FalkorDB entity graph for visualization."""
        kg_service = self._kg_service_provider()
        if kg_service:
            return await kg_service.get_entity_graph(
                limit=limit,
                relationship_limit=relationship_limit,
                project_id=project_id,
            )
        falkor_client = self._falkor_client_provider()
        if falkor_client:
            try:
                return await falkor_client.get_entity_graph(
                    limit=limit,
                    relationship_limit=relationship_limit,
                    project_id=project_id,
                )
            except Exception as e:
                logger.warning("FalkorDB query failed: %s", e)
                return None
        return None

    async def get_entity_neighbors(
        self,
        entity_key: str,
        project_id: str | None = None,
    ) -> dict[str, Any] | None:
        """Get neighbors for a single FalkorDB entity."""
        kg_service = self._kg_service_provider()
        if kg_service:
            return await kg_service.get_entity_neighbors(
                entity_key,
                project_id=project_id,
            )
        falkor_client = self._falkor_client_provider()
        if falkor_client:
            try:
                return await falkor_client.get_entity_neighbors(
                    entity_key,
                    project_id=project_id,
                )
            except Exception as e:
                logger.warning("FalkorDB query failed: %s", e)
                return None
        return None
