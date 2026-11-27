"""Local cancel, stop and capture-barrier runners for the agents launch vector family.

Each case seeds one running local run whose live terminal row a ``KillRecordingRuntime``
serves, a fake runtime that logs every terminate as ``kill`` and kills the row's host
terminal. The parent session subscribes to the run's completion through a real
``CompletionEventRegistry`` whose wake callback logs each parent delivery as ``deliver``,
and every terminal transition the capture policy writes is logged as ``terminalize``.

- ``local_terminate`` (``input.action``): each capture the policy persists is also logged as
  ``persist`` once its write returns, so the log orders the capture write against the kill.
  ``cancel`` runs ``terminate_agent_run`` with the real ``kill_agent``; ``stop`` runs
  ``stop_agent_run`` as the ``stop_agent`` tool wires it; ``stop_retried`` holds the first
  stop inside its terminal kill, detaches the in-flight delivery scope as daemon shutdown
  does, then stops again. Its result is the two attempts.
- ``capture_barrier`` (``input.fault``): one ``terminate_managed_runtime_async`` call whose
  capture storage fails the termination intent (``intent``) or the capture write
  (``slot``), loses the capture slot to a competing terminator (``competing``), or whose
  capture lock is already held (``lock_held``). With ``input.mode`` ``sync`` the attempt is
  one ``capture_then_kill_sync`` call whose kill callback is logged as ``kill``.
- ``kill_capture_refusal`` (``input.fault``, the same faults): one ``kill_agent`` call that
  closes the run's terminal through that faulty capture storage. The run has no child
  session and no pid, so the answer shows what ``kill_agent`` does after the refused close.
"""

from __future__ import annotations

import asyncio
import contextlib
import threading
from collections.abc import Iterator, Mapping
from dataclasses import dataclass, field
from typing import Any
from unittest import mock

from gobby.agents import capture, kill, terminal_delivery
from gobby.agents.runner import AgentRunner
from gobby.events.completion_registry import CompletionEventRegistry
from gobby.mcp_proxy.tools.agent_cancellation import stop_agent_run, terminate_agent_run
from gobby.mcp_proxy.tools.agents_runtime import facade
from gobby.storage.agents import AgentRun, LocalAgentRunManager
from gobby.storage.sessions import SessionManager
from gobby.storage.terminals import Terminal, TerminalManager
from gobby.terminals.runtime import SnapshotMode, SnapshotResult
from gobby.terminals.services import TerminalServices
from tests.contracts.agents_launch_cases import LOCAL_MACHINE_ID, CaseContext
from tests.contracts.vector_support import CallLog
from tests.terminals.fakes import FakeRuntime

RUN_ID = "a1a00000-0000-4000-8003-000000000001"
TERMINAL_ID = "a1a00000-0000-4000-8004-000000000001"
HOST_TERMINAL_ID = "ht-1"
LOCAL_PANE = "synthetic agent output\nstill working\n"
COMPETING_PANE = "synthetic competing terminator capture\n"


@dataclass
class KillRecordingRuntime(FakeRuntime):
    """A fake runtime that logs each terminate as ``kill``; it can hold the first one.

    With ``log_snapshots`` it also logs each terminal snapshot as ``snapshot``.
    """

    calls: CallLog = field(default_factory=CallLog)
    hold_first_kill: bool = False
    kill_entered: asyncio.Event = field(default_factory=asyncio.Event)
    log_snapshots: bool = False

    async def snapshot(
        self, terminal: Terminal, lines: int = 50, *, mode: SnapshotMode = "text"
    ) -> SnapshotResult:
        if self.log_snapshots:
            self.calls.record("runtime", "snapshot", (terminal.id, lines))
        return await super().snapshot(terminal, lines, mode=mode)

    async def terminate(self, terminal: Terminal, grace_seconds: float) -> None:
        self.calls.record("runtime", "kill", (terminal.id,))
        if self.hold_first_kill:
            self.hold_first_kill = False
            self.kill_entered.set()
            # Held until the delivery scope that owns this stop is cancelled.
            await asyncio.Event().wait()
        await super().terminate(terminal, grace_seconds)


