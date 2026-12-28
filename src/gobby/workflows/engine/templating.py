"""Templating and condition evaluation for the rule engine.

Handles building eval context, Jinja2 rendering, SafeExpressionEvaluator
integration, and helper function construction.
"""

import logging
from collections.abc import Callable
from typing import Any, NoReturn

import psycopg
from jinja2.exceptions import SecurityError

from gobby.hooks.events import HookEvent
from gobby.hooks.normalization import (
    ToolInputError,
    is_non_object_tool_input,
    tool_input_error,
)
from gobby.mcp_proxy._call_tool_wrapper import (
    CALL_TOOL_ARGUMENT_FIELDS,
    call_tool_arguments_refusal,
    canonical_call_tool_input,
)
from gobby.skills.formatting import skill_fetch_batch_directive, skill_fetch_directive
from gobby.storage.hub.operation_deadline import DatabaseOperationDeadlineExceeded
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.session_resolution import is_session_uuid
from gobby.workflows.enforcement.blocking import (
    claimed_task_source_code_write,
    get_touched_file_paths,
    is_argumentless_proxy_tool,
    is_current_plan_artifact,
    is_discovery_tool,
    is_gobby_call_tool,
    is_message_delivery_tool,
    is_operator_tool,
    is_plan_file,
    is_tool_unlocked,
    plan_write_paths_allowed,
    requires_task_for_any_touched_file,
    schema_lease_key,
)
from gobby.workflows.evaluation_context import freeze_evaluation_value, snapshot_evaluation_context
from gobby.workflows.safe_evaluator import SafeExpressionEvaluator, build_condition_helpers
from gobby.workflows.templates import TemplateEngine

logger = logging.getLogger(__name__)


def build_rule_condition_helpers(
    ctx: dict[str, Any],
    *,
    task_manager: Any = None,
    session_manager: Any = None,
) -> dict[str, Callable[..., Any]]:
    """Construct the hook engine's helper registry without invoking any helper."""
    funcs = build_condition_helpers(
        task_manager=task_manager, context=ctx, session_manager=session_manager
    )
    funcs.update(
        {
            "isinstance": isinstance,
            "is_tool_unlocked": lambda ti: is_tool_unlocked(ti, ctx.get("variables", {})),
            "is_argumentless_proxy_tool": is_argumentless_proxy_tool,
            "schema_lease_key": schema_lease_key,
            "is_discovery_tool": is_discovery_tool,
            "is_operator_tool": is_operator_tool,
            "is_plan_file": is_plan_file,
            "is_current_plan_artifact": lambda file_path, artifact_path: is_current_plan_artifact(
                file_path, artifact_path, project_path=(ctx.get("project") or {}).get("path")
            ),
            "get_touched_file_paths": get_touched_file_paths,
            "plan_write_paths_allowed": (
                lambda tool_input,
                provider,
                artifact_path=None,
                require_current_artifact=False,
                plan_files=None: (
                    plan_write_paths_allowed(
                        tool_input,
                        provider,
                        artifact_path,
                        require_current_artifact,
                        project_path=(ctx.get("project") or {}).get("path"),
                        event_data=(
                            ctx["event"].data if isinstance(ctx.get("event"), HookEvent) else None
                        ),
                        plan_files=plan_files,
                    )
                )
            ),
            "claimed_task_source_code_write": claimed_task_source_code_write,
            "requires_task_for_any_touched_file": requires_task_for_any_touched_file,
            "is_message_delivery_tool": is_message_delivery_tool,
            "skill_fetch_batch_directive": skill_fetch_batch_directive,
            "skill_fetch_directive": skill_fetch_directive,
            "has_pending_messages": lambda session_id: False,
            "pending_message_count": lambda session_id: 0,
            "has_active_agent_wait": lambda: bool(ctx.get("_has_active_agent_wait", False)),
            "has_active_coordination_wait": lambda: bool(
                ctx.get("_has_active_coordination_wait", False)
            ),
            "has_durable_stop_wait": lambda: bool(ctx.get("_has_durable_stop_wait", False)),
        }
    )
    return funcs


def is_resolved_project(project: Any) -> bool:
    """Return whether a session's ``project`` variable can stand in for resolution.

    A failed resolution leaves ``id`` as ``unknown`` with the event cwd as its path.
    Reusing it would pin the session to no project, so it is resolved again.
    """
    return (
        isinstance(project, dict) and bool(project.get("path")) and project.get("id") != "unknown"
    )


class ToolInputUnavailableError(RuntimeError):
    """A rule read a tool input that arrived as invalid JSON, non-object JSON, or a non-object."""


