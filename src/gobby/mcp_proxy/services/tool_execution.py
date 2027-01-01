"""Tool and schema execution operations for the tool proxy service."""

import asyncio
import json
import logging
import time
from collections.abc import Mapping
from copy import deepcopy
from dataclasses import dataclass
from enum import StrEnum
from typing import Any, cast

from mcp.types import CallToolResult

from gobby.hooks.tool_error_tracker import track_proxy_outcome
from gobby.mcp_proxy.models import (
    MCPConnectFailed,
    MCPError,
    MCPServerConfig,
    ToolProxyErrorCode,
)
from gobby.mcp_proxy.native_external import NativeExternalUnavailable
from gobby.mcp_proxy.services.output_repair import maybe_repair_output
from gobby.mcp_proxy.services.result_handling import build_after_tool_event
from gobby.mcp_proxy.services.server_resolution import (
    caller_project_id,
    resolve_server,
)
from gobby.mcp_proxy.tools.internal import (
    InternalToolRegistry,
    normalize_internal_success_result,
)
from gobby.prompts.rendering import (
    clean_untrusted_value,
    log_invisible_counts,
    strip_invisible_unicode,
)
from gobby.utils.session_refs import try_resolve_session_field
from gobby.workflows.state_manager import SessionVariableManager

from .schema_guidance import build_invalid_arguments_response, record_schema_shown

logger = logging.getLogger("gobby.mcp.server")

PARENT_SESSION_TOOLS = frozenset({"evaluate_spawn", "spawn_agent"})


class ProxyOutcomeClass(StrEnum):
    POLICY_DENIED = "policy_denied"
    INVALID_CALL = "invalid_call"
    FAILED_PRE_DISPATCH = "failed_pre_dispatch"
    EXECUTED = "executed"


@dataclass(frozen=True, slots=True)
class _CallToolOutcome:
    result: Any
    outcome_class: ProxyOutcomeClass
    effective_session_id: str | None
    server_name: str
    tool_name: str
    arguments: dict[str, Any]


def _connect_failure_cause(error: BaseException) -> MCPConnectFailed | None:
    """Return the connect failure an error was raised from, if any."""
    current: BaseException | None = error
    while current is not None:
        if isinstance(current, MCPConnectFailed):
            return current
        current = current.__cause__
    return None


def _identity_arguments(arguments: str | dict[str, Any] | None) -> dict[str, Any]:
    if isinstance(arguments, Mapping):
        return deepcopy(dict(arguments))
    if isinstance(arguments, str):
        try:
            parsed = json.loads(arguments)
        except (json.JSONDecodeError, TypeError, ValueError):
            return {}
        if isinstance(parsed, Mapping):
            return deepcopy(dict(parsed))
    return {}


def _track_proxy_outcome_in_worker(
    variable_manager: SessionVariableManager,
    caller_server_name: str,
    caller_tool_name: str,
    caller_arguments: str | dict[str, Any] | None,
    outcome: _CallToolOutcome,
) -> None:
    track_proxy_outcome(
        variable_manager,
        outcome.effective_session_id,
        (
            caller_server_name,
            caller_tool_name,
            _identity_arguments(caller_arguments),
        ),
        (
            outcome.server_name,
            outcome.tool_name,
            outcome.arguments,
        ),
        outcome.result,
        outcome.outcome_class.value,
    )


def _tracking_variable_manager(service: Any) -> SessionVariableManager | None:
    hook_manager = service._resolve_hook_manager()
    if hook_manager is None:
        return None
    db = getattr(hook_manager, "_database", None)
    if db is None:
        db = getattr(getattr(hook_manager, "_session_manager", None), "db", None)
    return SessionVariableManager(db) if db is not None else None


def _server_is_dispatchable(service: Any, server_name: str) -> bool:
    internal_manager = service._internal_manager
    if internal_manager is not None and internal_manager.is_internal(server_name):
        return internal_manager.get_registry(server_name) is not None
    return bool(service._mcp_manager.has_server(server_name))


