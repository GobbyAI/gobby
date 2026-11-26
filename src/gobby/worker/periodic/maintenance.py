"""Periodic groups of the runner maintenance loops (R4-4, R4-21).

Each group is one iteration of its Python loop, run as one segment of one step. A step calls
the loop body's callees in the loop's order with the instances ``start_periodic_tasks`` gives
the loop, built once per generation as the loop builds them once per task. Where the loop
logs a failure and sleeps, the step raises, so the attempt finishes ``ok`` false with that
failure and the driver schedules the next attempt by the same delay.

An attempt's config capture is a ``_Pass``: the active config, when the loop reads one, and
the delay before the next iteration, which a step may shorten as its loop does.
"""

from __future__ import annotations

import asyncio
import logging
from collections.abc import Awaitable, Callable
from dataclasses import dataclass
from datetime import UTC, datetime, timedelta
from typing import TYPE_CHECKING, Any, cast

from gobby.autonomous.progress_tracker import ProgressTracker
from gobby.config.logging import RUNTIME_LOG_FILENAME, resolved_log_path, resolved_logs_dir
from gobby.paths import get_files_home
from gobby.runner_lifecycle_periodic import (
    _RUNTIME_OUTPUT_OVER_LIMIT_SERVICE,
    HUB_ONLY_PERIODIC_TASKS,
    _current_memory_manager,
)
from gobby.runner_maintenance.storage_hygiene import (
    _APPROVAL_EXPIRY_BATCH_LIMIT,
    _CHAT_ATTACHMENT_CLEANUP_BATCH_LIMIT,
    _SKILL_CLEANUP_BATCH_LIMIT,
)
from gobby.runner_maintenance.telemetry_loops import _METRIC_SNAPSHOT_CLEANUP_BATCH_LIMIT
from gobby.runner_maintenance_helpers import _positive_int_or_default, _run_db
from gobby.runner_maintenance_recurring import _run_sync_maintenance
from gobby.runner_maintenance_resources import (
    _MB,
    DEFAULT_RESOURCE_MONITOR_INTERVAL_SECONDS,
    LogFileSizes,
    run_resource_check,
)
from gobby.servers.chat_attachment_cleanup import cleanup_stale_attachments_sync
from gobby.storage.metric_snapshots import MetricSnapshotStorage
from gobby.storage.pipelines import LocalPipelineExecutionManager
from gobby.storage.skills import LocalSkillManager
from gobby.storage.spans import SpanStorage
from gobby.storage.tool_results import ToolResultStore
from gobby.storage.unmodeled_observations import UnmodeledObservationStore
from gobby.storage.workflow_audit import WorkflowAuditManager
from gobby.telemetry.instruments import get_all_metrics, update_daemon_metrics
from gobby.worker.periodic.runtime import GroupDef, StepContext, StepDef
from gobby.worker.periodic.schedule import FirstRun, FixedDelay, Immediate, StartupOffset

if TYPE_CHECKING:
    from gobby.config.app import DaemonConfig
    from gobby.runner import GobbyRunner

logger = logging.getLogger(__name__)

DAY_MS = 24 * 60 * 60 * 1000
# memory_reconcile_loop's delay after a failed pass or a reported vector-store error.
MEMORY_RETRY_MS = 5 * 60 * 1000
METRIC_SNAPSHOT_MS = 60 * 1000
METRIC_SNAPSHOT_RETENTION_HOURS = 24
APPROVAL_EXPIRY_MS = 60 * 1000
METRICS_ARCHIVE_RETENTION_DAYS = 30
UNMODELED_RETENTION_DAYS = 30
LOOP_PROGRESS_RETENTION_DAYS = 7
RESOURCE_MONITOR_MS = round(DEFAULT_RESOURCE_MONITOR_INTERVAL_SECONDS * 1000)

RunDb = Callable[..., Awaitable[Any]] | None


@dataclass(slots=True)
class _Pass:
    """One attempt's capture: its active config and the delay before the next iteration."""

    delay_ms: int
    config: DaemonConfig | None = None


def _active(pass_: object) -> DaemonConfig:
    config = cast(_Pass, pass_).config
    if config is None:
        raise RuntimeError("the attempt captured no config")
    return config


