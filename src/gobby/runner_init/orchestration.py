"""Workflow, agent, cron, and communication setup for GobbyRunner."""

from __future__ import annotations

import logging
from collections.abc import Callable
from datetime import datetime
from functools import partial
from typing import TYPE_CHECKING, Any
from uuid import UUID

from gobby.agents.detection.registry import DetectionManifestRegistry
from gobby.agents.lifecycle_monitor import AgentLifecycleMonitor
from gobby.agents.runner import AgentRunner
from gobby.autonomous.progress_tracker import ProgressTracker
from gobby.autonomous.stuck_detector import StuckDetector
from gobby.runner_init.cron import init_cron
from gobby.runner_init.services import mark_service_degraded
from gobby.runner_init.terminal_wiring import init_terminal_wiring, wake_write_services
from gobby.runner_init.wake_activity import probe_terminal_activity
from gobby.sessions.lifecycle import SessionLifecycleManager
from gobby.terminals.composer_lock import composer_action_lock
from gobby.utils.datetime import utc_now

if TYPE_CHECKING:
    from gobby.config.app import DaemonConfig
    from gobby.events.wake import NativeWakeTarget
    from gobby.memory.manager import MemoryManager
    from gobby.runner import GobbyRunner
    from gobby.terminals.native_runtime import NativeBatchFailure
    from gobby.terminals.runtime import WriteOutcome

logger = logging.getLogger(__name__)


def _wake_result_for(
    result_id: str,
    outcome: WriteOutcome | NativeBatchFailure,
    submit_marks: dict[str, datetime],
) -> dict[str, Any] | None:
    """Map one write outcome onto the wake result the dispatcher reports; None when unmapped."""
    from gobby.terminals.native_runtime import NativeBatchFailure
    from gobby.terminals.runtime import (
        AutomaticWriteQuarantined,
        Delivered,
        IndeterminateWrite,
        Suppressed,
    )

    if isinstance(outcome, Delivered):
        return {
            "session_id": result_id,
            "delivered": True,
            "method": "terminal",
            "submit_dispatched_at": submit_marks[result_id].isoformat(),
        }
    if isinstance(outcome, IndeterminateWrite):
        return {
            "session_id": result_id,
            "delivered": False,
            "method": "terminal",
            "indeterminate": True,
            "error_message": outcome.detail,
        }
    if isinstance(outcome, Suppressed | AutomaticWriteQuarantined):
        return {
            "session_id": result_id,
            "delivered": False,
            "method": "terminal",
            "error": outcome.reason,
            "error_code": outcome.reason,
            "error_message": f"automatic write declined: {outcome.reason}",
            "decline_reason": outcome.reason,
        }
    if isinstance(outcome, NativeBatchFailure):
        return {
            "session_id": result_id,
            "delivered": False,
            "method": "terminal",
            "error": outcome.code,
            "error_code": outcome.code,
            "error_message": outcome.detail,
        }
    return None


async def _send_native_wake_batch(targets: list[NativeWakeTarget]) -> list[dict[str, Any]]:
    """Send complete composer-clear/wake sequences in one native-host request."""
    from gobby.events.wake import CONTINUE_WAKE_MESSAGE
    from gobby.events.wake_batch import mark_wake_dispatch
    from gobby.terminals.composer_ledger import composer_drain_keys
    from gobby.terminals.native_runtime import TEXT_ENTER_DELAY_SECONDS, NativeBatchOperation
    from gobby.terminals.write_coordinator import NativeWakeBatchRequest

    _, coordinator = wake_write_services()
    delay_ms = round(TEXT_ENTER_DELAY_SECONDS * 1_000)
    requests = []
    submit_marks: dict[str, datetime] = {}

    def record_submit(result_id: str) -> None:
        submit_marks[result_id] = utc_now()

    for target in targets:
        operations = [
            NativeBatchOperation(kind="key", payload=key)
            for key in (
                composer_drain_keys(str(target.terminal_id), target.cli_source)
                if target.drain
                else ()
            )
        ]
        operations.extend(
            [
                NativeBatchOperation(
                    kind="text",
                    payload=CONTINUE_WAKE_MESSAGE,
                    delay_ms=delay_ms,
                ),
                NativeBatchOperation(kind="key", payload="enter", delay_ms=delay_ms),
            ]
        )
        requests.append(
            NativeWakeBatchRequest(
                result_id=target.session_id,
                terminal_id=target.terminal_id,
                clear_action_key=f"wake-clear:{target.terminal_id}",
                wake_action_key=f"wake:{target.terminal_id}",
                operations=tuple(operations),
                on_submit_dispatch=partial(record_submit, target.session_id),
                on_write_dispatch=partial(mark_wake_dispatch, (target.session_id,)),
            )
        )

    batch_results = await coordinator.run_native_wake_batch(requests)
    wake_results: list[dict[str, Any]] = []
    for result in batch_results:
        wake = _wake_result_for(result.result_id, result.outcome, submit_marks)
        if wake is not None:
            wake_results.append(wake)
    return wake_results


