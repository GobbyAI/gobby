"""Exporter for the agents messaging vector family.

Each case runs on its own migrated test-hub schema (``vector_support.isolated_hub_database``)
under a temporary HOME, after ``vector_support.reset_process_globals``, with the wake and
mailbox clocks frozen (``vector_clock``). Generated ids are written as ordinals or seeded
aliases (``vector_support.IdNormalizer``); seeded sessions, projects, terminals and runs take
name-derived UUIDs, so every ordering the production code takes by id is stable.

The wake dispatcher is built with recording doubles for each collaborator it is handed: the
fake native runtime, the native batch sender, the web-chat registry, the SDK resumer, the
activity probe and the lease focus registry (``agents_messaging_wakes``). Node terminals
answer through ``node_double.NodeDouble``, whose pane reports are applied to the hub's pane
store as case inputs. Team cases run the manifest's synthetic team pipeline over a temporary
repository (``agents_messaging_teams``). Each collaborator call is logged in order
(``vector_support.CallLog``); a case's ``failure`` makes one of them raise for the whole case,
and a step's ``fail`` for that step only.

Seeds and the recorded table deltas are read and written with SQL, so the first session read
a step makes is the production code's own. Every case runs on one event loop, and each step
settles the background tasks it scheduled before its entry is recorded.

``GOBBY_CORPUS_RECORD=1`` writes the observed blocks back into the case files. A default run
replays and compares.
"""

from __future__ import annotations

import asyncio
import contextlib
import copy
import dataclasses
import json
import logging
import os
import tempfile
import uuid
from collections.abc import Awaitable, Callable, Iterator, Mapping
from datetime import datetime, timedelta
from pathlib import Path
from typing import Any

from gobby.hub.remote_pane import remote_pane_store
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.inter_session_messages import InterSessionMessageManager
from gobby.storage.sessions import SessionManager, system_session_id
from gobby.utils.machine_id import require_machine_id
from tests.contracts.node_double import NodeDouble
from tests.contracts.vector_clock import FrozenClock, frozen_clock
from tests.contracts.vector_support import (
    CallLog,
    IdNormalizer,
    InjectedFailure,
    isolated_hub_database,
    reset_process_globals,
)
from tests.fixtures.postgres import (
    TEST_USER_EMAIL,
    TEST_USER_ID,
    TEST_USER_NAME,
    TEST_USER_PASSWORD_HASH,
)

RECORD_ENV = "GOBBY_CORPUS_RECORD"
SCHEMA_LABEL = "agentsmessaging"
HOME_TOKEN = "@home@"
DEFAULT_PROJECT = "synthetic-project"
SYSTEM_SENDER = "system"
# Name-derived ids: a seeded row's UUID depends only on its kind and case name.
_ID_NAMESPACE = uuid.UUID("6f1b8e2c-5d4a-4c3b-9e7f-0a1b2c3d4e5f")
_SEED_EPOCH = timedelta(minutes=30)
_UTC_NOW_MODULES = (
    "gobby.events.wake",
    "gobby.events.wake_batch",
    "gobby.events.wake_sdk",
    "gobby.runner_init.orchestration",
    "gobby.storage.inter_session_messages",
    "gobby.storage.attention",
    "gobby.storage.sessions._constants",
    "gobby.storage.sessions._crud",
    "gobby.storage.sessions._field_update",
    "gobby.storage.sessions._bulk_update",
    "gobby.mcp_proxy.tools.agent_messaging",
)
_SLEEP_MODULES = ("gobby.terminals.write_coordinator",)
_MONOTONIC_MODULES = ("gobby.sessions.mailbox_delivery", "gobby.storage.attention")
_LOGGERS = (
    "gobby.sessions.mailbox",
    "gobby.sessions.mailbox_delivery",
    "gobby.sessions.daemon_notices",
    "gobby.events.wake",
    "gobby.events.wake_batch",
    "gobby.events.wake_recovery",
    "gobby.events.wake_web_chat",
    "gobby.events.wake_sdk",
    "gobby.mcp_proxy.tools.agent_messaging",
    "gobby.mcp_proxy.tools.sessions._terminal_send_keys_gate",
    "gobby.runner_init.orchestration",
    "gobby.agents.team_lifecycle",
)
SEED_OPS = frozenset(
    {
        "seed_session",
        "set_session_status",
        "seed_terminal",
        "seed_agent_run",
        "seed_message",
        "mark_read",
        "set_variable",
        "report_composer",
        "report_pane",
        "set_focus",
        "set_foreground",
        "advance_clock",
        "start_team_execution",
        "close_task",
    }
)
# Table snapshots each step diffs: (table, key column, selected columns, JSON columns).
_TABLES: tuple[tuple[str, str, str, tuple[str, ...]], ...] = (
    (
        "inter_session_messages",
        "id",
        "id, from_session, to_session, content, priority, message_type, metadata_json, "
        "sent_at, delivered_at",
        ("metadata_json",),
    ),
    ("session_variables", "session_id", "session_id, variables::text AS variables", ("variables",)),
    ("agent_runs", "id", "id, status, result", ()),
    (
        "attention_states",
        "entry_id",
        "entry_id, session_id, attention_id, state, reason, kind, fingerprint, "
        "payload::text AS payload",
        ("payload",),
    ),
    ("pipeline_executions", "id", "id, pipeline_name, status", ()),
    ("step_executions", "id", "id, execution_id, step_id, status, output_json", ("output_json",)),
)
# Sort keys for each table's delta rows, so random row ids never order a recording.
_ROW_ORDER: dict[str, tuple[str, ...]] = {
    "inter_session_messages": ("to_session", "sent_at", "content"),
    "step_executions": ("execution_id", "step_id"),
}


