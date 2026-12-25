"""The hook barrier and readiness recovery ops, served through the worker facade.

Every op runs through ``WorkerFacade.handle`` with the real op table, as the native
recovery driver calls it. The runner each op reads is the owner the synthetic create
hands to its phase scopes.
"""

from __future__ import annotations

import inspect
import json
import logging
from collections import Counter
from collections.abc import Callable, Coroutine, Mapping
from contextlib import nullcontext
from dataclasses import dataclass, field
from pathlib import Path
from types import SimpleNamespace
from typing import Any, Literal, NotRequired, TypedDict, cast
from unittest.mock import AsyncMock, patch

import pytest
from psycopg.types.json import Jsonb

from gobby.hooks.inbox import HookInboxBarrierResult
from gobby.runner_hook_replay import HookReplayBarrierOutcome, classify_hook_replay_barrier
from gobby.storage.agents import LocalAgentRunManager
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.sessions import SessionManager
from gobby.utils.machine_id import require_machine_id
from gobby.worker import recovery
from gobby.worker.facade import WorkerFacade
from gobby.worker.gate import phase_scope
from gobby.worker.ops import OPS, resolve
from gobby.worker.phase_ids import InitPhase

pytestmark = pytest.mark.unit

CREDENTIAL = "recovery-barrier-credential"
GENERATION = 11
_DRAIN = "gobby.hooks.inbox.drain_hook_inbox_barrier"
_HORIZON_MS = 1_700_000_000_000
_RUN_ID = "ac314d27-4314-5fe3-a0ab-01645086e137"
_OTHER_RUN_ID = "bd425e38-5425-4fe4-b1bc-12756197f248"
_CHILD_ID = "019fac30-b716-73c2-934e-7d4fb8aa42d1"
_ORDINARY_ID = "019fac30-b716-73c2-934e-7d4fb8aa42d0"
_FAILED_READ = "run lookup failed"
_READY_FAILURE = "Restart recovery failed; lifecycle admission remains closed"

FenceWrites = list[tuple[str, tuple[tuple[str, object], ...]]]


@dataclass
class FakeRun:
    id: str
    status: str
    child_session_id: str | None = None
    resume_metadata_json: dict[str, Any] = field(default_factory=dict)


class FakeRunStorage:
    """Agent-run storage whose fence write merges into the stored run, as the real one does."""

    def __init__(self, runs: tuple[FakeRun, ...], *, failing_from: Mapping[str, int]) -> None:
        self.runs = {run.id: run for run in runs}
        self.reads: list[str] = []
        self.fence_writes: FenceWrites = []
        self._failing_from = dict(failing_from)

    def get(self, run_id: str) -> FakeRun | None:
        self.reads.append(run_id)
        first_failing = self._failing_from.get(run_id)
        if first_failing is not None and self.reads.count(run_id) >= first_failing:
            raise RuntimeError(_FAILED_READ)
        return self.runs.get(run_id)

    def merge_resume_metadata(self, run_id: str, metadata: Mapping[str, object]) -> None:
        self.fence_writes.append((run_id, tuple(sorted(metadata.items()))))
        run = self.runs.get(run_id)
        if run is not None:
            run.resume_metadata_json.update(metadata)


@dataclass(frozen=True)
class World:
    """The rows one runner starts from. Each build gives fresh, identical state."""

    runs: tuple[tuple[str, str, str | None], ...] = ()
    sessions: tuple[tuple[str, str | None], ...] = ()
    failing_from: tuple[tuple[str, int], ...] = ()

    def build(self) -> tuple[Any, FakeRunStorage]:
        """A runner stand-in (typed ``Any``, as the op's owner is) and its run storage."""
        storage = FakeRunStorage(
            tuple(FakeRun(run_id, status, child) for run_id, status, child in self.runs),
            failing_from=dict(self.failing_from),
        )
        stored = {
            session_id: SimpleNamespace(agent_run_id=run) for session_id, run in self.sessions
        }
        session_manager = SimpleNamespace(get=stored.get) if self.sessions else None
        runner = SimpleNamespace(
            agent_runner=SimpleNamespace(run_storage=storage),
            session_manager=session_manager,
        )
        return runner, storage


@dataclass(frozen=True)
class QueuedCase:
    world: World
    result: HookInboxBarrierResult
    outcome: HookReplayBarrierOutcome
    reply: dict[str, object] | None
    no_reread: bool = False


