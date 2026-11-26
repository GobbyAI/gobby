"""Terminal hand-off runners for the agents completion vector family.

A ``terminal_delivery`` case delivers the seeded run's terminal result (``input.result`` with
``input.message``) to the subscribers ``agents_completion_world`` registers, through the entry
``input.entry`` names:

- ``deliver`` (the default): ``deliver_and_cleanup_terminal_run`` with the terminal storage
  offload; ``repeat`` delivers that many times, registering the subscribers again before each
  repeat, and ``read_fails`` fails the durable subscriber read. The result is the last call's.
- ``concurrent``: two such calls, the second started while the first one's wake is held; the
  result is both answers.
- ``owner_loop_stopped``: ``run_terminal_delivery`` of that delivery while the configured
  owner loop is not running.
- ``foreign_loop``: that delivery called on a worker thread's own loop while the case loop
  is the configured owner loop, so the delivery hands itself over to the owner loop.
- ``cancelled_caller``: ``shielded_terminal_delivery`` of that delivery, its caller cancelled
  while the first wake is held; the case records the caller's ``CancelledError``.
- ``removal_fails`` (with ``concurrent``): the first durable row removal fails, so the
  second caller reruns the attempt it joined.
- ``existing``: ``deliver_existing_terminal_run``, with ``admission: "closed"`` after the
  delivery admission is closed.
- ``complete_and_notify``: ``complete_and_notify_agent_run`` with ``input.notify_result``.
"""

from __future__ import annotations

import asyncio
from collections.abc import Callable, Mapping
from typing import Any

import psycopg

from gobby.agents import terminal_delivery
from gobby.agents.run_completion import complete_and_notify_agent_run
from gobby.agents.runner import AgentRunner
from gobby.storage.agents import LocalAgentRunManager
from gobby.storage.sessions import SessionManager
from tests.contracts.agents_completion_world import World
from tests.contracts.agents_launch_terminate import RUN_ID


def _run_db(world: World) -> Callable[..., Any]:
    """The terminal storage offload, failing the durable subscriber read when asked."""
    read_fails = bool(world.case_input.get("read_fails"))

    async def run_db(callback: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
        if read_fails and getattr(callback, "__name__", "") == "_read_durable_subscribers":
            world.calls.record("subscribers", "read", outcome="failed")
            raise psycopg.OperationalError("synthetic subscriber read failure")
        return await terminal_delivery.run_terminal_delivery_offload(callback, *args, **kwargs)

    return run_db


async def _deliver(world: World) -> dict[str, bool] | None:
    case_input = world.case_input
    return await terminal_delivery.deliver_and_cleanup_terminal_run(
        db=world.db,
        completion_registry=world.registry,
        run_id=RUN_ID,
        result=dict(case_input.get("result", {"status": "success"})),
        message=str(case_input.get("message", "")),
        run_db=_run_db(world),
    )


async def _repeated(world: World) -> dict[str, bool] | None:
    registry = world.require_registry()
    result = await _deliver(world)
    for _ in range(int(world.case_input.get("repeat", 1)) - 1):
        registry.register(RUN_ID, world.sessions("registered"))
        result = await _deliver(world)
    return result


async def _concurrent(world: World) -> list[dict[str, bool] | None]:
    gate = world.gate
    if gate is None:
        raise AssertionError("a concurrent case holds its first wake")
    first = asyncio.create_task(_deliver(world))
    entered = asyncio.create_task(gate.entered.wait())
    try:
        # A first attempt that ends before any wake must not leave this case waiting.
        await asyncio.wait((first, entered), return_when=asyncio.FIRST_COMPLETED)
        second = asyncio.create_task(_deliver(world))
        # The second caller reaches the in-flight attempt before the first wake is released.
        await asyncio.sleep(0)
    finally:
        gate.release.set()
        entered.cancel()
    return list(await asyncio.gather(first, second))


async def _owner_loop_stopped(world: World) -> dict[str, bool] | None:
    stopped = asyncio.new_event_loop()

    async def offload(callback: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
        return await asyncio.to_thread(callback, *args, **kwargs)

    terminal_delivery.configure_terminal_delivery_offload(async_offload=offload, owner_loop=stopped)
    try:
        return await terminal_delivery.run_terminal_delivery(RUN_ID, lambda: _deliver(world))
    finally:
        terminal_delivery.reset_terminal_delivery_offload()
        stopped.close()


async def _foreign_loop(world: World) -> dict[str, bool] | None:
    """The delivery called on a worker thread's own loop, with the case loop as the owner."""

    async def offload(callback: Callable[..., Any], *args: Any, **kwargs: Any) -> Any:
        return await asyncio.to_thread(callback, *args, **kwargs)

    owner = asyncio.get_running_loop()
    terminal_delivery.configure_terminal_delivery_offload(async_offload=offload, owner_loop=owner)
    try:
        return await asyncio.wait_for(asyncio.to_thread(asyncio.run, _deliver(world)), timeout=30)
    finally:
        terminal_delivery.reset_terminal_delivery_offload()


async def _cancelled_caller(world: World) -> dict[str, bool] | None:
    """The owned delivery's caller, cancelled while its first wake is held."""
    gate = world.gate
    if gate is None:
        raise AssertionError("a cancelled-caller case holds its first wake")
    caller = asyncio.create_task(
        terminal_delivery.shielded_terminal_delivery(RUN_ID, lambda: _deliver(world))
    )
    entered = asyncio.create_task(gate.entered.wait())
    try:
        await asyncio.wait((caller, entered), return_when=asyncio.FIRST_COMPLETED)
        caller.cancel()
        # The cancellation reaches the caller before the held wake is released.
        await asyncio.sleep(0)
    finally:
        gate.release.set()
        entered.cancel()
    return await asyncio.wait_for(caller, timeout=30)


async def _existing(world: World) -> bool:
    case_input = world.case_input
    if case_input.get("admission") == "closed":
        terminal_delivery.close_terminal_delivery_admission()
    message = case_input.get("message")
    return await terminal_delivery.deliver_existing_terminal_run(
        db=world.db,
        agent_run_manager=LocalAgentRunManager(world.db),
        completion_registry=world.registry,
        run_id=RUN_ID,
        run_db=terminal_delivery.run_terminal_delivery_offload,
        message=None if message is None else str(message),
    )


async def _complete_and_notify(world: World) -> bool:
    case_input = world.case_input
    runner = AgentRunner(world.db, SessionManager(world.db))
    return await complete_and_notify_agent_run(
        runner,
        RUN_ID,
        completion_registry=world.registry,
        notify_result=dict(case_input["notify_result"]),
        message=str(case_input.get("message", "")),
    )


async def run_terminal_delivery(world: World, case_input: Mapping[str, Any]) -> Any:
    """Deliver the seeded run's terminal result through the entry the case names."""
    entry = str(case_input.get("entry", "deliver"))
    if entry == "deliver":
        return await _repeated(world)
    if entry == "concurrent":
        return await _concurrent(world)
    if entry == "owner_loop_stopped":
        return await _owner_loop_stopped(world)
    if entry == "foreign_loop":
        return await _foreign_loop(world)
    if entry == "cancelled_caller":
        return await _cancelled_caller(world)
    if entry == "existing":
        return await _existing(world)
    if entry == "complete_and_notify":
        return await _complete_and_notify(world)
    raise ValueError(f"unknown terminal delivery entry {entry!r}")
