"""Gobby Daemon Runner.

GobbyRunner is the main entry point for the daemon. Initialization and
lifecycle logic are extracted into the runner_init package and the
runner_lifecycle modules to keep this module focused on the public API.

Related modules:
- runner_init/ — component wiring, dependency injection, service setup
- runner_lifecycle.py — daemon lifecycle compatibility and orchestration
- runner_broadcasting.py — WebSocket event broadcasting
- runner_maintenance/ — background maintenance tasks, signal handling
"""

from __future__ import annotations

import asyncio
import logging
import os
import sys
from collections.abc import Callable
from datetime import datetime
from pathlib import Path
from typing import TYPE_CHECKING, Any, Self

from gobby.shutdown_intent import ShutdownIntent
from gobby.utils.git import disable_optional_git_locks
from gobby.utils.logging import silence_http_client_loggers

if TYPE_CHECKING:
    from gobby.adapters.codex_impl.client import CodexAppServerClient
    from gobby.agents.attention_metadata import AttentionMetadataStore
    from gobby.agents.detection.registry import DetectionManifestRegistry
    from gobby.agents.lifecycle_monitor import AgentLifecycleMonitor
    from gobby.agents.runner import AgentRunner
    from gobby.ai import TextGenerationService, ToolChatService
    from gobby.code_index.nightly_repair import CodeIndexNightlyRepairer
    from gobby.code_index.prune import CodeIndexPruner
    from gobby.config.app import DaemonConfig
    from gobby.config.bootstrap import BootstrapConfig
    from gobby.config.runtime import ConfigRuntime
    from gobby.config.terminal_host import TerminalHostConfig
    from gobby.config.terminals import TerminalConfig
    from gobby.events.completion_registry import CompletionEventRegistry
    from gobby.events.coordination_waits import CoordinationWaitService
    from gobby.events.wake import WakeDispatcher
    from gobby.events.wake_recovery import WakeReplayCoordinator
    from gobby.feedback.service import FeedbackReviewService
    from gobby.llm import LLMService
    from gobby.mcp_proxy.manager import MCPClientManager
    from gobby.mcp_proxy.metrics import ToolMetricsManager
    from gobby.mcp_proxy.metrics_events import MetricsEventStore
    from gobby.memory.dream.coordinator import MemoryDreamCoordinator
    from gobby.memory.manager import MemoryManager
    from gobby.memory.vectorstore import VectorStore
    from gobby.runner_pid_file import PidOwnershipResolution
    from gobby.runtime_grants.lease_view import RuntimeLeaseView
    from gobby.scheduler.executor import CronExecutor
    from gobby.scheduler.scheduler import CronScheduler
    from gobby.servers.http import HTTPServer
    from gobby.servers.websocket.server import WebSocketServer
    from gobby.sessions.lifecycle import SessionLifecycleManager
    from gobby.sessions.processor import SessionMessageProcessor
    from gobby.storage.attention import AttentionStateManager
    from gobby.storage.clones import LocalCloneManager
    from gobby.storage.concurrency import CoverageExecutor, DatabaseConcurrencyResolution
    from gobby.storage.concurrency_watchdog import DatabaseSaturationWatchdog
    from gobby.storage.cron import CronJobStorage
    from gobby.storage.definitions.notifications import DefinitionRevisionListener
    from gobby.storage.executor import DatabaseExecutor
    from gobby.storage.hub.protocol import HubDatabase
    from gobby.storage.managed_credentials import ManagedCredentialManager
    from gobby.storage.mcp import LocalMCPManager
    from gobby.storage.pipelines import LocalPipelineExecutionManager
    from gobby.storage.prompts import LocalPromptManager
    from gobby.storage.secrets import SecretStore
    from gobby.storage.session_tasks import SessionTaskManager
    from gobby.storage.sessions import SessionManager
    from gobby.storage.skills import LocalSkillManager
    from gobby.storage.spans import SpanStorage
    from gobby.storage.tasks import LocalTaskManager
    from gobby.storage.terminals import TerminalManager
    from gobby.storage.workspaces import WorkspaceManager
    from gobby.storage.worktrees import LocalWorktreeManager
    from gobby.sync.memories import MemoryBackupManager
    from gobby.terminals import TerminalRuntimeRegistry
    from gobby.terminals.host_manager import TerminalHostManager
    from gobby.terminals.services import TerminalServices
    from gobby.worker.channel import WorkerBoot
    from gobby.workflows.pipeline_executor import PipelineExecutor
    from gobby.workflows.pipeline_loader import PipelineLoader
    from gobby.worktrees.executor import WorktreeDeleteExecutor
    from gobby.worktrees.git import WorktreeGitManager

