"""
Session lifecycle manager.

Handles background jobs for:
- Expiring stale sessions
- Processing transcripts for expired sessions
"""

import asyncio
import inspect
import logging
import tempfile
import time
from collections.abc import Awaitable, Callable
from pathlib import Path
from typing import Any, TypeVar, cast

import psycopg

from gobby.config.app import DaemonConfig
from gobby.config.features import KnowledgeGraphQueueConfig
from gobby.config.persistence import MemoryDreamConfig
from gobby.config.runtime import RuntimeActiveBundle
from gobby.config.sessions import SessionLifecycleConfig
from gobby.memory.services.knowledge_graph.rebuild import (
    background_graph_extraction,
    finish_before_release,
)
from gobby.sessions.handoff_shutdown import HANDOFF_IN_FLIGHT_MINUTES
from gobby.sessions.transcript_processing import TranscriptProcessingMixin
from gobby.storage.codex_thread_hosts import prune_thread_hosts
from gobby.storage.hook_receipts import retire_expired_session_hook_effects
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.session_startup_marks import prune_startup_marks
from gobby.storage.sessions import SessionManager
from gobby.storage.sessions._constants import SESSION_REVIVAL_HORIZON_HOURS
from gobby.storage.token_events import TokenEventStore

logger = logging.getLogger(__name__)

T = TypeVar("T")


