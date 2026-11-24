"""Recorder and replayer for the periodic corpus (R4-27), over ``recorder_v3``'s observers.

Recording runs a loop's original body for successive iterations on one retained instance.
The loop's injected sleep marks the end of each iteration: the recorder takes that
iteration's table deltas there, and stops the loop after the last one. Replay drives the same
group through the real ``WorkerFacade`` and its allow-listed ``periodic.*`` ops on a fresh
database, and observes each iteration's deltas live; it never reads the recording back.

An iteration's observation maps each watched table to its ``recorder_v3.table_delta``.
A watch is a ``recorder_v3`` db-delta entry: ``table``, ``key``, ``columns`` and ``order``.
"""

from __future__ import annotations

from collections.abc import Awaitable, Callable, Mapping, Sequence
from typing import Any

from gobby.worker.periodic.runtime import GroupDef
from tests.contracts.recorder_v3 import RunDatabase

IsShutdownRequested = Callable[[], bool]
Sleep = Callable[[float], Awaitable[None]]
LoopRun = Callable[[IsShutdownRequested, Sleep], Awaitable[None]]
GroupBuilder = Callable[[object], tuple[GroupDef, ...]]
Iteration = dict[str, dict[str, Any]]


async def record_loop(
    run: RunDatabase,
    loop: LoopRun,
    *,
    iterations: int,
    watches: Sequence[Mapping[str, Any]],
) -> list[Iteration]:
    """Run ``loop`` for ``iterations`` iterations and return each iteration's deltas."""
    return []


async def replay_group(
    run: RunDatabase,
    build_groups: GroupBuilder,
    *,
    group: str,
    iterations: int,
    watches: Sequence[Mapping[str, Any]],
) -> list[Iteration]:
    """Drive ``group`` through the facade for ``iterations`` attempts; return live deltas."""
    return []


def diff_iterations(recorded: Sequence[Iteration], observed: Sequence[Iteration]) -> list[str]:
    """One line per iteration and table whose observed delta differs from the recorded one."""
    return []
