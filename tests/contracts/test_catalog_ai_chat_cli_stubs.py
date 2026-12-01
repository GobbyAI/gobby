"""The CLI tool_chat stubs of the catalog_ai group drive each adapter to its scripted answer.

The recorder daemon runs the claude, codex and droid tool_chat paths against stdio stubs on its
isolated PATH. These tests start the same stubs from the manifest group and run each case's
request through the daemon's own tool_chat service in process, twice, so a stub that cannot
hold its dialogue fails here before a recording is attempted.
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any
from uuid import UUID

import pytest

from gobby.ai._tool_chat_builder import build_daemon_tool_chat_service
from gobby.ai._tool_chat_contracts import ToolChatRequest, ToolChatResult, ToolPolicy
from gobby.config.app import DaemonConfig
from tests.contracts.catalog import daemon_cases
from tests.contracts.recorder_v3_isolation import PATH_BIN_NAME, SYSTEM_PATH_DIRS

pytestmark = pytest.mark.unit

V3 = Path(__file__).resolve().parent / "v3"
GROUP = "llm_tool_chat_cli"
ANSWER = "The synthetic fixture is ready."
# Each case's expected answer: (text, model, turns, adapter style, stop reason).
CASES: dict[str, tuple[str, str, int, str, str]] = {
    "catalog_ai_chat_claude_text": (ANSWER, "haiku", 1, "llm_provider", "completed"),
    "catalog_ai_chat_codex_events": (ANSWER, "synthetic-codex-model", 1, "daemon", "completed"),
    "catalog_ai_chat_droid_text": (ANSWER, "synthetic-droid-model", 1, "cli", "completed"),
}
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
            "tool_use_count": 0,
            "turns": turns,
            "tools": {},
            "adapter_style": style,
            "stop_reason": stop,
        },
    }
    if style == "llm_provider":
        expected["usage"] = CLAUDE_USAGE
    return expected


def _group() -> dict[str, Any]:
    manifest = json.loads((V3 / "manifest.json").read_text())
    group: dict[str, Any] = manifest["groups"]["catalog_ai"][GROUP]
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
    assert template["group"] == GROUP, f"{name} runs in {template['group']}"
    assert template["credential"] == "grant_for:seat", f"{name} sends {template['credential']}"
    stubs = {stub["name"] for stub in _group()["stubs"]}
    assert template["request"]["body"]["provider"] in stubs, f"{name} has no stub"


@pytest.mark.parametrize("name", sorted(CASES))
async def test_a_cli_stub_drives_its_adapter_to_the_scripted_answer(
    name: str, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    run_root = tmp_path / "run"
    (run_root / ".gobby-home").mkdir(parents=True)
    checkout = tmp_path / "checkout"
    checkout.mkdir()
    home = tmp_path / "home"
    home.mkdir()
    startup = {"stubs": _group()["stubs"]}
    with daemon_cases.harness_startup(startup, run_root) as (_applied, started):
        assert started.stub_names, "the group wrote no stubs"
    monkeypatch.setenv("PATH", ":".join((str(run_root / PATH_BIN_NAME), *SYSTEM_PATH_DIRS)))
    monkeypatch.setenv("HOME", str(home))
    for key in ("FACTORY_API_KEY", "ANTHROPIC_API_KEY", "OPENAI_API_KEY"):
        monkeypatch.delenv(key, raising=False)
    request = _request(_template(name)["request"]["body"], checkout)
    outcomes = []
    for _attempt in range(2):
        service = build_daemon_tool_chat_service(DaemonConfig())
        result = await service.chat_result(request)
        outcomes.append(_outcome(result))
        usage = CLAUDE_USAGE if result.adapter_style == "llm_provider" else None
        assert result.usage == usage, f"{name} reported usage {result.usage}"
        assert (result.tool_use_count, result.tools) == (0, {}), f"{name} called tools"
    assert outcomes == [CASES[name]] * 2, f"{name} answered {outcomes}"


@pytest.mark.parametrize("name", sorted(CASES))
def test_a_recorded_cli_case_answers_its_scripted_body(name: str) -> None:
    recorded = V3 / f"{name}.json"
    assert recorded.exists(), f"{name} is not recorded"
    response = json.loads(recorded.read_text())["response"]
    assert response["status"] == 200, f"{name} recorded {response['status']}: {response['body']}"
    assert response["body"] == _expected_body(name), f"{name} recorded {response['body']}"
