"""Tests for rule trigger, effect, and definition models."""

from __future__ import annotations

import json

import pytest
from pydantic import ValidationError

pytestmark = pytest.mark.unit


# --- RuleTriggerEvent tests ---


class TestRuleTriggerEvent:
    def test_enum_exposes_raw_hook_events_and_semantic_turn_boundaries(self) -> None:
        from gobby.hooks.events import HookEventType
        from gobby.workflows.definitions import RuleTriggerEvent

        raw_events = {event.value for event in HookEventType if event != HookEventType.INTERRUPT}
        assert {event.value for event in RuleTriggerEvent} == raw_events | {
            "turn_start",
            "turn_end",
            "task_close",
            "task_land",
            "config_patch_authorization",
        }

    def test_enum_values(self) -> None:
        from gobby.workflows.definitions import RuleTriggerEvent

        assert RuleTriggerEvent.TURN_START == "turn_start"
        assert RuleTriggerEvent.TURN_END == "turn_end"
        assert RuleTriggerEvent.BEFORE_TOOL == "before_tool"
        assert RuleTriggerEvent.AFTER_TOOL == "after_tool"
        assert RuleTriggerEvent.BEFORE_AGENT == "before_agent"
        assert RuleTriggerEvent.AFTER_AGENT == "after_agent"
        assert RuleTriggerEvent.SESSION_START == "session_start"
        assert RuleTriggerEvent.SESSION_END == "session_end"
        assert RuleTriggerEvent.SETUP == "setup"
        assert RuleTriggerEvent.USER_PROMPT_EXPANSION == "user_prompt_expansion"
        assert RuleTriggerEvent.POST_TOOL_BATCH == "post_tool_batch"
        assert RuleTriggerEvent.MESSAGE_DISPLAY == "message_display"
        assert RuleTriggerEvent.DIRECTORY_ADDED == "directory_added"
        assert RuleTriggerEvent.STOP == "stop"
        assert RuleTriggerEvent.PRE_COMPACT == "pre_compact"
        assert RuleTriggerEvent.BEFORE_TOOL_SELECTION == "before_tool_selection"
        assert RuleTriggerEvent.BEFORE_MODEL == "before_model"
        assert RuleTriggerEvent.AFTER_MODEL == "after_model"
        assert RuleTriggerEvent.PRE_MODEL_SWITCH == "pre_model_switch"
        assert RuleTriggerEvent.POST_MODEL_SWITCH == "post_model_switch"
        assert RuleTriggerEvent.SUBAGENT_START == "subagent_start"
        assert RuleTriggerEvent.SUBAGENT_STOP == "subagent_stop"
        assert RuleTriggerEvent.PERMISSION_REQUEST == "permission_request"
        assert RuleTriggerEvent.PERMISSION_DENIED == "permission_denied"
        assert RuleTriggerEvent.NOTIFICATION == "notification"
        assert RuleTriggerEvent.STOP_FAILURE == "stop_failure"
        assert RuleTriggerEvent.TASK_CREATED == "task_created"
        assert RuleTriggerEvent.TASK_COMPLETED == "task_completed"
        assert RuleTriggerEvent.TEAMMATE_IDLE == "teammate_idle"
        assert RuleTriggerEvent.INSTRUCTIONS_LOADED == "instructions_loaded"
        assert RuleTriggerEvent.CONFIG_CHANGE == "config_change"
        assert RuleTriggerEvent.CWD_CHANGED == "cwd_changed"
        assert RuleTriggerEvent.FILE_CHANGED == "file_changed"
        assert RuleTriggerEvent.WORKTREE_CREATE == "worktree_create"
        assert RuleTriggerEvent.WORKTREE_REMOVE == "worktree_remove"
        assert RuleTriggerEvent.ELICITATION == "elicitation"
        assert RuleTriggerEvent.ELICITATION_RESULT == "elicitation_result"

    def test_enum_is_str(self) -> None:
        """RuleTriggerEvent should be a str enum for JSON serialization."""
        from gobby.workflows.definitions import RuleTriggerEvent

        assert isinstance(RuleTriggerEvent.BEFORE_TOOL, str)
        assert RuleTriggerEvent.BEFORE_TOOL == "before_tool"

    def test_enum_from_string(self) -> None:
        from gobby.workflows.definitions import RuleTriggerEvent

        assert RuleTriggerEvent("before_tool") == RuleTriggerEvent.BEFORE_TOOL
        assert RuleTriggerEvent("stop") == RuleTriggerEvent.STOP
        assert RuleTriggerEvent("turn_start") == RuleTriggerEvent.TURN_START
        assert RuleTriggerEvent("turn_end") == RuleTriggerEvent.TURN_END

    def test_enum_invalid_value(self) -> None:
        from gobby.workflows.definitions import RuleTriggerEvent

        with pytest.raises(ValueError):
            RuleTriggerEvent("invalid_event")