class _Logs(logging.Handler):
    """Log lines of the mailbox, the wake path and the team tools, in order."""

    def __init__(self) -> None:
        super().__init__(level=logging.DEBUG)
        self.lines: list[list[str]] = []

    def emit(self, record: logging.LogRecord) -> None:
        self.lines.append([record.levelname, record.getMessage()])


@contextlib.contextmanager
def _captured_logs() -> Iterator[_Logs]:
    handler = _Logs()
    loggers = [logging.getLogger(name) for name in _LOGGERS]
    levels = [logger.level for logger in loggers]
    for logger in loggers:
        logger.addHandler(handler)
        logger.setLevel(logging.DEBUG)
    try:
        yield handler
    finally:
        for logger, level in zip(loggers, levels, strict=True):
            logger.removeHandler(handler)
            logger.setLevel(level)


@contextlib.contextmanager
def _environment(home: Path) -> Iterator[None]:
    names = ("HOME", "GOBBY_LOGGING_DIR")
    saved = {name: os.environ.get(name) for name in names}
    os.environ["HOME"] = str(home)
    os.environ["GOBBY_LOGGING_DIR"] = str(home / "logs")
    try:
        yield
    finally:
        for name, value in saved.items():
            if value is None:
                os.environ.pop(name, None)
            else:
                os.environ[name] = value


@contextlib.contextmanager
def _pane_store() -> Iterator[None]:
    remote_pane_store.cache_clear()
    try:
        yield
    finally:
        remote_pane_store.cache_clear()


@dataclasses.dataclass
class World:
    """One case's database, clock, doubles, seeded names and the objects under test."""

    case: dict[str, Any]
    db: PostgresHubDatabase
    clock: FrozenClock
    home: Path
    log: CallLog
    logs: _Logs
    normalizer: IdNormalizer
    node: NodeDouble
    machine_id: str
    sessions: SessionManager
    messages: InterSessionMessageManager
    projects: dict[str, str] = dataclasses.field(default_factory=dict)
    session_ids: dict[str, str] = dataclasses.field(default_factory=dict)
    run_ids: dict[str, str] = dataclasses.field(default_factory=dict)
    message_ids: dict[str, str] = dataclasses.field(default_factory=dict)
    armed: set[tuple[str, str]] = dataclasses.field(default_factory=set)
    step: Mapping[str, Any] = dataclasses.field(default_factory=dict)
    services: dict[str, Any] = dataclasses.field(default_factory=dict)
    seeded: int = 0

    def call(
        self,
        collaborator: str,
        method: str,
        args: tuple[Any, ...] = (),
        kwargs: Mapping[str, Any] | None = None,
    ) -> None:
        """Log one collaborator call; raise ``InjectedFailure`` when it is armed."""
        if (collaborator, method) in self.armed:
            self.log.record(collaborator, method, args, kwargs, outcome="failed")
            raise InjectedFailure(f"injected {collaborator}.{method} failure")
        self.log.record(collaborator, method, args, kwargs)

    def name_id(self, kind: str, name: str) -> str:
        """The name-derived UUID of a seeded row, aliased to its name in recordings."""
        value = str(uuid.uuid5(_ID_NAMESPACE, f"{kind}:{name}"))
        self.normalizer.alias(value, name)
        return value

    def alias(self, value: str, name: str) -> str:
        self.normalizer.alias(value, name)
        return value

    def project(self, name: str | None) -> str:
        name = name or DEFAULT_PROJECT
        if name not in self.projects:
            project_id = self.name_id("project", name)
            self.db.execute("INSERT INTO projects (id, name) VALUES (%s, %s)", (project_id, name))
            self.projects[name] = project_id
        return self.projects[name]

    def session(self, name: str | None) -> str:
        """The id of a seeded session, the case session for ``None``, or the system session."""
        if name is None:
            return self.session_ids[str(self.case["session"]["external_id"])]
        if name == SYSTEM_SENDER:
            return system_session_id()
        if name not in self.session_ids:
            # An unseeded name is a session the hub has no row for.
            return self.name_id("session", name)
        return self.session_ids[name]

    def seed_instant(self) -> datetime:
        """A distinct creation instant per seeded row, earlier than the case's clock."""
        self.seeded += 1
        return self.clock.start - _SEED_EPOCH + timedelta(seconds=self.seeded)