os.environ["TOKENIZERS_PARALLELISM"] = "false"

# Daemon git reads must never take the optional index lock: a `git status`
# killed on timeout mid index-refresh leaves `.git/index.lock` behind and
# blocks every commit in the shared checkout (#21055).
disable_optional_git_locks()

# Strip Claude Code session marker so SDK subprocess calls don't fail with
# "cannot be launched inside another Claude Code session" when the daemon
# was started/restarted from within a Claude Code session.
os.environ.pop("CLAUDECODE", None)

silence_http_client_loggers()

logger = logging.getLogger(__name__)

RETIRED_RUNNER_REFUSAL = "The Python runner has been retired. Start Gobby through gdaemon."


async def _run_blocking_startup_phase(
    function: Callable[..., None], *args: Any, **kwargs: Any
) -> None:
    worker = asyncio.create_task(asyncio.to_thread(function, *args, **kwargs))
    try:
        await asyncio.shield(worker)
    finally:
        while not worker.done():
            try:
                await asyncio.shield(worker)
            except asyncio.CancelledError:
                continue


class GobbyRunner:
    """Runner for Gobby daemon.

    Attributes are set by the phase functions in runner_init.py.
    Declared here so mypy can see them.
    """

    # Phase 1: storage & config (init_storage_and_config)
    _config_file: str | None
    startup_config: DaemonConfig
    bootstrap_config: BootstrapConfig
    verbose: bool
    machine_id: str | None
    _shutdown_requested: bool
    http_bound_at_ms: int | None
    _shutdown_intent: ShutdownIntent
    _drain_terminals_on_shutdown: bool
    _metrics_cleanup_task: asyncio.Task[None] | None
    _test_schema_sweep_task: asyncio.Task[None] | None
    _tool_results_cleanup_task: asyncio.Task[None] | None
    _workflow_audit_cleanup_task: asyncio.Task[None] | None
    _vector_rebuild_task: asyncio.Task[None] | None
    _zombie_messages_task: asyncio.Task[None] | None
    _comms_messages_task: asyncio.Task[None] | None
    _skill_purge_task: asyncio.Task[None] | None
    _chat_attachments_cleanup_task: asyncio.Task[None] | None
    _span_cleanup_task: asyncio.Task[None] | None
    _unmodeled_observations_cleanup_task: asyncio.Task[None] | None
    _loop_progress_cleanup_task: asyncio.Task[None] | None
    _metrics_archive_task: asyncio.Task[None] | None
    _metric_snapshot_task: asyncio.Task[None] | None
    _resource_monitor_task: asyncio.Task[None] | None
    _hook_inbox_task: asyncio.Task[None] | None
    _hook_quarantine_retention_task: asyncio.Task[None] | None
    _hook_receipt_retention_task: asyncio.Task[None] | None
    _bin_freshness_task: asyncio.Task[None] | None
    _code_index_task: asyncio.Task[None] | None
    _code_index_shutdown: asyncio.Event | None
    _sync_worker_task: asyncio.Task[None] | None
    _sync_worker_shutdown: asyncio.Event | None
    _websocket_task: asyncio.Task[None] | None
    _subsystem_init_task: asyncio.Task[None] | None
    _startup_recovery_task: asyncio.Task[None] | None
    _worktree_recovery_task: asyncio.Task[None] | None
    _sandbox_run_root_sweep_task: asyncio.Task[None] | None
    _provider_capability_refresh_task: asyncio.Task[None] | None
    _generation_endpoint_health_task: asyncio.Task[None] | None
    _model_metadata_refresh_task: asyncio.Task[None] | None
    _pending_tasks: set[asyncio.Task[Any]]
    degraded_services: set[str]
    code_index_bm25_verification: dict[str, Any] | None
    daemon_lease: RuntimeLeaseView | None

    _memory_reconcile_task: asyncio.Task[None] | None
    _approval_timeout_task: asyncio.Task[None] | None
    _expired_isolation_task: asyncio.Task[None] | None
    _preserved_agent_listing_task: asyncio.Task[set[int] | None] | None
    _composer_ledger_task: asyncio.Task[None] | None
    database: HubDatabase
    managed_credential_manager: ManagedCredentialManager
    db_executor: DatabaseExecutor
    worktree_delete_executor: WorktreeDeleteExecutor
    coverage_executor: CoverageExecutor
    database_concurrency: DatabaseConcurrencyResolution
    database_watchdog: DatabaseSaturationWatchdog
    secret_store: SecretStore
    config_runtime: ConfigRuntime
    definition_revision_listener: DefinitionRevisionListener
    session_manager: SessionManager
    task_manager: LocalTaskManager
    session_task_manager: SessionTaskManager
    span_storage: SpanStorage
    _dev_mode: bool
    prompt_manager: LocalPromptManager
    skill_manager: LocalSkillManager
    hub_manager: Any | None

    # Phase 2: services (init_services)
    text_generation_service: TextGenerationService | None
    tool_chat_service: ToolChatService | None
    llm_service: LLMService | None
    vector_store: VectorStore | None
    project_write_fence: Any
    project_purge_service: Any | None
    embedding_switch_coordinator: Any | None
    memory_manager: MemoryManager | None
    memory_dream_coordinator: MemoryDreamCoordinator | None
    code_indexer: Any | None
    code_index_pruner: CodeIndexPruner | None
    code_index_nightly_repairer: CodeIndexNightlyRepairer | None
    mcp_db_manager: LocalMCPManager
    metrics_event_store: MetricsEventStore
    metrics_manager: ToolMetricsManager
    mcp_proxy: MCPClientManager
    memory_backup_manager: MemoryBackupManager | None
    message_processor: SessionMessageProcessor | None
    worktree_storage: LocalWorktreeManager
    clone_storage: LocalCloneManager
    git_manager: WorktreeGitManager | None
    project_id: str | None

    # Phase 3: orchestration (init_orchestration)
    wake_dispatcher: WakeDispatcher
    wake_replay_coordinator: WakeReplayCoordinator
    coordination_wait_service: CoordinationWaitService | None = None
    completion_registry: CompletionEventRegistry
    workflow_loader: PipelineLoader | None
    pipeline_execution_manager: LocalPipelineExecutionManager | None
    pipeline_executor: PipelineExecutor | None
    agent_runner: AgentRunner | None
    agent_lifecycle_monitor: AgentLifecycleMonitor | None
    detection_registry: DetectionManifestRegistry
    terminal_manager: TerminalManager
    terminal_runtime_registry: TerminalRuntimeRegistry
    terminal_config: TerminalConfig
    terminal_host_config: TerminalHostConfig
    terminal_host_manager: TerminalHostManager | None
    frame_client: Any
    lease_registry: Any
    write_coordinator: Any
    terminal_services: TerminalServices | None
    workspace_manager: WorkspaceManager
    terminal_effect_bridge: Any
    attention_manager: AttentionStateManager
    attention_metadata_store: AttentionMetadataStore
    lifecycle_manager: SessionLifecycleManager
    cron_storage: CronJobStorage | None
    cron_scheduler: CronScheduler | None
    system_automation_loop: Any | None
    feedback_review_service: FeedbackReviewService | None
    # Worker form: read once in create. Construction then leaves the dream reconcile and
    # the feedback mark and registration to the worker's recovery ops, and keeps the cron
    # executor those ops register with.
    worker_form: bool
    feedback_cron_executor: CronExecutor | None
    communications_manager: Any | None

    # Phase 4: servers (init_servers)
    codex_client: CodexAppServerClient | None
    http_server: HTTPServer
    websocket_server: WebSocketServer | None
    # Set by run_gobby when front_door.enabled; stopped before the claim is released.

    def __init__(self, config_path: Path | None = None, verbose: bool = False):
        self._prepare_base_state()
        try:
            self._initialize_storage(config_path, verbose)
            self._initialize_post_database_services()
        except BaseException:
            from gobby.runner_rollback import rollback_runner_resources

            rollback_runner_resources(self)
            raise

    @classmethod
    async def create(cls, config_path: Path | None = None, verbose: bool = False) -> Self:
        """Build the production runner after ConfigRuntime reaches its initial epoch."""
        self = cls.__new__(cls)
        self._prepare_base_state()
        try:
            from gobby.runner_init import (
                StartRefusal,
                bundled_content_refusal,
                init_startup_content,
                open_storage_and_config,
            )
            from gobby.worker.gate import (
                phase_scope,
                should_check_bundled_content,
                worker_gate_active,
            )
            from gobby.worker.phase_ids import InitPhase

            self.worker_form = worker_gate_active()

            async with phase_scope(InitPhase.STORAGE_AND_CONFIG, self):
                await _run_blocking_startup_phase(
                    open_storage_and_config,
                    self,
                    config_path,
                    verbose,
                    broadcast_loop=asyncio.get_running_loop(),
                )
            async with phase_scope(InitPhase.CONTENT_REFUSAL, self):
                # The refusal asks Git, so it runs off the loop, ahead of every bundled
                # publish (#22829).
                if should_check_bundled_content() and (
                    refusal := await asyncio.to_thread(bundled_content_refusal, self)
                ):
                    raise StartRefusal(refusal)
            async with phase_scope(InitPhase.STARTUP_CONTENT, self):
                await _run_blocking_startup_phase(init_startup_content, self)
            async with phase_scope(InitPhase.CONFIG_RUNTIME, self):
                startup_snapshot = await self.config_runtime.start()
                from gobby.runner_init.storage import bootstrap_overlaid_config

                self.startup_config = bootstrap_overlaid_config(
                    startup_snapshot.active, self.bootstrap_config
                )
                from gobby.agents.build_root import configure_build_root

                try:
                    configure_build_root(self.startup_config.agent_build.build_root)
                except ValueError as exc:
                    raise StartRefusal(str(exc)) from exc
            async with phase_scope(InitPhase.RUNTIME_SERVICES, self):
                await self._initialize_runtime_services()
        except BaseException:
            runtime = getattr(self, "config_runtime", None)
            if runtime is not None:
                await runtime.close()
            from gobby.runner_rollback import rollback_runner_resources_async

            await rollback_runner_resources_async(self)
            raise
        return self

    def _prepare_base_state(self) -> None:
        self.started_at: datetime
        self.degraded_services = set()
        self.worker_form = False
        self.feedback_cron_executor = None
        self.code_index_bm25_verification = None
        # Captured by run_daemon once the daemon's long-lived loop is running;
        # dispatch uses it to keep fire-and-forget work off short-lived loops.
        self.main_loop: asyncio.AbstractEventLoop | None = None
        self.http_bound_at_ms: int | None = None
        # Set by a marked worker's message_processor start op. Until then a worker-form
        # activate() leaves the processor constructed and stopped.
        self.processor_start_admitted: bool = False

    def _initialize_storage(self, config_path: Path | None, verbose: bool) -> None:
        from gobby.runner_init import init_storage_and_config

        init_storage_and_config(self, config_path, verbose)

    def _initialize_post_database_services(self) -> None:
        from gobby.runner_init import (
            init_orchestration,
            init_runtime_capacity,
            init_servers,
            init_services,
        )

        init_runtime_capacity(self)
        init_services(self)
        init_orchestration(self, self.startup_config)
        init_servers(self)

    async def _initialize_runtime_services(self) -> None:
        from gobby.runner_init import (
            init_orchestration,
            init_runtime_capacity,
            init_servers,
        )
        from gobby.runner_init.services import init_stateful_services

        init_runtime_capacity(self)
        await init_stateful_services(self)
        init_orchestration(self, self.startup_config)
        init_servers(self)

    async def run(self, *, ownership_resolution: PidOwnershipResolution) -> None:
        from gobby.runner_lifecycle import run_daemon

        await run_daemon(self, ownership_resolution=ownership_resolution)

    def request_shutdown(
        self,
        intent: ShutdownIntent | None = None,
        *,
        drain_terminals: bool = False,
    ) -> None:
        """Request daemon shutdown and optionally set the semantic intent.

        ``drain_terminals`` is the operator's explicit opt-in to take the gterm
        host down with the daemon; it sticks once asked (#22002).
        """
        restart_already_requested = (
            self._shutdown_requested and self._shutdown_intent is ShutdownIntent.RESTART
        )
        if intent is not None and not (restart_already_requested and intent is ShutdownIntent.STOP):
            self._shutdown_intent = intent
        self._drain_terminals_on_shutdown = self._drain_terminals_on_shutdown or drain_terminals
        self._shutdown_requested = True