def _timed_out(
    run_ids: tuple[str, ...] = (), session_ids: tuple[str, ...] = ()
) -> HookInboxBarrierResult:
    return HookInboxBarrierResult(1, True, run_ids, session_ids, 2, 3, 4)


def _reply(
    *,
    settled: bool,
    safe: bool,
    excluded: list[str],
    queued_runs: list[str],
    queued_sessions: list[str],
) -> dict[str, object]:
    return {
        "settled": settled,
        "session_recovery_safe": safe,
        "excluded_session_ids": excluded,
        "queued_run_ids": queued_runs,
        "queued_session_ids": queued_sessions,
    }


QUEUED_CASES: dict[str, QueuedCase] = {
    "settled": QueuedCase(
        world=World(runs=((_RUN_ID, "success", _CHILD_ID),)),
        result=_timed_out((_RUN_ID, _OTHER_RUN_ID)),
        outcome=HookReplayBarrierOutcome(settled=True, session_recovery_safe=True),
        reply=_reply(settled=True, safe=True, excluded=[], queued_runs=[], queued_sessions=[]),
        no_reread=True,
    ),
    "fenced_active": QueuedCase(
        world=World(runs=((_RUN_ID, "pending", _CHILD_ID),)),
        result=_timed_out((_RUN_ID,)),
        outcome=HookReplayBarrierOutcome(
            settled=False, session_recovery_safe=True, excluded_session_ids=frozenset({_CHILD_ID})
        ),
        reply=_reply(
            settled=False, safe=True, excluded=[_CHILD_ID], queued_runs=[], queued_sessions=[]
        ),
    ),
    "queued": QueuedCase(
        world=World(runs=((_RUN_ID, "queued", _CHILD_ID),)),
        result=_timed_out((_RUN_ID,)),
        outcome=HookReplayBarrierOutcome(
            settled=False, session_recovery_safe=True, excluded_session_ids=frozenset({_CHILD_ID})
        ),
        reply=_reply(
            settled=False,
            safe=True,
            excluded=[_CHILD_ID],
            queued_runs=[_RUN_ID],
            queued_sessions=[_CHILD_ID],
        ),
    ),
    "queued_through_a_session": QueuedCase(
        world=World(runs=((_RUN_ID, "queued", _CHILD_ID),), sessions=((_CHILD_ID, _RUN_ID),)),
        result=_timed_out(session_ids=(_CHILD_ID,)),
        outcome=HookReplayBarrierOutcome(
            settled=False, session_recovery_safe=True, excluded_session_ids=frozenset({_CHILD_ID})
        ),
        reply=_reply(
            settled=False,
            safe=True,
            excluded=[_CHILD_ID],
            queued_runs=[_RUN_ID],
            queued_sessions=[_CHILD_ID],
        ),
    ),
    "queued_without_a_child": QueuedCase(
        world=World(runs=((_RUN_ID, "queued", None),)),
        result=_timed_out((_RUN_ID,)),
        outcome=HookReplayBarrierOutcome(settled=False, session_recovery_safe=True),
        reply=_reply(
            settled=False, safe=True, excluded=[], queued_runs=[_RUN_ID], queued_sessions=[]
        ),
    ),
    "lookup_failed": QueuedCase(
        world=World(runs=((_RUN_ID, "queued", _CHILD_ID),), failing_from=((_RUN_ID, 1),)),
        result=_timed_out((_RUN_ID,)),
        outcome=HookReplayBarrierOutcome(settled=False, session_recovery_safe=False),
        reply=_reply(settled=False, safe=False, excluded=[], queued_runs=[], queued_sessions=[]),
        no_reread=True,
    ),
    "reread_raises": QueuedCase(
        world=World(runs=((_RUN_ID, "queued", _CHILD_ID),), failing_from=((_RUN_ID, 2),)),
        result=_timed_out((_RUN_ID,)),
        outcome=HookReplayBarrierOutcome(
            settled=False, session_recovery_safe=True, excluded_session_ids=frozenset({_CHILD_ID})
        ),
        reply=None,
    ),
}


def _create_for(runner: object) -> Callable[[], Coroutine[Any, Any, object]]:
    async def create() -> object:
        for phase in InitPhase:
            async with phase_scope(phase, runner):
                pass
        return runner

    return create


