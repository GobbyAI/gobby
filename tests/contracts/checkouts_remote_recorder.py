"""In-process replay and recording for the remote checkout vector family.

Each case runs on the agents launch family's harness: its migrated isolated test-hub schema
(``hub_schema`` is that family's block, reset per replay), a temporary ``HOME``, a frozen
clock (the workspace stores' ``utc_now`` and the source-control status cache's ``time``), the
fake launcher's no-subprocess guard, the launch world seed plus ``checkouts_remote_world``'s
worktree, clone and session rows, and the frame-recording node double installed as every
consumer's node-command client. Replay clears the source-control status cache before and
after, so no case answers from an entry another case left. The runners live in
``checkouts_remote_calls``.

The observed output is the call's ``result``, or its ``error`` (``type`` and ``message``)
when it raised or a checkout read went unavailable; the ``frames`` the double recorded; the
``rows`` of ``worktrees``, ``clones`` and ``sessions`` after the call; and, for a checkout
read, the ``delivery``'s ``latched`` code. Row times are one placeholder token and UUIDs are
ordinals or seeded role names, as the launch family normalizes them. Only the exception types
in ``PYTHON_RAISES`` become a recorded ``error``; any other exception from a runner (an
``AssertionError``, a harness helper's own error, a broken seam) propagates instead.
"""

from __future__ import annotations

import asyncio
import contextlib
import json
import os
import time
from collections.abc import Callable, Collection, Iterator, Mapping
from pathlib import Path
from typing import Any
from unittest import mock

from fastapi import HTTPException

from gobby.hub.node_client import NodeCommandError
from gobby.servers.routes import source_control_git
from tests.contracts import agents_launch_recorder
from tests.contracts.agents_launch_cases import seed_case
from tests.contracts.agents_launcher import fake_launcher
from tests.contracts.checkouts_remote_calls import CallWorld, run_read, run_status, run_tool
from tests.contracts.checkouts_remote_world import seed_workspaces
from tests.contracts.node_double import NodeDouble
from tests.contracts.vector_clock import FrozenClock, _StandIn, frozen_clock
from tests.contracts.vector_support import CallLog, reset_process_globals

RECORD_ENV = "GOBBY_CORPUS_RECORD"
CLOCK_MODULES = ("gobby.storage.worktrees", "gobby.storage.clones")
"""Workspace stores whose ``utc_now`` reads the frozen clock."""

PYTHON_RAISES: tuple[type[Exception], ...] = (HTTPException, NodeCommandError)
"""What a runner's Python path can raise as its answer: the status route's HTTP refusal and a
node routing code a tool does not catch. Anything else, an ``AssertionError`` or a harness
helper's own error included, propagates instead of being recorded."""

Writer = Callable[[Path, dict[str, Any]], None]
Runner = Callable[[CallWorld, Mapping[str, Any]], Any]

_RUNNERS: dict[str, Runner] = {
    "remote_get": run_tool,
    "remote_merge": run_tool,
    "remote_remove": run_tool,
    "routing_code": run_tool,
    "checkout_status": run_status,
    "checkout_read": run_read,
    "reference": run_tool,
}


@contextlib.contextmanager
def hub_schema() -> Iterator[None]:
    """Migrate one isolated test-hub schema for the block; nested blocks reuse it."""
    with agents_launch_recorder.hub_schema():
        yield


@contextlib.contextmanager
def _frozen_status_cache(clock: FrozenClock) -> Iterator[None]:
    """Make the status cache's ``time.time`` read ``clock`` on every call.

    A primed entry expires only when the case advances the clock past its time to live.
    """

    def frozen_time() -> float:
        return clock.now().timestamp()

    # The module binds the ``time`` module itself, whose ``time`` name the stand-in replaces.
    with mock.patch.object(source_control_git, "time", _StandIn(time, "time", frozen_time)):
        yield


def _reset_globals() -> None:
    reset_process_globals()
    source_control_git._cache.clear()


def replay_case(case: dict[str, Any]) -> dict[str, Any]:
    """Run one case through the Python remote checkout path and return its observed output."""
    case_input: Mapping[str, Any] = case.get("input", {})
    kind = str(case["kind"])
    runner = _RUNNERS[kind]
    seed: Mapping[str, Any] = case_input.get("seed", {})
    _reset_globals()
    node = NodeDouble()
    try:
        with (
            agents_launch_recorder._machine_identity_restored(),
            agents_launch_recorder._case_database() as db,
            agents_launch_recorder._case_root() as root,
            frozen_clock(utc_now_modules=CLOCK_MODULES) as clock,
            _frozen_status_cache(clock),
            fake_launcher(calls=CallLog()),
            node.installed(),
        ):
            world_seed = {key: seed[key] for key in ("sessions", "tasks") if key in seed}
            seeded = seed_case(db, root, world_seed)
            world = CallWorld(
                workspaces=seed_workspaces(db, seeded, seed),
                node=node,
                cache_time=clock.now().timestamp(),
            )
            observed = asyncio.run(_observe(runner, world, case_input, kind))
            return agents_launch_recorder._normalize(observed, root, seeded)
    finally:
        _reset_globals()


async def _observe(
    runner: Runner, world: CallWorld, case_input: Mapping[str, Any], kind: str
) -> dict[str, Any]:
    observed: dict[str, Any]
    try:
        result = await runner(world, case_input)
    except PYTHON_RAISES as error:
        observed = {"error": {"type": type(error).__name__, "message": str(error)}}
    else:
        if kind == "checkout_read":
            observed = {"result": {"reads": result["reads"]}}
            if result["error"] is not None:
                observed["error"] = result["error"]
            observed["delivery"] = {"latched": result["latched"]}
        else:
            observed = {"result": result}
    observed["frames"] = world.node.frame_log()
    observed["rows"] = world.workspaces.rows()
    return observed


def record_corpus(
    corpus_dir: Path, write: Writer, *, case_ids: Collection[str] | None = None
) -> None:
    """Fill each case's ``expect`` block from a replay when ``GOBBY_CORPUS_RECORD`` is 1."""
    if os.environ.get(RECORD_ENV) != "1":
        return
    with hub_schema():
        for path in sorted((corpus_dir / "cases").glob("*.json")):
            document = json.loads(path.read_text())
            touched = False
            for case in document["cases"]:
                if case_ids is not None and case["id"] not in case_ids:
                    continue
                case.pop("expect", None)
                case["expect"] = replay_case(case)
                touched = True
            if touched:
                write(path, document)
