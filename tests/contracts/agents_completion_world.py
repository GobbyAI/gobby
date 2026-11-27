"""The seeded world, the logged completion registry and the wake doubles of a completion case.

A case starts from the agents launch world (``agents_launch_cases.seed_case``: one user, a
local and a remote machine, one project and an active parent session, plus the case's
``seed.sessions``). On top of it ``input`` adds:

- ``run``: the one agent run, ``{"status": ..., "provider": ..., "child": <session>}``;
  ``status`` is ``pending``, ``running`` (the default), ``success``, ``error``, ``cancelled``
  or ``missing`` (no row; its id is still named ``@run@``). With ``"terminal": true`` the run
  is bound to a live fake-runtime terminal as the agents launch family seeds it. A case with
  no ``run`` seeds none.
- ``stored_run``: the one agent run written straight to storage in its final state, for the
  lifecycle and sweep cases: ``status``, ``terminal_reason``, ``machine`` (``local`` or
  ``remote``), ``child`` (a seeded session the run owns: its ``agent_run_id`` names the run),
  ``timeout_seconds``, ``resume_metadata``, ``age_minutes`` (how long ago the run was
  created, started and last updated, by the database clock), ``child_age_minutes`` (the
  child session's last update) and ``terminal`` (``pending``, ``live`` or ``exited``: a
  terminal row bound to the run).
- ``absent_sessions``: session names whose ids name no session row.
- ``durable``: session names holding a durable ``completion_subscribers`` row for the case's
  completion id; ``registered``: session names registered in memory for it, with
  ``continuation_prompt`` as the registration's prompt.
- ``wake``: ``dispatcher`` (the default) wakes through a real ``WakeDispatcher`` over the case
  database, whose message store fails every write when ``persist`` is ``fails``; ``scripted``
  answers each session with its ``wake_outcomes`` entry; ``none`` builds the registry with no
  wake callback. ``hold_first_wake`` holds the first wake until the runner releases it.
- ``registry_fails``: registry methods (``notify``) that raise before they run;
  ``registry: false`` builds no registry.

The registry logs ``notify``, ``wake_sessions``, ``cleanup`` and ``wait`` through a subclass
that calls the real methods, the wake callback logs each wake as ``wake``, and the durable
subscriber removals are logged as ``remove_agent_completion_subscribers`` around whatever
function the module holds when the case starts; the first ``removal_fails`` removals are
logged with outcome ``failed`` and raise.

``tables`` adds rows of the tables a kind also reads (``coordination_waits``,
``attention_states``), and resume metadata timestamps read as ``<datetime>``.
"""

from __future__ import annotations

import asyncio
import contextlib
import json
import re
from collections.abc import Callable, Coroutine, Iterator, Mapping, Sequence
from dataclasses import dataclass, field
from typing import Any
from unittest import mock

from gobby.agents import completion_subscribers
from gobby.events.completion_registry import CompletionEventRegistry
from gobby.events.wake import WakeDispatcher
from gobby.mcp_proxy.tools import agents_query_tools
from gobby.storage.agents import LocalAgentRunManager
from gobby.storage.inter_session_messages import InterSessionMessage, InterSessionMessageManager
from gobby.storage.pipeline_subscribers import CompletionSubscriberManager
from gobby.storage.sessions import SessionManager
from gobby.storage.terminals import TerminalManager
from tests.contracts.agents_completion_checks import (
    CLEANUP,
    NOTIFY,
    REMOVE_SUBSCRIBERS,
    WAIT,
    WAKE_SESSIONS,
)
from tests.contracts.agents_launch_cases import LOCAL_MACHINE_ID, MACHINES, CaseContext
from tests.contracts.agents_launch_terminate import (
    HOST_TERMINAL_ID,
    LOCAL_PANE,
    RUN_ID,
    TERMINAL_ID,
    KillRecordingRuntime,
    local_services,
    seed_local_run,
)
from tests.contracts.vector_support import CallLog
from tests.terminals.fakes import FakeRuntime

