"""Hook event helpers for the tool proxy service."""

import asyncio
import logging
from copy import deepcopy
from datetime import UTC, datetime
from typing import TYPE_CHECKING, Any, Literal

from gobby.mcp_proxy.models import ToolProxyErrorCode
from gobby.utils.session_context import cli_internal_request
from gobby.workflows.block_audit import audit_source_block

if TYPE_CHECKING:
    from gobby.hooks.events import HookEvent

logger = logging.getLogger("gobby.mcp.server")

BeforeToolOutcome = Literal["policy_denied", "failed_pre_dispatch"]


async def _evaluate_workflow_handler(workflow_handler: Any, event: "HookEvent") -> Any:
    """Enter the isolated workflow runtime through its synchronous adapter."""

    from gobby.app_context import get_app_context

    app_context = get_app_context()
    if app_context is not None and app_context.db_executor is not None:
        return await app_context.run_db(workflow_handler.evaluate, event)
    return await asyncio.to_thread(workflow_handler.evaluate, event)


def build_before_tool_event(
    service: Any,
    effective_session_id: str,
    server_name: str,
    tool_name: str,
    arguments: dict[str, Any],
) -> "HookEvent":
    """Build the before_tool event used for direct MCP execution."""
    from gobby.hooks.events import HookEvent, HookEventType

    _hook_manager, _session_manager, _session, source, metadata, cwd, project_id = (
        service._resolve_tool_event_context(effective_session_id)
    )
    metadata["_cli_internal_request"] = cli_internal_request.get()
    metadata["_mcp_proxy_direct_before_tool"] = True

    return HookEvent(
        event_type=HookEventType.BEFORE_TOOL,
        session_id=effective_session_id,
        source=source,
        timestamp=datetime.now(UTC),
        data={
            "tool_name": "mcp__gobby__call_tool",
            "tool_input": {
                "server_name": server_name,
                "tool_name": tool_name,
                "arguments": deepcopy(arguments),
            },
        },
        metadata=metadata,
        cwd=cwd,
        project_id=project_id,
    )


def build_after_tool_event(
    service: Any,
    effective_session_id: str,
    server_name: str,
    tool_name: str,
    arguments: dict[str, Any],
    tool_output: Any,
) -> Any | None:
    """Build the after_tool event when direct MCP execution owns completion."""
    from gobby.hooks.events import HookEvent, HookEventType
    from gobby.mcp_proxy.services.session_context import should_synthesize_direct_after_tool

    _hook_manager, _session_manager, session, source, metadata, cwd, project_id = (
        service._resolve_tool_event_context(effective_session_id)
    )
    if not should_synthesize_direct_after_tool(
        source,
        spawned_agent=bool(getattr(session, "agent_run_id", None)),
    ):
        return None
    metadata["_mcp_proxy_direct_after_tool"] = True
    metadata["_cli_internal_request"] = cli_internal_request.get()

    return HookEvent(
        event_type=HookEventType.AFTER_TOOL,
        session_id=effective_session_id,
        source=source,
        timestamp=datetime.now(UTC),
        data={
            "tool_name": "mcp__gobby__call_tool",
            "tool_input": {
                "server_name": server_name,
                "tool_name": tool_name,
                "arguments": deepcopy(arguments),
            },
            "tool_output": deepcopy(tool_output),
            "mcp_server": server_name,
            "mcp_tool": tool_name,
        },
        metadata=metadata,
        cwd=cwd,
        project_id=project_id,
    )


