"""Run lifecycle and stale-run sweep runners for the agents completion vector family.

Both kinds run against the run ``agents_completion_world`` writes straight to storage
(``input.stored_run``).

A ``run_transition`` case calls one agent run storage transition on that run, as ``input.op``
names (``start``, ``complete``, ``fail``, ``timeout``, ``cancel`` or
``prompt_delivery_failure``, the prompt-delivery failure before the child binds), with
``input.args`` as its keyword arguments. ``in_transaction`` calls it inside an open
transaction; ``hold_terminal`` holds the run's terminal in the in-doubt registry for the call;
``credentials`` gives the storage a managed credential double that logs each revoke. The
result is the transitioned run's ``status``, ``error`` and ``terminal_reason``, or ``None``
when storage refused the transition.

A ``watchdog_sweep`` case runs one sweep, as ``input.op`` names:

- ``stale``: the cleanup handler's acknowledged stale sweeps on the local machine, timing out
  running runs idle past ``running_timeout_minutes`` and failing pending runs older than
  ``pending_timeout_minutes`` (``pending_long_timeout_minutes`` for a run with a live
  terminal), then delivering each run it transitioned. ``reopen_after_sweep`` makes a
  concurrent writer set the run running again between the sweep and its delivery. The
  result is the transitioned run ids.
- ``expire_sessions``: storage's expiry of live sessions whose run is terminal; the result is
  the expired count.
- ``startup``: the startup subscriber recovery (active-run rehydration, then the redelivery
  of retained terminal rows) with the world's logged wake as the wake dispatcher; the result
  is the recovered count.

The sandbox reap a delivered sweep starts is logged as ``reap_terminal_sandbox_run`` around
whatever function the cleanup handler module holds when the case starts; the reaper's own
process-tree and filesystem steps are doubles that only log.
"""

from __future__ import annotations

import contextlib
import types
import uuid
from collections.abc import Awaitable, Callable, Iterator, Mapping
from typing import Any, cast
from unittest import mock

from gobby import runner_lifecycle_agents
from gobby.agents import agent_cleanup, sandbox_reaper
from gobby.agents.agent_cleanup import AgentCleanupHandler
from gobby.agents.sandbox_reaper import SandboxReapResult
from gobby.storage.agents import AgentRun, LocalAgentRunManager
from gobby.storage.sessions import SessionManager
from gobby.terminals.in_doubt import in_doubt_spawns
from tests.contracts.agents_completion_checks import REAP, REVOKE
from tests.contracts.agents_completion_world import World, wake_callback
from tests.contracts.agents_launch_cases import LOCAL_MACHINE_ID
from tests.contracts.agents_launch_terminate import RUN_ID, TERMINAL_ID
from tests.contracts.vector_support import CallLog


class _LoggedCredentials:
    """A managed credential store that logs each revoke and revokes nothing."""

    def __init__(self, calls: CallLog) -> None:
        self._calls = calls

    def revoke(
        self, managed_execution_id: uuid.UUID, *, generation: int | None = None, reason: str
    ) -> None:
        self._calls.record(
            "credential_manager",
            REVOKE,
            (str(managed_execution_id),),
            {"generation": generation, "reason": reason},
        )


