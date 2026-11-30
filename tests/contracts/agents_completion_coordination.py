"""Coordination wait runner for the agents completion vector family.

A ``coordination_wait`` case registers durable waits through the real ``wait_for_coordination``
and ``cancel_coordination_wait`` tools (the agents registry over the case database, with the
logged completion registry), changes the world the waits watch, and drives the real
``CoordinationWaitService`` delivery worker by hand. ``input.parent_of`` names, for each seeded
session, the session that spawned it. ``input.steps`` runs in order:

- ``register``: ``wait_for_coordination`` as ``caller`` (default ``waiter``) with ``args``,
  where ``owner_session`` names a seeded session.
- ``cancel``: ``cancel_coordination_wait`` of the last registered wait, as ``caller``.
- ``release``: a ``coordination_release`` message from ``from`` (default ``owner``) to ``to``
  (default ``waiter``) carrying ``key``.
- ``owner_status``: the ``owner`` session's status set to ``status``.
- ``expire``: the last registered wait's deadline moved into the past.
- ``process``: the delivery worker processes the last registered wait once.
- ``fire_scheduled``: each wait whose retry or deadline the worker scheduled is processed.
- ``recover``: the worker's recovery queues each undelivered wait, and each is processed.
- ``start``: the worker starts (re-arming lapsed waits) over a listener connection that
  delivers no notification, processes what its recovery queued, and stops.

The result is the last tool answer, or every tool answer in order with ``collect_answers``;
a tool answer's database deadline is written as the datetime token. The worker never waits
on a real timer: each retry or deadline it schedules is logged as
``coordination_delivery.schedule`` with whether its delay is still ``pending`` or already
``elapsed``, then cancelled, and only ``fire_scheduled`` runs it.
"""

from __future__ import annotations

import asyncio
import json
from collections.abc import AsyncIterator, Mapping
from typing import Any

from gobby.agents.runner import AgentRunner
from gobby.events.coordination_waits import CoordinationWaitService
from gobby.mcp_proxy.tools.agents_registry import create_agents_registry
from gobby.storage.config_notifications import Notification
from gobby.storage.coordination_waits import CoordinationWaitManager
from gobby.storage.inter_session_messages import InterSessionMessageManager
from gobby.storage.sessions import SessionManager
from tests.contracts.agents_completion_waits import _caller
from tests.contracts.agents_completion_world import World
from tests.contracts.agents_launch_cases import LOCAL_MACHINE_ID
from tests.contracts.agents_launch_recorder import DATETIME_PLACEHOLDER

SCHEDULE = "coordination_delivery.schedule"
QUEUE_DRAIN_SECONDS = 30.0


class _QuietConnection:
    """A LISTEN connection that accepts its command and delivers no notification."""

    autocommit = True

    def __init__(self, world: World) -> None:
        self._world = world
        self._never = asyncio.Event()

    async def execute(self, command: str) -> object:
        self._world.calls.record("listener", "execute", (command,))
        return None

    async def notifies(
        self, *, timeout: float | None = None, stop_after: int | None = None
    ) -> AsyncIterator[Notification]:
        await self._never.wait()
        none: tuple[Notification, ...] = ()
        for notification in none:
            yield notification

    async def close(self) -> None:
        return None


class _LoggedService(CoordinationWaitService):
    """The real delivery worker, whose scheduled timers are logged and held for the case."""

    def __init__(self, world: World) -> None:
        connection = _QuietConnection(world)

        async def connect() -> _QuietConnection:
            return connection

        super().__init__(
            CoordinationWaitManager(world.db),
            world.require_registry(),
            LOCAL_MACHINE_ID,
            connect,
        )
        self._world = world
        self.scheduled: list[str] = []

    def _schedule(self, wait_id: str, delay: float) -> None:
        self._world.calls.record(
            "coordination",
            SCHEDULE,
            (wait_id,),
            {"delay": "pending" if delay > 0 else "elapsed"},
        )
        super()._schedule(wait_id, delay)
        timer = self._timers.pop(wait_id, None)
        if timer is not None:
            timer.cancel()
        if wait_id not in self.scheduled:
            self.scheduled.append(wait_id)

    async def drain(self) -> None:
        """Process every queued wait id, as the worker's consumer would."""
        while not self._queue.empty():
            wait_id = self._queue.get_nowait()
            await self.process(wait_id)
            self._queue.task_done()


