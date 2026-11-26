"""Seeds, case context and observed-state readers shared by the agents launch runners.

Every case starts from the same synthetic world: one user, a local and a remote machine, one
project whose checkout is registered on both, and a parent session. A case's ``seed`` block
adds what it needs on top (parent machine, tasks, prior sessions, definition grants). The
ids the seed mints are aliased, so a recording names them by role instead of by ordinal.
"""

from __future__ import annotations

import uuid
from collections.abc import Mapping
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.tasks import LocalTaskManager
from gobby.storage.terminals import TerminalManager
from gobby.terminals import TerminalRuntimeRegistry
from gobby.terminals.leases import TerminalLeaseRegistry
from gobby.terminals.write_coordinator import WriteCoordinator
from gobby.utils import machine_id as machine_id_module
from tests.contracts.agents_launcher import FakeLauncher
from tests.contracts.node_double import NodeDouble
from tests.contracts.vector_support import CallLog
from tests.fixtures.isolated_checkout import install_isolated_checkout_project
from tests.fixtures.postgres import TEST_USER_ID
from tests.terminals.fakes import FakeRuntime, MemoryTerminalStore, runtime_registry

LOCAL_MACHINE_ID = "a1a00000-0000-4000-8000-000000000001"
REMOTE_MACHINE_ID = "a1a00000-0000-4000-8000-000000000002"
PROJECT_NAME = "synthetic-launch-project"
MACHINES = {"local": LOCAL_MACHINE_ID, "remote": REMOTE_MACHINE_ID}
REMOTE_CHECKOUT = f"/node-only/{REMOTE_MACHINE_ID}/checkout"
SESSION_MODEL = "synthetic-model"

_RUN_COLUMNS = (
    "id",
    "parent_session_id",
    "child_session_id",
    "machine_id",
    "provider",
    "status",
    "agent_name",
    "workflow_name",
    "model",
    "is_local",
    "task_id",
    "terminal_id",
    "worktree_id",
    "clone_id",
    "error",
    "result",
)
_TERMINAL_COLUMNS = (
    "id",
    "machine_id",
    "backend",
    "ownership",
    "state",
    "spawn_key",
    "title",
    "session_id",
    "agent_run_id",
)
_SESSION_COLUMNS = (
    "id",
    "parent_session_id",
    "machine_id",
    "source",
    "status",
    "agent_run_id",
    "workflow_name",
    "agent_depth",
)
_TASK_COLUMNS = ("id", "claimed_by_session_id", "closed_in_session_id", "closed_reason")
_MUTEX_COLUMNS = ("task_id", "run_id")
_TABLES: dict[str, tuple[str, ...]] = {
    "agent_runs": _RUN_COLUMNS,
    "sessions": _SESSION_COLUMNS,
    "terminals": _TERMINAL_COLUMNS,
    "tasks": _TASK_COLUMNS,
}
# Rows written under the frozen clock can share a creation time, and their random ids would
# then decide the order. Sessions and tasks carry a per-project sequence in creation order.
_ROW_ORDER: dict[str, str] = {
    "agent_runs": "created_at, id",
    "sessions": "created_at, seq_num NULLS LAST, id",
    "terminals": "created_at, id",
    "tasks": "created_at, seq_num NULLS LAST, id",
}


@dataclass
class Seeded:
    """The seeded world's ids, and the role name each id is recorded as."""

    project_id: str
    checkout: str
    parent_session_id: str
    sessions: dict[str, str] = field(default_factory=dict)
    tasks: dict[str, str] = field(default_factory=dict)
    aliases: dict[str, str] = field(default_factory=dict)

    def alias(self, value: str, name: str) -> str:
        self.aliases[value] = name
        return value

    def resolve(self, value: object) -> object:
        """A ``@session:<name>@``, ``@task:<name>@`` or ``@<role>@`` token as its seeded id."""
        if not isinstance(value, str) or not (value.startswith("@") and value.endswith("@")):
            return value
        token = value[1:-1]
        kind, _, name = token.partition(":")
        if kind == "session":
            return self.sessions[name]
        if kind == "session-ref":
            # A short reference: the id's first eight characters, as a caller may pass it.
            return self.sessions[name][:8]
        if kind == "task":
            return self.tasks[name]
        roles = {
            "project": self.project_id,
            "parent": self.parent_session_id,
            "checkout": self.checkout,
            **{f"{role}-machine": machine for role, machine in MACHINES.items()},
        }
        return roles[token]

    def resolve_all(self, value: Any) -> Any:
        if isinstance(value, Mapping):
            return {key: self.resolve_all(item) for key, item in value.items()}
        if isinstance(value, list):
            return [self.resolve_all(item) for item in value]
        return self.resolve(value)


