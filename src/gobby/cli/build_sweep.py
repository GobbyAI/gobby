"""Report or remove stale agent Cargo build folders."""

from __future__ import annotations

from collections.abc import Callable
from pathlib import Path

import click

from gobby.agents.agent_workspaces import workspace_anchor, workspaces_root
from gobby.agents.build_root import configure_build_root
from gobby.agents.build_sweep import (
    SweepFinding,
    has_workspace_receipt,
    legacy_empty_cache_target,
    sweep_build_root,
    sweep_workspace_builds,
)
from gobby.agents.workspace_projects import registered_workspace_project_name
from gobby.cli.runtime import get_cli_runtime
from gobby.storage.clones import LocalCloneManager
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.project_checkouts import LocalProjectCheckoutManager
from gobby.storage.sessions import TERMINAL_SESSION_STATUSES, SessionManager
from gobby.storage.worktrees import LocalWorktreeManager
from gobby.utils.json_helpers import json_dumps
from gobby.utils.machine_id import require_machine_id
from gobby.utils.project_context import get_project_context

# The clone listing caps at its limit; this ceiling reads every registered clone.
_ALL_ROWS = 2_147_483_647
_ENDED = TERMINAL_SESSION_STATUSES | {"completed", "cancelled", "closed"}


@click.command("build-sweep")
@click.option(
    "--apply", is_flag=True, help="Remove eligible build artifacts. Default: report only."
)
@click.option("--json", "as_json", is_flag=True, help="Emit findings as JSON.")
@click.pass_context
def build_sweep(ctx: click.Context, apply: bool, as_json: bool) -> None:
    """Sweep orphaned cache trees and idle Cargo output in this project's workspaces.

    Workspace cleanup covers numbered session directories, including history.
    Eligible Cargo targets are removed with all profile output, the test SRT
    home, and target-triple temporary output. Links are unlinked without following them.
    The report lists files directly under each eligible profile.
    The rotating current/ directory of a persistent agent is excluded.
    """
    runtime = get_cli_runtime(ctx)
    try:
        root = configure_build_root(
            runtime.require_config(apply_migrations=False).agent_build.build_root
        )
    except ValueError as exc:
        raise click.ClickException(str(exc)) from exc
    database = runtime.require_database(apply_migrations=False)
    checkouts = _registered_checkouts(database)
    findings: list[SweepFinding] = sweep_build_root(root, checkouts, apply=apply)
    workspace = _workspace_inputs(database)
    if workspace is not None:
        project, sessions, session_status = workspace
        findings.extend(
            sweep_workspace_builds(project, sessions, session_status=session_status, apply=apply)
        )
    legacy = legacy_empty_cache_target()
    if legacy is not None:
        findings.append(legacy)
    if as_json:
        payload = [
            {
                "path": str(finding.path),
                "action": finding.action.value,
                "size_bytes": finding.size_bytes,
                "detail": finding.detail,
                **(
                    {"session": finding.session, "age_seconds": finding.age_seconds}
                    if finding.session is not None
                    else {}
                ),
                **({"profile_files": finding.profile_files} if finding.profile_files else {}),
            }
            for finding in findings
        ]
        click.echo(json_dumps(payload, sort_keys=True))
        return
    for finding in findings:
        detail = f"  {finding.detail}" if finding.detail else ""
        if finding.session is not None:
            age = f"{finding.age_seconds}s" if finding.age_seconds is not None else "unknown"
            detail = f"  session #{finding.session} age {age}{detail}"
        click.echo(f"{finding.action.value:<13} {finding.size_bytes:>12} {finding.path}{detail}")
        for profile_file in finding.profile_files:
            click.echo(f"  profile file {json_dumps(profile_file)}")


def _workspace_inputs(
    database: HubDatabase,
) -> tuple[Path, dict[int, bool], Callable[[int], bool | None]] | None:
    if not workspaces_root().is_dir():
        return None
    context = get_project_context(cwd=Path.cwd())
    if not context or not context.get("id"):
        return None
    project_id = str(context["id"])
    try:
        project = workspace_anchor(registered_workspace_project_name(database, project_id))
    except ValueError:
        return None
    if not has_workspace_receipt(project, project_id):
        return None
    machine = require_machine_id()
    manager = SessionManager(database)
    rows = manager.list(project_id=project_id, machine_id=machine, limit=_ALL_ROWS)
    statuses = {row.seq_num: row.status in _ENDED for row in rows if row.seq_num is not None}

    def confirm(session: int) -> bool | None:
        if not has_workspace_receipt(project, project_id):
            return None
        current = manager.list(
            project_id=project_id,
            machine_id=machine,
            session_seq_min=session,
            session_seq_max=session,
            limit=1,
        )
        return current[0].status in _ENDED if current else None

    return project, statuses, confirm


def _registered_checkouts(database: HubDatabase) -> list[Path]:
    """Return every project checkout, worktree and clone path registered on this machine."""
    machine_id = require_machine_id()
    paths = [
        checkout.root_path
        for checkout in LocalProjectCheckoutManager(database).list_for_machine(machine_id)
    ]
    paths.extend(
        worktree.worktree_path
        for worktree in LocalWorktreeManager(database).list_worktrees(limit=None)
    )
    paths.extend(
        clone.clone_path for clone in LocalCloneManager(database).list_clones(limit=_ALL_ROWS)
    )
    return [Path(path) for path in paths]