def _unknown_server_result(
    service: Any,
    server_name: str,
    tool_name: str,
    *,
    project_id: str | None = None,
) -> dict[str, Any]:
    error = f"Server '{server_name}' not found"
    if project_id:
        error += f" in project scope {project_id}"
    suggestion = service._get_server_suggestion(server_name)
    if suggestion:
        error += f". Did you mean '{suggestion}'?"
    return {
        "success": False,
        "error": error,
        "error_code": ToolProxyErrorCode.SERVER_NOT_FOUND.value,
        "server_name": server_name,
        "tool_name": tool_name,
    }


def is_internal_server(service: Any, server_name: str) -> bool:
    """Whether ``server_name`` names one of the service's internal registries."""
    return bool(service._internal_manager and service._internal_manager.is_internal(server_name))


def resolve_dispatch_server(
    service: Any, server_name: str, tool_name: str, *, project_id: str
) -> MCPServerConfig | dict[str, Any]:
    """The external config a call to ``server_name`` dispatches to in ``project_id``, or the
    unknown-server result when none resolves."""
    config = resolve_server(service, server_name, project_id=project_id)
    if config is None:
        return _unknown_server_result(service, server_name, tool_name, project_id=project_id)
    return config


def _schema_requires_session_id(input_schema: dict[str, Any]) -> bool:
    required = input_schema.get("required", [])
    return isinstance(required, list) and "session_id" in required


def _schema_requires_project_id(input_schema: dict[str, Any]) -> bool:
    required = input_schema.get("required", [])
    return isinstance(required, list) and "project_id" in required


def _inject_required_session_id_argument(
    arguments: dict[str, Any],
    input_schema: dict[str, Any],
    effective_session_id: str | None,
) -> None:
    """Use wrapper/ambient session context for same-session target calls."""
    if (
        effective_session_id
        and "session_id" not in arguments
        and _schema_requires_session_id(input_schema)
    ):
        arguments["session_id"] = effective_session_id


def _inject_required_project_id_argument(
    arguments: dict[str, Any],
    input_schema: dict[str, Any],
    project_id: str | None,
) -> None:
    """Use resolved wrapper/ambient project context for target tools that require it."""
    if project_id and "project_id" not in arguments and _schema_requires_project_id(input_schema):
        arguments["project_id"] = project_id


def _inject_agent_parent_session_argument(
    server_name: str,
    tool_name: str,
    arguments: dict[str, Any],
    effective_session_id: str | None,
) -> None:
    """Keep child agent spawns in the caller's project when parent_session_id is omitted."""
    if (
        effective_session_id
        and server_name == "gobby-agents"
        and tool_name in PARENT_SESSION_TOOLS
        and not arguments.get("parent_session_id")
    ):
        arguments["parent_session_id"] = effective_session_id


async def call_tool(
    service: Any,
    server_name: str,
    tool_name: str,
    arguments: str | dict[str, Any] | None = None,
    session_id: str | None = None,
    strip_unknown: bool = False,
    enforce_workflow: bool = False,
    timeout: float | None = None,
    wrapper_originated: bool = False,
    intent: str | None = None,
    project_id: str | None = None,
    scope: str | None = None,
    offload: bool = True,
) -> Any:
    """Execute a tool with optional pre-validation."""
    completion_input = {
        "server_name": server_name,
        "tool_name": tool_name,
        "arguments": await asyncio.to_thread(_identity_arguments, arguments),
    }
    outcome = await _call_tool_impl(
        service,
        server_name,
        tool_name,
        arguments,
        session_id,
        strip_unknown,
        enforce_workflow,
        timeout,
        wrapper_originated,
        intent,
        project_id=project_id,
        scope=scope,
        offload=offload,
        completion_input=completion_input,
    )
    if not enforce_workflow:
        return outcome.result
    try:
        if (
            isinstance(outcome.result, dict)
            and outcome.result.get("error_code") == ToolProxyErrorCode.INVALID_ARGUMENTS.value
            and isinstance(outcome.result.get("schema"), dict)
        ):
            await asyncio.to_thread(
                record_schema_shown,
                service,
                outcome.effective_session_id or session_id,
                server_name=outcome.server_name,
                tool_name=outcome.tool_name,
            )
        sv_mgr = _tracking_variable_manager(service)
        if sv_mgr is not None:
            await asyncio.to_thread(
                _track_proxy_outcome_in_worker,
                sv_mgr,
                server_name,
                tool_name,
                arguments,
                outcome,
            )
    except Exception as exc:
        logger.debug(
            "Failed to track proxy tool outcome for %s/%s: %s",
            server_name,
            tool_name,
            exc,
            exc_info=True,
        )
    return outcome.result