async def _direct(func: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
    return func(*args, **kwargs)


def _run_summary(run: AgentRun | None) -> dict[str, Any] | None:
    if run is None:
        return None
    return {"status": run.status, "error": run.error, "terminal_reason": run.terminal_reason}


def _transition(runs: LocalAgentRunManager, op: str) -> Callable[..., AgentRun | None]:
    transitions: dict[str, Callable[..., AgentRun | None]] = {
        "start": runs.start,
        "complete": runs.complete,
        "fail": runs.fail,
        "timeout": runs.timeout,
        "cancel": runs.cancel,
        "prompt_delivery_failure": runs.fail_uninitialized_prompt_delivery,
    }
    return transitions[op]


@contextlib.contextmanager
def _terminal_held(hold: bool) -> Iterator[None]:
    """Hold the run's terminal in the in-doubt registry for the block, when asked."""
    if not hold:
        yield
        return
    if not in_doubt_spawns.claim(TERMINAL_ID):
        raise AssertionError("the run's terminal is already held in the in-doubt registry")
    try:
        yield
    finally:
        in_doubt_spawns.release(TERMINAL_ID)


async def run_transition(world: World, case_input: Mapping[str, Any]) -> dict[str, Any] | None:
    """Call the storage transition ``input.op`` names on the stored run."""
    credentials = _LoggedCredentials(world.calls) if case_input.get("credentials") else None
    runs = LocalAgentRunManager(world.db, credential_manager=cast(Any, credentials))
    transition = _transition(runs, str(case_input["op"]))
    kwargs = dict(case_input.get("args", {}))
    with _terminal_held(bool(case_input.get("hold_terminal"))):
        if case_input.get("in_transaction"):
            with world.db.transaction():
                return _run_summary(transition(RUN_ID, **kwargs))
        return _run_summary(transition(RUN_ID, **kwargs))


@contextlib.contextmanager
def _reaper_logged(calls: CallLog) -> Iterator[None]:
    """Log each sandbox reap the cleanup handler starts; the reaper's own steps only log."""
    # The function the cleanup handler module holds now, which a reach check may have replaced.
    held: Callable[[str], Awaitable[SandboxReapResult]] = vars(agent_cleanup)[
        "reap_terminal_sandbox_run"
    ]

    async def logged(run_id: str) -> SandboxReapResult:
        calls.record("sandbox", REAP, (run_id,))
        return await held(run_id)

    async def process_tree(run_id: str) -> None:
        calls.record("sandbox", "reap_srt_runner_process_tree", (run_id,))

    async def roots(run_id: str, *_args: Any, **_kwargs: Any) -> SandboxReapResult:
        calls.record("sandbox", "reap_sandbox_run_roots", (run_id,))
        return SandboxReapResult()

    with (
        mock.patch.object(agent_cleanup, "reap_terminal_sandbox_run", logged),
        mock.patch.object(sandbox_reaper, "reap_srt_runner_process_tree", process_tree),
        mock.patch.object(sandbox_reaper, "reap_sandbox_run_roots", roots),
    ):
        yield


def _cleanup_handler(world: World, runs: LocalAgentRunManager) -> AgentCleanupHandler:
    """The real cleanup handler; collaborators no sweep reads are absent."""
    reopen = bool(world.case_input.get("reopen_after_sweep"))

    async def run_db(func: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
        value = func(*args, **kwargs)
        if reopen and getattr(func, "__name__", "") == "cleanup_stale_runs":
            world.calls.record("concurrent_writer", "reopen_run", (RUN_ID,))
            world.db.execute("UPDATE agent_runs SET status = 'running' WHERE id = %s", (RUN_ID,))
        return value

    absent = cast(Any, None)
    return AgentCleanupHandler(
        agent_run_manager=runs,
        db=world.db,
        get_session_manager=lambda: SessionManager(world.db),
        get_session_coordinator=lambda: None,
        clone_storage=None,
        completion_registry=world.registry,
        task_recovery=absent,
        prompt_detector=absent,
        terminal_prompt_monitor=absent,
        stall_classifier=absent,
        loop_tracker=absent,
        master_fds={},
        run_db=run_db,
    )


async def _stale(world: World, case_input: Mapping[str, Any]) -> list[str]:
    runs = LocalAgentRunManager(world.db)
    handler = _cleanup_handler(world, runs)
    # A case without a long pending timeout leaves the sweep's own default in force.
    long_timeout = case_input.get("pending_long_timeout_minutes")
    overrides = {} if long_timeout is None else {"pending_long_timeout_minutes": int(long_timeout)}
    with _reaper_logged(world.calls):
        return await handler.run_acknowledged_stale_sweeps(
            machine_id=LOCAL_MACHINE_ID,
            running_timeout_minutes=case_input.get("running_timeout_minutes"),
            pending_timeout_minutes=case_input.get("pending_timeout_minutes"),
            **overrides,
        )


async def _startup(world: World) -> int:
    runner = types.SimpleNamespace(
        database=world.db,
        completion_registry=world.registry,
        wake_dispatcher=types.SimpleNamespace(wake=wake_callback(world)),
        db_executor=types.SimpleNamespace(run=_direct),
    )
    return await runner_lifecycle_agents._recover_agent_completion_subscribers_on_startup(
        cast(Any, runner)
    )


async def run_watchdog_sweep(world: World, case_input: Mapping[str, Any]) -> Any:
    """Run the sweep ``input.op`` names over the stored run."""
    op = str(case_input["op"])
    if op == "stale":
        return await _stale(world, case_input)
    if op == "expire_sessions":
        return LocalAgentRunManager(world.db).expire_sessions_for_terminal_runs()
    if op == "startup":
        return await _startup(world)
    raise ValueError(f"unknown watchdog sweep op {op!r}")
