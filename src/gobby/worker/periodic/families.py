"""Periodic groups of the family refresh loops.

Each group runs one iteration of its loop per attempt, on the long-lived instances the runner
holds, with the loop's own callees, catch sets and log lines:

- model metadata refresh (``runner_model_metadata_refresh``): fetch the registry, replace the
  cache, then audit coverage. No models or a failed write ends the iteration with the cache
  kept, so the later steps do nothing; an audit failure is caught. The fetch has no catch, as
  in the loop, but where its exception ends the loop's task for good, here it ends the attempt
  ``ok: false`` with the cache kept, and the next attempt fetches again a day later.
- provider capability refresh (``CapabilityRefreshCoordinator.run``): one ``refresh_all``.
- MCP OAuth keepalive (``oauth_keepalive_loop``): one pass over the runner's MCP manager
  and its server registry, its failure caught. In a worker the create-time keepalive task is
  not scheduled, so this step is the only keepalive.
- code-index maintenance (``code_index_maintenance_loop``): one pass with the attempt's
  code-index config, its failure caught; the missing-root observations carry across attempts.
- service health: one bounded ping of the graph service, which marks ``falkordb`` in the
  runner's ``degraded_services`` or clears it. ``/api/health`` reads that set and does no I/O.
  It has no loop outside the worker. Without a configured password it clears the mark and
  does not ping.

The gates the starters check once are checked when the groups are built: a node runner builds
no hub-only group, code-index maintenance included (its starter follows the hub-only BM25
startup phase), capability refresh needs its service and ``refresh_enabled``, and code-index
maintenance needs ``code_index.enabled`` and the runner's code indexer. The BM25 gate needs
the database, so the first attempt checks it with the startup phase's own verify-and-repair
when the runner holds no BM25 record yet; once the record is unhealthy no pass runs, as the
starter then starts none.
"""

from __future__ import annotations

import asyncio
import logging
from collections.abc import Callable
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any, cast

from gobby import runner_model_metadata_refresh, runner_startup_code_index
from gobby.code_index import maintenance as code_index_maintenance
from gobby.config.code_index import CodeIndexConfig
from gobby.llm import model_registry
from gobby.llm.model_registry import ModelInfo
from gobby.mcp_proxy import oauth_keepalive
from gobby.memory.falkor_client import FalkorClient
from gobby.providers.capabilities.refresh import CapabilityRefreshCoordinator
from gobby.worker.periodic.runtime import GroupDef, StepContext, StepDef
from gobby.worker.periodic.schedule import FixedDelay, Immediate

if TYPE_CHECKING:
    from gobby.code_index.community_labeler import CommunityLabeler
    from gobby.code_index.summarizer import SymbolSummarizer
    from gobby.runner import GobbyRunner

logger = logging.getLogger(__name__)

MODEL_METADATA = "model-metadata-refresh"
CAPABILITY_REFRESH = "provider-capability-refresh"
OAUTH_KEEPALIVE = "mcp-oauth-keepalive"
CODE_INDEX = "code-index-maintenance"
SERVICE_HEALTH = "service-health"

GRAPH_SERVICE = "falkordb"
GRAPH_PING_TIMEOUT_SECONDS = 5.0
SERVICE_HEALTH_INTERVAL_SECONDS = 60
# The worker's one live probe, until its client has closed; asyncio keeps only a weak
# reference to a task.
_GRAPH_PINGS: set[asyncio.Task[bool]] = set()


async def _no_capture() -> object:
    return None


def _fixed_delay_ms(seconds: float) -> Callable[[object], int]:
    delay_ms = round(seconds * 1000)
    return lambda captured: delay_ms


def _active_config(owner: object) -> Any:
    """The owner's active daemon config, or None when it has no config runtime."""
    capture = getattr(getattr(owner, "config_runtime", None), "capture", None)
    if not callable(capture):
        return None
    return capture().snapshot.active


def _node_mode(owner: object) -> bool:
    run_mode = getattr(getattr(owner, "bootstrap_config", None), "run_mode", None)
    return callable(run_mode) and run_mode() == "node"


def _server_services(owner: object) -> object:
    return getattr(getattr(owner, "http_server", None), "services", None)


# Model metadata refresh.


@dataclass(slots=True)
class _Refresh:
    """One attempt's progress: the fetched models, and whether the cache was replaced."""

    models: list[ModelInfo] | None = None
    replaced: bool = False


def _as_refresh(captured: object) -> _Refresh:
    if not isinstance(captured, _Refresh):
        raise TypeError(f"{MODEL_METADATA} capture has type {type(captured).__name__}")
    return captured