class SessionLifecycleManager(TranscriptProcessingMixin):
    """
        Manages session lifecycle background jobs.

        Two independent jobs:
    1. expire_stale_sessions - marks old live sessions as expired
        2. process_pending_transcripts - processes transcripts for expired sessions
    """

    def __init__(
        self,
        db: HubDatabase,
        capture_bundle: Callable[[], RuntimeActiveBundle],
    ):
        self.db = db
        self._capture_bundle = capture_bundle
        self.session_manager = SessionManager(db)
        self.token_event_store = TokenEventStore(db)

        self._running = False
        self._machine_local_only = False
        self._expire_task: asyncio.Task[None] | None = None
        self._process_task: asyncio.Task[None] | None = None
        self._kg_queue_task: asyncio.Task[None] | None = None

    def _capture_active(self) -> DaemonConfig:
        return self._capture_bundle().snapshot.active

    @property
    def memory_manager(self) -> Any | None:
        """Resolve the current runtime epoch's memory manager per use."""
        service = self._capture_bundle().services.get("memory_services")
        return getattr(service, "memory_manager", None)

    @property
    def llm_service(self) -> Any | None:
        """Resolve the current runtime epoch's LLM service per use."""
        service = self._capture_bundle().services.get("ai_services")
        return getattr(service, "llm_service", None)

    async def _run_memory_db(
        self,
        func: Callable[..., T],
        *args: Any,
        **kwargs: Any,
    ) -> T:
        """Run memory DB work on the memory manager's bounded executor when available."""
        return await self._run_db_on(self.memory_manager, func, *args, **kwargs)

    @staticmethod
    async def _run_db_on(
        memory_manager: Any,
        func: Callable[..., T],
        *args: Any,
        **kwargs: Any,
    ) -> T:
        """Run memory DB work on this memory manager's bounded executor when available."""
        run_db = getattr(memory_manager, "run_db", None)
        if callable(run_db):
            result = run_db(func, *args, **kwargs)
            if inspect.isawaitable(result):
                return await cast(Awaitable[T], result)
            return cast(T, result)
        return await asyncio.to_thread(func, *args, **kwargs)

    async def start(self, *, machine_local_only: bool = False) -> None:
        """Start background jobs.

        ``machine_local_only`` starts only this machine's work: transcript
        processing for sessions it owns and local file maintenance. A node runner
        uses it because the shared-row sweeps and the KG queue belong to the hub.
        """
        if self._running:
            return

        self._running = True
        self._machine_local_only = machine_local_only

        # Start expire job (local maintenance only when machine_local_only)
        self._expire_task = asyncio.create_task(
            self._expire_loop(),
            name="session-lifecycle-expire",
        )

        # Start process job
        self._process_task = asyncio.create_task(
            self._process_loop(),
            name="session-lifecycle-process",
        )

        # Start KG queue processing job (if memory manager has KG service)
        if (
            not machine_local_only
            and self.memory_manager
            and getattr(self.memory_manager, "kg_service", None)
        ):
            self._kg_queue_task = asyncio.create_task(
                self._kg_queue_loop(),
                name="session-lifecycle-kg-queue",
            )

        active = self._capture_active()
        logger.info(
            "SessionLifecycleManager started "
            "(expire every %sm, process every %sm, kg_queue every %sm)",
            active.session_lifecycle.expire_check_interval_minutes,
            active.session_lifecycle.transcript_processing_interval_minutes,
            active.knowledge_graph_queue.interval_minutes,
        )

    async def stop(self, drain_timeout: float = 1.0) -> None:
        """Stop background jobs."""
        self._running = False

        tasks = [t for t in [self._expire_task, self._process_task, self._kg_queue_task] if t]
        for task in tasks:
            task.cancel()

        if tasks:
            done, pending = await asyncio.wait(tasks, timeout=drain_timeout)
            if done:
                await asyncio.gather(*done, return_exceptions=True)
            for task in pending:
                task.add_done_callback(self._consume_stopped_task)
            if pending:
                logger.debug(
                    "SessionLifecycleManager stop continuing with %d cancelled task(s) draining",
                    len(pending),
                )

        self._expire_task = None
        self._process_task = None
        self._kg_queue_task = None

        logger.info("SessionLifecycleManager stopped")

    @staticmethod
    def _consume_stopped_task(task: asyncio.Task[Any]) -> None:
        try:
            task.result()
        except asyncio.CancelledError:
            return
        except Exception as exc:
            logger.debug("SessionLifecycleManager background task ended during stop: %s", exc)

    async def _expire_loop(self) -> None:
        """Background loop for expiring stale sessions."""
        while self._running:
            active = self._capture_active()
            if not self._machine_local_only:
                await self._sweep_shared_rows(active)

            await asyncio.to_thread(self._cleanup_prompt_files)
            try:
                await asyncio.sleep(active.session_lifecycle.expire_check_interval_minutes * 60)
            except asyncio.CancelledError:
                break

    async def _sweep_shared_rows(self, active: DaemonConfig) -> None:
        """Expire and purge shared hub rows; hub-only because none is machine-scoped."""
        try:
            await self._expire_stale_sessions(active.session_lifecycle)
        except Exception as e:
            logger.error("Error in expire loop: %s", e)

        try:
            await self._purge_soft_deleted_definitions()
        except Exception as e:
            logger.error("Error purging soft-deleted definitions: %s", e)

        try:
            await self._purge_dream_hidden_memories(active.memory.dream)
        except Exception as e:
            logger.error("Error purging dream-hidden memories: %s", e)

    async def _process_loop(self) -> None:
        """Background loop for processing pending transcripts."""
        while self._running:
            active = self._capture_active()
            try:
                await self._process_pending_transcripts(active)
            except Exception as e:
                logger.error("Error in process loop: %s", e)

            try:
                await asyncio.sleep(
                    active.session_lifecycle.transcript_processing_interval_minutes * 60
                )
            except asyncio.CancelledError:
                break

    async def _kg_queue_loop(self) -> None:
        """Background loop for processing pending KG graph memories."""
        while self._running:
            config = self._capture_active().knowledge_graph_queue
            try:
                await self._process_pending_graph_memories(config)
            except Exception as e:
                logger.error("Error in KG queue loop: %s", e)

            try:
                await asyncio.sleep(config.interval_minutes * 60)
            except asyncio.CancelledError:
                break

    async def _process_pending_graph_memories(self, config: KnowledgeGraphQueueConfig) -> int:
        """Process queued memories for KG extraction.

        Runs on a slow cadence (default 30 min). Processes memories
        sequentially to avoid bursty LLM calls. The pass resolves the memory
        manager and its graph service once, so a services bundle replaced mid-pass
        changes nothing until the next pass.
        """
        memory_manager = self.memory_manager
        if not memory_manager:
            return 0

        kg_service = getattr(memory_manager, "kg_service", None)
        if not kg_service:
            return 0

        pending = await self._run_db_on(
            memory_manager,
            memory_manager.get_pending_graph_memories,
            limit=config.batch_size,
        )
        if not pending:
            return 0

        processed = 0
        for memory in pending:
            # While a rebuild runs the pass stops and leaves the rest of the batch
            # pending. A rebuild starting after this point waits for this memory.
            # The batch may be stale by now: a rebuild that finished since the
            # selection left the row completed, so the row is read again first.
            with background_graph_extraction() as allowed:
                if not allowed:
                    break
                try:
                    still_pending = await self._run_db_on(
                        memory_manager, memory_manager.is_graph_pending, memory.id
                    )
                except Exception as e:
                    logger.warning(
                        "KG pending check failed for memory %s; leaving it for a later pass: %s",
                        memory.id,
                        e,
                    )
                    continue
                if not still_pending:
                    continue
                if await self._process_graph_memory(
                    memory_manager, kg_service, memory, config.max_deterministic_attempts
                ):
                    processed += 1

        if processed > 0:
            logger.debug("Processed %s memories for knowledge graph", processed)

        return processed

    async def _process_graph_memory(
        self,
        memory_manager: Any,
        kg_service: Any,
        memory: Any,
        max_deterministic_attempts: int,
    ) -> bool:
        """Extract one memory and persist its queue state; True when completed.

        Each state write lands before this returns, even when the pass is
        cancelled meanwhile, so a waiting rebuild never starts under a write
        that could overwrite the state its extraction leaves.
        """
        try:
            result = await kg_service.add_to_graph(
                memory.content,
                memory_id=memory.id,
                project_id=memory.project_id,
                is_global=memory.is_global,
            )
        except Exception as e:
            logger.warning("KG processing failed for memory %s: %s", memory.id, e)
            try:
                await finish_before_release(
                    self._run_db_on(
                        memory_manager,
                        memory_manager.record_graph_failure,
                        memory.id,
                        deterministic=False,
                        max_attempts=max_deterministic_attempts,
                    )
                )
            except Exception as record_error:
                logger.warning(
                    "Failed to persist KG retry state for memory %s: %s",
                    memory.id,
                    record_error,
                )
            return False

        try:
            if result.status in ("success", "noop_no_entities"):
                await finish_before_release(
                    self._run_db_on(memory_manager, memory_manager.mark_graph_processed, memory.id)
                )
                return True
            deterministic = result.status == "deterministic_failure"
            queue_status = await finish_before_release(
                self._run_db_on(
                    memory_manager,
                    memory_manager.record_graph_failure,
                    memory.id,
                    deterministic=deterministic,
                    max_attempts=max_deterministic_attempts,
                )
            )
            if queue_status == "failed":
                logger.error(
                    "KG processing permanently failed for memory %s after %s attempts",
                    memory.id,
                    max_deterministic_attempts,
                )
        except Exception as e:
            logger.warning("Failed to persist KG state for memory %s: %s", memory.id, e)
        return False

    async def _expire_stale_sessions(self, config: SessionLifecycleConfig) -> int:
        """Run the full session expiry pipeline, including zero-message cleanup."""
        # First, idle active sessions that have been inactive too long
        # This catches orphaned sessions that never got AFTER_AGENT hook
        idled = self.session_manager.idle_inactive_active_sessions(
            timeout_minutes=config.active_session_pause_minutes
        )

        # Expire orphaned awaiting_handoff sessions (in-place compact restarts
        # complete within seconds, so the shared in-flight window is generous;
        # the shutdown guard treats older markers as stale for the same reason).
        # Workflow state is kept for revival; reclaim it only after the horizon.
        orphaned = self.session_manager.expire_orphaned_handoff_sessions(
            timeout_minutes=HANDOFF_IN_FLIGHT_MINUTES
        )
        pruned_workflows = self.session_manager.prune_stale_compact_workflow_instances(
            retention_hours=SESSION_REVIVAL_HORIZON_HOURS
        )
        if pruned_workflows:
            logger.info("Pruned %s stale compact workflow instances", pruned_workflows)
        self.session_manager.cleanup_expired_session_state()

        # Then expire live sessions that have remained stale for too long.
        expired = self.session_manager.expire_stale_sessions(
            timeout_hours=config.stale_session_timeout_hours
        )
        try:
            retire_expired_session_hook_effects(self.session_manager.db)
        except Exception:
            logger.warning(
                "Failed to retire hook effects for expired sessions",
                exc_info=True,
            )
        try:
            # Marks are not sessions, so the expiry count leaves them out.
            prune_startup_marks(self.session_manager.db)
        except psycopg.Error:
            logger.warning("Failed to prune unconsumed session startup marks", exc_info=True)
        try:
            prune_thread_hosts(self.session_manager.db)
        except psycopg.Error:
            logger.warning("Failed to prune stale Codex thread registrations", exc_info=True)

        # Zero-message sessions created by spurious SESSION_START events can be
        # cleaned up much faster than the normal 24h stale-session sweep.
        fast_expired = self.session_manager.expire_empty_sessions(timeout_hours=2)
        pruned = self.session_manager.prune_empty_sessions(min_age_hours=1)

        return idled + orphaned + expired + fast_expired + pruned

    def _cleanup_prompt_files(self, max_age_seconds: int = 3600) -> int:
        """Delete prompt files older than max_age_seconds.

        Prompt files are read immediately by spawned agents, so any file
        older than 1 hour is safe to remove. Age-based cleanup also catches
        orphaned files from crashed sessions.
        """
        prompt_dir = Path(tempfile.gettempdir()) / "gobby-prompts"
        if not prompt_dir.is_dir():
            return 0

        now = time.time()
        removed = 0
        try:
            for path in prompt_dir.iterdir():
                try:
                    if now - path.stat().st_mtime > max_age_seconds:
                        path.unlink()
                        removed += 1
                except OSError:
                    pass
        except OSError:
            pass  # Handle directory access errors

        if removed > 0:
            logger.info("Cleaned up %s stale prompt file(s)", removed)
        return removed

    async def _purge_soft_deleted_definitions(self) -> None:
        """Permanently remove definitions that were soft-deleted more than 30 days ago."""
        from gobby.storage.definitions.agents import AgentDefinitionManager
        from gobby.storage.definitions.pipelines import PipelineDefinitionManager
        from gobby.storage.definitions.rules import RuleDefinitionManager
        from gobby.storage.definitions.variables import SessionVariableDefaultManager

        for manager_cls in (
            RuleDefinitionManager,
            AgentDefinitionManager,
            SessionVariableDefaultManager,
            PipelineDefinitionManager,
        ):
            try:
                await asyncio.to_thread(
                    manager_cls(self.db).purge_deleted,
                    older_than_days=30,
                )
            except Exception as e:
                logger.error(
                    "Failed to purge soft-deleted %s: %s",
                    getattr(manager_cls, "__name__", manager_cls),
                    e,
                )

    async def _purge_dream_hidden_memories(self, config: MemoryDreamConfig) -> None:
        """Hard-purge aged dream-hidden memories and prune dream run/snapshot history.

        Runs independently of ``dream.enabled`` so rows that dream soft-hid while it
        was on are still reclaimed after it is switched off. Each action class
        (``delete``/``review``) has its own grace window; the facade purge also
        reconciles secondary stores (Qdrant, knowledge graph) for the removed rows.
        Stale run/snapshot history is pruned by ``run_retention_days`` (snapshots
        cascade with their run).
        """
        manager = self.memory_manager

        purge_hidden = getattr(manager, "purge_dream_hidden", None)
        if callable(purge_hidden):
            for action, grace_days in (
                ("delete", config.purge_delete_after_days),
                ("review", config.purge_review_after_days),
            ):
                try:
                    result = purge_hidden(action, grace_days)
                    if inspect.isawaitable(result):
                        await result
                except Exception as e:
                    logger.error("Failed to purge dream-hidden %s memories: %s", action, e)

        try:
            from gobby.memory.dream.storage import MemoryDreamStore

            store = MemoryDreamStore(self.db)
            await self._run_memory_db(store.prune_runs, config.run_retention_days)
        except Exception as e:
            logger.error("Failed to prune dream run history: %s", e)
