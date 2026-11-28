"""Seeded worktree, clone and session rows for the remote checkout vector family.

Every case starts from the agents launch family's world (one user owning a local and a remote
machine, one project checked out on both, a parent session) and adds the case's ``seed``
block: worktree and clone rows, sessions whose workspace path is a seeded worktree, an
optional removal of the remote machine's checkout, and an optional hub machine id that has
no ``machines`` row (``hub_machine: "unregistered"``). Seeded rows take fixed ids, in seeding
order, and fixed creation times, so a row read back answers the same on every replay; each id
is aliased as ``worktree:<name>`` or ``clone:<name>``.
"""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass, field
from datetime import UTC, datetime
from typing import Any

from gobby.storage.hub.protocol import HubDatabase
from gobby.utils import machine_id as machine_id_module
from tests.contracts.agents_launch_cases import MACHINES, REMOTE_MACHINE_ID, Seeded

SEEDED_AT = datetime(2026, 1, 2, 3, 4, 5, tzinfo=UTC)
UNREGISTERED_MACHINE_ID = "a1a00000-0000-4000-8000-0000000000ff"
_ID_PREFIX = {"worktree": "d0d00000-0000-4000-8000-", "clone": "c0c00000-0000-4000-8000-"}
_PATH_ROOT = {"worktree": "worktrees", "clone": "clones"}
_TABLE = {"worktree": "worktrees", "clone": "clones"}
_PATH_COLUMN = {"worktree": "worktree_path", "clone": "clone_path"}

_WORKSPACE_COLUMNS = (
    "id",
    "machine_id",
    "project_id",
    "branch_name",
    "base_branch",
    "status",
    "cleanup_after",
)
_TABLE_COLUMNS: dict[str, tuple[str, ...]] = {
    "worktrees": (*_WORKSPACE_COLUMNS, "worktree_path", "merged_at"),
    "clones": (*_WORKSPACE_COLUMNS, "clone_path"),
    "sessions": ("id", "machine_id", "workspace_path", "workspace_generation"),
}
_ROW_ORDER = {
    "worktrees": "id",
    "clones": "id",
    "sessions": "created_at, seq_num NULLS LAST, id",
}


@dataclass
class Workspaces:
    """The seeded workspace rows by name, with their paths and the launch world's seeds."""

    db: HubDatabase
    seeded: Seeded
    ids: dict[str, str] = field(default_factory=dict)
    paths: dict[str, str] = field(default_factory=dict)

    def resolve(self, value: Any) -> Any:
        """``value`` with each ``@worktree:<name>@`` or ``@clone:<name>@`` token as its id."""
        if isinstance(value, Mapping):
            return {key: self.resolve(item) for key, item in value.items()}
        if isinstance(value, list):
            return [self.resolve(item) for item in value]
        if isinstance(value, str) and value.startswith("@") and value.endswith("@"):
            token = value[1:-1]
            if token in self.ids:
                return self.ids[token]
            return self.seeded.resolve(value)
        return value

    def rows(self) -> dict[str, list[dict[str, Any]]]:
        """The worktree, clone and session rows after the call, in a fixed order."""
        snapshot: dict[str, list[dict[str, Any]]] = {}
        for table, columns in _TABLE_COLUMNS.items():
            found = self.db.fetchall(
                f"SELECT {', '.join(columns)} FROM {table} ORDER BY {_ROW_ORDER[table]}", ()
            )
            snapshot[table] = [{column: row[column] for column in columns} for row in found]
        return snapshot


def _insert_workspace(
    workspaces: Workspaces, kind: str, name: str, spec: Mapping[str, Any], ordinal: int
) -> None:
    machine = MACHINES[str(spec.get("machine", "remote"))]
    workspace_id = f"{_ID_PREFIX[kind]}{ordinal:012d}"
    path = f"/node-only/{machine}/{_PATH_ROOT[kind]}/{name}"
    table = _TABLE[kind]
    workspaces.db.execute(
        f"INSERT INTO {table} (id, project_id, machine_id, branch_name, {_PATH_COLUMN[kind]}, "
        "base_branch, status, created_at, updated_at) "
        "VALUES (%s, %s, %s, %s, %s, %s, %s, %s, %s)",
        (
            workspace_id,
            workspaces.seeded.project_id,
            machine,
            spec.get("branch", f"synthetic/{name}"),
            path,
            spec.get("base_branch", "main"),
            str(spec.get("status", "active")),
            SEEDED_AT,
            SEEDED_AT,
        ),
    )
    workspaces.ids[f"{kind}:{name}"] = workspaces.seeded.alias(workspace_id, f"{kind}:{name}")
    workspaces.paths[f"{kind}:{name}"] = path


def seed_workspaces(db: HubDatabase, seeded: Seeded, spec: Mapping[str, Any]) -> Workspaces:
    """Add the case's workspace rows, workspace sessions and checkout removal to the world."""
    workspaces = Workspaces(db=db, seeded=seeded)
    ordinal = 0
    for kind in ("worktree", "clone"):
        for name, row_spec in dict(spec.get(f"{kind}s", {})).items():
            ordinal += 1
            _insert_workspace(workspaces, kind, str(name), row_spec, ordinal)
    for name, workspace in dict(spec.get("workspace_sessions", {})).items():
        session_id = seeded.sessions[str(name)]
        db.execute(
            "UPDATE sessions SET workspace_path = %s WHERE id = %s",
            (workspaces.paths[f"worktree:{workspace}"], session_id),
        )
    if spec.get("remote_checkout") is False:
        db.execute("DELETE FROM project_checkouts WHERE machine_id = %s", (REMOTE_MACHINE_ID,))
    if spec.get("hub_machine") == "unregistered":
        # The replay restores the process's cached machine id after the case.
        machine_id_module._cached_machine_id = seeded.alias(
            UNREGISTERED_MACHINE_ID, "unregistered-machine"
        )
    return workspaces
