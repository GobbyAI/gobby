"""The CLI tool_chat stubs of the catalog_ai group drive each adapter to its scripted answer.

The recorder daemon runs the claude, codex and droid tool_chat paths against stdio stubs on its
isolated PATH. These tests start the same stubs from the manifest group and run each case's
request through the daemon's own tool_chat service in process, twice, so a stub that cannot
hold its dialogue fails here before a recording is attempted.

The claude tool-callback stub also calls the adapter's in-process MCP server over the Agent SDK's
``mcp_message`` control requests, and answers only when the tool result it reads back is the
``gcode`` stub's output. Both claude dialogues start from the same argv, so each has a group.
"""

from __future__ import annotations

import json
from collections.abc import Callable
from pathlib import Path
from typing import Any
from uuid import UUID

import pytest

from gobby.ai._tool_chat_builder import build_daemon_tool_chat_service
from gobby.ai._tool_chat_contracts import ToolChatRequest, ToolChatResult, ToolPolicy
from gobby.config.app import DaemonConfig
from tests.contracts.catalog import daemon_cases
from tests.contracts.catalog.fakes.stubs import StubCallsCapture
from tests.contracts.recorder_v3_isolation import PATH_BIN_NAME, SYSTEM_PATH_DIRS, stub_call_log

pytestmark = pytest.mark.unit

V3 = Path(__file__).resolve().parent / "v3"
GROUP = "llm_tool_chat_cli"
TOOL_GROUP = "llm_tool_chat_cli_tool"
TOOL_CASE = "catalog_ai_chat_claude_tool_callback"
ANSWER = "The synthetic fixture is ready."
# Each case's expected answer: (text, model, turns, adapter style, stop reason).
CASES: dict[str, tuple[str, str, int, str, str]] = {
    "catalog_ai_chat_claude_text": (ANSWER, "haiku", 1, "llm_provider", "completed"),
    TOOL_CASE: (ANSWER, "haiku", 2, "llm_provider", "completed"),
    "catalog_ai_chat_codex_events": (ANSWER, "synthetic-codex-model", 1, "daemon", "completed"),
    "catalog_ai_chat_droid_text": (ANSWER, "synthetic-droid-model", 1, "cli", "completed"),
}
# The tools a case's answer counts, and the gcode calls its adapter really makes.
TOOLS: dict[str, dict[str, int]] = {TOOL_CASE: {"mcp__repo__gcode_search": 1}}
GCODE_CALLS: dict[str, list[list[str]]] = {TOOL_CASE: [["search", "synthetic-symbol"]]}
SESSION = UUID("22446688-2244-4244-8244-224466882244")
# The claude stub's result usage, as the provider normalizes it.
CLAUDE_USAGE = {
    "completion_tokens": 5,
    "input_tokens": 3,
    "output_tokens": 5,
    "prompt_tokens": 3,
    "total_tokens": 8,
}


def _expected_body(name: str) -> dict[str, Any]:
    """The route body a case answers when its stub drives the adapter to the scripted answer."""
    text, model, turns, style, stop = CASES[name]
    body = _template(name)["request"]["body"]
    expected: dict[str, Any] = {
        "choices": [{"message": {"role": "assistant", "content": text}, "finish_reason": "stop"}],
        "model": model,
        "investigation": {
            "caller": body["caller"],
            "request_id": body["request_id"],
            "tool_use_count": sum(TOOLS.get(name, {}).values()),
            "turns": turns,
            "tools": TOOLS.get(name, {}),
            "adapter_style": style,
            "stop_reason": stop,
        },
    }
    if style == "llm_provider":
        expected["usage"] = CLAUDE_USAGE
    return expected


def _group_name(name: str) -> str:
    return TOOL_GROUP if name == TOOL_CASE else GROUP


def _group(name: str) -> dict[str, Any]:
    manifest = json.loads((V3 / "manifest.json").read_text())
    group: dict[str, Any] = manifest["groups"]["catalog_ai"][_group_name(name)]
    return group


def _template(name: str) -> dict[str, Any]:
    template: dict[str, Any] = json.loads((V3 / "templates" / f"{name}.json").read_text())
    return template


def _request(body: dict[str, Any], checkout: Path) -> ToolChatRequest:
    policy = body["tool_policy"]
    (message,) = body["messages"]
    return ToolChatRequest(
        prompt=message["content"],
        tool_policy=ToolPolicy(
            cli=policy["cli"], tools=tuple(policy["tools"]), allow_mutation=policy["allow_mutation"]
        ),
        project_path=str(checkout),
        session_id=SESSION,
        provider=body["provider"],
        model=body["model"],
        caller=body["caller"],
        request_id=body["request_id"],
    )


def _outcome(
    result: ToolChatResult,
) -> tuple[str | None, str | None, int | None, str | None, str | None]:
    return (result.text, result.model, result.turns, result.adapter_style, result.stop_reason)


