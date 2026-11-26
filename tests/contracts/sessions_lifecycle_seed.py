"""Seed rows and read back state for the sessions lifecycle corpus's database cases.

A case declares its rows by name; ``seed_world`` inserts them into an isolated test-hub
schema with ages relative to the database clock (``now()`` minus the declared minutes), so a
threshold comparison never sits on a boundary. ``world_state`` reads back what the
operation left: each seeded session's status (or ``absent``) and the remaining rows of the
other seeded tables, by name. Session, project and machine ids are aliased by name for the
id normalizer, so a recorded answer carries ``@<name>@`` in place of a UUID.

Session rows: ``name`` (also the external id) plus optional ``status``, ``source``,
``session_type``, ``machine`` (``local`` or ``remote``), ``message_count``, ``seq_num``,
``model``, ``context_window``, ``context_used_tokens``, ``transcript_processed``,
``transcript_processing_failure_count``, ``transcript_path`` (relative to the case home),
``terminal_context`` and the ages ``created_minutes_ago``, ``updated_minutes_ago`` and
``last_activity_minutes_ago``. ``parent`` names another seeded session; parents are linked
after every row exists, so a seeded parent cycle is possible. In ``terminal_context``,
``gobby_terminal`` names a seeded terminal and ``parent_pid`` is a synthetic pid above any
host's largest pid; the seed refuses any other value, so no row can name a real process.

A case's ``processes`` (``pid`` and ``create_time``, optional ``name``, ``cmdline``,
``environ`` and ``tty``) are the live synthetic processes the recorded-process and
foreground-ownership probes and terminal binding see while the case runs
(``synthetic_process_table``): a row whose ``parent_create_time`` differs from its process's
``create_time`` is a live pid with a mismatching identity, and a declared process holds its
own terminal's foreground. Any other pid answers as no such process, and no real process is
ever inspected.
"""

from __future__ import annotations

import contextlib
import importlib
import json
import sys
import uuid
from collections.abc import Iterator, Mapping, Sequence
from dataclasses import dataclass, field, replace
from datetime import timedelta
from pathlib import Path
from types import ModuleType, SimpleNamespace
from typing import Any
from unittest import mock

import psutil

import gobby.terminal_ownership as terminal_ownership
from gobby.sessions.operator_claim_hold import (
    OPERATOR_CLAIM_HOLD_VARIABLE,
    operator_claim_hold_payload,
)
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.terminal_locators import native_locator_key
from tests.contracts.vector_clock import FIXED_INSTANT
from tests.contracts.vector_support import IdNormalizer

LOCAL_MACHINE_ID = "5e55a11f-0000-4000-8000-00000000000a"
REMOTE_MACHINE_ID = "5e55a11f-0000-4000-8000-00000000000b"
MACHINES = {"local": LOCAL_MACHINE_ID, "remote": REMOTE_MACHINE_ID}
MACHINE_ALIASES = {
    LOCAL_MACHINE_ID: "synthetic-local-machine",
    REMOTE_MACHINE_ID: "synthetic-remote-machine",
}
OWNER_USER_ID = "5e55a11f-0000-4000-8000-00000000000c"
PROJECT_NAME = "synthetic-project"
STEP_AGENT_NAME = "synthetic-step-agent"
INTERACTION_KIND = "synthetic-interaction"
# The largest pid any supported host can allocate; every seeded pid is above it.
HOST_PID_CEILING = 4_194_304
# A pid no seeded process identity can vouch for: no process answers for it.
THREAD_HOST_PID = 4_194_305
# The host epoch an attachable seeded terminal records.
HOST_EPOCH = "synthetic-epoch"

_SESSION_COLUMNS = (
    "status",
    "source",
    "session_type",
    "message_count",
    "seq_num",
    "model",
    "context_window",
    "context_used_tokens",
    "transcript_processed",
    "transcript_processing_failure_count",
)


