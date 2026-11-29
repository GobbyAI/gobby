"""The hook replay barrier's drain and classification entry points equal the one barrier.

Each case rebuilds a barrier case of ``TestReclassifyReconciliationPendingRuns`` in
``tests/test_runner_lifecycle_restart_replay.py`` as a runner factory and the drain
result it is handed, so the one barrier and the split composition run on fresh,
identical state.
"""

from __future__ import annotations

import logging
from collections.abc import Callable
from dataclasses import dataclass
from types import SimpleNamespace
from typing import Any
from unittest.mock import AsyncMock, MagicMock, patch

import pytest

from gobby.hooks.inbox import HookInboxBarrierResult
from gobby.runner_hook_replay import (
    HookReplayBarrierOutcome,
    _run_agent_hook_replay_barrier,
    classify_hook_replay_barrier,
    drain_restart_hook_inbox,
)

pytestmark = pytest.mark.unit

_DRAIN = "gobby.hooks.inbox.drain_hook_inbox_barrier"
_RUN_ID = "ac314d27-4314-5fe3-a0ab-01645086e137"
_OTHER_RUN_ID = "bd425e38-5425-4fe4-b1bc-12756197f248"
_THIRD_RUN_ID = "ce536f49-6536-4ff5-c2bc-23867208f359"
_ORDINARY_ID = "019fac30-b716-73c2-934e-7d4fb8aa42d0"
_ACTIVE_CHILD_ID = "019fac30-b716-73c2-934e-7d4fb8aa42d1"
_UNKNOWN_CHILD_ID = "019fac30-b716-73c2-934e-7d4fb8aa42d2"
_PENDING_CHILD_ID = "019fac30-b716-73c2-934e-7d4fb8aa42d3"
_HORIZON_MS = 1_700_000_000_000
_FENCE = {"reconciliation_pending": True}

FenceWrites = list[tuple[str, tuple[tuple[str, object], ...]]]
RunnerFactory = Callable[[], tuple[Any, SimpleNamespace]]


@dataclass(frozen=True)
class BarrierCase:
    """One barrier case: a fresh runner, the drain's result and the one barrier's answer."""

    build: RunnerFactory
    result: HookInboxBarrierResult
    expected: HookReplayBarrierOutcome
    fenced: tuple[str, ...] = ()
    timeout_seconds: float = 5.0


def _storage(get: MagicMock | None = None) -> SimpleNamespace:
    return SimpleNamespace(
        get=get if get is not None else MagicMock(),
        merge_resume_metadata=MagicMock(),
        cancel=MagicMock(),
    )


def _runner(run_storage: SimpleNamespace) -> SimpleNamespace:
    return SimpleNamespace(
        agent_runner=SimpleNamespace(run_storage=run_storage),
        http_server=SimpleNamespace(app=object()),
        session_manager=None,
    )


def _ordinary_sessions() -> SimpleNamespace:
    return SimpleNamespace(get=MagicMock(return_value=SimpleNamespace(agent_run_id=None)))


def _fence_writes(run_storage: SimpleNamespace) -> FenceWrites:
    calls = run_storage.merge_resume_metadata.call_args_list
    return sorted((call.args[0], tuple(sorted(call.args[1].items()))) for call in calls)


def _plain() -> tuple[Any, SimpleNamespace]:
    run_storage = _storage()
    return _runner(run_storage), run_storage


def _no_agent_services() -> tuple[Any, SimpleNamespace]:
    runner, run_storage = _plain()
    runner.agent_runner = None
    return runner, run_storage


def _ordinary_session() -> tuple[Any, SimpleNamespace]:
    runner, run_storage = _plain()
    runner.session_manager = _ordinary_sessions()
    return runner, run_storage


def _every_session_class(get_side_effect: object) -> RunnerFactory:
    def build() -> tuple[Any, SimpleNamespace]:
        run_storage = _storage(MagicMock(side_effect=get_side_effect))
        runner = _runner(run_storage)
        runner.session_manager = _ordinary_sessions()
        return runner, run_storage

    return build


def _session_classes_runs() -> dict[str, SimpleNamespace]:
    return {
        _RUN_ID: SimpleNamespace(id=_RUN_ID, status="running", child_session_id=_ACTIVE_CHILD_ID),
        _OTHER_RUN_ID: SimpleNamespace(
            id=_OTHER_RUN_ID, status="recovering", child_session_id=_UNKNOWN_CHILD_ID
        ),
    }


def _stored_run(stored: SimpleNamespace | None) -> RunnerFactory:
    def build() -> tuple[Any, SimpleNamespace]:
        run_storage = _storage(MagicMock(return_value=stored))
        return _runner(run_storage), run_storage

    return build


def _active_and_cancelled(active_status: str) -> RunnerFactory:
    def build() -> tuple[Any, SimpleNamespace]:
        runs = {
            _RUN_ID: SimpleNamespace(id=_RUN_ID, status=active_status),
            _OTHER_RUN_ID: SimpleNamespace(id=_OTHER_RUN_ID, status="cancelled"),
        }
        run_storage = _storage(MagicMock(side_effect=runs.get))
        return _runner(run_storage), run_storage

    return build


