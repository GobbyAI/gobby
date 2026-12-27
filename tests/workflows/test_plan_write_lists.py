"""A rule's own list decides which plan files count in a provider's folder.

The cases are shared with crates/gworkflows/tests/rule_1h_paths_plan_write.rs.
"""

from __future__ import annotations

import asyncio
import json
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

import pytest

from gobby.hooks.checkout_reads import delivery_scope
from gobby.hooks.events import HookEvent, HookEventType, SessionSource
from gobby.providers.registry import provider_metadata
from gobby.storage.definitions.rules import RuleDefinitionManager
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.sessions import SessionManager
from gobby.utils.machine_id import require_machine_id
from gobby.workflows.enforcement.blocking import plan_write_paths_allowed
from gobby.workflows.engine.core import RuleEngine
from gobby.workflows.hooks import WorkflowHookHandler
from tests.hooks.checkout_read_fakes import NODE_MACHINE, FakeNode

pytestmark = pytest.mark.unit

TABLE = json.loads(
    (Path(__file__).parents[1] / "fixtures" / "plan_write_lists.json").read_text(encoding="utf-8")
)
GOOD = TABLE["good_entry"]
PROVIDER_PLAN = ".claude/plans/draft.md"
PROJECT_PLAN = ".gobby/plans/current.md"
BAD_LISTS = [
    *({"claude": [GOOD, bad]} for bad in TABLE["bad_entries"]),
    *({"claude": [GOOD], "codex": [bad]} for bad in TABLE["bad_entries"]),
    *TABLE["bad_lists"],
]