# Seeded tables whose remaining rows ``world_state`` reports.
_STATE_TABLES = (
    "session_variables",
    "pending_interactions",
    "step_instances",
    "startup_marks",
    "thread_hosts",
)


@dataclass
class World:
    """One case's seeded database rows, addressable by name."""

    db: HubDatabase
    home: Path
    project_id: str
    sessions: dict[str, str] = field(default_factory=dict)
    terminals: dict[str, str] = field(default_factory=dict)
    instances: dict[str, str] = field(default_factory=dict)
    interactions: dict[str, str] = field(default_factory=dict)
    seeded: set[str] = field(default_factory=set)
    normalizer: IdNormalizer = field(default_factory=IdNormalizer)

    def session_name(self, session_id: object) -> str:
        """The seeded name of ``session_id``, or the id itself when it was not seeded."""
        names = {value: name for name, value in self.sessions.items()}
        return names.get(str(session_id), str(session_id))


def _ago(minutes: Any) -> int:
    return int(minutes) if minutes is not None else 0


def _terminal_context(world: World, raw: Mapping[str, Any] | None) -> str | None:
    if raw is None:
        return None
    context = dict(raw)
    terminal = context.pop("gobby_terminal", None)
    if terminal is not None:
        context["gobby_terminal_id"] = world.terminals[str(terminal)]
    if "parent_pid" in context:
        synthetic_pid(context["parent_pid"])
    return json.dumps(context)


def synthetic_pid(value: object) -> int:
    """``value`` as a seeded pid; anything a host could allocate is refused."""
    if isinstance(value, bool) or not isinstance(value, int) or value <= HOST_PID_CEILING:
        raise ValueError(f"seeded pid {value!r} is not a synthetic pid above {HOST_PID_CEILING}")
    return value


@dataclass
class _SyntheticProcess:
    """A declared process: every attribute the probes and terminal binding read of one."""

    pid: int
    started: float
    process_name: str = ""
    arguments: tuple[str, ...] = ()
    environment: Mapping[str, str] = field(default_factory=dict)
    tty: str | None = None

    def create_time(self) -> float:
        return self.started

    def parents(self) -> list[Any]:
        return []

    def name(self) -> str:
        return self.process_name

    def cmdline(self) -> list[str]:
        return list(self.arguments)

    def environ(self) -> dict[str, str]:
        return dict(self.environment)

    def terminal(self) -> str | None:
        return self.tty


def _declared_process(entry: Mapping[str, Any]) -> _SyntheticProcess:
    return _SyntheticProcess(
        synthetic_pid(entry["pid"]),
        float(entry["create_time"]),
        str(entry.get("name", "")),
        tuple(str(argument) for argument in entry.get("cmdline", [])),
        {str(key): str(value) for key, value in entry.get("environ", {}).items()},
        entry.get("tty"),
    )


# The modules that bind the foreground-ownership probes by name, imported before the probes are
# replaced so that no module first binds a replacement that outlives the case.
_PROBE_BINDERS = (
    "gobby.sessions.liveness_monitor",
    "gobby.mcp_proxy.tools.sessions._terminal_handoff_delivery",
)
# The modules that call ``psutil.Process`` through their own ``psutil`` name: the ownership
# probes, and terminal binding, which also reads the probes as ``terminal_ownership``
# attributes and so needs no rebinding of them.
_PSUTIL_READERS = ("gobby.terminal_ownership", "gobby.sessions.terminal_binding")


def _bindings(original: object) -> list[tuple[ModuleType, str]]:
    """Every loaded ``gobby`` module attribute bound to ``original``."""
    return [
        (module, name)
        for module_name, module in list(sys.modules.items())
        if module_name.startswith("gobby") and isinstance(module, ModuleType)
        for name, value in list(vars(module).items())
        if value is original
    ]