def local_services(context: CaseContext, runtime: FakeRuntime) -> AgentRunner:
    """A runner whose terminal services serve the case database's rows through ``runtime``."""
    manager, registry, coordinator, _fake = context.terminal_services(runtime)
    runner = AgentRunner(context.db, SessionManager(context.db))
    runner.terminal_services = TerminalServices(
        manager=manager, registry=registry, coordinator=coordinator
    )
    runner.terminal_manager = manager
    runner.terminal_runtime_registry = registry
    return runner


def seed_local_run(
    context: CaseContext,
    runtime: FakeRuntime,
    *,
    terminal_state: str = "live",
    bind_terminal: bool = True,
) -> AgentRun:
    """One running local run; with ``bind_terminal``, bound to a terminal in ``terminal_state``."""
    seeded = context.seeded
    runs = LocalAgentRunManager(context.db)
    run = runs.create(
        parent_session_id=seeded.parent_session_id,
        provider="claude",
        prompt="Run the synthetic launch",
        agent_name="synthetic-agent",
        run_id=seeded.alias(RUN_ID, "run"),
        machine_id=LOCAL_MACHINE_ID,
    )
    runs.start(run.id)
    if bind_terminal:
        _seed_terminal(context, runtime, run.id, terminal_state)
        runs.update_runtime(run.id, pid=None, terminal_id=TERMINAL_ID)
    seeded_run = runs.get(run.id)
    if seeded_run is None:
        raise AssertionError("the seeded local run was not stored")
    return seeded_run


def _seed_terminal(
    context: CaseContext, runtime: FakeRuntime, run_id: str, terminal_state: str
) -> None:
    seeded = context.seeded
    terminals = TerminalManager(context.db)
    terminals.create_pending(
        seeded.alias(TERMINAL_ID, "terminal"),
        seeded.project_id,
        "native",
        "gobby",
        "synthetic-spawn-key",
        machine_id=LOCAL_MACHINE_ID,
        agent_run_id=run_id,
    )
    terminals.promote_to_live(
        TERMINAL_ID,
        locator={"host_terminal_id": HOST_TERMINAL_ID},
        locator_key="synthetic-locator",
        host_epoch=runtime.host_epoch,
    )
    if terminal_state == "exited":
        terminals.transition_for_test(TERMINAL_ID, "live", "exited")


def parent_registry(context: CaseContext, run_id: str) -> CompletionEventRegistry:
    """A completion registry with the parent subscribed; each wake is logged as ``deliver``."""

    async def wake(session_id: str, message: str, result: dict[str, Any]) -> dict[str, Any]:
        context.calls.record("parent", "deliver", (session_id, message, result.get("status")))
        return {"ism_persisted": True}

    registry = CompletionEventRegistry(wake_callback=wake)
    registry.register(run_id, [context.seeded.parent_session_id])
    return registry


@contextlib.contextmanager
def terminal_transitions_logged(calls: CallLog) -> Iterator[None]:
    """Log each terminal transition the capture policy writes as ``terminalize``."""
    original = capture._default_terminalize

    def logged(
        storage: capture.CaptureStorage, run_id: str, action: Any, reason: str | None
    ) -> AgentRun | None:
        transitioned = original(storage, run_id, action, reason)
        status = None if transitioned is None else transitioned.status
        calls.record("capture", "terminalize", (run_id, action, status))
        return transitioned

    with mock.patch.object(capture, "_default_terminalize", logged):
        yield


@contextlib.contextmanager
def capture_writes_logged(calls: CallLog) -> Iterator[None]:
    """Log each capture the capture policy persists as ``persist`` once its write returns.

    The entry carries the run id and whether the write stored the capture, so its place
    beside ``kill`` shows whether the pane was saved before the terminal was killed.
    """
    original = capture._persist_capture_sync

    def logged(storage: capture.CaptureStorage, run: AgentRun, captured: str) -> AgentRun | None:
        persisted = original(storage, run, captured)
        calls.record("capture", "persist", (run.id, persisted is not None))
        return persisted

    with mock.patch.object(capture, "_persist_capture_sync", logged):
        yield


