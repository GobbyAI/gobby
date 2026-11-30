"""Exporter for the turn and attention vector family.

Each case runs on its own migrated test-hub schema (``vector_support.isolated_hub_database``)
after ``vector_support.reset_process_globals``, with HOME at a fresh temporary directory. The
attention store's and the session store's ``utc_now`` and the attention sweep's ``monotonic``
are frozen (``vector_clock``), and the observer reads the same frozen monotonic clock. Every
evidence names its ``event_time``, because ``TurnEvidence``'s default factory reads the real
clock. Generated ids are written as ordinals or seeded aliases (``vector_support.IdNormalizer``).

The reducer's collaborators are wrapped where they are injected: the attention store's event
and notification publishers, the session store's status write and change notifications, the
coordination-wait reader and the transcript cursor's queued-prompt read. Each call is logged in
order (``vector_support.CallLog``); a case's ``failure`` makes one of them raise. An injected
transcript failure is raised as the cursor's own observation error, the one the reducer reads
as an unreadable transcript.

A ``lock_order`` case opens a second database on the same schema, takes the session's attention
row with ``SELECT ... FOR UPDATE`` there, starts the contending reducer call on a worker thread,
waits until that call is blocked on the holder's transaction, writes the ``holder_committed``
point and commits the holder, and records the order of the four barrier points with the
contender's result. The holder's point is written inside its transaction, before the commit
releases the row, so the order does not depend on thread scheduling.

``GOBBY_CORPUS_RECORD=1`` writes the observed blocks back into the case files. A default run
replays and compares.
"""

from __future__ import annotations

import contextlib
import copy
import dataclasses
import functools
import json
import logging
import os
import tempfile
import threading
import time
import uuid
from collections.abc import Callable, Iterator, Mapping
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace
from typing import Any

from gobby.sessions import turn_lifecycle
from gobby.sessions.status_events import SessionStatusTransition
from gobby.sessions.terminal_turn_observer import TerminalTurnObserver
from gobby.sessions.transcript_cursor import ClaudeTranscriptCursor, TranscriptObservationError
from gobby.sessions.turn_lifecycle import (
    TurnEvidence,
    TurnLifecycleReducer,
    TurnLifecycleState,
    TurnLifecycleTransitionResult,
)
from gobby.storage.attention import (
    AttentionState,
    AttentionStateManager,
    session_attention_entry_id,
)
from gobby.storage.coordination_waits import CoordinationWaitManager
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.sessions import SessionManager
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
SCHEMA_LABEL = "turnattention"
EPOCH = "synthetic-epoch"
HOME_TOKEN = "@home@"
TRANSCRIPT_NAME = "synthetic-transcript.jsonl"
OWNER_EXTERNAL_ID = "synthetic-owner-session"
COORDINATION_KEY = "synthetic-coordination-key"
_UTC_NOW_MODULES = (
    "gobby.storage.attention",
    "gobby.storage.sessions._field_update",
    "gobby.storage.sessions._constants",
)
_MONOTONIC_MODULES = ("gobby.storage.attention",)
_LOGGERS = (
    "gobby.sessions.turn_lifecycle",
    "gobby.sessions.terminal_turn_observer",
    "gobby.storage.attention",
)
_SEED_OPS = frozenset(
    {
        "set_session_status",
        "arm_coordination_wait",
        "write_queued_prompt",
        "seed_attention_row",
        "advance_clock",
    }
)
# Case kinds ``turn_attention_vectors`` records.
_ATTENTION_KINDS = frozenset({"transition", "event", "roster", "respond", "fingerprint"})
_WAITER_SQL = (
    "SELECT count(*) AS n FROM pg_stat_activity "
    "WHERE application_name = %s AND pg_backend_pid() = ANY(pg_blocking_pids(pid))"
)
# Bounds for the lock-order barrier, so a path that never blocks cannot hang the replay.
_WAITER_TIMEOUT_SECONDS = 10.0
_CONTENDER_JOIN_SECONDS = 30.0