@dataclass
class CaseContext:
    """One case's database, root, seeds and doubles, plus any runtimes a runner adds."""

    db: HubDatabase
    root: Path
    seeded: Seeded
    launcher: FakeLauncher
    node: NodeDouble
    calls: CallLog
    runtimes: list[tuple[MemoryTerminalStore | None, FakeRuntime]] = field(default_factory=list)

    def terminal_services(
        self, runtime: FakeRuntime | None = None
    ) -> tuple[TerminalManager, TerminalRuntimeRegistry, WriteCoordinator, FakeRuntime]:
        """A fake runtime over the case database's terminal rows, logged with the launches."""
        fake = runtime if runtime is not None else FakeRuntime(backend="native")
        manager = TerminalManager(self.db)
        registry = runtime_registry(fake)
        coordinator = WriteCoordinator(
            manager, registry, lease_registry=TerminalLeaseRegistry(daemon_epoch="synthetic")
        )
        self.runtimes.append((None, fake))
        return manager, registry, coordinator, fake

    def launches(self) -> list[dict[str, Any]]:
        """Each fake runtime's launch record, the bound ones first."""
        records: list[dict[str, Any]] = []
        for store, runtime in [*self.launcher.bindings, *self.runtimes]:
            request = runtime.last_request
            records.append(
                {
                    "create_calls": runtime.create_calls,
                    "request": None
                    if request is None
                    else {
                        "command": list(request.command),
                        "cwd": request.cwd,
                        "env_keys": sorted(request.env or {}),
                        "title": request.title,
                        "auth_cli": request.auth_cli,
                    },
                    "killed_host_ids": list(runtime.killed_host_ids),
                    "write_log": [[kind, str(payload)] for kind, payload in runtime.write_log],
                    "store": None if store is None else _store_rows(store),
                }
            )
        return records

    def rows(self) -> dict[str, list[dict[str, Any]]]:
        """The rows each recorded table holds after the call, in creation order."""
        snapshot: dict[str, list[dict[str, Any]]] = {}
        for table, columns in _TABLES.items():
            rows = self.db.fetchall(
                f"SELECT {', '.join(columns)} FROM {table} ORDER BY {_ROW_ORDER[table]}", ()
            )
            snapshot[table] = [{column: row[column] for column in columns} for row in rows]
        mutex = self.db.fetchall(
            f"SELECT {', '.join(_MUTEX_COLUMNS)} FROM task_dispatch_mutex ORDER BY task_id", ()
        )
        snapshot["task_dispatch_mutex"] = [
            {column: row[column] for column in _MUTEX_COLUMNS} for row in mutex
        ]
        return snapshot


def _store_rows(store: MemoryTerminalStore) -> list[dict[str, Any]]:
    rows = sorted(store.rows.values(), key=lambda row: (row.created_at, row.id))
    return [{column: getattr(row, column) for column in _TERMINAL_COLUMNS} for row in rows]


def _insert_machine(db: HubDatabase, machine_id: str, hostname: str) -> None:
    db.execute(
        """
        INSERT INTO machines (id, hostname, owner_user_id) VALUES (%s, %s, %s)
        ON CONFLICT (id) DO NOTHING
        """,
        (machine_id, hostname, TEST_USER_ID),
    )


