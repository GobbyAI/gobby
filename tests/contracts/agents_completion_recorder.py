"""In-process replay and recording for the agents completion vector family.

Each case runs on the agents launch family's harness: its migrated isolated test-hub schema
(``hub_schema`` is that family's block, reset per replay), a temporary ``HOME``, a frozen
clock, the fake launcher's no-subprocess guard, the node double and the launch world seed. The
process globals are reset (the terminal delivery offload and in-flight maps among them) and the
delivery admission is reopened before and after every case. ``agents_completion_world`` seeds
the run and subscribers and builds the logged completion registry; the runners live in
``agents_completion_delivery``, ``agents_completion_waits``, ``agents_completion_lifecycle``,
``agents_completion_coordination``, ``agents_completion_relaunch``,
``agents_completion_reprompt``, ``agents_completion_parked`` and
``agents_completion_watchdog``. ``KIND_TABLES`` names the extra tables a kind's rows add.

The observed output is the call's ``result``, or its ``error`` (``type`` and ``message``)
when it raised; the collaborator ``calls``; the ``registry`` state; and the ``rows`` of the
touched tables, normalized as the launch family normalizes them (UUIDs as ordinals or seeded
role names, paths as placeholders).
"""

from __future__ import annotations

import asyncio
import contextlib
import json
import os
from collections.abc import Callable, Collection, Iterator, Mapping
from pathlib import Path
from typing import Any

from gobby.agents import terminal_delivery
from tests.contracts import agents_launch_recorder
from tests.contracts.agents_completion_world import (
    COMPLETION_ID,
    World,
    build_world,
    removals_logged,
)
from tests.contracts.agents_launch_cases import CaseContext, seed_case
from tests.contracts.agents_launch_terminate import RUN_ID
from tests.contracts.agents_launcher import fake_launcher
from tests.contracts.node_double import NodeDouble
from tests.contracts.vector_clock import frozen_clock
from tests.contracts.vector_support import CallLog, reset_process_globals

RECORD_ENV = "GOBBY_CORPUS_RECORD"

Writer = Callable[[Path, dict[str, Any]], None]
Runner = Callable[[World, Mapping[str, Any]], Any]


@contextlib.contextmanager
def hub_schema() -> Iterator[None]:
    """Migrate one isolated test-hub schema for the block; nested blocks reuse it."""
    with agents_launch_recorder.hub_schema():
        yield


def _runner(kind: str) -> tuple[Runner, str]:
    """The runner for ``kind`` and the completion id its cases subscribe to."""
    from tests.contracts import (
        agents_completion_coordination,
        agents_completion_delivery,
        agents_completion_lifecycle,
        agents_completion_parked,
        agents_completion_relaunch,
        agents_completion_reprompt,
        agents_completion_waits,
        agents_completion_watchdog,
    )

    runners: dict[str, tuple[Runner, str]] = {
        "terminal_delivery": (agents_completion_delivery.run_terminal_delivery, RUN_ID),
        "completion_wait": (agents_completion_waits.run_completion_wait, COMPLETION_ID),
        "wait_for_agent": (agents_completion_waits.run_wait_for_agent, RUN_ID),
        "run_transition": (agents_completion_lifecycle.run_transition, RUN_ID),
        "watchdog_sweep": (agents_completion_lifecycle.run_watchdog_sweep, RUN_ID),
        "coordination_wait": (agents_completion_coordination.run_coordination_wait, COMPLETION_ID),
        "relaunch": (agents_completion_relaunch.run_relaunch, RUN_ID),
        "watchdog_reprompt": (agents_completion_reprompt.run_watchdog_reprompt, RUN_ID),
        "parked_verdict": (agents_completion_parked.run_parked_verdict, COMPLETION_ID),
        "watchdog_transition": (agents_completion_watchdog.run_watchdog_transition, RUN_ID),
    }
    return runners[kind]


KIND_TABLES: dict[str, tuple[str, ...]] = {
    "coordination_wait": ("coordination_waits",),
    "watchdog_reprompt": ("attention_states",),
    "parked_verdict": ("attention_states",),
}
"""The tables a kind's rows add to the ones every completion case records."""


def _reset_globals() -> None:
    reset_process_globals()
    terminal_delivery.reopen_terminal_delivery_admission()


def replay_case(case: dict[str, Any]) -> dict[str, Any]:
    """Run one case through the Python completion path and return its observed output."""
    case_input: Mapping[str, Any] = case.get("input", {})
    runner, completion_id = _runner(str(case["kind"]))
    if case_input.get("op") in {"delivery", "unsubscribed_delivery"}:
        completion_id = RUN_ID
    _reset_globals()
    calls = CallLog()
    node = NodeDouble()
    try:
        with (
            agents_launch_recorder._machine_identity_restored(),
            agents_launch_recorder._case_database() as db,
            agents_launch_recorder._case_root() as root,
            frozen_clock(utc_now_modules=agents_launch_recorder.CLOCK_MODULES),
            fake_launcher(calls=calls) as launcher,
            node.installed(),
            removals_logged(calls, int(case_input.get("removal_fails", 0))),
        ):
            seeded = seed_case(db, root, case_input.get("seed", {}))
            seeded.alias(COMPLETION_ID, "completion")
            context = CaseContext(
                db=db, root=root, seeded=seeded, launcher=launcher, node=node, calls=calls
            )
            tables = KIND_TABLES.get(str(case["kind"]), ())
            observed = asyncio.run(_observe(runner, context, case_input, completion_id, tables))
            return agents_launch_recorder._normalize(observed, root, seeded)
    finally:
        _reset_globals()


async def _observe(
    runner: Runner,
    context: CaseContext,
    case_input: Mapping[str, Any],
    completion_id: str,
    tables: tuple[str, ...],
) -> dict[str, Any]:
    world = build_world(context, case_input, completion_id)
    world.tables = tables
    observed: dict[str, Any]
    try:
        observed = {"result": await runner(world, case_input)}
    except (Exception, asyncio.CancelledError) as error:
        # A caller cancelled mid-call sees its cancellation, which is recorded as its answer.
        observed = {"error": {"type": type(error).__name__, "message": str(error)}}
    observed["calls"] = context.calls.entries()
    observed["registry"] = world.registry_state()
    observed["rows"] = world.rows()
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
