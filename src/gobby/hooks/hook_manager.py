"""Hook Manager - Coordinator for hook events.

Delegates dispatch work to :mod:`gobby.hooks.dispatchers` and event handling
to :mod:`gobby.hooks.event_handlers`.  See :class:`HookManager` for details.
"""

import asyncio
import copy
import inspect
import logging
import threading
from collections.abc import Awaitable, Callable, Coroutine
from typing import TYPE_CHECKING, Any, cast

from gobby.hooks import grok_pending_context
from gobby.hooks._normalization_apply_rewrite import APPLY_REWRITE_KEY
from gobby.hooks.adapter_execution import decision_delivery
from gobby.hooks.agent_run_ingress import (
    TERMINAL_INGRESS_HOOK_TYPES,
    session_end_targets_live_cli,
    validate_managed_agent_hook,
)
from gobby.hooks.broadcaster import schedule_hook_broadcast
from gobby.hooks.codex_seat import codex_stored_clear_context
from gobby.hooks.compaction_ownership import CompactionOwnership, merge_replayed_context
from gobby.hooks.dispatchers import mcp as mcp_dispatcher
from gobby.hooks.effect_deadline import BlockingEffectDeadline, new_blocking_effect_deadline
from gobby.hooks.events import (
    ContextPart,
    HookEvent,
    HookEventType,
    HookIngressError,
    HookResponse,
    SessionSource,
)
from gobby.hooks.factory import HookManagerFactory
from gobby.hooks.health_gate import ensure_daemon_ready, ensure_daemon_ready_async
from gobby.hooks.hook_manager_dispatch import HookManagerDispatchMixin
from gobby.hooks.hook_manager_ingress import HookManagerIngressMixin
from gobby.hooks.project_context import ProjectIdResolver, resolve_hook_project_context
from gobby.hooks.rule_evaluator import RULE_RESPONSE_FIELDS_KEY, WorkflowRuleEvaluator
from gobby.hooks.session_activation import reconcile_session_activation
from gobby.hooks.session_materialize import activate_deferred_session, has_deferred_help_activation
from gobby.hooks.session_ref_resolution import foreign_originator_reason
from gobby.hooks.session_summary_wiring import build_session_summary_dispatcher
from gobby.hooks.session_types import HookSessionManager
from gobby.hooks.subagent_boundary import subagent_boundary_signal
from gobby.hooks.terminal_context import configure_codex_seat_index
from gobby.storage.hub.read_scope import hub_read_scope
from gobby.telemetry.tracing import create_span

if TYPE_CHECKING:
    from gobby.agents.runner import AgentRunner
    from gobby.config.values import ConfigRuntimeReader
    from gobby.events.completion_registry import CompletionEventRegistry
    from gobby.hooks.event_handlers import EventHandlers
    from gobby.llm.service import LLMService
    from gobby.memory.manager import MemoryManager
    from gobby.storage.hub.protocol import HubDatabase
    from gobby.storage.sessions import SessionManager