async def _send_terminal_session_wake(
    identity: str,
    message: str,
    *,
    submit: bool = False,
    clear_before_submit: bool = False,
    composer_confirmed_empty: bool = False,
    composer_stranded: bool = False,
    cli_source: str | None = None,
) -> datetime | None:
    from gobby.events.wake_batch import mark_wake_dispatch
    from gobby.hub.machine_routing import is_local_machine
    from gobby.terminals.native_runtime import TEXT_ENTER_DELAY_SECONDS
    from gobby.terminals.write_coordinator import SequenceDelay, WriteRequest

    submitted_at: datetime | None = None

    def record_step(step: WriteRequest) -> None:
        nonlocal submitted_at
        mark_wake_dispatch()
        if step.submit or (step.kind == "key" and step.payload == "enter"):
            submitted_at = utc_now()

    manager, coordinator = wake_write_services()
    try:
        UUID(identity)
    except ValueError:
        terminal = None
    else:
        terminal = manager.get(identity)
        if terminal is None and hasattr(manager, "resolve_live_for_session_id"):
            terminal = manager.resolve_live_for_session_id(identity)
    if terminal is None:
        raise RuntimeError(f"no terminal for wake identity {identity}")
    action_key = f"wake:{terminal.id}"
    # Reentrant acquisition: the wake dispatcher already holds this terminal's
    # composer lock across its probe, and the raw asyncio.Lock would deadlock on
    # a second same-task acquire.
    async with composer_action_lock(terminal.id, coordinator=coordinator):
        steps: list[WriteRequest | SequenceDelay] = []
        if not submit:
            steps.append(
                WriteRequest(
                    terminal_id=terminal.id,
                    action_key=action_key,
                    origin="automatic",
                    kind="text",
                    payload=message,
                )
            )
        else:
            literal_text = message.rstrip("\n")
            local = is_local_machine(terminal.machine_id)
            if composer_confirmed_empty or composer_stranded:
                # The dispatcher holds this same composer lock across the fresh
                # probe and this call: the composer is empty, or holds only the
                # stranded wake whose Enter follows. Settle without deleting input.
                await _settle_earlier_wake(coordinator, terminal, action_key)
            elif clear_before_submit:
                await _drain_composer_before_wake(coordinator, terminal, identity, cli_source)
                if literal_text and local:
                    steps.append(SequenceDelay(seconds=TEXT_ENTER_DELAY_SECONDS))
            if not local:
                # A node terminal's wake is one submitted write: the node sends the
                # text and its submit together, with no enter key to follow.
                steps.append(
                    WriteRequest(
                        terminal_id=terminal.id,
                        action_key=action_key,
                        origin="automatic",
                        kind="text",
                        payload=literal_text,
                        submit=True,
                    )
                )
            else:
                if literal_text:
                    steps.append(
                        WriteRequest(
                            terminal_id=terminal.id,
                            action_key=action_key,
                            origin="automatic",
                            kind="text",
                            payload=literal_text,
                        )
                    )
                    steps.append(SequenceDelay(seconds=TEXT_ENTER_DELAY_SECONDS))
                steps.append(
                    WriteRequest(
                        terminal_id=terminal.id,
                        action_key=action_key,
                        origin="automatic",
                        kind="key",
                        payload="enter",
                    )
                )
        await _deliver_wake_action(
            coordinator,
            terminal.id,
            identity,
            action_key=action_key,
            steps=steps,
            on_step_dispatch=record_step,
        )
    return submitted_at