class _Logs(logging.Handler):
    """Log lines of the reducer, the observer and the attention store, in order."""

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
def _home(path: str) -> Iterator[None]:
    saved = os.environ.get("HOME")
    os.environ["HOME"] = path
    try:
        yield
    finally:
        if saved is None:
            os.environ.pop("HOME", None)
        else:
            os.environ["HOME"] = saved


@contextlib.contextmanager
def _patched(target: object, name: str, value: object) -> Iterator[None]:
    original = getattr(target, name)
    setattr(target, name, value)
    try:
        yield
    finally:
        setattr(target, name, original)


class _LoggedSessions(SessionManager):
    """The real session store with its status write logged before it runs."""

    def __init__(self, db: PostgresHubDatabase, log: CallLog) -> None:
        super().__init__(db)
        self._call_log = log

    def update_session_status(
        self, session_id: str, status: str, *, activity_confirmed: bool = False
    ) -> bool:
        self._call_log.recorder("session_status_writes", "update_session_status")(
            session_id, status, activity_confirmed=activity_confirmed
        )
        return super().update_session_status(
            session_id, status, activity_confirmed=activity_confirmed
        )


class _LoggedWaits:
    """The real coordination-wait reader with each read logged before it runs."""

    def __init__(self, db: PostgresHubDatabase, *, log: CallLog) -> None:
        self._waits = CoordinationWaitManager(db)
        self._log = log

    def has_active_wait(self, session_id: str) -> bool:
        self._log.recorder("coordination_waits", "has_active_wait")(session_id)
        return self._waits.has_active_wait(session_id)


def _log_transcript_read(log: CallLog, method: str, *args: Any) -> None:
    """Log one transcript read; an injected failure is raised as the cursor's own error."""
    try:
        log.recorder("transcript_cursor", method)(*args)
    except InjectedFailure as error:
        raise TranscriptObservationError(str(error)) from error


class _LoggedCursor:
    def __init__(self, cursor: ClaudeTranscriptCursor, log: CallLog) -> None:
        self._cursor = cursor
        self._log = log

    def latest_queued_prompt(self) -> tuple[str, datetime] | None:
        _log_transcript_read(self._log, "latest_queued_prompt")
        return self._cursor.latest_queued_prompt()


class LoggedTranscripts:
    """Stands in for the cursor class: ``at_eof`` logs, then opens the real cursor."""

    def __init__(self, log: CallLog) -> None:
        self._log = log

    def at_eof(self, transcript_path: str | None) -> _LoggedCursor:
        _log_transcript_read(self._log, "at_eof", transcript_path)
        return _LoggedCursor(ClaudeTranscriptCursor.at_eof(transcript_path), self._log)


class _TerminalRows:
    def __init__(self, log: CallLog, bindings: list[dict[str, Any]]) -> None:
        self._log = log
        self._bindings = bindings

    def fetchone(self, _sql: str, params: tuple[Any, ...]) -> dict[str, str] | None:
        self._log.recorder("terminal_store", "fetchone")(list(params))
        for binding in self._bindings:
            if binding.get("run_id") == params[0] and binding.get("state", "live") in {
                "pending",
                "live",
            }:
                return {"id": str(binding["terminal_id"])}
        return None


class _Terminals:
    """The terminal store the observer reads: terminal-to-session bindings from the case."""

    def __init__(self, log: CallLog, bindings: list[dict[str, Any]], session_id: str) -> None:
        self._log = log
        self._bindings = bindings
        self._session_id = session_id
        self.db = _TerminalRows(log, bindings)

    def get(self, terminal_id: str) -> SimpleNamespace | None:
        self._log.recorder("terminal_store", "get")(terminal_id)
        for binding in self._bindings:
            if binding.get("terminal_id") == terminal_id:
                bound = binding.get("session", True)
                return SimpleNamespace(session_id=self._session_id if bound else None)
        return None


@dataclasses.dataclass
class _Run:
    """One case's database, doubles, clock, ids and the objects under test."""

    case: dict[str, Any]
    db: PostgresHubDatabase
    log: CallLog
    logs: _Logs
    clock: FrozenClock
    home: Path
    normalizer: IdNormalizer
    session_id: str
    machine_id: str
    project_id: str
    sessions: _LoggedSessions
    reducer: TurnLifecycleReducer
    observer: TerminalTurnObserver | None = None
    owner_session_id: str | None = None


