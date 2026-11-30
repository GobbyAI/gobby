"""Completion wait and ``wait_for_agent`` runners for the agents completion vector family.

A ``completion_wait`` case blocks on the case's completion id (``@completion@``; the run's id
for ``delivery`` and ``unsubscribed_delivery``) in the logged registry, as ``input.op`` names:

- ``wait_then_notify``: a waiter starts, then ``input.result`` is notified.
- ``notify_then_wait``: ``input.result`` is notified, then a waiter starts.
- ``timeout``: a waiter waits ``input.timeout`` seconds for a notification that never comes.
- ``evicted``: a waiter starts, the result is notified and cleaned up before it resumes.
- ``unregistered``: a waiter waits on an id nobody registered.
- ``delivery``: a waiter starts on the seeded terminal run, then
  ``deliver_existing_terminal_run`` delivers it.
- ``unsubscribed_delivery``: the run's id is registered with no subscriber, a waiter starts
  on it, then ``deliver_and_cleanup_terminal_run`` delivers ``input.result``.
- ``step``: a pipeline wait step with ``input.wait`` as its block, then ``input.result`` is
  notified.

The result is the waiter's answer. A ``wait_for_agent`` case calls the real tool through the
agents registry over the case database with the logged registry (none with
``registry: false``) as the session ``input.caller`` names (``null`` for no session context),
for the seeded run or, with ``run_ref: "missing"``, an id no run has. ``calls`` repeats the
call; ``settle_during_subscription`` completes the run as soon as the subscription is
written; ``subscription_write: "fails"`` fails the durable subscription write; ``parked``
seeds daemon-stop runs as ``agents_completion_parking`` describes, in place of ``run``. The
result is the last call's answer.
"""

from __future__ import annotations

import asyncio
import contextlib
from collections.abc import Iterator, Mapping
from typing import Any
from unittest import mock

import psycopg

from gobby.agents import terminal_delivery
from gobby.agents.runner import AgentRunner
from gobby.mcp_proxy.tools import agents_query_tools
from gobby.mcp_proxy.tools.agents_registry import create_agents_registry
from gobby.storage.agents import LocalAgentRunManager
from gobby.storage.pipeline_subscribers import CompletionSubscriberManager
from gobby.storage.sessions import SessionManager
from gobby.utils.session_context import SessionContext, reset_session_context, set_session_context
from gobby.workflows.pipeline_executor_steps import PipelineExecutorStepMixin
from gobby.workflows.pipeline_models import PipelineStep
from tests.contracts.agents_completion_parking import seed_parked
from tests.contracts.agents_completion_world import World
from tests.contracts.agents_launch_results import LIVENESS_MODULE
from tests.contracts.agents_launch_terminate import RUN_ID
from tests.contracts.vector_clock import frozen_clock

MISSING_RUN_ID = "a1a00000-0000-4000-8003-0000000000ff"


class _WaitStepHost(PipelineExecutorStepMixin):
    """The pipeline executor surface a wait step reads: its completion registry."""

    def __init__(self, registry: Any) -> None:
        self.completion_registry = registry


async def _started() -> None:
    """Let a waiter task just created run until it blocks on its completion event."""
    await asyncio.sleep(0)


