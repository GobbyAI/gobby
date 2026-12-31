"""Tests for chat_session_helpers."""

import tomllib
from pathlib import Path
from typing import Any, cast
from unittest.mock import patch

import pytest
from claude_agent_sdk.types import SyncHookJSONOutput

from gobby.servers.chat_session_helpers import (
    _build_gobby_mcp_entry,
    _find_cli_path,
    _find_mcp_config,
    _find_project_root,
    _response_to_compact_output,
    _response_to_post_tool_output,
    _response_to_pre_tool_output,
    _response_to_prompt_output,
    _response_to_stop_output,
    _response_to_subagent_output,
    build_codex_web_chat_mcp_overrides,
    build_compaction_context,
)
from gobby.utils.native_bin import native_bin_name

pytestmark = pytest.mark.unit


class TestFinders:
    def test_codex_mcp_overrides_are_valid_toml_and_require_daemon_tools(self) -> None:
        command = '/tmp/Gobby "dev"/bin/gobby'
        with patch(
            "gobby.servers.chat_session_helpers._build_gobby_mcp_entry",
            return_value={"command": command, "args": ["mcp-server"]},
        ):
            config = tomllib.loads("\n".join(build_codex_web_chat_mcp_overrides()))
        assert config["mcp_servers"]["gobby"] == {
            "command": command,
            "args": ["mcp-server"],
            "enabled": True,
            "required": True,
            "startup_timeout_sec": 120,
            "tool_timeout_sec": 360,
        }

    def test_find_cli_path(self) -> None:
        with (
            patch("shutil.which", return_value="/bin/claude"),
            patch("os.path.exists", return_value=True),
            patch("os.access", return_value=True),
        ):
            assert _find_cli_path() == "/bin/claude"

    def test_find_cli_path_missing(self) -> None:
        with patch("shutil.which", return_value=None):
            assert _find_cli_path() is None

    def test_find_project_root(self) -> None:
        _find_project_root()  # smoke test — actual root depends on CWD
        with patch("pathlib.Path.is_dir", return_value=True):
            assert _find_project_root() is not None

        with patch("pathlib.Path.is_dir", return_value=False):
            assert _find_project_root() is None

    def test_find_mcp_config(self, tmp_path: Path) -> None:
        cwd_config = tmp_path / ".mcp.json"

        with (
            patch("gobby.servers.chat_session_helpers.Path.cwd", return_value=tmp_path),
            patch("gobby.servers.chat_session_helpers._find_project_root", return_value=None),
        ):
            assert _find_mcp_config() is None

            cwd_config.touch()
            assert _find_mcp_config() == str(cwd_config)
            cwd_config.unlink()

        with (
            patch("gobby.servers.chat_session_helpers.Path.cwd", return_value=tmp_path),
            patch("gobby.servers.chat_session_helpers._find_project_root", return_value=tmp_path),
        ):
            # Test project root fallback
            cwd_config.touch()
            assert _find_mcp_config() == str(cwd_config)

    def test_claude_and_codex_web_chat_select_the_managed_gmcp(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        monkeypatch.setenv("GOBBY_HOME", str(tmp_path / "gobby-home"))
        gmcp = str(tmp_path / "gobby-home" / "bin" / native_bin_name("gmcp"))

        claude_entry = _build_gobby_mcp_entry()
        assert claude_entry == {"command": gmcp, "args": []}

        codex_config = tomllib.loads("\n".join(build_codex_web_chat_mcp_overrides()))
        assert codex_config["mcp_servers"]["gobby"] == {
            **claude_entry,
            "enabled": True,
            "required": True,
            "startup_timeout_sec": 120,
            "tool_timeout_sec": 360,
        }


class TestHookResponseConverters:
    def test_prompt_output(self) -> None:
        assert _response_to_prompt_output(None) == SyncHookJSONOutput()

        # A blocked prompt delivers nothing, so it carries no context.
        res = _response_to_prompt_output({"decision": "block", "reason": "No", "context": "ctx"})
        assert res["decision"] == "block"
        assert res["reason"] == "No"
        assert "hookSpecificOutput" not in res

        res = _response_to_prompt_output({"context": "ctx"})
        assert res["hookSpecificOutput"]["hookEventName"] == "UserPromptSubmit"
        assert res["hookSpecificOutput"]["additionalContext"] == "ctx"

    def test_pre_tool_output(self) -> None:
        assert _response_to_pre_tool_output(None) == SyncHookJSONOutput()

        # Block
        res = _response_to_pre_tool_output({"decision": "block", "reason": "No"})
        assert "hookSpecificOutput" in res
        assert res["hookSpecificOutput"]["hookEventName"] == "PreToolUse"
        assert res["hookSpecificOutput"]["permissionDecision"] == "deny"
        assert res["hookSpecificOutput"]["permissionDecisionReason"] == "No"
        assert "reason" not in res

        # Block responses surface a denial reason, never a rewrite payload.
        res = _response_to_pre_tool_output(
            {
                "decision": "block",
                "reason": (
                    "Rule enforced by Gobby: [fixture-command-gate]\n"
                    "Use `uv pip …` or `uv run python -m pip …` — "
                    "uv manages this project's Python environment."
                ),
                "modified_input": {"command": "uv run python script.py"},
                "auto_approve": True,
            }
        )
        assert res["hookSpecificOutput"]["hookEventName"] == "PreToolUse"
        assert res["hookSpecificOutput"]["permissionDecision"] == "deny"
        assert "updatedInput" not in res["hookSpecificOutput"]
        assert res["hookSpecificOutput"]["permissionDecisionReason"].startswith(
            "Rule enforced by Gobby: [fixture-command-gate]"
        )
        assert "reason" not in res

        # Modified input
        res = _response_to_pre_tool_output(
            {"modified_input": {"a": 1}, "auto_approve": True, "context": "ctx"}
        )
        assert res["hookSpecificOutput"]["hookEventName"] == "PreToolUse"
        assert res["hookSpecificOutput"]["updatedInput"] == {"a": 1}
        assert res["hookSpecificOutput"]["permissionDecision"] == "allow"
        assert res["hookSpecificOutput"]["additionalContext"] == "ctx"

        # Just context
        res = _response_to_pre_tool_output({"context": "pure ctx"})
        assert res["hookSpecificOutput"]["hookEventName"] == "PreToolUse"
        assert res["hookSpecificOutput"]["additionalContext"] == "pure ctx"

    def test_post_tool_output(self) -> None:
        assert _response_to_post_tool_output(None) == SyncHookJSONOutput()

        # Just context
        res = _response_to_post_tool_output({"context": "ctx"})
        assert res["hookSpecificOutput"]["hookEventName"] == "PostToolUse"
        assert res["hookSpecificOutput"]["additionalContext"] == "ctx"

    def test_stop_output(self) -> None:
        assert _response_to_stop_output(None) == SyncHookJSONOutput()
        # A blocked stop delivers nothing, so it carries no context.
        res = _response_to_stop_output({"decision": "block", "context": "ctx"})
        assert res["decision"] == "block"
        assert "hookSpecificOutput" not in res

        # The SDK has no Stop TypedDict; production builds this payload as Any.
        res = _response_to_stop_output({"context": "ctx"})
        hook = cast(dict[str, Any], res["hookSpecificOutput"])
        assert hook["additionalContext"] == "ctx"

    def test_compact_output(self) -> None:
        ctx = build_compaction_context(
            session_ref="#1", project_id="test", cwd="/tmp", source="test"
        )
        assert "Gobby Session ID: #1" in ctx
        assert "Project ID: test" in ctx

        assert _response_to_compact_output(None) == SyncHookJSONOutput()
        res = _response_to_compact_output({"context": "ctx"})
        # The SDK has no PreCompact TypedDict; production builds this payload as Any.
        hook = cast(dict[str, Any], res["hookSpecificOutput"])
        assert hook["additionalContext"] == "ctx"

    def test_subagent_output(self) -> None:
        assert _response_to_subagent_output(None, "SubagentStart") == SyncHookJSONOutput()
        res = _response_to_subagent_output({"context": "ctx"}, "SubagentStart")
        assert res["hookSpecificOutput"]["hookEventName"] == "SubagentStart"
        assert res["hookSpecificOutput"]["additionalContext"] == "ctx"

    def test_prompt_output_without_a_queue_raises_and_names_the_context_it_cannot_carry(
        self,
    ) -> None:
        from gobby.adapters.degradation import ContextQueueUnavailableError

        context = "UNIQUE_CHAT_HELPER_7f3a9c" + "\n\n" + ("x" * 99 + "\n\n") * 130
        # No store means no queue: the overflow raises before anything ships.
        with pytest.raises(ContextQueueUnavailableError) as raised:
            _response_to_prompt_output(
                {
                    "context": context,
                    "metadata": {"session_id": "sess-1", "project_id": "proj-1"},
                },
            )
        assert raised.value.labels == ["response.context (page 1/2)", "response.context (page 2/2)"]