async def _deliver_wake_action(
    coordinator: Any,
    terminal_id: str,
    identity: str,
    *,
    action_key: str,
    steps: list[Any],
    latch: bool = True,
    on_step_dispatch: Callable[[Any], None] | None = None,
) -> None:
    """Run one automatic wake action; anything short of Delivered is raised as its kind."""
    from gobby.terminals.runtime import (
        AutomaticWriteDeclined,
        AutomaticWriteQuarantined,
        Delivered,
        IndeterminateWrite,
        Suppressed,
    )

    outcome = await coordinator.run_sequence(
        terminal_id,
        action_key=action_key,
        origin="automatic",
        steps=steps,
        latch=latch,
        on_step_dispatch=on_step_dispatch,
    )
    if isinstance(outcome, IndeterminateWrite):
        raise outcome
    if isinstance(outcome, Suppressed | AutomaticWriteQuarantined):
        raise AutomaticWriteDeclined(outcome)
    if not isinstance(outcome, Delivered):
        raise RuntimeError(f"wake write to {identity} failed")


async def _drain_composer_before_wake(
    coordinator: Any,
    terminal: Any,
    identity: str,
    cli_source: str | None,
) -> None:
    """Empty the composer under its own action, then settle the earlier wake.

    The drain runs as ``wake-clear:<terminal>`` rather than under the wake key
    it is about to release, so only a Delivered drain, the proof that the
    composer is empty, settles an earlier wake whose Enter never resolved
    (#21670); a drain that ends short of Delivered raises before the latch is
    touched. Every drain key is a no-op on an empty buffer, so the drain is
    not latched: a lost reply cannot wedge later wakes the way the lost wake
    reply did. This mirrors the watchdog's ``idle-reprompt-clear`` before
    ``idle-reprompt``.
    """
    from gobby.events.wake_batch import mark_wake_dispatch
    from gobby.terminals.composer_ledger import composer_drain_keys
    from gobby.terminals.write_coordinator import WriteRequest

    clear_key = f"wake-clear:{terminal.id}"
    await _deliver_wake_action(
        coordinator,
        terminal.id,
        identity,
        action_key=clear_key,
        steps=[
            WriteRequest(
                terminal_id=terminal.id,
                action_key=clear_key,
                origin="automatic",
                kind="key",
                payload=key,
            )
            for key in composer_drain_keys(str(terminal.id), cli_source)
        ],
        latch=False,
        on_step_dispatch=lambda _step: mark_wake_dispatch(),
    )
    await _settle_earlier_wake(coordinator, terminal, f"wake:{terminal.id}")


async def _settle_earlier_wake(coordinator: Any, terminal: Any, action_key: str) -> None:
    """Release the latch of an earlier wake once the composer is known empty.

    Called after a Delivered drain or a positive empty probe under the shared
    composer lock, so repeating the wake is safe. Left latched, one
    wake whose reply was lost makes the coordinator suppress every later wake
    to this terminal for as long as the terminal lives (#21670). This is the
    settlement the watchdog applies to ``idle-reprompt`` once its clear has
    emptied the composer.
    """
    unresolved = getattr(terminal, "unresolved_writes", None) or {}
    quarantine_key = getattr(terminal, "automatic_write_quarantine_action_key", None)
    if action_key not in unresolved and quarantine_key != action_key:
        return
    latched = unresolved.get(action_key) or {}
    logger.info(
        "Settling the unresolved earlier wake on terminal %s (latched at %s) before waking again",
        terminal.id,
        latched.get("at", "quarantine"),
    )
    await coordinator.observe_resolved_async(terminal.id, action_key)


def reconcile_orphaned_memory_dream_runs(runner: GobbyRunner, manager: MemoryManager) -> list[str]:
    """Interrupt memory dream runs a dead daemon left running; return their ids.

    Construction and the worker's recovery op share this one path. A failure degrades
    the reconciliation and returns an empty list.
    """
    try:
        from gobby.memory.dream.cron import reconcile_interrupted_dream_runs

        interrupted_runs = reconcile_interrupted_dream_runs(manager)
        if interrupted_runs:
            logger.info(
                "Reconciled %d orphaned memory dream run(s) to interrupted after restart: %s",
                len(interrupted_runs),
                ", ".join(interrupted_runs),
            )
        return interrupted_runs
    except Exception:
        mark_service_degraded(runner, "memory_dream_reconciliation")
        logger.exception("Failed to reconcile orphaned memory dream runs")
        return []


