"""Recorder and replayer for the periodic corpus, over ``recorder_v3``'s observers.

Recording runs a loop's original body for successive iterations on one retained instance.
The loop's injected sleep marks the end of each iteration: the recorder takes that
iteration's table deltas there, and stops the loop after the last one. Replay drives the same
group through the real ``WorkerFacade`` and its allow-listed ``periodic.*`` ops on a fresh
database, and observes each iteration's deltas live; it never reads the recording back.

An iteration's observation maps each watched table to its ``recorder_v3.table_delta``.
A watch is a ``recorder_v3`` db-delta entry: ``table``, ``key``, ``columns`` and ``order``.
"""

from __future__ import annotations

import asyncio
import json
from collections.abc import Awaitable, Callable, Iterator, Mapping, Sequence
from contextlib import contextmanager
from datetime import UTC, datetime
from typing import Any
from unittest import mock
from urllib.parse import urlsplit

from gobby.worker.facade import WorkerFacade
from gobby.worker.gate import phase_scope
from gobby.worker.ops import OPS
from gobby.worker.periodic import runtime, steps
from gobby.worker.periodic.runtime import GroupDef
from gobby.worker.phase_ids import InitPhase
from gobby.worker.protocol import WORKER_PROTOCOL_VERSION
from tests.contracts.normalizers_v3 import Window
from tests.contracts.recorder_v3 import RecorderError, RunDatabase, snapshot_table, table_delta
from tests.fixtures.postgres import isolated_migrated_database


@contextmanager
def isolated_periodic_database(base_url: str) -> Iterator[RunDatabase]:
    with isolated_migrated_database(base_url) as url:
        yield RunDatabase(name=urlsplit(url).path.removeprefix("/"), url=url, base_url=base_url)


IsShutdownRequested = Callable[[], bool]
Sleep = Callable[[float], Awaitable[None]]
LoopRun = Callable[[IsShutdownRequested, Sleep], Awaitable[None]]
GroupBuilder = Callable[[object], tuple[GroupDef, ...]]
Iteration = dict[str, dict[str, Any]]

REPLAY_GENERATION = 1
REPLAY_CREDENTIAL = "periodic-corpus-replay"
# How long one replayed segment may run before the replay fails, and how often it is polled.
SEGMENT_BOUND_SECONDS = 60.0
POLL_INTERVAL_SECONDS = 0.01


class _Observer:
    """Snapshots every watched table and turns successive snapshots into iteration deltas."""

    def __init__(self, run: RunDatabase, watches: Sequence[Mapping[str, Any]]) -> None:
        self._run = run
        self._watches = list(watches)
        self._before = self._snapshot()
        self._started = datetime.now(UTC)

    def _snapshot(self) -> list[list[dict[str, Any]]]:
        return [snapshot_table(self._run, watch) for watch in self._watches]

    def take(self) -> Iteration:
        """The deltas since the previous take; the next iteration starts from here."""
        after = self._snapshot()
        finished = datetime.now(UTC)
        window = Window(start=self._started, end=finished)
        iteration = {
            watch["table"]: table_delta(before, now, watch, window=window)
            for watch, before, now in zip(self._watches, self._before, after, strict=True)
        }
        self._before, self._started = after, datetime.now(UTC)
        return iteration


async def record_loop(
    run: RunDatabase,
    loop: LoopRun,
    *,
    iterations: int,
    watches: Sequence[Mapping[str, Any]],
    leading_sleeps: int = 0,
) -> list[Iteration]:
    """Run ``loop`` for ``iterations`` iterations and return each iteration's deltas.

    ``leading_sleeps`` is the number of sleeps a sleep-first loop takes before its first
    iteration; they end no iteration.
    """
    observer = _Observer(run, watches)
    recorded: list[Iteration] = []
    skipped = 0

    def is_shutdown_requested() -> bool:
        return len(recorded) >= iterations

    async def sleep(seconds: float) -> None:
        nonlocal skipped
        if skipped < leading_sleeps:
            skipped += 1
        else:
            recorded.append(observer.take())
        await asyncio.sleep(0)

    await loop(is_shutdown_requested, sleep)
    if len(recorded) != iterations:
        raise RecorderError(f"the loop ended after {len(recorded)} of {iterations} iterations")
    return recorded