async def run_completion_wait(world: World, case_input: Mapping[str, Any]) -> Any:
    """Block on the case's completion id the way ``input.op`` names."""
    registry = world.require_registry()
    op = str(case_input["op"])
    completion_id = world.completion_id
    result = dict(case_input.get("result", {}))
    if op == "unregistered":
        return await registry.wait(completion_id)
    if op == "notify_then_wait":
        registry.register(completion_id, [])
        await registry.notify(completion_id, result)
        return await registry.wait(completion_id)
    if op == "timeout":
        return await registry.wait(completion_id, timeout=float(case_input["timeout"]))
    if op == "delivery":
        waiter = asyncio.create_task(registry.wait(completion_id))
        await _started()
        await terminal_delivery.deliver_existing_terminal_run(
            db=world.db,
            agent_run_manager=LocalAgentRunManager(world.db),
            completion_registry=registry,
            run_id=RUN_ID,
            run_db=terminal_delivery.run_terminal_delivery_offload,
        )
        return await waiter
    if op == "unsubscribed_delivery":
        registry.register(completion_id, [])
        waiter = asyncio.create_task(registry.wait(completion_id))
        await _started()
        try:
            await terminal_delivery.deliver_and_cleanup_terminal_run(
                db=world.db,
                completion_registry=registry,
                run_id=RUN_ID,
                result=result,
                message=str(case_input.get("message", "")),
                run_db=terminal_delivery.run_terminal_delivery_offload,
            )
        except BaseException:
            waiter.cancel()
            raise
        return await waiter
    if op == "step":
        registry.register(completion_id, [])
        # The step names the case's completion id as ``@completion@``.
        wait = {
            key: completion_id if value == "@completion@" else value
            for key, value in dict(case_input["wait"]).items()
        }
        step = PipelineStep(id="synthetic-wait", wait=wait)
        waiter = asyncio.create_task(_WaitStepHost(registry)._execute_wait_step(step, {}))
    else:
        registry.register(completion_id, [])
        waiter = asyncio.create_task(registry.wait(completion_id))
    await _started()
    await registry.notify(completion_id, result)
    if op == "evicted":
        registry.cleanup(completion_id)
    return await waiter


@contextlib.contextmanager
def _caller(world: World, case_input: Mapping[str, Any]) -> Iterator[None]:
    caller = case_input.get("caller", "parent")
    token = set_session_context(
        None if caller is None else SessionContext(session_id=world.session(str(caller)))
    )
    try:
        yield
    finally:
        reset_session_context(token)


@contextlib.contextmanager
def _collaborators(world: World, case_input: Mapping[str, Any]) -> Iterator[None]:
    """The subscription write failure and the run settling during subscription, when asked."""
    calls = world.calls
    with contextlib.ExitStack() as stack:
        if case_input.get("subscription_write") == "fails":

            def failing_add(self: Any, completion_id: str, session_ids: list[str]) -> list[str]:
                calls.record("subscribers", "add", (completion_id, session_ids), outcome="failed")
                raise psycopg.OperationalError("synthetic subscriber write failure")

            stack.enter_context(
                mock.patch.object(
                    CompletionSubscriberManager, "add_completion_subscribers", failing_add
                )
            )
        if case_input.get("settle_during_subscription"):
            # The function the tool module holds now, which a reach check may have replaced.
            subscribe = vars(agents_query_tools)["subscribe_agent_completion"]

            def settling(**kwargs: Any) -> Any:
                subscription = subscribe(**kwargs)
                # A terminal producer commits its transition while the subscription lands.
                calls.record("run", "settled", (kwargs["run_id"],))
                LocalAgentRunManager(world.db).complete(kwargs["run_id"])
                return subscription

            stack.enter_context(
                mock.patch.object(agents_query_tools, "subscribe_agent_completion", settling)
            )
        yield


async def run_wait_for_agent(world: World, case_input: Mapping[str, Any]) -> Any:
    """Call ``wait_for_agent`` for the seeded run as the case's caller."""
    runner = world.runner or AgentRunner(world.db, SessionManager(world.db))
    tools = create_agents_registry(
        runner,
        session_manager=SessionManager(world.db),
        db=world.db,
        completion_registry=world.registry,
    )
    seed_parked(world, list(case_input.get("parked", [])))
    run_id = RUN_ID
    if case_input.get("run_ref") == "missing":
        run_id = world.context.seeded.alias(MISSING_RUN_ID, "missing-run")
    result: Any = None
    with (
        _caller(world, case_input),
        _collaborators(world, case_input),
        frozen_clock(utc_now_modules=(LIVENESS_MODULE,)),
    ):
        for _ in range(int(case_input.get("calls", 1))):
            result = await tools.call("wait_for_agent", {"run_id": run_id})
    return result