def _http_bound() -> tuple[Any, SimpleNamespace]:
    runner, run_storage = _plain()
    runner.http_bound_at_ms = _HORIZON_MS
    return runner, run_storage


def _http_bound_running_run() -> tuple[Any, SimpleNamespace]:
    # A live drain owns the lock and settles every residue hook, so the barrier queued
    # behind it replays nothing of its own and finds no residue left.
    run_storage = _storage(MagicMock(return_value=SimpleNamespace(id=_RUN_ID, status="running")))
    runner = _runner(run_storage)
    runner.http_bound_at_ms = _HORIZON_MS
    return runner, run_storage


def _lookup_failure() -> tuple[Any, SimpleNamespace]:
    run_storage = _storage(MagicMock(side_effect=RuntimeError("storage unavailable")))
    return _runner(run_storage), run_storage


def _result(
    replayed: int,
    timed_out: bool,
    run_ids: tuple[str, ...] = (),
    session_ids: tuple[str, ...] = (),
) -> HookInboxBarrierResult:
    return HookInboxBarrierResult(
        replayed=replayed,
        timed_out=timed_out,
        unresolved_run_ids=run_ids,
        unresolved_session_ids=session_ids,
    )


SAFE = HookReplayBarrierOutcome(settled=True, session_recovery_safe=True)
_SESSION_CLASS_IDS = (_RUN_ID, _OTHER_RUN_ID)

BARRIER_CASES = [
    pytest.param(
        BarrierCase(_plain, _result(3, True), SAFE),
        id="timeout-without-identities-with-agent-services",
    ),
    pytest.param(
        BarrierCase(_no_agent_services, _result(3, True), SAFE),
        id="timeout-without-identities-without-agent-services",
    ),
    pytest.param(
        BarrierCase(
            _ordinary_session,
            _result(2, True, session_ids=(_ORDINARY_ID,)),
            HookReplayBarrierOutcome(True, True, frozenset({_ORDINARY_ID})),
        ),
        id="timeout-session-without-agent-run",
    ),
    pytest.param(
        BarrierCase(
            _every_session_class(lambda run_id: _session_classes_runs().get(run_id)),
            _result(0, True, _SESSION_CLASS_IDS, (_ORDINARY_ID,)),
            HookReplayBarrierOutcome(
                False, True, frozenset({_ORDINARY_ID, _ACTIVE_CHILD_ID, _UNKNOWN_CHILD_ID})
            ),
            fenced=(_RUN_ID,),
        ),
        id="every-unresolved-session-class",
    ),
    pytest.param(
        BarrierCase(
            _every_session_class(RuntimeError("lookup unavailable")),
            _result(0, True, _SESSION_CLASS_IDS, (_ORDINARY_ID,)),
            HookReplayBarrierOutcome(False, False, frozenset({_ORDINARY_ID})),
        ),
        id="every-unresolved-session-class-lookup-failure",
    ),
    pytest.param(
        BarrierCase(
            _no_agent_services,
            _result(0, True, run_ids=(_RUN_ID,)),
            HookReplayBarrierOutcome(False, False),
        ),
        id="identities-without-agent-services",
    ),
    pytest.param(
        BarrierCase(
            _plain,
            _result(0, True, session_ids=(_ORDINARY_ID,)),
            HookReplayBarrierOutcome(True, False),
        ),
        id="identities-without-session-services",
    ),
    pytest.param(
        BarrierCase(
            _stored_run(SimpleNamespace(status="success")),
            _result(0, True, run_ids=(_RUN_ID,)),
            SAFE,
        ),
        id="terminal-only",
    ),
    pytest.param(
        BarrierCase(_stored_run(None), _result(0, True, run_ids=(_RUN_ID,)), SAFE),
        id="missing-only",
    ),
    pytest.param(
        BarrierCase(
            _active_and_cancelled("pending"),
            _result(0, True, run_ids=(_RUN_ID, _OTHER_RUN_ID)),
            HookReplayBarrierOutcome(False, True),
            fenced=(_RUN_ID,),
            timeout_seconds=1.0,
        ),
        id="fences-pending-run-without-cancelling",
    ),
    pytest.param(
        BarrierCase(
            _active_and_cancelled("running"),
            _result(0, True, run_ids=(_RUN_ID, _OTHER_RUN_ID)),
            HookReplayBarrierOutcome(False, True),
            fenced=(_RUN_ID,),
            timeout_seconds=1.0,
        ),
        id="fences-running-run-without-cancelling",
    ),
    pytest.param(
        BarrierCase(_http_bound, _result(0, False), SAFE),
        id="http-bound-horizon",
    ),
    pytest.param(
        BarrierCase(_http_bound, _result(17, False), SAFE),
        id="progressing-backlog-settles",
    ),
    pytest.param(
        BarrierCase(_http_bound_running_run, _result(0, False), SAFE),
        id="replay-progress-behind-a-live-drain-settles-without-fencing",
    ),
    pytest.param(
        BarrierCase(
            _lookup_failure,
            _result(0, True, run_ids=(_RUN_ID,)),
            HookReplayBarrierOutcome(False, False),
        ),
        id="lookup-failure-unclassified",
    ),
]


