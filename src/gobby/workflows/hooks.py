import asyncio
import concurrent.futures
import logging
import threading
from collections.abc import Callable
from copy import deepcopy
from time import monotonic
from typing import TYPE_CHECKING, Any

from psycopg.errors import QueryCanceled

from gobby.hooks.adapter_execution import decision_delivery
from gobby.hooks.effect_deadline import (
    BlockingEffectDeadline,
)
from gobby.hooks.events import (
    HookEvent,
    HookEventType,
    HookResponse,
    tool_execution_id,
)
from gobby.hooks.fifo_lock import CrossLoopFifoLock
from gobby.hooks.receipt_effects import STAGED_EFFECTS_FIELD, record_worker_staging
from gobby.storage.hub.operation_deadline import (
    DatabaseOperationDeadlineExceeded,
    database_operation_deadline,
)
from gobby.workflows.block_audit import audit_source_block, audit_source_block_sync
from gobby.workflows.engine.event_utils import _get_tool_identity, _target_task_id_for_event
from gobby.workflows.evaluation_runtime import (
    ChildEvaluationCancelled,
    WorkflowEvaluationTimeout,
)
from gobby.workflows.found_work_gate import (
    FOUND_WORK_GATE_ARMED_AT_VARIABLE,
    FoundWorkStopAnalyzer,
    is_found_work_deferral,
)
from gobby.workflows.hook_project_path import _is_known_no_repo_project, resolve_hook_project_path
from gobby.workflows.observer_dispatch import run_observers as _dispatch_observers
from gobby.workflows.step_context import get_active_step_workflow_context
from gobby.workflows.tool_context import WorkflowToolContextMixin
from gobby.workflows.worktree_shell_attribution import (
    begin_structured_edit_calls,
    mark_session_had_edits_if_claimed,
    release_structured_edit_calls,
    settle_background_worktree_shell_calls,
)

if TYPE_CHECKING:
    from gobby.storage.session_tasks import SessionTaskManager
    from gobby.storage.sessions import SessionManager
    from gobby.storage.tasks import LocalTaskManager
    from gobby.storage.terminals import TerminalManager
    from gobby.workflows.evaluation_runtime import WorkflowEvaluationRuntime

    from .engine import RuleEngine

logger = logging.getLogger(__name__)

DEFAULT_EVALUATION_TIMEOUT_SECONDS = 15.0
_DATABASE_TIMEOUTS = (DatabaseOperationDeadlineExceeded, QueryCanceled)


# Keeps the runtime wait ordered between the evaluation deadline it backstops
# and the adapter timeout enclosing it.
_RUNTIME_WAIT_MARGIN_SECONDS = 1.0


def _is_turn_start_event(event_type: HookEventType | str) -> bool:
    value = event_type.value if isinstance(event_type, HookEventType) else str(event_type)
    return value == HookEventType.BEFORE_AGENT.value


def _is_turn_end_event(event_type: HookEventType | str) -> bool:
    value = event_type.value if isinstance(event_type, HookEventType) else str(event_type)
    return value in {HookEventType.AFTER_AGENT.value, HookEventType.STOP.value}


_SNAPSHOT_ATOMS = frozenset({str, int, float, bool, type(None), bytes})


def snapshot_variables(variables: dict[str, Any]) -> dict[str, Any]:
    """Copy session variables for the change diff with the same equality as deepcopy.

    deepcopy of every hook's variables held the GIL for ~116 samples/min (#23359).
    Exact dicts and lists, the shapes decoded from the store, are walked directly;
    other values go to deepcopy with the same memo, so cycles and shared references
    copy as they would there. Dict keys are shared with the source; being hashable,
    they compare the same in the diff.
    """
    copied: dict[str, Any] = _snapshot_value(variables, {})
    return copied


def _snapshot_value(value: Any, memo: dict[int, Any]) -> Any:
    kind = type(value)
    if kind in _SNAPSHOT_ATOMS:
        return value
    if kind is not dict and kind is not list:
        return deepcopy(value, memo)
    if id(value) in memo:
        return memo[id(value)]
    if kind is dict:
        copied_dict: dict[Any, Any] = {}
        memo[id(value)] = copied_dict
        for key, item in value.items():
            copied_dict[key] = (
                item if type(item) in _SNAPSHOT_ATOMS else _snapshot_value(item, memo)
            )
        return copied_dict
    copied_list: list[Any] = []
    memo[id(value)] = copied_list
    for item in value:
        copied_list.append(item if type(item) in _SNAPSHOT_ATOMS else _snapshot_value(item, memo))
    return copied_list