# --- RuleEffect tests ---


class TestRuleEffect:
    def test_block_effect(self) -> None:
        from gobby.workflows.definitions import RuleEffect

        effect = RuleEffect(
            type="block",
            reason="Claim a task first",
            tools=["Edit", "Write"],
        )
        assert effect.type == "block"
        assert effect.reason == "Claim a task first"
        assert effect.tools == ["Edit", "Write"]

    def test_block_effect_with_mcp_tools(self) -> None:
        from gobby.workflows.definitions import RuleEffect

        effect = RuleEffect(
            type="block",
            reason="Commit first",
            mcp_tools=["gobby-tasks:close_task"],
        )
        assert effect.mcp_tools == ["gobby-tasks:close_task"]

    def test_block_effect_with_command_patterns(self) -> None:
        from gobby.workflows.definitions import RuleEffect

        effect = RuleEffect(
            type="block",
            reason="Use uv run instead",
            tools=["Bash"],
            command_pattern=r"(?:^|[;&|])\s*python\b",
            command_not_pattern=r"uv\s+run",
        )
        assert effect.command_pattern == r"(?:^|[;&|])\s*python\b"
        assert effect.command_not_pattern == r"uv\s+run"

    def test_set_variable_effect(self) -> None:
        from gobby.workflows.definitions import RuleEffect

        effect = RuleEffect(
            type="set_variable",
            variable="task_claimed",
            value=True,
        )
        assert effect.type == "set_variable"
        assert effect.variable == "task_claimed"
        assert effect.value is True

    def test_set_variable_with_expression(self) -> None:
        from gobby.workflows.definitions import RuleEffect

        effect = RuleEffect(
            type="set_variable",
            variable="stop_attempts",
            value="variables.get('stop_attempts', 0) + 1",
        )
        assert effect.variable == "stop_attempts"
        assert effect.value == "variables.get('stop_attempts', 0) + 1"

    def test_inject_context_effect(self) -> None:
        from gobby.workflows.definitions import RuleEffect

        effect = RuleEffect(
            type="inject_context",
            template="## Task Context\nYou are working on {{ task_ref }}.",
        )
        assert effect.type == "inject_context"
        assert "{{ task_ref }}" in effect.template

    def test_mcp_call_effect(self) -> None:
        from gobby.workflows.definitions import RuleEffect

        effect = RuleEffect(
            type="mcp_call",
            server="gobby-memory",
            tool="recall_with_synthesis",
            arguments={"limit": 5},
        )
        assert effect.type == "mcp_call"
        assert effect.server == "gobby-memory"
        assert effect.tool == "recall_with_synthesis"
        assert effect.arguments == {"limit": 5}

    def test_mcp_call_effect_accepts_positive_timeout(self) -> None:
        from gobby.workflows.definitions import RuleEffect

        effect = RuleEffect(
            type="mcp_call",
            server="gobby-memory",
            tool="surface_memories",
            timeout_seconds=2.0,
        )

        assert effect.timeout_seconds == 2.0

    @pytest.mark.parametrize("timeout_seconds", [0.0, -1.0])
    def test_mcp_call_effect_rejects_non_positive_timeout(self, timeout_seconds: float) -> None:
        from gobby.workflows.definitions import RuleEffect

        with pytest.raises(ValidationError, match="timeout_seconds must be > 0"):
            RuleEffect(
                type="mcp_call",
                server="gobby-memory",
                tool="surface_memories",
                timeout_seconds=timeout_seconds,
            )

    def test_mcp_call_background(self) -> None:
        from gobby.workflows.definitions import RuleEffect

        effect = RuleEffect(
            type="mcp_call",
            server="gobby-memory",
            tool="background_digest_and_synthesize",
            arguments={"limit": 20},
            background=True,
        )
        assert effect.background is True

    def test_mcp_call_background_defaults_false(self) -> None:
        from gobby.workflows.definitions import RuleEffect

        effect = RuleEffect(
            type="mcp_call",
            server="gobby-memory",
            tool="memory_stats",
        )
        assert effect.background is False

    def test_mcp_call_inject_result(self) -> None:
        from gobby.workflows.definitions import RuleEffect

        effect = RuleEffect(
            type="mcp_call",
            server="_proxy",
            tool="list_mcp_servers",
            inject_result=True,
        )
        assert effect.inject_result is True
        assert effect.block_on_failure is False

    def test_mcp_call_block_on_failure(self) -> None:
        from gobby.workflows.definitions import RuleEffect

        effect = RuleEffect(
            type="mcp_call",
            server="_proxy",
            tool="list_tools",
            arguments={"server_name": "gobby-tasks"},
            inject_result=True,
            block_on_failure=True,
        )
        assert effect.block_on_failure is True
        assert effect.inject_result is True

    def test_mcp_call_block_on_success(self) -> None:
        from gobby.workflows.definitions import RuleEffect

        effect = RuleEffect(
            type="mcp_call",
            server="gobby-skills",
            tool="search_skills",
            arguments={"query": "TaskValidator"},
            inject_result=True,
            block_on_success=True,
        )
        assert effect.block_on_success is True
        assert effect.inject_result is True
        assert effect.block_on_failure is False

    def test_mcp_call_success_variable_requires_inline_result(self) -> None:
        from gobby.workflows.definitions import RuleEffect

        effect = RuleEffect(
            type="mcp_call",
            server="gobby-skills",
            tool="list_hubs",
            inject_result=True,
            success_variable="skill_discovery_instructions_shown",
        )

        assert effect.success_variable == "skill_discovery_instructions_shown"

        with pytest.raises(ValueError, match="requires inline result injection"):
            RuleEffect(
                type="mcp_call",
                server="gobby-skills",
                tool="list_hubs",
                success_variable="skill_discovery_instructions_shown",
            )

    def test_mcp_call_inject_result_defaults_false(self) -> None:
        from gobby.workflows.definitions import RuleEffect

        effect = RuleEffect(
            type="mcp_call",
            server="gobby-memory",
            tool="memory_stats",
        )
        assert effect.inject_result is False
        assert effect.block_on_failure is False
        assert effect.block_on_success is False

    def test_invalid_type_rejected(self) -> None:
        from gobby.workflows.definitions import RuleEffect

        with pytest.raises(ValidationError):
            RuleEffect(type="invalid_type")

    @pytest.mark.parametrize(
        ("effect_type", "fields"),
        [
            ("block", {"reason": "test"}),
            ("set_variable", {"variable": "flag"}),
            ("inject_context", {"template": "test"}),
            ("set_display_content", {"template": "Replacement {{ event.data.delta }}"}),
            ("mcp_call", {"server": "gobby-tasks", "tool": "get_task"}),
        ],
    )
    def test_core_effect_types(self, effect_type: str, fields: dict[str, object]) -> None:
        from gobby.workflows.definitions import RuleEffect

        effect = RuleEffect(type=effect_type, **fields)
        assert effect.type == effect_type

    @pytest.mark.parametrize(
        ("effect_type", "fields"),
        [
            ("block", {}),
            ("set_variable", {}),
            ("inject_context", {}),
            ("set_display_content", {}),
            ("mcp_call", {"tool": "get_task"}),
            ("mcp_call", {"server": "gobby-tasks"}),
            ("rewrite_input", {}),
            ("set_permission_response", {}),
            ("set_watch_paths", {}),
            ("set_worktree_path", {}),
            ("set_elicitation", {}),
            ("load_skill", {}),
        ],
    )
    def test_per_type_required_fields(self, effect_type: str, fields: dict[str, object]) -> None:
        from gobby.workflows.definitions import RuleEffect

        with pytest.raises(ValidationError, match="requires"):
            RuleEffect(type=effect_type, **fields)

    def test_unknown_field_rejected(self) -> None:
        from gobby.workflows.definitions import RuleEffect

        with pytest.raises(ValidationError, match="content"):
            RuleEffect(type="inject_context", template="test", content="ignored")

    def test_optional_fields_default_to_none(self) -> None:
        from gobby.workflows.definitions import RuleEffect

        effect = RuleEffect(type="block", reason="test")
        assert effect.reason == "test"
        assert effect.tools is None
        assert effect.mcp_tools is None
        assert effect.command_pattern is None
        assert effect.command_not_pattern is None
        assert effect.variable is None
        assert effect.value is None
        assert effect.template is None
        assert effect.server is None
        assert effect.tool is None
        assert effect.arguments is None
        assert effect.background is False
        assert getattr(effect, "delivery", None) == "eager"

    def test_on_receipt_round_trips_through_json(self) -> None:
        from gobby.workflows.definitions import RuleEffect

        payload = {
            "type": "set_variable",
            "variable": "plan_skill_directive_delivered",
            "value": True,
            "delivery": "on_receipt",
        }
        effect = RuleEffect.model_validate(payload)
        assert effect.delivery == "on_receipt"
        dumped = json.loads(effect.model_dump_json())
        assert dumped["delivery"] == "on_receipt"
        restored = RuleEffect.model_validate(dumped)
        assert restored.delivery == "on_receipt"

    def test_legacy_row_without_delivery_deserializes_eager(self) -> None:
        from gobby.workflows.definitions import RuleEffect

        effect = RuleEffect.model_validate(
            {"type": "inject_context", "template": "hello"},
        )
        assert getattr(effect, "delivery", None) == "eager"

    def test_invalid_delivery_rejected(self) -> None:
        from gobby.workflows.definitions import RuleEffect

        with pytest.raises(ValidationError):
            RuleEffect.model_validate(
                {"type": "block", "reason": "x", "delivery": "later"},
            )