def _seed_base(world: World) -> None:
    world.db.execute(
        "INSERT INTO users (id, email, name, password_hash) VALUES (%s, %s, %s, %s)",
        (TEST_USER_ID, TEST_USER_EMAIL, TEST_USER_NAME, TEST_USER_PASSWORD_HASH),
    )
    world.db.execute(
        "INSERT INTO machines (id, owner_user_id) VALUES (%s, %s)",
        (world.machine_id, TEST_USER_ID),
    )


def seed_session(world: World, spec: Mapping[str, Any]) -> str:
    name = str(spec["external_id"])
    session_id = world.name_id("session", name)
    parent = spec.get("parent")
    instant = world.seed_instant()
    world.db.execute(
        """
        INSERT INTO sessions (
            id, external_id, machine_id, source, project_id, status, session_type,
            agent_depth, parent_session_id, transcript_processed, created_at, updated_at,
            last_activity
        )
        VALUES (%s, %s, %s, %s, %s, %s, %s, %s, %s, TRUE, %s, %s, %s)
        """,
        (
            session_id,
            name,
            world.machine_id,
            spec.get("source", "codex"),
            world.project(spec.get("project")),
            spec.get("status", "idle"),
            spec.get("session_type", "terminal"),
            int(spec.get("agent_depth", 0)),
            world.session(parent) if parent is not None else None,
            instant,
            instant,
            instant,
        ),
    )
    world.session_ids[name] = session_id
    return session_id


def _seed_agent_run(world: World, step: Mapping[str, Any]) -> None:
    run_id = world.name_id("run", str(step["run_id"]))
    child = world.session(step.get("child"))
    instant = world.seed_instant()
    world.db.execute(
        """
        INSERT INTO agent_runs (
            id, machine_id, parent_session_id, child_session_id, provider, prompt, status,
            agent_name, created_at, updated_at
        )
        VALUES (%s, %s, %s, %s, 'codex', 'synthetic prompt', %s, %s, %s, %s)
        """,
        (
            run_id,
            world.machine_id,
            world.session(step.get("parent")),
            child,
            step.get("status", "running"),
            step.get("definition"),
            instant,
            instant,
        ),
    )
    world.db.execute("UPDATE sessions SET agent_run_id = %s WHERE id = %s", (run_id, child))
    world.run_ids[str(step["run_id"])] = run_id


def _seed_message(world: World, step: Mapping[str, Any]) -> None:
    metadata: dict[str, Any] = {"wake_requested": bool(step.get("wake_requested", True))}
    if step.get("broadcast"):
        metadata["broadcast_id"] = world.name_id("broadcast", str(step["broadcast"]))
        metadata["broadcast"] = {"target": "project", "target_id": None, "selector": {}}
    message = world.messages.create_message(
        from_session=world.session(step.get("from")),
        to_session=world.session(step.get("to")),
        content=str(step.get("content", "synthetic message")),
        priority="normal",
        message_type="message",
        metadata_json=json.dumps(metadata, sort_keys=True),
    )
    if "name" in step:
        world.message_ids[str(step["name"])] = world.alias(message.id, str(step["name"]))