def _envelope(command: str, body: object) -> bytes:
    request = {
        "protocol_version": 1,
        "generation": GENERATION,
        "operation_id": f"{GENERATION}:{command}",
        "command": command,
        "body": body,
    }
    return json.dumps(request, separators=(",", ":")).encode("utf-8")


async def _send(facade: WorkerFacade, command: str, body: object) -> dict[str, Any]:
    reply: dict[str, Any] = json.loads(await facade.handle(_envelope(command, body)))
    return reply


async def _ready_facade(runner: object) -> WorkerFacade:
    facade = WorkerFacade(credential=CREDENTIAL, create=_create_for(runner))
    handshake = await _send(facade, "handshake", {"credential": CREDENTIAL})
    assert "result" in handshake, handshake
    for phase in InitPhase:
        initialized = await _send(facade, "initialize", {"phase": phase.value})
        assert initialized.get("result", {}).get("status") == "ready", initialized
    return facade


async def _invoke(runner: object, op: str, params: Mapping[str, object]) -> dict[str, Any]:
    facade = await _ready_facade(runner)
    return await _send(facade, "invoke", {"op": op, "params": dict(params)})


def _error_code(reply: Mapping[str, Any]) -> object:
    error = reply.get("error")
    return error.get("code") if isinstance(error, dict) else None


def _classification_params(result: HookInboxBarrierResult) -> dict[str, object]:
    return {
        "replayed": result.replayed,
        "timed_out": result.timed_out,
        "unresolved_run_ids": list(result.unresolved_run_ids),
        "unresolved_session_ids": list(result.unresolved_session_ids),
        "residue_hook_count": result.residue_hook_count,
        "live_hook_count": result.live_hook_count,
        "receipt_count": result.receipt_count,
    }


def _ready_runner(*, shutdown_in_progress: bool) -> SimpleNamespace:
    services = SimpleNamespace(
        shutdown_in_progress=shutdown_in_progress, restart_recovery_ready=False
    )
    return SimpleNamespace(http_server=SimpleNamespace(services=services))


async def test_drain_op_passes_the_horizon_to_the_drain() -> None:
    app = object()
    runner = SimpleNamespace(http_server=SimpleNamespace(app=app))
    drained = HookInboxBarrierResult(2, True, (_RUN_ID,), (_CHILD_ID,), 5, 6, 7)
    drain = AsyncMock(return_value=drained)

    with patch(_DRAIN, new=drain):
        reply = await _invoke(
            runner, "recovery.hook_inbox_drain", {"restart_horizon_ms": _HORIZON_MS}
        )

    assert reply.get("result") == {
        "_type": "HookInboxBarrierResult",
        "replayed": 2,
        "timed_out": True,
        "unresolved_run_ids": [_RUN_ID],
        "unresolved_session_ids": [_CHILD_ID],
        "residue_hook_count": 5,
        "live_hook_count": 6,
        "receipt_count": 7,
    }, reply
    drain.assert_awaited_once_with(app, timeout_seconds=5.0, restart_horizon_ms=_HORIZON_MS)
    assert drain.await_args is not None
    assert type(drain.await_args.kwargs["restart_horizon_ms"]) is int


async def test_drain_op_refuses_a_missing_horizon() -> None:
    runner = SimpleNamespace(http_server=SimpleNamespace(app=object()))
    drain = AsyncMock(return_value=HookInboxBarrierResult(0, False, (), ()))

    with patch(_DRAIN, new=drain):
        reply = await _invoke(runner, "recovery.hook_inbox_drain", {})

    assert _error_code(reply) == "invalid_request", reply
    drain.assert_not_awaited()


async def test_classification_op_takes_the_drain_fields() -> None:
    world = World(
        runs=((_RUN_ID, "pending", _CHILD_ID), (_OTHER_RUN_ID, "success", None)),
        sessions=((_ORDINARY_ID, None),),
    )
    result = HookInboxBarrierResult(4, True, (_RUN_ID, _OTHER_RUN_ID), (_ORDINARY_ID,), 8, 9, 10)
    direct_runner, direct_storage = world.build()
    outcome = await classify_hook_replay_barrier(direct_runner, result)
    runner, storage = world.build()

    reply = await _invoke(
        runner, "recovery.hook_barrier_classification", _classification_params(result)
    )

    answer = reply.get("result")
    assert isinstance(answer, dict), reply
    outcome_keys = ("settled", "session_recovery_safe", "excluded_session_ids")
    assert {key: answer.get(key) for key in outcome_keys} == {
        "settled": outcome.settled,
        "session_recovery_safe": outcome.session_recovery_safe,
        "excluded_session_ids": sorted(outcome.excluded_session_ids),
    }
    assert sorted(storage.fence_writes) == sorted(direct_storage.fence_writes)
    assert storage.runs[_RUN_ID].resume_metadata_json == {"reconciliation_pending": True}


