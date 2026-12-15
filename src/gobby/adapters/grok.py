"""Grok CLI adapter for hook translation."""

from __future__ import annotations

import re
from copy import deepcopy
from pathlib import Path
from typing import Any

from gobby.adapters.acp_hook_adapter import ACPHookAdapter
from gobby.adapters.base import (
    ADAPTER_EMPTY_BLOCK_REASON_SENTINEL,
    normalize_adapter_response_reason,
)
from gobby.adapters.capabilities import (
    GROK_EVENT_MAP,
    GROK_HOOK_ALIASES,
    ContextChannel,
)
from gobby.adapters.degradation import (
    page_context_for_adapter,
    persist_kwargs_from_hook_response,
)
from gobby.hooks.checkout_reads import node_origin
from gobby.hooks.events import (
    HookEvent,
    HookEventType,
    HookResponse,
    SessionSource,
    correlate_hook_lifecycle,
)
from gobby.hooks.normalization import normalize_tool_outcome

_GROK_STOP_HOOKS = frozenset({"stop", "subagent_stop"})
_GROK_POLICY_BLOCK_REASON = "Blocked by Gobby hook"
# Grok keeps only the first ~19.5 KB of a large MCP result in the hook payload and
# names the file holding the full JSON, <session>/mcp/<toolUseId>.json.
_MCP_SPILL_NOTICE = re.compile(
    r"\n\n\[MCP output truncated: [^\]]*? Full output written to: (?P<path>/.+?\.json)\. "
    r"The full output is valid JSON[^\]]*\]\Z"
)


def _spilled_mcp_output(text: str, tool_use_id: object) -> str:
    """Return the full MCP output Grok spilled to disk in place of its truncated copy."""
    if node_origin():
        return text
    match = _MCP_SPILL_NOTICE.search(text)
    if match is None or not isinstance(tool_use_id, str) or not tool_use_id:
        return text
    path = Path(match["path"])
    if path.name != f"{tool_use_id}.json" or path.parent.name != "mcp":
        return text
    try:
        return path.read_text(encoding="utf-8")
    except OSError:
        return text