def _mark_read(world: World, step: Mapping[str, Any]) -> None:
    world.db.execute(
        "UPDATE inter_session_messages SET delivered_at = %s "
        "WHERE to_session = %s AND delivered_at IS NULL",
        (world.clock.now(), world.session(step.get("session"))),
    )


def _set_variable(world: World, step: Mapping[str, Any]) -> None:
    world.db.execute(
        """
        INSERT INTO session_variables (session_id, variables) VALUES (%s, %s::jsonb)
        ON CONFLICT (session_id) DO UPDATE
            SET variables = session_variables.variables || EXCLUDED.variables
        """,
        (world.session(step.get("session")), json.dumps({step["name"]: step["value"]})),
    )


def _run_seed(world: World, step: Mapping[str, Any]) -> None:
    from tests.contracts import agents_messaging_teams, agents_messaging_wakes

    op = step["op"]
    if op == "seed_session":
        seed_session(world, step)
    elif op == "set_session_status":
        world.db.execute(
            "UPDATE sessions SET status = %s WHERE id = %s",
            (step["status"], world.session(step.get("session"))),
        )
    elif op == "seed_agent_run":
        _seed_agent_run(world, step)
    elif op == "seed_message":
        _seed_message(world, step)
    elif op == "mark_read":
        _mark_read(world, step)
    elif op == "set_variable":
        _set_variable(world, step)
    elif op == "advance_clock":
        world.clock.advance(float(step["seconds"]))
    elif op in {"start_team_execution", "close_task"}:
        agents_messaging_teams.run_seed(world, step)
    else:
        agents_messaging_wakes.run_seed(world, step)


def _jsonable(value: Any) -> Any:
    if hasattr(value, "to_dict") and callable(value.to_dict):
        return _jsonable(value.to_dict())
    if dataclasses.is_dataclass(value) and not isinstance(value, type):
        return _jsonable(dataclasses.asdict(value))
    if isinstance(value, datetime):
        return value.isoformat()
    if isinstance(value, Mapping):
        return {str(key): _jsonable(item) for key, item in value.items()}
    if isinstance(value, list | tuple):
        return [_jsonable(item) for item in value]
    if isinstance(value, set | frozenset):
        return sorted(_jsonable(item) for item in value)
    if isinstance(value, uuid.UUID):
        return str(value)
    return value


def _decode(value: Any) -> Any:
    if isinstance(value, str):
        try:
            return json.loads(value)
        except json.JSONDecodeError:
            return value
    return value


def _snapshot(db: PostgresHubDatabase) -> dict[str, dict[str, dict[str, Any]]]:
    tables: dict[str, dict[str, dict[str, Any]]] = {}
    for table, key, columns, json_columns in _TABLES:
        rows = db.fetchall(f"SELECT {columns} FROM {table}")  # nosec B608 # fixed table list
        tables[table] = {
            str(row[key]): {
                column: _decode(item) if column in json_columns else _jsonable(item)
                for column, item in row.items()
            }
            for row in rows
        }
    return tables


def _delta(
    before: Mapping[str, Mapping[str, Any]], after: Mapping[str, Mapping[str, Any]]
) -> dict[str, list[dict[str, Any]]]:
    changes: dict[str, list[dict[str, Any]]] = {}
    for table, rows in after.items():
        old = before.get(table, {})
        changed = [dict(row) for key, row in rows.items() if old.get(key) != row]
        if not changed:
            continue
        order = _ROW_ORDER.get(table)
        changed.sort(
            key=lambda row: [str(row.get(column)) for column in order or (next(iter(row)),)]
        )
        changes[table] = changed
    return changes


async def _settle(world: World) -> None:
    """Let each task a step scheduled run to its end."""
    for _ in range(3):
        await asyncio.sleep(0)
    pending = [task for task in world.services.get("background", lambda: [])() if not task.done()]
    while pending:
        await asyncio.gather(*pending, return_exceptions=True)
        for _ in range(3):
            await asyncio.sleep(0)
        pending = [
            task for task in world.services.get("background", lambda: [])() if not task.done()
        ]