@pytest.mark.asyncio
@pytest.mark.parametrize("case", BARRIER_CASES)
async def test_split_composition_equals_one_barrier(case: BarrierCase) -> None:
    one_runner, one_storage = case.build()
    with patch(_DRAIN, new=AsyncMock(return_value=case.result)):
        one = await _run_agent_hook_replay_barrier(one_runner, timeout_seconds=case.timeout_seconds)
    assert one == case.expected
    assert [run_id for run_id, _ in _fence_writes(one_storage)] == list(case.fenced)

    split_runner, split_storage = case.build()
    horizon = getattr(split_runner, "http_bound_at_ms", None)
    with patch(_DRAIN, new=AsyncMock(return_value=case.result)):
        drained = await drain_restart_hook_inbox(
            split_runner,
            restart_horizon_ms=horizon if isinstance(horizon, int) else None,
            timeout_seconds=case.timeout_seconds,
        )
        split = await classify_hook_replay_barrier(split_runner, drained)

    assert split == one
    assert _fence_writes(split_storage) == _fence_writes(one_storage)


@pytest.mark.asyncio
@pytest.mark.parametrize("horizon", [_HORIZON_MS, None], ids=["bound-horizon", "no-horizon"])
async def test_drain_passes_horizon_and_timeout_kwargs(horizon: int | None) -> None:
    runner, _ = _plain()
    drained = _result(4, False)
    drain = AsyncMock(return_value=drained)

    with patch(_DRAIN, new=drain):
        result = await drain_restart_hook_inbox(
            runner, restart_horizon_ms=horizon, timeout_seconds=1.5
        )

    drain.assert_awaited_once_with(
        runner.http_server.app, timeout_seconds=1.5, restart_horizon_ms=horizon
    )
    assert result is drained


@pytest.mark.asyncio
async def test_drain_without_app_classifies_settled_and_safe() -> None:
    runner, run_storage = _plain()
    runner.http_server = None
    drain = AsyncMock(return_value=_result(9, True, run_ids=(_RUN_ID,)))

    with patch(_DRAIN, new=drain):
        result = await drain_restart_hook_inbox(runner, restart_horizon_ms=None)
        outcome = await classify_hook_replay_barrier(runner, result)

    drain.assert_not_awaited()
    assert result == HookInboxBarrierResult(0, False, (), ())
    assert outcome == SAFE
    run_storage.get.assert_not_called()
    run_storage.merge_resume_metadata.assert_not_called()


@pytest.mark.asyncio
async def test_classification_with_an_agent_runner_fences_its_unresolved_active_runs() -> None:
    runs = {
        _RUN_ID: SimpleNamespace(id=_RUN_ID, status="running", child_session_id=_ACTIVE_CHILD_ID),
        _OTHER_RUN_ID: SimpleNamespace(
            id=_OTHER_RUN_ID, status="pending", child_session_id=_PENDING_CHILD_ID
        ),
        _THIRD_RUN_ID: SimpleNamespace(
            id=_THIRD_RUN_ID, status="cancelled", child_session_id=_UNKNOWN_CHILD_ID
        ),
    }
    run_storage = _storage(MagicMock(side_effect=runs.get))
    # No http server: the drain half never runs, so the classification binds its own
    # agent runner.
    runner: Any = SimpleNamespace(
        agent_runner=SimpleNamespace(run_storage=run_storage),
        session_manager=None,
    )
    result = _result(0, True, run_ids=(_RUN_ID, _OTHER_RUN_ID, _THIRD_RUN_ID))

    outcome = await classify_hook_replay_barrier(runner, result)

    assert outcome == HookReplayBarrierOutcome(
        settled=False,
        session_recovery_safe=True,
        excluded_session_ids=frozenset({_ACTIVE_CHILD_ID, _PENDING_CHILD_ID}),
    )
    assert _fence_writes(run_storage) == sorted(
        (run_id, tuple(_FENCE.items())) for run_id in (_RUN_ID, _OTHER_RUN_ID)
    )
    run_storage.cancel.assert_not_called()


@pytest.mark.asyncio
async def test_classification_without_an_agent_runner_is_unsettled_and_unsafe(
    caplog: pytest.LogCaptureFixture,
) -> None:
    sessions = _ordinary_sessions()
    runner: Any = SimpleNamespace(agent_runner=None, session_manager=sessions)
    result = _result(0, True, run_ids=(_RUN_ID,), session_ids=(_ORDINARY_ID,))

    with caplog.at_level(logging.WARNING, logger="gobby.runner_lifecycle"):
        outcome = await classify_hook_replay_barrier(runner, result)

    assert outcome == HookReplayBarrierOutcome(
        settled=False,
        session_recovery_safe=False,
        excluded_session_ids=frozenset({_ORDINARY_ID}),
    )
    sessions.get.assert_called_once_with(_ORDINARY_ID)
    assert [record.getMessage() for record in caplog.records] == [
        "Hook replay timed out while agent services were unavailable"
    ]
