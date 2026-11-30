"""Live output, capture and ``wait_for_output`` runners for the agents launch vector family.

Every case calls the real ``gobby-agents`` tool through the registry ``create_agents_registry``
builds over the case database, with an ``AgentRunner`` whose terminal services serve the
seeded rows. A local run's terminal is a fake runtime row; a remote run is launched on the
remote machine and its pane comes from the node's report.

- ``live_output``: ``get_agent_live_output`` for a local run whose snapshot has
  ``input.snapshot_lines`` lines, fails (``snapshot_raises``) or has no active terminal
  (``terminal_state``), for a runner with no terminal services (``services: false``), or for
  a remote run whose reported pane tail is the snapshot. With ``tool: "get_agent_result"``
  the live local run's result is read instead, and every terminal snapshot is logged as
  ``snapshot``.
- ``agent_capture``: the run's terminal is first captured and killed by the capture policy,
  or, with a ``stored`` block, the run is seeded with that stored capture
  (``agents_launch_results``); then each ``input.requests`` entry is one
  ``get_agent_capture`` call, and the result is the pages in request order.
- ``wait_for_output``: one ``wait_for_output`` call under a frozen clock for the agents
  facade's ``time`` and ``asyncio``; ``input.snapshots`` scripts the pane reads (``null``
  fails a read), and the facade's sleeps are logged afterwards as ``sleep``. With
  ``setup: "cancel_during_capture"`` the pane read blocks, the wait is cancelled once the
  read has started, and the result is whether the wait was cancelled and the read's cleanup
  finished.
"""

from __future__ import annotations

import asyncio
from collections.abc import Mapping
from dataclasses import dataclass, field
from typing import Any

from gobby.agents import capture
from gobby.agents.runner import AgentRunner
from gobby.hub.remote_pane import remote_pane_store
from gobby.hub.remote_runtime import RemoteTerminalRuntime
from gobby.storage.agents import AgentRun, LocalAgentRunManager
from gobby.storage.sessions import SessionManager
from gobby.storage.terminals import Terminal, TerminalManager
from gobby.terminals.runtime import SnapshotMode, SnapshotResult
from gobby.terminals.services import TerminalServices
from tests.contracts.agents_launch_cases import CaseContext
from tests.contracts.agents_launch_node import launch_remote_run, report_pane
from tests.contracts.agents_launch_results import call_agents_tool as _call
from tests.contracts.agents_launch_results import seed_stored_run
from tests.contracts.agents_launch_terminate import (
    LOCAL_PANE,
    RUN_ID,
    TERMINAL_ID,
    KillRecordingRuntime,
    local_services,
    seed_local_run,
)
from tests.contracts.vector_clock import frozen_clock

MISSING_RUN_ID = "a1a00000-0000-4000-8003-0000000000ff"
REMOTE_PANE_TAIL = "synthetic remote line one\nsynthetic remote line two\n"
FACADE_MODULE = "gobby.mcp_proxy.tools.agents"


def _numbered_lines(count: int) -> str:
    return "".join(f"line {index:03d}\n" for index in range(1, count + 1))


def _remote_runner(context: CaseContext) -> AgentRunner:
    manager, registry, coordinator, _fake = context.terminal_services()
    runner = AgentRunner(context.db, SessionManager(context.db))
    runner.terminal_services = TerminalServices(
        manager=manager, registry=registry, coordinator=coordinator
    )
    runner.terminal_manager = manager
    runner.terminal_runtime_registry = registry
    return runner


async def _remote_reported_run(
    context: CaseContext, case_input: Mapping[str, Any]
) -> tuple[AgentRunner, AgentRun, Terminal]:
    run, terminal = await launch_remote_run(context, case_input)
    report_pane(context, run, terminal, tail=REMOTE_PANE_TAIL)
    return _remote_runner(context), run, terminal


async def run_live_output(context: CaseContext, case_input: Mapping[str, Any]) -> Any:
    """Read one run's bounded live output through ``get_agent_live_output``."""
    if case_input.get("machine") == "remote":
        runner, run, _terminal = await _remote_reported_run(context, case_input)
        return await _call(runner, context, "get_agent_live_output", run_id=run.id)
    tool = str(case_input.get("tool", "get_agent_live_output"))
    runtime = KillRecordingRuntime(
        calls=context.calls,
        snapshot_text=_numbered_lines(int(case_input["snapshot_lines"])),
        log_snapshots=tool == "get_agent_result",
    )
    if case_input.get("snapshot_raises"):
        runtime.snapshot_effects = [RuntimeError("synthetic snapshot failure")]
    runner = local_services(context, runtime)
    if case_input.get("services") is False:
        runner.terminal_services = None
    seed_local_run(context, runtime, terminal_state=str(case_input.get("terminal_state", "live")))
    return await _call(runner, context, tool, run_id=RUN_ID)


async def _captured_local_run(context: CaseContext) -> tuple[AgentRunner, str]:
    runtime = KillRecordingRuntime(calls=context.calls, snapshot_text=LOCAL_PANE)
    runner = local_services(context, runtime)
    run = seed_local_run(context, runtime)
    terminal = TerminalManager(context.db).get(TERMINAL_ID)
    if terminal is None:
        raise AssertionError("the seeded terminal row was not stored")
    await capture.terminate_managed_runtime_async(
        storage=LocalAgentRunManager(context.db),
        run=run,
        terminal=terminal,
        runtime=runtime,
        action="cancel",
        reason="user_cancelled",
    )
    return runner, run.id


