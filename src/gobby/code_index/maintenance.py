"""Background maintenance loop for code indexing.

Periodically walks indexed projects, triggers re-indexing via gcode,
and recovers files with incomplete graph/vector sync.
"""

from __future__ import annotations

import asyncio
import logging
from collections.abc import Callable
from pathlib import Path
from typing import TYPE_CHECKING, Any

from gobby.code_index.cleanup import purge_missing_project
from gobby.code_index.eligibility import resolve_indexed_project
from gobby.code_index.gcode_errors import GcodeProjectNoLongerOrphanedError
from gobby.code_index.gcode_gateway import (
    GcodeDaemonConfigUnavailableError,
    GcodeProjectNotFoundError,
    _classify_gcode_command_error,
)
from gobby.code_index.maintenance_launch import open_launch_async
from gobby.code_index.maintenance_log import log_gcode_maintenance_exception

if TYPE_CHECKING:
    from gobby.code_index.community_labeler import CommunityLabeler
    from gobby.code_index.context import CodeIndexContext
    from gobby.code_index.summarizer import SymbolSummarizer
    from gobby.config.code_index import CodeIndexConfig

logger = logging.getLogger(__name__)

_SUMMARY_DB_WRITE_CONCURRENCY = 4


async def code_index_maintenance_loop(
    context: CodeIndexContext,
    shutdown_flag: asyncio.Event | None = None,
    interval: int = 3600,
    summarizer: SymbolSummarizer | None = None,
    symbol_summary_batch_size: int = 20,
    *,
    community_labeler: CommunityLabeler | None = None,
    community_label_batch_size: int = 10,
    capture_config: Callable[[], CodeIndexConfig] | None = None,
) -> None:
    """Background loop that checks for stale indexed files.

    Args:
        context: CodeIndexContext (provides storage access).
        shutdown_flag: Event that signals shutdown.
        interval: Seconds to wait before each maintenance run, the first included.
        summarizer: Optional SymbolSummarizer for generating summaries.
        symbol_summary_batch_size: Max symbols to summarize per pass.
        community_labeler: Optional CommunityLabeler for naming import communities.
        community_label_batch_size: Max communities to label per project per pass.
    """
    logger.info("Code index maintenance loop started (interval=%ss)", interval)
    missing_root_observations: dict[str, int] = {}

    while True:
        # Check shutdown
        if shutdown_flag is not None and shutdown_flag.is_set():
            break

        # Wait for interval or shutdown before every pass, the first included, so a worker
        # boot never starts a full reindex at once.
        active_interval = interval
        if capture_config is not None:
            active_interval = capture_config().maintenance_interval_seconds
        if shutdown_flag is not None:
            try:
                await asyncio.wait_for(shutdown_flag.wait(), timeout=active_interval)
                break  # Shutdown signaled
            except TimeoutError:
                pass  # Normal timeout, run the pass
        else:
            await asyncio.sleep(active_interval)

        summary_batch = symbol_summary_batch_size
        label_batch = community_label_batch_size
        if capture_config is not None:
            active = capture_config()
            summary_batch = active.symbol_summary.batch_size
            label_batch = active.community_label.batch_size

        try:
            await _run_maintenance(
                context,
                summarizer,
                summary_batch,
                missing_root_observations=missing_root_observations,
                community_labeler=community_labeler,
                community_label_batch_size=label_batch,
            )
        except Exception as e:
            logger.exception("Code index maintenance error: %s", e)

    logger.info("Code index maintenance loop stopped")