@pytest.mark.parametrize("name", sorted(CASES))
def test_a_case_template_runs_in_the_cli_stub_group(name: str) -> None:
    template = _template(name)
    assert template["group"] == _group_name(name), f"{name} runs in {template['group']}"
    assert template["credential"] == "grant_for:seat", f"{name} sends {template['credential']}"
    stubs = {stub["name"] for stub in _group(name)["stubs"]}
    assert template["request"]["body"]["provider"] in stubs, f"{name} has no stub"


def _start_stubs(stubs: list[dict[str, Any]], tmp_path: Path, monkey: pytest.MonkeyPatch) -> Path:
    """Write ``stubs`` as the only CLIs on PATH, under an empty home, and return the call log."""
    run_root = tmp_path / "run"
    (run_root / ".gobby-home").mkdir(parents=True)
    with daemon_cases.harness_startup({"stubs": stubs}, run_root) as (_applied, started):
        assert started.stub_names, "the group wrote no stubs"
    home = tmp_path / "home"
    home.mkdir()
    monkey.setenv("PATH", ":".join((str(run_root / PATH_BIN_NAME), *SYSTEM_PATH_DIRS)))
    monkey.setenv("HOME", str(home))
    for key in ("FACTORY_API_KEY", "ANTHROPIC_API_KEY", "OPENAI_API_KEY"):
        monkey.delenv(key, raising=False)
    return stub_call_log(run_root)


def _capture(log: Path, stub: str) -> StubCallsCapture:
    """Capture ``stub``'s calls from here, with every path as the adapter wrote it."""

    def unchanged(value: Any) -> Any:
        return value

    return StubCallsCapture(log, {"stubs": [stub]}, placeholders=unchanged)


@pytest.mark.parametrize("name", sorted(CASES))
async def test_a_cli_stub_drives_its_adapter_to_the_scripted_answer(
    name: str, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    log = _start_stubs(_group(name)["stubs"], tmp_path, monkeypatch)
    checkout = tmp_path / "checkout"
    checkout.mkdir()
    body = _template(name)["request"]["body"]
    request = _request(body, checkout)
    tools = TOOLS.get(name, {})
    dispatched = GCODE_CALLS.get(name, [])
    outcomes, cli_calls = [], []
    for _attempt in range(2):
        cli = _capture(log, body["provider"])
        gcode = _capture(log, "gcode")
        service = build_daemon_tool_chat_service(DaemonConfig())
        result = await service.chat_result(request)
        outcomes.append(_outcome(result))
        cli_calls.append(cli.drain())
        usage = CLAUDE_USAGE if result.adapter_style == "llm_provider" else None
        assert result.usage == usage, f"{name} reported usage {result.usage}"
        assert (result.tool_use_count, result.tools) == (sum(tools.values()), tools), (
            f"{name} counted tools {result.tools}"
        )
        assert result.calls_used == len(dispatched), f"{name} dispatched {result.trace}"
        assert [call["argv"] for call in gcode.drain()] == dispatched, f"{name} ran other calls"
    assert outcomes == [CASES[name]] * 2, f"{name} answered {outcomes}"
    assert cli_calls[0], f"{name} called no {body['provider']} stub"
    assert cli_calls[0] == cli_calls[1], f"{name} called its CLI differently: {cli_calls}"


def _unmatched_stdout(stub: dict[str, Any]) -> dict[str, Any]:
    return {**stub, "replies": [{**reply, "stdout": "other\n"} for reply in stub["replies"]]}


def _unscripted(stub: dict[str, Any]) -> dict[str, Any]:
    return {**stub, "replies": [{"argv": ["other"], "stdout": "other\n"}]}


@pytest.mark.parametrize("broken", [_unmatched_stdout, _unscripted])
async def test_a_tool_result_that_is_not_the_gcode_output_ends_the_claude_dialogue(
    broken: Callable[[dict[str, Any]], dict[str, Any]],
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    stubs = [
        broken(stub) if stub["name"] == "gcode" else stub for stub in _group(TOOL_CASE)["stubs"]
    ]
    _start_stubs(stubs, tmp_path, monkeypatch)
    checkout = tmp_path / "checkout"
    checkout.mkdir()
    request = _request(_template(TOOL_CASE)["request"]["body"], checkout)
    service = build_daemon_tool_chat_service(DaemonConfig())
    with pytest.raises(RuntimeError, match="unscripted stdin at stdio step 6"):
        await service.chat_result(request)


@pytest.mark.parametrize("name", sorted(CASES))
def test_a_recorded_cli_case_answers_its_scripted_body(name: str) -> None:
    recorded = V3 / f"{name}.json"
    assert recorded.exists(), f"{name} is not recorded"
    response = json.loads(recorded.read_text())["response"]
    assert response["status"] == 200, f"{name} recorded {response['status']}: {response['body']}"
    assert response["body"] == _expected_body(name), f"{name} recorded {response['body']}"