class UnavailableToolInput(dict[str, Any]):
    """Rule-context stand-in for a tool input marked unavailable by normalization.

    It stays a ``dict`` so ``isinstance`` guards pass, but every read raises:
    ``_evaluate_condition`` then fails closed for block effects and open for others.
    """

    def __init__(self, error: ToolInputError) -> None:
        super().__init__()
        self.error = error

    def _unavailable(self, *_args: object, **_kwargs: object) -> NoReturn:
        raise ToolInputUnavailableError(
            f"tool input unavailable ({self.error['code']} in {self.error['field']})"
        )

    __getitem__ = __contains__ = __iter__ = __len__ = __eq__ = __ne__ = _unavailable
    get = keys = items = values = copy = _unavailable


class TemplatingMixin:
    """Mixin providing templating and condition evaluation methods for RuleEngine."""

    db: HubDatabase

    def _resolve_project_info(
        self,
        event: HookEvent,
        project_from_vars: Any = None,
    ) -> dict[str, Any]:
        """Resolve project context once before evaluating an event's rules."""
        if is_resolved_project(project_from_vars):
            return dict(project_from_vars)

        project_info = (
            dict(project_from_vars)
            if isinstance(project_from_vars, dict)
            else {"name": "Unknown", "id": "unknown", "path": ""}
        )
        project_info.setdefault("name", "Unknown")
        project_info.setdefault("id", "unknown")
        project_info.setdefault("path", "")

        try:
            from gobby.storage.projects import LocalProjectManager
            from gobby.storage.sessions import SessionManager

            project_manager = LocalProjectManager(self.db)
            project_id = event.project_id
            session_id = event.metadata.get("_platform_session_id")
            if isinstance(session_id, str) and session_id:
                session_db = SessionManager(self.db).get(session_id)
                if session_db and session_db.project_id:
                    project_id = session_db.project_id

            if project_id:
                proj = project_manager.get(project_id)
                if proj:
                    from gobby.storage.project_checkouts import (
                        CheckoutNotFoundError,
                        require_root,
                    )
                    from gobby.storage.workspace_machine_scope import require_local_machine_id

                    checkout_path = project_info.get("path", "")
                    try:
                        machine_id = require_local_machine_id(
                            None, resource_kind="project_checkout", resource_id=proj.id
                        )
                        checkout_path = require_root(self.db, proj.id, machine_id)
                    except CheckoutNotFoundError:
                        pass
                    project_info.update(
                        {
                            "name": proj.name,
                            "id": proj.id,
                            "path": checkout_path,
                        }
                    )
        except (DatabaseOperationDeadlineExceeded, psycopg.errors.QueryCanceled):
            raise
        except (OSError, psycopg.Error) as e:
            logger.warning("Storage failure resolving project info for template context: %s", e)
        except (AttributeError, KeyError, TypeError, ValueError) as e:
            logger.debug("Failed to resolve project info for template context: %s", e)

        if not project_info.get("path"):
            cwd = event.cwd or event.data.get("cwd")
            if cwd:
                project_info["path"] = cwd
        return project_info

    @staticmethod
    def _rule_tool_input(event: HookEvent) -> dict[str, Any]:
        """Return the tool input seen by rule conditions, including proxy arguments."""
        unavailable = tool_input_error(event.data)
        if unavailable is not None:
            return UnavailableToolInput(unavailable)
        tool_input = event.data.get("tool_input")
        if is_non_object_tool_input(tool_input):
            # A non-object that skipped normalization is unusable, never an empty object.
            return UnavailableToolInput({"field": "tool_input", "code": "non_object"})
        raw_tool_input = tool_input or event.data.get("arguments") or {}
        if not isinstance(raw_tool_input, dict):
            raw_tool_input = {}

        # For MCP call_tool, unwrap target arguments so rule conditions can
        # reference inner tool params (commit_sha, reason, etc.) directly. The
        # proxy's canonical routing fields (server_name, tool_name) are overlaid
        # so is_tool_unlocked / schema_lease_key / block reasons key the same pair.
        # Arguments the proxy will refuse reach conditions as a typed
        # ``call_tool_arguments_error`` in place of the raw value, so a condition
        # never calls a mapping method on a string (#23125).
        tool_name = event.data.get("tool_name", "")
        if is_gobby_call_tool(tool_name):
            wrapper_input = canonical_call_tool_input(raw_tool_input)
            refusal = call_tool_arguments_refusal(raw_tool_input)
            inner_args = wrapper_input.get("arguments")
            if refusal is not None:
                raw_tool_input = {
                    key: value
                    for key, value in wrapper_input.items()
                    if key not in CALL_TOOL_ARGUMENT_FIELDS
                }
                raw_tool_input["call_tool_arguments_error"] = refusal
            elif isinstance(inner_args, dict):
                raw_tool_input = dict(inner_args)
                for field in ("server_name", "tool_name"):
                    if field in wrapper_input:
                        raw_tool_input[field] = wrapper_input[field]
            else:
                raw_tool_input = wrapper_input

        return raw_tool_input

    def _build_eval_context(
        self,
        event: HookEvent,
        variables: dict[str, Any],
        extra_context: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """Build evaluation context for condition checking."""

        frozen_variables = freeze_evaluation_value(variables)
        ctx: dict[str, Any] = snapshot_evaluation_context(
            {
                "variables": frozen_variables,
                "event": event,
                "tool_input": self._rule_tool_input(event),
                "source": event.source.value if event.source else None,
            }
        )

        project_from_vars = frozen_variables.get("project")
        if isinstance(project_from_vars, dict) and project_from_vars.get("path"):
            ctx["project"] = project_from_vars
        else:
            ctx["project"] = freeze_evaluation_value(
                self._resolve_project_info(event, project_from_vars)
            )

        # Flatten variables at top level for convenience
        for key, val in frozen_variables.items():
            if key not in ctx:
                ctx[key] = val

        # Add extra context (LazyBool thunks, etc.)
        if extra_context:
            ctx.update(snapshot_evaluation_context(extra_context))

        return ctx

    def _build_allowed_funcs(self, ctx: dict[str, Any]) -> dict[str, Callable[..., Any]]:
        """Build the shared helper-function dict for condition evaluation and template rendering."""
        funcs = build_rule_condition_helpers(
            ctx,
            task_manager=getattr(self, "_task_manager", None),
            session_manager=getattr(self, "_session_manager", None),
        )
        funcs["has_pending_messages"] = self._has_pending_messages
        funcs["pending_message_count"] = self._pending_message_count
        return funcs

    def _render_template(
        self, template: str, ctx: dict[str, Any], allowed_funcs: dict[str, Callable[..., Any]]
    ) -> str:
        """Render a Jinja2 template string with eval context and helper functions."""
        if "{{" not in template and "{%" not in template:
            return template
        try:
            render_ctx = {**ctx, **allowed_funcs}
            engine = TemplateEngine(strict_undefined=False)
            return engine.render(template, render_ctx)
        except (SecurityError, DatabaseOperationDeadlineExceeded, psycopg.errors.QueryCanceled):
            raise
        except ToolInputUnavailableError as e:
            # Raw Jinja is no explanation; say why the input could not be read.
            return f"{e}: resend the call with its complete arguments as a JSON object."
        except Exception as e:
            logger.warning("Failed to render template: %s", e)
            return template

    def _has_pending_messages(self, session_id: str) -> bool:
        """Index probe: are there any undelivered messages for this session?"""
        if not is_session_uuid(session_id):
            return False
        row = self.db.fetchone(
            "SELECT 1 FROM inter_session_messages "
            "WHERE to_session = %s AND delivered_at IS NULL LIMIT 1",
            (session_id,),
        )
        return row is not None

    def _pending_message_count(self, session_id: str) -> int:
        """O(n) count of undelivered messages — only called when a block fires."""
        if not is_session_uuid(session_id):
            return 0
        row = self.db.fetchone(
            "SELECT COUNT(*) AS cnt FROM inter_session_messages "
            "WHERE to_session = %s AND delivered_at IS NULL",
            (session_id,),
        )
        return row["cnt"] if row else 0

    # Patterns indicating unrecoverable failures where the agent should stop immediately
    _CATASTROPHIC_PATTERNS = [
        "out of usage",
        "rate limit",
        "quota exceeded",
        "billing",
        "account suspended",
    ]

    def _check_catastrophic_failure(self, event: HookEvent, variables: dict[str, Any]) -> None:
        """Check if a tool failure is catastrophic and set force_allow_stop if so."""
        tool_output = str(event.data.get("tool_output", "")).lower()
        if any(p in tool_output for p in self._CATASTROPHIC_PATTERNS):
            variables["force_allow_stop"] = True

    def _evaluate_condition(
        self,
        condition: str,
        context: dict[str, Any],
        effect_type: str = "block",
        allowed_funcs: dict[str, Callable[..., Any]] | None = None,
        *,
        fail_closed: bool | None = None,
    ) -> bool:
        """Evaluate a `when` condition string using SafeExpressionEvaluator.

        On evaluation failure:
        - block effects fail closed (True) — conservative, prevents action
        - other effects fail open (False) — avoids corrupting state or firing unwanted calls
        """
        try:
            if allowed_funcs is None:
                allowed_funcs = self._build_allowed_funcs(context)

            evaluator = SafeExpressionEvaluator(
                context=context,
                allowed_funcs=allowed_funcs,
            )
            return evaluator.evaluate(condition)
        except (DatabaseOperationDeadlineExceeded, psycopg.errors.QueryCanceled):
            raise
        except Exception as e:
            if fail_closed is None:
                fail_closed = effect_type == "block"
            logger.error(
                "Failed to evaluate condition '%s': %s (defaulting to %s for %s effect)",
                condition,
                e,
                "True" if fail_closed else "False",
                effect_type,
            )
            return fail_closed
