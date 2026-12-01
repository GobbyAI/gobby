"""Exporter for the attention vectors of the turn and attention family.

A ``transition``, ``event``, ``roster`` or ``respond`` case runs on its own migrated test-hub
schema after ``vector_support.reset_process_globals``, with HOME at a fresh temporary
directory. The attention store's ``utc_now`` and its sweep gate's ``monotonic`` are frozen
(``vector_clock``); the metadata store reads the same clock through its injected clocks, and
the router's ``perf_counter`` follows the frozen monotonic clock, so the roster cache window
moves only when a case advances the clock. Database ``now()`` stays real: the frozen instant
lies before it, so a seeded row is old to the empty-row sweep unless it is seeded with the
far-future timestamp a ``future`` age names.

Every run, session, terminal and task id of a case comes from one pool of UUIDs drawn and
sorted before the case starts. The pool's sorted names take its sorted ids, and the n-th is
written as ``@id-<nn>@``, so entries the roster and the snapshot sort by id keep their order
after normalization. The case's main session is the pool name ``session``; every other name
starts with ``synthetic-``, so the main session is ``@id-00@``. Generated attention ids are
written as ``@uuid:<n>@`` ordinals.

The attention store's event and notification publishers and the metadata store's publisher
log each call in order (``vector_support.CallLog``), with the router's terminal writes, pane
captures and capability catalog reads (``turn_attention_routes``). A ``fingerprint`` case
needs no database: it runs the prompt detector's pane fingerprint on each step's text.
"""

from __future__ import annotations

import asyncio
import contextlib
import dataclasses
import functools
import json
import logging
import os
import tempfile
import uuid
from collections.abc import Callable, Iterator, Mapping
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Any

from fastapi import HTTPException

from gobby.agents.attention_metadata import AttentionMetadataStore
from gobby.agents.detection.matcher import CompiledManifest
from gobby.agents.prompt_detector import PromptDetector
from gobby.storage.attention import (
    AttentionRosterSnapshot,
    AttentionState,
    AttentionStateManager,
    AttentionTransitionResult,
    session_attention_entry_id,
)
from gobby.storage.hub.postgres import PostgresHubDatabase
from tests.contracts.turn_attention_recorder import HOME_TOKEN, _home, _Logs, _seed_base
from tests.contracts.vector_clock import FrozenClock, frozen_clock
from tests.contracts.vector_support import (
    CallLog,
    IdNormalizer,
    isolated_hub_database,
    reset_process_globals,
)
from tests.fixtures.postgres import TEST_USER_ID

SCHEMA_LABEL = "attentionvectors"
EPOCH = "synthetic-epoch"
PROVIDER = "codex"
MAIN_SESSION = "session"
# A user that owns no machine, for the respond ownership refusal.
OTHER_USER_ID = "20000000-0000-4000-8000-0000000000f2"
# A timestamp the database clock never reaches, so the empty-row sweep keeps the row.
FUTURE = datetime(2999, 1, 1, tzinfo=UTC)
OLD_AGE = timedelta(hours=2)
ATTENTION_OPS = frozenset(
    {
        "transition",
        "snapshot",
        "set_metadata",
        "clear_metadata",
        "read_roster",
        "respond",
        "pane_fingerprint",
    }
)
NAMED_SEEDS = frozenset({"seed_seat", "seed_run", "seed_terminal", "seed_task"})
_UTC_NOW_MODULES = ("gobby.storage.attention",)
_MONOTONIC_MODULES = ("gobby.storage.attention",)
_LOGGERS = ("gobby.storage.attention", "gobby.agents.attention_metadata")


class NoManifests:
    """A detection registry with no provider manifest: only numbered menus are prompts."""

    def for_provider(self, provider_id: str) -> CompiledManifest | None:
        del provider_id
        return None


def detector() -> PromptDetector:
    """The prompt detector every attention case reads panes with."""
    return PromptDetector(NoManifests(), PROVIDER)


class _Rollback(Exception):
    """Raised inside a step's outer transaction so the database rolls it back."""