def init_orchestration(runner: GobbyRunner, config: DaemonConfig) -> None:
    """Initialize workflows, pipelines, agents, cron, and communications."""
    runner.project_purge_service = None
    runner.embedding_switch_coordinator = None
    try:
        from gobby.ai.embedding_switch_service import EmbeddingSwitchCoordinator
        from gobby.storage.config_store import ConfigStore

        runner.embedding_switch_coordinator = EmbeddingSwitchCoordinator(
            config_store=ConfigStore(runner.database, secret_store=runner.secret_store),
            db=runner.database,
            fence=runner.project_write_fence,
            config_runtime=runner.config_runtime,
        )
    except Exception:
        mark_service_degraded(runner, "embedding_switch_coordinator")
        logger.exception("Failed to initialize embedding switch coordinator")
    runner.workflow_loader = None
    runner.pipeline_execution_manager = None
    runner.pipeline_executor = None
    try:
        from gobby.workflows.pipeline_loader import PipelineLoader

        runner.workflow_loader = PipelineLoader(db=runner.database)
    except Exception:
        mark_service_degraded(runner, "workflow_loader")
        logger.warning("Failed to initialize workflow loader", exc_info=True)

    from gobby.agents.attention_metadata import AttentionMetadataStore
    from gobby.events.completion_registry import CompletionEventRegistry
    from gobby.events.wake import WakeDispatcher
    from gobby.events.wake_batch import bind_wake_dispatch_timeout
    from gobby.events.wake_recovery import WakeReplayCoordinator
    from gobby.storage.agents import LocalAgentRunManager
    from gobby.storage.attention import AttentionStateManager
    from gobby.storage.inter_session_messages import InterSessionMessageManager

    ism_manager = InterSessionMessageManager(runner.database)
    agent_run_manager = LocalAgentRunManager(
        runner.database,
        credential_manager=runner.managed_credential_manager,
    )

    def publish_attention_event(payload: dict[str, object]) -> None:
        loop = runner.main_loop
        if loop is None or not loop.is_running() or loop.is_closed():
            return

        def publish() -> None:
            from gobby.runner_broadcasting import fire_agent_event

            entry_id = str(payload["entry_id"])
            run_id = payload.get("run_id")
            fire_agent_event(
                "attention_changed",
                str(run_id) if run_id is not None else entry_id,
                dict(payload),
            )

        loop.call_soon_threadsafe(publish)

    def publish_attention_metadata(payload: dict[str, object]) -> None:
        loop = runner.main_loop
        if loop is None or not loop.is_running() or loop.is_closed():
            return

        def publish() -> None:
            from gobby.runner_broadcasting import fire_agent_event

            entry_id = str(payload["entry_id"])
            fire_agent_event("attention_metadata_changed", entry_id, dict(payload))

        loop.call_soon_threadsafe(publish)

    runner.attention_manager = AttentionStateManager(
        runner.database,
        event_publisher=publish_attention_event,
    )
    runner.attention_metadata_store = AttentionMetadataStore(
        runner.attention_manager.ordering,
        event_publisher=publish_attention_metadata,
    )

    async def refresh_wake_lifecycle(session_id: str) -> None:
        processor = runner.message_processor
        if processor is not None:
            await processor.flush_session(session_id)

    runner.wake_dispatcher = WakeDispatcher(
        session_manager=runner.session_manager,
        ism_manager=ism_manager,
        terminal_sender=_send_terminal_session_wake,
        native_batch_sender=_send_native_wake_batch,
        agent_run_manager=agent_run_manager,
        run_db=runner.db_executor.run,
        lifecycle_refresh=refresh_wake_lifecycle,
        activity_probe=probe_terminal_activity,
        attention_manager=runner.attention_manager,
    )
    bind_wake_dispatch_timeout(
        runner.wake_dispatcher, config.terminal_host.wake_dispatch_timeout_seconds
    )
    runner.wake_replay_coordinator = WakeReplayCoordinator(
        message_manager=ism_manager,
        session_manager=runner.session_manager,
        dispatcher=runner.wake_dispatcher,
        run_db=runner.db_executor.run,
    )

    runner.completion_registry = CompletionEventRegistry(
        wake_callback=runner.wake_dispatcher.wake,
    )

    if runner.workflow_loader is not None and runner.project_id:
        try:
            from gobby.runner_pipeline_runtime import build_pipeline_runtime

            runner.pipeline_execution_manager, runner.pipeline_executor = build_pipeline_runtime(
                runner,
                runner.project_id,
            )
            logger.info("Pipeline executor initialized at startup")
        except Exception:
            mark_service_degraded(runner, "pipeline_executor")
            logger.warning("Failed to initialize pipeline executor at startup", exc_info=True)
    elif runner.project_id and runner.workflow_loader is None:
        mark_service_degraded(runner, "pipeline_executor")
        logger.warning("Skipping pipeline executor initialization; PipelineLoader is unavailable")

    runner.agent_runner = None
    try:
        runner.agent_runner = AgentRunner(
            db=runner.database,
            session_storage=runner.session_manager,
            max_agent_depth=5,
            credential_manager=runner.managed_credential_manager,
            config_runtime=runner.config_runtime,
        )
        logger.debug("AgentRunner initialized")
    except Exception:
        mark_service_degraded(runner, "agent_runner")
        logger.exception("Failed to initialize AgentRunner")

    from gobby.storage.checkpoints import LocalCheckpointManager

    runner.detection_registry = DetectionManifestRegistry(runner.database)
    init_terminal_wiring(runner, config)
    try:
        runner.agent_lifecycle_monitor = AgentLifecycleMonitor(
            agent_run_manager=LocalAgentRunManager(
                runner.database,
                credential_manager=runner.managed_credential_manager,
            ),
            db=runner.database,
            detection_registry=runner.detection_registry,
            session_manager=runner.session_manager,
            clone_storage=runner.clone_storage,
            completion_registry=runner.completion_registry,
            task_manager=runner.task_manager,
            checkpoint_storage=LocalCheckpointManager(runner.database),
            worktree_storage=runner.worktree_storage,
            stuck_detector=StuckDetector(
                runner.database,
                progress_tracker=ProgressTracker(runner.database),
            ),
            run_db=runner.db_executor.run,
            attention_manager=runner.attention_manager,
            attention_metadata_store=runner.attention_metadata_store,
            terminal_services=runner.terminal_services,
            terminal_config=config.terminals,
        )
    except Exception:
        mark_service_degraded(runner, "agent_lifecycle_monitor")
        logger.warning("Failed to initialize AgentLifecycleMonitor", exc_info=True)
        runner.agent_lifecycle_monitor = None
    if runner.agent_runner is not None and runner.agent_lifecycle_monitor is not None:
        runner.agent_runner.agent_lifecycle_monitor = runner.agent_lifecycle_monitor

    runner.lifecycle_manager = SessionLifecycleManager(
        db=runner.database,
        capture_bundle=runner.config_runtime.capture,
    )

    # Single daemon-owned admission/launch owner for memory dream runs; cron,
    # HTTP routes, and MCP tools all resolve this instance.
    runner.memory_dream_coordinator = None
    memory_dream_config = getattr(getattr(config, "memory", None), "dream", None)
    if memory_dream_config is not None and runner.memory_manager is not None:
        try:
            from gobby.memory.dream.coordinator import MemoryDreamCoordinator
            from gobby.memory.dream.service import MemoryDreamService

            runner.memory_dream_coordinator = MemoryDreamCoordinator(
                MemoryDreamService(
                    memory_manager=runner.memory_manager,
                    dream_config=memory_dream_config,
                    llm_service=runner.llm_service,
                    daemon_config=config,
                    current_project_id=runner.project_id,
                    capture_bundle=runner.config_runtime.capture,
                )
            )
        except Exception:
            mark_service_degraded(runner, "memory_dream_coordinator")
            logger.exception("Failed to initialize memory dream coordinator")

    init_cron(runner, config)

    # In worker form the worker's recovery op runs the reconcile in its driver's order.
    if runner.memory_manager is not None and getattr(runner, "worker_form", False) is not True:
        reconcile_orphaned_memory_dream_runs(runner, runner.memory_manager)

    runner.communications_manager = None
    if hasattr(config, "communications") and config.communications.enabled:
        try:
            from gobby.communications.manager import CommunicationsManager
            from gobby.storage.communications import LocalCommunicationsStore

            comms_store = LocalCommunicationsStore(
                runner.database, project_id=runner.project_id or ""
            )
            runner.communications_manager = CommunicationsManager(
                config=config.communications,
                store=comms_store,
                secret_store=runner.secret_store,
                session_store=runner.session_manager,
                daemon_epoch=getattr(getattr(runner, "lease_registry", None), "daemon_epoch", None),
            )
            logger.debug("CommunicationsManager initialized")
        except Exception:
            mark_service_degraded(runner, "communications_manager")
            logger.exception("Failed to initialize CommunicationsManager")
    if runner.message_processor is not None:
        runner.message_processor.communications_manager = runner.communications_manager