async def run_gobby(
    config_path: Path | None = None,
    verbose: bool = False,
    ownership_resolution: PidOwnershipResolution | None = None,
    worker: WorkerBoot | None = None,
) -> None:
    from contextlib import suppress

    from gobby.cli.utils import get_gobby_home
    from gobby.config.bootstrap import (
        load_bootstrap,
        node_daemon_refusal,
        resolve_bootstrap_path,
        worker_bootstrap_selection,
    )
    from gobby.deployment import deployment_token
    from gobby.runner_backend import read_supervisor_pipe, supervisor_fd, watch_supervisor
    from gobby.runner_pid_file import SupervisedPidOwnership, claim_pid_file, probe_daemon_lock
    from gobby.runtime_grants.lease_view import RuntimeLeaseView
    from gobby.start_refusal import StartRefusal
    from gobby.storage.hub import write_fence
    from gobby.storage.schema_contract import SchemaVerifyRefusal, verify_schema
    from gobby.utils.break_glass import ensure_break_glass_credential
    from gobby.utils.dependency_requirements import unsupported_platform_error
    from gobby.utils.local_token import bind_daemon_bootstrap, daemon_bootstrap_path
    from gobby.utils.machine_id import require_machine_id

    selected_worker_bootstrap = None
    if worker is not None:
        native_path = os.environ.pop("GOBBY_BOOTSTRAP_PATH", None)
        if config_path is not None and native_path and Path(native_path) == config_path:
            selected_worker_bootstrap = config_path
        # Armed first, before any runner pool exists, with the epoch of the lease gdaemon
        # held at spawn: every runner pool then fences its writes against it.
        write_fence.arm(worker.fencing_epoch)
    try:
        with worker_bootstrap_selection(selected_worker_bootstrap):
            bootstrap = load_bootstrap(
                str(config_path) if config_path else None, resolve_database_url=True
            )
        if refusal := node_daemon_refusal(bootstrap):
            raise StartRefusal(refusal)
        if platform_error := unsupported_platform_error():
            raise StartRefusal(platform_error)
        if worker is None:
            bind_daemon_bootstrap(resolve_bootstrap_path(str(config_path) if config_path else None))
    except Exception:
        if ownership_resolution is not None:
            if not isinstance(ownership_resolution, SupervisedPidOwnership):
                from gobby.runner_maintenance import cleanup_pid_file

                cleanup_pid_file()
            ownership_resolution.release()
        raise
    if worker is not None:
        # A marked start serves the worker and owns no lifecycle: no PID claim, no runner.
        if bootstrap.database_url is None:
            raise RuntimeError("bootstrap database_url is required for runtime authority")
        # Python mode's read-only view of gdaemon's lease: the worker acquires nothing, and
        # serve_worker binds the view and the front-door secret to the runner at READY.
        worker_lease = RuntimeLeaseView(
            bootstrap.database_url,
            machine_id=require_machine_id(),
            deployment_token=deployment_token(),
            expected_epoch=worker.fencing_epoch,
        )
        from gobby.providers.version_gate import probe_and_publish_agy_support
        from gobby.worker.channel import serve_worker
        from gobby.worker.services import listener_lost

        # The worker binds no daemon bootstrap, so name the credential's home as Python mode's
        # bound bootstrap would: the directory of the resolved bootstrap file.
        credential_home = (
            get_gobby_home()
            if selected_worker_bootstrap is not None
            else resolve_bootstrap_path(str(config_path) if config_path else None).parent
        )
        try:
            await asyncio.to_thread(ensure_break_glass_credential, credential_home)
        except Exception:
            logger.warning("Could not create break-glass credential", exc_info=True)
        # Only for the write token, which the native WebSocket bind proves. The pipe's end stops
        # nothing here: gdaemon stops a worker through its channel and writes the stop markers.
        token_reader = asyncio.create_task(read_supervisor_pipe(), name="supervisor-token")
        try:
            await asyncio.to_thread(worker_lease.bind)
            # The worker's HTTP startup refuses to run until this has published a record.
            await probe_and_publish_agy_support()
            with worker_bootstrap_selection(selected_worker_bootstrap):
                await serve_worker(
                    worker, config_path=config_path, verbose=verbose, lease=worker_lease
                )
        except asyncio.CancelledError:
            # http_serve cancels this task when its bound listener ends unannounced. That
            # cancel exits the worker 1, as Python mode exits on listener loss; any other
            # cancel stays a cancel.
            serving = asyncio.current_task()
            if serving is None or not listener_lost(serving):
                raise
            serving.uncancel()
            raise SystemExit(1) from None
        finally:
            worker_lease.release()
            token_reader.cancel()
            with suppress(asyncio.CancelledError):
                await token_reader
        return
    if ownership_resolution is None:
        if supervisor_fd() is not None:
            ownership_resolution = SupervisedPidOwnership()
        elif os.name == "nt":
            from gobby.runner_windows import claim_windows_pid

            ownership_resolution = claim_windows_pid(get_gobby_home() / "gobby.pid")
            if ownership_resolution is None:
                return
        else:
            # Contained runners retain isolated PID cleanup. Native backends
            # inherit only the liveness pipe, never the PID lock.
            ownership_resolution = claim_pid_file(get_gobby_home() / "gobby.pid")
            if ownership_resolution is None:
                holder = probe_daemon_lock(get_gobby_home() / "gobby.pid")
                logger.info("Contained runner blocked by %s; exiting cleanly", holder)
                return
    lease: RuntimeLeaseView | None = None
    runner: GobbyRunner | None = None
    watcher: asyncio.Task[None] | None = None
    startup_task = asyncio.current_task()

    def supervisor_gone() -> None:
        if runner is not None:
            runner.request_shutdown(ShutdownIntent.STOP)
        elif startup_task is not None:
            startup_task.cancel()

    try:
        watcher = asyncio.create_task(watch_supervisor(supervisor_gone), name="supervisor-liveness")
        database_url = bootstrap.database_url
        if database_url is None:
            raise RuntimeError("bootstrap database_url is required for runtime authority")
        try:
            await asyncio.to_thread(verify_schema, database_url)
        except SchemaVerifyRefusal as exc:
            raise StartRefusal(str(exc)) from exc
        try:
            await asyncio.to_thread(ensure_break_glass_credential, daemon_bootstrap_path().parent)
        except Exception:
            logger.warning("Could not create break-glass credential", exc_info=True)
        lease = RuntimeLeaseView(
            database_url,
            machine_id=require_machine_id(),
            deployment_token=deployment_token(),
        )
        await asyncio.to_thread(lease.bind)
        from gobby.providers.version_gate import probe_and_publish_agy_support

        await probe_and_publish_agy_support()
        runner = await GobbyRunner.create(config_path=config_path, verbose=verbose)
        runner.daemon_lease = lease
        from gobby.runner_init.servers import _bind_runtime_grants

        _bind_runtime_grants(runner.http_server, runner)
        await runner.run(ownership_resolution=ownership_resolution)
    finally:
        if watcher is not None:
            watcher.cancel()
            with suppress(asyncio.CancelledError):
                await watcher
        if lease is not None:
            lease.release()
        if not isinstance(ownership_resolution, SupervisedPidOwnership):
            from gobby.runner_maintenance import cleanup_pid_file

            cleanup_pid_file()
        ownership_resolution.release()