@pytest.fixture
def home(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Path:
    home = tmp_path / "home"
    (home / "project" / ".gobby" / "plans").mkdir(parents=True)
    monkeypatch.setenv("HOME", str(home))
    return home


def _on_hub(home: Path, file: str, plan_files: object) -> bool:
    return plan_write_paths_allowed(
        {"file_path": file}, "claude", project_path=str(home / "project"), plan_files=plan_files
    )


async def _on_node(monkeypatch: pytest.MonkeyPatch, file: str, plan_files: object) -> bool:
    node = FakeNode()
    node.install(monkeypatch)
    directories = {metadata.user_directory for metadata in provider_metadata()}
    roots = ["/home/node", "/tmp", *(f"/home/node/{name}" for name in directories)]
    for path in [*roots, "/node/project", file]:
        node.add_file(NODE_MACHINE, path, b"")
    node.files[NODE_MACHINE][file]["resolved"] = str(Path("/node/project") / file)
    with delivery_scope(NODE_MACHINE, asyncio.get_running_loop(), "/node/project"):
        return await asyncio.to_thread(
            plan_write_paths_allowed,
            {"file_path": file},
            "claude",
            project_path="/node/project",
            plan_files=plan_files,
        )


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "case", TABLE["lists"], ids=lambda case: f"{json.dumps(case['plan_files'])} {case['file']}"
)
async def test_only_the_rules_list_admits_a_provider_file(
    case: dict[str, object], home: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    file, plan_files = str(case["file"]), case["plan_files"]

    assert _on_hub(home, str(home / file), plan_files) is case["allowed"]
    assert await _on_node(monkeypatch, f"/home/node/{file}", plan_files) is case["allowed"]


@pytest.mark.asyncio
@pytest.mark.parametrize("plan_files", BAD_LISTS, ids=json.dumps)
async def test_one_bad_entry_refuses_every_write(
    plan_files: object, home: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    for file in (str(home / PROVIDER_PLAN), PROJECT_PLAN):
        assert _on_hub(home, file, {"claude": [GOOD]}), file
        assert not _on_hub(home, file, plan_files), file
    for file in (f"/home/node/{PROVIDER_PLAN}", PROJECT_PLAN):
        assert not await _on_node(monkeypatch, file, plan_files), file


def test_a_link_out_of_a_listed_place_is_not_a_plan_file(home: Path) -> None:
    plans = home / ".claude" / "plans"
    plans.mkdir(parents=True)
    (home / ".claude" / "settings.json").write_text("{}", encoding="utf-8")
    (plans / "link.md").symlink_to(home / ".claude" / "settings.json")

    assert not _on_hub(home, str(plans / "link.md"), {"claude": [GOOD]})
    assert _on_hub(home, str(plans / "draft.md"), {"claude": [GOOD]})


@pytest.mark.asyncio
async def test_a_rule_passes_its_list_to_the_check(home: Path, temp_db: HubDatabase) -> None:
    RuleDefinitionManager(temp_db).create(
        "fixture-plan-writes",
        {
            "event": "before_tool",
            "when": "not plan_write_paths_allowed(tool_input, source, "
            "plan_files={'claude': ['~/.claude/drafts/*.md']})",
            "effects": [{"type": "block", "reason": "Synthetic refusal"}],
        },
        tags=["default"],
    )
    session_id = "33333333-3333-4333-8333-333333333333"
    decisions = {}
    for file in ("drafts/a.md", "plans/a.md", "settings.json"):
        event = HookEvent(
            event_type=HookEventType.BEFORE_TOOL,
            session_id=session_id,
            source=SessionSource.CLAUDE,
            timestamp=datetime.now(UTC),
            data={
                "tool_name": "Write",
                "tool_input": {"file_path": str(home / ".claude" / file), "content": "x"},
            },
        )
        response = await RuleEngine(temp_db).evaluate(event, session_id=session_id, variables={})
        decisions[file] = response.decision

    assert decisions == {"drafts/a.md": "allow", "plans/a.md": "block", "settings.json": "block"}


async def _chat_writes(
    db: HubDatabase, project: dict[str, Any], home: Path, check: str, *modes: str
) -> dict[str, str]:
    """Write into the provider's folder in a web chat: one mode at turn start, one per call."""
    RuleDefinitionManager(db).create(
        "fixture-chat-plan-writes",
        {
            "event": "before_tool",
            "when": f"variables.get('plan_mode') and not {check}",
            "effects": [{"type": "block", "reason": "Synthetic refusal"}],
        },
        tags=["default"],
    )
    sessions = SessionManager(db)
    session = sessions.register(
        external_id="plan-write-chat",
        machine_id=require_machine_id(),
        source="claude",
        project_id=project["id"],
        session_type="web_chat",
    )
    handler = WorkflowHookHandler(rule_engine=RuleEngine(db), session_manager=sessions)
    turn_start, at_the_call = modes

    async def fire(kind: HookEventType, mode: str, data: dict[str, Any]) -> str:
        event = HookEvent(
            event_type=kind,
            session_id=session.id,
            source=SessionSource.CLAUDE,
            timestamp=datetime.now(UTC),
            data=data,
            metadata={
                "_platform_session_id": session.id,
                "session_type": "web_chat",
                "chat_mode": mode,
                "project_path": str(home / "project"),
            },
        )
        return (await handler.evaluate_async(event)).decision

    await fire(HookEventType.BEFORE_AGENT, turn_start, {"prompt": "write"})
    decisions = {}
    for file in ("plans/a.md", "settings.json", "hooks/start.sh"):
        tool_input = {"file_path": str(home / ".claude" / file), "content": "x"}
        decisions[file] = await fire(
            HookEventType.BEFORE_TOOL,
            at_the_call,
            {"tool_name": "Write", "tool_input": tool_input},
        )
    return decisions


WITH_LIST = (
    "plan_write_paths_allowed(tool_input, source, plan_files={'claude': ['~/.claude/plans/*.md']})"
)


@pytest.mark.asyncio
async def test_a_web_chat_in_plan_mode_writes_only_the_listed_provider_files(
    home: Path, temp_db: HubDatabase, sample_project: dict[str, Any]
) -> None:
    decisions = await _chat_writes(temp_db, sample_project, home, WITH_LIST, "plan", "plan")

    assert decisions == {"plans/a.md": "allow", "settings.json": "block", "hooks/start.sh": "block"}


@pytest.mark.asyncio
@pytest.mark.parametrize("check", ["plan_write_paths_allowed(tool_input, source)", WITH_LIST])
async def test_a_switch_to_plan_mode_inside_a_turn_counts_from_the_next_turn_with_any_list(
    check: str, home: Path, temp_db: HubDatabase, sample_project: dict[str, Any]
) -> None:
    decisions = await _chat_writes(temp_db, sample_project, home, check, "normal", "plan")

    assert set(decisions.values()) == {"allow"}