class _EvalLockState:
    """Per-session evaluation lock plus registry bookkeeping."""

    lock: CrossLoopFifoLock
    references: int
    cleanup_pending: bool

    def __init__(self) -> None:
        self.lock = CrossLoopFifoLock()
        self.references = 0
        self.cleanup_pending = False


class WorkflowHookHandler(WorkflowToolContextMixin):
    """Integrates RuleEngine into the HookManager.

    Runs built-in observer functions (task claim tracking, MCP call tracking,
    plan mode detection) BEFORE rule evaluation so that rule conditions like
    ``mcp_called()``, ``task_claimed``, and ``mode_level`` work correctly.
    """

    def __init__(
        self,
        timeout: float = DEFAULT_EVALUATION_TIMEOUT_SECONDS,
        enabled: bool = True,
        rule_engine: "RuleEngine | None" = None,
        task_manager: "LocalTaskManager | None" = None,
        session_manager: "SessionManager | None" = None,
        session_task_manager: "SessionTaskManager | None" = None,
        config: Any | None = None,
        config_resolver: Callable[[], Any | None] | None = None,
        config_section_resolver: Callable[[str], Any | None] | None = None,
        llm_service_resolver: Callable[[], Any | None] | None = None,
        evaluation_runtime: "WorkflowEvaluationRuntime | None" = None,
        terminal_manager: "TerminalManager | None" = None,
    ):
        self.rule_engine = rule_engine
        self._task_manager = task_manager
        self._session_manager = session_manager
        self._session_task_manager = session_task_manager
        self.terminal_manager = terminal_manager
        self._config = config
        self._config_resolver = config_resolver or (lambda: self._config)
        # Per-hook readers resolve only their section; the whole config is a ~5 ms copy (#23359).
        self._config_section = config_section_resolver or (
            lambda name: getattr(self._config_resolver(), name, None)
        )
        self._found_work_analyzer = FoundWorkStopAnalyzer(
            llm_service_resolver=llm_service_resolver or (lambda: None),
            config_resolver=self._config_resolver,
            session_manager=session_manager,
            session_task_manager=session_task_manager,
            db=rule_engine.db if rule_engine is not None else None,
        )
        self._evaluation_runtime = evaluation_runtime
        self.timeout = timeout if timeout > 0 else None
        self._enabled = enabled

        # Session variable manager for persisting rule set_variable effects
        self._session_var_manager = None
        if rule_engine:
            from gobby.workflows.state_manager import SessionVariableManager

            self._session_var_manager = SessionVariableManager(rule_engine.db)

        # Some CLIs omit tool_input on AFTER_TOOL. Track the prior BEFORE_TOOL
        # context so progressive-discovery and task observers still see parity.
        self._initialize_tool_context_tracking()

        self._eval_locks_lock = threading.Lock()
        self._eval_locks: dict[str, _EvalLockState] = {}

    def _resolve_policy(self) -> tuple[bool, float | None]:
        workflow = self._config_section("workflow")
        if workflow is None:
            return self._enabled, self.timeout
        timeout = workflow.timeout
        return workflow.enabled, timeout if timeout > 0 else None

    def _reserve_eval_lock(self, session_id: str) -> _EvalLockState:
        """Reserve the per-session evaluation lock for one active or waiting event."""
        with self._eval_locks_lock:
            state = self._eval_locks.get(session_id)
            if state is None:
                state = _EvalLockState()
                self._eval_locks[session_id] = state
            state.references += 1
            return state

    def _release_eval_lock(
        self,
        session_id: str,
        state: _EvalLockState,
        *,
        cleanup: bool = False,
    ) -> None:
        """Release one registry reference and prune ended sessions after waiters drain."""
        with self._eval_locks_lock:
            current = self._eval_locks.get(session_id)
            if current is not state:
                return
            if cleanup:
                state.cleanup_pending = True
            state.references -= 1
            if state.references <= 0 and state.cleanup_pending:
                self._eval_locks.pop(session_id, None)

    def _resolve_project_path(self, event: HookEvent, worktree_root: str | None) -> str | None:
        """Resolve the best available filesystem path for workflow git checks."""
        return resolve_hook_project_path(self.rule_engine, event, worktree_root)

    def _handle_cancelled(self, event: HookEvent) -> HookResponse:
        """Handle CancelledError by logging and returning appropriate response."""
        controlled_shutdown = (
            self._evaluation_runtime is not None and self._evaluation_runtime.is_closing is True
        )
        log_cancelled = (
            logger.debug
            if controlled_shutdown and event.event_type != HookEventType.STOP
            else logger.warning
        )
        log_cancelled(
            "Workflow evaluation cancelled for %s session=%s source=%s",
            event.event_type,
            event.metadata.get("_platform_session_id") or event.session_id or "unknown",
            getattr(event.source, "value", event.source) or "unknown",
        )
        if event.event_type == HookEventType.BEFORE_TOOL or decision_delivery(event):
            if controlled_shutdown:
                # Keep shutdown cancellation outside Exception handlers in both
                # native hooks and web chat; neither may turn it into a decision.
                raise asyncio.CancelledError("Workflow evaluation cancelled during shutdown")
            response = HookResponse(
                decision="block",
                reason=(
                    "Workflow evaluation failed; blocking tool call for safety: "
                    "CancelledError: Workflow evaluation was cancelled."
                ),
            )
            audit_source_block_sync(
                self,
                event,
                rule_id="hook-before-tool-safety",
                reason=response.reason or "",
            )
            return response
        return HookResponse(decision="allow")

    def _run_observers(
        self,
        event: HookEvent,
        session_id: str,
        variables: dict[str, Any],
    ) -> set[str]:
        """Run built-in observer functions to populate tracking variables.

        Must run BEFORE rule evaluation so conditions have current data.
        Delegates to ``observer_dispatch.run_observers`` so the dispatch and
        its per-observer error handling stay a cohesive unit outside this module.
        """
        event.metadata.pop("_observed_claim_task_id", None)
        return _dispatch_observers(self, event, session_id, variables)

    async def _evaluate_rules(
        self,
        event: HookEvent,
        *,
        blocking_deadline: BlockingEffectDeadline | None = None,
    ) -> HookResponse:
        """Evaluate rules for a hook event using the RuleEngine.

        Loads variables, runs observers to populate tracking state,
        then evaluates rules. Persists any changed variables afterward.
        """
        if self.rule_engine is None:
            if decision_delivery(event):
                raise RuntimeError("Rule engine unavailable for tool decision")
            return HookResponse(decision="allow")

        try:
            # Canonical internal session id only. event.session_id is the
            # provider external id and must never key session-scoped
            # persistence; "" disables every session-scoped write below.
            session_id = event.metadata.get("_platform_session_id") or ""
            eval_lock_state = self._reserve_eval_lock(session_id) if session_id else None
            eval_lock_acquired = False

            try:
                if eval_lock_state:
                    lock_wait_started = monotonic()
                    await eval_lock_state.lock.acquire()
                    eval_lock_acquired = True
                    lock_wait = monotonic() - lock_wait_started
                    if blocking_deadline is not None:
                        blocking_deadline.extend(lock_wait)

                self._sync_tool_context(event, session_id)
                if isinstance(event.data, dict):
                    from gobby.hooks._normalization_apply_rewrite import applies_rewritten_input
                    from gobby.hooks.normalization import normalize_tool_fields

                    event.data.setdefault("cwd", event.cwd)
                    await asyncio.to_thread(
                        normalize_tool_fields,
                        event.data,
                        can_rewrite_input=applies_rewritten_input(event.source),
                    )

                # The owner's transcript is the only evidence that a background call ended.
                transcript_value = event.data.get("transcript_path")
                transcript_path = transcript_value if isinstance(transcript_value, str) else None
                # A background Bash call that ended settles its worktree overlap before it
                # adopts its edits, and both happen before this call's claimed-edit guards
                # read the ledger.
                if (
                    self._session_var_manager
                    and session_id
                    and event.event_type == HookEventType.BEFORE_TOOL
                ):
                    try:
                        if await settle_background_worktree_shell_calls(
                            self._session_var_manager, session_id, transcript_path
                        ):
                            await asyncio.to_thread(
                                mark_session_had_edits_if_claimed,
                                self._task_manager,
                                self._session_manager,
                                session_id,
                                logger,
                            )
                    except _DATABASE_TIMEOUTS:
                        raise
                    except Exception:
                        logger.warning("Failed to settle background worktree calls", exc_info=True)
                    try:
                        await asyncio.to_thread(
                            self._session_var_manager.settle_pending_shell_calls,
                            session_id,
                            transcript_path,
                        )
                    except _DATABASE_TIMEOUTS:
                        raise
                    except Exception:
                        logger.warning("Failed to settle background shell edits", exc_info=True)
                    try:
                        await self._session_var_manager.settle_background_git_operations(
                            session_id, transcript_path
                        )
                    except _DATABASE_TIMEOUTS:
                        raise
                    except Exception:
                        logger.warning("Failed to settle background Git operations", exc_info=True)

                # Load session-scoped variables (canonical store).
                # session_id may be "" for session-less events; session_variables.session_id
                # is a native uuid column, so skip the lookup instead of binding "".
                variables: dict[str, Any] = {}
                variable_load_failed = False
                if self._session_var_manager and session_id:
                    try:
                        variables = dict(
                            await asyncio.to_thread(
                                self._session_var_manager.get_variables,
                                session_id,
                            )
                        )
                    except _DATABASE_TIMEOUTS:
                        raise
                    except Exception as e:
                        if decision_delivery(event):
                            raise
                        if event.event_type == HookEventType.STOP:
                            logger.warning(
                                "Failed to load session variables on STOP - blocking for safety: %s",
                                e,
                                exc_info=True,
                            )
                            response = HookResponse(
                                decision="block",
                                reason="Could not load session state. Try again.",
                            )
                            await audit_source_block(
                                self,
                                event,
                                rule_id="variable-load-failure",
                                reason=response.reason or "",
                            )
                            return response
                        variable_load_failed = True
                        logger.debug(
                            "Could not load session variables for rules session=%s event=%s: %s",
                            session_id,
                            event.event_type,
                            e,
                            exc_info=True,
                        )

                # Inject active step details so stop gates can give actionable
                # lifecycle instructions.
                if variables.get("is_spawned_agent"):
                    try:
                        step_context = await asyncio.to_thread(
                            get_active_step_workflow_context,
                            self.rule_engine.db,
                            session_id,
                            # Completion handlers still need the binding that authorized
                            # this call, even when the tool just released the claim.
                            None if event.event_type == HookEventType.AFTER_TOOL else variables,
                        )
                        if step_context is not None:
                            variables["current_step"] = step_context.current_step
                            variables["current_step_status_message"] = (
                                step_context.status_message or ""
                            )
                            variables["current_step_description"] = step_context.description or ""
                            variables["current_step_idle"] = step_context.idle
                        else:
                            variables["current_step"] = ""
                            variables["current_step_status_message"] = ""
                            variables["current_step_description"] = ""
                            variables["current_step_idle"] = False
                    except _DATABASE_TIMEOUTS:
                        raise
                    except Exception as e:
                        logger.warning(
                            "Could not inject current_step from workflow instance "
                            "session=%s event=%s: %s",
                            session_id,
                            event.event_type,
                            e,
                            exc_info=True,
                        )

                # Lazy-init variable presets for sessions that started before gobby init.
                # Mirrors the baseline_dirty_files pattern below — one-time DB hit per session.
                if "_variable_defaults_loaded" not in variables:
                    try:
                        from gobby.workflows.variable_defaults import (
                            merge_unloaded_variable_defaults,
                        )

                        defaults = await asyncio.to_thread(
                            merge_unloaded_variable_defaults,
                            self.rule_engine.db,
                            session_id,
                            variables,
                        )
                        if defaults:
                            variables.update(defaults)
                            if (
                                self._session_var_manager
                                and session_id
                                and not variable_load_failed
                            ):
                                await asyncio.to_thread(
                                    self._session_var_manager.merge_variables,
                                    session_id,
                                    defaults,
                                )
                    except _DATABASE_TIMEOUTS:
                        raise
                    except Exception as e:
                        logger.warning(
                            "Could not lazy-load variable defaults session=%s project=%s: %s",
                            session_id,
                            event.project_id,
                            e,
                            exc_info=True,
                        )

                from gobby.workflows.git_utils import resolve_git_worktree_root_async

                metadata_path = event.metadata.get("project_path")
                worktree_root = await resolve_git_worktree_root_async(
                    event.cwd, metadata_path if isinstance(metadata_path, str) else None
                )
                project_path = await asyncio.to_thread(
                    self._resolve_project_path, event, worktree_root
                )
                if not project_path:
                    message = (
                        f"_evaluate_rules: no project_path resolved for session={session_id} "
                        f"event={event.event_type} source={event.source} "
                        f"cwd={event.cwd!r} project_id={event.project_id!r} "
                        f"metadata_path={event.metadata.get('project_path')!r}"
                    )
                    event_data = event.data if isinstance(event.data, dict) else {}
                    has_candidate_path = bool(
                        event.cwd
                        or event.metadata.get("project_path")
                        or event_data.get("project_path")
                    )
                    if _is_known_no_repo_project(event.project_id) or has_candidate_path:
                        logger.debug(message)
                    else:
                        logger.warning(message)

                event_data = event.data if isinstance(event.data, dict) else {}
                # close_task verifies its own attributed paths inside the close
                # transaction, so its before_tool gate does not pre-judge them.
                skip_ledger_dirty_state = event.event_type == HookEventType.BEFORE_TOOL and (
                    _get_tool_identity(event_data) in {"close_task", "gobby-tasks:close_task"}
                )

                from gobby.workflows.ledger_reconcile import (
                    git_activity_detected,
                    reconcile_edit_ledgers,
                    session_dirty_file_set,
                )
                from gobby.workflows.task_claim_state import (
                    target_task_has_edits,
                    task_edited_file_set,
                )

                target_task_id = _target_task_id_for_event(event, variables)
                variables["target_task_has_edits"] = target_task_has_edits(
                    variables, target_task_id
                )
                variables["target_task_has_commits"] = False
                if (
                    event.event_type == HookEventType.BEFORE_TOOL
                    and variables["target_task_has_edits"]
                    and target_task_id
                    and self._task_manager
                    and _get_tool_identity(event_data)
                    in {
                        "gobby-tasks:close_task",
                        "gobby-tasks:de_escalate_task",
                    }
                ):
                    try:
                        task = await asyncio.to_thread(
                            self._task_manager.get_task,
                            target_task_id,
                        )
                    except ValueError:
                        logger.debug("Commit gate target task no longer exists: %s", target_task_id)
                    else:
                        variables["target_task_has_commits"] = bool(task.commits)

                # A structured edit is in flight from before its rules are judged, so a Bash
                # call that settles after that judgment finds it. A block releases it below.
                if (
                    event.event_type == HookEventType.BEFORE_TOOL
                    and session_id
                    and event.project_id
                    and self._session_var_manager
                ):
                    try:
                        await asyncio.to_thread(
                            begin_structured_edit_calls,
                            self._session_var_manager,
                            session_id,
                            event,
                        )
                    except _DATABASE_TIMEOUTS:
                        raise
                    except Exception:
                        logger.warning(
                            "Failed to register structured edit in flight", exc_info=True
                        )

                eval_context: dict[str, Any] = {
                    "foreign_dirty_edit_conflict": "",
                    "foreign_landing_merge": False,
                    "session_owned_reviewable_paths": None,
                }
                if (
                    event.event_type == HookEventType.BEFORE_TOOL
                    and session_id
                    and event.project_id
                    and project_path
                ):
                    from gobby.workflows.commit_guard import (
                        foreign_dirty_edit_conflict,
                        foreign_staged_commit_conflict,
                    )

                    eval_context[
                        "foreign_staged_commit_conflict"
                    ] = await foreign_staged_commit_conflict(
                        self.rule_engine.db,
                        event,
                        session_id=session_id,
                        project_id=event.project_id,
                        project_path=project_path,
                    )
                    canonical_paths = event_data.get("canonical_file_paths") or event_data.get(
                        "canonical_file_path"
                    )
                    if event_data.get("canonical_tool_kind") == "write" and canonical_paths:
                        eval_context[
                            "foreign_dirty_edit_conflict"
                        ] = await foreign_dirty_edit_conflict(
                            self.rule_engine.db,
                            event,
                            session_id=session_id,
                            project_id=event.project_id,
                            project_path=project_path,
                        )
                else:
                    eval_context["foreign_staged_commit_conflict"] = ""

                # A base merge the definition's merge capability admits is a step the
                # task and review gates do not cover. Only the capability reaches here.
                from gobby.workflows.base_merge_commits import (
                    NOT_ADMITTED,
                    base_merge_admission,
                )

                base_merge = NOT_ADMITTED
                if (
                    event.event_type == HookEventType.BEFORE_TOOL
                    and session_id
                    and event.project_id
                    and project_path
                ):
                    from gobby.workflows.observer_utils import _extract_shell_command

                    base_merge = await base_merge_admission(
                        self.rule_engine.db,
                        session_id=session_id,
                        project_id=event.project_id,
                        project_path=project_path,
                        cwd=event.cwd if isinstance(event.cwd, str) else None,
                        command=_extract_shell_command(event),
                        tool_kind=event.data.get("canonical_tool_kind"),
                        tool_input=event.data.get("tool_input"),
                    )
                eval_context["base_merge_git_step"] = base_merge.git_step
                eval_context["base_merge_write"] = base_merge.write

                # The code-review gates skip a commit that records nothing OCR
                # would review. Needs no session, because the gates block a
                # session-less commit too.
                eval_context["commit_has_reviewable_paths"] = True
                eval_context["commit_records_only_plan_paths"] = False
                if event.event_type == HookEventType.BEFORE_TOOL and project_path:
                    from gobby.workflows.code_review_scope import inspect_commit_review_scope

                    review_scope = await inspect_commit_review_scope(
                        event,
                        project_path,
                        variables,
                        db=self.rule_engine.db,
                        base_merge_git_step=base_merge.git_step,
                    )
                    eval_context["commit_has_reviewable_paths"] = review_scope.has_reviewable_paths
                    eval_context["commit_records_only_plan_paths"] = (
                        review_scope.records_only_plan_paths
                    )
                    owned_paths = review_scope.session_owned_reviewable_paths
                    eval_context["session_owned_reviewable_paths"] = (
                        list(owned_paths) if owned_paths is not None else None
                    )

                if event.event_type == HookEventType.AFTER_TOOL and session_id and event.project_id:
                    from gobby.workflows.code_review_freshness import is_foreign_landing_merge
                    from gobby.workflows.observer_utils import _extract_shell_command

                    eval_context["foreign_landing_merge"] = await asyncio.to_thread(
                        is_foreign_landing_merge,
                        self.rule_engine.db,
                        _extract_shell_command(event),
                        session_id=session_id,
                        project_id=event.project_id,
                    )

                # Snapshot BEFORE observers to capture both observer and rule changes in the diff
                pre_eval = snapshot_variables(variables)

                # Run built-in observers BEFORE rule evaluation
                observer_failures = await asyncio.to_thread(
                    self._run_observers,
                    event,
                    session_id,
                    variables,
                )
                if (
                    event.event_type == HookEventType.STOP
                    and "reconcile_claimed_tasks" in observer_failures
                ):
                    response = HookResponse(
                        decision="block",
                        reason="Could not reconcile claimed tasks. Try again.",
                    )
                    await audit_source_block(
                        self,
                        event,
                        rule_id="reconciliation-failure",
                        reason=response.reason or "",
                        variables=variables,
                    )
                    return response

                # Git runs only after the session's own git activity, and only
                # over the ledger's paths, to release what it reports clean.
                if (
                    event.event_type == HookEventType.AFTER_TOOL
                    and session_id
                    and project_path
                    and self._session_var_manager
                    and not variable_load_failed
                    and git_activity_detected(event)
                ):
                    released = await reconcile_edit_ledgers(
                        variables,
                        session_id,
                        variable_manager=self._session_var_manager,
                        project_path=project_path,
                    )
                    if released:
                        logger.debug(
                            "Session %s released clean ledger paths: %s", session_id, released
                        )
                        variables["target_task_has_edits"] = target_task_has_edits(
                            variables, target_task_id
                        )

                # Dirty state is the daemon's edit ledger; no hook event asks git.
                eval_context["has_dirty_files"] = not skip_ledger_dirty_state and bool(
                    session_dirty_file_set(variables)
                )
                eval_context["target_task_has_edits"] = variables["target_task_has_edits"]
                eval_context["has_target_task_dirty_files"] = not skip_ledger_dirty_state and bool(
                    task_edited_file_set(variables, target_task_id)
                )

                eval_context["found_work_shirk"] = False
                eval_context["found_work_shirk_confirmed"] = False
                eval_context["terminal_validation_failure"] = False
                eval_context["terminal_validation_failure_commands"] = []
                eval_context["unclaimed_found_work"] = False
                eval_context["unclaimed_found_work_tasks"] = []
                if (
                    _is_turn_end_event(event.event_type)
                    and session_id
                    and not variables.get("plan_mode")
                    and not variables.get("is_spawned_agent")
                ):
                    facts = await self._found_work_analyzer.analyze(
                        event=event,
                        session_id=session_id,
                        variables=variables,
                        project_path=project_path,
                    )
                    eval_context["found_work_shirk"] = facts.shirk
                    eval_context["found_work_shirk_confirmed"] = facts.shirk_confirmed
                    eval_context["terminal_validation_failure"] = bool(
                        facts.terminal_validation_failures
                    )
                    eval_context["terminal_validation_failure_commands"] = list(
                        facts.terminal_validation_failures
                    )

                if _is_turn_end_event(event.event_type) and session_id:
                    deferred = {
                        ref
                        for ref in (variables.get("_found_work_deferred_tasks") or ())
                        if isinstance(ref, str)
                    }
                    unclaimed_tasks = await asyncio.to_thread(
                        self._found_work_analyzer.unclaimed_found_work,
                        session_id,
                        armed_at=variables.get(FOUND_WORK_GATE_ARMED_AT_VARIABLE),
                        deferred=frozenset(deferred),
                    )
                    prompt = str(variables.get("_current_user_prompt") or "")
                    if unclaimed_tasks and is_found_work_deferral(prompt):
                        # A deferral names the refs open when the user gave it, so
                        # latch those into session state. Re-reading the live prompt
                        # would revoke it at the next compaction, whose continuation
                        # turn carries harness text instead of the user's words.
                        deferred.update(unclaimed_tasks)
                        variables["_found_work_deferred_tasks"] = sorted(deferred)
                        unclaimed_tasks = ()
                    eval_context["unclaimed_found_work"] = bool(unclaimed_tasks)
                    eval_context["unclaimed_found_work_tasks"] = list(unclaimed_tasks)

                response = await self.rule_engine.evaluate(
                    event=event,
                    session_id=session_id,
                    variables=variables,
                    eval_context=eval_context,
                    blocking_deadline=blocking_deadline,
                )
                if (
                    event.event_type == HookEventType.BEFORE_TOOL
                    and session_id
                    and (call_id := tool_execution_id(event))
                    and response.decision == "block"
                    and self._session_var_manager
                ):
                    try:
                        await asyncio.to_thread(
                            self._session_var_manager.cancel_git_operation_call, session_id, call_id
                        )
                        await asyncio.to_thread(
                            release_structured_edit_calls,
                            self._session_var_manager,
                            session_id,
                            call_id,
                        )
                    except _DATABASE_TIMEOUTS:
                        raise
                    except Exception:
                        logger.warning("Failed to release structured edit in flight", exc_info=True)

                staged_payload = response.metadata.get(STAGED_EFFECTS_FIELD)
                staged_keys: set[str] = set()
                if isinstance(staged_payload, dict):
                    record_worker_staging(staged_payload)
                    updates = staged_payload.get("session_variables")
                    if isinstance(updates, dict):
                        staged_keys = {key for key in updates if isinstance(key, str)}

                # Persist all variables changed by observers OR rule effects.
                # Skip when session state could not be loaded or session_id is "".
                # on_receipt mutations stay in the receipt until acknowledgment.
                if self._session_var_manager and session_id and not variable_load_failed:
                    changed = {
                        k: v
                        for k, v in variables.items()
                        if k not in staged_keys and (k not in pre_eval or pre_eval[k] != v)
                    }
                    if changed:
                        await asyncio.to_thread(
                            self._session_var_manager.merge_variables,
                            session_id,
                            changed,
                            observed_claim_task_id=event.metadata.get("_observed_claim_task_id"),
                            reconcile_claims=event.event_type == HookEventType.SESSION_START
                            or _is_turn_end_event(event.event_type),
                        )

                return response
            finally:
                if eval_lock_state:
                    if eval_lock_acquired:
                        eval_lock_state.lock.release()
                    self._release_eval_lock(
                        session_id,
                        eval_lock_state,
                        cleanup=event.event_type == HookEventType.SESSION_END,
                    )
        except (DatabaseOperationDeadlineExceeded, QueryCanceled):
            raise
        except Exception as e:
            logger.exception("RuleEngine evaluation failed: %s", e)
            raise

    async def evaluate_async(
        self,
        event: HookEvent,
        *,
        blocking_deadline: BlockingEffectDeadline | None = None,
    ) -> HookResponse:
        """Evaluate rules asynchronously for callers that already own the loop."""
        enabled, timeout = self._resolve_policy()
        if not enabled:
            return HookResponse(decision="allow")
        if timeout is None:
            return await self._evaluate_rules(event, blocking_deadline=blocking_deadline)

        try:
            with database_operation_deadline(timeout_seconds=timeout):
                return await asyncio.wait_for(
                    self._evaluate_rules(event, blocking_deadline=blocking_deadline),
                    timeout=timeout,
                )
        except (TimeoutError, *_DATABASE_TIMEOUTS) as exc:
            session_id = event.metadata.get("_platform_session_id") or ""
            raise WorkflowEvaluationTimeout(
                event_type=event.event_type,
                session_id=session_id,
                timeout_seconds=timeout,
            ) from exc

    def evaluate(
        self,
        event: HookEvent,
        *,
        blocking_deadline: BlockingEffectDeadline | None = None,
    ) -> HookResponse:
        """Evaluate rules for a hook event.

        Primary entry point for workflow evaluation.
        """
        enabled, timeout = self._resolve_policy()
        if not enabled:
            return HookResponse(decision="allow")
        # ``evaluate_async`` owns the evaluation deadline; this only bounds the
        # wait so a wedged runtime cannot hold this adapter thread forever.
        runtime_wait = None if timeout is None else timeout + _RUNTIME_WAIT_MARGIN_SECONDS
        try:
            try:
                asyncio.get_running_loop()
            except RuntimeError:
                if self._evaluation_runtime is None:
                    raise RuntimeError(
                        "Synchronous workflow evaluation requires a runtime"
                    ) from None
                response = self._evaluation_runtime.run(
                    self.evaluate_async(event, blocking_deadline=blocking_deadline),
                    timeout=runtime_wait,
                )
                # The runtime evaluates on its own "gobby-workflow-runtime"
                # thread while ``take_worker_staging`` runs on this adapter
                # thread, so the staged payload travels back in the response and
                # is re-recorded here. Without it the receipt is prepared empty
                # and every on_receipt ``acknowledge_variable`` is lost (#21424).
                # Re-recording is an idempotent merge, so it stays correct when
                # the staging buffer already crossed the hop by context.
                staged = response.metadata.get(STAGED_EFFECTS_FIELD)
                if isinstance(staged, dict) and staged:
                    record_worker_staging(staged)
                return response
            if decision_delivery(event):
                raise RuntimeError("Synchronous tool decision requires an adapter worker")
            logger.warning("Could not run workflow engine: Event loop is already running.")
            return HookResponse(decision="allow")

        except ChildEvaluationCancelled:
            # An in-band child of the evaluation cancelled; the evaluation
            # task itself was never cancelled, so this is an ordinary
            # failure, not a canceller of the evaluation (#22706). Do not
            # route it to _handle_cancelled, which would both drop the
            # turn-start work the cancellation is blamed for and mislabel
            # the source.
            raise
        except (asyncio.CancelledError, concurrent.futures.CancelledError):
            return self._handle_cancelled(event)
        except WorkflowEvaluationTimeout:
            raise
        except TimeoutError as exc:
            # The runtime never scheduled the coroutine, so it raised nothing of
            # its own. Report it as an evaluation timeout so the hook boundary
            # degrades it the same way, with the same diagnostics.
            raise WorkflowEvaluationTimeout(
                event_type=event.event_type,
                session_id=event.metadata.get("_platform_session_id") or "",
                timeout_seconds=runtime_wait if runtime_wait is not None else 0.0,
            ) from exc
        except Exception as e:
            logger.exception("Error evaluating rules: %s: %s", type(e).__name__, e)
            raise

    def shutdown(self) -> None:
        """Shut down the isolated evaluation runtime, if configured."""
        if self._evaluation_runtime is not None:
            self._evaluation_runtime.shutdown()

    def handle(
        self,
        event: HookEvent,
        *,
        blocking_deadline: BlockingEffectDeadline | None = None,
    ) -> HookResponse:
        """Handle a hook event by evaluating declarative rules."""
        return self.evaluate(event, blocking_deadline=blocking_deadline)