@pytest.mark.parametrize("case", list(QUEUED_CASES.values()), ids=list(QUEUED_CASES))
async def test_classification_op_reports_the_queued_set(case: QueuedCase) -> None:
    direct_runner, direct_storage = case.world.build()
    assert await classify_hook_replay_barrier(direct_runner, case.result) == case.outcome
    runner, storage = case.world.build()

    reply = await _invoke(
        runner, "recovery.hook_barrier_classification", _classification_params(case.result)
    )

    if case.reply is None:
        assert _error_code(reply) == "op_failed", reply
    else:
        assert reply.get("result") == case.reply, reply
    assert sorted(storage.fence_writes) == sorted(direct_storage.fence_writes)
    if case.no_reread:
        assert Counter(storage.reads) == Counter(direct_storage.reads)


class _SharedRun(TypedDict):
    status: str
    child_session_id: str
    metadata: dict[str, object]


class _SharedDrain(TypedDict):
    replayed: int
    timed_out: bool
    unresolved_run_ids: list[str]
    unresolved_session_ids: list[str]
    residue_hook_count: int
    live_hook_count: int
    receipt_count: int


class _SharedOutcome(TypedDict):
    settled: bool
    session_recovery_safe: bool
    excluded_session_ids: list[str]
    queued_run_ids: list[str]
    queued_session_ids: list[str]


class _SharedCase(TypedDict):
    name: str
    drain: _SharedDrain
    expected: _SharedOutcome
    fences: dict[str, dict[str, object]]
    lookup_fault: NotRequired[Literal["session", "run"]]
    python_expected: NotRequired[_SharedOutcome]


class _SharedCases(TypedDict):
    ids: dict[str, str]
    runs: dict[str, _SharedRun]
    sessions: dict[str, str | None]
    cases: list[_SharedCase]


_SHARED_CASES = cast(
    _SharedCases,
    json.loads(
        (Path(__file__).parents[1] / "fixtures" / "hook_barrier_classification.json").read_text(
            encoding="utf-8",
        )
    ),
)


def _seed_shared_cases(db: HubDatabase, project_id: str) -> None:
    ids = _SHARED_CASES["ids"]
    machine = require_machine_id()
    with db.transaction() as conn:
        for alias in _SHARED_CASES["sessions"]:
            conn.execute(
                """
                INSERT INTO sessions (id, external_id, machine_id, source, project_id)
                VALUES (%s, %s, %s, 'codex', %s)
                """,
                (ids[alias], alias, machine, project_id),
            )
        for alias, run in _SHARED_CASES["runs"].items():
            conn.execute(
                """
                INSERT INTO agent_runs
                (id, machine_id, parent_session_id, child_session_id, provider, status, prompt,
                 resume_metadata_json)
                VALUES (%s, %s, %s, %s, 'codex', %s, 'fixture', %s)
                """,
                (
                    ids[alias],
                    machine,
                    ids["ordinary"],
                    ids[run["child_session_id"]],
                    run["status"],
                    Jsonb(run["metadata"]),
                ),
            )
        for alias, run_alias in _SHARED_CASES["sessions"].items():
            if run_alias is not None:
                conn.execute(
                    "UPDATE sessions SET agent_run_id = %s WHERE id = %s",
                    (ids[run_alias], ids[alias]),
                )