class HookManager(HookManagerDispatchMixin, HookManagerIngressMixin):
    """Session-scoped coordinator for hook events."""

    def __init__(
        self,
        daemon_host: str = "localhost",
        daemon_port: int = 60887,
        llm_service: "LLMService | None" = None,
        config: Any | None = None,
        broadcaster: Any | None = None,
        tool_proxy_getter: Any | None = None,
        message_processor_resolver: Callable[[], Any | None] | None = None,
        agent_runner: "AgentRunner | None" = None,
        completion_registry: "CompletionEventRegistry | None" = None,
        config_runtime: "ConfigRuntimeReader | None" = None,
        database: "HubDatabase | None" = None,
        session_manager: "SessionManager | None" = None,
        code_index_trigger: Any | None = None,
        memory_manager: "MemoryManager | None" = None,
        terminal_manager: Any | None = None,
        terminal_runtime_registry: Any | None = None,
    ) -> None:
        self.daemon_host = daemon_host
        self.daemon_port = daemon_port
        self.daemon_url = f"http://{daemon_host}:{daemon_port}"
        self.broadcaster = broadcaster
        self.tool_proxy_getter = tool_proxy_getter
        self._completion_registry = completion_registry
        self._owns_database = database is None and session_manager is None
        self._shutdown_complete = False

        # Capture event loop for thread-safe broadcasting (if running in async context)
        self._loop: asyncio.AbstractEventLoop | None
        try:
            self._loop = asyncio.get_running_loop()
        except RuntimeError:
            self._loop = None

        # Setup logging
        self.logger = logging.getLogger("gobby.hooks")
        self._project_id_resolver = ProjectIdResolver(
            logger=self.logger,
            ensure_project_in_db=lambda context: self._ensure_project_in_db(context),
        )

        # Store the creation-time LLM service and the runtime used to resolve
        # the current epoch's replacement per event.
        self._llm_service = llm_service
        self._config_runtime = config_runtime

        # Track sessions that have received full metadata injection
        # Key: "{platform_session_id}:{source}" - cleared on daemon restart
        self._injected_sessions: set[str] = set()
        self._pending_transcript_rechecks: dict[str, int] = {}

        # Create all subsystems via factory
        components = HookManagerFactory.create(
            daemon_host=daemon_host,
            daemon_port=daemon_port,
            llm_service=llm_service,
            llm_service_resolver=self._current_llm_service,
            config=config,
            hook_logger=self.logger,
            loop=self._loop,
            broadcaster=broadcaster,
            tool_proxy_getter=tool_proxy_getter,
            message_processor_resolver=message_processor_resolver or (lambda: None),
            agent_runner=agent_runner,
            completion_registry=completion_registry,
            config_runtime=config_runtime,
            database=database,
            session_manager=session_manager,
            get_machine_id=self.get_machine_id,
            resolve_project_id=self._resolve_project_id,
            code_index_trigger=code_index_trigger,
            memory_manager=memory_manager,
            terminal_manager=terminal_manager,
            terminal_runtime_registry=terminal_runtime_registry,
        )

        # Unpack all subsystems from factory components
        self._config = components.config
        self._memory_manager = components.memory_manager
        self._database = components.database
        self._daemon_client = components.daemon_client
        self._transcript_processor = components.transcript_processor
        self._session_task_manager = components.session_task_manager
        self._memory_storage = components.memory_storage
        self._task_manager = components.task_manager
        self._agent_run_manager = components.agent_run_manager
        self._worktree_manager = components.worktree_manager
        self._stop_registry = components.stop_registry
        self._progress_tracker = components.progress_tracker
        self._stuck_detector = components.stuck_detector
        self._workflow_loader = components.workflow_loader
        self._skill_manager = components.skill_manager
        self._pipeline_executor = components.pipeline_executor
        self._workflow_handler = components.workflow_handler
        self._webhook_dispatcher = components.webhook_dispatcher
        self._session_manager = cast(HookSessionManager, components.session_manager)
        self._project_id_resolver.session_manager = self._session_manager
        # Codex seat resolution decides /clear successors from their stored rows.
        local_machine_id = self.get_machine_id()
        configure_codex_seat_index(
            codex_stored_clear_context(self._session_manager.db, local_machine_id)
            if local_machine_id
            else None
        )
        self._session_coordinator = components.session_coordinator
        self._session_end_auto_link_worker = components.session_end_auto_link_worker
        self._health_monitor = components.health_monitor
        self._event_handlers = components.event_handlers

        # Wire callback for session summary generation (method lives on HookManager,
        # called from EventHandlers mixins during session-end and before-agent).
        self._event_handlers._dispatch_session_summaries_fn = self._dispatch_session_summaries

        # Inter-session message manager (for web chat -> CLI piggyback delivery)
        from gobby.storage.inter_session_messages import InterSessionMessageManager

        self._inter_session_msg_manager: InterSessionMessageManager | None = None
        if self._database:
            try:
                self._inter_session_msg_manager = InterSessionMessageManager(self._database)
            except Exception as e:
                self.logger.warning("Failed to create InterSessionMessageManager: %s", e)
        # Response metadata enrichment service
        from gobby.hooks.event_enrichment import EventEnricher

        self._enricher = EventEnricher(
            session_manager=self._session_manager,
            injected_sessions=self._injected_sessions,
            inter_session_msg_manager=self._inter_session_msg_manager,
        )

        # Auto-compaction hooks whose owner (parent or subagent) is unknown (#25683)
        self._compaction_ownership = CompactionOwnership()

        # Session lookup service (resolves platform session IDs from CLI external IDs)
        from gobby.hooks.session_lookup import SessionLookupService

        self._session_lookup = SessionLookupService(
            session_manager=self._session_manager,
            session_coordinator=self._session_coordinator,
            session_task_manager=self._session_task_manager,
            resolve_project_id=self._resolve_project_id,
            logger=self.logger,
        )

        # Start background health check monitoring
        self._start_health_check_monitoring()

        # Re-register active sessions with message processor (after daemon restart)
        self._reregister_active_sessions()

        self.logger.debug("HookManager initialized")

    @property
    def session_manager(self) -> "SessionManager":
        """Return the concrete session manager for diagnostics and tests."""
        return cast("SessionManager", self._session_manager)

    def _reregister_active_sessions(self) -> None:
        """Re-register active sessions with the message processor."""
        self._session_coordinator.reregister_active_sessions()

    def _start_health_check_monitoring(self) -> None:
        """Start background daemon health check monitoring."""
        self._health_monitor.start()

    @property
    def event_handlers(self) -> "EventHandlers":
        """Public access to hook event handlers for route and service integrations."""
        return self._event_handlers

    def _get_cached_daemon_status(self) -> tuple[bool, str | None, str, str | None]:
        """Get cached daemon status without making an HTTP call."""
        return self._health_monitor.get_cached_status()

    def handle(
        self,
        event: HookEvent,
    ) -> HookResponse:
        """Handle a unified HookEvent from any CLI source."""
        with create_span(
            "hook.handle",
            attributes={
                "event_type": str(event.event_type),
                "source": str(event.source),
            },
        ) as span:
            try:
                with hub_read_scope():
                    response = self._handle_internal(event)
                if span.is_recording():
                    span.set_attribute("decision", response.decision)
                return response
            except HookIngressError as exc:
                if span.is_recording():
                    span.record_exception(exc)
                    span.set_attribute("decision", "block")
                self.logger.warning("Rejecting malformed hook ingress: %s", exc)
                return HookResponse(decision="block", reason=str(exc))
            except Exception as e:
                if span.is_recording():
                    span.record_exception(e)
                raise

    async def handle_async(
        self,
        event: HookEvent,
    ) -> HookResponse:
        """Async entry point for event-loop hook callers."""
        with create_span(
            "hook.handle",
            attributes={
                "event_type": str(event.event_type),
                "source": str(event.source),
            },
        ) as span:
            try:
                with hub_read_scope():
                    response = await self._handle_internal_async(event)
                if span.is_recording():
                    span.set_attribute("decision", response.decision)
                return response
            except HookIngressError as exc:
                if span.is_recording():
                    span.record_exception(exc)
                    span.set_attribute("decision", "block")
                self.logger.warning("Rejecting malformed hook ingress: %s", exc)
                return HookResponse(decision="block", reason=str(exc))
            except Exception as e:
                if span.is_recording():
                    span.record_exception(e)
                raise

    def _handle_internal(self, event: HookEvent) -> HookResponse:
        """Internal handle logic wrapped by span."""
        replays, held = self._compaction_ownership.route(event)
        if held:
            return HookResponse(decision="allow")
        replayed = self._run_replays(replays)
        return merge_replayed_context(self._handle_routed(event), replayed)

    def _run_replays(self, replays: list[HookEvent]) -> list[HookResponse]:
        """Run settled compaction replays before the event that settled them.

        Only SessionStart responses are kept: the reset's context is returned to Claude on
        the settling event. PreCompact and PostCompact responses are not.
        """
        results: list[HookResponse] = []
        for replayed in replays:
            try:
                result = self._handle_internal(replayed)
            except Exception:
                self.logger.exception("Replaying held %s failed", replayed.event_type.value)
                continue
            if replayed.event_type == HookEventType.SESSION_START:
                results.append(result)
        return results

    def _handle_routed(self, event: HookEvent) -> HookResponse:
        # A not-ready cached status makes this gate check synchronously and, for
        # critical hooks, sleep between retries on the adapter thread (#23063).
        daemon_unavailable = ensure_daemon_ready(event, self._health_monitor, self.logger)
        if daemon_unavailable:
            return daemon_unavailable

        response = self._handle_after_daemon_ready(event)
        if isinstance(response, HookResponse):
            return response
        # Inclusive elapsed time: loop setup and teardown, the awaited handler
        # (handler_body), and response completion on a to_thread hop (#23063).
        return asyncio.run(response)

    async def _handle_internal_async(self, event: HookEvent) -> HookResponse:
        """Internal async handle logic wrapped by span."""
        if self._compaction_ownership.needs_transcripts(event):
            replays, held = await asyncio.to_thread(self._compaction_ownership.route, event)
        else:
            replays, held = self._compaction_ownership.route(event)
        if held:
            return HookResponse(decision="allow")
        replayed = await self._run_replays_async(replays)
        return merge_replayed_context(await self._handle_routed_async(event), replayed)

    async def _run_replays_async(self, replays: list[HookEvent]) -> list[HookResponse]:
        """Async twin of _run_replays."""
        results: list[HookResponse] = []
        for replayed in replays:
            try:
                result = await self._handle_internal_async(replayed)
            except Exception:
                self.logger.exception("Replaying held %s failed", replayed.event_type.value)
                continue
            if replayed.event_type == HookEventType.SESSION_START:
                results.append(result)
        return results

    async def _handle_routed_async(self, event: HookEvent) -> HookResponse:
        daemon_unavailable = await ensure_daemon_ready_async(
            event,
            self._health_monitor,
            self.logger,
        )
        if daemon_unavailable:
            return daemon_unavailable

        response = await asyncio.to_thread(self._handle_after_daemon_ready, event)
        if isinstance(response, HookResponse):
            return response
        return await response

    def _handle_after_daemon_ready(
        self,
        event: HookEvent,
        blocking_deadline: BlockingEffectDeadline | None = None,
    ) -> HookResponse | Coroutine[Any, Any, HookResponse]:
        """Run hook preparation, returning async handlers to the calling loop."""
        if blocking_deadline is None:
            blocking_deadline = new_blocking_effect_deadline()
        # A subagent's own compaction is not the parent's context loss: skip it
        # before any session lookup, handler or rule can reset the parent.
        if signal := subagent_boundary_signal(event):
            self.logger.info("Ignoring %s from a subagent (%s)", event.event_type.value, signal)
            return HookResponse(decision="allow")
        # SESSION_START is special: the handler establishes the canonical
        # platform session first (including pre-created web-chat rows). Doing a
        # generic lookup here can auto-register a stray duplicate before the
        # handler gets a chance to bind the real session.
        if event.event_type == HookEventType.SESSION_START:
            # Caller-supplied _platform_session_id (e.g. the X-Gobby-Session-Id
            # header) must be validated against storage before anything reads
            # it; unknown ids are popped so the handler binds the real session.
            self._session_lookup.validate_platform_session_metadata(event)
            project_resolution = resolve_hook_project_context(
                event,
                session_manager=self._session_manager,
                resolve_project_id=self._resolve_project_id,
                logger=self.logger,
            )
            if project_resolution.skipped:
                self.logger.debug(
                    "Skipping SESSION_START without project context: %s",
                    project_resolution.reason,
                )
                return HookResponse(decision="allow")
        else:
            project_resolution = resolve_hook_project_context(
                event,
                session_manager=self._session_manager,
                resolve_project_id=self._resolve_project_id,
                logger=self.logger,
            )
            if project_resolution.skipped:
                self.logger.debug(
                    "Skipping hook without project context: event=%s reason=%s",
                    event.event_type.value,
                    project_resolution.reason,
                )
                return HookResponse(decision="allow")
            # Resolve platform session_id from CLI external_id. Terminal
            # events defer session mutations (revive/backfill) until the
            # identity fence accepts the hook: a stale old-run SessionEnd
            # must not write dead-process terminal identity onto the
            # durable session.
            gated = event.event_type in TERMINAL_INGRESS_HOOK_TYPES
            platform_session_id = self._session_lookup.resolve(
                event,
                apply_session_mutations=not gated,
                cached_session=project_resolution.session,
            )
            if event.metadata.get("_native_subagent_binding") and event.event_type in (
                HookEventType.STOP,
                HookEventType.SESSION_END,
            ):
                self.logger.debug(
                    "Ignoring process-bound native child terminal hook: event=%s parent=%s",
                    event.event_type.value,
                    platform_session_id,
                )
                return HookResponse(decision="allow")
            if gated:
                if event.event_type == HookEventType.SESSION_END and platform_session_id:
                    session = self._session_manager.get(platform_session_id)
                    if session_end_targets_live_cli(
                        event, session, local_machine_id=self.get_machine_id()
                    ):
                        self.logger.info(
                            "Ignoring SESSION_END for live terminal CLI session %s",
                            platform_session_id,
                        )
                        return HookResponse(decision="allow")
                ingress = validate_managed_agent_hook(
                    event,
                    session_manager=self._session_manager,
                    agent_run_manager=self._agent_run_manager,
                    database=self._database,
                    completion_registry=self._completion_registry,
                    registry_loop=self._loop,
                )
                if not ingress.accepted:
                    if ingress.ambiguous:
                        self.logger.warning(
                            "Discarding ambiguous managed terminal hook envelope",
                            extra={
                                "event_type": event.event_type.value,
                                "session_id": platform_session_id,
                                "envelope_id": event.data.get("source_event_id"),
                                "reason": ingress.reason,
                            },
                        )
                    else:
                        self.logger.info(
                            "Ignoring stale managed hook for run %s (event=%s)",
                            ingress.run_id,
                            event.event_type.value,
                        )
                    return HookResponse(decision="allow")
                self._session_lookup.apply_session_mutations(event, platform_session_id)
            if platform_session_id and (delivery := decision_delivery(event)):
                delivery.session_id = platform_session_id
                delivery.settle_receipts(platform_session_id)
            if event.metadata.pop(
                "_session_just_materialized", False
            ) or has_deferred_help_activation(self, event):
                try:
                    materialized_response = activate_deferred_session(
                        self,
                        event,
                        blocking_deadline,
                    )
                except Exception as e:
                    self.logger.exception("Deferred session activation failed: %s", e)
                    return HookResponse(decision="allow", reason=f"Handler error: {e}")
                if event.source == SessionSource.GROK:
                    event.metadata["_session_just_materialized"] = True
                if materialized_response is not None:
                    try:
                        grok_pending_context.flush_response(self, event, materialized_response)
                    except Exception as e:
                        self.logger.exception("Grok materialization flush failed: %s", e)
                    event.metadata.pop("_session_just_materialized", None)
                    return materialized_response
            self._record_session_activity_pulse(event)

        self._record_machine_ingress(event)

        # Translate #N session references to UUIDs for MCP tool calls.
        # #N is human-friendly but ambiguous across projects (seq_num is per-project).
        # The hook has project context; the MCP server doesn't. Resolve here so
        # downstream tools get unambiguous UUIDs.
        self._resolve_session_refs_in_tool_input(event)
        if originator_refusal := foreign_originator_reason(event, self._session_manager):
            return HookResponse(decision="block", reason=originator_refusal)
        self._recheck_pending_transcript(event)

        if (
            event.source == SessionSource.CODEX
            and event.metadata.get("_native_hook_type") in {"PreToolUse", "PostToolUse"}
            and (session_id := event.metadata.get("_platform_session_id"))
        ):
            from gobby.workflows.state_manager import SessionVariableManager
            from gobby.workflows.task_tool_bindings import TaskToolBindings

            bindings = TaskToolBindings(SessionVariableManager(self._database), session_id)
            try:
                bindings.reconcile_native_failures(event)
                if event.event_type == HookEventType.AFTER_TOOL and bindings.is_abandoned(event):
                    return HookResponse(decision="allow")
            except Exception:
                self.logger.warning("Failed to reconcile native tool bindings", exc_info=True)
                if event.event_type == HookEventType.AFTER_TOOL:
                    # Unknown completion state cannot authorize adoption or validation credit.
                    return HookResponse(decision="allow")

        # Get handler for this event type
        handler = self._get_event_handler(event.event_type)
        if handler is None:
            self.logger.warning("No handler for event type: %s", event.event_type)
            return HookResponse(decision="allow")  # Fail-open for unknown events

        try:
            grok_pending_context.mark_briefing_turn(self, event)
        except Exception as e:
            self.logger.exception("Grok prompt classification failed: %s", e)

        # --- Evaluate rules and execute handler ---
        # For SESSION_START: run handler first to register the session and set
        # _platform_session_id, then evaluate rules with the correct session ID.
        # This ensures set_variable effects are stored under the platform session_id
        # rather than the CLI's external_id.
        # For Grok POST_COMPACT: handler first so usage reset and queued-context
        # clear happen before session_start(compact) YAML injects.
        # For all other events: evaluate rules first so block effects can prevent
        # handler execution.
        if event.event_type == HookEventType.SESSION_START:
            with create_span("hook.session_start.handler"):
                try:
                    response = handler(event)
                except HookIngressError:
                    raise
                except Exception as e:
                    self.logger.exception("Event handler %s failed: %s", event.event_type, e)
                    return HookResponse(decision="allow", reason=f"Handler error: {e}")

            # Blocked or sessionless starts never reach session-scoped work:
            # without a canonical _platform_session_id, rule evaluation would
            # fall back to a session id that has no sessions row.
            if response.decision in ("block", "deny") or not event.metadata.get(
                "_platform_session_id"
            ):
                return self._complete_response(
                    event,
                    response,
                    None,
                    preserve_original=True,
                    suppress_webhooks=True,
                )

            self._discard_pending_transcript_recheck(event)
            self._record_session_activity_pulse(event)
            reconcile_session_activation(event, self._event_handlers, logger=self.logger)

            with create_span("hook.session_start.rules"):
                workflow_context, blocking_response = self._evaluate_workflow_rules(
                    event, blocking_deadline
                )
                if blocking_response:
                    return self._complete_response(
                        event, blocking_response, workflow_context, preserve_original=True
                    )

            with create_span("hook.session_start.webhooks"):
                webhook_block = self._evaluate_blocking_webhooks(event, blocking_deadline)
                if webhook_block:
                    return self._complete_response(
                        event, webhook_block, workflow_context, preserve_original=True
                    )
        elif event.event_type == HookEventType.POST_COMPACT and event.source == SessionSource.GROK:
            with create_span("hook.post_compact.handler"):
                try:
                    response = handler(event)
                except Exception as e:
                    self.logger.exception("Event handler %s failed: %s", event.event_type, e)
                    return HookResponse(decision="allow", reason=f"Handler error: {e}")

            with create_span("hook.post_compact.rules"):
                workflow_context, blocking_response = self._evaluate_workflow_rules(
                    event, blocking_deadline
                )
                if blocking_response:
                    return self._complete_response(
                        event, blocking_response, workflow_context, preserve_original=True
                    )

            with create_span("hook.post_compact.webhooks"):
                webhook_block = self._evaluate_blocking_webhooks(event, blocking_deadline)
                if webhook_block:
                    return self._complete_response(
                        event, webhook_block, workflow_context, preserve_original=True
                    )
        else:
            if event.event_type in (HookEventType.BEFORE_AGENT, HookEventType.BEFORE_TOOL):
                reconcile_session_activation(event, self._event_handlers, logger=self.logger)

            workflow_context, blocking_response = self._evaluate_workflow_rules(
                event, blocking_deadline
            )
            if blocking_response:
                return self._complete_response(
                    event, blocking_response, workflow_context, preserve_original=True
                )
            webhook_block = self._evaluate_blocking_webhooks(event, blocking_deadline)
            if webhook_block:
                return self._complete_response(
                    event, webhook_block, workflow_context, preserve_original=True
                )

            try:
                response = handler(event)
                if inspect.isawaitable(response):
                    return self._complete_async_handler(event, response, workflow_context)
            except Exception as e:
                self.logger.exception("Event handler %s failed: %s", event.event_type, e)
                return HookResponse(decision="allow", reason=f"Handler error: {e}")

        return self._complete_response(event, response, workflow_context)

    async def _complete_async_handler(
        self,
        event: HookEvent,
        response: Awaitable[HookResponse],
        workflow_context: list[ContextPart] | None,
    ) -> HookResponse:
        try:
            resolved = await response
        except Exception as exc:
            self.logger.exception("Event handler %s failed: %s", event.event_type, exc)
            return HookResponse(decision="allow", reason=f"Handler error: {exc}")
        return await asyncio.to_thread(self._complete_response, event, resolved, workflow_context)

    def _complete_response(
        self,
        event: HookEvent,
        response: HookResponse,
        workflow_context: list[ContextPart] | None,
        *,
        preserve_original: bool = False,
        suppress_webhooks: bool = False,
    ) -> HookResponse:
        """Enrich and notify observers, preserving terminal block responses."""
        startup_context = event.metadata.pop("_startup_context", None)
        startup_system_message = event.metadata.pop("_startup_system_message", None)
        if isinstance(startup_context, list):
            response.add_context(*startup_context, prepend=True)
        if (
            response.system_message is None
            and isinstance(startup_system_message, str)
            and startup_system_message
        ):
            response.system_message = startup_system_message

        observer_response = copy.deepcopy(response) if preserve_original else response
        original_decision = response.decision
        original_reason = response.reason

        # Stringified call_tool arguments may be normalized for rule evaluation.
        # The MCP proxy validates/coerces the actual target arguments, so this
        # should not become a CLI retry/update payload. The pristine input copy
        # has served its rewrite-merge purpose by now and stays out of
        # observer and broadcast payloads.
        event.data.pop("_input_coerced", None)
        event.data.pop("_raw_tool_input", None)
        carries_validated_apply = event.data.pop(APPLY_REWRITE_KEY, None) is not None

        # An allowed rule evaluation's rewrite_input (PreToolUse) and response-metadata
        # effects override the handler's. A preserved terminal response is returned
        # unchanged, so observers skip them too.
        has_modified_input = "_modified_input" in event.metadata
        modified_input = event.metadata.pop("_modified_input", None)
        auto_approve = event.metadata.pop("_auto_approve", False)
        rule_fields = event.metadata.pop(RULE_RESPONSE_FIELDS_KEY, {})
        if not preserve_original:
            if has_modified_input:
                observer_response.modified_input = modified_input
                observer_response.auto_approve = auto_approve
            for name, value in rule_fields.items():
                setattr(observer_response, name, value)

        normalized_tool_name = (event.data or {}).get("tool_name")
        if isinstance(normalized_tool_name, str):
            observer_response.metadata.setdefault("_normalized_tool_name", normalized_tool_name)

        with create_span("hook.enrich"):
            try:
                self._enricher.enrich(event, observer_response, workflow_context=workflow_context)
            except Exception as e:
                self.logger.exception("Response enrichment failed: %s", e)

        try:
            grok_pending_context.process_response(
                self,
                event,
                response if preserve_original else observer_response,
            )
        except Exception as e:
            self.logger.exception("Grok pending-context stash failed: %s", e)

        if preserve_original:
            observer_response.decision = original_decision
            observer_response.reason = original_reason

        # A validated apply carries the patch body in modified_input. Broadcasts and
        # webhooks get a copy without it; the returned response keeps it for the CLI.
        exported = observer_response
        if carries_validated_apply:
            exported = copy.copy(observer_response)
            exported.modified_input = None

        schedule_hook_broadcast(
            self.broadcaster,
            event,
            exported,
            self._loop,
            self.logger,
        )

        # Dispatch non-blocking webhooks (fire-and-forget)
        if not suppress_webhooks:
            try:
                self._dispatch_webhooks_async(event, exported)
            except Exception as e:
                self.logger.warning("Non-blocking webhook dispatch failed: %s", e)

        if (delivery := decision_delivery(event)) and delivery.session_id:
            delivery.evaluated = True
        return response if preserve_original else observer_response

    def _get_event_handler(self, event_type: HookEventType) -> Any | None:
        """Get the handler method for a HookEventType."""
        return self._event_handlers.get_handler(event_type)

    @staticmethod
    def _summarize_mcp_calls(mcp_calls: list[dict[str, Any]]) -> list[str]:
        """Return compact server/tool labels for workflow-triggered MCP calls."""
        return WorkflowRuleEvaluator._summarize_mcp_calls(mcp_calls)

    def _log_workflow_evaluation(
        self,
        event: HookEvent,
        workflow_response: HookResponse,
        mcp_calls: list[dict[str, Any]],
    ) -> None:
        """Log workflow decisions, keeping routine allow decisions at debug level."""
        self._create_rule_evaluator()._log_workflow_evaluation(
            event,
            workflow_response,
            mcp_calls,
        )

    def evaluate_workflow_rules(
        self, event: HookEvent
    ) -> tuple[list[ContextPart] | None, HookResponse | None]:
        """Evaluate workflow rules and dispatch mcp_call effects."""
        return self._evaluate_workflow_rules(event)

    def _evaluate_workflow_rules(
        self,
        event: HookEvent,
        blocking_deadline: BlockingEffectDeadline | None = None,
    ) -> tuple[list[ContextPart] | None, HookResponse | None]:
        """Evaluate workflow rules and dispatch mcp_call effects."""
        return self._create_rule_evaluator(blocking_deadline).evaluate(event)

    def _create_rule_evaluator(
        self,
        blocking_deadline: BlockingEffectDeadline | None = None,
    ) -> WorkflowRuleEvaluator:
        """Create a rule evaluator bound to the manager's current dependencies."""

        def dispatch_mcp_calls(
            calls: list[dict[str, Any]],
            event: HookEvent,
        ) -> list[dict[str, Any]]:
            if blocking_deadline is None:
                return self._dispatch_mcp_calls(calls, event)
            return self._dispatch_mcp_calls(calls, event, deadline=blocking_deadline)

        return WorkflowRuleEvaluator(
            workflow_handler=self._workflow_handler,
            dispatch_mcp_calls=dispatch_mcp_calls,
            format_discovery_result=self._format_discovery_result,
            database=self._database,
            logger=self.logger,
            blocking_deadline=blocking_deadline,
        )

    async def _proxy_self_call(self, proxy: Any, tool: str, args: dict[str, Any]) -> dict[str, Any]:
        """Route _proxy/* tool calls to ToolProxyService methods directly."""
        return await mcp_dispatcher.proxy_self_call(proxy, tool, args)

    @staticmethod
    def _format_discovery_result(dr: dict[str, Any]) -> str:
        """Format a proxy discovery result for context injection."""
        return mcp_dispatcher.format_discovery_result(dr)

    def _dedup_skill_results(self, result: dict[str, Any], session_id: str) -> dict[str, Any]:
        """Filter already-suggested skills and low-relevance results."""
        return self._create_rule_evaluator().dedup_skill_results(result, session_id)

    def _current_llm_service(self) -> Any | None:
        """Resolve the current runtime epoch's LLM service, per event."""
        capture = getattr(self._config_runtime, "capture", None)
        if callable(capture):
            try:
                bundle = capture()
            except Exception:
                self.logger.debug("Hook LLM resolution fell back to creation-time service")
            else:
                resolved = getattr(bundle.services.get("ai_services"), "llm_service", None)
                if resolved is not None:
                    return resolved
        return self._llm_service

    def _dispatch_session_summaries(
        self,
        session_id: str,
        background: bool = False,
        done_event: threading.Event | None = None,
        set_awaiting_handoff: bool = False,
    ) -> None:
        """Fire session summary generation."""
        dispatcher = build_session_summary_dispatcher(
            session_manager=self._session_manager,
            llm_service=self._current_llm_service(),
            session_summary_config=getattr(self._config, "session_summary", None),
            database=self._database,
            loop=self._loop,
            logger=self.logger,
            memory_manager=self._memory_manager,
            config=self._config,
        )
        dispatcher.dispatch(
            session_id,
            _background=background,
            done_event=done_event,
            set_awaiting_handoff=set_awaiting_handoff,
        )

    def shutdown(self) -> None:
        """
        Clean up HookManager resources on daemon shutdown.

        Stops background health check monitoring and transcript watchers.
        Closes only database handles created by this HookManager.
        """
        if self._shutdown_complete:
            self.logger.debug("HookManager shutdown already complete")
            return

        self.logger.debug("HookManager shutting down")

        # Stop health check monitoring (delegated to HealthMonitor)
        self._health_monitor.stop()

        self._session_end_auto_link_worker.shutdown()
        self._close_webhook_dispatcher_sync()
        self._workflow_handler.shutdown()

        if self._owns_database and hasattr(self, "_database"):
            self._database.close()

        self._shutdown_complete = True
        self.logger.debug("HookManager shutdown complete")

    async def shutdown_async(self) -> None:
        """Clean up HookManager resources from an async shutdown context."""
        if self._shutdown_complete:
            self.logger.debug("HookManager shutdown already complete")
            return

        self.logger.debug("HookManager shutting down")

        # Stop health check monitoring (delegated to HealthMonitor)
        self._health_monitor.stop()

        await asyncio.to_thread(self._session_end_auto_link_worker.shutdown)
        await self._close_webhook_dispatcher_async()
        self._workflow_handler.shutdown()

        if self._owns_database and hasattr(self, "_database"):
            self._database.close()

        self._shutdown_complete = True
        self.logger.debug("HookManager shutdown complete")

    # ==================== HELPER METHODS ====================

    def get_machine_id(self) -> str | None:
        """Get unique machine identifier."""
        from gobby.utils.machine_id import get_machine_id as _get_machine_id

        return _get_machine_id()

    def _resolve_project_id(self, project_id: str | None, cwd: str | None) -> str:
        """Resolve project_id from explicit input, cwd, or personal fallback."""
        return self._project_id_resolver.resolve(project_id, cwd)

    def _ensure_project_in_db(self, project_context: dict[str, Any]) -> None:
        """Ensure project from project.json exists in the database."""
        self._project_id_resolver.ensure_project_in_db(project_context)