def _alias(normalizer: IdNormalizer, name: str) -> str:
    value = str(uuid.uuid4())
    normalizer.alias(value, name)
    return value


def _seed_base(db: PostgresHubDatabase, machine_id: str, project_id: str) -> None:
    db.execute(
        "INSERT INTO users (id, email, name, password_hash) VALUES (%s, %s, %s, %s)",
        (TEST_USER_ID, TEST_USER_EMAIL, TEST_USER_NAME, TEST_USER_PASSWORD_HASH),
    )
    db.execute(
        "INSERT INTO machines (id, owner_user_id) VALUES (%s, %s)", (machine_id, TEST_USER_ID)
    )
    db.execute("INSERT INTO projects (id, name) VALUES (%s, %s)", (project_id, "synthetic-project"))


def _insert_session(
    run: _Run, session_id: str, spec: Mapping[str, Any], transcript_path: str | None
) -> None:
    started = run.clock.now()
    run.db.execute(
        """
        INSERT INTO sessions (
            id, external_id, machine_id, source, project_id, status, transcript_path,
            transcript_processed, created_at, updated_at, last_activity
        )
        VALUES (%s, %s, %s, %s, %s, %s, %s, TRUE, %s, %s, %s)
        """,
        (
            session_id,
            spec["external_id"],
            run.machine_id,
            spec.get("source", "codex"),
            run.project_id,
            spec.get("status", "idle"),
            transcript_path,
            started,
            started,
            started,
        ),
    )


def _seed_session(run: _Run) -> None:
    spec = run.case.get("session")
    if not isinstance(spec, Mapping):
        return
    transcript = spec.get("transcript")
    path = run.home / TRANSCRIPT_NAME if transcript in {"file", "missing"} else None
    if transcript == "file" and path is not None:
        path.write_text("")
    _insert_session(run, run.session_id, spec, str(path) if path is not None else None)


def _owner_session(run: _Run) -> str:
    if run.owner_session_id is None:
        run.owner_session_id = _alias(run.normalizer, "owner-session")
        _insert_session(
            run,
            run.owner_session_id,
            {"external_id": OWNER_EXTERNAL_ID, "source": "codex", "status": "active"},
            None,
        )
    return run.owner_session_id


def _seed_attention_row(run: _Run, step: Mapping[str, Any]) -> None:
    now = run.clock.now()
    run.db.execute(
        """
        INSERT INTO attention_states (
            entry_id, run_id, session_id, attention_id, state, reason, kind, fingerprint,
            payload, since, seen_at, updated_at
        )
        VALUES (%s, NULL, %s, %s, %s, %s, %s, %s, %s::jsonb, %s, NULL, %s)
        ON CONFLICT (entry_id) DO UPDATE SET
            state = EXCLUDED.state, reason = EXCLUDED.reason, kind = EXCLUDED.kind,
            fingerprint = EXCLUDED.fingerprint, payload = EXCLUDED.payload,
            since = EXCLUDED.since, updated_at = EXCLUDED.updated_at
        """,
        (
            session_attention_entry_id(run.session_id),
            run.session_id,
            str(uuid.uuid4()),
            step.get("state"),
            step.get("reason"),
            step.get("kind"),
            step.get("fingerprint"),
            json.dumps(step.get("payload", {})),
            now if step.get("state") else None,
            now,
        ),
    )


def _write_queued_prompt(run: _Run, step: Mapping[str, Any]) -> None:
    record = {
        "type": "user",
        "promptSource": step.get("prompt_source", "queued"),
        "promptId": step["prompt_id"],
        "timestamp": step["timestamp"],
        "message": {"role": "user", "content": "synthetic prompt"},
    }
    with (run.home / TRANSCRIPT_NAME).open("a") as stream:
        stream.write(json.dumps(record) + "\n")