def _group(
    name: str,
    step: str,
    body: Callable[[_Pass], Awaitable[None]],
    *,
    first_run: FirstRun,
    capture: Callable[[], _Pass],
) -> GroupDef:
    """A one-step group whose capture and next delay are the attempt's ``_Pass``."""

    async def run(context: StepContext) -> None:
        await body(cast(_Pass, context.capture))

    async def capture_pass() -> object:
        return capture()

    return GroupDef(
        name=name,
        steps=(StepDef(name=step, body=run),),
        first_run=first_run,
        capture=capture_pass,
        next_delay_ms=lambda pass_: cast(_Pass, pass_).delay_ms,
    )


class _Maintenance:
    """The maintenance loops' instances for one generation, bound to the runner ``owner``."""

    def __init__(self, owner: Any) -> None:
        self.owner = owner
        self.db = owner.database
        self.run_db: RunDb = getattr(getattr(owner, "db_executor", None), "run", None)
        self.audit = WorkflowAuditManager(self.db)
        self.spans = SpanStorage(self.db)
        self.observations = UnmodeledObservationStore(self.db)
        self.progress = ProgressTracker(self.db)
        self.skills = LocalSkillManager(self.db)
        self.snapshots = MetricSnapshotStorage(self.db)
        self.pipelines = LocalPipelineExecutionManager(self.db, project_id=None)
        # resource_monitor_loop's previous size sample, carried across this generation's passes.
        self.log_sizes: LogFileSizes | None = None

    def fixed(self, delay_ms: int) -> Callable[[], _Pass]:
        return lambda: _Pass(delay_ms=delay_ms)

    def with_config(self, delay_ms: int) -> Callable[[], _Pass]:
        def capture() -> _Pass:
            config = self.owner.config_runtime.capture().snapshot.active
            return _Pass(delay_ms=delay_ms, config=config)

        return capture

    def chat_capture(self) -> _Pass:
        config = self.owner.config_runtime.capture().snapshot.active
        minutes = _positive_int_or_default(
            getattr(config.chat, "attachment_gc_interval_minutes", 60), 60
        )
        return _Pass(delay_ms=minutes * 60 * 1000, config=config)

    async def metrics_cleanup(self, pass_: _Pass) -> None:
        deleted = await _run_sync_maintenance(
            self.run_db, self.owner.metrics_manager.cleanup_old_metrics
        )
        if deleted > 0:
            logger.info("Periodic metrics cleanup: removed %s old entries", deleted)

    async def tool_result_cleanup(self, pass_: _Pass) -> None:
        store = ToolResultStore(self.db, _active(pass_).get_tool_result_offload_config())
        deleted = await _run_sync_maintenance(self.run_db, store.cleanup_expired)
        if deleted > 0:
            logger.info("Periodic tool-result cleanup: removed %s expired results", deleted)

    async def workflow_audit_cleanup(self, pass_: _Pass) -> None:
        retention_days = _active(pass_).session_lifecycle.workflow_audit_retention_days
        deleted = await _run_db(self.run_db, self.audit.cleanup_old_entries, days=retention_days)
        if deleted > 0:
            logger.info("Periodic workflow-audit cleanup removed %s old entries", deleted)

    async def metrics_archive(self, pass_: _Pass) -> None:
        archived = await _run_sync_maintenance(
            self.run_db,
            self.owner.metrics_event_store.archive_old_events,
            retention_days=METRICS_ARCHIVE_RETENTION_DAYS,
        )
        if archived > 0:
            logger.info(
                "Metrics archive: rolled up %s events older than %s days",
                archived,
                METRICS_ARCHIVE_RETENTION_DAYS,
            )

    async def span_cleanup(self, pass_: _Pass) -> None:
        retention_days = getattr(_active(pass_).telemetry, "trace_retention_days", 7)
        # The loop deletes on the event loop, not in a thread.
        deleted = self.spans.delete_old_spans(retention_days=retention_days)
        if deleted > 0:
            logger.info("Periodic span cleanup: removed %s old spans", deleted)

    async def unmodeled_observation_cleanup(self, pass_: _Pass) -> None:
        deleted = await _run_db(
            self.run_db,
            self.observations.prune_events_older_than,
            retention_days=UNMODELED_RETENTION_DAYS,
        )
        if deleted > 0:
            logger.info(
                "Periodic unmodeled-observation cleanup: removed %s old occurrence rows", deleted
            )

    async def loop_progress_cleanup(self, pass_: _Pass) -> None:
        deleted = await _run_db(
            self.run_db,
            self.progress.prune_older_than,
            retention_days=LOOP_PROGRESS_RETENTION_DAYS,
        )
        if deleted > 0:
            logger.info("Periodic loop progress cleanup: removed %s old progress rows", deleted)

    async def memory_reconcile(self, pass_: _Pass) -> None:
        # The loop's one try covers the whole pass, and any failure shortens the next delay.
        try:
            await self._memory_reconcile(pass_)
        except Exception:
            pass_.delay_ms = min(DAY_MS, MEMORY_RETRY_MS)
            raise

    async def _memory_reconcile(self, pass_: _Pass) -> None:
        # The manager is resolved per pass, as the loop does: a switch replaces it.
        manager = _current_memory_manager(cast("GobbyRunner", self.owner))
        report = await manager.reconcile_stores(dry_run=False) if manager is not None else {}
        if report.get("qdrant", {}).get("error"):
            pass_.delay_ms = min(DAY_MS, MEMORY_RETRY_MS)
        qdrant_orphans = report.get("qdrant", {}).get("orphans_deleted", 0)
        falkordb_orphans = report.get("falkordb", {}).get("orphan_memories_deleted", 0)
        falkordb_entities = report.get("falkordb", {}).get("orphan_entities_deleted", 0)
        reembedded = report.get("falkordb", {}).get("entity_vectors_reembedded", 0)
        if qdrant_orphans or falkordb_orphans or falkordb_entities or reembedded:
            logger.info(
                "Memory reconciliation: %s Qdrant orphans, %s FalkorDB memory orphans, "
                "%s FalkorDB entity orphans cleaned; %s entity vectors re-embedded",
                qdrant_orphans,
                falkordb_orphans,
                falkordb_entities,
                reembedded,
            )

    async def skill_retention_purge(self, pass_: _Pass) -> None:
        retention_days = getattr(_active(pass_).skills, "soft_delete_retention_days", 30)
        cutoff = datetime.now(UTC) - timedelta(days=retention_days)
        deleted = await _run_db(
            self.run_db,
            self.skills.purge_soft_deleted_before,
            cutoff,
            limit=_SKILL_CLEANUP_BATCH_LIMIT,
        )
        if deleted > 0:
            logger.info("Skill retention purge: removed %s soft-deleted skills", deleted)

    async def chat_attachment_sweep(self, pass_: _Pass) -> None:
        chat = _active(pass_).chat
        retention_hours = _positive_int_or_default(
            getattr(chat, "attachment_unbound_retention_hours", 24), 24
        )
        if get_files_home() is None:
            return
        cutoff = datetime.now(UTC) - timedelta(hours=retention_hours)
        records = await asyncio.to_thread(
            cleanup_stale_attachments_sync,
            self.db,
            cutoff=cutoff,
            limit=_CHAT_ATTACHMENT_CLEANUP_BATCH_LIMIT,
        )
        if records:
            logger.info(
                "Removed %s stale unbound chat attachment row(s), %s file(s)",
                len(records),
                len(records),
            )

    async def metric_snapshot(self, pass_: _Pass) -> None:
        update_daemon_metrics()
        metrics = get_all_metrics()
        await _run_db(self.run_db, self.snapshots.save_snapshot, metrics)
        deleted = await _run_db(
            self.run_db,
            self.snapshots.delete_old_snapshots,
            retention_hours=METRIC_SNAPSHOT_RETENTION_HOURS,
            limit=_METRIC_SNAPSHOT_CLEANUP_BATCH_LIMIT,
        )
        if deleted > 0:
            logger.debug("Metric snapshot cleanup: removed %s old snapshots", deleted)

    def set_runtime_output_over_limit(self, over_limit: bool) -> None:
        if over_limit:
            self.owner.degraded_services.add(_RUNTIME_OUTPUT_OVER_LIMIT_SERVICE)
        else:
            self.owner.degraded_services.discard(_RUNTIME_OUTPUT_OVER_LIMIT_SERVICE)

    async def resource_monitor(self, pass_: _Pass) -> None:
        logging_config = _active(pass_).logging
        # A failed check keeps the previous sample, as the loop's assignment does.
        self.log_sizes = run_resource_check(
            resolved_logs_dir(logging_config),
            resolved_log_path(logging_config, RUNTIME_LOG_FILENAME),
            self.log_sizes,
            set_runtime_output_over_limit=self.set_runtime_output_over_limit,
            growth_warn_bytes=logging_config.growth_warn_mb_per_interval * _MB,
            runtime_max_bytes=logging_config.runtime_max_size_mb * _MB,
        )

    async def approval_timeout_expiry(self, pass_: _Pass) -> None:
        expired_steps = await _run_db(
            self.run_db,
            self.pipelines.get_expired_approval_steps,
            limit=_APPROVAL_EXPIRY_BATCH_LIMIT,
        )
        for step in expired_steps:
            # Each expiry has its own try in the loop: one failure does not end the pass.
            try:
                await _run_db(
                    self.run_db,
                    self.pipelines.expire_approval_timeout,
                    step_execution_id=step.id,
                    execution_id=step.execution_id,
                )
                logger.info(
                    "Approval timed out for step %s in execution %s",
                    step.step_id,
                    step.execution_id,
                )
            except Exception:
                logger.exception("Failed to expire approval for step %s", step.id)