class GrokAdapter(ACPHookAdapter):
    """Adapter for Grok CLI hook translation."""

    @property
    def source(self) -> SessionSource:
        return SessionSource.GROK

    EVENT_MAP: dict[str, HookEventType] = dict(GROK_EVENT_MAP)
    HOOK_EVENT_NAME_MAP: dict[str, str] = dict(GROK_HOOK_ALIASES)
    TOOL_MAP: dict[str, str] = {
        "run_terminal_command": "Bash",
        "run_terminal_cmd": "Bash",
        "terminal": "Bash",
        "bash": "Bash",
        "read_file": "Read",
        "write_file": "Write",
        "edit_file": "Edit",
        "search_replace": "Edit",
        "grep": "Grep",
        "grep_search": "Grep",
        "glob": "Glob",
        "list_directory": "Ls",
        "ls": "Ls",
        "web_fetch": "Fetch",
    }

    def _normalize_event_data(self, input_data: dict[str, Any]) -> dict[str, Any]:
        """Normalize Grok's camel-case tool payload fields."""
        data = deepcopy(input_data)
        aliases = {
            "sessionId": "session_id",
            "workspaceRoot": "workspace_root",
            "transcriptPath": "transcript_path",
            "clientIdentifier": "client_identifier",
            "promptId": "prompt_id",
            "permissionMode": "permission_mode",
            "toolName": "tool_name",
            "toolUseId": "tool_use_id",
            "toolInput": "tool_input",
            "toolInputTruncated": "tool_input_truncated",
            "toolResult": "tool_output",
            "toolResultTruncated": "tool_result_truncated",
            "errorDetails": "error_details",
            "lastAssistantMessage": "last_assistant_message",
            "stopHookActive": "stop_hook_active",
            "stopReason": "stop_reason",
            "cancelledBy": "cancelled_by",
            "interactionId": "interaction_id",
            "interactionKind": "interaction_kind",
            "subagentId": "subagent_id",
            "subagentType": "subagent_type",
        }
        for native_name, canonical_name in aliases.items():
            if native_name in data and canonical_name not in data:
                data[canonical_name] = deepcopy(data[native_name])
        # Grok dispatches catalog tools through use_tool: the hook names the resolved
        # tool but carries the wrapper input {tool_name, tool_input}. Unwrap it so
        # rules see the same input as a direct call (e.g. call_tool's server_name).
        tool_name = data.get("tool_name")
        tool_input = data.get("tool_input")
        if (
            isinstance(tool_name, str)
            and isinstance(tool_input, dict)
            and tool_input.get("tool_name") == tool_name
            and isinstance(tool_input.get("tool_input"), dict)
        ):
            data["tool_input"] = tool_input["tool_input"]
        # toolResult is the tool's raw output: MCP results wrap the proxy's JSON
        # text as {"type": "MCP", "output": {"OkayOutput": ...}}. Hand the text to
        # shared normalization so rules and handoff delivery see the envelope; a
        # truncated copy is not valid JSON, so read the spilled full output instead.
        tool_output = data.get("tool_output")
        if isinstance(tool_output, dict) and tool_output.get("type") == "MCP":
            output = tool_output.get("output")
            if isinstance(output, dict) and isinstance(output.get("OkayOutput"), str):
                data["tool_output"] = _spilled_mcp_output(
                    output["OkayOutput"], data.get("tool_use_id")
                )
        if "subagent_id" in data:
            data.setdefault("agent_id", data["subagent_id"])
        if "subagent_type" in data:
            data.setdefault("agent_type", data["subagent_type"])
        return super()._normalize_event_data(data)

    def translate_to_hook_event(self, native_event: dict[str, Any]) -> HookEvent:
        """Preserve Grok's explicit failure-hook outcome when emitted."""
        hook_type = native_event.get("hook_type", "")
        input_data = native_event.get("input_data")
        if not hook_type and isinstance(input_data, dict):
            hook_type = input_data.get("hook_event_name") or input_data.get("hookEventName", "")
        if not hook_type:
            hook_type = native_event.get("hook_event_name") or native_event.get("hookEventName", "")
        canonical_hook = self.HOOK_EVENT_NAME_MAP.get(hook_type, hook_type)
        canonical_event = dict(native_event)
        if "input_data" in canonical_event or "hook_type" in canonical_event:
            canonical_event["hook_type"] = canonical_hook
        else:
            canonical_event = {"hook_type": canonical_hook, "input_data": native_event}
        event = super().translate_to_hook_event(canonical_event)
        event.metadata["_native_hook_type"] = hook_type
        if canonical_hook == "post_tool_use_failure":
            event.metadata["is_failure"] = True
            normalize_tool_outcome(
                event.data,
                explicit_success=False,
                provenance="grok.hook:post_tool_use_failure",
            )
        correlate_hook_lifecycle(event)
        if canonical_hook == "stop":
            reason = event.data.get("stop_reason", event.data.get("reason"))
            event.turn_disposition = "completed" if reason == "end_turn" else "ended_non_user"
        elif canonical_hook == "stop_cancelled":
            reason = event.data.get("stop_reason", event.data.get("reason"))
            cancelled_by = event.data.get("cancelled_by")
            if reason == "user_interrupt" and cancelled_by == "user":
                event.event_type = HookEventType.INTERRUPT
                event.turn_disposition = "user_interrupted"
            else:
                event.turn_disposition = "ended_non_user"
        elif canonical_hook == "pending_interaction" and event.wait_token:
            interaction_kind = event.data.get(
                "interaction_kind",
                event.data.get("kind"),
            )
            if isinstance(interaction_kind, str):
                normalized_kind = interaction_kind.casefold()
                if normalized_kind in {
                    "question",
                    "elicitation",
                    "mcp_elicitation",
                    "request_user_input",
                }:
                    event.wait_kind = "input"
                elif normalized_kind in {
                    "approval",
                    "permission",
                    "plan_approval",
                }:
                    event.wait_kind = "approval"
        elif canonical_hook == "interaction_resolved" and event.wait_token:
            event.wait_resolution = "ambiguous"
        return event

    def _stop_keep_working_context(
        self, response: HookResponse, hook_type: str | None, canonical_hook: str
    ) -> dict[str, Any]:
        return {
            "continue": True,
            "hookSpecificOutput": {
                "hookEventName": ("Stop" if canonical_hook == "stop" else "SubagentStop"),
                "additionalContext": page_context_for_adapter(
                    response.context_contributors(),
                    provider=self.source,
                    hook_type=hook_type,
                    destination_channel=ContextChannel.ADDITIONAL_CONTEXT,
                    event_logger=self._event_logger(),
                    **persist_kwargs_from_hook_response(response, self._hook_manager),
                ),
            },
        }

    def translate_from_hook_response(
        self, response: HookResponse, hook_type: str | None = None
    ) -> dict[str, Any]:
        """Translate Grok observe-only and recoverable stop responses."""
        canonical_hook = self.HOOK_EVENT_NAME_MAP.get(hook_type or "", hook_type or "")
        if canonical_hook == "user_prompt_submit" and response.decision in {"deny", "block"}:
            return {
                "decision": "block",
                "reason": response.reason or response.context or _GROK_POLICY_BLOCK_REASON,
            }
        if canonical_hook in GROK_EVENT_MAP and canonical_hook not in {
            "pre_tool_use",
            "stop",
            "subagent_stop",
        }:
            # Grok honors only decision=block; an explicit allow is reported as a
            # failed hook, so neutral responses omit decision entirely.
            return {"continue": True}

        if canonical_hook in _GROK_STOP_HOOKS:
            if response.decision in {"deny", "block"}:
                reason = normalize_adapter_response_reason(
                    response,
                    adapter_name=self.__class__.__name__,
                    hook_type=hook_type,
                    logger=self._event_logger(),
                )
                if reason == ADAPTER_EMPTY_BLOCK_REASON_SENTINEL:
                    reason = None
                if response.context and not reason:
                    return self._stop_keep_working_context(response, hook_type, canonical_hook)
                result: dict[str, Any] = {
                    "continue": True,
                    "decision": "block",
                    "reason": reason or _GROK_POLICY_BLOCK_REASON,
                }
                if response.context:
                    result["hookSpecificOutput"] = self._stop_keep_working_context(
                        response, hook_type, canonical_hook
                    )["hookSpecificOutput"]
                return result
            if response.context:
                return self._stop_keep_working_context(response, hook_type, canonical_hook)
            return {"continue": True}

        result = super().translate_from_hook_response(response, hook_type)
        if canonical_hook not in {"pre_tool_use", "stop", "subagent_stop"}:
            result.pop("hookSpecificOutput", None)
            result.pop("additionalContext", None)
            result.pop("systemMessage", None)
        if canonical_hook == "pre_tool_use":
            result.pop("systemMessage", None)
            permission_decision = response.permission_decision
            if permission_decision is None and response.auto_approve:
                permission_decision = "allow"
            denied = result.get("decision") == "deny" or permission_decision == "deny"
            if denied:
                result["decision"] = "deny"
                if permission_decision is not None:
                    permission_decision = "deny"
            if denied and isinstance(result.get("hookSpecificOutput"), dict):
                # Grok drops a denied call's additionalContext.
                result["hookSpecificOutput"].pop("additionalContext", None)
            if permission_decision is not None or (
                response.modified_input is not None and not denied
            ):
                hook_output = result.setdefault(
                    "hookSpecificOutput",
                    {"hookEventName": canonical_hook},
                )
                if permission_decision is not None:
                    hook_output["permissionDecision"] = permission_decision
                if response.modified_input is not None and not denied:
                    hook_output["updatedInput"] = response.modified_input
            if result.get("hookSpecificOutput") == {"hookEventName": canonical_hook}:
                result.pop("hookSpecificOutput")
            if response.decision == "allow" and not denied:
                result.pop("decision", None)
        return result


__all__ = ["GrokAdapter"]
