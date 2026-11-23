"""Storage and configuration setup for GobbyRunner."""

from __future__ import annotations

import asyncio
import logging
import os
from concurrent.futures import CancelledError, Future
from pathlib import Path
from typing import TYPE_CHECKING, Any, cast
from uuid import UUID

from gobby.config._loading import bootstrap_overlaid_config as bootstrap_overlaid_config
from gobby.config.app import DaemonConfig
from gobby.config.bootstrap import load_bootstrap, resolve_bootstrap_path
from gobby.paths import get_gobby_home
from gobby.runner_init.helpers import (
    _ensure_headless_settings,
    ensure_machine_identity,
    init_hub_database,
)
from gobby.shutdown_intent import ShutdownIntent
from gobby.storage.api_keys import ensure_local_api_key
from gobby.storage.concurrency import CoverageExecutor, resolve_database_concurrency
from gobby.storage.concurrency_watchdog import DatabaseSaturationWatchdog
from gobby.storage.executor import DatabaseExecutor
from gobby.storage.session_tasks import SessionTaskManager
from gobby.storage.sessions import SessionManager
from gobby.storage.sessions._constants import ensure_system_session
from gobby.storage.tasks import LocalTaskManager
from gobby.telemetry import init_telemetry
from gobby.telemetry.logging import setup_file_logging
from gobby.utils.datetime import require_stored_datetime
from gobby.utils.machine_id import get_machine_id
from gobby.worktrees.executor import WorktreeDeleteExecutor

if TYPE_CHECKING:
    from gobby.runner import GobbyRunner

logger = logging.getLogger(__name__)


class StartRefusal(RuntimeError):
    """Deterministic startup refusal that needs operator recovery."""


def bundled_content_refusal(runner: GobbyRunner) -> str | None:
    """Return the dev-mode refusal for dirty bundled content, or ``None``.

    It asks Git, so daemon startup runs it off the event loop (#22829), and it
    must precede every bundled publish in init_startup_content.
    """
    from gobby.paths import get_install_dir
    from gobby.sync.integrity import dirty_bundled_content_refusal
    from gobby.utils.dev import is_dev_mode

    if not is_dev_mode(Path.cwd()):
        return None
    return dirty_bundled_content_refusal(get_install_dir(), database=runner.database)


def run_startup_content_sync(runner: GobbyRunner) -> None:
    """Sync installed workflow files before migrating rule delivery dispositions."""
    from gobby.skills.project_sync import sync_project_skills
    from gobby.sync_registry import (
        migrate_rule_delivery_dispositions,
        sync_bundled_content_to_db,
    )
    from gobby.utils.dev import is_dev_mode
    from gobby.worker.gate import current_content_steps
    from gobby.workflows.delivery_disposition import RuleDispositionMigrationError
    from gobby.workflows.imports import sync_imported_workflows

    # A worker initialize request may skip the two optional steps; with no gate both run.
    steps = current_content_steps()
    runner._dev_mode = is_dev_mode(Path.cwd())
    if runner._dev_mode and steps.sync_bundled:
        sync_result = sync_bundled_content_to_db(runner.database)
        total = sync_result["total_synced"]
        if total > 0:
            logger.info("Dev mode: synced %s bundled items on startup", total)

    # Files landed in registered main checkouts become active on restart in
    # both dev and installed mode. The importer logs and skips malformed files.
    if steps.import_landed:
        sync_imported_workflows(runner.database)
    # Skill folders under registered checkouts follow the same startup rule.
    sync_project_skills(runner.database)

    result = migrate_rule_delivery_dispositions(runner.database)
    if not result.get("success"):
        diagnostics = [str(item) for item in (result.get("errors") or [])]
        raise RuleDispositionMigrationError(
            diagnostics or ["rule delivery disposition migration failed"]
        )


def init_runtime_capacity(runner: GobbyRunner) -> None:
    """Size runtime capacity from the initial active configuration epoch."""
    from gobby.storage.hub.postgres import PostgresHubDatabase

    postgres_database = cast(PostgresHubDatabase, runner.database)
    database_capacity = postgres_database.server_capacity()
    runner.database_concurrency = resolve_database_concurrency(
        runner.startup_config.database_concurrency,
        database_capacity,
        cpu_count=os.process_cpu_count() or 1,
    )
    postgres_database.resize_pool(runner.database_concurrency.pool_max_size)
    runner.db_executor = DatabaseExecutor(
        max_workers=runner.database_concurrency.executor_max_workers
    )
    runner.worktree_delete_executor = WorktreeDeleteExecutor(max_workers=4)
    runner.coverage_executor = CoverageExecutor(
        max_concurrency=runner.database_concurrency.coverage_max_concurrency
    )
    if runner.database_concurrency.hardware_warning is not None:
        logger.warning(runner.database_concurrency.hardware_warning)
    logger.info("Database concurrency: %s", runner.database_concurrency.as_dict())

    init_telemetry(
        runner.startup_config.telemetry,
        runner.startup_config.logging,
        verbose=runner.verbose,
    )
    runner.database_watchdog = DatabaseSaturationWatchdog(
        postgres_database,
        runner.db_executor,
        runner.coverage_executor,
        runner.database_concurrency,
    )
    runner.database_watchdog.start()