def groups(owner: object) -> tuple[GroupDef, ...]:
    """This module's groups, bound to ``owner``'s long-lived instances.

    A node-mode owner builds no hub-only group, and memory reconcile is built only when the
    owner had a memory manager at build time, as ``start_periodic_tasks`` starts them.
    """
    runner = cast(Any, owner)
    m = _Maintenance(runner)
    built = [
        _group(
            "metrics-cleanup",
            "tool-metrics-cleanup",
            m.metrics_cleanup,
            first_run=StartupOffset("metrics-cleanup"),
            capture=m.fixed(DAY_MS),
        ),
        _group(
            "tool-result-cleanup",
            "tool-result-cleanup",
            m.tool_result_cleanup,
            first_run=StartupOffset("tool-result-cleanup"),
            capture=m.with_config(DAY_MS),
        ),
        _group(
            "workflow-audit-cleanup",
            "workflow-audit-retention",
            m.workflow_audit_cleanup,
            first_run=Immediate(),
            capture=m.with_config(DAY_MS),
        ),
        _group(
            "metrics-archive",
            "metrics-archive",
            m.metrics_archive,
            first_run=StartupOffset("metrics-archive"),
            capture=m.fixed(DAY_MS),
        ),
        _group(
            "span-cleanup",
            "span-cleanup",
            m.span_cleanup,
            first_run=Immediate(),
            capture=m.with_config(DAY_MS),
        ),
        _group(
            "unmodeled-observation-cleanup",
            "unmodeled-observation-cleanup",
            m.unmodeled_observation_cleanup,
            first_run=Immediate(),
            capture=m.fixed(DAY_MS),
        ),
        _group(
            "loop-progress-cleanup",
            "loop-progress-cleanup",
            m.loop_progress_cleanup,
            first_run=Immediate(),
            capture=m.fixed(DAY_MS),
        ),
    ]
    if getattr(runner, "memory_manager", None):
        built.append(
            _group(
                "memory-reconcile",
                "memory-reconcile",
                m.memory_reconcile,
                first_run=StartupOffset("memory-reconcile"),
                capture=m.fixed(DAY_MS),
            )
        )
    built += [
        _group(
            "skill-retention-purge",
            "skill-retention-purge",
            m.skill_retention_purge,
            first_run=StartupOffset("deleted-skill-purge"),
            capture=m.with_config(DAY_MS),
        ),
        _group(
            "chat-attachment-cleanup",
            "chat-attachment-sweep",
            m.chat_attachment_sweep,
            first_run=Immediate(),
            capture=m.chat_capture,
        ),
        _group(
            "metric-snapshot",
            "metric-snapshot",
            m.metric_snapshot,
            first_run=Immediate(),
            capture=m.fixed(METRIC_SNAPSHOT_MS),
        ),
        _group(
            "resource-monitor",
            "resource-monitor",
            m.resource_monitor,
            first_run=Immediate(),
            capture=m.with_config(RESOURCE_MONITOR_MS),
        ),
        # The loop sleeps before each pass, so its first pass is one interval in.
        _group(
            "approval-timeout-expiry",
            "approval-timeout-expiry",
            m.approval_timeout_expiry,
            first_run=FixedDelay(APPROVAL_EXPIRY_MS),
            capture=m.fixed(APPROVAL_EXPIRY_MS),
        ),
    ]
    if runner.bootstrap_config.run_mode() == "node":
        built = [group for group in built if group.name not in HUB_ONLY_PERIODIC_TASKS]
    return tuple(built)