async def apply_before_tool_enforcement(
    service: Any,
    server_name: str,
    tool_name: str,
    arguments: dict[str, Any],
    session_id: str | None,
    completion_input: dict[str, Any] | None = None,
) -> tuple[
    str,
    str,
    dict[str, Any],
    dict[str, Any] | None,
    BeforeToolOutcome | None,
]:
    """Run workflow before_tool evaluation for direct MCP tool execution."""
    effective_session_id = await asyncio.to_thread(service._get_effective_session_id, session_id)
    if not effective_session_id:
        return server_name, tool_name, arguments, None, None

    hook_manager = service._resolve_hook_manager()
    event = await asyncio.to_thread(
        service._build_before_tool_event,
        effective_session_id=effective_session_id,
        server_name=server_name,
        tool_name=tool_name,
        arguments=arguments,
    )
    event_handlers = getattr(hook_manager, "event_handlers", None)
    if event_handlers is not None:
        from gobby.hooks.session_activation import reconcile_session_activation

        activation_result = await asyncio.to_thread(
            reconcile_session_activation,
            event,
            event_handlers,
            logger=logger,
        )
        logger.debug("Session activation reconciliation result: %s", activation_result)
    workflow_handler = getattr(hook_manager, "_workflow_handler", None) if hook_manager else None
    if workflow_handler is None:
        return server_name, tool_name, arguments, None, None

    has_pending_context = getattr(workflow_handler, "has_pending_tool_context", None)
    if callable(has_pending_context):
        correlation_data = dict(event.data)
        if completion_input is not None:
            correlation_data["tool_input"] = completion_input
        try:
            if await asyncio.to_thread(
                has_pending_context, event.source, effective_session_id, correlation_data
            ):
                event.metadata["_mcp_proxy_duplicate_before_tool"] = True
        except Exception as exc:
            logger.debug(
                "Failed to check pending tool context for %s/%s: %s",
                server_name,
                tool_name,
                exc,
                exc_info=True,
            )
    try:
        response = await _evaluate_workflow_handler(workflow_handler, event)
    except Exception as exc:
        logger.warning(
            "Workflow evaluation failed for %s/%s: %s",
            server_name,
            tool_name,
            exc,
            exc_info=True,
        )
        await audit_source_block(
            workflow_handler,
            event,
            rule_id="proxy-evaluation-failure",
            reason=f"Workflow evaluation failed: {exc}",
            tool_name=f"{server_name}:{tool_name}",
        )
        return (
            server_name,
            tool_name,
            arguments,
            {
                "success": False,
                "error": f"Workflow evaluation failed: {exc}",
                "error_code": ToolProxyErrorCode.TOOL_BLOCKED.value,
                "server_name": server_name,
                "tool_name": tool_name,
            },
            "failed_pre_dispatch",
        )

    if response.decision != "allow":
        return (
            server_name,
            tool_name,
            arguments,
            {
                "success": False,
                "error": response.reason or "Tool call blocked by workflow rules.",
                "error_code": ToolProxyErrorCode.TOOL_BLOCKED.value,
                "server_name": server_name,
                "tool_name": tool_name,
            },
            "policy_denied",
        )

    modified_input = response.modified_input
    if not isinstance(modified_input, dict):
        return server_name, tool_name, arguments, None, None

    updated_server_name = modified_input.get("server_name", server_name)
    updated_tool_name = modified_input.get("tool_name", tool_name)
    raw_arguments = modified_input.get("arguments", arguments)
    updated_arguments, error = service._prepare_arguments(raw_arguments)
    if error is not None:
        error["server_name"] = str(updated_server_name)
        error["tool_name"] = str(updated_tool_name)
        return server_name, tool_name, arguments, error, "failed_pre_dispatch"

    return str(updated_server_name), str(updated_tool_name), updated_arguments or {}, None, None


async def apply_after_tool_workflow(
    service: Any,
    server_name: str,
    tool_name: str,
    arguments: dict[str, Any],
    session_id: str | None,
    tool_output: Any,
    completion_event: "HookEvent | None" = None,
) -> None:
    """Run workflow after_tool processing for direct MCP tool execution."""
    effective_session_id = await asyncio.to_thread(service._get_effective_session_id, session_id)
    if not effective_session_id:
        return

    hook_manager = service._resolve_hook_manager()
    workflow_handler = getattr(hook_manager, "_workflow_handler", None) if hook_manager else None
    if workflow_handler is None:
        return

    # Attribution was authenticated before dispatch: terminalizing tools and
    # stage advancement must not force a second live-authority lookup here.
    event = completion_event
    if event is None:
        return
    event.data["tool_output"] = deepcopy(tool_output)
    try:
        response = await _evaluate_workflow_handler(workflow_handler, event)
    except Exception as exc:
        logger.warning(
            "Workflow after_tool evaluation failed for %s/%s: %s",
            server_name,
            tool_name,
            exc,
            exc_info=True,
        )
        return

    if response.decision != "allow":
        logger.debug(
            "Workflow after_tool response for %s/%s returned %s: %s",
            server_name,
            tool_name,
            response.decision,
            response.reason,
        )
    if event.metadata.get("_step_after_tool_processed") and not event.metadata.get(
        "_step_completion_stale"
    ):
        mark_completed = getattr(workflow_handler, "mark_direct_tool_completed", None)
        if callable(mark_completed):
            completion_data = dict(event.data)
            if "_mcp_proxy_completion_input" in event.metadata:
                completion_data["tool_input"] = event.metadata["_mcp_proxy_completion_input"]
            event.metadata["_mcp_proxy_direct_completion"] = (
                mark_completed(event.source, effective_session_id, completion_data) is True
            )