def init_storage_and_config(runner: GobbyRunner, config_path: Path | None, verbose: bool) -> None:
    """Run phase 1 synchronously; GobbyRunner.create runs the refusal off the loop."""
    open_storage_and_config(runner, config_path, verbose)
    if refusal := bundled_content_refusal(runner):
        raise StartRefusal(refusal)
    init_startup_content(runner)


def open_storage_and_config(
    runner: GobbyRunner,
    config_path: Path | None,
    verbose: bool,
    *,
    broadcast_loop: asyncio.AbstractEventLoop | None = None,
) -> None:
    """Initialize config, telemetry, database, secrets, and core managers."""
    if config_path is not None and not config_path.exists():
        raise FileNotFoundError(
            f"Config file not found: {config_path}. "
            f"Use 'gobby install' to create bootstrap.yaml, "
            f"or omit --config to use the default path (~/.gobby/bootstrap.yaml)."
        )
    runner._config_file = str(config_path) if config_path else None
    runner.bootstrap_config = load_bootstrap(
        runner._config_file,
        resolve_database_url=True,
    )
    runner.verbose = verbose

    bootstrap_defaults = DaemonConfig.model_validate(runner.bootstrap_config.to_config_dict())
    setup_file_logging(bootstrap_defaults.logging, verbose=verbose)

    runner.machine_id = get_machine_id()

    _ensure_headless_settings()

    runner._shutdown_requested = False
    runner._shutdown_intent = ShutdownIntent.STOP
    runner._drain_terminals_on_shutdown = False
    runner._metrics_cleanup_task = None
    runner._tool_results_cleanup_task = None
    runner._workflow_audit_cleanup_task = None
    runner._vector_rebuild_task = None
    runner._sandbox_run_root_sweep_task = None
    runner._zombie_messages_task = None
    runner._span_cleanup_task = None
    runner._unmodeled_observations_cleanup_task = None
    runner._loop_progress_cleanup_task = None
    runner._metrics_archive_task = None
    runner._model_metadata_refresh_task = None
    runner._provider_capability_refresh_task = None
    runner._generation_endpoint_health_task = None
    runner._metric_snapshot_task = None
    runner._resource_monitor_task = None
    runner._hook_inbox_task = None
    runner._hook_quarantine_retention_task = None
    runner._hook_receipt_retention_task = None
    runner._bin_freshness_task = None
    runner._expired_isolation_task = None
    runner._composer_ledger_task = None
    runner._pending_tasks = set()

    runner.database = init_hub_database(runner.bootstrap_config)
    _verify_worker_schema(runner.bootstrap_config.database_url)
    # Runs receive DB-default timestamps. Freeze eligibility on that same clock,
    # before services or HTTP admission, even when the daemon host clock differs.
    startup_clock = runner.database.fetchone("SELECT clock_timestamp() AS started_at")
    if startup_clock is None:
        raise RuntimeError("database startup clock is unavailable")
    runner.started_at = require_stored_datetime(startup_clock["started_at"], "started_at")
    if runner.machine_id is None:
        raise RuntimeError("local machine identity is unavailable")
    runner.machine_id = ensure_machine_identity(runner.database, runner.machine_id)
    try:
        ensure_local_api_key(
            runner.database, runner.machine_id, resolve_bootstrap_path(runner._config_file)
        )
    except Exception as exc:
        # Non-fatal: the next start retries; gobby install reports the failure.
        logger.warning("Local API key adoption failed: %s", exc, exc_info=True)
    ensure_system_session(runner.database)
    from gobby.storage.managed_credentials import ManagedCredentialManager

    runner.managed_credential_manager = ManagedCredentialManager(
        database=runner.database,
        machine_id=UUID(runner.machine_id),
        runtime_root=get_gobby_home() / "runtime" / "managed-executions",
    )
    from gobby.storage.hub.postgres import PostgresHubDatabase
    from gobby.storage.secrets import SecretStore

    runner.secret_store = SecretStore(runner.database)
    runner.secret_store.ensure_ready()
    postgres_database = cast(PostgresHubDatabase, runner.database)
    from gobby.ai.embedding_switch import managed_embedding_projection
    from gobby.config.runtime import ConfigRuntime
    from gobby.config.runtime_active_state import ActiveStatePublisher
    from gobby.deployment import deployment_token
    from gobby.storage.config_notifications import ConfigNotificationListener
    from gobby.storage.config_repository import ConfigRepository

    config_repository = ConfigRepository(
        runner.database,
        secret_store=runner.secret_store,
    )
    config_repository.reconcile_registry()
    stored_config = config_repository.read()
    runner.startup_config = bootstrap_overlaid_config(
        config_repository.runtime_candidate(
            dict(stored_config.overrides), stored_config.secret_bindings
        ),
        runner.bootstrap_config,
    )
    runner.config_runtime = ConfigRuntime(
        config_repository,
        notification_source=ConfigNotificationListener(
            postgres_database.open_runtime_async_connection,
        ),
        managed_resolver=lambda snapshot: managed_embedding_projection(snapshot),
        active_state_publisher=ActiveStatePublisher(
            runner.database, runner.secret_store, deployment_token()
        ),
    )
    from gobby.storage.definitions.notifications import DefinitionRevisionListener
    from gobby.storage.definitions.revisions import fetch_persistent_revisions

    runner.definition_revision_listener = DefinitionRevisionListener(
        postgres_database.open_runtime_async_connection,
        fetch_revisions=lambda: fetch_persistent_revisions(runner.database),
    )
    runner.session_manager = SessionManager(runner.database)
    runner.task_manager = LocalTaskManager(runner.database)
    runner.session_task_manager = SessionTaskManager(runner.database)

    from gobby.storage.spans import SpanStorage

    runner.span_storage = SpanStorage(runner.database)

    if runner.startup_config.telemetry and runner.startup_config.telemetry.traces_enabled:
        from gobby.telemetry.providers import add_span_storage_exporter

        broadcast_loop = broadcast_loop or asyncio.get_running_loop()

        def _broadcast_proxy(span: dict[str, Any]) -> None:
            """Proxy for trace event broadcasting via WebSocket."""
            if hasattr(runner, "websocket_server") and runner.websocket_server:
                broadcast = runner.websocket_server.broadcast_trace_event(span)
                try:
                    future = asyncio.run_coroutine_threadsafe(broadcast, broadcast_loop)
                except RuntimeError as e:
                    broadcast.close()
                    logger.debug("Trace broadcast skipped (daemon loop unavailable): %s", e)
                    return

                def _log_broadcast_result(done_future: Future[None]) -> None:
                    try:
                        done_future.result()
                    except CancelledError:
                        logger.debug("Trace broadcast task cancelled")
                    except Exception:
                        logger.exception("Trace broadcast task failed")

                future.add_done_callback(_log_broadcast_result)

        add_span_storage_exporter(runner.span_storage, broadcast_callback=_broadcast_proxy)
        logger.debug("Local span storage exporter wired to OTel")