def _run_seed(run: _Run, step: Mapping[str, Any]) -> None:
    op = step["op"]
    if op == "set_session_status":
        run.db.execute(
            "UPDATE sessions SET status = %s WHERE id = %s", (step["status"], run.session_id)
        )
    elif op == "arm_coordination_wait":
        CoordinationWaitManager(run.db).register(
            run.session_id, _owner_session(run), coordination_key=COORDINATION_KEY, timeout=600
        )
    elif op == "write_queued_prompt":
        _write_queued_prompt(run, step)
    elif op == "seed_attention_row":
        _seed_attention_row(run, step)
    elif op == "advance_clock":
        run.clock.advance(float(step["seconds"]))
    else:
        raise ValueError(f"unknown seed op {op!r}")


def _evidence(spec: Mapping[str, Any]) -> TurnEvidence:
    return TurnEvidence(
        source=spec["source"],
        generation=spec.get("generation"),
        provider_turn_key=spec.get("provider_turn_key"),
        request_id=spec.get("request_id"),
        cursor=spec.get("cursor"),
        event_time=datetime.fromisoformat(spec["event_time"]),
    )


def _call_reducer(run: _Run, step: Mapping[str, Any]) -> object:
    op = step["op"]
    method = getattr(run.reducer, op)
    session_id = run.session_id
    if op == "get":
        return method(session_id)
    if op == "block_provider_failure":
        return method(session_id, generation=step["generation"], attempts=step["attempts"])
    evidence = _evidence(step["evidence"])
    if op in {"begin_turn", "resumed_work"}:
        tool = {"tool": step["tool"]} if "tool" in step else {}
        return method(session_id, evidence, **tool)
    if op == "end_turn":
        return method(session_id, step["disposition"], evidence)
    if op == "enter_wait":
        return method(session_id, kind=step["kind"], token=step["token"], evidence=evidence)
    if op == "resolve_wait":
        return method(
            session_id, token=step["token"], resolution=step["resolution"], evidence=evidence
        )
    if op == "record_provider_failure":
        return method(
            session_id,
            error_type=step["error_type"],
            message=step["message"],
            retryable=step["retryable"],
            max_resumes=step["max_resumes"],
            evidence=evidence,
        )
    raise ValueError(f"unknown reducer op {op!r}")


def _call_observer(run: _Run, step: Mapping[str, Any]) -> object:
    observer = run.observer
    if observer is None:
        raise ValueError("an observer step needs an observer case")
    op = step["op"]
    method = getattr(observer, op)
    if op == "record_mediated_input":
        return method(
            step["terminal_id"], step["payload"], step["outcome"], input_seq=step.get("input_seq")
        )
    if op == "observe_output":
        return method(step["terminal_id"], step["output"])
    if op == "observe_run_output":
        return method(step["run_id"], step["output"])
    if op == "clear_terminal":
        return method(step["terminal_id"])
    if op == "clear_session":
        return method(run.session_id)
    raise ValueError(f"unknown observer op {op!r}")


def _result(value: object) -> object:
    if isinstance(value, TurnLifecycleTransitionResult):
        return {
            "applied": value.applied,
            "session_id": value.session_id,
            "generation": value.generation,
            "status": value.status,
            "reason": value.reason,
            "queued_prompt_adopted": value.queued_prompt_adopted,
            "lifecycle": value.lifecycle.to_dict(),
        }
    if isinstance(value, TurnLifecycleState):
        return value.to_dict()
    return value


def _attention_row(run: _Run) -> dict[str, Any] | None:
    row = run.db.fetchone(
        "SELECT entry_id, run_id, session_id, attention_id, state, reason, kind, fingerprint, "
        "payload::text AS payload, since, seen_at, updated_at FROM attention_states "
        "WHERE entry_id = %s",
        (session_attention_entry_id(run.session_id),),
    )
    return dataclasses.asdict(AttentionState.from_row(row)) if row is not None else None


def _iso(value: object) -> object:
    return value.isoformat() if isinstance(value, datetime) else value


def _session_row(run: _Run) -> dict[str, Any] | None:
    row = run.db.fetchone(
        "SELECT status, transcript_processed, last_activity, updated_at FROM sessions "
        "WHERE id = %s",
        (run.session_id,),
    )
    return {key: _iso(value) for key, value in row.items()} if row is not None else None