async def _run_maintenance(
    context: CodeIndexContext,
    summarizer: SymbolSummarizer | None = None,
    symbol_summary_batch_size: int = 20,
    missing_root_observations: dict[str, int] | None = None,
    *,
    community_labeler: CommunityLabeler | None = None,
    community_label_batch_size: int = 10,
) -> None:
    """Single maintenance pass: re-index via gcode and generate summaries."""
    if missing_root_observations is None:
        missing_root_observations = {}

    await _retry_pending_projection_cleanups(context)
    await _sweep_orphaned_index_projects(context)
    projects = await context.run_db(context.storage.list_indexed_projects)
    gcode_gateway = context.gcode_gateway
    daemon_config_breaker = context.daemon_config_breaker
    index_timeout = context.config.maintenance_index_timeout_seconds

    if gcode_gateway is None:
        logger.warning("gcode unavailable — skipping maintenance index. Run `gobby install`.")

    factory = context.launch_factory
    if gcode_gateway is not None and factory is None:
        logger.error("Maintenance reindex skipped: launch factory is not configured")

    # List namespaces once per pass. Prefer an active project's launch and otherwise use
    # a maintenance target that can be opened without a checkout.
    list_graph_projects = bool(context.config.graph_enabled)
    graph_project_ids: list[str] = []

    indexed_project_ids = {str(project.id) for project in projects}
    active_local_ids: list[str] = []
    for stale_project_id in set(missing_root_observations) - indexed_project_ids:
        missing_root_observations.pop(stale_project_id, None)

    for project in projects:
        project_id = str(project.id)
        exists, deleted = await _registry_state(context, project_id)
        decision = await asyncio.to_thread(
            resolve_indexed_project,
            project_id,
            project.root_path,
            project_exists=exists,
            project_deleted=deleted,
        )
        if decision.kind == "overlay":
            # A live worktree/clone overlay: the incremental trigger owns its
            # freshness under an overlay-claim launch, and it has no registry
            # row to maintain against. Reconciling it here would delete a
            # working index out from under the worktree (#20889).
            missing_root_observations.pop(project_id, None)
            continue
        if decision.kind != "active":
            missing_root_observations.pop(project_id, None)
            await _reconcile_stale_selector(context, project_id, decision.kind)
            continue

        missing_root_observations.pop(project_id, None)
        root = decision.root
        if root is None:
            logger.error(
                "Active indexed project %s has no root; treating as stale",
                project_id,
            )
            await _reconcile_stale_selector(context, project_id, "missing_root")
            continue

        active_local_ids.append(project_id)
        if (
            gcode_gateway is not None
            and factory is not None
            and daemon_config_breaker.should_attempt()
        ):
            purge_project = False
            try:
                async with open_launch_async(
                    factory, project_id, timeout_seconds=index_timeout
                ) as launch:
                    result = await gcode_gateway.maintenance_index(
                        root, timeout=index_timeout, env=launch.env
                    )
                    if list_graph_projects:
                        list_graph_projects = False
                        graph_project_ids = await _list_graph_projects(context, root, launch.env)
                daemon_config_breaker.record_success()
                if result.returncode == 3:
                    logger.debug(
                        "Maintenance reindex skipped for %s (index lock busy)",
                        project.id,
                    )
                elif not result.success:
                    detail = result.stderr.strip() or result.stdout.strip() or "<no output>"
                    if result.timed_out:
                        logger.error(
                            "Maintenance reindex timed out for %s: %s",
                            project.id,
                            detail,
                        )
                    else:
                        error = _classify_gcode_command_error(
                            result.command,
                            result.returncode or 1,
                            detail,
                        )
                        if isinstance(error, GcodeProjectNotFoundError):
                            purge_project = True
                        else:
                            logger.error(
                                "Maintenance reindex failed for %s (exit code %s): %s",
                                project.id,
                                result.returncode,
                                detail,
                            )
            except GcodeDaemonConfigUnavailableError:
                daemon_config_breaker.record_failure()
            except Exception:
                daemon_config_breaker.record_inconclusive()
                logger.exception("Maintenance reindex failed for %s", project.id)

            if purge_project:
                await purge_missing_project(
                    project=project,
                    storage=context.storage,
                    run_db=context.run_db,
                )
                continue

        if summarizer:
            await _summarize_unsummarized(
                context,
                project,
                summarizer,
                symbol_summary_batch_size,
            )

        if community_labeler:
            await _label_unlabeled_communities(
                context,
                project,
                community_labeler,
                community_label_batch_size,
            )

    if list_graph_projects:
        graph_project_ids = await _list_graph_projects_without_root(context, active_local_ids)
    if graph_project_ids:
        await _adopt_unknown_graph_projects(context, graph_project_ids)


async def _list_graph_projects_without_root(
    context: CodeIndexContext, active_local_ids: list[str]
) -> list[str]:
    targets = await context.run_db(
        context.storage.graph_listing_maintenance_targets, active_local_ids
    )
    if not targets:
        return await _list_graph_namespaces_in_daemon(context)
    gateway = context.gcode_gateway
    factory = context.launch_factory
    if gateway is None or factory is None:
        return []
    breaker = context.daemon_config_breaker
    for project_id in targets:
        if not breaker.should_attempt():
            break
        listing_started = False
        graph_project_ids: list[str] = []
        try:
            async with open_launch_async(factory, project_id, timeout_seconds=60) as launch:
                listing_started = True
                graph_project_ids = await gateway.graph_projects_for_id(project_id, env=launch.env)
        except Exception as error:
            if isinstance(error, GcodeDaemonConfigUnavailableError):
                breaker.record_failure()
            else:
                breaker.record_inconclusive()
            if listing_started:
                # An admitted listing that fails stays fail-closed: no fallback this pass.
                logger.warning(
                    "Listing code-index graph projects failed; adopting none this pass: %s", error
                )
                return []
            logger.warning("Graph namespace listing launch failed for %s: %s", project_id, error)
        else:
            breaker.record_success()
            return graph_project_ids
    # No launch was admitted this pass, so the daemon reads the namespaces itself.
    return await _list_graph_namespaces_in_daemon(context)