@pytest.mark.parametrize(
    "case", _SHARED_CASES["cases"], ids=[c["name"] for c in _SHARED_CASES["cases"]]
)
async def test_python_classifier_oracle(
    case: _SharedCase,
    temp_db: HubDatabase,
    sample_project: dict[str, Any],
) -> None:
    _seed_shared_cases(temp_db, cast(str, sample_project["id"]))
    ids = _SHARED_CASES["ids"]
    storage = LocalAgentRunManager(temp_db)
    sessions = SessionManager(temp_db)
    runner = SimpleNamespace(
        agent_runner=SimpleNamespace(run_storage=storage), session_manager=sessions
    )
    drain = case["drain"]
    params = dict(drain)
    params.update(
        unresolved_session_ids=[ids[alias] for alias in drain["unresolved_session_ids"]],
        unresolved_run_ids=[ids[alias] for alias in drain["unresolved_run_ids"]],
    )

    lookup_target = {"session": sessions, "run": storage}.get(case.get("lookup_fault", ""))
    fault = (
        patch.object(lookup_target, "get", side_effect=RuntimeError("fixture lookup error"))
        if lookup_target is not None
        else nullcontext()
    )
    with fault:
        reply = await _invoke(runner, "recovery.hook_barrier_classification", params)

    # The legacy run store binds malformed IDs to a UUID column and its lookup raises.
    expected = case.get("python_expected", case["expected"])
    assert reply.get("result") == {
        "settled": expected["settled"],
        "session_recovery_safe": expected["session_recovery_safe"],
        "excluded_session_ids": [ids[alias] for alias in expected["excluded_session_ids"]],
        "queued_run_ids": [ids[alias] for alias in expected["queued_run_ids"]],
        "queued_session_ids": [ids[alias] for alias in expected["queued_session_ids"]],
    }
    for alias, seed in _SHARED_CASES["runs"].items():
        actual = storage.get(ids[alias])
        assert actual is not None
        assert actual.status == seed["status"]
        assert actual.resume_metadata_json == case["fences"].get(alias, seed["metadata"])


async def test_ready_op_sets_the_flag_unless_shutdown() -> None:
    runner = _ready_runner(shutdown_in_progress=False)

    reply = await _invoke(runner, "recovery.restart_recovery_ready", {"failed_steps": []})

    assert reply.get("result") is True, reply
    assert runner.http_server.services.restart_recovery_ready is True


async def test_ready_op_leaves_the_flag_during_shutdown() -> None:
    runner = _ready_runner(shutdown_in_progress=True)

    reply = await _invoke(runner, "recovery.restart_recovery_ready", {"failed_steps": []})

    assert reply.get("result") is False, reply
    assert runner.http_server.services.restart_recovery_ready is False


async def test_ready_op_without_services_returns_false() -> None:
    reply = await _invoke(
        SimpleNamespace(), "recovery.restart_recovery_ready", {"failed_steps": []}
    )

    assert reply.get("result") is False, reply


async def test_ready_op_with_failed_steps_leaves_the_flag_and_logs_the_failure(
    caplog: pytest.LogCaptureFixture,
) -> None:
    runner = _ready_runner(shutdown_in_progress=False)

    with caplog.at_level(logging.ERROR, logger=recovery.__name__):
        reply = await _invoke(
            runner, "recovery.restart_recovery_ready", {"failed_steps": ["hook_inbox_drain"]}
        )

    assert reply.get("result") is False, reply
    assert runner.http_server.services.restart_recovery_ready is False
    failures = [
        record.getMessage()
        for record in caplog.records
        if record.levelno == logging.ERROR and _READY_FAILURE in record.getMessage()
    ]
    assert len(failures) == 1, caplog.text
    assert "hook_inbox_drain" in failures[0]


async def test_ready_op_leaves_the_flag_false_when_the_periodic_monitor_is_not_admittable() -> None:
    runner = _ready_runner(shutdown_in_progress=False)

    reply = await _invoke(
        runner,
        "recovery.restart_recovery_ready",
        {"failed_steps": ["periodic_monitor_not_admittable"]},
    )

    assert reply.get("result") is False, reply
    assert runner.http_server.services.restart_recovery_ready is False


def test_recovery_ops_take_keyword_only_params() -> None:
    public = {
        name: function
        for name, function in inspect.getmembers(recovery, inspect.isfunction)
        if function.__module__ == recovery.__name__ and not name.startswith("_")
    }
    kinds = {
        name: {parameter.kind for parameter in inspect.signature(function).parameters.values()}
        for name, function in public.items()
    }
    registered = {name: op for name, op in OPS.items() if name.startswith("recovery.")}

    assert public
    assert {name: found - {inspect.Parameter.KEYWORD_ONLY} for name, found in kinds.items()} == {
        name: set() for name in public
    }
    assert registered, "no recovery op is registered"
    assert {op.func.partition(":")[0] for op in registered.values()} == {recovery.__name__}
    assert {name: resolve(op) for name, op in registered.items()} == {
        name: public[op.func.partition(":")[2]] for name, op in registered.items()
    }