def _candidates(observer: TerminalTurnObserver) -> list[dict[str, Any]]:
    with observer._lock:
        return [
            dataclasses.asdict(candidate)
            for _terminal_id, candidate in sorted(observer._candidates.items())
        ]


def _method_entry(run: _Run, step: Mapping[str, Any], call: Callable[[], object]) -> dict[str, Any]:
    calls_before = len(run.log.entries())
    logs_before = len(run.logs.lines)
    entry: dict[str, Any] = {"op": step["op"]}
    try:
        entry["result"] = _result(call())
    except Exception as error:
        entry["raised"] = {"type": type(error).__name__, "message": str(error)}
    entry["attention_row"] = _attention_row(run)
    entry["session"] = _session_row(run)
    entry["calls"] = run.log.entries()[calls_before:]
    entry["logs"] = run.logs.lines[logs_before:]
    if run.observer is not None:
        entry["candidates"] = _candidates(run.observer)
    return entry


def _run_step(run: _Run, step: Mapping[str, Any]) -> dict[str, Any]:
    op = step["op"]
    if op in _SEED_OPS:
        _run_seed(run, step)
        return {"op": op}
    if run.case["kind"] == "observer":
        return _method_entry(run, step, functools.partial(_call_observer, run, step))
    return _method_entry(run, step, functools.partial(_call_reducer, run, step))


def _wait_for_waiter(transaction: Any, application_name: str, thread: threading.Thread) -> bool:
    """Poll on the holder's connection until a backend of the case's database waits on it."""
    deadline = time.monotonic() + _WAITER_TIMEOUT_SECONDS
    while time.monotonic() < deadline:
        if not thread.is_alive():
            return False
        row = transaction.execute(_WAITER_SQL, (application_name,)).fetchone()
        if row is not None and int(row["n"]) > 0:
            return True
        time.sleep(0.01)
    return False


def _held_payload(payload: str, holder: Mapping[str, Any]) -> dict[str, Any]:
    document: dict[str, Any] = dict(json.loads(payload))
    lifecycle = dict(document.get("turn_lifecycle") or {})
    lifecycle["generation"] = holder["generation"]
    if "provider_turn_key" in holder:
        lifecycle["provider_turn_key"] = holder["provider_turn_key"]
    document["turn_lifecycle"] = lifecycle
    return document


def _lock_order(run: _Run) -> dict[str, Any]:
    holder = run.case["holder"]
    contender = run.case["contender"]
    entry_id = session_attention_entry_id(run.session_id)
    barrier: list[str] = []
    outcome: dict[str, dict[str, Any]] = {}
    escaped: list[BaseException] = []

    def contend() -> None:
        try:
            outcome["entry"] = _method_entry(
                run, contender, functools.partial(_call_reducer, run, contender)
            )
        except BaseException as error:
            escaped.append(error)
        finally:
            barrier.append("contender_returned")

    second = PostgresHubDatabase(run.db.conninfo)
    thread = threading.Thread(target=contend, name="synthetic-contender", daemon=True)
    try:
        with second.transaction() as transaction:
            row = transaction.execute(
                "SELECT payload::text AS payload FROM attention_states WHERE entry_id = %s "
                "FOR UPDATE",
                (entry_id,),
            ).fetchone()
            if row is None:
                raise ValueError("a lock_order case seeds the attention row it holds")
            barrier.append("holder_locked_row")
            transaction.execute(
                "UPDATE attention_states SET payload = %s::jsonb WHERE entry_id = %s",
                (json.dumps(_held_payload(row["payload"], holder)), entry_id),
            )
            thread.start()
            if _wait_for_waiter(transaction, run.db.application_name, thread):
                barrier.append("contender_waiting_on_holder")
            # Written just before the commit releases the row, so a contender blocked on that
            # row always returns after it; a contender returning first would not have waited.
            barrier.append("holder_committed")
    finally:
        if thread.ident is not None:
            thread.join(_CONTENDER_JOIN_SECONDS)
        second.close()
    if escaped:
        raise escaped[0]
    if "entry" not in outcome:
        raise AssertionError("the lock_order contender did not return")
    return {"barrier": barrier, "contender": outcome["entry"]}