DATETIME_TOKEN = "<datetime>"
_ISO_TIME = re.compile(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?([+-]\d{2}:\d{2}|Z)?")
COMPLETION_ID = "a1a00000-0000-4000-8006-000000000001"
ABSENT_SESSION_BASE = "a1a00000-0000-4000-8007-0000000000"
REGISTRY = "completion_registry"

WakeCallback = Callable[[str, str, dict[str, Any]], Coroutine[Any, Any, object]]

_RUN_COLUMNS = (
    "id",
    "parent_session_id",
    "child_session_id",
    "provider",
    "status",
    "agent_name",
    "error",
    "result",
    "terminal_reason",
    "terminal_id",
    "resume_metadata_json",
)
_SESSION_COLUMNS = ("id", "parent_session_id", "status", "agent_run_id")
_TERMINAL_COLUMNS = ("id", "state", "session_id", "agent_run_id")
_MESSAGE_COLUMNS = ("from_session", "to_session", "content", "message_type", "priority")
_EXTRA_TABLES: dict[str, tuple[tuple[str, ...], str]] = {
    "coordination_waits": (
        (
            "id",
            "waiter_session_id",
            "owner_session_id",
            "coordination_key",
            "statuses",
            "reply",
            "outcome",
            "matched_status",
            "message_id",
            "expires_at",
            "completed_at",
            "delivered_at",
        ),
        "created_at, id",
    ),
    "attention_states": (
        ("entry_id", "run_id", "session_id", "state", "reason", "kind", "fingerprint"),
        "entry_id",
    ),
}
"""Tables a kind adds to its rows, with their columns and their order."""


def _decoded(column: str, value: object) -> object:
    """A run column's value, with the resume metadata the database returns as text decoded.

    A resume protocol timestamp (consumed, finalized, reap requested, reaped) is written
    from the wall clock, so each one is recorded as the datetime token.
    """
    if column == "resume_metadata_json" and isinstance(value, str):
        value = json.loads(value)
    if column == "resume_metadata_json" and isinstance(value, Mapping):
        return {
            key: DATETIME_TOKEN if isinstance(item, str) and _ISO_TIME.fullmatch(item) else item
            for key, item in value.items()
        }
    return value


class RecordingRegistry(CompletionEventRegistry):
    """A real completion registry that logs each public call before running it."""

    def __init__(
        self, calls: CallLog, wake_callback: WakeCallback | None, fails: Sequence[str] = ()
    ) -> None:
        super().__init__(wake_callback=wake_callback)
        self._calls = calls
        self._fails = set(fails)

    async def notify(
        self,
        completion_id: str,
        result: dict[str, Any],
        message: str = "",
        durable_subscriber_count: int = 0,
    ) -> dict[str, bool] | None:
        kwargs = {
            "result": result,
            "message": message,
            "durable_subscriber_count": durable_subscriber_count,
        }
        if "notify" in self._fails:
            self._calls.record(REGISTRY, NOTIFY, (completion_id,), kwargs, outcome="failed")
            raise RuntimeError("synthetic notify failure")
        self._calls.record(REGISTRY, NOTIFY, (completion_id,), kwargs)
        return await super().notify(completion_id, result, message, durable_subscriber_count)

    async def wake_sessions(
        self,
        completion_id: str,
        session_ids: Sequence[str],
        result: dict[str, Any],
        message: str = "",
    ) -> dict[str, bool]:
        self._calls.record(REGISTRY, WAKE_SESSIONS, (completion_id, list(session_ids)))
        return await super().wake_sessions(completion_id, session_ids, result, message)

    def cleanup(self, completion_id: str) -> None:
        self._calls.record(REGISTRY, CLEANUP, (completion_id,))
        super().cleanup(completion_id)

    async def wait(self, completion_id: str, timeout: float | None = None) -> dict[str, Any]:
        self._calls.record(REGISTRY, WAIT, (completion_id,), {"timeout": timeout})
        return await super().wait(completion_id, timeout=timeout)


class FailingMessages(InterSessionMessageManager):
    """A message store whose every write fails, as a lost database write would."""

    calls: CallLog | None = None

    def create_message(self, *args: Any, **kwargs: Any) -> InterSessionMessage:
        if self.calls is not None:
            self.calls.record("messages", "create_message", outcome="failed")
        raise RuntimeError("synthetic message write failure")


@dataclass
class WakeGate:
    """Holds the first wake until ``release`` is set; ``entered`` is set when it arrives."""

    entered: asyncio.Event = field(default_factory=asyncio.Event)
    release: asyncio.Event = field(default_factory=asyncio.Event)
    used: bool = False

    async def pass_through(self) -> None:
        if self.used:
            return
        self.used = True
        self.entered.set()
        await self.release.wait()


@dataclass
class World:
    """One completion case's seeded world, registry and doubles."""

    context: CaseContext
    case_input: Mapping[str, Any]
    completion_id: str
    gate: WakeGate | None = None
    registry: RecordingRegistry | None = None
    runner: Any = None
    tables: tuple[str, ...] = ()

    @property
    def db(self) -> Any:
        return self.context.db

    @property
    def calls(self) -> CallLog:
        return self.context.calls

    def session(self, name: str) -> str:
        if name == "parent":
            return self.context.seeded.parent_session_id
        return self.context.seeded.sessions[name]

    def sessions(self, key: str) -> list[str]:
        return [self.session(str(name)) for name in self.case_input.get(key, [])]

    def require_registry(self) -> RecordingRegistry:
        if self.registry is None:
            raise AssertionError("the case builds no completion registry")
        return self.registry

    def registry_state(self) -> dict[str, Any]:
        """The registry's registrations, results and subscribers for the case's ids."""
        registry = self.registry
        if registry is None:
            return {"registered": [], "results": {}, "subscribers": {}}
        ids = list(dict.fromkeys((self.completion_id, RUN_ID)))
        return {
            "registered": [item for item in ids if registry.is_registered(item)],
            "results": {
                item: result for item in ids if (result := registry.get_result(item)) is not None
            },
            "subscribers": {
                item: subscribers for item in ids if (subscribers := registry.get_subscribers(item))
            },
        }

    def _alias_key(self, value: object) -> str:
        return self.context.seeded.aliases.get(str(value), str(value))

    def rows(self) -> dict[str, list[dict[str, Any]]]:
        """The rows of the tables a completion touches, in a seed-independent order."""
        db = self.db
        snapshot: dict[str, list[dict[str, Any]]] = {}
        runs = db.fetchall(
            f"SELECT {', '.join(_RUN_COLUMNS)} FROM agent_runs ORDER BY created_at, id", ()
        )
        snapshot["agent_runs"] = [
            {column: _decoded(column, row[column]) for column in _RUN_COLUMNS} for row in runs
        ]
        sessions = db.fetchall(
            f"SELECT {', '.join(_SESSION_COLUMNS)} FROM sessions"
            " ORDER BY created_at, seq_num NULLS LAST, id",
            (),
        )
        snapshot["sessions"] = [
            {column: row[column] for column in _SESSION_COLUMNS} for row in sessions
        ]
        terminals = db.fetchall(
            f"SELECT {', '.join(_TERMINAL_COLUMNS)} FROM terminals ORDER BY created_at, id", ()
        )
        snapshot["terminals"] = [
            {column: row[column] for column in _TERMINAL_COLUMNS} for row in terminals
        ]
        subscribers = [
            {"completion_id": row["completion_id"], "session_id": row["session_id"]}
            for row in db.fetchall(
                "SELECT completion_id, session_id FROM completion_subscribers", ()
            )
        ]
        snapshot["completion_subscribers"] = sorted(
            subscribers,
            key=lambda row: (
                self._alias_key(row["completion_id"]),
                self._alias_key(row["session_id"]),
            ),
        )
        messages = [
            {
                **{column: row[column] for column in _MESSAGE_COLUMNS},
                "metadata": row["metadata_json"],
            }
            for row in db.fetchall(
                f"SELECT {', '.join(_MESSAGE_COLUMNS)}, metadata_json FROM inter_session_messages",
                (),
            )
        ]
        snapshot["inter_session_messages"] = sorted(
            messages,
            key=lambda row: (
                self._alias_key(row["to_session"]),
                str(row["content"]),
                json.dumps(row["metadata"], sort_keys=True, default=str),
            ),
        )
        for table in self.tables:
            columns, order = _EXTRA_TABLES[table]
            rows = db.fetchall(f"SELECT {', '.join(columns)} FROM {table} ORDER BY {order}", ())
            snapshot[table] = [{column: row[column] for column in columns} for row in rows]
        return snapshot


def _seed_run(world: World, spec: Mapping[str, Any]) -> None:
    context = world.context
    seeded = context.seeded
    status = str(spec.get("status", "running"))
    seeded.alias(RUN_ID, "run")
    if spec.get("terminal"):
        runtime = KillRecordingRuntime(calls=context.calls, snapshot_text=LOCAL_PANE)
        world.runner = local_services(context, runtime)
        seed_local_run(context, runtime)
        return
    if status == "missing":
        return
    runs = LocalAgentRunManager(context.db)
    child = spec.get("child")
    runs.create(
        parent_session_id=seeded.parent_session_id,
        provider=str(spec.get("provider", "claude")),
        prompt="Run the synthetic completion",
        agent_name="synthetic-agent",
        run_id=RUN_ID,
        machine_id=LOCAL_MACHINE_ID,
        child_session_id=None if child is None else world.session(str(child)),
    )
    if status == "pending":
        return
    runs.start(RUN_ID)
    if status == "success":
        runs.complete(RUN_ID)
    elif status == "error":
        runs.fail(RUN_ID, error="synthetic failure")
    elif status == "cancelled":
        runs.cancel(RUN_ID, terminal_reason="user_cancelled")


def _seed_stored_terminal(world: World, state: str) -> None:
    """A terminal row bound to the run in ``state`` (``pending``, ``live`` or ``exited``).

    The row is created pending and promoted live; an exited row is then set by SQL, so
    seeding passes no terminal state-machine edge a case could break.
    """
    if state not in {"pending", "live", "exited"}:
        raise ValueError(f"unknown stored terminal state {state!r}")
    context = world.context
    seeded = context.seeded
    terminals = TerminalManager(context.db)
    terminals.create_pending(
        seeded.alias(TERMINAL_ID, "terminal"),
        seeded.project_id,
        "native",
        "gobby",
        "synthetic-spawn-key",
        machine_id=LOCAL_MACHINE_ID,
        agent_run_id=RUN_ID,
    )
    if state != "pending":
        terminals.promote_to_live(
            TERMINAL_ID,
            locator={"host_terminal_id": HOST_TERMINAL_ID},
            locator_key="synthetic-locator",
            host_epoch=FakeRuntime().host_epoch,
        )
    if state == "exited":
        context.db.execute("UPDATE terminals SET state = 'exited' WHERE id = %s", (TERMINAL_ID,))
    context.db.execute(
        "UPDATE agent_runs SET terminal_id = %s WHERE id = %s", (TERMINAL_ID, RUN_ID)
    )


def _seed_stored_run(world: World, spec: Mapping[str, Any]) -> None:
    """One run written straight to storage in its final state, through no lifecycle method.

    The run is created pending and its status, terminal reason and ages are then set by SQL,
    so seeding never passes a lifecycle seam a case breaks. Ages count back from the
    database clock, which the stale-run sweeps compare against.
    """
    context = world.context
    db = context.db
    seeded = context.seeded
    seeded.alias(RUN_ID, "run")
    child = spec.get("child")
    child_id = None if child is None else world.session(str(child))
    LocalAgentRunManager(db).create(
        parent_session_id=seeded.parent_session_id,
        provider="claude",
        prompt="Run the synthetic lifecycle",
        agent_name="synthetic-agent",
        run_id=RUN_ID,
        machine_id=MACHINES[str(spec.get("machine", "local"))],
        child_session_id=child_id,
        timeout_seconds=spec.get("timeout_seconds"),
        resume_metadata_json=spec.get("resume_metadata"),
    )
    status = str(spec.get("status", "running"))
    age = int(spec.get("age_minutes", 0))
    db.execute(
        """
        UPDATE agent_runs
        SET status = %s,
            terminal_reason = %s,
            created_at = NOW() - (%s * INTERVAL '1 minute'),
            updated_at = NOW() - (%s * INTERVAL '1 minute'),
            started_at = CASE WHEN %s = 'pending' THEN NULL
                ELSE NOW() - (%s * INTERVAL '1 minute') END
        WHERE id = %s
        """,
        (status, spec.get("terminal_reason"), age, age, status, age, RUN_ID),
    )
    if child_id is not None:
        db.execute(
            """
            UPDATE sessions
            SET agent_run_id = %s, updated_at = NOW() - (%s * INTERVAL '1 minute')
            WHERE id = %s
            """,
            (RUN_ID, int(spec.get("child_age_minutes", 0)), child_id),
        )
    if "terminal" in spec:
        _seed_stored_terminal(world, str(spec["terminal"]))


def wake_callback(world: World) -> WakeCallback:
    """The registry's wake collaborator: a real dispatcher or scripted outcomes, logged."""
    case_input = world.case_input
    calls = world.calls
    if case_input.get("wake", "dispatcher") == "scripted":
        # A session's outcome is one answer for every wake, or a list answered in order whose
        # last entry answers every later wake.
        outcomes = {
            world.session(str(name)): [
                dict(entry) for entry in (outcome if isinstance(outcome, list) else [outcome])
            ]
            for name, outcome in dict(case_input.get("wake_outcomes", {})).items()
        }

        async def inner(session_id: str, message: str, result: dict[str, Any]) -> object:
            answers = outcomes.get(session_id, [{"ism_persisted": True}])
            return dict(answers.pop(0) if len(answers) > 1 else answers[0])

    else:
        messages: InterSessionMessageManager
        if case_input.get("persist") == "fails":
            failing = FailingMessages(world.db)
            failing.calls = calls
            messages = failing
        else:
            messages = InterSessionMessageManager(world.db)
        dispatcher = WakeDispatcher(session_manager=SessionManager(world.db), ism_manager=messages)

        async def inner(session_id: str, message: str, result: dict[str, Any]) -> object:
            return await dispatcher.wake(session_id, message, result)

    gate = world.gate

    async def wake(session_id: str, message: str, result: dict[str, Any]) -> object:
        calls.record("wake", "wake", (session_id, message))
        if gate is not None:
            await gate.pass_through()
        return await inner(session_id, message, result)

    return wake


def build_world(context: CaseContext, case_input: Mapping[str, Any], completion_id: str) -> World:
    """Seed the case's run, sessions and subscribers and build its registry."""
    world = World(context=context, case_input=case_input, completion_id=completion_id)
    seeded = context.seeded
    for index, name in enumerate(case_input.get("absent_sessions", []), start=1):
        absent = f"{ABSENT_SESSION_BASE}{index:02d}"
        seeded.sessions[str(name)] = seeded.alias(absent, f"session:{name}")
    if "run" in case_input:
        _seed_run(world, case_input["run"])
    if "stored_run" in case_input:
        _seed_stored_run(world, case_input["stored_run"])
    if case_input.get("hold_first_wake"):
        world.gate = WakeGate()
    if case_input.get("registry", True):
        callback = None if case_input.get("wake") == "none" else wake_callback(world)
        world.registry = RecordingRegistry(
            context.calls, callback, case_input.get("registry_fails", ())
        )
        registered = world.sessions("registered")
        if registered:
            world.registry.register(
                completion_id, registered, continuation_prompt=case_input.get("continuation_prompt")
            )
    durable = world.sessions("durable")
    if durable:
        CompletionSubscriberManager(context.db).add_completion_subscribers(completion_id, durable)
    return world


@contextlib.contextmanager
def removals_logged(calls: CallLog, failures: int = 0) -> Iterator[None]:
    """Log each durable subscriber removal around the functions the modules hold now.

    The first ``failures`` removals are logged with outcome ``failed`` and raise instead.
    """
    left = [failures]
    with contextlib.ExitStack() as stack:
        for module in (completion_subscribers, agents_query_tools):
            original = module.remove_agent_completion_subscribers

            def logged(
                *,
                db: Any,
                run_id: str,
                session_ids: list[str] | None = None,
                _inner: Any = original,
            ) -> None:
                kwargs = {"run_id": run_id, "session_ids": session_ids}
                if left[0] > 0:
                    left[0] -= 1
                    calls.record("subscribers", REMOVE_SUBSCRIBERS, (), kwargs, outcome="failed")
                    raise RuntimeError("synthetic subscriber removal failure")
                calls.record("subscribers", REMOVE_SUBSCRIBERS, (), kwargs)
                _inner(db=db, run_id=run_id, session_ids=session_ids)

            stack.enter_context(
                mock.patch.object(module, "remove_agent_completion_subscribers", logged)
            )
        yield