async def _list_graph_namespaces_in_daemon(context: CodeIndexContext) -> list[str]:
    """With no admitted launch to run gcode under, the daemon reads the namespaces itself."""
    lister = context.graph_namespace_lister
    if lister is None:
        return []
    try:
        return await lister()
    except Exception as error:
        logger.warning(
            "Listing code-index graph namespaces failed; adopting none this pass: %s", error
        )
        return []


async def _list_graph_projects(
    context: CodeIndexContext, root: Path, env: dict[str, str]
) -> list[str]:
    """The graph's project namespaces, or none when gcode cannot list them this pass."""
    gateway = context.gcode_gateway
    if gateway is None:
        return []
    try:
        return await gateway.graph_projects(root, env=env)
    except Exception as error:
        logger.warning(
            "Listing code-index graph projects failed; adopting none this pass: %s", error
        )
        return []


async def _adopt_unknown_graph_projects(
    context: CodeIndexContext, graph_project_ids: list[str]
) -> None:
    """Give graph namespaces the hub does not know a hub row, then sweep them as orphans.

    The graph was read before the hub, so an id a live index is writing already has its
    state row and is never adopted.
    """
    adopted = await context.run_db(context.storage.adopt_unknown_graph_projects, graph_project_ids)
    if not adopted:
        return
    logger.info("Adopted %d code-index graph project(s) unknown to the hub", len(adopted))
    await _sweep_orphaned_index_projects(context)


async def _registry_state(context: CodeIndexContext, project_id: str) -> tuple[bool, bool]:
    raw = await context.run_db(context.storage.get_registry_project, project_id)
    return bool(raw[0]), bool(raw[1])


async def _reconcile_stale_selector(context: CodeIndexContext, project_id: str, reason: str) -> str:
    """Clear projections then the machine-local selector. Leave directories alone."""
    gateway = context.gcode_gateway
    factory = context.launch_factory
    exists, _deleted = await _registry_state(context, project_id)
    if exists and factory is not None and gateway is not None:
        try:
            async with open_launch_async(factory, project_id, timeout_seconds=60) as launch:
                graph = await gateway.graph_clear(project_id, env=launch.env)
                if graph.get("success", True) is False:
                    raise RuntimeError(graph.get("error", "gcode graph clear failed"))
                await gateway.vector_clear(project_id=project_id, env=launch.env)
        except Exception:
            logger.exception(
                "Code index reconcile failed for %s (%s); retaining selector",
                project_id,
                reason,
            )
            await context.run_db(
                context.storage.record_projection_cleanup_failure,
                project_id,
                "graph",
                f"reconcile:{reason}",
            )
            return "failed"
    await context.run_db(context.storage.delete_project_index, project_id)
    logger.info("Reconciled stale code-index selector %s (%s)", project_id, reason)
    if reason == "unregistered":
        # A path-derived overlay/clone whose root is gone has no registry row, so
        # dropping its last selector orphans the shared content: purge it in the
        # same pass instead of leaving it to the content-retention window.
        await _sweep_orphaned_index_projects(context)
    return "reconciled"