def _scrubbed(answer: Any) -> Any:
    if isinstance(answer, dict) and isinstance(answer.get("expires_at"), str):
        return {**answer, "expires_at": DATETIME_PLACEHOLDER}
    return answer


def _set_parents(world: World, parents: Mapping[str, str]) -> None:
    for child, parent in parents.items():
        world.db.execute(
            "UPDATE sessions SET parent_session_id = %s WHERE id = %s",
            (world.session(parent), world.session(child)),
        )


class _Case:
    """One coordination case's tools, worker and the wait it last registered."""

    def __init__(self, world: World) -> None:
        self.world = world
        runner = world.runner or AgentRunner(world.db, SessionManager(world.db))
        self.tools = create_agents_registry(
            runner,
            session_manager=SessionManager(world.db),
            db=world.db,
            completion_registry=world.registry,
        )
        self.service = _LoggedService(world)
        self.wait_id: str | None = None
        self.answers: list[Any] = []

    def _wait(self) -> str:
        if self.wait_id is None:
            raise AssertionError("the step needs a registered wait")
        return self.wait_id

    async def _tool(self, step: Mapping[str, Any], name: str, args: dict[str, Any]) -> None:
        with _caller(self.world, {"caller": step.get("caller", "waiter")}):
            answer = await self.tools.call(name, args)
        if isinstance(answer, dict) and answer.get("wait_id"):
            self.wait_id = str(answer["wait_id"])
        self.answers.append(_scrubbed(answer))

    async def run(self, step: Mapping[str, Any]) -> None:
        op = str(step["op"])
        world = self.world
        if op == "register":
            args = dict(step.get("args", {}))
            if "owner_session" in args:
                args["owner_session"] = world.session(str(args["owner_session"]))
            await self._tool(step, "wait_for_coordination", args)
        elif op == "cancel":
            await self._tool(step, "cancel_coordination_wait", {"wait_id": self._wait()})
        elif op == "release":
            InterSessionMessageManager(world.db).create_message(
                from_session=world.session(str(step.get("from", "owner"))),
                to_session=world.session(str(step.get("to", "waiter"))),
                content="Released",
                message_type="coordination_release",
                metadata_json=json.dumps({"coordination_key": step["key"]}),
            )
        elif op == "owner_status":
            world.db.execute(
                "UPDATE sessions SET status = %s WHERE id = %s",
                (step["status"], world.session("owner")),
            )
        elif op == "expire":
            world.db.execute(
                "UPDATE coordination_waits SET expires_at = clock_timestamp()"
                " - interval '1 second' WHERE id = %s",
                (self._wait(),),
            )
        elif op == "process":
            await self.service.process(self._wait())
        elif op == "fire_scheduled":
            due, self.service.scheduled = self.service.scheduled, []
            for wait_id in due:
                await self.service.process(wait_id)
        elif op == "recover":
            await self.service.recover()
            await self.service.drain()
        elif op == "start":
            await self._start()
        else:
            raise ValueError(f"unknown coordination step {op!r}")

    async def _start(self) -> None:
        service = self.service
        await service.start()
        try:
            await asyncio.wait_for(service._queue.join(), timeout=QUEUE_DRAIN_SECONDS)
        finally:
            await service.stop()


async def run_coordination_wait(world: World, case_input: Mapping[str, Any]) -> Any:
    """Run the case's coordination steps in order and answer its tool results."""
    _set_parents(world, dict(case_input.get("parent_of", {})))
    case = _Case(world)
    for step in case_input.get("steps", []):
        await case.run(step)
    if case_input.get("collect_answers"):
        return case.answers
    return case.answers[-1] if case.answers else None
