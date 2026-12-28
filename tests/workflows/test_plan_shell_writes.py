"""Shell calls in plan mode, under a rule for recognized writes and a stricter one that is off.

The rules and cases are shared with crates/gworkflows/tests/driver_hub/path_host.rs. No command runs.
"""

from __future__ import annotations

import json
from collections.abc import Awaitable, Callable
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

import pytest

from gobby.hooks._normalization_shell import _SHELL_TOOLS
from gobby.hooks._normalization_tools import normalize_tool_fields
from gobby.hooks.events import HookEvent, HookEventType, SessionSource
from gobby.storage.definitions.rules import RuleDefinitionManager
from gobby.storage.hub.protocol import HubDatabase
from gobby.workflows.engine.core import RuleEngine

pytestmark = pytest.mark.unit

TABLE = json.loads(
    (Path(__file__).parents[1] / "fixtures" / "plan_shell_writes.json").read_text(encoding="utf-8")
)
SESSION = "44444444-4444-4444-8444-444444444444"
CALLS = [
    *(("Bash", {"command": row["command"]}, row) for row in TABLE["commands"]),
    *(("Monitor", {"command": row["command"]}, row) for row in TABLE["monitor_commands"]),
    *(
        ("Write", {"file_path": row["file"], "content": "x"}, row)
        for row in TABLE["structured_writes"]
    ),
]

Judge = Callable[..., Awaitable[str]]


@pytest.fixture
def judge(tmp_path: Path, monkeypatch: pytest.MonkeyPatch, temp_db: HubDatabase) -> Judge:
    """Answer one call with the stricter rule off or on."""
    home, project, workspace = (tmp_path / name for name in ("home", "project", "workspace"))
    for directory in (home / ".claude" / "plans", project / ".gobby" / "plans", workspace):
        directory.mkdir(parents=True)
    monkeypatch.setenv("HOME", str(home))
    manager = RuleDefinitionManager(temp_db)
    created = {
        name: manager.create(
            f"fixture-{name}",
            {
                "event": "before_tool",
                "when": TABLE[name]["when"].replace("{workspace}", str(workspace)),
                "effects": [
                    {"type": "block", "tools": TABLE[name]["tools"], "reason": f"Fixture {name}"}
                ],
            },
            enabled=name == "writes",
            tags=["default"],
        )
        for name in ("writes", "unproven")
    }

    async def answer(
        tool: str, tool_input: dict[str, Any], *, strict: bool, planning: bool = True
    ) -> str:
        manager.update(created["unproven"].id, enabled=strict)
        data: dict[str, Any] = {
            "tool_name": tool,
            "tool_input": {
                key: value.replace("{workspace}", str(workspace))
                for key, value in tool_input.items()
            },
            "cwd": str(project),
        }
        normalize_tool_fields(data)
        event = HookEvent(
            event_type=HookEventType.BEFORE_TOOL,
            session_id=SESSION,
            source=SessionSource.CLAUDE,
            timestamp=datetime.now(UTC),
            data=data,
            metadata={"project_path": str(project)},
        )
        response = await RuleEngine(temp_db).evaluate(
            event, session_id=SESSION, variables={"plan_mode": planning}
        )
        return response.decision

    return answer


@pytest.mark.asyncio
@pytest.mark.parametrize("strict", [False, True], ids=["default", "strict"])
@pytest.mark.parametrize(
    ("tool", "tool_input", "row"), CALLS, ids=lambda value: str(value) if value else None
)
async def test_plan_mode_judges_a_call_by_the_setting(
    tool: str, tool_input: dict[str, Any], row: dict[str, Any], strict: bool, judge: Judge
) -> None:
    expected = "allow" if row["strict" if strict else "default"] else "block"

    assert await judge(tool, tool_input, strict=strict) == expected
    assert await judge(tool, tool_input, strict=strict, planning=False) == "allow"


def test_the_table_names_every_shell_tool() -> None:
    assert set(TABLE["shell_tools"]) == _SHELL_TOOLS


@pytest.mark.asyncio
@pytest.mark.parametrize("tool", TABLE["shell_tools"])
async def test_every_shell_tool_name_reaches_both_rules(tool: str, judge: Judge) -> None:
    write = {"command": "echo x > ~/.claude/settings.json"}
    script = {"command": "./build.sh"}

    assert await judge(tool, write, strict=False) == "block"
    assert await judge(tool, script, strict=False) == "allow"
    assert await judge(tool, script, strict=True) == "block"