@dataclasses.dataclass
class AttentionRun:
    """One attention case's database, clock, ids, call log and the stores under test."""

    case: dict[str, Any]
    db: PostgresHubDatabase
    log: CallLog
    logs: _Logs
    clock: FrozenClock
    home: Path
    normalizer: IdNormalizer
    machine_id: str
    remote_machine_id: str
    project_id: str
    ids: dict[str, str]
    manager: AttentionStateManager
    metadata: AttentionMetadataStore
    caller: str | None = None
    caller_bound: bool = False
    routes: Any = None
    node: Any = None

    @property
    def session_id(self) -> str:
        return self.ids[MAIN_SESSION]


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


def _pool(case: Mapping[str, Any], normalizer: IdNormalizer) -> dict[str, str]:
    names = {MAIN_SESSION}
    names.update(
        str(step["name"]) for step in case.get("steps", []) if step.get("op") in NAMED_SEEDS
    )
    values = sorted(str(uuid.uuid4()) for _ in names)
    for index, value in enumerate(values):
        normalizer.alias(value, f"id-{index:02d}")
    return dict(zip(sorted(names), values, strict=True))


def ref(run: AttentionRun, name: object) -> str | None:
    """The pooled id a case name stands for; ``None`` stays ``None``."""
    if name is None:
        return None
    return run.ids[str(name)]


def entry_id(run: AttentionRun, value: object) -> str:
    """The attention entry id a case's ``entry`` names."""
    text = str(value)
    if text == MAIN_SESSION:
        return session_attention_entry_id(run.session_id)
    kind, separator, name = text.partition(":")
    if separator and kind in {"run", "session"} and name in run.ids:
        return f"{kind}:{run.ids[name]}"
    return text


def _manager(run_log: CallLog, db: PostgresHubDatabase, epoch: str) -> AttentionStateManager:
    return AttentionStateManager(
        db,
        event_publisher=run_log.recorder("attention_events", "publish"),
        notification_publisher=run_log.recorder("attention_notifications", "publish"),
        epoch=epoch,
    )


def _metadata(
    run_log: CallLog, manager: AttentionStateManager, clock: FrozenClock
) -> AttentionMetadataStore:
    return AttentionMetadataStore(
        manager.ordering,
        event_publisher=run_log.recorder("metadata_events", "publish"),
        monotonic_clock=clock.monotonic,
        wall_clock=clock.now,
    )


def insert_session(run: AttentionRun, session_id: str, spec: Mapping[str, Any]) -> None:
    """Insert one sessions row with every timestamp at the frozen clock."""
    now = run.clock.now()
    context = spec.get("terminal_context")
    run.db.execute(
        """
        INSERT INTO sessions (
            id, external_id, machine_id, source, project_id, status, model, session_type,
            terminal_context, status_line, last_assistant_content, parent_session_id,
            transcript_processed, created_at, updated_at, last_activity
        )
        VALUES (%s, %s, %s, %s, %s, %s, %s, %s, %s::jsonb, %s, %s, %s, TRUE, %s, %s, %s)
        """,
        (
            session_id,
            spec["external_id"],
            run.machine_id,
            spec.get("source", PROVIDER),
            run.project_id,
            spec.get("status", "active"),
            spec.get("model"),
            spec.get("session_type", "terminal"),
            json.dumps(_terminal_context(run, context)) if context is not None else None,
            spec.get("status_line"),
            spec.get("last_message"),
            ref(run, spec.get("parent")),
            now,
            now,
            now,
        ),
    )


def _terminal_context(run: AttentionRun, context: Mapping[str, Any]) -> dict[str, Any]:
    resolved = dict(context)
    terminal = resolved.pop("terminal", None)
    if terminal is not None:
        resolved["gobby_terminal_id"] = ref(run, terminal)
    return resolved


def _age(run: AttentionRun, age: object) -> datetime:
    if age == "future":
        return FUTURE
    if age == "old":
        return run.clock.now() - OLD_AGE
    return run.clock.now()


def _seed_row(run: AttentionRun, step: Mapping[str, Any]) -> None:
    updated_at = _age(run, step.get("age"))
    run.db.execute(
        """
        INSERT INTO attention_states (
            entry_id, run_id, session_id, attention_id, state, reason, kind, fingerprint,
            payload, since, seen_at, updated_at
        )
        VALUES (%s, %s, %s, %s, %s, %s, %s, %s, %s::jsonb, %s, NULL, %s)
        """,
        (
            entry_id(run, step["entry"]),
            ref(run, step.get("run")),
            ref(run, step.get("session", MAIN_SESSION)),
            str(uuid.uuid4()),
            step.get("state"),
            step.get("reason"),
            step.get("kind"),
            step.get("fingerprint"),
            json.dumps(step.get("payload", {})),
            updated_at if step.get("state") else None,
            updated_at,
        ),
    )