def _healthy_daemon_running(port: int, host: str = "localhost") -> bool:
    """Quick check whether a healthy Gobby daemon is already listening."""
    import urllib.parse
    import urllib.request

    from gobby.utils.daemon_url import normalize_dial_host

    try:
        url = f"http://{normalize_dial_host(host)}:{port}/api/health"
        parsed = urllib.parse.urlparse(url)
        if parsed.scheme not in ("http", "https"):
            return False
        req = urllib.request.Request(url, method="GET")
        with urllib.request.urlopen(req, timeout=2) as resp:  # nosec B310
            return bool(resp.status == 200)
    except Exception:
        return False


def _raise_fd_limit(target: int = 10240) -> None:
    """Raise the soft file-descriptor limit for the daemon process.

    macOS/Linux set low default soft limits which are far too low for a daemon
    managing WebSocket connections, MCP subprocess transports, database pools, and HTTP
    clients.  We raise the soft limit to *target* (or hard limit, whichever is
    smaller).  No-op on platforms without the resource module (e.g. Windows).
    """
    try:
        import resource
    except ImportError:
        logger.debug("resource module unavailable (Windows?) — skipping fd limit raise")
        return

    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    if soft >= target:
        return
    new_soft = min(target, hard) if hard != resource.RLIM_INFINITY else target
    try:
        resource.setrlimit(resource.RLIMIT_NOFILE, (new_soft, hard))
        logger.info("Raised fd limit: %s -> %s (hard=%s)", soft, new_soft, hard)
    except (ValueError, OSError) as e:
        logger.warning("Could not raise fd limit from %s: %s", soft, e)