class _Wire:
    """A facade driven by request bytes, as the Rust client drives it."""

    def __init__(self, facade: WorkerFacade) -> None:
        self._facade = facade
        self._operation = 0

    async def send(self, command: str, body: object) -> dict[str, Any]:
        self._operation += 1
        request = {
            "protocol_version": WORKER_PROTOCOL_VERSION,
            "generation": REPLAY_GENERATION,
            "operation_id": f"{REPLAY_GENERATION}:{self._operation}",
            "command": command,
            "body": body,
        }
        raw = await self._facade.handle(json.dumps(request, separators=(",", ":")).encode())
        reply: dict[str, Any] = json.loads(raw)
        if "result" not in reply:
            raise RecorderError(f"{command} was refused: {reply}")
        return reply

    async def invoke(self, op: str, params: Mapping[str, object]) -> dict[str, Any]:
        result = (await self.send("invoke", {"op": op, "params": dict(params)}))["result"]
        if not isinstance(result, dict):
            raise RecorderError(f"{op} answered a non-object: {result!r}")
        if result.get("status") == "refused":
            raise RecorderError(f"{op} {dict(params)} was refused: {result}")
        return result


async def _ready_wire(owner: object) -> _Wire:
    async def create() -> object:
        for phase in InitPhase:
            async with phase_scope(phase, owner):
                pass
        return owner

    wire = _Wire(WorkerFacade(credential=REPLAY_CREDENTIAL, ops=OPS, create=create))
    await wire.send("handshake", {"credential": REPLAY_CREDENTIAL})
    for phase in InitPhase:
        reply = await wire.send("initialize", {"phase": phase.value})
        if reply["result"].get("status") != "ready":
            raise RecorderError(f"initialize {phase.value} did not reach ready: {reply}")
    return wire


async def _run_segment(wire: _Wire, group: str, attempt: str, segment: int) -> dict[str, Any]:
    """Start one Python segment and poll it to its ``finished`` result."""
    reply = await wire.invoke(
        "periodic.start",
        {
            "group": group,
            "attempt": attempt,
            "segment": segment,
            "deadline_ms": None,
            "skip_scopes": [],
        },
    )
    poll = {"group": group, "attempt": attempt, "segment": segment}
    async with asyncio.timeout(SEGMENT_BOUND_SECONDS):
        while reply.get("status") != "finished":
            await asyncio.sleep(POLL_INTERVAL_SECONDS)
            reply = await wire.invoke("periodic.poll", poll)
    return reply


@contextmanager
def _serving(build_groups: GroupBuilder) -> Iterator[None]:
    """The worker's group table is ``build_groups`` while the replay runs."""
    with mock.patch.object(steps, "build_groups", build_groups):
        yield


async def replay_group(
    run: RunDatabase,
    build_groups: GroupBuilder,
    *,
    group: str,
    iterations: int,
    watches: Sequence[Mapping[str, Any]],
    owner: object | None = None,
) -> list[Iteration]:
    """Drive ``group`` through the facade for ``iterations`` attempts; return live deltas.

    Each attempt runs the group's segments in plan order and stops after a segment that
    reports ``skip_rest``. No native step is bound, so every segment is a Python one.
    """
    with _serving(build_groups):
        wire = await _ready_wire(object() if owner is None else owner)
        try:
            schedule = await wire.invoke(
                "periodic.schedule", {"generation": REPLAY_GENERATION, "bound_natives": []}
            )
            plans = {entry["group"]: entry["segments"] for entry in schedule["groups"]}
            if group not in plans:
                raise RecorderError(f"group {group!r} is not in the schedule: {sorted(plans)}")
            observer = _Observer(run, watches)
            observed: list[Iteration] = []
            for seq in range(1, iterations + 1):
                attempt = f"{REPLAY_GENERATION}:{group}:{seq}"
                for entry in plans[group]:
                    finished = await _run_segment(wire, group, attempt, entry["segment"])
                    if finished.get("skip_rest"):
                        break
                observed.append(observer.take())
            return observed
        finally:
            await runtime.close_current()


def diff_iterations(recorded: Sequence[Iteration], observed: Sequence[Iteration]) -> list[str]:
    """One line per iteration and table whose observed delta differs from the recorded one."""
    lines: list[str] = []
    if len(recorded) != len(observed):
        lines.append(f"iterations: recorded {len(recorded)}, observed {len(observed)}")
    for index, (want, got) in enumerate(zip(recorded, observed, strict=False), start=1):
        for table in sorted(want.keys() | got.keys()):
            if want.get(table) != got.get(table):
                lines.append(
                    f"iteration {index} {table}: recorded {want.get(table)!r}, "
                    f"observed {got.get(table)!r}"
                )
    return lines