def _open_prompt(run: AttentionRun, step: Mapping[str, Any]) -> None:
    detected = detector().detect_prompt(str(step["text"]))
    if detected is None:
        raise ValueError(f"open_prompt text is not a prompt: {step['text']!r}")
    run.manager.transition(
        entry_id(run, step.get("entry", MAIN_SESSION)),
        state="blocked",
        run_id=ref(run, step.get("run")),
        session_id=ref(run, step.get("session", MAIN_SESSION)),
        reason=str(step.get("reason", detected.kind)),
        kind=step.get("kind", "actionable"),
        fingerprint=detected.fingerprint,
        payload=detected.to_payload(),
    )


def _seed_run(run: AttentionRun, step: Mapping[str, Any]) -> None:
    now = run.clock.now()
    run.db.execute(
        """
        INSERT INTO agent_runs (
            id, machine_id, parent_session_id, child_session_id, agent_name, provider, model,
            status, prompt, task_id, terminal_id, created_at, updated_at
        )
        VALUES (%s, %s, %s, %s, %s, %s, %s, %s, %s, %s, %s, %s, %s)
        """,
        (
            run.ids[step["name"]],
            run.machine_id,
            ref(run, step.get("parent", MAIN_SESSION)),
            ref(run, step.get("child")),
            step.get("agent_name"),
            step.get("provider", PROVIDER),
            step.get("model"),
            step.get("status", "running"),
            "synthetic prompt",
            ref(run, step.get("task")),
            ref(run, step.get("terminal")),
            now,
            now,
        ),
    )


def _seed_terminal(run: AttentionRun, step: Mapping[str, Any]) -> None:
    now = run.clock.now()
    name = str(step["name"])
    live = step.get("state", "live") != "pending"
    epoch = step.get("host_epoch", "synthetic-host-epoch")
    run.db.execute(
        """
        INSERT INTO terminals (
            id, backend, ownership, state, spawn_key, machine_id, locator, locator_key,
            host_epoch, project_id, session_id, created_at, updated_at
        )
        VALUES (%s, 'native', 'gobby', %s, %s, %s, %s::jsonb, %s, %s, %s, %s, %s, %s)
        """,
        (
            run.ids[name],
            step.get("state", "live"),
            name,
            run.remote_machine_id if step.get("machine") == "remote" else run.machine_id,
            json.dumps({"host_terminal_id": name}) if live else None,
            f"native:{epoch}:{name}" if live else None,
            epoch if live else None,
            run.project_id,
            ref(run, step.get("session")),
            now,
            now,
        ),
    )


def _seed_task(run: AttentionRun, step: Mapping[str, Any]) -> None:
    now = run.clock.now()
    closed = bool(step.get("closed"))
    run.db.execute(
        """
        INSERT INTO tasks (
            id, project_id, title, seq_num, claimed_by_session_id, closed_at, closed_reason,
            created_at, updated_at
        )
        VALUES (%s, %s, %s, %s, %s, %s, %s, %s, %s)
        """,
        (
            run.ids[step["name"]],
            run.project_id,
            step.get("title", "synthetic task"),
            step.get("seq_num"),
            ref(run, step.get("claimed_by")),
            now if closed else None,
            "synthetic close" if closed else None,
            now,
            now + timedelta(seconds=float(step.get("updated_seconds", 0))),
        ),
    )


def _set_variables(run: AttentionRun, step: Mapping[str, Any]) -> None:
    variables = {
        key: ref(run, value[1:]) if isinstance(value, str) and value.startswith("=") else value
        for key, value in dict(step["variables"]).items()
    }
    run.db.execute(
        """
        INSERT INTO session_variables (session_id, variables, updated_at)
        VALUES (%s, %s::jsonb, %s)
        ON CONFLICT (session_id) DO UPDATE SET variables = EXCLUDED.variables
        """,
        (ref(run, step.get("seat", MAIN_SESSION)), json.dumps(variables), run.clock.now()),
    )