async def _method_entry(
    world: World, step: Mapping[str, Any], call: Callable[[], Awaitable[Any]]
) -> dict[str, Any]:
    calls_before = len(world.log.entries())
    logs_before = len(world.logs.lines)
    before = _snapshot(world.db)
    fail = step.get("fail")
    armed = (str(fail["collaborator"]), str(fail["method"])) if isinstance(fail, Mapping) else None
    if armed is not None:
        world.armed.add(armed)
    entry: dict[str, Any] = {"op": step["op"]}
    world.step = step
    try:
        entry["result"] = _jsonable(await call())
    except Exception as error:
        entry["raised"] = {"type": type(error).__name__, "message": str(error)}
    finally:
        if armed is not None:
            world.armed.discard(armed)
    await _settle(world)
    entry["calls"] = world.log.entries()[calls_before:]
    entry["db"] = _delta(before, _snapshot(world.db))
    entry["logs"] = world.logs.lines[logs_before:]
    return entry


async def _run_step(world: World, step: Mapping[str, Any]) -> dict[str, Any]:
    from tests.contracts import agents_messaging_teams, agents_messaging_wakes

    if step["op"] in SEED_OPS:
        _run_seed(world, step)
        return {"op": step["op"]}
    if world.case["kind"] == "team":
        handler = agents_messaging_teams.call_step
    else:
        handler = agents_messaging_wakes.call_step
    return await _method_entry(world, step, lambda: handler(world, step))


async def _run_case(world: World) -> dict[str, Any]:
    from tests.contracts import agents_messaging_wakes

    async with agents_messaging_wakes.wired(world):
        steps = [await _run_step(world, step) for step in world.case["steps"]]
    expect: dict[str, Any] = {"steps": steps}
    if world.case["kind"] == "node":
        expect["frames"] = world.node.frame_log()
    return expect


def _build_world(
    case: dict[str, Any], db: PostgresHubDatabase, clock: FrozenClock, home: Path, logs: _Logs
) -> World:
    normalizer = IdNormalizer()
    machine_id = require_machine_id()
    normalizer.alias(machine_id, "local-machine")
    normalizer.alias(TEST_USER_ID, "user")
    normalizer.alias(system_session_id(), "system-session")
    world = World(
        case=case,
        db=db,
        clock=clock,
        home=home,
        log=CallLog(),
        logs=logs,
        normalizer=normalizer,
        node=NodeDouble(),
        machine_id=machine_id,
        sessions=SessionManager(db),
        messages=InterSessionMessageManager(db),
    )
    failure = case.get("failure")
    if isinstance(failure, Mapping):
        world.armed.add((str(failure["collaborator"]), str(failure["method"])))
    _seed_base(world)
    if isinstance(case.get("session"), Mapping):
        seed_session(world, case["session"])
    return world


def _normalized(world: World, expect: dict[str, Any]) -> dict[str, Any]:
    text = json.dumps(world.normalizer.normalize(expect), ensure_ascii=False)
    for home in sorted({str(world.home), os.path.realpath(world.home)}, key=len, reverse=True):
        text = text.replace(home, HOME_TOKEN)
    normalized: dict[str, Any] = json.loads(text)
    return normalized


def replay_case(case: dict[str, Any]) -> dict[str, Any]:
    """Run one case's steps and return the observed ``expect`` block."""
    with contextlib.ExitStack() as stack:
        db = stack.enter_context(isolated_hub_database(SCHEMA_LABEL))
        home = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="synthetic-home-")))
        stack.enter_context(_environment(home))
        reset_process_globals()
        stack.enter_context(_pane_store())
        clock = stack.enter_context(
            frozen_clock(
                utc_now_modules=_UTC_NOW_MODULES,
                sleep_modules=_SLEEP_MODULES,
                monotonic_modules=_MONOTONIC_MODULES,
            )
        )
        logs = stack.enter_context(_captured_logs())
        world = _build_world(case, db, clock, home, logs)
        stack.enter_context(world.node.installed())
        expect = asyncio.run(_run_case(world))
        return _normalized(world, expect)


def record_corpus(corpus_dir: Path, writer: Callable[[Path, dict[str, Any]], None]) -> None:
    """Write each case file's observed ``expect`` blocks through ``writer`` in record mode."""
    if os.environ.get(RECORD_ENV) != "1":
        return
    from tests.contracts.agents_messaging_corpus import load_corpus

    load_corpus(corpus_dir)
    for path in sorted((corpus_dir / "cases").glob("*.json")):
        document = json.loads(path.read_text())
        for case in document["cases"]:
            case.pop("expect", None)
            case["expect"] = replay_case(copy.deepcopy(case))
        writer(path, document)
