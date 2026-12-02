"""In-process recordings for the workflow observer and checkout skill sync.

The row label ``consumer tests/skills/test_sync_project_skills.py`` identifies
project-folder sync because it runs during daemon sync without a ledger surface.
"""

from __future__ import annotations

import shutil
from collections.abc import Callable
from datetime import UTC, datetime
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import Any

from gobby.hooks.events import HookEvent, HookEventType, SessionSource
from gobby.hooks.normalization import normalize_tool_fields
from gobby.mcp_proxy.tools.skills import create_skills_registry
from gobby.skills.project_sync import sync_project_skills
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.skills import LocalSkillManager
from gobby.utils.machine_id import require_machine_id
from gobby.utils.project_context import reset_project_context, set_project_context
from gobby.utils.session_context import SessionContext, reset_session_context, set_session_context
from gobby.workflows.observer_mcp import detect_mcp_call
from tests.fixtures.isolated_checkout import install_isolated_checkout_project

SESSION_ID = "33333333-3333-4333-8333-333333333333"
SKILL_NAME = "synthetic-checkout-guide"
STALE_COUNT = 1005


def observe_batch(
    names: list[str], output: dict[str, Any], variables: dict[str, Any]
) -> dict[str, Any]:
    data: dict[str, Any] = {
        "tool_name": "mcp__gobby__call_tool",
        "tool_input": {
            "server_name": "gobby-skills",
            "tool_name": "get_skill",
            "arguments": {"names": names},
        },
        "tool_output": output,
    }
    normalize_tool_fields(data)
    event = HookEvent(
        event_type=HookEventType.AFTER_TOOL,
        source=SessionSource.CLAUDE,
        session_id=SESSION_ID,
        timestamp=datetime(2026, 1, 1, tzinfo=UTC),
        data=data,
        metadata={"_platform_session_id": SESSION_ID},
    )
    state = {key: list(value) for key, value in variables.items()}
    detect_mcp_call(event, state, SESSION_ID)
    return state


def _write_guide(folder: Path, body: str, companion: str) -> None:
    reference = folder / "references" / "guide.md"
    reference.parent.mkdir(parents=True, exist_ok=True)
    (folder / "SKILL.md").write_text(
        f"---\nname: {SKILL_NAME}\ndescription: Synthetic checkout guide."
        f"\nversion: 1.0.0\n---\n\n{body}\n",
        encoding="utf-8",
    )
    reference.write_text(companion, encoding="utf-8")


def _seed_project(
    storage: LocalSkillManager, project: str, path: Path, scenario: str
) -> str | None:
    if scenario in {"preserve_live_operator", "preserve_deleted_operator"}:
        operator = storage.create_skill(
            name=SKILL_NAME,
            description="Synthetic operator row.",
            content="Operator body.",
            project_id=project,
            source="project",
        )
        if scenario == "preserve_deleted_operator":
            storage.delete_skill(operator.id)
        return operator.id
    if scenario in {"retire_sync_owned", "retire_past_first_thousand"}:
        for name in ("synthetic-local-keep", "synthetic-remote-keep"):
            storage.create_skill(
                name=name,
                description="Synthetic installed row.",
                content="Installed body.",
                project_id=project,
                source="installed",
                source_type="github" if "remote" in name else "local",
            )
    if scenario == "retire_past_first_thousand":
        for index in range(STALE_COUNT):
            name = f"synthetic-stale-{index:04d}"
            storage.create_skill(
                name=name,
                description="Synthetic sync-owned row.",
                content="Previous body.",
                source_path=str(path / name),
                source_type="filesystem",
                project_id=project,
                source="project",
                metadata={"project_sync": {"owner": "gobby"}},
            )
    return None