class _ModelMetadata:
    """``refresh_model_metadata_once`` split at its three callees."""

    def __init__(self, database: Any, coverage_auditor: Any) -> None:
        self._database = database
        self._coverage_auditor = coverage_auditor

    @staticmethod
    async def capture() -> _Refresh:
        return _Refresh()

    async def fetch_models(self, context: StepContext) -> None:
        refresh = _as_refresh(context.capture)
        # The loop's callee, read from the module that defines and exports it.
        models = await model_registry.fetch_models_async()
        if not models:
            logger.warning("Model metadata refresh returned no models; retaining cached metadata")
            return
        refresh.models = models

    async def replace_model_metadata(self, context: StepContext) -> None:
        refresh = _as_refresh(context.capture)
        if not refresh.models:
            return
        try:
            inserted = await runner_model_metadata_refresh.replace_model_metadata_async(
                self._database, refresh.models
            )
        except asyncio.CancelledError:
            raise
        except Exception:
            logger.exception("Model metadata refresh write failed; retaining cached metadata")
            return
        logger.debug("Refreshed model metadata cache with %s models", inserted)
        refresh.replaced = True

    async def coverage_audit(self, context: StepContext) -> None:
        refresh = _as_refresh(context.capture)
        if not refresh.replaced or self._coverage_auditor is None:
            return
        try:
            await self._coverage_auditor.audit_async()
        except asyncio.CancelledError:
            raise
        except Exception:
            logger.exception("Provider model metadata coverage audit failed after registry refresh")


def _model_metadata_group(owner: object) -> GroupDef:
    refresh = _ModelMetadata(
        getattr(owner, "database", None),
        getattr(_server_services(owner), "model_metadata_coverage_auditor", None),
    )
    return GroupDef(
        name=MODEL_METADATA,
        steps=(
            StepDef(name="fetch-models", body=refresh.fetch_models, skip_rest_on_error=True),
            StepDef(
                name="replace-model-metadata",
                body=refresh.replace_model_metadata,
                skip_rest_on_error=True,
            ),
            StepDef(name="coverage-audit", body=refresh.coverage_audit),
        ),
        first_run=Immediate(),
        capture=refresh.capture,
        next_delay_ms=_fixed_delay_ms(
            runner_model_metadata_refresh.MODEL_METADATA_REFRESH_INTERVAL_SECONDS
        ),
    )


# Provider capability refresh.


def _capability_group(owner: object, config: Any) -> GroupDef | None:
    service = getattr(_server_services(owner), "provider_capability_service", None)
    if not isinstance(service, CapabilityRefreshCoordinator):
        return None
    if config is None or not config.provider_capabilities.refresh_enabled:
        return None

    async def refresh_all(context: StepContext) -> None:
        await service.refresh_all()

    return GroupDef(
        name=CAPABILITY_REFRESH,
        steps=(StepDef(name="provider-capability-refresh", body=refresh_all),),
        first_run=Immediate(),
        capture=_no_capture,
        next_delay_ms=_fixed_delay_ms(service._interval_seconds),
    )


# MCP OAuth keepalive.


def _keepalive_group(owner: object) -> GroupDef:
    async def keepalive(context: StepContext) -> None:
        # The manager the runner set at construction; a configuration rebuild builds a new
        # manager but never reassigns this attribute. The pass reads only the manager's
        # ``mcp_db_manager``, which is the runner's own and shared by every rebuilt manager,
        # so this manager lists the same servers the current one would.
        try:
            await oauth_keepalive.refresh_due_oauth_servers(getattr(owner, "mcp_proxy", None))
        except Exception:
            logger.exception("OAuth keep-alive pass failed")

    return GroupDef(
        name=OAUTH_KEEPALIVE,
        steps=(StepDef(name="oauth-keepalive", body=keepalive),),
        first_run=Immediate(),
        capture=_no_capture,
        next_delay_ms=_fixed_delay_ms(oauth_keepalive.KEEPALIVE_TICK_SECONDS),
    )


# Code-index maintenance.


def _summarizer(owner: object, config: CodeIndexConfig) -> SymbolSummarizer | None:
    """The start-time summarizer, built as the code-index starter builds it."""
    if not config.symbol_summary.enabled:
        return None
    from gobby.code_index.summarizer import SymbolSummarizer

    text_generation = getattr(owner, "text_generation_service", None)
    try:
        if text_generation is None:
            logger.warning("Skipping SymbolSummarizer: text generation service unavailable")
            return None
        return SymbolSummarizer(text_generation, config)
    except Exception as e:
        logger.warning("Failed to create SymbolSummarizer: %s", e)
        return None


def _community_labeler(owner: object, config: CodeIndexConfig) -> CommunityLabeler | None:
    """The start-time community labeler, built as the code-index starter builds it."""
    if not config.community_label.enabled:
        return None
    from gobby.code_index.community_labeler import CommunityLabeler

    text_generation = getattr(owner, "text_generation_service", None)
    try:
        if text_generation is None:
            logger.warning("Skipping CommunityLabeler: text generation service unavailable")
            return None
        return CommunityLabeler(
            text_generation,
            config,
            decisions_resolver=lambda: _active_config(owner).ai.decisions,
        )
    except Exception as e:
        logger.warning("Failed to create CommunityLabeler: %s", e)
        return None


def _as_code_index_config(captured: object) -> CodeIndexConfig:
    if not isinstance(captured, CodeIndexConfig):
        raise TypeError(f"{CODE_INDEX} capture has type {type(captured).__name__}")
    return captured