async def _sweep_orphaned_index_projects(context: CodeIndexContext) -> int:
    """Purge indexed projects that no machine selects and no registry row owns.

    Projections go first under a per-project maintenance grant: the graph clear
    when the graph store is enabled, the vector clear when the embedding store is.
    Each enabled store is cleared even while the other is disabled. The hub row
    (and its cascaded files, symbols, calls, chunks, imports, and its overlay pins)
    goes only after both stores confirmed; a disabled or failing store retains
    the row for a later pass rather than stranding projections nothing references.
    A failed clear or purge is logged to the maintenance log, keeps that orphan for
    the next pass, and never stops the sweep or the pass; the sweep's warning
    counts every orphan that failed.
    """
    gateway = context.gcode_gateway
    factory = context.launch_factory
    if gateway is None or factory is None:
        logger.debug("Orphaned code-index sweep skipped: gcode launch path unavailable")
        return 0
    graph_enabled = context.config.graph_enabled
    embedding_enabled = context.config.embedding_enabled
    if not graph_enabled and not embedding_enabled:
        logger.debug("Orphaned code-index sweep skipped: both projection stores are disabled")
        return 0

    orphan_ids = await context.run_db(context.storage.list_orphaned_index_projects)
    purged = 0
    failed = 0
    for project_id in orphan_ids:
        try:
            async with open_launch_async(factory, project_id, timeout_seconds=60) as launch:
                if graph_enabled:
                    graph = await gateway.graph_clear(project_id, orphan_only=True, env=launch.env)
                    if graph.get("success", True) is False:
                        raise RuntimeError(graph.get("error", "gcode graph clear failed"))
                if embedding_enabled:
                    vectors = await gateway.vector_clear(
                        project_id=project_id,
                        drop_collection=True,
                        orphan_only=True,
                        env=launch.env,
                    )
                    if vectors.get("success", True) is False:
                        raise RuntimeError(vectors.get("error", "gcode vector clear failed"))
        except GcodeProjectNoLongerOrphanedError:
            logger.info("Orphaned code-index project %s came back alive; clear refused", project_id)
            continue
        except Exception as error:
            logger.warning(
                "Orphaned code-index project %s projection cleanup failed; retaining for retry",
                project_id,
                exc_info=True,
            )
            log_gcode_maintenance_exception(
                log_file=context.config.maintenance_log_file,
                event="orphan_projection_cleanup",
                project_id=project_id,
                error=error,
            )
            failed += 1
            continue
        if not (graph_enabled and embedding_enabled):
            logger.debug(
                "Orphaned code-index project %s kept: a projection store is disabled",
                project_id,
            )
            continue
        try:
            counts = await context.run_db(context.storage.purge_index_project, project_id)
        except Exception as error:
            logger.warning(
                "Orphaned code-index project %s purge failed; retaining for retry",
                project_id,
                exc_info=True,
            )
            log_gcode_maintenance_exception(
                log_file=context.config.maintenance_log_file,
                event="orphan_purge",
                project_id=project_id,
                error=error,
            )
            failed += 1
            continue
        if not counts.get("projects", 0):
            logger.info("Orphaned code-index project %s came back alive; purge refused", project_id)
            continue
        purged += 1
        logger.info(
            "Purged orphaned code-index project %s (files=%s symbols=%s calls=%s chunks=%s)",
            project_id,
            counts.get("files", 0),
            counts.get("symbols", 0),
            counts.get("calls", 0),
            counts.get("content_chunks", 0),
        )
    if purged:
        logger.info("Purged %d orphaned code-index project(s)", purged)
    if failed:
        logger.warning(
            "%d orphaned code-index project(s) failed cleanup or purge this pass; "
            "retaining them for retry",
            failed,
        )
    return purged


async def _retry_pending_projection_cleanups(
    context: CodeIndexContext,
    *,
    limit: int = 100,
) -> None:
    pending = await context.run_db(context.storage.list_projection_cleanup_pending, limit)
    for marker in pending:
        if marker.store == "graph":
            await _retry_pending_graph_cleanup(context, marker.project_id)
        elif marker.store == "vector":
            await _retry_pending_vector_cleanup(context, marker.project_id)
        else:
            logger.warning(
                "Unknown code index projection cleanup store %s for project %s",
                marker.store,
                marker.project_id,
            )


async def _retry_pending_graph_cleanup(context: CodeIndexContext, project_id: str) -> None:
    if not context.config.graph_enabled:
        await context.run_db(
            context.storage.record_projection_cleanup_failure,
            project_id,
            "graph",
            "graph cleanup unavailable",
        )
        return

    try:
        result = await context.clear_graph(project_id)
        if not result.get("success", False):
            error = str(result.get("error", "unknown error"))
            await context.run_db(
                context.storage.record_projection_cleanup_failure,
                project_id,
                "graph",
                error,
            )
            logger.warning("Pending graph cleanup reported failure for %s: %s", project_id, error)
            return
    except Exception as e:
        await context.run_db(
            context.storage.record_projection_cleanup_failure,
            project_id,
            "graph",
            str(e),
        )
        logger.warning("Pending graph cleanup failed for %s: %s", project_id, e, exc_info=True)
        return

    await context.run_db(context.storage.clear_projection_cleanup_pending, project_id, "graph")