@contextlib.contextmanager
def synthetic_process_table(case: Mapping[str, Any]) -> Iterator[None]:
    """Answer the process probes and terminal binding from ``processes`` only.

    The ``psutil`` name of the recorded-process probe and of terminal binding is replaced by a
    view whose ``Process`` serves each declared synthetic process and raises ``NoSuchProcess``
    for every other pid. A declared process answers its optional ``name``, ``cmdline``,
    ``environ`` and ``tty`` (default empty, so terminal binding finds no seat it can verify).
    The ``ps`` foreground-group query is replaced in every loaded module that binds it. The
    foreground-ownership probe and the seat-left check bind ``psutil.Process``, ``os.getpgid``
    and that query as defaults, and callers pass them explicitly, so each is replaced in every
    loaded module that binds it by one that ignores the factories it is given. There a
    declared process is the foreground group of its own terminal (its group is its pid), and
    every other pid is no such process, so a replay never inspects a real process or runs
    ``ps``.
    """
    table = {
        declared.pid: declared
        for declared in (_declared_process(entry) for entry in case.get("processes", []))
    }

    def process(pid: int) -> _SyntheticProcess:
        if pid not in table:
            raise psutil.NoSuchProcess(pid)
        # A fresh object per call, as ``psutil.Process`` returns: callers may normalize ``pid``.
        return replace(table[pid])

    def process_group(pid: int) -> int:
        if pid not in table:
            raise ProcessLookupError(pid)
        return pid

    probe = terminal_ownership.inspect_foreground_ownership
    seat_left = terminal_ownership.recorded_seat_left
    foreground_group = terminal_ownership.foreground_process_group

    def synthetic_inspect(
        session: object, **_factories: object
    ) -> terminal_ownership.ForegroundOwnershipInspection:
        return probe(
            session,
            process_factory=process,
            process_group_factory=process_group,
            foreground_group_factory=process_group,
        )

    def synthetic_seat_left(session: object, **_inspect: object) -> bool:
        return seat_left(session, inspect=synthetic_inspect)

    view = SimpleNamespace(
        Process=process,
        Error=psutil.Error,
        NoSuchProcess=psutil.NoSuchProcess,
        ZombieProcess=psutil.ZombieProcess,
        AccessDenied=psutil.AccessDenied,
    )
    readers = [importlib.import_module(reader) for reader in _PSUTIL_READERS]
    for binder in _PROBE_BINDERS:
        importlib.import_module(binder)
    with contextlib.ExitStack() as stack:
        for reader in readers:
            stack.enter_context(mock.patch.object(reader, "psutil", view))
        for original, replacement in (
            (probe, synthetic_inspect),
            (seat_left, synthetic_seat_left),
            (foreground_group, process_group),
        ):
            for module, name in _bindings(original):
                stack.enter_context(mock.patch.object(module, name, replacement))
        yield


def _insert_session(world: World, row: Mapping[str, Any]) -> None:
    name = str(row["name"])
    session_id = str(uuid.uuid4())
    world.sessions[name] = session_id
    world.normalizer.alias(session_id, name)
    columns = ["id", "external_id", "machine_id", "project_id"]
    values: list[Any] = [
        session_id,
        name,
        MACHINES[str(row.get("machine", "local"))],
        world.project_id,
    ]
    defaults = {"status": "active", "source": "claude", "session_type": "terminal"}
    for column in _SESSION_COLUMNS:
        if column in row or column in defaults:
            columns.append(column)
            values.append(row.get(column, defaults.get(column)))
    if "transcript_path" in row:
        columns.append("transcript_path")
        values.append(str(world.home / str(row["transcript_path"])))
    if "terminal_context" in row:
        columns.append("terminal_context")
        values.append(_terminal_context(world, row["terminal_context"]))
    placeholders = ["%s"] * len(values)
    for column, key in (
        ("created_at", "created_minutes_ago"),
        ("updated_at", "updated_minutes_ago"),
        ("last_activity", "last_activity_minutes_ago"),
    ):
        columns.append(column)
        placeholders.append("now() - make_interval(mins => %s)")
        values.append(_ago(row.get(key)))
    world.db.execute(
        f"INSERT INTO sessions ({', '.join(columns)}) VALUES ({', '.join(placeholders)})",
        tuple(values),
    )