def project_targets(db: HubDatabase) -> dict[str, Callable[..., Any]]:
    def sync_checkout(scenario: str, body: str, companion: str) -> dict[str, Any]:
        with TemporaryDirectory(prefix="skills-sync-") as directory:
            root = Path(directory)
            project = install_isolated_checkout_project(
                db, root, name="synthetic-skills-sync", machine_id=require_machine_id()
            ).project.id
            folder = root / ".gobby" / "skills" / SKILL_NAME
            storage = LocalSkillManager(db)
            bundled_id = None
            try:
                _write_guide(folder, body, companion)
                if scenario == "preserve_bundled_precedence":
                    bundled_id = storage.create_skill(
                        name=SKILL_NAME,
                        description="Synthetic bundled row.",
                        content="Bundled body.",
                        source="installed",
                        metadata={"gobby": {}},
                    ).id
                operator_id = _seed_project(storage, project, folder.parent, scenario)
                initial = None
                if scenario in {"refresh_row_and_files", "retire_sync_owned"}:
                    initial = sync_project_skills(db)
                if scenario == "refresh_row_and_files":
                    _write_guide(folder, "Refreshed body.", "Refreshed companion.\n")
                if scenario == "retire_sync_owned":
                    shutil.rmtree(folder)
                result = sync_project_skills(db)
                rows = storage.list_skills(project_id=project, include_global=False, limit=-1)
                guide = storage.get_by_name(SKILL_NAME, project_id=project)
                reference = (
                    storage.get_skill_file(guide.id, "references/guide.md") if guide else None
                )
                state = {
                    "live": sorted(row.name for row in rows),
                    "selected": guide.content if guide else None,
                    "selected_is_operator": guide.id == operator_id if guide else False,
                    "selected_is_project": guide.project_id == project if guide else False,
                    "selected_metadata": guide.metadata if guide else None,
                    "companion": reference.content if reference else None,
                }
                rerun = (
                    sync_project_skills(db) if scenario == "retire_past_first_thousand" else None
                )
                return {"initial": initial, "sync": result, "state": state, "rerun": rerun}
            finally:
                with db.transaction() as conn:
                    conn.execute("DELETE FROM skills WHERE project_id = %s", (project,))
                    conn.execute("DELETE FROM projects WHERE id = %s", (project,))
                    if bundled_id:
                        conn.execute("DELETE FROM skills WHERE id = %s", (bundled_id,))

    async def install_with_override(matching: bool) -> dict[str, Any]:
        project = "44444444-4444-4444-8444-444444444441"
        other = "44444444-4444-4444-8444-444444444442"
        default = "44444444-4444-4444-8444-444444444443"
        projects = {"caller": project, "other": other, "registry": default}
        with db.transaction() as conn:
            for label, project_id in projects.items():
                conn.execute(
                    "INSERT INTO projects (id, name, created_at, updated_at) "
                    "VALUES (%s, %s, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
                    (project_id, f"synthetic-override-{label}"),
                )
        try:
            with TemporaryDirectory(prefix="skills-override-") as directory:
                folder = Path(directory) / SKILL_NAME
                _write_guide(folder, "Override body.", "Override companion.\n")
                registry = create_skills_registry(db, project_id=default)
                caller_token = set_session_context(
                    SessionContext(session_id=SESSION_ID, project_id=project)
                )
                project_token = set_project_context({"id": project if matching else other})
                try:
                    result = await registry.call(
                        "install_skill", {"source": str(folder), "project_scoped": True}
                    )
                finally:
                    reset_project_context(project_token)
                    reset_session_context(caller_token)
                storage = LocalSkillManager(db)
                rows = {
                    label: [
                        row.content
                        for row in storage.list_skills(project_id=project_id, include_global=False)
                    ]
                    for label, project_id in projects.items()
                }
                keys = ("success", "error", "skill_name", "source_type")
                answer = {key: result[key] for key in keys if key in result}
                return {"answer": answer, "rows": rows}
        finally:
            with db.transaction() as conn:
                for project_id in projects.values():
                    conn.execute("DELETE FROM skills WHERE project_id = %s", (project_id,))
                    conn.execute("DELETE FROM projects WHERE id = %s", (project_id,))

    return {
        "observe_batch": observe_batch,
        "sync_checkout": sync_checkout,
        "install_with_override": install_with_override,
    }