def _standalone_exit_code() -> int:
    exc = sys.exception()
    if isinstance(exc, SystemExit):
        return exc.code if isinstance(exc.code, int) else 0 if exc.code is None else 1
    return 0 if exc is None or isinstance(exc, KeyboardInterrupt) else 1


def _force_exit_after_expired_settlement() -> None:
    """Force process death when shutdown abandoned wedged settlement workers.

    A non-daemon executor worker wedged in a settlement transaction survives
    ``shutdown(cancel_futures=True)`` and blocks interpreter exit at the
    atexit thread join, so the standalone daemon would linger as a zombie
    process after pid release. Embedded hosts never call this — ``run_daemon``
    returns to them normally with workers leaked until gate severance.
    """
    from gobby.runner_lifecycle_shutdown import finalizer_expiry_backstop_required

    if not finalizer_expiry_backstop_required():
        return
    code = _standalone_exit_code()
    logger.error(
        "Terminal-delivery settlement expired at shutdown; forcing process exit (code %s)",
        code,
    )
    logging.shutdown()
    os._exit(code)


def _exit_after_standalone_shutdown() -> None:
    """Finish process cleanup without traversing Python's module graph at exit.

    The standalone runner has already awaited daemon teardown and released its
    ownership claim. CPython module finalization can exceed the process-stop
    deadline even with no remaining workers. Run registered exit cleanup before
    terminating; embedded callers of run_daemon keep their normal return path.
    """
    import atexit

    # Expired settlement workers require the existing immediate exit path.
    _force_exit_after_expired_settlement()
    code = _standalone_exit_code()
    atexit._run_exitfuncs()
    logging.shutdown()
    for stream in (sys.stdout, sys.stderr):
        try:
            stream.flush()
        except (OSError, ValueError):
            pass
    os._exit(code)