def _restart_manager(run: AttentionRun, step: Mapping[str, Any]) -> None:
    run.manager = _manager(run.log, run.db, str(step["epoch"]))
    run.metadata = _metadata(run.log, run.manager, run.clock)
    run.routes = None


def _advance_clock(run: AttentionRun, step: Mapping[str, Any]) -> None:
    run.clock.advance(float(step["seconds"]))


def _seed_metadata(run: AttentionRun, step: Mapping[str, Any]) -> None:
    run.metadata.set(entry_id(run, step["entry"]), step["text"], step["ttl_ms"])


def _bind_caller(run: AttentionRun, step: Mapping[str, Any]) -> None:
    users = {"owner": TEST_USER_ID, "other": OTHER_USER_ID, "none": None}
    run.caller = users[str(step["user"])]
    run.caller_bound = True


_SEEDS: dict[str, Callable[[AttentionRun, Mapping[str, Any]], None]] = {
    "seed_row": _seed_row,
    "open_prompt": _open_prompt,
    "seed_metadata": _seed_metadata,
    "seed_seat": lambda run, step: insert_session(
        run, run.ids[step["name"]], {"external_id": step["name"], **step}
    ),
    "seed_run": _seed_run,
    "seed_terminal": _seed_terminal,
    "seed_task": _seed_task,
    "set_variables": _set_variables,
    "restart_manager": _restart_manager,
    "bind_caller": _bind_caller,
    "advance_clock": _advance_clock,
}


def _expected(run: AttentionRun, step: Mapping[str, Any], key: str) -> str | None:
    value = step.get(key)
    if value != "current":
        return None if value is None else str(value)
    current = run.manager.get(entry_id(run, step["entry"]))
    if current is None:
        return None
    return current.attention_id if key == "expected_attention_id" else current.fingerprint


def _transition(run: AttentionRun, step: Mapping[str, Any]) -> AttentionTransitionResult:
    call = run.manager.transition
    kwargs: dict[str, Any] = {
        "state": step.get("state"),
        "run_id": ref(run, step.get("run")),
        "session_id": ref(run, step.get("session")),
        "reason": step.get("reason"),
        "kind": step.get("kind"),
        "fingerprint": step.get("fingerprint"),
        "payload": step.get("payload"),
        "expected_attention_id": _expected(run, step, "expected_attention_id"),
        "expected_fingerprint": _expected(run, step, "expected_fingerprint"),
        "mark_seen": bool(step.get("mark_seen", False)),
    }
    target = entry_id(run, step["entry"])
    if step.get("outer") != "rollback":
        return call(target, **kwargs)
    outcome: list[AttentionTransitionResult] = []
    with contextlib.suppress(_Rollback), run.db.transaction():
        outcome.append(call(target, **kwargs))
        raise _Rollback
    return outcome[0]


def state_dict(state: AttentionState | None) -> dict[str, Any] | None:
    """An attention state as the JSON a case records."""
    return dataclasses.asdict(state) if state is not None else None


def _snapshot(snapshot: AttentionRosterSnapshot) -> dict[str, Any]:
    return {
        "epoch": snapshot.epoch,
        "seq": snapshot.seq,
        "states": [state_dict(state) for state in snapshot.states],
        "metadata": {key: dict(value) for key, value in snapshot.metadata.items()},
    }


def _call_store(run: AttentionRun, step: Mapping[str, Any]) -> object:
    op = step["op"]
    if op == "transition":
        result = _transition(run, step)
        return {"applied": result.applied, "current": state_dict(result.current)}
    if op == "snapshot":
        return _snapshot(run.manager.snapshot(metadata_snapshot=run.metadata.snapshot))
    if op == "set_metadata":
        return run.metadata.set(entry_id(run, step["entry"]), step["text"], step["ttl_ms"])
    if op == "clear_metadata":
        return run.metadata.clear(entry_id(run, step["entry"]))
    from tests.contracts import turn_attention_routes

    return turn_attention_routes.call_route(run, step)


def _rows(run: AttentionRun) -> list[str]:
    rows = run.db.fetchall("SELECT entry_id FROM attention_states ORDER BY entry_id")
    return [str(row["entry_id"]) for row in rows]