async def _stop(
    context: CaseContext, runner: AgentRunner, registry: CompletionEventRegistry
) -> dict[str, Any]:
    agents = facade()
    return await stop_agent_run(
        run_id=RUN_ID,
        runner=runner,
        agent_run_manager=runner.run_storage,
        db=context.db,
        lifecycle_monitor=None,
        completion_registry=registry,
        task_manager=None,
        session_manager=SessionManager(context.db),
        kill_agent_process=agents._kill_agent_process,
        cleanup_terminal_artifacts=agents._cleanup_terminal_artifacts,
    )


async def _interrupted_stop(
    context: CaseContext,
    runner: AgentRunner,
    registry: CompletionEventRegistry,
    runtime: KillRecordingRuntime,
) -> dict[str, Any]:
    """A stop held inside its terminal kill until shutdown detaches its delivery scope."""
    stop = asyncio.create_task(_stop(context, runner, registry))
    entered = asyncio.create_task(runtime.kill_entered.wait())
    await asyncio.wait({stop, entered}, return_when=asyncio.FIRST_COMPLETED)
    entered.cancel()
    if stop.done():
        return await stop
    detached = terminal_delivery.detach_shielded_terminal_deliveries()
    try:
        answer = await stop
    except asyncio.CancelledError:
        return {"success": False, "interrupted": True, "detached_runs": detached}
    return answer


async def run_local_terminate(
    context: CaseContext, case_input: Mapping[str, Any]
) -> dict[str, Any]:
    """Cancel or stop one running local run through the shared cancellation lifecycle."""
    action = str(case_input["action"])
    runtime = KillRecordingRuntime(
        calls=context.calls, snapshot_text=LOCAL_PANE, hold_first_kill=action == "stop_retried"
    )
    runner = local_services(context, runtime)
    run = seed_local_run(context, runtime)
    registry = parent_registry(context, run.id)
    with terminal_transitions_logged(context.calls), capture_writes_logged(context.calls):
        if action == "cancel":
            return await terminate_agent_run(
                run=run,
                runner=runner,
                agent_run_manager=runner.run_storage,
                db=context.db,
                lifecycle_monitor=None,
                completion_registry=registry,
                task_manager=None,
                session_manager=SessionManager(context.db),
                effective_status="cancelled",
            )
        if action == "stop":
            return await _stop(context, runner, registry)
        first = await _interrupted_stop(context, runner, registry, runtime)
        second = await _stop(context, runner, registry)
        return {"attempts": [first, second]}


class _FaultyCaptureStorage:
    """Run storage whose termination intent or capture write fails as the case scripts."""

    def __init__(self, inner: LocalAgentRunManager, calls: CallLog, fault: str) -> None:
        self._inner = inner
        self._calls = calls
        self._fault = fault

    def __getattr__(self, name: str) -> Any:
        return getattr(self._inner, name)

    def record_termination_intent(self, run_id: str, **kwargs: Any) -> AgentRun | None:
        if self._fault == "intent":
            self._calls.record("storage", "record_termination_intent", (run_id,), outcome="failed")
            raise RuntimeError("synthetic termination intent write failure")
        self._calls.record("storage", "record_termination_intent", (run_id,))
        return self._inner.record_termination_intent(run_id, **kwargs)

    def replace_capture_slot(
        self,
        run_id: str,
        *,
        capture_id: str,
        expected_revision: int,
        marker: str,
        slot_content: str,
    ) -> AgentRun | None:
        if self._fault == "slot":
            self._calls.record("storage", "replace_capture_slot", (run_id,), outcome="failed")
            raise RuntimeError("synthetic capture slot write failure")
        if self._fault == "competing":
            # Another terminator writes its capture first, from the same revision.
            self._calls.record("competitor", "replace_capture_slot", (run_id, expected_revision))
            self._inner.replace_capture_slot(
                run_id,
                capture_id=capture_id,
                expected_revision=expected_revision,
                marker=marker,
                slot_content=slot_content.replace(LOCAL_PANE, COMPETING_PANE),
            )
        written = self._inner.replace_capture_slot(
            run_id,
            capture_id=capture_id,
            expected_revision=expected_revision,
            marker=marker,
            slot_content=slot_content,
        )
        self._calls.record(
            "storage", "replace_capture_slot", (run_id, expected_revision, written is not None)
        )
        return written