def _verify_worker_schema(database_url: str | None) -> None:
    """In the worker form, verify the schema the storage phase just applied.

    The full runner verifies before create and runs this phase with no gate, so it returns at
    once there. A verify refusal is a StartRefusal; any other schema contract error propagates.
    """
    from gobby.worker.gate import worker_gate_active

    if not worker_gate_active():
        return
    from gobby.storage.schema_contract import SchemaVerifyRefusal, verify_schema

    if database_url is None:
        raise RuntimeError("bootstrap database_url is required for runtime authority")
    try:
        verify_schema(database_url)
    except SchemaVerifyRefusal as exc:
        raise StartRefusal(str(exc)) from exc


def init_startup_content(runner: GobbyRunner) -> None:
    """Publish bundled content, then build the prompt, skill, and hub managers."""
    run_startup_content_sync(runner)

    from gobby.storage.prompts import LocalPromptManager

    runner.prompt_manager = LocalPromptManager(runner.database, dev_mode=runner._dev_mode)

    from gobby.storage.skills import LocalSkillManager

    runner.skill_manager = LocalSkillManager(runner.database)

    runner.hub_manager = None
    try:
        from gobby.skills.hubs import (
            ClaudePluginsProvider,
            ClawdHubProvider,
            GitHubCollectionProvider,
            GitHubTopicProvider,
            HubManager,
            SkillsMPProvider,
        )
        from gobby.skills.hubs.manager import resolve_hub_api_keys

        skills_config = runner.startup_config.skills
        api_keys = resolve_hub_api_keys(skills_config.hubs, runner.secret_store)

        runner.hub_manager = HubManager(configs=skills_config.hubs, api_keys=api_keys)
        runner.hub_manager.register_provider_factory("clawdhub", ClawdHubProvider)
        runner.hub_manager.register_provider_factory("skillsmp", SkillsMPProvider)
        runner.hub_manager.register_provider_factory("github-collection", GitHubCollectionProvider)
        runner.hub_manager.register_provider_factory("github-topic", GitHubTopicProvider)
        runner.hub_manager.register_provider_factory("claude-plugins", ClaudePluginsProvider)
        runner.hub_manager._skill_description_config = runner.startup_config.skill_description
        logger.debug("HubManager initialized with %s hubs", len(skills_config.hubs))
    except Exception as e:
        logger.warning("Failed to initialize HubManager: %s", e, exc_info=True)