async def _retry_pending_vector_cleanup(context: CodeIndexContext, project_id: str) -> None:
    if not context.config.embedding_enabled or context.gcode_gateway is None:
        await context.run_db(
            context.storage.record_projection_cleanup_failure,
            project_id,
            "vector",
            "vector cleanup unavailable",
        )
        return

    project = await context.run_db(context.storage.get_project_stats, project_id)
    if project is None or not project.root_path:
        await context.run_db(context.storage.clear_projection_cleanup_pending, project_id, "vector")
        return

    root = Path(project.root_path).expanduser()
    try:
        result = await context.gcode_gateway.vector_clear(root)
        if not result.get("success", True):
            raise RuntimeError(result.get("error", "gcode vector clear failed"))
    except Exception as e:
        await context.run_db(
            context.storage.record_projection_cleanup_failure,
            project_id,
            "vector",
            str(e),
        )
        logger.warning("Pending vector cleanup failed for %s: %s", project_id, e, exc_info=True)
        return

    await context.run_db(context.storage.clear_projection_cleanup_pending, project_id, "vector")


async def _label_unlabeled_communities(
    context: CodeIndexContext,
    project: Any,
    labeler: CommunityLabeler,
    batch_size: int,
) -> None:
    """Name import communities whose membership changed since they were last labeled."""
    communities = await context.run_db(
        context.storage.get_unlabeled_communities,
        project.id,
        limit=batch_size,
    )
    if not communities:
        return
    try:
        await labeler.label_batch(
            project.id,
            communities,
            storage=context.storage,
            run_db=context.run_db,
        )
    except Exception:
        logger.exception("Community labeling failed for project %s", project.id)


async def _summarize_unsummarized(
    context: CodeIndexContext,
    project: Any,
    summarizer: SymbolSummarizer,
    batch_size: int,
) -> None:
    """Generate summaries for symbols that don't have one yet."""
    symbols = await context.run_db(
        context.storage.get_unsummarized_symbols,
        project.id,
        limit=batch_size,
    )
    if not symbols:
        return

    root = Path(project.root_path)
    source_by_symbol_id = await asyncio.to_thread(_read_symbol_sources, root, symbols)

    def read_source(symbol: Any) -> str | None:
        return source_by_symbol_id.get(symbol.id)

    results = await summarizer.summarize_batch(symbols, read_source)
    attempted_symbol_ids = {
        symbol.id for symbol in symbols if source_by_symbol_id.get(symbol.id) is not None
    }
    content_hash_by_symbol_id = {symbol.id: symbol.content_hash for symbol in symbols}
    failed_symbols = [
        (symbol_id, content_hash_by_symbol_id[symbol_id])
        for symbol_id in sorted(attempted_symbol_ids - set(results))
    ]
    if failed_symbols:
        await context.run_db(context.storage.mark_symbol_summaries_attempted, failed_symbols)
        logger.warning(
            "Summary generation failed for %s/%s symbol(s) in project %s",
            len(failed_symbols),
            len(attempted_symbol_ids),
            project.id,
        )

    await _update_symbol_summaries(context, results, content_hash_by_symbol_id)

    if results:
        logger.debug(
            "Generated %s summaries for %s (%s skipped/failed)",
            len(results),
            project.id,
            len(symbols) - len(results),
        )


def _read_symbol_sources(root: Path, symbols: list[Any]) -> dict[str, str | None]:
    return {symbol.id: _read_symbol_source(root, symbol) for symbol in symbols}


async def _update_symbol_summaries(
    context: CodeIndexContext,
    results: dict[str, str],
    content_hash_by_symbol_id: dict[str, str],
    *,
    concurrency: int = _SUMMARY_DB_WRITE_CONCURRENCY,
) -> None:
    """Persist generated summaries with bounded DB write concurrency."""
    semaphore = asyncio.Semaphore(concurrency)

    async def update_one(symbol_id: str, summary: str) -> None:
        async with semaphore:
            content_hash = content_hash_by_symbol_id.get(symbol_id)
            if content_hash is None:
                return
            await context.run_db(
                context.storage.update_symbol_summary,
                symbol_id,
                content_hash,
                summary,
            )

    items = list(results.items())
    write_results = await asyncio.gather(
        *(update_one(symbol_id, summary) for symbol_id, summary in items),
        return_exceptions=True,
    )
    for (symbol_id, _summary), result in zip(items, write_results, strict=True):
        if isinstance(result, asyncio.CancelledError):
            raise result
        if isinstance(result, BaseException):
            logger.warning("Failed to persist summary for symbol %s: %s", symbol_id, result)


def _read_symbol_source(root: Path, symbol: Any) -> str | None:
    """Read symbol source from disk."""
    full_path = root / symbol.file_path
    if not full_path.exists():
        return None
    try:
        lines = full_path.read_text(encoding="utf-8", errors="replace").splitlines()
        # line_start/line_end are 1-indexed
        start = max(0, symbol.line_start - 1)
        end = symbol.line_end
        return "\n".join(lines[start:end])
    except OSError:
        return None