async def _captured_remote_run(
    context: CaseContext, case_input: Mapping[str, Any]
) -> tuple[AgentRunner, str]:
    runner, run, terminal = await _remote_reported_run(context, case_input)
    await capture.terminate_managed_runtime_async(
        storage=LocalAgentRunManager(context.db),
        run=run,
        terminal=terminal,
        runtime=RemoteTerminalRuntime(context.db),
        action="cancel",
        reason="user_cancelled",
    )
    entry = remote_pane_store().get(terminal.id, terminal.machine_id)
    context.calls.record("remote_pane", "stopped", (None if entry is None else entry.stopped,))
    return runner, run.id


async def run_agent_capture(context: CaseContext, case_input: Mapping[str, Any]) -> Any:
    """Capture and kill one run, then read its persisted capture page by page."""
    if "stored" in case_input:
        runner, run_id = seed_stored_run(context, case_input["stored"])
    elif case_input.get("machine") == "remote":
        runner, run_id = await _captured_remote_run(context, case_input)
    else:
        runner, run_id = await _captured_local_run(context)
    pages = [
        await _call(runner, context, "get_agent_capture", run_id=run_id, **dict(request))
        for request in case_input.get("requests", [{}])
    ]
    return {"pages": pages}


@dataclass
class BlockingSnapshotRuntime(KillRecordingRuntime):
    """A fake runtime whose snapshot blocks until cancelled, then marks its cleanup done."""

    read_started: asyncio.Event = field(default_factory=asyncio.Event)
    read_finished: asyncio.Event = field(default_factory=asyncio.Event)

    async def snapshot(
        self, terminal: Terminal, lines: int = 50, *, mode: SnapshotMode = "text"
    ) -> SnapshotResult:
        self.read_started.set()
        try:
            await asyncio.Event().wait()
        finally:
            self.read_finished.set()
        raise AssertionError("a blocked snapshot only ends by cancellation")


def _wait_runtime(context: CaseContext, case_input: Mapping[str, Any]) -> KillRecordingRuntime:
    if case_input.get("setup") == "cancel_during_capture":
        return BlockingSnapshotRuntime(calls=context.calls)
    runtime = KillRecordingRuntime(calls=context.calls)
    effects: list[str | BaseException] = [
        RuntimeError("synthetic capture failure") if text is None else str(text)
        for text in case_input.get("snapshots", [])
    ]
    runtime.snapshot_effects = effects
    text = str(case_input.get("snapshot_text", ""))
    repeat = case_input.get("snapshot_repeat")
    if repeat is not None:
        # A long pane is written as a repeated run plus its tail, not spelled out.
        text = str(repeat["text"]) * int(repeat["times"]) + str(repeat["then"])
    runtime.snapshot_text = text
    return runtime


async def _cancelled_during_capture(
    runner: AgentRunner,
    context: CaseContext,
    runtime: BlockingSnapshotRuntime,
    arguments: Mapping[str, Any],
) -> Any:
    """Cancel a wait once its pane read has started; a wait that ends first is returned."""
    waiting = asyncio.create_task(
        _call(runner, context, "wait_for_output", run_id=RUN_ID, **dict(arguments))
    )
    started = asyncio.create_task(runtime.read_started.wait())
    await asyncio.wait({waiting, started}, return_when=asyncio.FIRST_COMPLETED)
    started.cancel()
    if waiting.done():
        return await waiting
    waiting.cancel()
    try:
        answer = await waiting
    except asyncio.CancelledError:
        return {"cancelled": True, "capture_finished": runtime.read_finished.is_set()}
    return {"cancelled": False, "answer": answer}


async def run_wait_for_output(context: CaseContext, case_input: Mapping[str, Any]) -> Any:
    """Wait for one run's terminal output to match through ``wait_for_output``."""
    runtime = _wait_runtime(context, case_input)
    runner = local_services(context, runtime)
    setup = case_input.get("setup")
    run_id = RUN_ID
    if setup == "missing_run":
        run_id = context.seeded.alias(MISSING_RUN_ID, "missing-run")
    if setup != "missing_run":
        seed_local_run(context, runtime, bind_terminal=setup != "no_terminal")
    if setup == "run_terminal":
        LocalAgentRunManager(context.db).cancel(RUN_ID, terminal_reason="user_cancelled")
    if setup == "pane_gone":
        runtime.killed_ids.add(TERMINAL_ID)
    if setup == "no_registry":
        runner.terminal_runtime_registry = None
    with frozen_clock(sleep_modules=(FACADE_MODULE,), monotonic_modules=(FACADE_MODULE,)) as clock:
        if isinstance(runtime, BlockingSnapshotRuntime):
            answer = await _cancelled_during_capture(
                runner, context, runtime, case_input["arguments"]
            )
        else:
            answer = await _call(
                runner, context, "wait_for_output", run_id=run_id, **dict(case_input["arguments"])
            )
    for seconds in clock.sleeps:
        context.calls.record("asyncio", "sleep", (seconds,))
    return answer