def _build_run(
    case: dict[str, Any],
    db: PostgresHubDatabase,
    clock: FrozenClock,
    home: Path,
    logs: _Logs,
) -> _Run:
    normalizer = IdNormalizer()
    log = CallLog()
    failure = case.get("failure")
    if isinstance(failure, Mapping):
        message = f"injected {failure['collaborator']}.{failure['method']} failure"
        log.fail(failure["collaborator"], failure["method"], message)
    normalizer.alias(TEST_USER_ID, "user")
    session_id = _alias(normalizer, "session")
    machine_id = _alias(normalizer, "machine")
    project_id = _alias(normalizer, "project")
    _seed_base(db, machine_id, project_id)
    sessions = _LoggedSessions(db, log)
    sessions.register_session_change_listener(
        lambda event, changed: log.recorder("session_change_notifications", "session_change")(
            event, changed
        )
    )
    sessions.register_status_transition_listener(
        lambda transition: log.recorder("session_change_notifications", "status_transition")(
            _transition(transition)
        )
    )
    attention = AttentionStateManager(
        db,
        event_publisher=log.recorder("attention_events", "publish"),
        notification_publisher=log.recorder("attention_notifications", "publish"),
        epoch=EPOCH,
    )
    reducer = TurnLifecycleReducer(sessions, attention_manager=attention)
    run = _Run(
        case=case,
        db=db,
        log=log,
        logs=logs,
        clock=clock,
        home=home,
        normalizer=normalizer,
        session_id=session_id,
        machine_id=machine_id,
        project_id=project_id,
        sessions=sessions,
        reducer=reducer,
    )
    if case["kind"] == "observer":
        options = case.get("observer", {})
        run.observer = TerminalTurnObserver(
            sessions,
            reducer,
            terminal_manager=_Terminals(log, list(case.get("terminals", [])), session_id),
            timeout_seconds=float(options.get("timeout_seconds", 5.0)),
            clock=clock.monotonic,
        )
    _seed_session(run)
    return run


def _transition(transition: SessionStatusTransition) -> dict[str, Any]:
    return {
        "session_id": transition.session_id,
        "status": transition.status,
        "source": transition.source,
        "transitioned_at": transition.transitioned_at.isoformat(),
    }


def _normalized(run: _Run, expect: dict[str, Any]) -> dict[str, Any]:
    text = json.dumps(run.normalizer.normalize(expect), ensure_ascii=False)
    for home in {str(run.home), os.path.realpath(run.home)}:
        text = text.replace(home, HOME_TOKEN)
    normalized: dict[str, Any] = json.loads(text)
    return normalized


def replay_case(case: dict[str, Any]) -> dict[str, Any]:
    """Run one case's steps and return the observed ``expect`` block."""
    if case["kind"] in _ATTENTION_KINDS:
        from tests.contracts.turn_attention_vectors import replay_attention_case

        return replay_attention_case(case)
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
        stack.enter_context(
            _patched(
                turn_lifecycle,
                "CoordinationWaitManager",
                functools.partial(_LoggedWaits, log=run.log),
            )
        )
        stack.enter_context(
            _patched(turn_lifecycle, "ClaudeTranscriptCursor", LoggedTranscripts(run.log))
        )
        expect: dict[str, Any] = {"steps": [_run_step(run, step) for step in case["steps"]]}
        if case["kind"] == "lock_order":
            expect.update(_lock_order(run))
        return _normalized(run, expect)


def record_corpus(corpus_dir: Path, writer: Callable[[Path, dict[str, Any]], None]) -> None:
    """Write each case file's observed ``expect`` blocks through ``writer`` in record mode."""
    if os.environ.get(RECORD_ENV) != "1":
        return
    from tests.contracts.turn_attention_corpus import load_corpus

    load_corpus(corpus_dir)
    for path in sorted((corpus_dir / "cases").glob("*.json")):
        document = json.loads(path.read_text())
        for case in document["cases"]:
            case.pop("expect", None)
            case["expect"] = replay_case(copy.deepcopy(case))
        writer(path, document)
