"""A rule's own list decides which plan files count in a provider's folder.

The cases are shared with crates/gworkflows/tests/rule_1h_paths_plan_write.rs.
"""

from __future__ import annotations

import asyncio
import json
from datetime import UTC, datetime
from pathlib import Path

import pytest

from gobby.hooks.checkout_reads import delivery_scope
from gobby.hooks.events import HookEvent, HookEventType, SessionSource
from gobby.providers.registry import provider_metadata
from gobby.storage.definitions.rules import RuleDefinitionManager
from gobby.storage.hub.protocol import HubDatabase
from gobby.workflows.enforcement.blocking import plan_write_paths_allowed
from gobby.workflows.engine.core import RuleEngine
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