def _insert_user(db: HubDatabase) -> None:
    db.execute(
        """
        INSERT INTO users (id, email, name, password_hash) VALUES (%s, %s, %s, %s)
        ON CONFLICT (id) DO NOTHING
        """,
        (TEST_USER_ID, "synthetic@example.com", "synthetic-user", "synthetic-hash"),
    )


def _insert_session(
    db: HubDatabase,
    *,
    external_id: str,
    machine_id: str,
    source: str,
    project_id: str,
    status: str,
) -> str:
    """One session row on any machine; registering through the manager allows only this one."""
    session_id = str(uuid.uuid4())
    db.execute(
        """
        INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, model)
        VALUES (%s, %s, %s, %s, %s, %s, %s)
        """,
        (session_id, external_id, machine_id, source, project_id, status, SESSION_MODEL),
    )
    return session_id


def _seed_session(db: HubDatabase, seeded: Seeded, name: str, spec: Mapping[str, Any]) -> str:
    machine = MACHINES[str(spec.get("machine", "local"))]
    project = seeded.project_id
    if spec.get("project") == "other":
        project = seeded.sessions["@other-project"]
    session_id = _insert_session(
        db,
        external_id=f"synthetic-thread-{name}",
        machine_id=machine,
        source=str(spec.get("source", "claude")),
        project_id=project,
        status=str(spec.get("status", "expired")),
    )
    variables = spec.get("variables")
    if variables:
        from gobby.workflows.state_manager import SessionVariableManager

        SessionVariableManager(db).merge_variables(session_id, dict(variables))
    seeded.sessions[name] = seeded.alias(session_id, f"session:{name}")
    return session_id


def _seed_task(db: HubDatabase, seeded: Seeded, name: str, spec: Mapping[str, Any]) -> None:
    tasks = LocalTaskManager(db)
    task = tasks.create_task(
        title=f"synthetic task {name}",
        task_type="task",
        project_id=seeded.project_id,
        validation_criteria="The synthetic launch is observable.",
    )
    if spec.get("closed"):
        tasks.close_task(task.id)
    seeded.tasks[name] = seeded.alias(task.id, f"task:{name}")


def seed_case(db: HubDatabase, root: Path, spec: Mapping[str, Any]) -> Seeded:
    """Seed the shared synthetic world plus the case's own ``seed`` block."""
    _insert_user(db)
    _insert_machine(db, LOCAL_MACHINE_ID, "synthetic-local-host")
    _insert_machine(db, REMOTE_MACHINE_ID, "synthetic-remote-host")
    machine_id_module._cached_machine_id = LOCAL_MACHINE_ID
    checkout = install_isolated_checkout_project(
        db, root / "checkout", name=PROJECT_NAME, machine_id=LOCAL_MACHINE_ID
    )
    db.execute(
        "INSERT INTO project_checkouts(machine_id, project_id, root_path) VALUES (%s, %s, %s)",
        (REMOTE_MACHINE_ID, checkout.project.id, REMOTE_CHECKOUT),
    )
    parent = _insert_session(
        db,
        external_id="synthetic-parent-thread",
        machine_id=MACHINES[str(spec.get("parent_machine", "local"))],
        source="claude",
        project_id=checkout.project.id,
        status="active",
    )
    seeded = Seeded(
        project_id=checkout.project.id, checkout=checkout.root_path, parent_session_id=parent
    )
    seeded.alias(checkout.project.id, "project")
    seeded.alias(parent, "parent")
    seeded.alias(LOCAL_MACHINE_ID, "local-machine")
    seeded.alias(REMOTE_MACHINE_ID, "remote-machine")
    if spec.get("other_project"):
        other = install_isolated_checkout_project(
            db, root / "other-checkout", name="synthetic-other-project", machine_id=LOCAL_MACHINE_ID
        )
        seeded.sessions["@other-project"] = seeded.alias(other.project.id, "other-project")
    for name, task_spec in dict(spec.get("tasks", {})).items():
        _seed_task(db, seeded, str(name), task_spec)
    for name, session_spec in dict(spec.get("sessions", {})).items():
        _seed_session(db, seeded, str(name), session_spec)
    return seeded