async def _call_tool_impl(
    service: Any,
    server_name: str,
    tool_name: str,
    arguments: str | dict[str, Any] | None = None,
    session_id: str | None = None,
    strip_unknown: bool = False,
    enforce_workflow: bool = False,
    timeout: float | None = None,
    wrapper_originated: bool = False,
    intent: str | None = None,
    project_id: str | None = None,
    scope: str | None = None,
    offload: bool = True,
    completion_input: dict[str, Any] | None = None,
) -> _CallToolOutcome:
    """Execute one proxy route and return its structural outcome."""
    requested_project_id = project_id
    server_name = service._resolve_server_name(server_name)
    prepared_arguments, error = service._prepare_arguments(arguments)
    if error is not None:
        input_schema: dict[str, Any] | None = None
        if service._native_external_owner is None or (
            service._internal_manager and service._internal_manager.is_internal(server_name)
        ):
            try:
                schema_result = await service.get_tool_schema(server_name, tool_name)
                if schema_result.get("success"):
                    input_schema = schema_result.get("tool", {}).get("inputSchema", {})
            except Exception as schema_error:
                logger.debug(
                    "Could not fetch schema for argument preparation error: %s", schema_error
                )
        result = await asyncio.to_thread(
            build_invalid_arguments_response,
            server_name=server_name,
            tool_name=tool_name,
            validation_errors=[error.get("error", "Invalid arguments")],
            input_schema=input_schema,
            error_message=error.get("error"),
        )
        return _CallToolOutcome(
            result,
            ProxyOutcomeClass.INVALID_CALL,
            None,
            server_name,
            tool_name,
            {},
        )
    arguments = cast("dict[str, Any]", prepared_arguments or {})
    # Scope remains the authenticated caller's project; task creation's explicit
    # destination is a tool argument and must survive that scope resolution.
    if server_name == "gobby-tasks" and tool_name == "create_task" and requested_project_id:
        arguments.setdefault("project", requested_project_id)

    hook_manager = service._resolve_hook_manager()
    session_manager = getattr(service, "session_manager", None)
    if session_manager is None:
        session_manager = getattr(hook_manager, "_session_manager", None) if hook_manager else None
    context_project_id = caller_project_id(
        service,
        project_id=requested_project_id,
        scope=scope,
    )
    await asyncio.to_thread(
        try_resolve_session_field,
        arguments,
        "session_id",
        session_manager=session_manager,
        project_id=context_project_id,
    )

    if service._is_proxy_namespace(server_name):
        resolved = service._resolve_server_for_tool(tool_name)
        if resolved:
            return await _call_tool_impl(
                service,
                resolved,
                tool_name,
                arguments,
                session_id,
                strip_unknown=strip_unknown,
                enforce_workflow=enforce_workflow,
                timeout=timeout,
                wrapper_originated=wrapper_originated,
                intent=intent,
                project_id=requested_project_id,
                scope=scope,
                offload=offload,
                completion_input=completion_input,
            )
        result = {
            "success": False,
            "error": (
                f"Tool '{tool_name}' not found on any server "
                "(server_name='gobby' is not a real server — use list_mcp_servers() "
                "to discover server names)"
            ),
            "error_code": ToolProxyErrorCode.SERVER_NOT_FOUND.value,
            "server_name": server_name,
            "tool_name": tool_name,
        }
        return _CallToolOutcome(
            result,
            ProxyOutcomeClass.INVALID_CALL,
            None,
            server_name,
            tool_name,
            arguments,
        )

    internal = is_internal_server(service, server_name)
    if internal and not _server_is_dispatchable(service, server_name):
        return _CallToolOutcome(
            _unknown_server_result(service, server_name, tool_name, project_id=context_project_id),
            ProxyOutcomeClass.INVALID_CALL,
            None,
            server_name,
            tool_name,
            arguments,
        )

    try:
        effective_session_id = await asyncio.to_thread(
            service._get_effective_session_id, session_id
        )
    except ValueError as exc:
        result = {
            "success": False,
            "error": f"Invalid session reference {session_id!r}: {exc}",
            "error_code": ToolProxyErrorCode.INVALID_ARGUMENTS.value,
            "server_name": server_name,
            "tool_name": tool_name,
        }
        return _CallToolOutcome(
            result,
            ProxyOutcomeClass.INVALID_CALL,
            None,
            server_name,
            tool_name,
            arguments,
        )

    session_project_id: str | None = None
    if effective_session_id and session_manager is not None:
        effective_session = await asyncio.to_thread(session_manager.get, effective_session_id)
        raw_session_project = getattr(effective_session, "project_id", None)
        if isinstance(raw_session_project, str) and raw_session_project:
            session_project_id = raw_session_project
    project_id = caller_project_id(
        service,
        session_project_id=session_project_id,
        project_id=requested_project_id,
        scope=scope,
    )
    dispatch_id: str | None = None
    if not internal:
        dispatch = resolve_dispatch_server(service, server_name, tool_name, project_id=project_id)
        if isinstance(dispatch, dict):
            return _CallToolOutcome(
                dispatch,
                ProxyOutcomeClass.INVALID_CALL,
                effective_session_id,
                server_name,
                tool_name,
                arguments,
            )
        dispatch_id = dispatch.id
        server_name = dispatch.name

    if enforce_workflow:
        (
            server_name,
            tool_name,
            enforced_arguments,
            workflow_error,
            before_outcome,
        ) = await service._apply_before_tool_enforcement(
            server_name=server_name,
            tool_name=tool_name,
            arguments=arguments,
            session_id=effective_session_id,
            completion_input=completion_input,
        )
        arguments = cast("dict[str, Any]", enforced_arguments)
        if workflow_error is not None:
            if before_outcome is None:
                raise AssertionError("before-tool failure missing outcome class")
            return _CallToolOutcome(
                workflow_error,
                ProxyOutcomeClass(before_outcome),
                effective_session_id,
                server_name,
                tool_name,
                arguments,
            )

    internal = bool(
        service._internal_manager and service._internal_manager.is_internal(server_name)
    )
    if internal:
        dispatch_id = None
        if not _server_is_dispatchable(service, server_name):
            return _CallToolOutcome(
                _unknown_server_result(service, server_name, tool_name, project_id=project_id),
                ProxyOutcomeClass.INVALID_CALL,
                effective_session_id,
                server_name,
                tool_name,
                arguments,
            )
    else:
        config = resolve_server(service, server_name, project_id=project_id)
        if config is None:
            return _CallToolOutcome(
                _unknown_server_result(service, server_name, tool_name, project_id=project_id),
                ProxyOutcomeClass.INVALID_CALL,
                effective_session_id,
                server_name,
                tool_name,
                arguments,
            )
        dispatch_id = config.id
        server_name = config.name

    if enforce_workflow and service._tool_filter and effective_session_id:
        allowed, reason = await asyncio.to_thread(
            service._tool_filter.is_tool_allowed, tool_name, effective_session_id
        )
        if not allowed:
            result = {
                "success": False,
                "error": reason,
                "error_code": ToolProxyErrorCode.TOOL_BLOCKED.value,
                "server_name": server_name,
                "tool_name": tool_name,
            }
            return _CallToolOutcome(
                result,
                ProxyOutcomeClass.POLICY_DENIED,
                effective_session_id,
                server_name,
                tool_name,
                arguments,
            )

    native_external = not internal and service._native_external_owner is not None
    should_check_schema = service._validate_arguments
    connect_failure: MCPConnectFailed | None = None
    if should_check_schema:
        validation_schema_result: dict[str, Any] | None = None
        native_schema_error = None
        schema_caller = {"session_id": effective_session_id} if native_external else {}
        try:
            # Pinned to the dispatched definition: the name may select another one by now.
            validation_schema_result = await service.get_tool_schema(
                server_name,
                tool_name,
                project_id=project_id,
                server_id=dispatch_id,
                **schema_caller,
            )
        except Exception as schema_error:
            if native_external:
                native_schema_error = str(schema_error)
            # The lookup resolves the dispatch's own definition, so its connect attempts
            # are this call's; the dispatch answers their failure rather than connecting
            # again against the breaker.
            connect_failure = _connect_failure_cause(schema_error)
            if connect_failure is None:
                logger.debug("Could not fetch schema for pre-validation: %s", schema_error)
        if native_external and not (validation_schema_result or {}).get("success"):
            failure = (validation_schema_result or {}).get("error")
            return _CallToolOutcome(
                {
                    "success": False,
                    "error": native_schema_error
                    or failure
                    or "Native external MCP schema unavailable",
                    "error_code": (validation_schema_result or {}).get("error_code")
                    or ToolProxyErrorCode.CONNECTION_ERROR.value,
                    "server_name": server_name,
                    "tool_name": tool_name,
                },
                ProxyOutcomeClass.EXECUTED,
                effective_session_id,
                server_name,
                tool_name,
                arguments,
            )
        if validation_schema_result and validation_schema_result.get("success"):
            input_schema = validation_schema_result.get("tool", {}).get("inputSchema", {})
            if input_schema:
                _inject_required_session_id_argument(
                    arguments,
                    input_schema,
                    effective_session_id,
                )
                _inject_required_project_id_argument(arguments, input_schema, project_id)
                if strip_unknown:
                    properties = input_schema.get("properties", {})
                    unknown_keys = [k for k in arguments if k not in properties]
                    for k in unknown_keys:
                        del arguments[k]
                validation_errors = service._check_arguments(arguments, input_schema)
                if validation_errors:
                    error_message = None
                    if strip_unknown:
                        required = input_schema.get("required", [])
                        missing = [r for r in required if r not in arguments]
                        if missing:
                            error_message = f"Missing required parameters: {missing}"
                    result = await asyncio.to_thread(
                        build_invalid_arguments_response,
                        server_name=server_name,
                        tool_name=tool_name,
                        validation_errors=validation_errors,
                        input_schema=input_schema,
                        error_message=error_message,
                    )
                    return _CallToolOutcome(
                        result,
                        ProxyOutcomeClass.INVALID_CALL,
                        effective_session_id,
                        server_name,
                        tool_name,
                        arguments,
                    )

    result = await _execute_tool_dispatch(
        service=service,
        server_name=server_name,
        tool_name=tool_name,
        arguments=arguments,
        effective_session_id=effective_session_id,
        dispatch_id=dispatch_id,
        project_id=project_id,
        emit_after_workflow=enforce_workflow,
        timeout=timeout,
        wrapper_originated=wrapper_originated,
        intent=intent,
        offload=offload,
        completion_input=completion_input,
        connect_failure=connect_failure,
    )
    return _CallToolOutcome(
        result,
        ProxyOutcomeClass.EXECUTED,
        effective_session_id,
        server_name,
        tool_name,
        arguments,
    )