def _insert_terminal(world: World, row: Mapping[str, Any]) -> None:
    terminal_id = str(uuid.uuid4())
    world.terminals[str(row["name"])] = terminal_id
    world.normalizer.alias(terminal_id, str(row["name"]))
    state = str(row.get("state", "exited"))
    # An attachable native row records its host locator and epoch.
    attachable = state in ("live", "orphaned")
    world.db.execute(
        "INSERT INTO terminals (id, backend, ownership, state, machine_id, project_id, "
        "spawn_key, locator, locator_key, host_epoch) "
        "VALUES (%s, 'native', 'gobby', %s, %s, %s, %s, %s::jsonb, %s, %s)",
        (
            terminal_id,
            state,
            MACHINES[str(row.get("machine", "local"))],
            world.project_id,
            str(row["name"]),
            json.dumps({"host_terminal_id": str(row["name"])}) if attachable else None,
            native_locator_key(HOST_EPOCH, str(row["name"])) if attachable else None,
            HOST_EPOCH if attachable else None,
        ),
    )


def _bind_terminals(world: World, rows: Sequence[Mapping[str, Any]]) -> None:
    for row in rows:
        if row.get("session") is not None:
            world.db.execute(
                "UPDATE terminals SET session_id = %s WHERE id = %s",
                (world.sessions[str(row["session"])], world.terminals[str(row["name"])]),
            )


def _insert_variables(world: World, row: Mapping[str, Any]) -> None:
    variables = dict(row.get("variables", {}))
    hold = row.get("operator_hold")
    if hold is not None:
        placed = FIXED_INSTANT - timedelta(minutes=int(hold["placed_minutes_before_clock"]))
        variables[OPERATOR_CLAIM_HOLD_VARIABLE] = operator_claim_hold_payload(
            world.sessions[str(hold["actor"])], str(hold["reason"]), placed
        )
    world.db.execute(
        "INSERT INTO session_variables (session_id, variables) VALUES (%s, %s::jsonb)",
        (world.sessions[str(row["session"])], json.dumps(variables)),
    )


def _insert_interaction(world: World, row: Mapping[str, Any]) -> None:
    interaction_id = str(uuid.uuid4())
    world.interactions[str(row["name"])] = interaction_id
    world.db.execute(
        "INSERT INTO pending_interactions (id, session_id, kind, provider, payload_json, status) "
        "VALUES (%s, %s, %s, 'claude', '{}'::jsonb, %s)",
        (
            interaction_id,
            world.sessions[str(row["session"])],
            INTERACTION_KIND,
            str(row.get("status", "pending")),
        ),
    )


def _insert_instance(world: World, row: Mapping[str, Any]) -> None:
    instance_id = str(uuid.uuid4())
    world.instances[str(row["name"])] = instance_id
    world.db.execute(
        "INSERT INTO agent_step_instances (id, session_id, agent_name, snapshot_json) "
        "VALUES (%s, %s, %s, '{}'::jsonb)",
        (instance_id, world.sessions[str(row["session"])], STEP_AGENT_NAME),
    )


def _insert_startup_mark(world: World, row: Mapping[str, Any]) -> None:
    world.db.execute(
        "INSERT INTO session_startup_marks (machine_id, source, external_id, created_at) "
        "VALUES (%s, 'codex', %s, clock_timestamp() - make_interval(mins => %s))",
        (LOCAL_MACHINE_ID, str(row["external_id"]), _ago(row.get("age_minutes"))),
    )


def _insert_thread_host(world: World, row: Mapping[str, Any]) -> None:
    world.db.execute(
        "INSERT INTO codex_thread_hosts (machine_id, external_id, host_pid, host_create_time, "
        "seen_at) VALUES (%s, %s, %s, 1.0, clock_timestamp() - make_interval(mins => %s))",
        (
            LOCAL_MACHINE_ID,
            str(row["external_id"]),
            THREAD_HOST_PID,
            _ago(row.get("age_minutes")),
        ),
    )