def _code_index_group(owner: object, config: Any) -> GroupDef | None:
    context = getattr(owner, "code_indexer", None)
    if context is None or config is None or not config.code_index.enabled:
        return None
    summarizer = _summarizer(owner, config.code_index)
    community_labeler = _community_labeler(owner, config.code_index)
    # Carried across attempts, as the loop carries it across iterations.
    missing_root_observations: dict[str, int] = {}
    bm25: list[bool] = []

    async def capture() -> CodeIndexConfig:
        return _as_code_index_config(_active_config(owner).code_index)

    async def bm25_ready() -> bool:
        """The BM25 gate, checked once: the runner's record, else the startup phase's check."""
        if not bm25:
            verification = getattr(owner, "code_index_bm25_verification", None)
            if verification is None:
                runner = cast("GobbyRunner", owner)
                bm25.append(await runner_startup_code_index._repair_code_index_bm25(runner, None))
            else:
                bm25.append(bool(verification["healthy"]))
        return bm25[0]

    async def maintenance(step: StepContext) -> None:
        active = _as_code_index_config(step.capture)
        if not await bm25_ready():
            return
        try:
            await code_index_maintenance._run_maintenance(
                context,
                summarizer,
                active.symbol_summary.batch_size,
                missing_root_observations=missing_root_observations,
                community_labeler=community_labeler,
                community_label_batch_size=active.community_label.batch_size,
            )
        except Exception as e:
            logger.exception("Code index maintenance error: %s", e)

    def next_delay_ms(captured: object) -> int:
        return _as_code_index_config(captured).maintenance_interval_seconds * 1000

    return GroupDef(
        name=CODE_INDEX,
        steps=(StepDef(name="code-index-maintenance", body=maintenance),),
        # One interval after the schedule, so a worker boot never starts a full reindex at once.
        first_run=FixedDelay(config.code_index.maintenance_interval_seconds * 1000),
        capture=capture,
        next_delay_ms=next_delay_ms,
    )


async def _ping_graph(falkor: Any) -> bool:
    client = FalkorClient(
        host=falkor.host,
        port=falkor.port,
        password=falkor.password,
        graph_name=falkor.graph_name,
        timeout=5.0,
    )
    try:
        return await client.ping()
    finally:
        await client.close()


def _graph_ping_ended(ping: asyncio.Task[bool]) -> None:
    """Release the task and read its error, which asyncio would otherwise log in full."""
    _GRAPH_PINGS.discard(ping)
    if not ping.cancelled() and (error := ping.exception()) is not None:
        # The client holds the password, so its error text never reaches a log.
        logger.debug("Graph service ping failed: %s", type(error).__name__)


async def _graph_answers(falkor: Any) -> bool:
    """Whether the graph service answers one ping within the bound, on a fresh connection.

    ``asyncio.wait`` returns at the bound even when the cancelled client is stuck closing;
    ``asyncio.timeout`` would wait for that cleanup. While an earlier probe is still closing,
    the service counts as not answering and no second probe opens.
    """
    if _GRAPH_PINGS:
        return False
    ping = asyncio.create_task(_ping_graph(falkor), name="graph-ping")
    _GRAPH_PINGS.add(ping)
    ping.add_done_callback(_graph_ping_ended)
    try:
        done, _ = await asyncio.wait({ping}, timeout=GRAPH_PING_TIMEOUT_SECONDS)
    finally:
        ping.cancel()
    return bool(done) and not ping.cancelled() and ping.exception() is None and ping.result()


def _service_health_group(owner: object) -> GroupDef:
    async def graph_ping(context: StepContext) -> None:
        degraded: set[str] = cast("GobbyRunner", owner).degraded_services
        # Read on every pass, so a configuration change needs no restart.
        falkor = _active_config(owner).databases.falkordb
        if not falkor.password or await _graph_answers(falkor):
            degraded.discard(GRAPH_SERVICE)
            return
        if GRAPH_SERVICE not in degraded:
            logger.warning("The graph service does not answer; health reports it degraded")
        degraded.add(GRAPH_SERVICE)

    return GroupDef(
        name=SERVICE_HEALTH,
        steps=(StepDef(name="graph-ping", body=graph_ping),),
        first_run=Immediate(),
        capture=_no_capture,
        next_delay_ms=_fixed_delay_ms(SERVICE_HEALTH_INTERVAL_SECONDS),
    )


def groups(owner: object) -> tuple[GroupDef, ...]:
    """This module's groups, bound to ``owner``'s long-lived instances."""
    config = _active_config(owner)
    built: list[GroupDef | None] = []
    hub = not _node_mode(owner)
    if hub:
        built.append(_model_metadata_group(owner))
        built.append(_capability_group(owner, config))
    built.append(_keepalive_group(owner))
    if hub:
        built.append(_code_index_group(owner, config))
        built.append(_service_health_group(owner))
    return tuple(definition for definition in built if definition is not None)