async def _execute_tool_dispatch(
    *,
    service: Any,
    server_name: str,
    tool_name: str,
    arguments: dict[str, Any],
    effective_session_id: str | None,
    project_id: str | None,
    emit_after_workflow: bool,
    timeout: float | None,
    wrapper_originated: bool,
    intent: str | None,
    offload: bool = True,
    dispatch_id: str | None = None,
    completion_input: dict[str, Any] | None = None,
    connect_failure: MCPConnectFailed | None = None,
    registry: InternalToolRegistry | None = None,
) -> Any:
    completion_event = None
    if emit_after_workflow and effective_session_id:
        completion_event = await asyncio.to_thread(
            build_after_tool_event,
            service,
            effective_session_id,
            server_name,
            tool_name,
            arguments,
            None,
        )
        if completion_event is not None and completion_input is not None:
            completion_event.metadata["_mcp_proxy_completion_input"] = completion_input
    result = await _execute_tool(
        service=service,
        server_name=server_name,
        tool_name=tool_name,
        arguments=arguments,
        effective_session_id=effective_session_id,
        project_id=project_id,
        timeout=timeout,
        dispatch_id=dispatch_id,
        connect_failure=connect_failure,
        registry=registry,
    )
    if dispatch_id is None or service._native_external_owner is None:
        result = await maybe_repair_output(
            service=service,
            server_name=server_name,
            tool_name=tool_name,
            result=result,
            project_id=project_id,
            dispatch_id=dispatch_id,
        )
    if emit_after_workflow:
        try:
            await service._apply_after_tool_workflow(
                server_name=server_name,
                tool_name=tool_name,
                arguments=arguments,
                session_id=effective_session_id,
                tool_output=result,
                completion_event=completion_event,
            )
        except Exception:
            logger.exception(
                "After-tool workflow failed for %s/%s; preserving tool result",
                server_name,
                tool_name,
            )
    if offload and wrapper_originated and service._result_offloader is not None:
        result = await service._result_offloader.maybe_offload(
            server_name=server_name,
            tool_name=tool_name,
            result=result,
            session_id=effective_session_id,
            intent=intent,
            project_id=project_id,
        )
    return result