def seed_world(db: HubDatabase, home: Path, case: Mapping[str, Any]) -> World:
    """Insert the case's project and named rows; return the seeded world."""
    db.execute(
        "INSERT INTO users (id, email, name, password_hash) VALUES (%s, %s, %s, %s)",
        (OWNER_USER_ID, "synthetic-owner@example.invalid", "synthetic-owner", "synthetic-hash"),
    )
    for machine_id in MACHINES.values():
        db.execute(
            "INSERT INTO machines (id, owner_user_id) VALUES (%s, %s)",
            (machine_id, OWNER_USER_ID),
        )
    project_id = str(uuid.uuid4())
    db.execute("INSERT INTO projects (id, name) VALUES (%s, %s)", (project_id, PROJECT_NAME))
    world = World(db=db, home=home, project_id=project_id)
    world.normalizer.alias(project_id, PROJECT_NAME)
    for machine_id, alias in MACHINE_ALIASES.items():
        world.normalizer.alias(machine_id, alias)
    terminals = case.get("terminals", [])
    for row in terminals:
        _insert_terminal(world, row)
    for row in case.get("sessions", []):
        _insert_session(world, row)
    for row in case.get("sessions", []):
        if row.get("parent") is not None:
            world.db.execute(
                "UPDATE sessions SET parent_session_id = %s WHERE id = %s",
                (world.sessions[str(row["parent"])], world.sessions[str(row["name"])]),
            )
    _bind_terminals(world, terminals)
    world.seeded = {table for table in _STATE_TABLES if case.get(table)}
    for row in case.get("session_variables", []):
        _insert_variables(world, row)
    for row in case.get("pending_interactions", []):
        _insert_interaction(world, row)
    for row in case.get("step_instances", []):
        _insert_instance(world, row)
    for row in case.get("startup_marks", []):
        _insert_startup_mark(world, row)
    for row in case.get("thread_hosts", []):
        _insert_thread_host(world, row)
    return world


def _remaining(world: World, table: str, column: str, names: Mapping[str, str]) -> list[str]:
    rows = world.db.fetchall(f"SELECT {column} AS id FROM {table}")  # nosec B608
    present = {str(row["id"]) for row in rows}
    return sorted(name for name, value in names.items() if value in present)


def world_state(world: World) -> dict[str, Any]:
    """What the operation left in every table the case seeded."""
    rows = world.db.fetchall("SELECT id, status FROM sessions")
    statuses = {str(row["id"]): str(row["status"]) for row in rows}
    state: dict[str, Any] = {
        "sessions": {
            name: statuses.get(session_id, "absent")
            for name, session_id in sorted(world.sessions.items())
        }
    }
    if "pending_interactions" in world.seeded:
        interaction_rows = world.db.fetchall("SELECT id, status FROM pending_interactions")
        by_id = {str(row["id"]): str(row["status"]) for row in interaction_rows}
        state["pending_interactions"] = {
            name: by_id.get(value, "absent") for name, value in sorted(world.interactions.items())
        }
    if "session_variables" in world.seeded:
        variable_rows = world.db.fetchall("SELECT session_id FROM session_variables")
        held = {str(row["session_id"]) for row in variable_rows}
        state["session_variables"] = sorted(
            name for name, value in world.sessions.items() if value in held
        )
    if "step_instances" in world.seeded:
        state["step_instances"] = _remaining(world, "agent_step_instances", "id", world.instances)
    if "startup_marks" in world.seeded:
        marks = world.db.fetchall("SELECT external_id FROM session_startup_marks")
        state["startup_marks"] = sorted(str(row["external_id"]) for row in marks)
    if "thread_hosts" in world.seeded:
        hosts = world.db.fetchall("SELECT external_id FROM codex_thread_hosts")
        state["thread_hosts"] = sorted(str(row["external_id"]) for row in hosts)
    return state