def outcome_entry(
    log: CallLog, step: Mapping[str, Any], call: Callable[[], object]
) -> dict[str, Any]:
    """Run one attention op and record its return or raised error and its calls."""
    calls_before = len(log.entries())
    entry: dict[str, Any] = {"op": step["op"]}
    try:
        entry["result"] = call()
    except HTTPException as error:
        entry["raised"] = {
            "type": "HTTPException",
            "status_code": error.status_code,
            "detail": error.detail,
        }
    except Exception as error:
        entry["raised"] = {"type": type(error).__name__, "message": str(error)}
    entry["calls"] = log.entries()[calls_before:]
    return entry


def _run_step(run: AttentionRun, step: Mapping[str, Any]) -> dict[str, Any]:
    op = step["op"]
    if op not in ATTENTION_OPS:
        _SEEDS[op](run, step)
        return {"op": op}
    logs_before = len(run.logs.lines)
    entry = outcome_entry(run.log, step, lambda: _call_store(run, step))
    if "entry" in step:
        entry["attention_row"] = state_dict(run.manager.get(entry_id(run, step["entry"])))
    if op in {"transition", "snapshot"}:
        entry["rows"] = _rows(run)
    entry["logs"] = run.logs.lines[logs_before:]
    return entry


def _normalized(run: AttentionRun, expect: dict[str, Any]) -> dict[str, Any]:
    text = json.dumps(run.normalizer.normalize(expect), ensure_ascii=False)
    for home in {str(run.home), os.path.realpath(run.home)}:
        text = text.replace(home, HOME_TOKEN)
    normalized: dict[str, Any] = json.loads(text)
    return normalized


def _build_run(
    case: dict[str, Any], db: PostgresHubDatabase, clock: FrozenClock, home: Path, logs: _Logs
) -> AttentionRun:
    normalizer = IdNormalizer()
    normalizer.alias(TEST_USER_ID, "user")
    normalizer.alias(OTHER_USER_ID, "other-user")
    ids = _pool(case, normalizer)
    machine_id, remote_machine_id, project_id = (str(uuid.uuid4()) for _ in range(3))
    normalizer.alias(machine_id, "machine")
    normalizer.alias(remote_machine_id, "remote-machine")
    normalizer.alias(project_id, "project")
    _seed_base(db, machine_id, project_id)
    db.execute(
        "INSERT INTO machines (id, owner_user_id) VALUES (%s, %s)",
        (remote_machine_id, TEST_USER_ID),
    )
    log = CallLog()
    manager = _manager(log, db, EPOCH)
    run = AttentionRun(
        case=case,
        db=db,
        log=log,
        logs=logs,
        clock=clock,
        home=home,
        normalizer=normalizer,
        machine_id=machine_id,
        remote_machine_id=remote_machine_id,
        project_id=project_id,
        ids=ids,
        manager=manager,
        metadata=_metadata(log, manager, clock),
    )
    insert_session(run, run.session_id, case["session"])
    return run


def _fingerprints(case: dict[str, Any]) -> dict[str, Any]:
    log = CallLog()
    pane = detector()
    steps = [
        outcome_entry(log, step, functools.partial(pane.pane_fingerprint, str(step["text"])))
        for step in case["steps"]
    ]
    return {"steps": steps}


def replay_attention_case(case: dict[str, Any]) -> dict[str, Any]:
    """Run one attention case's steps and return the observed ``expect`` block."""
    if case["kind"] == "fingerprint":
        return _fingerprints(case)
    from tests.contracts import turn_attention_routes

    with contextlib.ExitStack() as stack:
        db = stack.enter_context(isolated_hub_database(SCHEMA_LABEL))
        home = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="synthetic-home-")))
        stack.enter_context(_home(str(home)))
        reset_process_globals()
        clock = stack.enter_context(
            frozen_clock(utc_now_modules=_UTC_NOW_MODULES, monotonic_modules=_MONOTONIC_MODULES)
        )
        logs = stack.enter_context(_captured_logs())
        run = _build_run(case, db, clock, home, logs)
        stack.enter_context(turn_attention_routes.route_patches(run))
        expect = {"steps": [_run_step(run, step) for step in case["steps"]]}
        return _normalized(run, expect)


def run_async(coroutine: Any) -> Any:
    """Run one endpoint coroutine to completion on a fresh event loop."""
    return asyncio.run(coroutine)