# --- RuleDefinitionBody tests ---


class TestRuleDefinitionBody:
    def test_inline_rule_conversion_uses_canonical_effects(self) -> None:
        from gobby.workflows.definitions import RuleDefinition

        body = RuleDefinition(reason="test").to_rule_definition_body()

        assert len(body.resolved_effects) == 1
        assert body.resolved_effects[0].reason == "test"

    def test_unknown_field_rejected(self) -> None:
        from gobby.workflows.definitions import RuleDefinitionBody

        with pytest.raises(ValidationError, match="effectz"):
            RuleDefinitionBody(
                event="before_tool",
                effects=[{"type": "block", "reason": "test"}],
                effectz=[],
            )

    @pytest.mark.parametrize(
        ("field", "value"),
        [
            ("name", "row-name"),
            ("description", "row description"),
            ("enabled", True),
            ("priority", 10),
            ("tags", ["row-tag"]),
        ],
    )
    def test_row_metadata_rejected(self, field: str, value: object) -> None:
        from gobby.workflows.definitions import RuleDefinitionBody

        with pytest.raises(ValidationError, match=field):
            RuleDefinitionBody.model_validate(
                {
                    "event": "before_tool",
                    "effects": [{"type": "block", "reason": "test"}],
                    field: value,
                }
            )

    def test_minimal_block_rule(self) -> None:
        from gobby.workflows.definitions import RuleDefinitionBody, RuleEffect, RuleTriggerEvent

        body = RuleDefinitionBody(
            event=RuleTriggerEvent.BEFORE_TOOL,
            effects=[RuleEffect(type="block", reason="Not allowed", tools=["Edit"])],
        )
        assert body.event == RuleTriggerEvent.BEFORE_TOOL
        assert body.effects[0].type == "block"
        assert body.when is None
        assert body.match is None
        assert body.group is None

    def test_full_rule(self) -> None:
        from gobby.workflows.definitions import RuleDefinitionBody, RuleEffect, RuleTriggerEvent

        body = RuleDefinitionBody(
            event=RuleTriggerEvent.BEFORE_TOOL,
            when="variables.get('require_task_before_edit') and not task_claimed",
            match={"tool": "Edit"},
            effects=[
                RuleEffect(
                    type="block",
                    reason="Claim a task first",
                    tools=["Edit", "Write", "NotebookEdit"],
                )
            ],
            group="task-enforcement",
        )
        assert body.event == RuleTriggerEvent.BEFORE_TOOL
        assert body.when is not None
        assert body.match == {"tool": "Edit"}
        assert body.effects[0].reason == "Claim a task first"
        assert body.group == "task-enforcement"

    def test_set_variable_rule(self) -> None:
        from gobby.workflows.definitions import RuleDefinitionBody, RuleEffect, RuleTriggerEvent

        body = RuleDefinitionBody(
            event=RuleTriggerEvent.AFTER_TOOL,
            when="event.data.get('mcp_tool') == 'claim_task'",
            effects=[RuleEffect(type="set_variable", variable="task_claimed", value=True)],
            group="task-enforcement",
        )
        assert body.event == RuleTriggerEvent.AFTER_TOOL
        assert body.effects[0].variable == "task_claimed"

    def test_inject_context_rule(self) -> None:
        from gobby.workflows.definitions import RuleDefinitionBody, RuleEffect, RuleTriggerEvent

        body = RuleDefinitionBody(
            event=RuleTriggerEvent.SESSION_START,
            when="variables.get('session_task')",
            effects=[
                RuleEffect(
                    type="inject_context",
                    template="You are working on task {{ variables.session_task }}.",
                )
            ],
            group="auto-task",
        )
        assert body.event == RuleTriggerEvent.SESSION_START
        assert body.effects[0].template is not None

    def test_mcp_call_rule(self) -> None:
        from gobby.workflows.definitions import RuleDefinitionBody, RuleEffect, RuleTriggerEvent

        body = RuleDefinitionBody(
            event=RuleTriggerEvent.SESSION_START,
            effects=[
                RuleEffect(
                    type="mcp_call",
                    server="gobby-memory",
                    tool="memory_stats",
                )
            ],
            group="memory-lifecycle",
        )
        assert body.event == RuleTriggerEvent.SESSION_START
        assert body.effects[0].server == "gobby-memory"

    def test_stop_event_rule(self) -> None:
        from gobby.workflows.definitions import RuleDefinitionBody, RuleEffect, RuleTriggerEvent

        body = RuleDefinitionBody(
            event=RuleTriggerEvent.STOP,
            when="variables.get('_tool_block_pending')",
            effects=[
                RuleEffect(
                    type="block",
                    reason="A tool was blocked - follow the instructions.",
                )
            ],
            group="stop-gates",
        )
        assert body.event == RuleTriggerEvent.STOP

    def test_pre_compact_event_rule(self) -> None:
        from gobby.workflows.definitions import RuleDefinitionBody, RuleEffect, RuleTriggerEvent

        body = RuleDefinitionBody(
            event=RuleTriggerEvent.PRE_COMPACT,
            effects=[
                RuleEffect(
                    type="mcp_call",
                    server="gobby-sessions",
                    tool="set_handoff",
                )
            ],
            group="context-handoff",
        )
        assert body.event == RuleTriggerEvent.PRE_COMPACT

    def test_event_from_string(self) -> None:
        """RuleDefinitionBody should accept event as string."""
        from gobby.workflows.definitions import RuleDefinitionBody, RuleEffect, RuleTriggerEvent

        body = RuleDefinitionBody(
            event="before_tool",
            effects=[RuleEffect(type="block", reason="test")],
        )
        assert body.event == RuleTriggerEvent.BEFORE_TOOL

    def test_serialization_roundtrip(self) -> None:
        """RuleDefinitionBody should serialize to/from JSON (for definition_json storage)."""
        from gobby.workflows.definitions import RuleDefinitionBody, RuleEffect, RuleTriggerEvent

        body = RuleDefinitionBody(
            event=RuleTriggerEvent.BEFORE_TOOL,
            when="not task_claimed",
            match={"tool": "Edit"},
            effects=[
                RuleEffect(
                    type="block",
                    reason="Claim a task",
                    tools=["Edit", "Write"],
                )
            ],
            group="task-enforcement",
        )

        # Serialize to dict/JSON
        data = body.model_dump()
        json_str = json.dumps(data)

        # Deserialize back
        restored = RuleDefinitionBody.model_validate_json(json_str)

        assert restored.event == body.event
        assert restored.when == body.when
        assert restored.match == body.match
        assert restored.effects[0].type == body.effects[0].type
        assert restored.effects[0].reason == body.effects[0].reason
        assert restored.effects[0].tools == body.effects[0].tools
        assert restored.group == body.group

    def test_model_dump_mode_json(self) -> None:
        """model_dump(mode='json') should produce JSON-serializable output."""
        from gobby.workflows.definitions import RuleDefinitionBody, RuleEffect, RuleTriggerEvent

        body = RuleDefinitionBody(
            event=RuleTriggerEvent.STOP,
            effects=[RuleEffect(type="set_variable", variable="stop_attempts", value=0)],
        )
        data = body.model_dump(mode="json")

        # Event should serialize as string value
        assert data["event"] == "stop"
        assert data["effects"][0]["type"] == "set_variable"
        assert data["effects"][0]["variable"] == "stop_attempts"
        assert data["effects"][0]["value"] == 0

    def test_turn_end_event_rule(self) -> None:
        from gobby.workflows.definitions import RuleDefinitionBody, RuleEffect, RuleTriggerEvent

        body = RuleDefinitionBody(
            event=RuleTriggerEvent.TURN_END,
            effects=[RuleEffect(type="inject_context", template="Continue working.")],
        )

        assert body.event == RuleTriggerEvent.TURN_END

    def test_turn_start_event_rule(self) -> None:
        from gobby.workflows.definitions import RuleDefinitionBody, RuleEffect, RuleTriggerEvent

        body = RuleDefinitionBody(
            event=RuleTriggerEvent.TURN_START,
            effects=[RuleEffect(type="inject_context", template="New turn.")],
        )

        assert body.event == RuleTriggerEvent.TURN_START

    def test_required_fields(self) -> None:
        """event and effects are required."""
        from gobby.workflows.definitions import RuleDefinitionBody

        with pytest.raises(ValidationError):
            RuleDefinitionBody()

    def test_event_required(self) -> None:
        from gobby.workflows.definitions import RuleDefinitionBody, RuleEffect

        with pytest.raises(ValidationError):
            RuleDefinitionBody(effects=[RuleEffect(type="block", reason="test")])

    def test_effects_required(self) -> None:
        from gobby.workflows.definitions import RuleDefinitionBody, RuleTriggerEvent

        with pytest.raises(ValidationError):
            RuleDefinitionBody(event=RuleTriggerEvent.BEFORE_TOOL)


def test_parses_explicit_tool_scope_restriction() -> None:
    from gobby.workflows.definitions import RuleDefinitionBody

    effect = {"type": "set_tool_scope", "scope": "restrict"}
    body = RuleDefinitionBody.model_validate({"event": "before_tool", "effects": [effect]})

    normalized = body.model_dump(mode="json")["effects"][0]
    assert normalized["type"] == effect["type"]
    assert normalized["scope"] == effect["scope"]