async def run_capture_barrier(
    context: CaseContext, case_input: Mapping[str, Any]
) -> dict[str, Any]:
    """One capture-before-kill attempt the capture barrier refuses."""
    fault = str(case_input["fault"])
    runtime = KillRecordingRuntime(calls=context.calls, snapshot_text=LOCAL_PANE)
    local_services(context, runtime)
    run = seed_local_run(context, runtime)
    terminal = TerminalManager(context.db).get(TERMINAL_ID)
    if terminal is None:
        raise AssertionError("the seeded terminal row was not stored")
    storage = _FaultyCaptureStorage(LocalAgentRunManager(context.db), context.calls, fault)
    with _capture_lock_held(fault == "lock_held"):
        if case_input.get("mode") == "sync":
            return _barrier_result(_sync_attempt(context, storage, run))
        with terminal_transitions_logged(context.calls):
            result = await capture.terminate_managed_runtime_async(
                storage=storage,
                run=run,
                terminal=terminal,
                runtime=runtime,
                action="cancel",
                reason="user_cancelled",
                lock_timeout=float(case_input.get("lock_timeout", 5.0)),
            )
    return _barrier_result(result)


async def run_kill_capture_refusal(
    context: CaseContext, case_input: Mapping[str, Any]
) -> dict[str, Any]:
    """One ``kill_agent`` terminal close the capture barrier refuses, answered as Python does."""
    fault = str(case_input["fault"])
    runtime = KillRecordingRuntime(calls=context.calls, snapshot_text=LOCAL_PANE)
    runner = local_services(context, runtime)
    run = seed_local_run(context, runtime)
    storage = _FaultyCaptureStorage(LocalAgentRunManager(context.db), context.calls, fault)
    with (
        _capture_lock_held(fault == "lock_held"),
        terminal_transitions_logged(context.calls),
        # kill_agent builds its capture storage from the database; hand it the faulty one.
        mock.patch.object(kill, "LocalAgentRunManager", lambda _db: storage),
    ):
        return await kill.kill_agent(
            run,
            context.db,
            close_terminal=True,
            timeout=float(case_input.get("lock_timeout", 5.0)),
            terminal_services=runner.terminal_services,
        )


@contextlib.contextmanager
def _capture_lock_held(held: bool) -> Iterator[None]:
    """With ``held``, another terminator holds the terminal's capture lock for the block."""
    if not held:
        yield
        return
    lock = capture._capture_locks.setdefault(TERMINAL_ID, threading.Lock())
    lock.acquire()
    try:
        yield
    finally:
        lock.release()


def _sync_attempt(
    context: CaseContext, storage: _FaultyCaptureStorage, run: AgentRun
) -> capture.CaptureTerminationResult:
    """One synchronous capture-before-kill attempt whose kill callback is logged as ``kill``."""

    def kill_terminal() -> bool:
        context.calls.record("runtime", "kill", (TERMINAL_ID,))
        return True

    with terminal_transitions_logged(context.calls):
        return capture.capture_then_kill_sync(
            storage=storage,
            run_id=run.id,
            session_name=TERMINAL_ID,
            action="cancel",
            session_alive=lambda: True,
            capture=lambda: LOCAL_PANE,
            kill=kill_terminal,
            reason="user_cancelled",
        )


def _barrier_result(result: capture.CaptureTerminationResult) -> dict[str, Any]:
    return {
        "success": result.success,
        "error_code": None if result.error_code is None else str(result.error_code),
        "error": result.error,
        "kill_outcome": None if result.kill_outcome is None else str(result.kill_outcome),
        "run_status": None if result.run is None else result.run.status,
    }