async def _record_internal_call_metrics(
    *,
    service: Any,
    server_name: str,
    tool_name: str,
    project_id: str | None,
    session_id: str | None,
    latency_ms: float,
    success: bool,
) -> None:
    metrics_manager = getattr(service._mcp_manager, "metrics_manager", None)
    if metrics_manager is None or not project_id:
        return
    try:
        await asyncio.to_thread(
            metrics_manager.record_call,
            server_name=server_name,
            tool_name=tool_name,
            project_id=project_id,
            latency_ms=latency_ms,
            success=success,
            session_id=session_id,
        )
    except Exception:
        logger.warning(
            "Failed to record metrics for internal tool %s.%s",
            server_name,
            tool_name,
            exc_info=True,
        )


async def _execute_tool(
    *,
    service: Any,
    server_name: str,
    tool_name: str,
    arguments: dict[str, Any],
    effective_session_id: str | None,
    project_id: str | None,
    timeout: float | None,
    dispatch_id: str | None = None,
    connect_failure: MCPConnectFailed | None = None,
    registry: InternalToolRegistry | None = None,
) -> Any:
    # A caller that already checked the registry object passes it; others look it up by name.
    is_internal = registry is not None or bool(
        service._internal_manager and service._internal_manager.is_internal(server_name)
    )
    try:
        if is_internal:
            start_time = time.perf_counter()
            success = False
            try:
                prepared = registry is not None
                if registry is None:
                    registry = service._internal_manager.get_registry(server_name)
                if registry:
                    _inject_agent_parent_session_argument(
                        server_name,
                        tool_name,
                        arguments,
                        effective_session_id,
                    )
                    # A prepared call's reply names the arguments it was sent with, so a
                    # handler that changes a nested one changes its own copy.
                    result = await registry.call(
                        tool_name, deepcopy(arguments) if prepared else arguments
                    )
                    normalized_result = normalize_internal_success_result(result)
                    success = True
                    return normalized_result

                error_msg = f"Internal server '{server_name}' not found"
                suggestion = service._get_server_suggestion(server_name)
                if suggestion:
                    error_msg += f". Did you mean '{suggestion}'?"
                raise MCPError(error_msg)
            finally:
                await _record_internal_call_metrics(
                    service=service,
                    server_name=server_name,
                    tool_name=tool_name,
                    project_id=project_id,
                    session_id=effective_session_id,
                    latency_ms=(time.perf_counter() - start_time) * 1000,
                    success=success,
                )

        owner = service._native_external_owner
        if owner is not None:
            if dispatch_id is None or project_id is None:
                raise NativeExternalUnavailable("Native external MCP call has no server scope")
            result = await owner.call_tool(
                server_id=dispatch_id,
                server_name=server_name,
                tool_name=tool_name,
                session_id=effective_session_id,
                project_id=project_id,
                arguments=arguments,
                timeout=timeout,
            )
        else:
            call_kwargs: dict[str, Any] = {"session_id": effective_session_id}
            if timeout is not None:
                call_kwargs["timeout"] = timeout
            if connect_failure is not None:
                call_kwargs["connect_failure"] = connect_failure
            manager_id = dispatch_id or server_name
            result = await service._mcp_manager.call_tool(
                manager_id, tool_name=tool_name, arguments=arguments, **call_kwargs
            )
        payload = result.model_dump(mode="json") if isinstance(result, CallToolResult) else result
        cleaned, counts = clean_untrusted_value(payload)
        log_invisible_counts(counts, "third-party MCP")
        if counts.total:
            result = (
                CallToolResult.model_validate(cleaned)
                if isinstance(result, CallToolResult)
                else cleaned
            )
        return result

    except Exception as e:
        connect_failed = _connect_failure_cause(e)
        if isinstance(e, TimeoutError):
            error_message = (
                f"Tool call timed out after {timeout:g} seconds"
                if timeout is not None
                else "Tool call timed out"
            )
        elif connect_failed is not None:
            # The typed failure's own text, never a wrapper's, which may add the
            # transport error it was raised from.
            error_message = str(connect_failed)
        else:
            error_message = str(e) or type(e).__name__
        if not is_internal:
            error_message, counts = strip_invisible_unicode(error_message)
            log_invisible_counts(counts, "third-party MCP error")
        # A connect failure is a connection error by type, whatever its label reads as.
        native_unavailable = isinstance(e, NativeExternalUnavailable)
        is_argument_error = (
            connect_failed is None
            and not native_unavailable
            and service._is_argument_error(error_message)
        )
        log_failure = logger.debug if is_argument_error else logger.warning
        log_failure("Tool call failed: %s/%s: %s", server_name, tool_name, error_message)

        response: dict[str, Any] = {
            "success": False,
            "error": error_message,
            "error_code": (
                ToolProxyErrorCode.CONNECTION_ERROR.value
                if connect_failed is not None or native_unavailable
                else service._classify_error(error_message, e)
            ),
            "server_name": server_name,
            "tool_name": tool_name,
        }

        if is_argument_error:
            input_schema: dict[str, Any] | None = None
            try:
                schema_result = await service.get_tool_schema(
                    server_name, tool_name, project_id=project_id, server_id=dispatch_id
                )
                if schema_result.get("success"):
                    input_schema = schema_result.get("tool", {}).get("inputSchema", {})
            except Exception as schema_error:
                logger.debug("Could not fetch schema for error enrichment: %s", schema_error)
            response = await asyncio.to_thread(
                build_invalid_arguments_response,
                server_name=server_name,
                tool_name=tool_name,
                validation_errors=[error_message],
                input_schema=input_schema,
                error_message=error_message,
                hint="Review the schema for the accepted arguments.",
            )

        if service._fallback_resolver and (is_internal or service._native_external_owner is None):
            try:
                # The caller's resolved project scopes the search; an ambient project
                # could name servers and tools the caller cannot see.
                if project_id:
                    suggestions = await service._fallback_resolver.find_alternatives_for_error(
                        server_name=server_name,
                        tool_name=tool_name,
                        error_message=error_message,
                        project_id=project_id,
                        server_id=dispatch_id,
                    )
                    response["fallback_suggestions"] = suggestions
                else:
                    response["fallback_suggestions"] = []
            except Exception as fallback_error:
                logger.debug("Fallback resolver failed: %s", fallback_error)
                response["fallback_suggestions"] = []
        else:
            response["fallback_suggestions"] = []

        return response


async def call_tool_by_name(
    service: Any,
    tool_name: str,
    arguments: dict[str, Any] | None = None,
    session_id: str | None = None,
    *,
    project_id: str | None = None,
    scope: str | None = None,
) -> Any:
    """Call a tool by name, automatically resolving the server."""
    project_id = caller_project_id(service, project_id=project_id, scope=scope)
    server_name = service.find_tool_server(tool_name, project_id=project_id)

    if server_name is None:
        logger.warning("Tool '%s' not found on any server", tool_name)
        return {
            "success": False,
            "error": f"Tool '{tool_name}' not found on any available server",
            "tool_name": tool_name,
        }

    logger.debug("Routing tool '%s' to server '%s'", tool_name, server_name)
    return await service.call_tool(
        server_name,
        tool_name,
        arguments,
        session_id,
        project_id=project_id,
        scope=scope,
    )


__all__ = [
    "call_tool",
    "call_tool_by_name",
]