class _StandaloneEventLoop(asyncio.EventLoop):
    """Event loop whose final executor join ends at the overall shutdown deadline.

    ``asyncio.run`` otherwise joins default-executor workers for up to 300 s after
    shutdown completes, so one wedged ``to_thread`` call holds the old backend
    alive through a restart. CPython warns with RuntimeWarning when the join expires.
    """

    async def shutdown_default_executor(self, timeout: float | None = None) -> None:
        from gobby.runner_lifecycle_shutdown import remaining_shutdown_budget

        budget = remaining_shutdown_budget(self.time())
        await super().shutdown_default_executor(budget if timeout is None else min(timeout, budget))


def main(config_path: Path | None = None, verbose: bool = False) -> None:
    # A daemon started from a pane inherits that pane's identity; every
    # os.environ copy below would hand it to agent terminals, web shells,
    # terminal servers, and the gterm host.
    from gobby.agents.constants import GOBBY_AGENT_API_TOKEN, IDENTITY_ENV_VARS

    for name in (*IDENTITY_ENV_VARS, GOBBY_AGENT_API_TOKEN):
        os.environ.pop(name, None)

    # Native startup consumed the one-shot reservation before spawning us.
    if os.name != "nt":
        for name in ("GOBBY_SERVICE_LAUNCH", "GOBBY_SERVICE_NONCE", "GOBBY_SINGLETON_LOCK_FD"):
            os.environ.pop(name, None)

    _raise_fd_limit()

    from gobby.runner_backend import take_front_door_secret, take_supervisor_fd
    from gobby.start_refusal import StartRefusal
    from gobby.utils.spawn import seal_inherited_descriptors
    from gobby.worker.channel import take_worker_boot

    # Consume process-only launch markers before sealing descriptors and spawning children.
    take_supervisor_fd()
    take_front_door_secret()
    try:
        worker = take_worker_boot()
    except StartRefusal as exc:
        print(str(exc), file=sys.stderr)
        sys.exit(78)
    seal_inherited_descriptors()

    # Refuse a linked-worktree source tree before any subsystem touches the
    # database: startup sync would publish this checkout's templates to every
    # session (#21031).
    from gobby.utils.dev import worktree_daemon_refusal

    if refusal := worktree_daemon_refusal():
        print(refusal, file=sys.stderr)
        sys.exit(78)

    # gdaemon owns the daemon: an unmarked start is the retired full runner, so it
    # refuses before either owner is constructed.
    if worker is None:
        print(RETIRED_RUNNER_REFUSAL, file=sys.stderr)
        sys.exit(78)

    # Own the root stderr handler before the MCP SDK's basicConfig, a no-op once the root
    # has a handler, would install its rich renderer; the level matches the SDK's INFO.
    logging.basicConfig(
        level=logging.INFO, format="%(asctime)s %(levelname)s %(name)s: %(message)s"
    )

    try:
        asyncio.run(
            run_gobby(config_path=config_path, verbose=verbose, worker=worker),
            loop_factory=_StandaloneEventLoop,
        )
    except KeyboardInterrupt:
        sys.exit(0)
    except StartRefusal as exc:
        print(str(exc), file=sys.stderr)
        sys.exit(78)
    except Exception as exc:
        logger.exception("Fatal error: %s", exc)
        sys.exit(1)
    finally:
        _force_exit_after_expired_settlement()


def _standalone_main(config_path: Path | None = None, verbose: bool = False) -> None:
    """Own process termination only for the module's standalone entry point."""
    run_standalone(lambda: main(config_path=config_path, verbose=verbose))


def run_standalone(body: Callable[[], None]) -> None:
    """Run ``body`` as the process's whole life, then end it without module finalization.

    Every process ``python -m gobby.runner`` starts, the marked worker included, ends here.
    """
    try:
        body()
    except BaseException as exc:
        # Hard exit bypasses the interpreter's usual uncaught-exception report.
        if isinstance(exc, SystemExit):
            if exc.code is not None and not isinstance(exc.code, int):
                print(exc.code, file=sys.stderr)
        elif not isinstance(exc, KeyboardInterrupt):
            import traceback

            traceback.print_exception(exc)
        raise
    finally:
        _exit_after_standalone_shutdown()


if __name__ == "__main__":
    import argparse

    parser = argparse.ArgumentParser(description="Run Gobby daemon")
    parser.add_argument("--verbose", action="store_true", help="Enable verbose logging")
    parser.add_argument("--config", type=Path, help="Path to config file")

    args = parser.parse_args()
    _standalone_main(config_path=args.config, verbose=args.verbose)
